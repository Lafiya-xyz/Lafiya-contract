import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import { type DidChainState, type DidResolutionResult, resolveDid } from "../src/did.js";

interface Vector {
  name: string;
  did: string;
  network?: string;
  /** Registry reads; `null` simulates an RPC failure. */
  state: DidChainState | null;
  expected: DidResolutionResult;
}

const doc: { vectors: Vector[] } = JSON.parse(
  readFileSync(
    new URL("../../../docs/specs/vectors/did/resolution-vectors.json", import.meta.url),
    "utf8",
  ),
);

const trustAnchors = {
  testnet: {
    networkPassphrase: "Test SDF Network ; September 2015",
    rpcUrl: "https://rpc.invalid",
    attestationRegistry: "C1",
    attesterRegistry: "C2",
  },
};

describe("DID resolution vectors", () => {
  for (const v of doc.vectors) {
    it(v.name, async () => {
      const reader = {
        getDidState: async () => {
          if (!v.state) throw new Error("rpc down");
          return v.state;
        },
      };
      expect(await resolveDid(v.did, { trustAnchors, network: v.network, reader })).toEqual(
        v.expected,
      );
    });
  }
});
