//! Contract events.

use soroban_sdk::{contractevent, Address, BytesN, Symbol};

/// Emitted when an attestation declares its verified-field coverage.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationCoverageRecorded {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub attester: Address,
    pub coverage_version: u32,
    pub coverage_bitmap: u32,
}

/// Emitted when a patient revokes an unconsumed consent grant.
#[contractevent]
#[derive(Clone, Debug)]
pub struct ConsentRevoked {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub patient: Address,
    pub attester: Address,
}

/// Emitted when the admin explicitly re-evaluates a record against the
/// current quorum policy.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RecordQuorumReevaluated {
    #[topic]
    pub record_hash: BytesN<32>,
    pub old_policy_version: u32,
    pub new_policy_version: u32,
    pub required: u32,
}

/// Emitted when the admin changes the maximum attestation age. The change is
/// prospective: attestations recorded earlier keep their stored expiry.
#[contractevent]
#[derive(Clone, Debug)]
pub struct MaxAttestationAgeChanged {
    pub old: u64,
    pub new: u64,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when the current admin nominates a successor.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferProposed {
    #[topic]
    pub current_admin: Address,
    #[topic]
    pub proposed_admin: Address,
    pub expires_at: u64,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a pending admin transfer is cancelled.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferCancelled {
    #[topic]
    pub admin: Address,
    #[topic]
    pub proposed_admin: Address,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when admin ownership finishes transferring to a new address.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AdminTransferred {
    #[topic]
    pub previous_admin: Address,
    #[topic]
    pub new_admin: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a new attestation is recorded for a record hash.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationRecorded {
    #[topic]
    pub record_hash: BytesN<32>,
    /// The allowlisted attester that verified the record.
    pub attester: Address,
    /// Ledger timestamp at which the attestation was recorded.
    pub timestamp: u64,
    /// Patient-selected timestamp after which responders should treat this
    /// verification as stale.
    pub expires_at: u64,
    /// Commitment scheme version of the attested record.
    pub commitment_version: u32,
    /// Sequence number of the retained slot written by this event.
    pub sequence: u64,
    /// Sequence number evicted from the bounded FIFO history, if any.
    pub evicted_sequence: Option<u64>,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester withdraws their own attestation.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationWithdrawn {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub attester: Address,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when a new record hash is linked to its previous version.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RecordVersionLinked {
    #[topic]
    pub previous_record_hash: BytesN<32>,
    #[topic]
    pub record_hash: BytesN<32>,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attestation is revoked.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationRevoked {
    #[topic]
    pub record_hash: BytesN<32>,
    /// Revoker who authorized the revocation.
    pub by: Address,
    /// Number of active attestations that were revoked.
    pub removed_count: u64,
    /// Non-sensitive, concise reason code supplied by the revoker.
    pub reason: Symbol,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an attester anchors a Merkle root for multiple records.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationBatchAnchored {
    #[topic]
    pub root: BytesN<32>,
    /// The allowlisted attester authorizing every leaf in the batch.
    pub attester: Address,
    /// Ledger timestamp at which the root was anchored.
    pub timestamp: u64,
    /// Number of record commitments represented by the Merkle root.
    pub leaf_count: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when an anchored batch is revoked as a whole.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationBatchRevoked {
    #[topic]
    pub root: BytesN<32>,
    pub attester: Address,
    pub by: Address,
    pub seq: u64,
}

/// Emitted when a single leaf of an anchored batch is revoked.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationBatchLeafRevoked {
    #[topic]
    pub root: BytesN<32>,
    pub attester: Address,
    pub leaf_index: u32,
    pub by: Address,
    pub seq: u64,
}

/// Emitted when an attester records the last attestation its rate-limit
/// window allows. Published at most once per attester per window, so it
/// cannot itself be used to spam; further attempts in the window fail with
/// `Error::RateLimited` and, as failed invocations, publish no events.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RateLimitHit {
    #[topic]
    pub attester: Address,
    /// First ledger at which the attester may attest again.
    pub retry_after_ledger: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when the admin changes the global attestation rate limit.
#[contractevent]
#[derive(Clone, Debug)]
pub struct RateLimitSet {
    /// Maximum attestations per attester per window; `0` disables limiting.
    pub max_per_window: u32,
    pub window_ledgers: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when anyone extends an attestation's storage lifetime.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationTtlExtended {
    #[topic]
    pub record_hash: BytesN<32>,
    /// Caller that paid for the extension.
    pub by: Address,
    /// New effective expiry timestamp.
    pub extend_to: u64,
}

/// Emitted when a patient raises a dispute overlay for a record hash.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttestationDisputed {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub signer: Address,
}

/// Emitted when a dispute overlay is cleared by an attester or admin.
#[contractevent]
#[derive(Clone, Debug)]
pub struct DisputeCleared {
    #[topic]
    pub record_hash: BytesN<32>,
    #[topic]
    pub signer: Address,
    pub by: Address,
}

/// Emitted when the admin sets a quorum policy for a record class.
#[contractevent]
#[derive(Clone, Debug)]
pub struct QuorumPolicySet {
    #[topic]
    pub record_class: Symbol,
    pub required: u32,
}

/// Emitted when a status-list segment is published.
#[contractevent]
#[derive(Clone, Debug)]
pub struct StatusListSegmentPublished {
    #[topic]
    pub index: u32,
    pub version: u32,
    pub commitment: BytesN<32>,
}

/// Emitted when the contract is upgraded to new wasm.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Upgraded {
    #[topic]
    pub new_wasm_hash: BytesN<32>,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when state-changing operations are paused.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Paused {
    #[topic]
    pub by: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when state-changing operations are unpaused.
#[contractevent]
#[derive(Clone, Debug)]
pub struct Unpaused {
    #[topic]
    pub by: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}

/// Emitted when the `attester-registry` contract this registry consults is repointed.
#[contractevent]
#[derive(Clone, Debug)]
pub struct AttesterRegistryRepointed {
    #[topic]
    pub previous: Address,
    #[topic]
    pub new: Address,
    pub contract_kind: Symbol,
    pub schema_version: u32,
    /// Per-contract monotonic event sequence number (gap detection).
    pub seq: u64,
}
