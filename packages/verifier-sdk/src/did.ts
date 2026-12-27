/**
 * DID resolution for attesters (ADR-0013,
 * `docs/specs/did-method-lafiya-pkh.md`). The document follows from the
 * Stellar address alone; the metadata (deactivation, rotation, identity) is
 * read from `attester-registry`.
 */
import { contract } from "@lafiya/attester-registry";
import { bytesToHex } from "./bytes.js";
import type { NetworkTrust, TrustAnchors } from "./trust.js";

export const DID_CONTENT_TYPE = "application/did+ld+json";

/** An attester's on-chain status, as far as DID resolution is concerned. */
export type DidAttesterStatus = "active" | "suspended" | "inactive" | "removed" | "rotated";

/** What `attester-registry` stores about one address. */
export interface DidChainState {
  /** `get_attester_status`; `null` when the address is not on the allowlist. */
  status: { suspended: boolean; active: boolean } | null;
  /** `get_attester_rotation`: the address this one was rotated to. */
  rotatedTo: string | null;
  /** Whether `get_attester_trust_revoked_after` is set, as it is on removal. */
  trustRevoked: boolean;
  /** `get_identity_key`, hex: stable across key rotations. */
  identityKey: string | null;
}

/** The chain reads DID resolution needs. */
export interface DidChainReader {
  getDidState(trust: NetworkTrust, address: string): Promise<DidChainState>;
}

export interface DidDocument {
  "@context": string[];
  id: string;
  verificationMethod: Array<{
    id: string;
    type: "Ed25519VerificationKey2020";
    controller: string;
    publicKeyMultibase: string;
  }>;
  assertionMethod: string[];
  authentication: string[];
}

/** Error codes from W3C DID Resolution, section 11. */
export type DidResolutionErrorCode =
  | "invalidDid"
  | "methodNotSupported"
  | "notFound"
  | "internalError";

/** A W3C DID resolution result. */
export interface DidResolutionResult {
  didResolutionMetadata: {
    contentType?: typeof DID_CONTENT_TYPE;
    error?: DidResolutionErrorCode;
  };
  didDocument: DidDocument | null;
  didDocumentMetadata: {
    /** True unless the attester may currently issue credentials. */
    deactivated?: boolean;
    /** The Stellar address (the key) this DID version is bound to. */
    versionId?: string;
    /** The successor address, when the attester rotated its key. */
    nextVersionId?: string;
    status?: DidAttesterStatus;
    identityKey?: string;
  };
}

export interface ResolveDidOptions {
  trustAnchors: TrustAnchors;
  /** Network for the legacy `did:pkh:eip155:stellar` form, which names none. */
  network?: string;
  /** Defaults to {@link BindingsDidReader}. */
  reader?: DidChainReader;
}

const DID_LAFIYA = /^did:lafiya:pkh:([a-z0-9-]+):(G[A-Z2-7]{55})$/;
const DID_PKH_STELLAR = /^did:pkh:eip155:stellar:(G[A-Z2-7]{55})$/;

/** The Stellar address a supported DID names, or `null`. */
export function didAddress(did: string): string | null {
  return DID_LAFIYA.exec(did)?.[2] ?? DID_PKH_STELLAR.exec(did)?.[1] ?? null;
}

/**
 * Resolve an attester DID. Never throws: failures are reported as
 * `didResolutionMetadata.error`, with a `null` document.
 */
export async function resolveDid(
  did: string,
  options: ResolveDidOptions,
): Promise<DidResolutionResult> {
  const address = didAddress(did);
  if (!address) {
    if (!/^did:[a-z0-9]+:.+$/.test(did)) return failure("invalidDid");
    const ours = did.startsWith("did:lafiya:pkh:") || did.startsWith("did:pkh:eip155:stellar:");
    return failure(ours ? "invalidDid" : "methodNotSupported");
  }
  const key = decodeAccount(address);
  if (!key) return failure("invalidDid");

  const network = DID_LAFIYA.exec(did)?.[1] ?? options.network;
  const trust =
    network !== undefined && Object.hasOwn(options.trustAnchors, network)
      ? options.trustAnchors[network]
      : undefined;
  if (!trust) return failure("notFound");

  let state: DidChainState;
  try {
    state = await (options.reader ?? new BindingsDidReader()).getDidState(trust, address);
  } catch {
    return failure("internalError");
  }
  const status = statusOf(state);
  if (!status) return failure("notFound");

  return {
    didResolutionMetadata: { contentType: DID_CONTENT_TYPE },
    didDocument: didDocument(did, key),
    didDocumentMetadata: {
      deactivated: status !== "active",
      versionId: address,
      ...(status === "rotated" && state.rotatedTo ? { nextVersionId: state.rotatedTo } : {}),
      status,
      ...(state.identityKey ? { identityKey: state.identityKey } : {}),
    },
  };
}

/** `null` when the registry has never seen the address. */
function statusOf(state: DidChainState): DidAttesterStatus | null {
  // An address that was rotated away and later re-enrolled is live again, so
  // its current entry wins over the old rotation record.
  if (state.status) {
    if (state.status.suspended) return "suspended";
    return state.status.active ? "active" : "inactive";
  }
  if (state.rotatedTo) return "rotated";
  return state.trustRevoked ? "removed" : null;
}

function failure(error: DidResolutionErrorCode): DidResolutionResult {
  return { didResolutionMetadata: { error }, didDocument: null, didDocumentMetadata: {} };
}

function didDocument(did: string, key: Uint8Array): DidDocument {
  const keyId = `${did}#key-1`;
  // Multicodec prefix for an Ed25519 public key, required by the key type.
  const prefixed = new Uint8Array([0xed, 0x01, ...key]);
  return {
    "@context": [
      "https://www.w3.org/ns/did/v1",
      "https://w3id.org/security/suites/ed25519-2020/v1",
    ],
    id: did,
    verificationMethod: [
      {
        id: keyId,
        type: "Ed25519VerificationKey2020",
        controller: did,
        publicKeyMultibase: `z${base58(prefixed)}`,
      },
    ],
    assertionMethod: [keyId],
    authentication: [keyId],
  };
}

const BASE32 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const BASE58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const ACCOUNT_VERSION_BYTE = 6 << 3;

/** The Ed25519 key in a `G...` strkey, or `null` if its checksum is wrong. */
function decodeAccount(address: string): Uint8Array | null {
  const bytes: number[] = [];
  let buffer = 0;
  let bits = 0;
  for (const char of address) {
    buffer = (buffer << 5) | BASE32.indexOf(char);
    bits += 5;
    if (bits >= 8) {
      bits -= 8;
      bytes.push((buffer >> bits) & 0xff);
      buffer &= (1 << bits) - 1;
    }
  }
  const payload = bytes.slice(0, 33);
  const checksum = crc16(payload);
  if (
    bytes.length !== 35 ||
    bytes[0] !== ACCOUNT_VERSION_BYTE ||
    bytes[33] !== (checksum & 0xff) ||
    bytes[34] !== checksum >> 8
  ) {
    return null;
  }
  return Uint8Array.from(payload.slice(1));
}

/** CRC16-XModem, as strkeys use it. */
function crc16(bytes: number[]): number {
  let crc = 0;
  for (const byte of bytes) {
    crc ^= byte << 8;
    for (let i = 0; i < 8; i++) {
      crc = (crc & 0x8000 ? (crc << 1) ^ 0x1021 : crc << 1) & 0xffff;
    }
  }
  return crc;
}

function base58(bytes: Uint8Array): string {
  let value = BigInt(`0x${bytesToHex(bytes)}`);
  let out = "";
  while (value > 0n) {
    out = BASE58.charAt(Number(value % 58n)) + out;
    value /= 58n;
  }
  for (const byte of bytes) {
    if (byte !== 0) break;
    out = `1${out}`;
  }
  return out;
}

/** The registry views DID resolution calls. */
interface DidRegistryViews {
  get_attester_status(args: { attester: string }): Promise<{
    result?: { suspended: boolean; status: { tag: string } } | null;
  }>;
  get_attester_rotation(args: { attester: string }): Promise<{ result?: string | null }>;
  get_attester_trust_revoked_after(args: { attester: string }): Promise<{ result?: bigint | null }>;
  get_identity_key(args: { attester: string }): Promise<{ result?: Uint8Array | null }>;
}

/**
 * Reads DID state over Soroban RPC. The client is built from the interface of
 * the deployed contract because the generated bindings do not include
 * `get_attester_rotation` yet.
 */
export class BindingsDidReader implements DidChainReader {
  constructor(private readonly options: { allowHttp?: boolean } = {}) {}

  async getDidState(trust: NetworkTrust, address: string): Promise<DidChainState> {
    const client = (await contract.Client.from({
      contractId: trust.attesterRegistry,
      networkPassphrase: trust.networkPassphrase,
      rpcUrl: trust.rpcUrl,
      allowHttp: this.options.allowHttp,
    })) as unknown as DidRegistryViews;
    const args = { attester: address };
    const [status, rotation, revokedAfter, identity] = await Promise.all([
      client.get_attester_status(args),
      client.get_attester_rotation(args),
      client.get_attester_trust_revoked_after(args),
      client.get_identity_key(args),
    ]);
    return {
      status: status.result
        ? { suspended: status.result.suspended, active: status.result.status.tag === "Active" }
        : null,
      rotatedTo: rotation.result ?? null,
      trustRevoked: revokedAfter.result !== undefined && revokedAfter.result !== null,
      identityKey: identity.result ? bytesToHex(Uint8Array.from(identity.result)) : null,
    };
  }
}
