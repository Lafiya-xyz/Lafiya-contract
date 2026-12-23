/**
 * Status-list integrity (docs/specs/status-list-integrity.md): recompute the
 * Merkle root from downloaded segments and compare it with the on-chain root.
 * Matches `attestation-registry`'s `status_list` module; uses WebCrypto.
 */
import { bytesToHex, hexToBytes } from "./bytes.js";

/** Most segments one root may cover, as enforced by the contract. */
export const MAX_STATUS_LIST_SEGMENTS = 32;

const NODE_PREFIX = 0x01;

export type StatusListErrorCode = "invalid_input" | "commitment_mismatch" | "root_mismatch";

export class StatusListError extends Error {
  constructor(
    readonly code: StatusListErrorCode,
    message: string,
  ) {
    super(message);
    this.name = "StatusListError";
  }
}

/** One step of an inclusion proof, from the leaf towards the root. */
export interface InclusionStep {
  /** Sibling hash (hex). */
  hash: string;
  /** Whether the sibling is the left input of the parent node. */
  left: boolean;
}

export type InclusionProof = readonly InclusionStep[];

async function sha256(bytes: Uint8Array): Promise<Uint8Array> {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", new Uint8Array(bytes)));
}

function node(left: Uint8Array, right: Uint8Array): Promise<Uint8Array> {
  const preimage = new Uint8Array(65);
  preimage[0] = NODE_PREFIX;
  preimage.set(left, 1);
  preimage.set(right, 33);
  return sha256(preimage);
}

function hash32(hex: string): Uint8Array {
  if (!/^[0-9a-f]{64}$/i.test(hex)) {
    throw new StatusListError("invalid_input", "expected a 32-byte hex hash");
  }
  return hexToBytes(hex);
}

async function nextLevel(level: Uint8Array[]): Promise<Uint8Array[]> {
  const next: Uint8Array[] = [];
  for (let i = 0; i < level.length; i += 2) {
    const right = level[i + 1];
    next.push(right ? await node(level[i]!, right) : level[i]!);
  }
  return next;
}

/** `sha256(be32(index) || segment)`: the commitment published on-chain. */
export async function statusListCommitment(index: number, segment: Uint8Array): Promise<string> {
  if (!Number.isInteger(index) || index < 0 || index >= MAX_STATUS_LIST_SEGMENTS) {
    throw new StatusListError("invalid_input", `segment index ${index} is out of range`);
  }
  const preimage = new Uint8Array(4 + segment.length);
  new DataView(preimage.buffer).setUint32(0, index);
  preimage.set(segment, 4);
  return bytesToHex(await sha256(preimage));
}

function leaves(commitments: readonly string[]): Uint8Array[] {
  if (commitments.length === 0 || commitments.length > MAX_STATUS_LIST_SEGMENTS) {
    throw new StatusListError("invalid_input", "a root covers between 1 and 32 segments");
  }
  return commitments.map(hash32);
}

/** Merkle root (hex) over all segment commitments, in index order. */
export async function statusListRoot(commitments: readonly string[]): Promise<string> {
  let level = leaves(commitments);
  while (level.length > 1) level = await nextLevel(level);
  return bytesToHex(level[0]!);
}

/** Inclusion proof for segment `index`. */
export async function proveInclusion(
  commitments: readonly string[],
  index: number,
): Promise<InclusionProof> {
  let level = leaves(commitments);
  if (!Number.isInteger(index) || index < 0 || index >= level.length) {
    throw new StatusListError("invalid_input", `segment index ${index} is out of range`);
  }
  const proof: InclusionStep[] = [];
  for (let i = index; level.length > 1; i >>= 1) {
    const sibling = level[i ^ 1];
    if (sibling) proof.push({ hash: bytesToHex(sibling), left: (i & 1) === 1 });
    level = await nextLevel(level);
  }
  return proof;
}

/** Whether `segment` is segment `index` of the list committed to by `root`. */
export async function verifyInclusion(
  index: number,
  segment: Uint8Array,
  proof: InclusionProof,
  root: string,
): Promise<boolean> {
  let hash = hexToBytes(await statusListCommitment(index, segment));
  for (const step of proof) {
    const sibling = hash32(step.hash);
    hash = step.left ? await node(sibling, hash) : await node(hash, sibling);
  }
  return bytesToHex(hash) === root.toLowerCase();
}

/**
 * Check a full download: every segment must match its on-chain commitment
 * (when given) and together they must hash to `root`. Throws
 * {@link StatusListError}; do not use the segments for revocation if it does.
 */
export async function verifyStatusList(input: {
  /** Segment bytes in index order, starting at 0. */
  segments: readonly Uint8Array[];
  /** On-chain commitments (hex), to name the segment that disagrees. */
  commitments?: readonly string[];
  /** On-chain root (hex). */
  root: string;
}): Promise<void> {
  const actual = await Promise.all(input.segments.map((s, i) => statusListCommitment(i, s)));
  const expected = input.commitments;
  if (expected) {
    if (expected.length !== actual.length) {
      throw new StatusListError(
        "commitment_mismatch",
        `got ${actual.length} segments for ${expected.length} commitments`,
      );
    }
    const bad = actual.findIndex((c, i) => c !== expected[i]!.toLowerCase());
    if (bad !== -1) {
      throw new StatusListError("commitment_mismatch", `segment ${bad} does not match its commitment`);
    }
  }
  if ((await statusListRoot(actual)) !== input.root.toLowerCase()) {
    throw new StatusListError("root_mismatch", "segments do not hash to the published root");
  }
}
