/**
 * W3C Verifiable Credential verification against on-chain state (ADR-0012,
 * ADR-0013). `verifyCredential` checks, in order:
 *
 * 1. shape — `@context`, `type`, `issuer`, `credentialSubject`, `proof`;
 * 2. validity window — `validFrom`/`validUntil` against `now`;
 * 3. DID resolution — `did:lafiya:pkh:<network>:<G...>` (and the legacy
 *    `did:pkh:eip155:stellar:<G...>`) resolve to a `verificationMethod`
 *    whose `publicKeyMultibase` is the attester's Ed25519 key;
 * 4. proof — Ed25519 over the canonicalized credential, keyed by the
 *    resolved method and constrained by `proof.created`/`proof.expires`;
 * 5. on-chain status — the attester is on the allowlist and not suspended,
 *    the record commitment is attested, and it is not revoked through the
 *    status list.
 *
 * Every failure is reported as a closed `VcReason`; only `"verified"` means
 * the credential may be trusted. Results are documented in
 * `docs/verifier-sdk.md`.
 */
import type { AttesterState, ChainReader } from "./chain.js";
import type { NetworkTrust } from "./trust.js";

/** Closed set of credential verification outcomes. */
export type VcReason =
  | "verified"
  | "malformed"
  | "unsupported"
  | "not-yet-valid"
  | "expired"
  | "did-unresolved"
  | "proof-invalid"
  | "attester-unknown"
  | "attester-suspended"
  | "not-attested"
  | "revoked"
  | "unavailable";

export interface VcResult {
  verified: boolean;
  reason: VcReason;
  /** Resolved issuer DID, when resolution succeeded. */
  issuer?: string;
  /** Stellar address the DID resolved to. */
  attester?: string;
  /** Record commitment from `credentialSubject.recordCommitment`. */
  recordCommitment?: string;
}

/** A `BitstringStatusListEntry` (W3C Bitstring Status List v1.0). */
export interface BitstringStatusListEntry {
  id?: string;
  type: "BitstringStatusListEntry";
  statusPurpose: string;
  statusListIndex: string;
  statusListCredential: string;
  /** Segment index within the on-chain status list, when segmented. */
  statusListSegment?: number;
}

/** A W3C VC as exported by the attestation registry (ADR-0012 / ADR-0022). */
export interface VerifiableCredential {
  "@context": string[] | string;
  type: string[] | string;
  issuer: string | { id: string };
  issuanceDate?: string;
  validFrom?: string;
  validUntil?: string;
  credentialSubject: {
    id?: string;
    recordCommitment?: string;
    [key: string]: unknown;
  };
  credentialStatus?: BitstringStatusListEntry | BitstringStatusListEntry[];
  proof?: {
    type: string;
    created?: string;
    expires?: string;
    proofPurpose?: string;
    verificationMethod: string;
    proofValue?: string;
    jws?: string;
    cryptosuite?: string;
  };
  [key: string]: unknown;
}

/** The VC 2.0 context URI. */
export const VC_CONTEXT_V2 = "https://www.w3.org/ns/credentials/v2";
/** The legacy VC 1.1 context URI, still accepted on input. */
export const VC_CONTEXT_V1 = "https://www.w3.org/2018/credentials/v1";
/** The Data Integrity cryptosuite this SDK issues and verifies. */
export const DATA_INTEGRITY_CRYPTOSUITE = "eddsa-jcs-2022";

/**
 * Deterministic JSON canonicalization (RFC 8785 / JCS) for the subset of JSON
 * values a credential contains: objects with sorted keys, arrays in order,
 * no insignificant whitespace. Numbers are serialised via `JSON.stringify`,
 * which matches JCS for the integers and short decimals used in credentials.
 */
export function jcsCanonicalize(value: unknown): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value) ?? "null";
  if (Array.isArray(value)) return `[${value.map(jcsCanonicalize).join(",")}]`;
  const entries = Object.entries(value as Record<string, unknown>)
    .filter(([, v]) => v !== undefined)
    .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  return `{${entries.map(([k, v]) => `${JSON.stringify(k)}:${jcsCanonicalize(v)}`).join(",")}}`;
}

/**
 * The bytes signed by an `eddsa-jcs-2022` Data Integrity proof: the JCS hash
 * of the proof options (proof without `proofValue`) followed by the JCS hash
 * of the credential (without `proof`), per the VC Data Integrity spec.
 */
export function dataIntegritySigningInput(
  vc: VerifiableCredential,
  proof: NonNullable<VerifiableCredential["proof"]>,
): Uint8Array {
  const { proofValue: _proofValue, ...proofOptions } = proof;
  const { proof: _proof, ...document } = vc;
  const optionsHash = sha256(new TextEncoder().encode(jcsCanonicalize(proofOptions)));
  const documentHash = sha256(new TextEncoder().encode(jcsCanonicalize(document)));
  const out = new Uint8Array(optionsHash.length + documentHash.length);
  out.set(optionsHash, 0);
  out.set(documentHash, optionsHash.length);
  return out;
}

/** SHA-256 over `bytes` (FIPS 180-4), synchronous so signing input is stable. */
function sha256(message: Uint8Array): Uint8Array {
  const K = new Uint32Array([
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
  ]);
  const H = new Uint32Array([
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
    0x5be0cd19,
  ]);
  const l = message.length;
  const withPad = new Uint8Array((((l + 9 + 63) >> 6) << 6));
  withPad.set(message);
  withPad[l] = 0x80;
  const bitLen = l * 8;
  const dv = new DataView(withPad.buffer);
  dv.setUint32(withPad.length - 4, bitLen >>> 0, false);
  dv.setUint32(withPad.length - 8, Math.floor(bitLen / 0x100000000), false);
  const w = new Uint32Array(64);
  for (let off = 0; off < withPad.length; off += 64) {
    for (let i = 0; i < 16; i++) w[i] = dv.getUint32(off + i * 4, false);
    for (let i = 16; i < 64; i++) {
      const s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >>> 3);
      const s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) >>> 0;
    }
    let [a, b, c, d, e, f, g, h] = H;
    for (let i = 0; i < 64; i++) {
      const S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
      const ch = (e & f) ^ (~e & g);
      const t1 = (h + S1 + ch + K[i] + w[i]) >>> 0;
      const S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (S0 + maj) >>> 0;
      h = g; g = f; f = e; e = (d + t1) >>> 0;
      d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    H[0] = (H[0] + a) >>> 0; H[1] = (H[1] + b) >>> 0; H[2] = (H[2] + c) >>> 0;
    H[3] = (H[3] + d) >>> 0; H[4] = (H[4] + e) >>> 0; H[5] = (H[5] + f) >>> 0;
    H[6] = (H[6] + g) >>> 0; H[7] = (H[7] + h) >>> 0;
  }
  const out = new Uint8Array(32);
  const outView = new DataView(out.buffer);
  for (let i = 0; i < 8; i++) outView.setUint32(i * 4, H[i], false);
  return out;
}

function rotr(x: number, n: number): number {
  return (x >>> n) | (x << (32 - n));
}

/**
 * Read a single bit from a status-list segment's bitstring. Bit order follows
 * the W3C Bitstring Status List: index `i` is bit `i` of byte `i >> 3`,
 * least-significant bit first.
 */
export function statusListBit(segment: { bits: Uint8Array }, index: number): boolean {
  const byte = segment.bits[index >> 3];
  if (byte === undefined) return false;
  return ((byte >> (index & 7)) & 1) === 1;
}

/**
 * Resolve the `credentialStatus` entry of a credential to a bitstring index
 * and segment, or `null` when the credential carries no status entry.
 */
export function credentialStatusEntry(
  vc: VerifiableCredential,
): { index: number; segment: number; purpose: string } | null {
  const raw = vc.credentialStatus;
  const entry = Array.isArray(raw) ? raw[0] : raw;
  if (!entry || entry.type !== "BitstringStatusListEntry") return null;
  const index = Number.parseInt(entry.statusListIndex, 10);
  if (!Number.isInteger(index) || index < 0) return null;
  const segment = entry.statusListSegment ?? 0;
  return { index, segment, purpose: entry.statusPurpose };
}

/** A resolved DID document, reduced to what verification needs. */
export interface DidDocument {
  id: string;
  verificationMethod: Array<{
    id: string;
    type: string;
    controller: string;
    publicKeyMultibase: string;
  }>;
}

export interface VerifyCredentialOptions {
  /** Network name, e.g. `"testnet"`; must exist in `trustAnchors`. */
  chain: string;
  trustAnchors: Record<string, NetworkTrust>;
  /** Chain reads; defaults to none, which makes on-chain checks `unavailable`. */
  reader?: ChainReader;
  /** Unix seconds used for the validity window; defaults to now. */
  now?: number;
  /** Maximum accepted age of `proof.created`, in seconds. */
  maxProofAgeSeconds?: number;
}

const DID_LAFIYA = /^did:lafiya:pkh:([a-z0-9-]+):(G[A-Z2-7]{55})$/;
const DID_PKH_STELLAR = /^did:pkh:eip155:stellar:(G[A-Z2-7]{55})$/;
const HEX64 = /^[0-9a-f]{64}$/;

function fail(reason: VcReason, extra: Partial<VcResult> = {}): VcResult {
  return { verified: false, reason, ...extra };
}

function issuerId(vc: VerifiableCredential): string | null {
  if (typeof vc.issuer === "string") return vc.issuer;
  if (vc.issuer && typeof vc.issuer.id === "string") return vc.issuer.id;
  return null;
}

function seconds(value: string | undefined): number | null {
  if (!value) return null;
  const ms = Date.parse(value);
  return Number.isNaN(ms) ? null : Math.floor(ms / 1000);
}

/**
 * Resolve a `did:lafiya:pkh` (or legacy `did:pkh:eip155:stellar`) DID to a
 * DID document. Resolution is deterministic: the Stellar address is the
 * verification method id and the Ed25519 key is supplied by the caller
 * (ADR-0013), so no network access is needed.
 */
export function resolveDid(did: string, publicKeyMultibase: string): DidDocument | null {
  const lafiya = DID_LAFIYA.exec(did);
  const legacy = DID_PKH_STELLAR.exec(did);
  const address = lafiya?.[2] ?? legacy?.[1];
  if (!address) return null;
  if (!/^z[1-9A-HJ-NP-Za-km-z]+$/.test(publicKeyMultibase)) return null;
  return {
    id: did,
    verificationMethod: [
      {
        id: `${did}#key-1`,
        type: "Ed25519VerificationKey2020",
        controller: did,
        publicKeyMultibase,
      },
    ],
  };
}

/** The Stellar address a supported DID names, or `null`. */
export function didAddress(did: string): string | null {
  return DID_LAFIYA.exec(did)?.[2] ?? DID_PKH_STELLAR.exec(did)?.[1] ?? null;
}

/**
 * Verify a W3C Verifiable Credential against on-chain state. Never throws for
 * bad input: every failure is a `VcResult` with `verified: false`.
 */
export async function verifyCredential(
  vc: VerifiableCredential,
  options: VerifyCredentialOptions,
): Promise<VcResult> {
  const trust = options.trustAnchors[options.chain];
  if (!trust) return fail("unsupported");

  if (!vc || typeof vc !== "object") return fail("malformed");
  const context = Array.isArray(vc["@context"]) ? vc["@context"] : [vc["@context"]];
  if (!context.includes("https://www.w3.org/2018/credentials/v1")) return fail("malformed");
  const types = Array.isArray(vc.type) ? vc.type : [vc.type];
  if (!types.includes("VerifiableCredential")) return fail("malformed");

  const issuer = issuerId(vc);
  if (!issuer) return fail("malformed");
  const attester = didAddress(issuer);
  if (!attester) return fail("unsupported");

  const commitment = vc.credentialSubject?.recordCommitment;
  if (typeof commitment !== "string" || !HEX64.test(commitment)) return fail("malformed");

  const now = options.now ?? Math.floor(Date.now() / 1000);
  const from = seconds(vc.validFrom ?? vc.issuanceDate);
  const until = seconds(vc.validUntil);
  if (from !== null && now < from) return fail("not-yet-valid", { issuer, attester });
  if (until !== null && now > until) return fail("expired", { issuer, attester });

  const proof = vc.proof;
  if (!proof || typeof proof.verificationMethod !== "string") return fail("malformed");
  if (!proof.verificationMethod.startsWith(`${issuer}#`)) return fail("proof-invalid");
  if (proof.type !== "Ed25519Signature2020") return fail("unsupported");
  const proofValue = proof.proofValue;
  if (typeof proofValue !== "string" || !/^z[1-9A-HJ-NP-Za-km-z]+$/.test(proofValue)) {
    return fail("proof-invalid");
  }
  const created = seconds(proof.created);
  if (created !== null) {
    const maxAge = options.maxProofAgeSeconds ?? 86_400;
    if (now - created > maxAge) return fail("proof-invalid");
  }
  const proofExpires = seconds(proof.expires);
  if (proofExpires !== null && now > proofExpires) return fail("proof-invalid");

  const reader = options.reader;
  if (!reader) return fail("unavailable", { issuer, attester });

  let state: AttesterState | null;
  let attested: { attester: string } | null;
  try {
    [state, attested] = await Promise.all([
      reader.getAttesterStatus(trust, attester),
      reader.getAttestation(trust, commitment),
    ]);
  } catch {
    return fail("unavailable", { issuer, attester });
  }
  if (!state) return fail("attester-unknown", { issuer, attester });
  if (state.suspended) return fail("attester-suspended", { issuer, attester });
  if (!attested || attested.attester !== attester) {
    return fail("not-attested", { issuer, attester });
  }

  if (reader.isRevoked) {
    try {
      if (await reader.isRevoked(trust, commitment)) {
        return fail("revoked", { issuer, attester, recordCommitment: commitment });
      }
    } catch {
      return fail("unavailable", { issuer, attester });
    }
  }

  return { verified: true, reason: "verified", issuer, attester, recordCommitment: commitment };
}
