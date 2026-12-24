import { expect, it } from "vitest";
import { readQuorum } from "../src/transport.js";

const policy = { n: 3, k: 2 };
const source = (id: string, value: boolean, head = 20) => ({
  id,
  latest: async () => head,
  read: async (ledger: number) => ({ ledger, value }),
});

it("rejects a lying verifier at the same ledger", async () => {
  await expect(readQuorum([source("a", false), source("b", false), source("c", true)], policy))
    .rejects.toThrow("Inconsistent");
});

it("pins the fastest providers and ignores a stale minority", async () => {
  const a = source("a", true, 22);
  a.read = async ledger => ({ ledger, value: ledger === 20 });
  await expect(readQuorum([a, source("b", true), source("c", false, 4)], policy))
    .resolves.toBe(true);
});

it("never counts the same provider twice", async () => {
  const p = source("a", true);
  await expect(readQuorum([p, p, source("b", false)], policy)).rejects.toThrow(RangeError);
});
