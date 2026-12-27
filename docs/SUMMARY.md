# Summary

[Overview](overview.md)

# Concepts

- [Glossary](glossary.md)
- [Event indexing and data flow](architecture/event-indexing.md)
- [Storage versioning](architecture/storage-versioning.md)
- [Storage cost](storage-cost.md)
- [Capacity forecast](capacity-forecast.md)

# Contracts

- [attester-registry](reference/contracts/attester-registry.md)
- [attestation-registry](reference/contracts/attestation-registry.md)
- [facility-registry](reference/contracts/facility-registry.md)
- [multisig-account](reference/contracts/multisig-account.md)
- [Portable facility identifiers](specs/facility-identifiers.md)
- [Error codes](error-codes.md)
- [Event schemas](events.md)

# Integrate

- [Verifying a card in 15 minutes](integration/verify-a-card-in-15-minutes.md)
- [Verifier SDK](verifier-sdk.md)
- [TypeScript bindings](typescript-bindings.md)
  - [attester-registry bindings](imported/bindings-attester-registry.md)
  - [attestation-registry bindings](imported/bindings-attestation-registry.md)
  - [Publishing](imported/publishing.md)
- [Record commitments (lafiya-commitment)](imported/lafiya-commitment.md)
- [RPC resilience (lafiya-rpc-resilience)](imported/lafiya-rpc-resilience.md)
- [Local sandbox](imported/sandbox.md)

# Operate

- [Runbook: contract upgrade](runbooks/contract-upgrade.md)
- [Runbook: emergency stop](runbooks/emergency-stop.md)
- [Runbook: incentive-pool balance drift](runbooks/incentive-pool-drift.md)
- [Runbook: RPC outage recovery](runbooks/rpc-outage-recovery.md)
- [Runbook: key-generation ceremony](runbooks/key-ceremony.md)
- [Runbook: admin and guardian key rotation](runbooks/admin-key-rotation.md)
- [CLI reference: lafiya-cli](reference/cli/lafiya-cli.md)
- [CLI reference: cargo xtask](reference/cli/xtask.md)
- [Network configuration](imported/config.md)
- [Scripts](imported/scripts.md)
- [Release process and deployment ledger](releasing.md)
- [Incident management framework](process/incident-management.md)
- [Changelog](imported/changelog.md)

# Decisions

- [Mainnet readiness gate](runbooks/mainnet-readiness.md)
- [Runbook: TTL keeper](runbooks/ttl-keeper.md)
- [ADR index](adr/README.md)
  - [ADR-0001: Hash-only on-chain footprint](adr/0001-hash-only-on-chain-footprint.md)
  - [ADR-0002: contractclient boundary](adr/0002-contractclient-boundary.md)
  - [ADR-0003: Single admin initial model](adr/0003-single-admin-initial-model.md)
  - [ADR-0006: Attestation revocation semantics](adr/0006-attestation-revocation-semantics.md)
  - [ADR-0007: Unscoped multisig authorization](adr/0007-unscoped-multisig-authorization.md)
  - [ADR-0008: Record commitment canonicalization](adr/0008-record-commitment-canonicalization.md)
  - [ADR-0009: Treasury and custody model](adr/0009-treasury-asset-custody-model.md)
  - [ADR-0010: Release manifest and compatibility](adr/0010-release-manifest-and-compatibility.md)
  - [ADR-0011: RPC failover and transaction recovery](adr/0011-rpc-provider-failover-and-transaction-recovery.md)
  - [ADR-0020: Multi-jurisdiction deployment topology](adr/0020-multi-jurisdiction-deployment-topology.md)
  - [ADR-0031: Incentive pool approver quorum](adr/0031-incentive-pool-approver-quorum.md)
  - [ADR template](adr/0000-template.md)
- [Spike: contract interface conformance](spikes/0137-contract-interface-conformance.md)
- [Responder verdict UX guidelines](integration/verdict-ux-guidelines.md)
- [Spike: ZK selective disclosure](spikes/0608-zk-selective-disclosure.md)

# Compliance

- [NDPA (Nigeria) on-chain analysis](compliance/ndpa-onchain-analysis.md)
- [Ghana DPA (2012) on-chain analysis](compliance/ghana-dpa-2012-onchain-analysis.md)
- [Kenya DPA (2019) on-chain analysis](compliance/kenya-dpa-2019-onchain-analysis.md)
- [South Africa POPIA on-chain analysis](compliance/south-africa-popia-onchain-analysis.md)
- [DPIA template for deployers](compliance/dpia-template.md)

# Security

- [Disclosure policy](imported/security.md)
- [Formal verification (TLA+)](imported/formal-verification.md)
- [Wasm artifact policy](security/wasm-policy.md)
- [Off-chain threat model](security/threat-model-offchain.md)

# Reference

- [API (rustdoc)](api.md)
- [Contributing](imported/contributing.md)
