// Executable companion to docs/integration/verifier-tutorial.md. Every step
// mirrors a code block in that tutorial, so a broken example fails CI. It runs
// fully offline (OfflineChainReader), so no RPC endpoint is needed.
import { describe, expect, it } from "vitest";
import {
  commitV1,
  encodeQrPayload,
  LafiyaVerifier,
  OfflineChainReader,
  parseQrPayload,
  VERDICT_DESCRIPTIONS,
  type FieldValue,
  type OfflineBundle,
} from "../src/index.js";
import { CHW, NOW, NOW_S, REGISTRY, TRUST } from "./helpers.js";

// Step 2 input: the fields a responder is shown (schema order, salt included).
const DISCLOSED: FieldValue[] = [
  { kind: "text", value: "lafiya.emergency_record" },
  { kind: "bytes", value: new Uint8Array(16).fill(7) },
  { kind: "text", value: "allergy" },
  { kind: "text", value: "penicillin" },
];

describe("verifier tutorial", () => {
  it("steps 2-4: decode a card, verify it, and interpret the verdict", async () => {
    // Build a sample card the way an issuer would, so the test is self-contained.
    const recordHash = await commitV1(DISCLOSED);
    const qrText = encodeQrPayload({
      network: "testnet",
      contractId: REGISTRY,
      recordHash,
      attestedAt: NOW_S - 10n * 86_400n,
    });

    // Step 2: decode the QR text.
    const payload = parseQrPayload(qrText);
    expect(payload.recordHash).toBe(recordHash);

    // Step 3: verify against a snapshot bundle (no network access).
    const bundle: OfflineBundle = {
      network: "testnet",
      snapshotAt: Number(NOW_S),
      attestations: {
        [recordHash]: [{ attester: CHW, timestamp: (NOW_S - 10n * 86_400n).toString() }],
      },
      attesters: { [CHW]: { suspended: false } },
      revoked: [],
    };
    const verifier = new LafiyaVerifier({
      network: "testnet",
      trust: TRUST,
      chain: new OfflineChainReader(bundle),
      now: () => NOW,
    });
    const result = await verifier.verifyCard(qrText, {
      disclosedFields: DISCLOSED,
      maxAgeDays: 365,
    });

    // Step 4: interpret. Only "verified" may be shown as trusted; every other
    // verdict has a plain-language description to show instead.
    expect(result.verdict).toBe("verified");
    expect(result.source).toBe("offline");
    expect(VERDICT_DESCRIPTIONS[result.verdict]).toBe(
      "Attested by a currently trusted health worker.",
    );
  });

  it("step 4: a tampered disclosure is reported, not thrown", async () => {
    const recordHash = await commitV1(DISCLOSED);
    const qrText = encodeQrPayload({ network: "testnet", contractId: REGISTRY, recordHash });
    const verifier = new LafiyaVerifier({
      network: "testnet",
      trust: TRUST,
      chain: new OfflineChainReader({
        network: "testnet",
        snapshotAt: Number(NOW_S),
        attestations: {},
        attesters: {},
        revoked: [],
      }),
      now: () => NOW,
    });
    const tampered = [...DISCLOSED.slice(0, 3), { kind: "text", value: "none" } as FieldValue];
    const result = await verifier.verifyCard(qrText, { disclosedFields: tampered });
    expect(result.verdict).toBe("commitment_mismatch");
    expect(VERDICT_DESCRIPTIONS[result.verdict]).toMatch(/does not match/);
  });

  it("step 5: malformed input yields invalid_payload instead of throwing", async () => {
    const verifier = new LafiyaVerifier({
      network: "testnet",
      trust: TRUST,
      chain: new OfflineChainReader({
        network: "testnet",
        snapshotAt: Number(NOW_S),
        attestations: {},
        attesters: {},
        revoked: [],
      }),
      now: () => NOW,
    });
    const result = await verifier.verifyCard("https://example.com/not-a-card");
    expect(result.verdict).toBe("invalid_payload");
  });
});
