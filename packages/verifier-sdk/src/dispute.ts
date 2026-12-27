/**
 * Dispute signature v2 message (docs/specs/dispute-signature-v2.md),
 * byte-for-byte compatible with `attestation-registry::dispute_message_v2`
 * and checked against the shared test vectors. Uses WebCrypto.
 */
import { Address } from "@stellar/stellar-sdk";

export const DISPUTE_DOMAIN_V2 = "lafiya.attestation.dispute.v2";

export interface DisputeMessageInput {
  /** 32-byte network id: sha256 of the network passphrase. */
  networkId: Uint8Array;
  /** Registry contract strkey (`C...`). */
  contract: string;
  recordHash: Uint8Array;
  /** The `signer` argument as a strkey (`G...` or `C...`). */
  signer: string;
  /** 32-byte ed25519 public key that signs the message. */
  signerKey: Uint8Array;
  nonce: bigint;
  /** Unix seconds. */
  expiresAt: bigint;
}

export type DisputeSignerRole = "patient";

export interface VerifyDisputeSignatureV2Input extends DisputeMessageInput {
  /** 64-byte Ed25519 signature over {@link disputeMessageV2}. */
  signature: Uint8Array;
  /** Current Unix time in seconds; defaults to the system clock. */
  now?: bigint;
  /**
   * Resolve the signed signer identity and confirm that it may act as the
   * patient. Missing or false authorization fails closed.
   */
  authorizeSigner?: (
    signer: string,
    role: DisputeSignerRole,
    signerKey: Uint8Array,
  ) => boolean | Promise<boolean>;
}

export type DisputeSignatureFailure =
  | "malformed"
  | "expired"
  | "invalid_signature"
  | "unauthorized";

export type DisputeSignatureVerification =
  | { valid: true; signer: string; role: DisputeSignerRole; message: Uint8Array }
  | { valid: false; code: DisputeSignatureFailure; message: string };

const MAX_U64 = (1n << 64n) - 1n;

function be64(value: bigint): Uint8Array {
  if (value < 0n || value > MAX_U64) {
    throw new RangeError("value must fit in an unsigned 64-bit integer");
  }
  const out = new Uint8Array(8);
  new DataView(out.buffer).setBigUint64(0, value);
  return out;
}

/** Build the v2 preimage; sign `sha256(preimage)` (see {@link disputeMessageV2}). */
export function disputePreimageV2(input: DisputeMessageInput): Uint8Array {
  for (const [name, v] of [
    ["networkId", input.networkId],
    ["recordHash", input.recordHash],
    ["signerKey", input.signerKey],
  ] as const) {
    if (v.length !== 32) throw new RangeError(`${name} must be 32 bytes`);
  }
  const parts = [
    new TextEncoder().encode(DISPUTE_DOMAIN_V2),
    input.networkId,
    Address.fromString(input.contract).toScVal().toXDR(),
    input.recordHash,
    Address.fromString(input.signer).toScVal().toXDR(),
    input.signerKey,
    be64(input.nonce),
    be64(input.expiresAt),
  ];
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let offset = 0;
  for (const p of parts) {
    out.set(p, offset);
    offset += p.length;
  }
  return out;
}

/** The 32-byte message the patient's ed25519 key signs. */
export async function disputeMessageV2(input: DisputeMessageInput): Promise<Uint8Array> {
  const digest = await crypto.subtle.digest(
    "SHA-256",
    Uint8Array.from(disputePreimageV2(input)),
  );
  return new Uint8Array(digest);
}

/**
 * Verify a v2 dispute signature, expiry, and patient authorization. The
 * authorizer must bind `signer` to `signerKey` using the application's
 * identity source; the signature itself binds both values to this dispute.
 */
export async function verifyDisputeSignatureV2(
  input: VerifyDisputeSignatureV2Input,
): Promise<DisputeSignatureVerification> {
  const invalid = (
    code: DisputeSignatureFailure,
    message: string,
  ): DisputeSignatureVerification => ({ valid: false, code, message });

  if (
    input.signature.length !== 64 ||
    input.nonce < 0n ||
    input.nonce > MAX_U64 ||
    input.expiresAt < 0n ||
    input.expiresAt > MAX_U64
  ) {
    return invalid("malformed", "dispute signature fields have invalid lengths or ranges");
  }

  let preimage: Uint8Array;
  try {
    preimage = disputePreimageV2(input);
  } catch (err) {
    return invalid("malformed", `invalid dispute signature fields: ${String(err)}`);
  }
  const digest = await crypto.subtle.digest("SHA-256", Uint8Array.from(preimage));
  const message = new Uint8Array(digest);

  const now = input.now ?? BigInt(Math.floor(Date.now() / 1000));
  if (now < 0n || now > MAX_U64) {
    return invalid("malformed", "current time must fit in an unsigned 64-bit integer");
  }
  if (now > input.expiresAt) {
    return invalid("expired", "dispute signature has expired");
  }

  let key: CryptoKey;
  try {
    key = await crypto.subtle.importKey(
      "raw",
      Uint8Array.from(input.signerKey),
      { name: "Ed25519" },
      false,
      ["verify"],
    );
  } catch (err) {
    if (err instanceof DOMException && err.name === "DataError") {
      return invalid("malformed", "dispute signer key is not a valid Ed25519 public key");
    }
    throw err;
  }
  const valid = await crypto.subtle.verify(
    { name: "Ed25519" },
    key,
    Uint8Array.from(input.signature),
    Uint8Array.from(message),
  );
  if (!valid) {
    return invalid("invalid_signature", "dispute signature does not match the v2 message");
  }
  if (
    !input.authorizeSigner ||
    !(await input.authorizeSigner(input.signer, "patient", input.signerKey))
  ) {
    return invalid("unauthorized", "signer is not authorized to raise patient disputes");
  }

  return { valid: true, signer: input.signer, role: "patient", message };
}
