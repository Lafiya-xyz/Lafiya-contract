import { describe, expect, it } from "vitest";
import {
  commitV1,
  LafiyaVerifier,
  OfflineChainReader,
  VERDICTS,
  type FieldValue,
  type Verdict,
} from "../src/index.js";
import { CHW, fakeChain, NOW, NOW_S, OTHER_CONTRACT, REGISTRY, TRUST, type FakeState } from "./helpers.js";

const FIELDS: FieldValue[] = [
  { kind: "text", value: "lafiya.emergency_record" },
  { kind: "bytes", value: new Uint8Array(16).fill(7) },
  { kind: "text", value: "allergy" },
  { kind: "text", value: "penicillin" },
];
const RECORD = await commitV1(FIELDS);
const DAY = 86_400n;
const fresh = { attester: CHW, timestamp: NOW_S - 10n * DAY };

function qr(overrides: Record<string, string> = {}) {
  const params = new URLSearchParams({
    network: "testnet",
    contract: REGISTRY,
    record: RECORD,
    attested: fresh.timestamp.toString(),
    ...overrides,
  });
  return `lafiya:v1?${params}`;
}

async function verify(state: FakeState, payload = qr(), disclosedFields: FieldValue[] = FIELDS) {
  const verifier = new LafiyaVerifier({
    network: "testnet",
    trust: TRUST,
    chain: fakeChain(state),
    now: () => NOW,
  });
  return verifier.verifyCard(payload, { disclosedFields, maxAgeDays: 365 });
}

/** One row per verdict: the state that must produce it. */
const TRUTH_TABLE: Record<Verdict, () => ReturnType<typeof verify>> = {
  invalid_payload: () => verify({ history: [fresh] }, "not a lafiya card"),
  untrusted_contract: () => verify({ history: [fresh] }, qr({ contract: OTHER_CONTRACT })),
  commitment_mismatch: () =>
    verify({ history: [fresh] }, qr(), [...FIELDS.slice(0, 3), { kind: "text", value: "none" }]),
  unavailable: () => verify({ history: [fresh], fail: true }),
  archived: () => verify({ history: [fresh], archived: true }),
  revoked: () => verify({ history: [], revoked: true }),
  not_found: () => verify({ history: [] }),
  superseded: () =>
    verify({ history: [fresh, { attester: CHW, timestamp: fresh.timestamp + DAY }] }),
  attester_removed: () => verify({ history: [fresh], attester: null }),
  attester_suspended: () => verify({ history: [fresh], attester: { suspended: true } }),
  expired: () =>
    verify(
      { history: [{ attester: CHW, timestamp: NOW_S - 400n * DAY }] },
      qr({ attested: (NOW_S - 400n * DAY).toString() }),
    ),
  quorum_not_met: () =>
    verify({ history: [fresh], quorum: { required: 2, distinctAttesters: 1 } }),
  disputed: () => verify({ history: [fresh], disputed: true }),
  verified: () => verify({ history: [fresh] }),
};

describe("verdict truth table", () => {
  it("covers every verdict", () => {
    expect(Object.keys(TRUTH_TABLE).sort()).toEqual([...VERDICTS].sort());
  });

  for (const verdict of VERDICTS) {
    it(`yields ${verdict}`, async () => {
      const result = await TRUTH_TABLE[verdict]();
      expect(result.verdict).toBe(verdict);
      expect(result.reasons[0].code).toBe(verdict);
      expect(result.checkedAt).toEqual(NOW);
    });
  }
});

describe("LafiyaVerifier", () => {
  it("never reads a contract taken from the QR code", async () => {
    const chain = fakeChain({ history: [fresh] });
    const verifier = new LafiyaVerifier({ network: "testnet", trust: TRUST, chain, now: () => NOW });
    await verifier.verifyCard(qr({ contract: OTHER_CONTRACT }));
    await verifier.verifyCard(qr({ network: "mainnet" }));
    expect(chain.calls).toEqual([]);
  });

  it("returns a UI-ready verified result", async () => {
    const result = await verify({ history: [fresh], attester: { suspended: false, region: "kano" } });
    expect(result).toMatchObject({
      verdict: "verified",
      attester: { address: CHW, status: "active", region: "kano" },
      attestation: { attester: CHW, timestamp: fresh.timestamp },
      source: "rpc",
    });
    expect(result.attestation?.attestedAt).toEqual(new Date(Number(fresh.timestamp) * 1000));
    expect(result).toMatchObject({ asOfLedger: null, stale: false });
  });

  it("caches a result by record and contract, then refreshes it after online expiry", async () => {
    const state: FakeState = { history: [fresh] };
    const baseChain = fakeChain(state);
    let ledger = 700;
    const chain = { ...baseChain, getLatestLedger: async () => ledger };
    let now = NOW;
    const verifier = new LafiyaVerifier({
      network: "testnet",
      trust: TRUST,
      chain,
      now: () => now,
      staleness: { defaultMaxSeconds: 86_400, onlineMaxStalenessSeconds: 60, onStale: "fail" },
    });

    const first = await verifier.verifyCard(qr());
    const hit = await verifier.verifyCard(qr());
    expect(first).toMatchObject({ verdict: "verified", asOfLedger: 700, stale: false });
    expect(hit.checkedAt).toEqual(NOW);
    expect(chain.calls.filter((call) => call === "getAttestation")).toHaveLength(1);

    ledger++;
    now = new Date(NOW.getTime() + 61_000);
    const expired = await verifier.verifyCard(qr());
    expect(expired.asOfLedger).toBe(701);
    expect(chain.calls.filter((call) => call === "getAttestation")).toHaveLength(2);
  });

  it("misses the cache for another record hash", async () => {
    const chain = fakeChain({ history: [fresh] });
    const verifier = new LafiyaVerifier({
      network: "testnet",
      trust: TRUST,
      chain: { ...chain, getLatestLedger: async () => 701 },
      now: () => NOW,
    });
    await verifier.verifyCard(qr());
    await verifier.verifyCard(qr({ record: "cd".repeat(32) }));
    expect(chain.calls.filter((call) => call === "getAttestation")).toHaveLength(2);
  });

  it("invalidates the matching cached verdict as soon as a revocation event arrives", async () => {
    const state: FakeState = { history: [fresh] };
    const baseChain = fakeChain(state);
    const verifier = new LafiyaVerifier({
      network: "testnet",
      trust: TRUST,
      chain: { ...baseChain, getLatestLedger: async () => 702 },
      now: () => NOW,
    });
    expect((await verifier.verifyCard(qr())).verdict).toBe("verified");

    async function* revocation() {
      yield { kind: "AttestationRevoked", recordHash: RECORD, contractId: REGISTRY };
    }
    await verifier.watchRevocations(revocation());
    state.history = [];
    state.revoked = true;
    expect((await verifier.verifyCard(qr())).verdict).toBe("revoked");
    expect(baseChain.calls.filter((call) => call === "getAttestation")).toHaveLength(2);
  });

  it("does not repopulate the cache with an in-flight result after revocation", async () => {
    const state: FakeState = { history: [fresh] };
    const baseChain = fakeChain(state);
    let releaseRead!: (value: typeof fresh | null) => void;
    let firstRead = true;
    const chain = {
      ...baseChain,
      getLatestLedger: async () => 703,
      getAttestation: async () => {
        if (firstRead) {
          firstRead = false;
          return new Promise<typeof fresh | null>((resolve) => {
            releaseRead = resolve;
          });
        }
        return state.history?.at(-1) ?? null;
      },
    };
    const verifier = new LafiyaVerifier({
      network: "testnet",
      trust: TRUST,
      chain,
      now: () => NOW,
    });

    const pending = verifier.verifyCard(qr());
    await Promise.resolve();
    verifier.invalidateVerdict(RECORD, REGISTRY);
    releaseRead(fresh);
    expect((await pending).verdict).toBe("verified");

    state.history = [];
    state.revoked = true;
    expect((await verifier.verifyCard(qr())).verdict).toBe("revoked");
  });

  it("reports every failure, highest precedence first", async () => {
    const result = await verify({
      history: [{ attester: CHW, timestamp: NOW_S - 400n * DAY }],
      attester: { suspended: true },
    }, qr({ attested: (NOW_S - 500n * DAY).toString() }));
    expect(result.reasons.map((r) => r.code)).toEqual(["superseded", "attester_suspended", "expired"]);
    expect(result.verdict).toBe("superseded");
  });

  it("verifies offline from a snapshot bundle", async () => {
    const chain = new OfflineChainReader({
      network: "testnet",
      snapshotAt: Number(NOW_S),
      attestations: { [RECORD]: [{ attester: CHW, timestamp: fresh.timestamp.toString() }] },
      attesters: { [CHW]: { suspended: false } },
      revoked: [],
    });
    const verifier = new LafiyaVerifier({ network: "testnet", trust: TRUST, chain, now: () => NOW });
    const result = await verifier.verifyCard(qr(), { disclosedFields: FIELDS });
    expect(result).toMatchObject({ verdict: "verified", source: "offline" });

    chain.bundle.attestations = {};
    chain.bundle.revoked = [RECORD];
    expect((await verifier.verifyCard(qr())).verdict).toBe("revoked");
  });
});

describe("quorum", () => {
  const SECOND = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF";

  it("aggregates co-attestations by distinct attester", async () => {
    const result = await verify({
      history: [fresh, { attester: SECOND, timestamp: fresh.timestamp + 1n }],
      quorum: { required: 2, distinctAttesters: 2 },
    });
    expect(result.verdict).toBe("verified");
    expect(result.quorum).toEqual({ required: 2, distinctAttesters: 2, satisfied: true });
  });

  it("counts the same attester twice only once", async () => {
    const result = await verify({
      history: [fresh, { attester: CHW, timestamp: fresh.timestamp + 1n }],
      quorum: { required: 2, distinctAttesters: 1 },
    });
    expect(result.verdict).toBe("quorum_not_met");
    expect(result.quorum?.distinctAttesters).toBe(1);
  });

  it("does not leak attester identities beyond the public count", async () => {
    const result = await verify({
      history: [fresh, { attester: SECOND, timestamp: fresh.timestamp + 1n }],
      quorum: { required: 2, distinctAttesters: 2 },
    });
    expect(JSON.stringify(result.quorum)).not.toContain(SECOND);
  });

  it("is monotone under revocation: revoking a co-attestation never raises the count", async () => {
    const base: FakeState = {
      history: [fresh, { attester: SECOND, timestamp: fresh.timestamp + 1n }],
      quorum: { required: 2, distinctAttesters: 2 },
    };
    const before = await verify(base);
    const after = await verify({ ...base, revoked: true });
    expect(before.quorum!.distinctAttesters).toBeGreaterThanOrEqual(
      after.quorum?.distinctAttesters ?? 0,
    );
    expect(after.verdict).not.toBe("verified");
  });
});

describe("disputed overlay", () => {
  it("surfaces a dedicated disputed state", async () => {
    const result = await verify({ history: [fresh], disputed: true });
    expect(result.verdict).toBe("disputed");
    expect(result.reasons[0].code).toBe("disputed");
  });

  it("takes precedence over verified but not over revocation", async () => {
    const disputed = await verify({ history: [fresh], disputed: true });
    expect(disputed.verdict).toBe("disputed");
    const revoked = await verify({ history: [fresh], disputed: true, revoked: true });
    expect(revoked.verdict).toBe("revoked");
  });
});

describe("facility deactivation semantics", () => {
  const FACILITY = "0x" + "11".repeat(32);
  const DEACTIVATED_AT = fresh.timestamp + 5n * DAY;

  it("keeps attestations made before a closed facility valid", async () => {
    const result = await verify({
      history: [fresh],
      facility: { id: FACILITY, deactivatedAt: DEACTIVATED_AT, reason: "closed" },
    });
    expect(result.verdict).toBe("verified");
  });

  it("keeps attestations made before a licence_lapsed facility valid", async () => {
    const result = await verify({
      history: [fresh],
      facility: { id: FACILITY, deactivatedAt: DEACTIVATED_AT, reason: "licence_lapsed" },
    });
    expect(result.verdict).toBe("verified");
  });

  it("marks attestations made before a fraud deactivation as facility_untrusted", async () => {
    const result = await verify({
      history: [fresh],
      facility: { id: FACILITY, deactivatedAt: DEACTIVATED_AT, reason: "fraud" },
    });
    expect(result.verdict).toBe("facility_untrusted");
    expect(result.reasons[0].code).toBe("facility_untrusted");
  });

  it("does not flag attestations made after the fraud window opens", async () => {
    const after = { attester: CHW, timestamp: DEACTIVATED_AT + DAY };
    const result = await verify(
      { history: [after], facility: { id: FACILITY, deactivatedAt: DEACTIVATED_AT, reason: "fraud" } },
      qr({ attested: after.timestamp.toString() }),
    );
    expect(result.verdict).toBe("verified");
  });

  it("ignores facility status when the attestation carries no facility scope", async () => {
    const result = await verify({
      history: [fresh],
      facility: { id: FACILITY, deactivatedAt: DEACTIVATED_AT, reason: "fraud" },
      facilityScoped: false,
    });
    expect(result.verdict).toBe("verified");
  });

  it("lets revocation take precedence over facility_untrusted", async () => {
    const result = await verify({
      history: [fresh],
      revoked: true,
      facility: { id: FACILITY, deactivatedAt: DEACTIVATED_AT, reason: "fraud" },
    });
    expect(result.verdict).toBe("revoked");
  });
});

describe("portable facility identifiers", () => {
  const PORTABLE = "0x" + "ab".repeat(32);

  it("resolves a facility by its portable 32-byte id", async () => {
    const result = await verify({
      history: [fresh],
      facility: { id: PORTABLE, deactivatedAt: null, reason: null },
    });
    expect(result.verdict).toBe("verified");
    expect(result.facility?.id).toBe(PORTABLE);
  });

  it("treats an unknown portable id as an inactive facility", async () => {
    const result = await verify({
      history: [fresh],
      facility: { id: PORTABLE, deactivatedAt: null, reason: null },
      facilityKnown: false,
    });
    expect(result.verdict).toBe("facility_untrusted");
  });
});

describe("status list inclusion", () => {
  it("validates inclusion against a signed root", async () => {
    const result = await verify({
      history: [fresh],
      statusList: { index: 42, included: true, rootValid: true },
    });
    expect(result.verdict).toBe("verified");
    expect(result.statusList).toEqual({ index: 42, included: true, rootValid: true });
  });

  it("rejects a status list whose root does not validate", async () => {
    const result = await verify({
      history: [fresh],
      statusList: { index: 42, included: true, rootValid: false },
    });
    expect(result.verdict).toBe("unavailable");
  });
});
