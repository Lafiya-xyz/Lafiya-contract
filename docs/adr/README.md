# Architecture Decision Records

This directory records significant architectural decisions for `Lafiya-contract`.
An ADR explains the context behind a decision, the selected approach, the alternatives
considered, and the consequences contributors should preserve or revisit.

## Process

1. Copy [`0000-template.md`](0000-template.md).
2. Assign the next unused four-digit number and a short kebab-case filename.
3. Open the ADR as **Proposed** in the same pull request as the related change, or before
   implementation when early review would materially reduce rework.
4. Change the status to **Accepted** once maintainers approve the decision.
5. Do not rewrite an accepted ADR to change history. Add a new ADR and mark the old one
   **Superseded by ADR-NNNN** instead.

Small implementation details that do not constrain future work do not need an ADR.
Security boundaries, privacy assumptions, contract interfaces, storage models, and
administrative trust models generally do.

## Terminology

Terms used throughout these ADRs — *attester*, *CHW*, *record hash* / *record commitment*,
*schema version*, and related vocabulary — are defined canonically in the
[glossary](../glossary.md). Link to it instead of redefining a shared term in an ADR.

## Status values

- **Proposed** — under discussion and not yet binding.
- **Accepted** — the current architectural direction.
- **Deprecated** — retained for history but no longer recommended.
- **Superseded by ADR-NNNN** — replaced by a later decision.

## Index

| ADR | Decision | Status |
| --- | --- | --- |
| [ADR-0001](0001-hash-only-on-chain-footprint.md) | Keep health data off-chain and store only opaque commitments | Accepted |
| [ADR-0002](0002-contractclient-boundary.md) | Use a local `#[contractclient]` interface for registry-to-registry calls | Accepted |
| [ADR-0003](0003-single-admin-initial-model.md) | Use a single admin address for the pre-alpha contracts | Accepted |
| [ADR-0006](0006-attestation-revocation-semantics.md) | Attestation revocation semantics | Proposed |
| [ADR-0007](0007-unscoped-multisig-authorization.md) | Keep multisig authorization unscoped during pre-alpha | Proposed |
| [ADR-0008](0008-record-commitment-canonicalization.md) | Record commitment canonicalization and domain separation (LRC-1) | Proposed |
| [ADR-0009](0009-treasury-asset-custody-model.md) | Stellar asset, treasury, and custody model for the USDC incentive layer | Proposed |
| [ADR-0010](0010-release-manifest-and-compatibility.md) | Versioned release manifest for contracts, bindings, events, and deployments | Proposed |
| [ADR-0011](0011-rpc-provider-failover-and-transaction-recovery.md) | RPC provider failover and transaction-recovery strategy | Proposed |
| [ADR-0012](0012-per-attestation-blinded-commitments.md) | Per-attestation blinded commitments to prevent record-hash linkability | Proposed |
| [ADR-0013](0013-did-resolution-for-attesters.md) | DID resolution method for attester identity | Proposed |
| [ADR-0014](0014-patient-controlled-card-pointer-registry.md) | Patient-controlled card pointer registry | Proposed |
| [ADR-0015](0015-upgrade-authority-renunciation.md) | Upgrade authority renunciation | Proposed |
| [ADR-0016](0016-registry-re-genesis-state-migration.md) | Registry re-genesis state migration | Proposed |
| [ADR-0017](0017-attester-enumeration-strategy.md) | Derive the attester directory from events plus a mutation cursor, not on-chain enumeration storage | Proposed |
| [ADR-0018](0018-incentive-pool-work-item-lifecycle.md) | Incentive-pool approval expiry, cancellation tombstones, checked counters and balance-delta custody checks | Proposed |
| [ADR-0026](0026-dispute-slot-griefing.md) | One open dispute per signing key and record; clearing frees the slot | Proposed |
