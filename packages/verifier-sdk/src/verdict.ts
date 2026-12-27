/**
 * Every verdict the SDK can return. The set is finite and closed: a UI can
 * switch over it exhaustively. Only `"verified"` means the card may be
 * shown as trusted. Order is precedence: when several checks fail, the
 * earliest one here is the verdict (all failures are still in `reasons`).
 * From `not_found` on, the order is the `precedence` list of
 * docs/specs/verification-model.json; test/model.test.ts enforces it.
 */
export const VERDICTS = [
  "invalid_payload",
  "untrusted_contract",
  "commitment_mismatch",
  "unavailable",
  "archived",
  "not_found",
  "revoked",
  "attester_removed",
  "facility_untrusted",
  "expired",
  "attester_suspended",
  "superseded",
  "disputed",
  "quorum_not_met",
  "verified",
] as const;

export type Verdict = (typeof VERDICTS)[number];

/**
 * One-line technical meaning of each verdict. For responder-facing,
 * localized, plain-language text use `localizeVerdict` (./i18n.ts).
 */
export const VERDICT_DESCRIPTIONS: Record<Verdict, string> = {
  invalid_payload: "The QR code is not a valid Lafiya card payload.",
  untrusted_contract:
    "The card points to a network or contract that is not in the trusted list.",
  commitment_mismatch: "The disclosed record does not match the card's record hash.",
  unavailable: "The attestation could not be checked (network or RPC failure).",
  archived:
    "The attestation is archived because its TTL lapsed; it must be restored before it can be verified.",
  revoked: "The attestation for this record was revoked by the registry admin.",
  not_found: "No attestation exists for this record.",
  superseded: "A newer attestation exists for this record than the one on the card.",
  attester_removed: "The attesting health worker is no longer on the allowlist.",
  attester_suspended: "The attesting health worker is currently suspended.",
  facility_untrusted:
    "The attesting facility was deactivated for fraud; attestations made before that are untrusted.",
  expired: "The attestation is older than the maximum accepted age.",
  disputed:
    "The patient has flagged this attestation as disputed; treat the data as contested.",
  quorum_not_met:
    "The record requires more independent attesters than have co-attested so far.",
  verified: "Attested by a currently trusted health worker.",
};

/**
 * Why a facility was deactivated. Mirrors the on-chain `deactivation_reason`
 * code. `fraud` is the only reason that invalidates attestations made before
 * deactivation; `closed` and `licence_lapsed` leave them valid.
 */
export const FACILITY_DEACTIVATION_REASONS = [
  "closed",
  "licence_lapsed",
  "fraud",
] as const;

export type FacilityDeactivationReason =
  (typeof FACILITY_DEACTIVATION_REASONS)[number];

/**
 * Facility status as observed at verification time. `deactivatedAt` is the
 * ledger timestamp of deactivation (seconds); `reason` is absent while active.
 */
export interface FacilityStatus {
  active: boolean;
  reason?: FacilityDeactivationReason;
  deactivatedAt?: number;
}

/**
 * Whether an attestation made at `attestedAt` is invalidated by the facility's
 * deactivation. Only `fraud` invalidates, and only attestations made at or
 * before the deactivation timestamp. Mirrors the Rust model.
 */
export function facilityInvalidatesAttestation(
  status: FacilityStatus | undefined,
  attestedAt: number,
): boolean {
  if (!status || status.active) return false;
  if (status.reason !== "fraud") return false;
  if (status.deactivatedAt === undefined) return false;
  return attestedAt <= status.deactivatedAt;
}

/** A single problem (or, for `verified`, the success) behind a verdict. */
export interface Reason {
  code: Verdict;
  message: string;
}

/**
 * Stable, documented reason codes for the explanation trace. These strings are
 * part of the public contract: they never change meaning and are never
 * renamed. They mirror `Reason` in `crates/lafiya-verification-model`.
 */
export const REASON_CODES = [
  "invalid_payload",
  "untrusted_network",
  "untrusted_contract",
  "commitment_mismatch",
  "attestation_read_failed",
  "attestation_missing",
  "revoked",
  "attester_status_read_failed",
  "compromise_window",
  "attester_removed",
  "age_exceeds_policy",
  "attester_suspended",
  "superseded",
  "disputed",
  "quorum_not_met",
  "stale_snapshot",
  "verified",
] as const;

export type ReasonCode = (typeof REASON_CODES)[number];

/** One step of the explanation trace. Redacted: codes and hashes only. */
export interface TraceStep {
  /** Stable reason code (see {@link REASON_CODES}). */
  code: ReasonCode;
  /** Which check produced this step, e.g. `"commitment"`. */
  check: string;
  /** `"pass"` when the check succeeded, `"fail"` when it produced a reason. */
  outcome: "pass" | "fail";
  /** Hex digest of the inputs to the check; never the inputs themselves. */
  inputHash?: string;
}

/** Pick the highest-precedence verdict among `reasons` (`verified` if none). */
export function verdictOf(reasons: readonly Reason[]): Verdict {
  let best: Verdict = "verified";
  for (const r of reasons) {
    if (VERDICTS.indexOf(r.code) < VERDICTS.indexOf(best)) best = r.code;
  }
  return best;
}
