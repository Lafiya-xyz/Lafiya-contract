import { rpc } from "@stellar/stellar-sdk";
import { Client as AttestationClient } from "@lafiya/attestation-registry";
import { Client as AttesterClient } from "@lafiya/attester-registry";
import { Client as StatusListClient } from "@lafiya/status-list";
import { bytesToHex, hexToBytes } from "./bytes.js";
import type { AttesterState, ChainReader, OnChainAttestation } from "./chain.js";
import {
  callWithPolicy,
  DEFAULT_RETRY,
  DEFAULT_TIMEOUT_MS,
  type CallOptions,
  type RetryPolicy,
} from "./transport.js";
import type { NetworkTrust } from "./trust.js";

/**
 * Raised when a read touches a persistent entry whose TTL has lapsed and which
 * must be restored (via `RestoreFootprintOp` or protocol auto-restore) before
 * it can be read. Callers should surface this as a distinct `archived` state
 * rather than treating the entry as absent or unverified.
 */
export class ArchivedEntryError extends Error {
  readonly code = "ARCHIVED" as const;
  /** Ledger keys (base64 XDR) reported in the simulation restore preamble. */
  readonly restorePreamble: RestorePreamble;

  constructor(message: string, restorePreamble: RestorePreamble) {
    super(message);
    this.name = "ArchivedEntryError";
    this.restorePreamble = restorePreamble;
  }
}

/** The restore footprint reported by simulation for archived entries. */
export interface RestorePreamble {
  /** Base64-encoded `SorobanTransactionData` XDR carrying the restore footprint. */
  transactionData: string;
  /** Minimum resource fee (in stroops) required to submit the restore transaction. */
  minResourceFee: string;
}

/** Narrows an unknown error to an {@link ArchivedEntryError}. */
export function isArchivedEntryError(err: unknown): err is ArchivedEntryError {
  return err instanceof ArchivedEntryError;
}

/**
 * Detects a `restorePreamble` in a Soroban RPC simulation response or error.
 * Returns the parsed preamble, or `null` when the response carries none.
 */
export function detectRestorePreamble(response: unknown): RestorePreamble | null {
  if (!response || typeof response !== "object") return null;
  const candidate = response as {
    restorePreamble?: { transactionData?: unknown; minResourceFee?: unknown } | null;
    error?: unknown;
  };
  const preamble = candidate.restorePreamble;
  if (preamble && typeof preamble === "object") {
    const transactionData = preamble.transactionData;
    const minResourceFee = preamble.minResourceFee;
    if (typeof transactionData === "string" && transactionData.length > 0) {
      return {
        transactionData,
        minResourceFee:
          typeof minResourceFee === "string"
            ? minResourceFee
            : typeof minResourceFee === "number"
              ? String(minResourceFee)
              : "0",
      };
    }
  }
  if (candidate.error) return detectRestorePreamble(candidate.error);
  return null;
}

/** A versioned status-list segment as stored on-chain. */
export interface StatusListSegment {
  /** Segment index within the status list. */
  index: number;
  /** Monotonic version of this segment's contents. */
  version: number;
  /** Raw bitstring bytes for the segment. */
  bits: Uint8Array;
}

/** A signed commitment over the status-list root. */
export interface StatusListRoot {
  /** Monotonic version of the signed root. */
  version: number;
  /** Root commitment (hex-encoded) over all segment commitments. */
  root: string;
  /** Ledger timestamp at which the root was signed. */
  timestamp: bigint;
  /** Signature over the root commitment. */
  signature: string;
}

/** Reads contract state over Soroban RPC through the generated bindings. */
export class BindingsChainReader implements ChainReader {
  readonly source = "rpc" as const;

  constructor(private readonly options: BindingsChainReaderOptions = {}) {}

  async getLatestLedger(trust: NetworkTrust): Promise<number> {
    const server = new rpc.Server(trust.rpcUrl);
    return (await server.getLatestLedger()).sequence;
  }

  private clientOptions(trust: NetworkTrust, contractId: string) {
    return {
      contractId,
      networkPassphrase: trust.networkPassphrase,
      rpcUrl: trust.rpcUrl,
      allowHttp: this.options.allowHttp,
    };
  }

  private read<T>(fn: () => Promise<T>, opts: CallOptions = {}): Promise<T> {
    return callWithPolicy(
      async () => {
        try {
          return await fn();
        } catch (err) {
          const preamble = detectRestorePreamble(err);
          if (preamble) {
            throw new ArchivedEntryError(
              "entry is archived and must be restored before it can be read",
              preamble,
            );
          }
          throw err;
        }
      },
      {
        signal: opts.signal,
        timeoutMs: opts.timeoutMs ?? this.options.timeoutMs ?? DEFAULT_TIMEOUT_MS,
        retry: this.options.retry ?? DEFAULT_RETRY,
        idempotent: true,
      },
    );
  }

  async getAttestation(trust: NetworkTrust, recordHash: string, opts?: CallOptions) {
    const client = new AttestationClient(this.clientOptions(trust, trust.attestationRegistry));
    const tx = await this.read(
      () => client.get_attestation({ record_hash: recordHashArg(recordHash) }),
      opts,
    );
    const preamble = detectRestorePreamble(tx);
    if (preamble) {
      throw new ArchivedEntryError(
        "attestation is archived and must be restored before it can be read",
        preamble,
      );
    }
    return tx.result ? toAttestation(tx.result) : null;
  }

  async getAttestationHistory(trust: NetworkTrust, recordHash: string, opts?: CallOptions) {
    const client = new AttestationClient(this.clientOptions(trust, trust.attestationRegistry));
    const tx = await this.read(
      () => client.get_attestation_history({ record_hash: recordHashArg(recordHash) }),
      opts,
    );
    const preamble = detectRestorePreamble(tx);
    if (preamble) {
      throw new ArchivedEntryError(
        "attestation history is archived and must be restored before it can be read",
        preamble,
      );
    }
    return tx.result.map(toAttestation);
  }

  async getAttesterStatus(
    trust: NetworkTrust,
    attester: string,
    opts?: CallOptions,
  ): Promise<AttesterState | null> {
    const client = new AttesterClient(this.clientOptions(trust, trust.attesterRegistry));
    const tx = await this.read(() => client.get_attester_status({ attester }), opts);
    const preamble = detectRestorePreamble(tx);
    if (preamble) {
      throw new ArchivedEntryError(
        "attester info is archived and must be restored before it can be read",
        preamble,
      );
    }
    const status = tx.result;
    if (!status) return null;
    return {
      suspended: status.suspended,
      ...(status.info.region ? { region: String(status.info.region) } : {}),
    };
  }

  async getStatusListRoot(trust: NetworkTrust): Promise<StatusListRoot | null> {
    const client = new StatusListClient(this.clientOptions(trust, trust.statusList));
    const tx = await client.get_root();
    const preamble = detectRestorePreamble(tx);
    if (preamble) {
      throw new ArchivedEntryError(
        "status list root is archived and must be restored before it can be read",
        preamble,
      );
    }
    const root = tx.result;
    if (!root) return null;
    return {
      version: Number(root.version),
      root: bytesToHex(Uint8Array.from(root.root)),
      timestamp: BigInt(root.timestamp),
      signature: bytesToHex(Uint8Array.from(root.signature)),
    };
  }

  async getStatusListSegment(trust: NetworkTrust, index: number): Promise<StatusListSegment | null> {
    const client = new StatusListClient(this.clientOptions(trust, trust.statusList));
    const tx = await client.get_segment({ index });
    const preamble = detectRestorePreamble(tx);
    if (preamble) {
      throw new ArchivedEntryError(
        "status list segment is archived and must be restored before it can be read",
        preamble,
      );
    }
    const segment = tx.result;
    if (!segment) return null;
    return {
      index: Number(segment.index),
      version: Number(segment.version),
      bits: Uint8Array.from(segment.bits),
    };
  }
}

type RecordHashArg = Parameters<AttestationClient["get_attestation"]>[0]["record_hash"];

/**
 * The bindings type `BytesN` arguments as `Buffer`, but the contract spec
 * encoder accepts any `Uint8Array`. Passing one keeps the `buffer` polyfill
 * out of this package's dependencies.
 */
function recordHashArg(hex: string): RecordHashArg {
  return hexToBytes(hex) as unknown as RecordHashArg;
}

function toAttestation(a: { attester: string; timestamp: bigint | number }): OnChainAttestation {
  return { attester: a.attester, timestamp: BigInt(a.timestamp) };
}
