import type {
  AttesterState,
  ChainReader,
  FacilityState,
  OnChainAttestation,
  QuorumStatus,
  StatusListCheck,
} from "./chain.js";
import { commitV1, type FieldValue } from "./commitment.js";
import { classifyError, isArchivedError, type TransportError } from "./errors.js";
import { parseQrPayload, QrPayloadError, type QrPayload } from "./qr.js";
import { BindingsChainReader } from "./rpc.js";
import {
  verifyForeignAttestation,
  type FederationTrustAnchors,
  type ForeignVerificationFailure,
} from "./trust.js";
import type { TrustAnchors } from "./trust.js";
import { VERDICTS, verdictOf, type Reason, type Verdict } from "./verdict.js";

/**
 * How old a snapshot-backed read may be. Applies only to readers that report
 * `snapshotAt`; live RPC reads are never stale.
 */
export interface StalenessPolicy {
  /** Maximum snapshot age in seconds when `riskClass` has no entry. */
  defaultMaxSeconds: number;
  /** Per-risk-class overrides, e.g. `{ emergency: 604800, routine: 86400 }`. */
  byRiskClass?: Record<string, number>;
  /** Maximum age of an online cached verdict, in seconds; defaults to 60. */
  onlineMaxStalenessSeconds?: number;
  /**
   * `"fail"`: a stale snapshot yields `unavailable` whatever it says.
   * `"warn"`: negative verdicts are still reported (they err on the safe
   * side); only a would-be `verified` becomes `unavailable`.
   */
  onStale: "fail" | "warn";
}

/** One day offline, 60 seconds online: the default freshness policy. */
export const DEFAULT_STALENESS: StalenessPolicy = {
  defaultMaxSeconds: 86_400,
  onlineMaxStalenessSeconds: 60,
  onStale: "fail",
};

export interface VerifierOptions {
  /** Network this verifier accepts cards for, e.g. `"testnet"`. */
  network: string;
  trust: TrustAnchors;
  /**
   * Trust anchors for other deployments, keyed by jurisdiction code. When a
   * card names a foreign jurisdiction, verification is delegated to
   * `verifyForeignAttestation` instead of the local chain reader. Omit to
   * behave exactly as a single-deployment verifier.
   */
  federation?: FederationTrustAnchors;
  /** Defaults to reading over RPC with the generated bindings. */
  chain?: ChainReader;
  /** Clock override (tests, offline replays). */
  now?: () => Date;
  /** Snapshot staleness limits; defaults to {@link DEFAULT_STALENESS}. */
  staleness?: StalenessPolicy;
}

export interface VerifyOptions {
  /**
   * The disclosed record as LRC-1 fields, in schema order (salt included).
   * When given, the commitment is recomputed and must equal the card's
   * record hash.
   */
  disclosedFields?: readonly FieldValue[];
  /** Reject attestations older than this many days. */
  maxAgeDays?: number;
  /** Selects the {@link StalenessPolicy.byRiskClass} limit. */
  riskClass?: string;
}

export interface VerificationResult {
  verdict: Verdict;
  /** Every problem found (highest precedence first); `[verified]` on success. */
  reasons: Reason[];
  /** Ledger the result was read from, or `null` when the source has none. */
  asOfLedger: number | null;
  /** True when the snapshot exceeds its configured age limit. */
  stale: boolean;
  payload?: QrPayload;
  attestation?: OnChainAttestation & { attestedAt: Date };
  attester?: { address: string; status: "active" | "suspended" | "removed"; region?: string };
  /**
   * Portable facility identifier (32-byte hash) the attestation was scoped to,
   * carried through from the card / on-chain record. Absent for unscoped
   * attestations.
   */
  facilityId?: string;
  /**
   * Facility status snapshot used for trust evaluation, when the attestation
   * was scoped to a facility.
   */
  facility?: {
    /** Portable facility identifier (hex). */
    facilityId: string;
    /** Whether the facility is currently active. */
    active: boolean;
    /** Deactivation reason code, when deactivated. */
    deactivationReason?: "closed" | "licence_lapsed" | "fraud";
    /** When the facility was deactivated (Unix seconds). */
    deactivatedAt?: number;
  };
  /**
   * Quorum progress for records whose class requires N distinct attesters.
   * Only aggregate counts are exposed; co-attester identities are never leaked.
   */
  quorum?: {
    /** Distinct attesters counted toward the policy (public aggregate). */
    distinctAttesters: number;
    /** Policy threshold for this record class. */
    required: number;
    /** Whether the policy is currently satisfied. */
    satisfied: boolean;
  };
  /**
   * Patient-initiated dispute overlay. `true` when a valid patient signature
   * has flagged this record; verifiers must surface this to the user.
   */
  disputed?: boolean;
  /**
   * Status-list based revocation check, when the chain reader supports it.
   * `epoch` identifies the root/segment pair the verdict was derived from, so
   * offline snapshots can be replayed against the same epoch.
   */
  statusList?: { revoked: boolean; version: number; epoch?: number };
  checkedAt: Date;
  source: "rpc" | "offline";
  /** When the snapshot behind an offline verdict was captured. */
  staleAsOf?: Date;
}

export interface VerifierStreamEvent {
  kind: string;
  recordHash?: string;
  contractId?: string;
}

interface CachedVerdict {
  result: VerificationResult;
  cachedAt: number;
  snapshotAt?: number;
  snapshotLedger?: number;
}

const DAY_SECONDS = 86_400n;

/** Map a federation failure onto the shared verdict vocabulary. */
function federationReason(failure: ForeignVerificationFailure): Reason {
  switch (failure.code) {
    case "unknown_jurisdiction":
      return { code: "untrusted_contract", message: failure.message };
    case "stale_anchor":
      return { code: "untrusted_contract", message: failure.message };
    case "signature_mismatch":
      return { code: "commitment_mismatch", message: failure.message };
    case "foreign_registry_unavailable":
      return { code: "unavailable", message: failure.message };
  }
}

/**
 * Evaluate facility trust for an attestation made at `attestedAt` (Unix
 * seconds). Mirrors the Rust model:
 *
 * - An active facility is trusted.
 * - A deactivated facility with reason `closed` or `licence_lapsed` keeps
 *   attestations made *before* deactivation valid; later ones are untrusted.
 * - A deactivated facility with reason `fraud` marks *all* attestations
 *   `facility_untrusted` from the deactivation timestamp onward, regardless of
 *   when they were made (mirrors attester compromise windows).
 *
 * Returns `null` when the facility is trusted for this attestation, or a
 * {@link Reason} describing why it is not.
 */
function facilityTrustReason(
  facility: FacilityState,
  attestedAt: bigint,
): Reason | null {
  if (facility.active) return null;
  const reason = facility.deactivationReason;
  const deactivatedAt = facility.deactivatedAt;
  // A deactivation without a reason/timestamp is treated conservatively as
  // untrusted for all attestations.
  if (reason === undefined || deactivatedAt === undefined) {
    return {
      code: "facility_untrusted",
      message: `facility ${facility.facilityId} is deactivated`,
    };
  }
  if (reason === "fraud") {
    // Fraud taints every attestation from the deactivation timestamp onward.
    if (attestedAt >= deactivatedAt) {
      return {
        code: "facility_untrusted",
        message: `facility ${facility.facilityId} was deactivated for fraud at ${deactivatedAt}`,
      };
    }
    return null;
  }
  // closed / licence_lapsed: attestations made before deactivation stay valid.
  if (attestedAt >= deactivatedAt) {
    return {
      code: "facility_untrusted",
      message: `facility ${facility.facilityId} was deactivated (${reason}) at ${deactivatedAt}`,
    };
  }
  return null;
}

export class LafiyaVerifier {
  private readonly chain: ChainReader;
  private readonly now: () => Date;
  private readonly verdictCache = new Map<string, CachedVerdict>();
  private readonly invalidationVersions = new Map<string, number>();

  constructor(private readonly options: VerifierOptions) {
    this.chain = options.chain ?? new BindingsChainReader();
    this.now = options.now ?? (() => new Date());
  }

  /** Remove a cached verdict, optionally restricted to its registry contract. */
  invalidateVerdict(recordHash: string, contractId?: string): void {
    this.invalidationVersions.set(
      recordHash,
      (this.invalidationVersions.get(recordHash) ?? 0) + 1,
    );
    for (const [key, cached] of this.verdictCache) {
      if (
        cached.result.payload?.recordHash === recordHash &&
        (contractId === undefined || cached.result.payload.contractId === contractId)
      ) {
        this.verdictCache.delete(key);
      }
    }
  }

  /**
   * Consume an events-package stream and evict verdicts on revocation events.
   * The returned promise rejects if the stream fails.
   */
  async watchRevocations(events: AsyncIterable<VerifierStreamEvent>): Promise<void> {
    for await (const event of events) {
      if (event.kind === "AttestationRevoked" && event.recordHash !== undefined) {
        this.invalidateVerdict(event.recordHash, event.contractId);
      }
    }
  }

  /** Verify a scanned QR payload. Never throws: failures are verdicts. */
  async verifyCard(qrPayload: string, opts: VerifyOptions = {}): Promise<VerificationResult> {
    const checkedAt = this.now();
    const reasons: Reason[] = [];
    const policy = this.options.staleness ?? DEFAULT_STALENESS;
    const snapshotAt = this.chain.snapshotAt;
    const maxSeconds =
      (opts.riskClass !== undefined ? policy.byRiskClass?.[opts.riskClass] : undefined) ??
      policy.defaultMaxSeconds;
    const age = snapshotAt === undefined ? 0 : Math.floor(checkedAt.getTime() / 1000) - snapshotAt;
    // A snapshot dated in the future is as untrustworthy as an old one.
    const stale = snapshotAt !== undefined && (age > maxSeconds || age < 0);
    let asOfLedger = this.chain.source === "offline" ? this.chain.snapshotLedger ?? null : null;
    let cacheKey: string | undefined;
    let cacheRecordHash: string | undefined;
    let cacheRevision = 0;
    const done = (
      extra: Partial<VerificationResult> = {},
      cacheable = false,
    ): VerificationResult => {
      if (stale && (policy.onStale === "fail" || verdictOf(reasons) === "verified")) {
        reasons.push({
          code: "unavailable",
          message: `offline snapshot from ${new Date(snapshotAt * 1000).toISOString()} is older than the ${maxSeconds}s limit`,
        });
      }
      const ordered = [...reasons].sort(
        (a, b) => VERDICTS.indexOf(a.code) - VERDICTS.indexOf(b.code),
      );
      const verdict = verdictOf(reasons);
      const result: VerificationResult = {
        verdict,
        reasons:
          verdict === "verified"
            ? [{ code: "verified", message: "attested by a currently trusted attester" }]
            : ordered,
        checkedAt,
        source: this.chain.source,
        ...extra,
        asOfLedger,
        stale,
        ...(snapshotAt !== undefined ? { staleAsOf: new Date(snapshotAt * 1000) } : {}),
      };
      if (
        cacheable &&
        cacheKey &&
        cacheRecordHash &&
        !stale &&
        asOfLedger !== null &&
        (this.invalidationVersions.get(cacheRecordHash) ?? 0) === cacheRevision
      ) {
        this.verdictCache.set(cacheKey, {
          result,
          cachedAt: checkedAt.getTime(),
          ...(snapshotAt !== undefined ? { snapshotAt } : {}),
          ...(asOfLedger !== null && this.chain.source === "offline"
            ? { snapshotLedger: asOfLedger }
            : {}),
        });
      }
      return result;
    };

    // 1. Parse, and check the claimed network/contract against trust anchors.
    let payload: QrPayload;
    try {
      payload = parseQrPayload(qrPayload);
    } catch (err) {
      const message = err instanceof QrPayloadError ? err.message : String(err);
      reasons.push({ code: "invalid_payload", message });
      return done();
    }
    // 1a. Foreign jurisdiction: delegate to the federation trust-anchor check.
    if (payload.jurisdiction !== undefined && payload.jurisdiction !== this.options.network) {
      const federation = this.options.federation;
      if (!federation) {
        reasons.push({
          code: "untrusted_contract",
          message: `card is for jurisdiction "${payload.jurisdiction}", which this verifier does not federate with`,
        });
        return done({ payload });
      }
      const foreign = await verifyForeignAttestation(federation, payload, {
        now: checkedAt,
        ...(opts.disclosedFields ? { disclosedFields: opts.disclosedFields } : {}),
        ...(opts.maxAgeDays !== undefined ? { maxAgeDays: opts.maxAgeDays } : {}),
      });
      if (!foreign.ok) {
        reasons.push(federationReason(foreign.failure));
        return done({ payload });
      }
      return done({
        payload,
        attestation: foreign.attestation,
        attester: foreign.attester,
        ...(payload.facilityId !== undefined ? { facilityId: payload.facilityId } : {}),
      });
    }

    const trust = this.options.trust[this.options.network];
    if (payload.network !== this.options.network || !trust) {
      reasons.push({
        code: "untrusted_contract",
        message: `card is for network "${payload.network}", verifier trusts "${this.options.network}"`,
      });
      return done({ payload });
    }
    if (payload.contractId !== trust.attestationRegistry) {
      reasons.push({
        code: "untrusted_contract",
        message: `contract ${payload.contractId} is not the trusted attestation registry`,
      });
      return done({ payload });
    }

    // 2. Recompute the commitment from the disclosed data.
    if (opts.disclosedFields) {
      const commitment = await commitV1(opts.disclosedFields);
      if (commitment !== payload.recordHash) {
        reasons.push({
          code: "commitment_mismatch",
          message: "disclosed fields do not hash to the card's record hash",
        });
        return done({ payload });
      }
    }

    cacheKey = JSON.stringify([payload.recordHash, trust.attestationRegistry]);
    cacheRecordHash = payload.recordHash;
    cacheRevision = this.invalidationVersions.get(payload.recordHash) ?? 0;

    if (this.chain.source === "rpc" && this.chain.getLatestLedger) {
      try {
        asOfLedger = await this.chain.getLatestLedger(trust);
      } catch (err) {
        const transportError = classifyError(err);
        reasons.push({
          code: "unavailable",
          message: `ledger freshness read failed (${transportError.kind}): ${transportError.message}`,
        });
        return done({ payload, transportError });
      }
    }

    const cached = this.verdictCache.get(cacheKey);
    if (cached && !stale && cached.result.source === this.chain.source) {
      const onlineMaxAgeMs = (policy.onlineMaxStalenessSeconds ?? 60) * 1000;
      const cacheAgeMs = checkedAt.getTime() - cached.cachedAt;
      const fresh =
        this.chain.source === "offline"
          ? cached.snapshotAt === snapshotAt && cached.snapshotLedger === asOfLedger
          : cacheAgeMs >= 0 &&
            cacheAgeMs <= onlineMaxAgeMs &&
            (asOfLedger === null ||
              cached.result.asOfLedger === null ||
              asOfLedger >= cached.result.asOfLedger);
      if (fresh) {
        return {
          ...cached.result,
          checkedAt,
          reasons: [...cached.result.reasons],
          stale: false,
        };
      }
    }

    // 3-4. Read the attestation, the attester's *current* status, quorum,
    // dispute overlay, and status-list revocation.
    let history: OnChainAttestation[];
    let latest: OnChainAttestation | null;
    let revoked = false;
    let attesterState: AttesterState | null = null;
    let quorum: QuorumStatus | null = null;
    let disputed = false;
    let statusList: StatusListCheck | null = null;
    let statusListEpoch: number | undefined;
    try {
      [latest, history] = await Promise.all([
        this.chain.getAttestation(trust, payload.recordHash, call),
        this.chain.getAttestationHistory(trust, payload.recordHash, call),
      ]);
      if (!latest) {
        revoked = (await this.chain.isRevoked?.(trust, payload.recordHash, call)) ?? false;
      } else {
        // Read the active root first, then the segment for that same epoch, so
        // the pair is consistent even if a publish lands in between.
        const activeRoot = await (this.chain.getStatusListRoot?.(trust) ?? Promise.resolve(null));
        const epoch = activeRoot?.epoch;
        [attesterState, quorum, disputed, statusList] = await Promise.all([
          this.chain.getAttesterStatus(trust, latest.attester),
          this.chain.getQuorumStatus?.(trust, payload.recordHash) ?? Promise.resolve(null),
          this.chain.isDisputed?.(trust, payload.recordHash) ?? Promise.resolve(false),
          this.chain.checkStatusList?.(trust, payload.recordHash, epoch) ?? Promise.resolve(null),
        ]);
        if (statusList) {
          // A segment that does not belong to the root we trust cannot be
          // used to prove revocation; treat the mismatch as unavailable.
          if (
            statusList.epoch !== undefined &&
            epoch !== undefined &&
            statusList.epoch !== epoch
          ) {
            reasons.push({
              code: "unavailable",
              message: `status list segment is for epoch ${statusList.epoch}, active root is epoch ${epoch}`,
            });
            return done({ payload });
          }
          statusListEpoch = statusList.epoch ?? epoch;
        }
      }
    } catch (err) {
      // Archived entries are a distinct state: the record may well exist and be
      // valid, it just needs its footprint restored before it can be read.
      // Reporting this as `unavailable` (or worse, `not_found`) misleads the
      // responder, so surface it explicitly.
      if (isArchivedError(err)) {
        reasons.push({
          code: "archived",
          message:
            "the on-chain entry is archived (TTL lapsed) and must be restored before it can be verified",
        });
        return done({ payload });
      }
      const transportError = classifyError(err);
      reasons.push({
        code: "unavailable",
        message: `chain read failed (${transportError.kind}): ${transportError.message}`,
      });
      return done({ payload, transportError });
    }

    const statusListResult = statusList
      ? {
          revoked: statusList.revoked,
          version: statusList.version,
          ...(statusListEpoch !== undefined ? { epoch: statusListEpoch } : {}),
        }
      : undefined;

    if (!latest) {
      reasons.push(
        revoked
          ? { code: "revoked", message: "the attestation was revoked" }
          : { code: "not_found", message: "no attestation for this record" },
      );
      return done({ payload, ...(statusListResult ? { statusList: statusListResult } : {}) }, true);
    }

    // Status-list revocation is authoritative for bulk revocation; a revoked
    // bit means the record must not be reported as verified. Revocation is
    // monotonic across epochs: only an explicit, event-emitting unrevoke on
    // chain clears a bit, so a cleared bit here is trusted as-is.
    if (statusList?.revoked) {
      reasons.push({
        code: "revoked",
        message: "the record is revoked per the status list",
      });
    }

    // 4b. Facility trust: if the attestation was scoped to a facility, read its
    // current status and evaluate the deactivation semantics. The portable
    // facility ID is carried through from the card or the on-chain record.
    const facilityId = payload.facilityId ?? latest.facilityId;
    let facilityState: FacilityState | null = null;
    if (facilityId !== undefined) {
      try {
        facilityState = (await this.chain.getFacilityStatus?.(trust, facilityId)) ?? null;
      } catch (err) {
        const transportError = classifyError(err);
        reasons.push({
          code: "unavailable",
          message: `facility read failed (${transportError.kind}): ${transportError.message}`,
        });
        return done({ payload, transportError });
      }
    }

    // 5. Supersession, attester status, and age.
    if (payload.attestedAt !== undefined && latest.timestamp > payload.attestedAt) {
      reasons.push({
        code: "superseded",
        message: `card shows the attestation from ${payload.attestedAt}, a newer one exists from ${latest.timestamp}`,
      });
    }
    if (!attesterState) {
      reasons.push({ code: "attester_removed", message: `${latest.attester} is not allowlisted` });
    } else if (attesterState.suspended) {
      reasons.push({ code: "attester_suspended", message: `${latest.attester} is suspended` });
    }
    if (opts.maxAgeDays !== undefined) {
      const nowSeconds = BigInt(Math.floor(checkedAt.getTime() / 1000));
      const maxAge = BigInt(Math.floor(opts.maxAgeDays)) * DAY_SECONDS;
      if (nowSeconds - latest.timestamp > maxAge) {
        reasons.push({
          code: "expired",
          message: `attestation is older than ${opts.maxAgeDays} days`,
        });
      }
    }

    // 5a. Facility deactivation semantics (mirrors the Rust model).
    if (facilityState) {
      const facilityReason = facilityTrustReason(facilityState, latest.timestamp);
      if (facilityReason) reasons.push(facilityReason);
    }

    // 5b. Quorum: a record class may require N distinct attesters. Only the
    // aggregate count is surfaced; individual co-attesters stay private.
    if (quorum && !quorum.satisfied) {
      reasons.push({
        code: "quorum_not_met",
        message: `record requires ${quorum.required} distinct attesters, has ${quorum.count}`,
      });
    }

    // 5c. Patient dispute overlay: verifiers must surface, never suppress.
    if (disputed) {
      reasons.push({
        code: "disputed",
        message:
          "the patient disputed this record; do not rely on it until a health worker reviews and resolves the concern",
      });
    }

    // 6. UI-ready result.
    return done({
      payload,
      attestation: { ...latest, attestedAt: new Date(Number(latest.timestamp) * 1000) },
      attester: {
        address: latest.attester,
        status: !attesterState ? "removed" : attesterState.suspended ? "suspended" : "active",
        ...(attesterState?.region ? { region: attesterState.region } : {}),
      },
      ...(facilityId !== undefined ? { facilityId } : {}),
      ...(facilityState
        ? {
            facility: {
              facilityId: facilityState.facilityId,
              active: facilityState.active,
              ...(facilityState.deactivationReason !== undefined
                ? { deactivationReason: facilityState.deactivationReason }
                : {}),
              ...(facilityState.deactivatedAt !== undefined
                ? { deactivatedAt: Number(facilityState.deactivatedAt) }
                : {}),
            },
          }
        : {}),
      ...(quorum
        ? {
            quorum: {
              distinctAttesters: quorum.count,
              required: quorum.required,
              satisfied: quorum.satisfied,
            },
          }
        : {}),
      ...(disputed ? { disputed: true } : {}),
      ...(statusListResult ? { statusList: statusListResult } : {}),
    }, true);
  }
}