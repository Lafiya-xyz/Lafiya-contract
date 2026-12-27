# Verifier SDK (`@lafiya/verifier`)

`packages/verifier-sdk/` is the high-level library a verifier app uses to
check a scanned Lafiya card. It wraps the generated
[TypeScript bindings](typescript-bindings.md) and runs every step in one
place, so consumers cannot get a step subtly wrong:

1. Parse the QR payload and check its network and contract IDs against
   **trust anchors**. A contract ID is never trusted just because the QR
   payload names it.
2. Recompute the LRC-1 record commitment from the disclosed fields and
   compare it with the card's record hash.
3. Read the attestation from `attestation-registry`.
4. Read the attester's **current** status from `attester-registry`
   (ADR-0006).
5. Apply revocation, supersession, and maximum-age rules.
6. Aggregate co-attestations against the record class's quorum policy
   (distinct attesters only) and surface the count and policy result.
7. Surface any patient-initiated `Disputed` overlay for the record.
8. Return a single UI-ready verdict with ordered reasons.

## Usage

```ts
import { LafiyaVerifier, loadTrustAnchors } from "@lafiya/verifier";

const trust = await loadTrustAnchors({
  domain: "lafiya.example",          // publishes /.well-known/stellar.toml
  network: "testnet",
  rpcUrl: "https://soroban-testnet.stellar.org",
});
const verifier = new LafiyaVerifier({ network: "testnet", trust });

const result = await verifier.verifyCard(qrPayload, { disclosedFields, maxAgeDays: 365 });
// { verdict, reasons[], asOfLedger, stale, attestation?, attester?, checkedAt, source }
```

`verifyCard` never throws: RPC and parsing failures become verdicts.

### Resolving attester DIDs

```ts
import { resolveDid } from "@lafiya/verifier";

const { didDocument, didDocumentMetadata, didResolutionMetadata } = await resolveDid(
  "did:lafiya:pkh:testnet:G...",
  { trustAnchors },
);
```

`resolveDid` returns a W3C DID resolution result and never throws. Do not accept
credentials from a DID whose `didDocumentMetadata.deactivated` is true. See the
[method spec](specs/did-method-lafiya-pkh.md).

### Cancellation, timeouts, and retries

Every chain read accepts an `AbortSignal` and a per-call deadline:

```ts
const controller = new AbortController();
const result = await verifier.verifyCard(qrPayload, {
  signal: controller.signal, // e.g. aborted when the user leaves the screen
  timeoutMs: 5_000,          // per read attempt
});
if (result.verdict === "unavailable") console.log(result.transportError?.kind);
```

`BindingsChainReader` defaults to a 10 s per-attempt deadline and retries
**reads** (all of its calls are idempotent simulations) at most twice, with
full-jitter exponential backoff (`random() * min(maxDelayMs, baseDelayMs * 2^n)`,
200 ms base, 2 s cap). Configure both with
`new BindingsChainReader({ timeoutMs, retry: { retries, baseDelayMs, maxDelayMs } })`.
An abort cancels the in-flight attempt and any pending backoff; it is never
retried. `callWithPolicy` is exported for integrators' own calls: it only
retries when `idempotent: true` is passed, so ambiguous writes (where the
first attempt may have landed) are never retried.

Custom `ChainReader` implementations receive the same `{ signal, timeoutMs }`
as the last argument of each read and should honour it.

### Transport error taxonomy

Failed reads reject with a `TransportError` (exported, with
`isTransportError(err, kind?)` and `classifyError(err)`); narrow on `kind`:

| `kind` | Meaning | Retried (idempotent reads) |
|---|---|---|
| `network` | No usable answer: connection refused/reset, DNS, HTTP 5xx or 429. | Yes |
| `timeout` | No answer within `timeoutMs`. | Yes |
| `aborted` | The caller's `AbortSignal` fired. | No |
| `protocol` | The server answered with something unusable: malformed response, simulation/contract error, HTTP 4xx. | No |
| `untrusted` | Refused before sending because the transport is not trusted (plain HTTP without `allowHttp`). | No |

`error.attempts` is the number of attempts made. In `verifyCard` any of these
becomes the `unavailable` verdict, with the error on `result.transportError`.
The SDK's lint (`pnpm lint`, `@typescript-eslint/no-floating-promises` and
`no-misused-promises`) keeps failure paths free of unhandled rejections, and
the fake-timer tests in `test/transport.test.ts` assert none occur.

### Trust anchors

`loadTrustAnchors` accepts either explicit configuration
(`{ config: { testnet: { networkPassphrase, rpcUrl, attestationRegistry, attesterRegistry } } }`)
or SEP-1 discovery, where the home domain's `stellar.toml` publishes
`NETWORK_PASSPHRASE`, `LAFIYA_ATTESTATION_REGISTRY`, and
`LAFIYA_ATTESTER_REGISTRY`. Invalid anchors raise `TrustError`.

### Offline mode

Pass `chain: new OfflineChainReader(bundle)` to verify from a previously
downloaded bundle of attestations and attester states instead of RPC.
Results then report `source: "offline"` and `staleAsOf` (the snapshot's
capture time). Every result reports `asOfLedger` (the captured ledger, or
`null` when the source has no ledger metadata) and `stale`.

Persist bundles with `SnapshotCache` over a pluggable store
(`MemorySnapshotStore`, `FileSnapshotStore` for Node, `IndexedDbSnapshotStore`
for browsers). Each saved snapshot is sealed with a SHA-256 hash chain over the
bundle, ledger, and previous hash (plus an optional publisher signature
checked by `verifySignature`); the cache refuses ledger rollbacks, and
corrupt or unknown-schema records load as a miss.

Freshness is governed by `staleness: { defaultMaxSeconds, byRiskClass,
onlineMaxStalenessSeconds, onStale }`. Offline snapshots default to 24 hours,
with per-risk-class overrides; online cached verdicts default to 60 seconds.
A stale snapshot returns `unavailable` in `"fail"` mode; in `"warn"` mode
negative verdicts are still reported and only a would-be `verified` becomes
`unavailable`. See [Snapshot staleness](specs/verification-model.md#snapshot-staleness).

### Verdict cache and revocation events

The verifier caches results by the trusted `(recordHash, contractId)` pair.
Online entries expire after `onlineMaxStalenessSeconds`; offline entries are
reused only for the same non-stale snapshot. Every cached result retains its
`asOfLedger`. Connect the event stream to invalidate a revoked record on the
same stream tick:

```ts
import { rpc } from "@stellar/stellar-sdk";
import { streamEvents } from "@lafiya/events";

const server = new rpc.Server(trust.testnet.rpcUrl);
const controller = new AbortController();
const watch = verifier.watchRevocations(streamEvents({
  rpc: server,
  contracts: [attestationRegistryId],
  startLedger,
  signal: controller.signal,
}));
watch.catch((error) => reportStreamFailure(error));
```

`watchRevocations` evicts only the matching registry/record entry for
`AttestationRevoked`. Stop the stream by aborting `controller`.

### Router resolution (optional)

`resolveContract(reader, store, routerId, name, { minInterfaceVersion })`
resolves a contract id through the optional stable-address router
([ADR-0033](adr/0033-stable-address-registry-router.md)), remembering the
last-known state and rejecting rollbacks. Direct contract ids in trust anchors
remain supported.

### Status-list sync

For bandwidth-constrained or offline verifiers, revocation can be checked
against the compact bitstring status list instead of per-record RPC calls.
The SDK syncs the list, validates its versioned commitment against the
signed root, and caches it:

```ts
import { StatusListSync } from "@lafiya/verifier";

const sync = new StatusListSync({ network: "testnet", trust });
await sync.refresh();                       // fetch + verify signed root
const revoked = sync.isRevoked(recordHash); // local bitstring lookup
```

`refresh()` throws `TrustError` if the signed root does not match the
fetched segments. Pass `statusList: sync` to `LafiyaVerifier` to use the
cached list for revocation checks; results then report
`source: "status-list"`. The list never reveals record identity — indices
are allocated independently of record hashes — so a status-list hit must
still be confirmed against `attestation-registry` before showing `revoked`
to a user.

#### Epoch-consistent reads

Segments and the root are published under an `epoch: u64`. A root is only
activated once every segment it references is present for that epoch and the
on-chain Merkle root over the segment hashes recomputes, so a verifier can
never observe a segment set that is inconsistent with the root it trusts.

`StatusListSync` always reads `root(epoch)` first and then fetches segments
for **that same epoch**; it never mixes segments from different epochs. The
cached list records the epoch it was built from, and `isRevoked` answers only
from that epoch. If a newer epoch is published mid-refresh, the sync either
completes the new epoch atomically or keeps serving the previous one — it
never returns a half-updated view.

Old epochs stay readable until their retention TTL passes, so in-flight
verifications are not broken by a publish. `sync.epoch` exposes the epoch in
use, and `sync.refresh({ epoch })` can pin a specific (still retained) epoch
for reproducible checks.

Revocation is monotonic across epochs: a bit, once set, cannot be cleared
without an explicit, event-emitting `unrevoke` path. The SDK treats a
segment that clears a previously set bit as a `TrustError` rather than
silently accepting it.

#### Offline snapshots

Offline bundles embed the status-list `epoch` alongside the segments and
root, so `OfflineChainReader` verifies epoch-consistent pairs from the
snapshot. A bundle whose segments do not match its embedded epoch's root
fails to load as a miss (like any other corrupt record), and results report
the epoch via `result.statusListEpoch`. Snapshots captured before epochs were
introduced load with `statusListEpoch: undefined` and are treated as
potentially inconsistent: they still verify attestations, but status-list
revocation checks are skipped and the result notes the missing epoch.

## Verdicts

The verdict set is finite and ordered by precedence; when several reasons
apply, the highest-precedence one wins. All reasons are still returned.

| Verdict | Meaning |
|---|---|
| `invalid_payload` | The QR code is not a valid Lafiya card payload. |
| `untrusted_contract` | The payload's network or contract is not in the trust anchors. |
| `commitment_mismatch` | The disclosed record does not match the card's record hash. |
| `unavailable` | The attestation could not be checked (network or RPC failure). |
| `not_found` | No attestation exists for this record. |
| `not_found` | The RPC endpoint or contract does not exist (HTTP 404). A missing *attestation* is not an error; it is `null`. | No |
| `revoked` | The attestation was revoked by the registry admin. |
| `attester_removed` | The attesting health worker is no longer on the allowlist. |
| `facility_untrusted` | The attesting facility was deactivated for fraud. |
| `expired` | The attestation is older than `maxAgeDays`. |
| `attester_suspended` | The attesting health worker is currently suspended. |
| `superseded` | A newer attestation exists than the one on the card. |
| `disputed` | The patient has flagged this record as disputed. |
| `quorum_not_met` | Fewer distinct attesters than the record class's quorum policy requires. |
| `verified` | Attested by a currently trusted health worker (and quorum met, if required). |

Only `verified` should be shown to a user as a pass.

### Quorum fields

When the record class has a quorum policy, the result includes:

```ts
result.quorum // { required: number, distinctAttesters: number, satisfied: boolean }
```

**Authority.** The on-chain `get_quorum_status` result (contract
`QuorumStatus`, exposed as `QuorumStatus` in `chain.ts`) is the authoritative
quorum verdict. `ChainReader.getQuorumStatus` is used whenever the reader
provides it. Client-side logic in `quorum.ts` (provider cross-checks and
distinct licence/facility checks) is a safety layer for RPC reads and for
offline snapshots; it never overrides the on-chain verdict. The client-side
distinctness rule is stricter than the contract, which counts distinct
addresses only.

`distinctAttesters` (the verdict field) is the contract's `count`; it counts unique attester addresses only; a repeated
co-attestation from the same attester does not increase the count. Quorum
is evaluated after revocation and supersession, so revoking one attester's
co-attestation can drop a record below quorum and flip the verdict to
`quorum_not_met`. `quorum` is `undefined` for record classes without a
policy.

### Disputed records

A `disputed` verdict means the patient signed a dispute over the record
commitment. Disputes are an overlay: they never delete the attestation and
are cleared only by an attester or admin. The result includes
`result.dispute // { disputedAt, clearedAt? }` when present. Responder
guidance: do not rely on the record until a health worker reviews and
resolves the concern. `verifyDisputeSignatureV2` checks the v2 domain-separated
message, expiry, Ed25519 signature, and a caller-supplied patient-role
authorizer that binds the signer identity to its key.
Disputes are a linkability signal (they tie a patient signature to a
record), so do not log or display dispute metadata beyond what the UI
needs.

## Example app

`packages/verifier-sdk/example/index.html` is a minimal page that scans a QR
code with the camera (`BarcodeDetector`, with a text-box fallback) and shows
the verdict. Build the package, serve the **repository root** (the import map
resolves the bindings from `/bindings/`), and open
`/packages/verifier-sdk/example/`.

## Development

```sh
cd packages/verifier-sdk
pnpm install
pnpm typecheck && pnpm lint && pnpm test && pnpm build && pnpm size
pnpm lint:i18n       # catalog coverage, provenance, reading level (after build)
pnpm check:package   # publint + are-the-types-wrong on the packed tarball
pnpm smoke           # install the packed tarball; import from ESM, CJS, bundler, worker
```

Supported runtimes and minimum versions are in the package
[README](../packages/verifier-sdk/README.md#compatibility); `pnpm smoke`
fails if that table and the tested targets drift apart.

- Unit tests use a mocked chain reader; `test/verifier.test.ts` includes a
  truth table covering every verdict.
- `test/integration.test.ts` runs against a local quickstart with real
  contracts when `LAFIYA_IT_RPC_URL`, `LAFIYA_IT_ATTESTATION_REGISTRY`,
  `LAFIYA_IT_ATTESTER_REGISTRY`, and `LAFIYA_IT_RECORD_HASH` are set, and is
  skipped otherwise.
- `pnpm size` enforces the gzipped bundle budget (8 KiB) in CI.
- `test/status-list.test.ts` covers signed-root validation and cached
  bitstring lookups; `test/quorum.test.ts` covers distinct-attester
  counting and quorum monotonicity under revocation.
