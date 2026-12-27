/**
 * Signed, verifiable offline trust snapshots (issue #913).
 *
 * A snapshot pins the attester set a verifier trusts for a network at a given
 * ledger, together with the ledger hash and an expiry. It is signed by an
 * operator key published in `stellar.toml` (`LAFIYA_SNAPSHOT_SIGNER`), so an
 * offline verifier can check both the signature and the freshness of the
 * snapshot without any network access.
 */
import { canonical, sha256Hex } from "./snapshot.js";
import { TrustError } from "./trust.js";

/** Bump when the signed snapshot layout changes. */
export const TRUST_SNAPSHOT_SCHEMA = 1;

export class TrustSnapshotError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "TrustSnapshotError";
  }
}

/** One attester entry in the snapshot's attester set. */
export interface TrustSnapshotAttester {
  /** Attester address (G... ed25519). */
  address: string;
  /** Optional region code the attester is authorised for. */
  region?: string;
  /** Whether the attester is suspended at the snapshot ledger. */
  suspended: boolean;
}

/**
 * A signed offline trust snapshot. `signature` is a hex-encoded ed25519
 * signature by `signer` over `canonicalTrustSnapshotPayload(snapshot)`.
 */
export interface TrustSnapshot {
  schema: number;
  /** Network the snapshot applies to (`testnet`, `mainnet`, ...). */
  network: string;
  /** Ledger the attester set was read at. */
  ledger: number;
  /** Hex-encoded hash of the ledger at `ledger`. */
  ledgerHash: string;
  /** ISO-8601 instant after which the snapshot must be rejected. */
  expiresAt: string;
  /** Attester set, sorted by address. */
  attesters: TrustSnapshotAttester[];
  /** Optional Merkle root over the attester set (hex). */
  merkleRoot?: string;
  /** Operator public key (G... ed25519) that signed the snapshot. */
  signer: string;
  /** Hex-encoded ed25519 signature over the canonical payload. */
  signature: string;
}

/** Deterministic JSON of the snapshot fields covered by the signature. */
export function canonicalTrustSnapshotPayload(s: TrustSnapshot): string {
  const { signature: _sig, ...signed } = s;
  return canonical(signed);
}

/** Hash of the snapshot body (everything but `signature`). */
export function trustSnapshotHash(s: TrustSnapshot): Promise<string> {
  return sha256Hex(canonicalTrustSnapshotPayload(s));
}

export interface VerifyTrustSnapshotOptions {
  /** Operator public key(s) published in `stellar.toml`. */
  operatorKeys: string[];
  /** Injectable clock for tests. Defaults to `new Date()`. */
  now?: () => Date;
  /** When set, the snapshot's ledger hash must equal this checkpoint hash. */
  checkpointLedgerHash?: string;
  /** When set, the snapshot's ledger must be at least this ledger. */
  minLedger?: number;
}

const ED25519_PUBLIC_KEY = /^G[A-Z2-7]{55}$/;
const HEX = /^[0-9a-fA-F]+$/;

/**
 * Verify a trust snapshot: schema, expiry, operator signature, and (optionally)
 * the ledger hash against a light-client checkpoint. Throws
 * {@link TrustSnapshotError} on any failure.
 */
export async function verifyTrustSnapshot(
  snapshot: TrustSnapshot,
  opts: VerifyTrustSnapshotOptions,
): Promise<TrustSnapshot> {
  if (snapshot.schema !== TRUST_SNAPSHOT_SCHEMA) {
    throw new TrustSnapshotError(`unsupported trust snapshot schema ${snapshot.schema}`);
  }
  if (!Number.isSafeInteger(snapshot.ledger) || snapshot.ledger < 0) {
    throw new TrustSnapshotError(`invalid ledger ${snapshot.ledger}`);
  }
  if (!HEX.test(snapshot.ledgerHash ?? "")) {
    throw new TrustSnapshotError("ledgerHash must be hex");
  }
  const expires = Date.parse(snapshot.expiresAt);
  if (Number.isNaN(expires)) {
    throw new TrustSnapshotError(`invalid expiresAt ${snapshot.expiresAt}`);
  }
  const now = (opts.now ?? (() => new Date()))().getTime();
  if (now > expires) {
    throw new TrustSnapshotError(`trust snapshot expired at ${snapshot.expiresAt}`);
  }
  if (opts.minLedger !== undefined && snapshot.ledger < opts.minLedger) {
    throw new TrustSnapshotError(
      `trust snapshot ledger ${snapshot.ledger} is behind checkpoint ${opts.minLedger}`,
    );
  }
  if (
    opts.checkpointLedgerHash !== undefined &&
    snapshot.ledgerHash.toLowerCase() !== opts.checkpointLedgerHash.toLowerCase()
  ) {
    throw new TrustSnapshotError("trust snapshot ledger hash does not match checkpoint");
  }
  if (!ED25519_PUBLIC_KEY.test(snapshot.signer ?? "")) {
    throw new TrustSnapshotError("trust snapshot signer must be a G... public key");
  }
  if (!opts.operatorKeys.includes(snapshot.signer)) {
    throw new TrustSnapshotError("trust snapshot signer is not a published operator key");
  }
  if (!(await verifyEd25519(snapshot.signer, canonicalTrustSnapshotPayload(snapshot), snapshot.signature))) {
    throw new TrustSnapshotError("trust snapshot signature is invalid");
  }
  return snapshot;
}

/** Verify an ed25519 signature over a UTF-8 payload. */
async function verifyEd25519(signer: string, payload: string, signatureHex: string): Promise<boolean> {
  if (!HEX.test(signatureHex ?? "") || signatureHex.length % 2 !== 0) return false;
  const sig = new Uint8Array(signatureHex.length / 2);
  for (let i = 0; i < sig.length; i++) sig[i] = parseInt(signatureHex.slice(i * 2, i * 2 + 2), 16);
  try {
    const { StrKey, Keypair } = await import("@stellar/stellar-sdk");
    const raw = StrKey.decodeEd25519PublicKey(signer);
    const kp = Keypair.fromPublicKey(signer);
    return (
      (kp as unknown as { verify: (d: Uint8Array, s: Uint8Array) => boolean }).verify(
        new TextEncoder().encode(payload),
        sig,
      ) && raw.length === 32
    );
  } catch {
    return false;
  }
}

/** Read the operator snapshot key(s) published in a SEP-1 `stellar.toml`. */
export function snapshotOperatorKeysFromToml(toml: string): string[] {
  const keys: string[] = [];
  for (const line of toml.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (trimmed.startsWith("[")) break;
    const m = /^LAFIYA_SNAPSHOT_SIGNER\s*=\s*"([^"]*)"/.exec(trimmed);
    if (m && ED25519_PUBLIC_KEY.test(m[1])) keys.push(m[1]);
  }
  if (keys.length === 0) {
    throw new TrustError("stellar.toml publishes no LAFIYA_SNAPSHOT_SIGNER");
  }
  return keys;
}
