//! Contract error codes.

use soroban_sdk::contracterror;

/// Errors returned by the attestation registry's public entry points.
#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// Required registry configuration is missing from storage.
    /// @severity operator
    NotInitialized = 1,
    /// Reserved for compatibility with the removed public initializer.
    /// @severity operator
    AlreadyInitialized = 2,
    /// The caller is not allowlisted by the `attester-registry` contract.
    AttesterNotAllowlisted = 3,
    /// `accept_admin` was called with no pending admin transfer. Admin transfer is a
    /// two-step flow: the current admin must first call `propose_admin` to nominate a
    /// successor, then the nominated address must call `accept_admin` to complete the
    /// transfer. This error is returned when `accept_admin` is called before a
    /// corresponding `propose_admin` call has set a pending admin.
    NoPendingTransfer = 4,
    /// The configured `attester-registry` address does not implement the expected interface. Re-run `set_attester_registry` with the correct address, or check your network configuration.
    /// @severity operator
    InvalidRegistryWiring = 5,
    /// No attestation exists for the given record hash / sequence.
    AttestationNotFound = 6,
    /// The requested operation is blocked while the contract is paused.
    ContractPaused = 7,
    /// The proposed admin address is not a valid successor.
    InvalidAdminProposal = 8,
    /// The pending admin proposal has expired.
    ProposalExpired = 9,
    /// The attester has used up its rate-limit window. Call
    /// `get_rate_limit_retry_after` for the first ledger it may attest again.
    RateLimited = 10,
    /// `window_ledgers` was `0` or longer than 30 days of ledgers.
    InvalidRateLimit = 11,
    /// The supplied address has not been granted the required role.
    RoleNotGranted = 12,
    /// `migrate()` was called when no storage migration is pending.
    MigrationNotRequired = 13,
    /// No unexpired patient consent grant matches this attester, patient and record hash.
    PatientConsentRequired = 14,
    /// The patient's consent grant has expired.
    PatientConsentExpired = 15,
    /// The current ledger timestamp cannot be safely advanced to calculate a time bound.
    TimestampOverflow = 16,
    /// The patient-selected attestation expiry is not in the future or exceeds `now + max_attestation_age`.
    InvalidAttestationExpiry = 17,
    /// The configured attester-registry could not be called.
    AttesterRegistryUnavailable = 18,
    /// A Merkle batch must contain at least one record.
    EmptyBatch = 19,
    /// The Merkle root has already been anchored.
    BatchAlreadyAnchored = 20,
    /// The attester has no active attestation for the given record hash.
    AttestationNotOwned = 21,
    /// The supplied previous hash or version relationship is invalid.
    InvalidRecordVersion = 22,
    /// The batch contains more requests than the supported maximum.
    BatchTooLarge = 23,
    /// The commitment scheme version does not fit in one byte.
    InvalidCommitmentVersion = 24,
    /// `extend_attestation_ttl` was asked to shorten or not advance the TTL.
    TtlNotExtended = 25,
    /// The requested TTL horizon exceeds `MAX_TTL_HORIZON`.
    TtlHorizonExceeded = 26,
    /// The dispute signature was invalid or replayed.
    InvalidDisputeSignature = 27,
    /// The per-record dispute bound has been reached.
    DisputeLimitReached = 28,
    /// The caller is not permitted to clear this dispute.
    DisputeClearUnauthorized = 29,
    /// The supplied status-list segment is malformed or stale.
    InvalidStatusListSegment = 30,
    /// The record already has attestations, so its class can no longer change.
    RecordClassLocked = 31,
    /// The consent token is malformed or valid for longer than seven days.
    InvalidConsentToken = 32,
    /// No batch with this root was anchored by the attester.
    BatchNotFound = 33,
    /// The dispute signature has expired.
    DisputeExpired = 34,
    /// The dispute nonce was already used by this signer key.
    DisputeNonceUsed = 35,
    /// The leaf index is outside the anchored batch.
    LeafIndexOutOfRange = 36,
    /// The consent token was already used.
    ConsentTokenReplayed = 37,
    /// The field-coverage bitmap or version is not supported.
    InvalidCoverage = 38,
    /// The attester's tier does not allow this attestation class.
    AttesterTierInsufficient = 39,
    /// A facility was given but no `facility-registry` is configured.
    /// @severity operator
    FacilityRegistryNotSet = 40,
    /// The attester is not effectively affiliated with the facility.
    FacilityNotAffiliated = 41,
    /// The attester reached its probation rate cap.
    ProbationRateLimited = 42,
    /// The session key is unknown or revoked.
    SessionNotFound = 43,
    /// The session key has expired.
    SessionExpired = 44,
    /// The session key may not perform this operation.
    SessionScopeMismatch = 45,
    /// The status-list root does not commit to the published segments.
    StatusListRootMismatch = 46,
}
