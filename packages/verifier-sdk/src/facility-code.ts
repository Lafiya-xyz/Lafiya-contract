/**
 * Normalization and hashing of external facility codes, as specified in
 * `docs/specs/facility-identifiers.md`. Twin of
 * `crates/lafiya-cli/src/facility_code.rs`; both are pinned by
 * `docs/specs/vectors/facility-code-vectors.json`.
 */
import { bytesToHex } from "./bytes.js";

const DOMAIN = "lafiya.facility.v1";
const MAX_CODE_LENGTH = 64;
const CODE = /^[A-Z0-9]+(?:[-/][A-Z0-9]+)*$/;
const JURISDICTION = /^[A-Z]{2}(?:-[A-Z0-9]{1,3})?$/;

/** Input that has no normalized form. */
export class FacilityCodeError extends Error {
  override name = "FacilityCodeError";
}

/** NFKC, drop ASCII whitespace, require ASCII, uppercase. */
function fold(label: string, raw: string): string {
  const folded = raw.normalize("NFKC").replace(/[\t-\r ]/g, "");
  // Checked before uppercasing: "ß".toUpperCase() is the ASCII string "SS".
  if ([...folded].some((c) => c.charCodeAt(0) > 0x7f)) {
    throw new FacilityCodeError(`${label} contains characters outside ASCII`);
  }
  return folded.toUpperCase();
}

function checkCode(label: string, code: string): string {
  if (code.length > MAX_CODE_LENGTH) {
    throw new FacilityCodeError(`${label} is longer than ${MAX_CODE_LENGTH} characters`);
  }
  if (!CODE.test(code)) {
    throw new FacilityCodeError(
      `${label} must be letters and digits separated by single "-" or "/"`,
    );
  }
  return code;
}

/** Normalize a jurisdiction to `CC` or `CC-SSS`. */
export function normalizeJurisdiction(raw: string): string {
  const value = fold("jurisdiction", raw);
  if (!JURISDICTION.test(value)) {
    throw new FacilityCodeError("jurisdiction is not an ISO 3166 code such as NG or NG-LA");
  }
  return value;
}

/** Normalize an issuing authority, e.g. `FMOH`. */
export function normalizeIssuingAuthority(raw: string): string {
  return checkCode("authority", fold("authority", raw));
}

/**
 * Normalize a facility code. The country prefix of `jurisdiction` is removed
 * from the code because it is hashed separately.
 */
export function normalizeFacilityCode(jurisdiction: string, raw: string): string {
  const prefix = `${normalizeJurisdiction(jurisdiction).slice(0, 2)}-`;
  let code = fold("facility code", raw);
  while (code.startsWith(prefix)) code = code.slice(prefix.length);
  return checkCode("facility code", code);
}

/**
 * Normalize the inputs and compute the contract's `hash_external_code`,
 * hex-encoded, for `get_facility_by_external_code`.
 */
export async function hashExternalCode(jurisdiction: string, code: string): Promise<string> {
  const country = normalizeJurisdiction(jurisdiction).slice(0, 2);
  const preimage = new TextEncoder().encode(
    `${DOMAIN}\u0001${country}\u0000${normalizeFacilityCode(jurisdiction, code)}`,
  );
  const digest = await globalThis.crypto.subtle.digest("SHA-256", preimage);
  return bytesToHex(new Uint8Array(digest));
}
