import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import {
  proveInclusion,
  statusListCommitment,
  statusListRoot,
  verifyInclusion,
  verifyStatusList,
} from "../src/status-list.js";

interface Vector {
  name: string;
  segments_hex: string[];
  commitments_hex: string[];
  root_hex: string;
}

const { vectors }: { vectors: Vector[] } = JSON.parse(
  readFileSync(new URL("../../../docs/specs/vectors/status-list-vectors.json", import.meta.url), "utf8"),
);
const bytes = (hex: string) => Uint8Array.from(Buffer.from(hex, "hex"));

describe("status-list integrity vectors", () => {
  for (const v of vectors) {
    it(v.name, async () => {
      const segments = v.segments_hex.map(bytes);
      expect(await Promise.all(segments.map((s, i) => statusListCommitment(i, s)))).toEqual(
        v.commitments_hex,
      );
      expect(await statusListRoot(v.commitments_hex)).toBe(v.root_hex);
      await verifyStatusList({ segments, commitments: v.commitments_hex, root: v.root_hex });
      for (const [i, segment] of segments.entries()) {
        const proof = await proveInclusion(v.commitments_hex, i);
        expect(await verifyInclusion(i, segment, proof, v.root_hex)).toBe(true);
        expect(await verifyInclusion(i, Uint8Array.of(9, 9), proof, v.root_hex)).toBe(false);
      }
    });
  }
});

describe("disagreement is flagged", () => {
  const v = vectors[1]!;
  const segments = v.segments_hex.map(bytes);

  it("tampered segment", async () => {
    await expect(
      verifyStatusList({
        segments: [segments[0]!, Uint8Array.of(0)],
        commitments: v.commitments_hex,
        root: v.root_hex,
      }),
    ).rejects.toMatchObject({ code: "commitment_mismatch" });
  });

  it("stale root, reordered or missing segments", async () => {
    for (const input of [
      { segments, root: vectors[0]!.root_hex },
      { segments: [...segments].reverse(), root: v.root_hex },
      { segments: segments.slice(0, 1), root: v.root_hex },
    ]) {
      await expect(verifyStatusList(input)).rejects.toMatchObject({ code: "root_mismatch" });
    }
  });
});
