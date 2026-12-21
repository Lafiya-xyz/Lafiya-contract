# Verify a Lafiya card end-to-end in 15 minutes

This tutorial is for hospital and EMS app developers who want to check a
scanned Lafiya card without reading the ADRs first. You will install the
verifier SDK, decode a card, verify it, interpret the verdict, and handle
offline mode.

The reference guide is [verifier-sdk.md](../verifier-sdk.md). This page is
the task-oriented path through it.

**Language:** the SDK is TypeScript (`@lafiya/verifier`). A Rust verifier is
not published yet. For Rust, use the `lafiya-qr` and
`lafiya-verification-model` crates as the reference for the QR format and the
verdict rules.

## Before you start

- Node.js `^20.19.0` or `>=22.12.0` (Node 21.x and 22.0 to 22.11 are not supported).
- A QR scanner that returns the card's text (`lafiya:v1?...`).
- The card's network (`testnet` for the sandbox) and the trust anchors for
  that network (step 3 explains where they come from).

The steps below are mirrored by
[`packages/verifier-sdk/test/tutorial.test.ts`](../../packages/verifier-sdk/test/tutorial.test.ts),
which runs offline in the SDK's test suite. The snippets are not extracted
from that file, so when you change one, change the other.

## 1. Install the SDK

```bash
npm install @lafiya/verifier
```

Both ESM (`import`) and CommonJS (`require`) entry points are shipped.

## 2. Decode a card

A card carries the network, the contract it points to, and the record hash.
Decoding does not trust any of them yet.

```ts
import { parseQrPayload } from "@lafiya/verifier";

const payload = parseQrPayload(scannedText); // throws QrPayloadError if malformed
console.log(payload.network, payload.recordHash);
```

To build a sample card for your own tests, use `encodeQrPayload`:

```ts
import { encodeQrPayload } from "@lafiya/verifier";

const qrText = encodeQrPayload({
  network: "testnet",
  contractId: "C...", // the attestation registry contract on that network
  recordHash, // 64 hex characters, see commitV1 below
  attestedAt: 1758758400n, // optional, unix seconds
});
```

## 3. Verify on testnet

The SDK never trusts a contract ID just because the card names it. You
supply the trust anchors, and a card naming any other network or contract
returns `untrusted_contract`.

Trust anchors come from one of two places:

- **Explicit configuration**, for a sandbox or a pinned deployment:

  ```ts
  import { loadTrustAnchors } from "@lafiya/verifier";

  const trust = await loadTrustAnchors({
    config: {
      testnet: {
        networkPassphrase: "Test SDF Network ; September 2015",
        rpcUrl: "https://soroban-testnet.stellar.org",
        attestationRegistry: "C...", // from docs/deployments for the sandbox
        attesterRegistry: "C...",
      },
    },
  });
  ```

- **SEP-1 discovery**, for a published issuer: pass `{ domain, network, rpcUrl }`
  and the SDK reads `NETWORK_PASSPHRASE`, `LAFIYA_ATTESTATION_REGISTRY` and
  `LAFIYA_ATTESTER_REGISTRY` from the domain's `stellar.toml`.

Invalid anchors throw `TrustError` at load time, not at verify time.

To verify the card, you also need the disclosed fields. These are the record
fields the responder is shown, in schema order. The SDK recomputes the
commitment from them and compares it with the card's record hash.

```ts
import { commitV1, LafiyaVerifier, type FieldValue } from "@lafiya/verifier";

const verifier = new LafiyaVerifier({ network: "testnet", trust });
const result = await verifier.verifyCard(scannedText, {
  disclosedFields, // FieldValue[] from the card, salt included
  maxAgeDays: 365,
});
```

`verifyCard` never throws. Every failure becomes a verdict.

To check the commitment yourself, for example in a test fixture:

```ts
const recordHash = await commitV1(disclosedFields); // 64 hex characters
```

## 4. Interpret the verdict

`result.verdict` is one of a closed set of values, listed in precedence order
in `VERDICTS`. When several checks fail, the highest-precedence verdict is
returned, and every failure is in `result.reasons`.

**Only `verified` means the card may be shown as trusted.** Switch on the
verdict exhaustively so a new verdict cannot slip through:

```ts
import { VERDICT_DESCRIPTIONS, type Verdict } from "@lafiya/verifier";

function show(result: { verdict: Verdict }) {
  return {
    trusted: result.verdict === "verified",
    text: VERDICT_DESCRIPTIONS[result.verdict],
  };
}
```

For responder-facing, localized wording, pass the verdict to
`localizeVerdict(verdict, locale)` instead of `VERDICT_DESCRIPTIONS`.

The table below groups the verdicts you will meet most often. The full
definitions are in [verifier-sdk.md](../verifier-sdk.md) and the
[verdict UX guidelines](verdict-ux-guidelines.md).

| Verdict | What it means for the responder |
|---|---|
| `verified` | Attested by a currently trusted health worker. Safe to show as trusted. |
| `commitment_mismatch` | The disclosed record does not match the card. Do not use the data. |
| `untrusted_contract` | The card points somewhere this app does not trust. Check the network and anchors. |
| `invalid_payload` | Not a Lafiya card. |
| `revoked` | The registry admin revoked the attestation. |
| `disputed` | The patient flagged the record. Treat the data as contested. |
| `attester_suspended` / `attester_removed` | The attesting health worker is no longer trusted. |
| `expired` | Older than `maxAgeDays`. Ask for a fresh verification. |
| `not_found` | No attestation exists for this record. |
| `quorum_not_met` | The record needs more independent attesters. |
| `unavailable` | The check could not be completed. This is not a negative result. See troubleshooting. |

Show `unavailable` as "could not check right now", not as "invalid".

## 5. Handle offline mode

Responders are often in places with no connectivity. Use a snapshot bundle
instead of RPC. A bundle holds the attestations and attester states at one
ledger, and the SDK verifies against it with no network access.

```ts
import { LafiyaVerifier, OfflineChainReader, type OfflineBundle } from "@lafiya/verifier";

const bundle: OfflineBundle = {
  network: "testnet",
  snapshotAt: 1758758400, // unix seconds when the snapshot was taken
  attestations: {
    [recordHash]: [{ attester: "G...", timestamp: "1758672000" }],
  },
  attesters: { ["G..."]: { suspended: false } },
  revoked: [],
};

const offline = new LafiyaVerifier({
  network: "testnet",
  trust,
  chain: new OfflineChainReader(bundle),
});
const result = await offline.verifyCard(scannedText, { disclosedFields });
// result.source === "offline"; result.staleAsOf is the snapshot time
```

Two rules apply:

- **Staleness.** By default a snapshot older than 24 hours returns
  `unavailable`. Set `staleness` on the verifier, or pass `riskClass` per call,
  to change this. The policy is described in the
  [verifier SDK reference](../verifier-sdk.md#offline-mode).
- **Persistence.** Use `SnapshotCache` with `FileSnapshotStore` (Node) or
  `IndexedDbSnapshotStore` (browsers) to keep the last good snapshot between
  app launches. The cache refuses ledger rollbacks.

## Troubleshooting

Failed reads reject with a `TransportError` and surface on the result as
`unavailable`, with the cause in `result.transportError`. Use
`result.transportError.kind` to decide what to tell the user.

| Symptom | `kind` / cause | What to do |
|---|---|---|
| `unavailable`, `kind: "network"` | Connection refused or reset, DNS failure, HTTP 5xx or 429. | Retry later, or fall back to an offline snapshot. Reads are retried twice automatically. |
| `unavailable`, `kind: "timeout"` | No answer within the per-attempt deadline (default 10 s). | Raise the deadline on the RPC reader on a slow link (see [verifier-sdk.md](../verifier-sdk.md#cancellation-timeouts-and-retries)), or switch RPC provider. |
| `unavailable`, `kind: "not_found"` | HTTP 404: the RPC URL or contract ID does not exist. | Check `rpcUrl` and the contract IDs against `docs/deployments`. A missing attestation is `not_found`, not this. |
| `unavailable`, `kind: "protocol"` | The server answered with something unusable, or a simulation error. | Check the RPC is on the same network as the card. Do not retry automatically. |
| `unavailable`, `kind: "untrusted"` | Plain HTTP without `allowHttp`. | Use an `https://` RPC URL. |
| `unavailable`, `kind: "aborted"` | Your `AbortSignal` fired. | Expected when the screen closes. Not a failure. |
| `unavailable` in offline mode | The snapshot is older than the staleness limit. | Download a fresh snapshot when connected. |
| `untrusted_contract` | The network or contract on the card is not in your anchors. | Confirm you loaded the right network. Never add a contract just because a card names it. |
| `TrustError` at load time | Missing `networkPassphrase` or `rpcUrl`, or a contract ID that is not a `C...` address. | Fix the trust configuration. Nothing is verified until this loads. |
| `commitment_mismatch` | The disclosed fields do not hash to the card's record hash. | Check that `disclosedFields` are in schema order and include the salt. |

If you can reproduce a result on testnet but not in production, compare the
`network`, contract IDs and `source` in the result first. Those three
explain most differences.

## Next steps

- [Verifier SDK reference](../verifier-sdk.md): status lists, router resolution, cancellation details.
- [Responder verdict UX guidelines](verdict-ux-guidelines.md): how to present each verdict.
- [Local sandbox](../../sandbox/README.md): run a local network to test against.
- [Event schemas](../events.md) and [error codes](../error-codes.md) for on-chain details.
