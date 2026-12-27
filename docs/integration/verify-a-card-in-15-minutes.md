# Verifying a Lafiya card end-to-end in 15 minutes

A task-oriented walkthrough for a third-party verifier app (hospital system,
EMS dispatch tool, insurer) evaluating whether to integrate Lafiya. It takes
you from an empty project to a working verdict on a scanned QR code, on
testnet, including the offline case. For the full API, see
[Verifier SDK](../verifier-sdk.md); for what each verdict means to an
end user, see
[Responder verdict UX guidelines](verdict-ux-guidelines.md).

This guide has a TypeScript path (the supported one-call SDK) and a Rust
path (lower-level: there is no bundled Rust SDK yet, so you assemble the
same steps from `lafiya-qr` and `lafiya-verification-model` yourself).

## 0. Prerequisites

- Node.js 20.19+/22.12+ (TypeScript path) or a recent stable Rust toolchain
  (Rust path).
- A sample QR payload. Use one of the fixtures in
  [`packages/verifier-sdk/fixtures/`](../../packages/verifier-sdk/fixtures/)
  if you don't have a real card handy.
- Network access to the Soroban testnet RPC, or skip straight to
  [step 4](#4-offline-mode) if you only care about offline verification.

## 1. Install the SDK

```bash
pnpm add @lafiya/verifier
# or: npm install @lafiya/verifier
```

Rust path: add the two crates this guide uses directly (they are workspace
members, not yet published independently — see
[Publishing](../imported/publishing.md) for the bindings that *are*
published):

```toml
[dependencies]
lafiya-qr = { git = "https://github.com/Lafiya-xyz/Lafiya-contract" }
lafiya-verification-model = { git = "https://github.com/Lafiya-xyz/Lafiya-contract" }
```

## 2. Decode the sample QR

TypeScript — `LafiyaVerifier.verifyCard` decodes the payload for you, so
there is no separate decode step; skip to [step 3](#3-verify-on-testnet).

Rust — decode the scanned string(s) with `lafiya-qr`:

```rust
use lafiya_qr::{decode_qr_with_network, NETWORK_ID_TESTNET};

// `frame` is the raw string the camera/scanner read from the QR code.
let payload = decode_qr_with_network(frame, Some(NETWORK_ID_TESTNET))?;
// payload.card_ref (the record commitment), payload.attestation_registry
// (contract ID), payload.network_id, payload.disclosures, ...
```

(`network_id` is the first 4 bytes of `SHA-256(network_passphrase)`; use
[`derive_network_id`](../../crates/lafiya-qr/src/lib.rs) for a network other
than the three named constants `lafiya-qr` ships.)

`decode_qr_with_network` rejects a payload whose network passphrase doesn't
match yours before you ever touch the chain — this is the `WrongNetwork`
verdict's first line of defense (see
[Responder verdict UX guidelines](verdict-ux-guidelines.md)).

## 3. Verify on testnet

TypeScript:

```ts
import { LafiyaVerifier, loadTrustAnchors } from "@lafiya/verifier";

const trust = await loadTrustAnchors({
  domain: "lafiya.example",   // the deployer's published stellar.toml
  network: "testnet",
  rpcUrl: "https://soroban-testnet.stellar.org",
});
const verifier = new LafiyaVerifier({ network: "testnet", trust });

const result = await verifier.verifyCard(qrPayload, {
  disclosedFields,     // the fields printed/encoded on the card
  maxAgeDays: 365,
});
```

`loadTrustAnchors` is what makes this safe to point at a card from an
unknown issuer: it reads the contract IDs from the deployer's own
`stellar.toml`, so a forged QR payload naming a different (attacker-owned)
contract never gets checked as if it were real. Never trust a contract ID
that only appears inside the QR payload itself.

Rust: there is no `verifyCard` equivalent yet. You fetch the attestation
and attester status yourself (via the generated
[attestation-registry](../imported/bindings-attestation-registry.md) /
[attester-registry](../imported/bindings-attester-registry.md) bindings or
raw RPC calls — see [RPC resilience](../imported/lafiya-rpc-resilience.md)
for retry/failover), normalize what you read into
`lafiya_verification_model::Input`, and call `evaluate`:

```rust
use lafiya_verification_model::{evaluate, Input, ReadStatus, AttesterStatus, StatusListState};

let input = Input {
    network_matches: true,              // already checked in step 2
    attestation_read: ReadStatus::Ok,   // from your attestation-registry read
    attester_status_read: ReadStatus::Ok,
    attestation_found: true,
    revoked: false,
    attester_status: AttesterStatus::Active,
    attested_in_compromise_window: false,
    facility_untrusted: false,
    age_exceeds_policy: false,
    superseded: false,
    offline: false,
    quorum_required: 1,
    distinct_attesters: 1,
    disputed: false,
    status_list_state: StatusListState::NotChecked,
};

let outcome = evaluate(&input);
```

`evaluate` is the same precedence table the TypeScript SDK and
`scripts/verification_model.py` implement — all three are checked against
each other by `scripts/differential_verification.py` in CI, so a Rust and a
TypeScript verifier reading the same chain state always reach the same
verdict (see [`docs/specs/verification-model.md`](../specs/verification-model.md)).

## 4. Interpret the verdict

Both paths return the same ordered verdict space (highest precedence
first): `WrongNetwork`, `Indeterminate`, `NotFound`, `Revoked`,
`AttesterCompromised`, `AttesterRemoved`, `FacilityUntrusted`, `Expired`,
`AttesterSuspended`, `Superseded`, `Disputed`, `QuorumNotMet`, `Verified`.

```ts
const text = await localizeVerdict(result.verdict, navigator.language);
```

Every non-`Verified` outcome also carries a `reason` (TypeScript:
`result.reasons[]`; Rust: `outcome.reason`, with `outcome.explain()` for a
stable human-readable string). Show the reason, not just the verdict —
"revoked" and "attester suspended" call for different responder behavior.
Only `Verified` with no `stale` flag should render as a plain "verified"
badge; see
[Responder verdict UX guidelines](verdict-ux-guidelines.md) for exactly how
to render every other case, including `stale`.

## 5. Handle offline mode

A rural clinic or an ambulance frequently has no RPC access. TypeScript:

```ts
import { LafiyaVerifier, OfflineChainReader } from "@lafiya/verifier";

const verifier = new LafiyaVerifier({
  network: "testnet",
  trust,
  chain: new OfflineChainReader(bundle), // a previously downloaded snapshot
});

const result = await verifier.verifyCard(qrPayload, { disclosedFields });
// result.source === "offline"; result.staleAsOf is the snapshot's capture time
```

Download and persist the bundle ahead of time with `SnapshotCache` (see
[Offline mode](../verifier-sdk.md#offline-mode) for the full staleness and
integrity rules — sealed hash chains, rollback rejection, and the
`"fail"` vs `"warn"` staleness policy). A stale offline snapshot never
silently reports `Verified`; at worst it reports `unavailable`.

Rust: set `Input.offline = true` and `status_list_state` from your own
downloaded status-list snapshot; `evaluate` applies the same offline
qualifier (`Qualifier::AsOfBundle`) the TypeScript SDK does.

## 6. Troubleshooting

| Symptom | Likely cause | What to do |
| --- | --- | --- |
| `Indeterminate` verdict | `attestation_read`/`attester_status_read` failed (RPC timeout, rate limit) | Retry with backoff; see [RPC resilience](../imported/lafiya-rpc-resilience.md) for the retry/failover policy this SDK already implements |
| `TrustError` from `loadTrustAnchors` | The deployer's `stellar.toml` is missing, unreachable, or missing `NETWORK_PASSPHRASE`/registry fields | Confirm the domain and that `/.well-known/stellar.toml` is served; see [Network configuration](../imported/config.md) |
| `WrongNetwork` on every card | Your `network`/`rpcUrl` don't match the card issuer's (e.g. testnet card against mainnet config) | Check the network passphrase your deployment uses |
| Verdict differs between your Rust and TypeScript verifiers for the same input | A bug, not expected behavior | File an issue — this is exactly what `scripts/differential_verification.py` exists to catch, so please include the input that disagrees |
| Stale offline result when you expected fresh | Snapshot older than `staleness.defaultMaxSeconds`/`byRiskClass` | Refresh the bundle via `SnapshotCache`, or adjust the policy for your risk tolerance |

## Next steps

- [Verifier SDK](../verifier-sdk.md) — the full API this guide only
  samples (verdict caching, revocation event streaming, DID resolution).
- [Responder verdict UX guidelines](verdict-ux-guidelines.md) — how to
  render every verdict to a non-technical responder.
- [`docs/specs/verification-model.md`](../specs/verification-model.md) —
  the normative precedence table `evaluate` and `verifyCard` both implement.
