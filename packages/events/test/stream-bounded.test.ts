import { xdr } from "@stellar/stellar-sdk";
import { describe, expect, it } from "vitest";
import {
  memoryCursorStore,
  OutOfRetention,
  streamEvents,
  type EventsRpc,
  type RawEvent,
} from "../src/stream.js";

const toid = (ledger: number, tx = 0, operation = 0) =>
  `${((BigInt(ledger) << 32n) | (BigInt(tx) << 12n) | BigInt(operation)).toString().padStart(19, "0")}-0000000000`;

function raw(id: string, ledger: number): RawEvent {
  return {
    id,
    ledger,
    ledgerClosedAt: "2026-12-22T00:00:00Z",
    txHash: "00".repeat(32),
    contractId: "C",
    topic: [
      xdr.ScVal.scvSymbol("attestation_revoked"),
      xdr.ScVal.scvBytes(new Uint8Array(32).fill(0xab)),
    ],
    value: xdr.ScVal.scvMap([]),
  };
}

describe("bounded resumable stream", () => {
  it("rejects page sizes above the configured memory bound", async () => {
    const rpc: EventsRpc = {
      async getEvents() {
        return { events: [], cursor: "", latestLedger: 10, oldestLedger: 1 };
      },
    };
    await expect(
      streamEvents({ rpc, contracts: ["C"], startLedger: 1, pageSize: 1_001 }).next(),
    ).rejects.toThrow("pageSize must be an integer between 1 and 1000");
  });

  it("throws OutOfRetention rather than silently skipping expired cursors", async () => {
    const rpc: EventsRpc = {
      async getEvents() {
        return { events: [], cursor: "", latestLedger: 10, oldestLedger: 5 };
      },
    };
    await expect(
      streamEvents({ rpc, contracts: ["C"], startLedger: 1, follow: false }).next(),
    ).rejects.toBeInstanceOf(OutOfRetention);
  });

  it("persists consumed cursors and deduplicates replayed event identities", async () => {
    const first = raw(toid(3, 1, 0), 3);
    const replay = raw(toid(3, 1, 1), 3);
    const second = raw(toid(3, 2, 0), 3);
    let request = 0;
    const rpc: EventsRpc = {
      async getEvents() {
        request++;
        const events = request === 1 ? [first, replay] : [second];
        return {
          events,
          cursor: events.at(-1)!.id,
          latestLedger: 10,
          oldestLedger: 1,
        };
      },
    };
    const store = memoryCursorStore();
    const stream = streamEvents({
      rpc,
      contracts: ["C"],
      startLedger: 3,
      cursorStore: store,
      pageSize: 2,
      follow: false,
    });

    const a = await stream.next();
    expect(a.value?.cursor).toBe(first.id);
    expect(store.cursor).toBeUndefined();
    const b = await stream.next();
    expect(store.cursor).toBe(replay.id);
    expect(b.value?.cursor).toBe(second.id);
    await stream.return(undefined);
  });
});
