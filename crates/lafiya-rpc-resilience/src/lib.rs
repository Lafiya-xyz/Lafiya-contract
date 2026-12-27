//! Reference prototype for RPC provider failover, retry classification, and
//! transaction-recovery polling produced for the RPC failover spike (see
//! `docs/adr/0011-rpc-provider-failover-and-transaction-recovery.md`).
//!
//! # Problem this models
//!
//! The CLI and Bash scripts submit a signed transaction to a single
//! configured RPC endpoint and treat "the HTTP call failed" as "the
//! transaction did not happen." That assumption is false for a timeout,
//! connection reset, or 5xx: the request may have reached the network
//! before the response was lost. Blindly resubmitting a *new* transaction
//! in that state risks a duplicate on-chain effect (e.g. adding the same
//! attester twice, or -- for a differently-shaped future operation -- a
//! double-spend). Blindly giving up risks losing an operation that actually
//! succeeded.
//!
//! The core is a small state machine: it classifies a submit failure as
//! safe-to-retry or must-poll-first, and it implements the poll-before-retry
//! recovery loop across an ordered list of providers. [`http::HttpRpcProvider`]
//! is the production provider over Soroban JSON-RPC. [`mock`] provides a
//! scriptable fake provider so the exact failure sequences described in the
//! ADR (timeout-before-send, ambiguous
//! timeout-after-send, rate limiting, and a hard-down primary) can be
//! reproduced deterministically in `tests/failure_injection.rs` and
//! `examples/failure_injection_demo.rs` without a network or a live RPC
//! endpoint.

use std::fmt;
use std::time::Duration;

/// Production [`RpcProvider`] over Soroban JSON-RPC.
pub mod http;

/// A scriptable fake [`RpcProvider`] for deterministically reproducing the
/// failure sequences described in the ADR.
pub mod mock;

/// Resource-fee margins, inclusion-fee percentile bidding, and fee-bump
/// decisions (issue #408). See the module doc in `fees.rs`.
pub mod fees;
pub mod quorum;
pub mod feebump;

/// Rolling per-provider health scoring (latency percentiles, error rate,
/// staleness vs. the network tip) used to order providers by observed
/// health rather than static configuration (issue #540).
pub mod health;

/// Half-open circuit breaker with jittered recovery timers (issue #540).
pub mod breaker;

/// Observability hooks: counters, gauges, and histograms emitted by the
/// resilience layer (issue #540).
pub mod metrics;

/// Hedged reads after a latency percentile, gated to idempotent calls only
/// (issue #540).
pub mod hedge;

/// Channel-account pool for concurrent submissions without sequence-number
/// contention (issue #748).
pub mod channel;

pub use channel::{Channel, ChannelLease, ChannelPool, PoolError, PooledOutcome, Quarantine};

pub use breaker::{BreakerConfig, BreakerState, CircuitBreaker};
pub use health::{HealthConfig, HealthScore, HealthTracker, ProviderHealth};
pub use hedge::{HedgeConfig, HedgeOutcome};
pub use metrics::{Metrics, NoopMetrics, SharedMetrics};
pub use restore::{
    estimate_restore_fee, plan_restore, restore_required, RestoreError, RestoreFootprint,
    RestoreOutcome, RestorePreamble, RestorePlan, RestoreSubmitter, SimulationResult,
    AUTO_RESTORE_PROTOCOL,
};

/// Applying ledger bounds to real transaction envelopes.
pub mod xdr;

/// Where a transaction currently stands, as observed via a status query
/// (Soroban RPC `getTransaction`) rather than assumed from a submit call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxState {
    /// Never submitted to any provider.
    NotSubmitted,
    /// Sent to a provider; outcome not yet confirmed by polling.
    Submitted,
    /// Provider accepted it into its queue; still waiting on ledger close.
    Pending,
    /// A ledger closed with this transaction included and successful.
    Accepted { ledger: u32 },
    /// A ledger closed with this transaction included but it failed on-chain.
    Rejected { reason: String },
    /// This provider has no record of the hash (never seen it, or it has
    /// aged out of the provider's retention window).
    Unknown,
    /// The hash is unknown *and* a ledger past the transaction's
    /// `maxLedger` bound has closed, so the transaction can never be
    /// included. Unlike [`TxState::Unknown`] this is final.
    Expired { max_ledger: u32, latest_ledger: u32 },
}

/// An RPC-level failure. Distinct from an on-chain rejection: this is about
/// whether a response was obtained at all, not what the response said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// No response before the client-side deadline. The request may or may
    /// not have reached the provider.
    Timeout,
    /// Provider returned 429 / a rate-limit signal before doing any work.
    RateLimited { retry_after: Option<Duration> },
    /// Connection refused / DNS failure / 5xx health-check failure: this
    /// provider did not process the request at all.
    ProviderUnavailable,
    /// Any other RPC-layer error, carrying the provider's message.
    Other(String),
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcError::Timeout => write!(f, "timeout"),
            RpcError::RateLimited {
                retry_after: Some(d),
            } => write!(f, "rate limited, retry after {d:?}"),
            RpcError::RateLimited { retry_after: None } => write!(f, "rate limited"),
            RpcError::ProviderUnavailable => write!(f, "provider unavailable"),
            RpcError::Other(msg) => write!(f, "{msg}"),
        }
    }
}

/// The result of one `submit` call against one provider.
///
/// The three-way split -- acknowledged / definite failure / ambiguous
/// failure -- is the load-bearing distinction in this whole model. Collapsing
/// "definite" and "ambiguous" into one generic `Err` is exactly the bug this
/// prototype exists to avoid: it is what makes blind retry-on-any-error
/// unsafe in the current CLI and scripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// The provider gave a definite state for the submission itself.
    Ack(TxState),
    /// A pre-send or immediately-rejected-by-provider failure: nothing was
    /// forwarded to the network. Safe to retry (same or a new transaction).
    Definite(RpcError),
    /// The request may have reached the network before the response was
    /// lost. Whether the transaction was actually recorded is unknown until
    /// polled by hash.
    Ambiguous(RpcError),
}

/// What a caller is allowed to do next after a given [`SubmitOutcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    /// Nothing was recorded on-chain. Resubmitting (the same signed
    /// envelope, or a freshly built one) is safe.
    SafeToRetry,
    /// Outcome unknown. Poll by hash before resubmitting or building a new
    /// transaction -- resubmitting blindly here is the duplicate-submission
    /// risk called out in the spike.
    MustPollFirst,
    /// The chain already has a final verdict for this exact transaction.
    /// Do not resubmit it (its sequence number is now consumed either way).
    DoNotRetrySameTx,
    /// Already resolved successfully. No retry applies.
    NoRetryNeeded,
    /// The transaction's ledger bound has passed without it being included,
    /// so it can never land. Building and submitting a *fresh* transaction
    /// (new sequence number, new bounds) is safe.
    SafeToRebuild,
}

/// Classify a single submit outcome. Pure and total: every [`SubmitOutcome`]
/// maps to exactly one [`RetryClass`]. This is the "safe vs. unsafe retry
/// classes" deliverable from the spike, expressed as code instead of prose
/// so it can't drift from the recovery loop that implements it below.
pub fn classify(outcome: &SubmitOutcome) -> RetryClass {
    match outcome {
        SubmitOutcome::Definite(_) => RetryClass::SafeToRetry,
        SubmitOutcome::Ambiguous(_) => RetryClass::MustPollFirst,
        SubmitOutcome::Ack(TxState::Rejected { .. }) => RetryClass::DoNotRetrySameTx,
        SubmitOutcome::Ack(TxState::Expired { .. }) => RetryClass::SafeToRebuild,
        SubmitOutcome::Ack(_) => RetryClass::NoRetryNeeded,
    }
}

/// A signed transaction ready for submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedTx {
    /// Hex hash of the signed envelope, computed locally. It does not change on
    /// retry, which is what makes polling by hash meaningful.
    pub hash: String,
    /// Base64 `TransactionEnvelope` XDR sent to `sendTransaction`.
    pub envelope_xdr: String,
}

impl SignedTx {
    pub fn new(hash: impl Into<String>, envelope_xdr: impl Into<String>) -> Self {
        SignedTx {
            hash: hash.into(),
            envelope_xdr: envelope_xdr.into(),
        }
    }
}

/// A Soroban RPC provider, reduced to the two calls this model cares about.
/// A real implementation wraps an HTTP client and a provider's base URL; the
/// [`mock::ScriptedProvider`] wraps a scripted sequence of outcomes instead.
pub trait RpcProvider {
    /// Human-readable identifier used in logs (e.g. a provider's hostname).
    fn name(&self) -> &str;

    /// Attempt to submit the already-signed transaction.
    fn submit(&mut self, tx: &SignedTx) -> SubmitOutcome;

    /// Query the current on-chain state of a transaction by hash.
    fn get_transaction(&mut self, tx_hash: &str) -> Result<TxState, RpcError>;

    /// The sequence number of the most recently closed ledger (Soroban RPC
    /// `getLatestLedger`). Needed to decide when a `maxLedger`-bounded
    /// transaction has expired. Providers that cannot answer return an
    /// error, which leaves the outcome uncertain rather than guessing.
    fn latest_ledger(&mut self) -> Result<u32, RpcError> {
        Err(RpcError::Other("latest_ledger not supported".to_string()))
    }

    /// Server-side simulation of a sponsored envelope (Soroban RPC
    /// `simulateTransaction`). The relayer re-simulates every envelope it is
    /// asked to sponsor and checks the declared resource limits and fee
    /// against the result (issue #747). Providers that cannot simulate return
    /// an error, which fails closed.
    fn simulate(&mut self, _tx: &SponsoredTx) -> Result<Simulation, RpcError> {
        Err(RpcError::Other("simulate not supported".to_string()))
    }

    /// The current sequence number of `account` (from its ledger entry).
    fn account_sequence(&mut self, _account: &str) -> Result<i64, RpcError> {
        Err(RpcError::Other(
            "account_sequence not supported".to_string(),
        ))
    }

    /// Hash of the transaction that consumed `sequence` for `account`, if
    /// the provider can find it (e.g. via a Horizon/indexer history lookup).
    fn find_transaction_by_sequence(
        &mut self,
        _account: &str,
        _sequence: i64,
    ) -> Result<Option<String>, RpcError> {
        Ok(None)
    }

    /// Simulate a transaction envelope (Soroban RPC `simulateTransaction`).
    /// The result carries the `restorePreamble` when the footprint touches
    /// archived persistent entries; see [`restore`] for how to act on it.
    fn simulate(&mut self, _envelope_xdr: &str) -> Result<SimulationResult, RpcError> {
        Err(RpcError::Other("simulate not supported".to_string()))
    }

    /// Submit a restore (or auto-restore) transaction built from a
    /// simulation's `restorePreamble`. Default implementation routes through
    /// [`RpcProvider::submit`] so every provider gets restoration support
    /// for free.
    fn submit_restore(&mut self, tx: &SignedTx) -> SubmitOutcome {
        self.submit(tx)
    }
}

/// Validity bounds a transaction was built with. They are what turn a
/// "hash not found" answer into a final one: once `max_ledger` has closed,
/// or once the source account's sequence number has reached `sequence`, the
/// transaction can no longer be included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxBounds {
    /// `PreconditionsV2.ledgerBounds.maxLedger` of the envelope.
    pub max_ledger: u32,
    /// Source account (`G...`) of the envelope.
    pub source_account: String,
    /// Sequence number of the envelope.
    pub sequence: i64,
}

/// Default validity window, in ledgers, for CLI-built transactions: about
/// five minutes at Stellar's ~5 second ledger close time.
pub const DEFAULT_LEDGER_WINDOW: u32 = 60;

/// `maxLedger` for a transaction built now: `latest + window`, saturating.
pub fn max_ledger_for(latest_ledger: u32, window: u32) -> u32 {
    latest_ledger.saturating_add(window)
}

/// Whether a poll observation settles the transaction's fate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// Final: the transaction was included (successfully or not).
    Included(TxState),
    /// Final: the transaction can never be included; rebuild safely.
    Expired { max_ledger: u32, latest_ledger: u32 },
    /// Final: the source account's sequence number has moved past (or
    /// reached) the transaction's while its hash is unknown, so a different
    /// transaction consumed the sequence number. `consumed_by` is that
    /// transaction's hash when it could be looked up.
    SequenceConsumed { consumed_by: Option<String> },
    /// Not yet certain; keep polling.
    Uncertain,
}

/// Decide whether an observation is final. Pure so every branch of the
/// deterministic-resolution state machine can be tested directly.
///
/// `latest_ledger` and `account_sequence` are `None` when no provider could
/// report them; missing data never produces a final answer.
pub fn resolve(
    observed: &TxState,
    bounds: &TxBounds,
    latest_ledger: Option<u32>,
    account_sequence: Option<i64>,
) -> Resolution {
    match observed {
        TxState::Accepted { .. } | TxState::Rejected { .. } => {
            return Resolution::Included(observed.clone())
        }
        TxState::Expired {
            max_ledger,
            latest_ledger,
        } => {
            return Resolution::Expired {
                max_ledger: *max_ledger,
                latest_ledger: *latest_ledger,
            }
        }
        TxState::Pending | TxState::Submitted => return Resolution::Uncertain,
        TxState::Unknown | TxState::NotSubmitted => {}
    }
    if matches!(account_sequence, Some(seq) if seq >= bounds.sequence) {
        return Resolution::SequenceConsumed { consumed_by: None };
    }
    match latest_ledger {
        Some(latest) if latest > bounds.max_ledger => Resolution::Expired {
            max_ledger: bounds.max_ledger,
            latest_ledger: latest,
        },
        _ => Resolution::Uncertain,
    }
}

/// Drive a transaction that may touch archived persistent entries through
/// restoration before submitting it for real (issue #710).
///
/// This is the shared entry point the CLI and relayer call: it simulates the
/// envelope, and when the simulation reports a `restorePreamble` it builds,
/// fee-estimates, and submits the restore transaction first, then returns the
/// original envelope ready for submission. When the network supports
/// automatic restoration (protocol >= [`AUTO_RESTORE_PROTOCOL`]) the preamble
/// is honoured by the real transaction and no separate restore is submitted.
///
/// Returns [`RestoreOutcome::NoRestoreNeeded`] when nothing is archived, so
/// callers can use it unconditionally on the submit path.
pub fn restore_before_submit(
    provider: &mut dyn RpcProvider,
    tx: &SignedTx,
    submitter: &mut dyn RestoreSubmitter,
    log: &mut RecoveryLog,
) -> Result<RestoreOutcome, RestoreError> {
    let simulation = provider
        .simulate(&tx.envelope_xdr)
        .map_err(RestoreError::Rpc)?;
    let plan = plan_restore(&simulation, submitter.protocol_version())?;
    match plan {
        RestorePlan::None => {
            log.record("simulation reported no archived entries".to_string());
            Ok(RestoreOutcome::NoRestoreNeeded)
        }
        RestorePlan::AutoRestore { footprint } => {
            log.record(format!(
                "simulation reported archived entries; protocol supports auto-restore ({} keys)",
                footprint.keys.len()
            ));
            Ok(RestoreOutcome::AutoRestored { footprint })
        }
        RestorePlan::Explicit { footprint, fee } => {
            log.record(format!(
                "simulation reported archived entries; submitting restore for {} keys (fee {fee})",
                footprint.keys.len()
            ));
            let restore_tx = submitter.build_restore_tx(&footprint, fee)?;
            match provider.submit_restore(&restore_tx) {
                SubmitOutcome::Ack(TxState::Accepted { ledger }) => {
                    log.record(format!("restore accepted at ledger {ledger}"));
                    Ok(RestoreOutcome::Restored { ledger, footprint })
                }
                SubmitOutcome::Ack(other) => {
                    log.record(format!("restore not yet final ({other:?})"));
                    Err(RestoreError::RestoreNotFinal { state: other })
                }
                SubmitOutcome::Definite(err) => {
                    log.record(format!("restore failed definitively ({err})"));
                    Err(RestoreError::Rpc(err))
                }
                SubmitOutcome::Ambiguous(err) => {
                    log.record(format!("restore outcome ambiguous ({err})"));
                    Err(RestoreError::RestoreAmbiguous(err))
                }
            }
        }
    }
}

/// Exponential backoff, capped at `max`. `attempt` is 1-based.
///
/// No jitter is applied here -- this prototype is deterministic on purpose
/// so it can be asserted against in tests. A production client should add
/// jitter (e.g. decorrelated jitter) before using this against a shared
/// provider from many concurrent callers, to avoid a synchronized retry
/// stampede after a provider-wide outage.
pub fn backoff_schedule(attempt: u32, base: Duration, max: Duration) -> Duration {
    let attempt = attempt.max(1);
    let factor = 1u32.checked_shl(attempt - 1).unwrap_or(u32::MAX);
    base.checked_mul(factor).unwrap_or(max).min(max)
}

/// [`backoff_schedule`] with "equal jitter": a uniformly random delay in
/// `[d/2, d]`, so clients retrying after a shared outage don't stampede the
/// provider in lockstep. Used on the production path; tests keep the
/// deterministic [`backoff_schedule`].
pub fn backoff_with_jitter(attempt: u32, base: Duration, max: Duration) -> Duration {
    let half = backoff_schedule(attempt, base, max) / 2;
    half + half.mul_f64(random_unit())
}

/// Uniform value in `[0, 1)` from std's randomly keyed hasher; good enough for
/// jitter without a `rand` dependency.
fn random_unit() -> f64 {
    use std::hash::BuildHasher;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let bits = std::collections::hash_map::RandomState::new().hash_one(nanos);
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

/// Tunables for [`FailoverClient`]. Defaults are deliberately conservative
/// for an admin CLI making low-frequency, high-consequence calls, not a
/// high-throughput indexer.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Submit rounds to attempt (across all providers, round-robin) before a
    /// [`RpcError::Timeout`]/[`RpcError::ProviderUnavailable`] chain is
    /// treated as exhausted and handed back to the operator.
    pub max_submit_rounds: u32,
    /// Poll rounds (each round queries every provider once) to attempt
    /// before an ambiguous outcome is treated as still-unresolved and handed
    /// back to the operator.
    pub max_poll_rounds: u32,
    /// Backoff before the first retry; doubled on each subsequent attempt
    /// (see [`backoff_schedule`]).
    pub base_backoff: Duration,
    /// Upper bound the doubled backoff is capped at.
    pub max_backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_submit_rounds: 3,
            max_poll_rounds: 5,
            base_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(8),
        }
    }
}

/// Human-readable trace of a recovery run, for operator reproducibility: the
/// same sequence a real client would log is available here as plain lines,
/// so a failure-injection run's log can be diffed against the runbook in
/// `docs/runbooks/rpc-outage-recovery.md`.
#[derive(Debug, Default, Clone)]
pub struct RecoveryLog(Vec<String>);

impl RecoveryLog {
    /// Start an empty log.
    pub fn new() -> Self {
        RecoveryLog(Vec::new())
    }

    /// Append one line to the log.
    pub fn record(&mut self, line: impl Into<String>) {
        let line = line.into();
        tracing::debug!(recovery = %line);
        self.0.push(line);
    }

    /// The recorded lines, in the order they were added.
    pub fn lines(&self) -> &[String] {
        &self.0
    }
}

/// Final outcome of a recovery run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryResult {
    /// A ledger closed with the transaction included and successful.
    Accepted {
        ledger: u32,
        provider: String,
        submit_attempts: u32,
    },
    /// A ledger closed with the transaction included but it failed on-chain.
    /// Its sequence number is consumed either way, so it must not be
    /// resubmitted.
    RejectedOnChain { reason: String },
    /// Every retry/poll budget was spent without a final verdict. This is
    /// the escalate-to-operator case; `last_known` is what to hand the
    /// runbook.
    ExhaustedNeedsOperator { last_known: TxState },
    /// The hash was never found and `max_ledger` has closed: the
    /// transaction can never be included. Rebuilding is safe
    /// ([`RetryClass::SafeToRebuild`]).
    Expired { max_ledger: u32, latest_ledger: u32 },
    /// The source account's sequence number was consumed by a different
    /// transaction; this one can never be included. Inspect `consumed_by`
    /// before rebuilding, since it may already have done the same work.
    SequenceConsumed { consumed_by: Option<String> },
}

/// Round-robins submission across an ordered list of providers and, on any
/// ambiguous or queued outcome, polls by hash (never resubmits blindly)
/// until a final verdict is reached or the retry policy is exhausted.
pub struct FailoverClient {
    providers: Vec<Box<dyn RpcProvider>>,
    policy: RetryPolicy,
    backoff: fn(u32, Duration, Duration) -> Duration,
    sleep: Box<dyn FnMut(Duration)>,
}

impl FailoverClient {
    /// Build a client over an ordered list of providers, tried round-robin
    /// starting from index 0. Panics if `providers` is empty.
    pub fn new(providers: Vec<Box<dyn RpcProvider>>, policy: RetryPolicy) -> Self {
        assert!(
            !providers.is_empty(),
            "FailoverClient requires at least one RPC provider"
        );
        FailoverClient {
            providers,
            policy,
            backoff: backoff_schedule,
            // No real waiting by default so tests stay fast; production callers
            // pass `std::thread::sleep` via `with_sleep`.
            sleep: Box::new(|_| {}),
        }
    }

    /// Replace the backoff function (e.g. [`backoff_with_jitter`] in production).
    pub fn with_backoff(mut self, backoff: fn(u32, Duration, Duration) -> Duration) -> Self {
        self.backoff = backoff;
        self
    }

    /// Wait between rounds with `sleep` (e.g. `std::thread::sleep`).
    pub fn with_sleep(mut self, sleep: impl FnMut(Duration) + 'static) -> Self {
        self.sleep = Box::new(sleep);
        self
    }

    /// Submit `tx_hash` and drive it to a final verdict, failing over
    /// between providers on definite failures and polling (never blind
    /// resubmitting) on ambiguous ones.
    pub fn submit_with_recovery(&mut self, tx: &SignedTx, log: &mut RecoveryLog) -> RecoveryResult {
        self.submit_inner(tx, None, log)
    }

    /// Like [`submit_with_recovery`](Self::submit_with_recovery), for a
    /// transaction built with ledger bounds. Instead of giving up after a
    /// fixed number of poll rounds, it polls until the outcome is certain:
    /// included, expired (`maxLedger` closed), or sequence consumed. It stops
    /// the moment the result is certain.
    pub fn submit_with_bounds(
        &mut self,
        tx: &SignedTx,
        bounds: &TxBounds,
        log: &mut RecoveryLog,
    ) -> RecoveryResult {
        self.submit_inner(tx, Some(bounds), log)
    }

    fn submit_inner(
        &mut self,
        tx: &SignedTx,
        bounds: Option<&TxBounds>,
        log: &mut RecoveryLog,
    ) -> RecoveryResult {
        let tx_hash = tx.hash.as_str();
        let provider_count = self.providers.len();
        let mut submit_round: u32 = 0;

        loop {
            let idx = (submit_round as usize) % provider_count;
            submit_round += 1;

            let outcome = {
                let provider = &mut self.providers[idx];
                log.record(format!(
                    "round {submit_round}: submit {tx_hash} via {}",
                    provider.name()
                ));
                let started = std::time::Instant::now();
                let outcome = provider.submit(tx);
                tracing::info!(
                    provider = provider.name(),
                    latency_ms = started.elapsed().as_millis() as u64,
                    classified = ?classify(&outcome),
                    round = submit_round,
                    "rpc submit"
                );
                outcome
            };

            match outcome {
                SubmitOutcome::Ack(TxState::Accepted { ledger }) => {
                    let provider = self.providers[idx].name().to_string();
                    log.record(format!(
                        "{provider} accepted immediately at ledger {ledger}"
                    ));
                    return RecoveryResult::Accepted {
                        ledger,
                        provider,
                        submit_attempts: submit_round,
                    };
                }
                SubmitOutcome::Ack(TxState::Rejected { reason }) => {
                    log.record(format!(
                        "rejected on submit ({reason}); do not retry this transaction"
                    ));
                    return RecoveryResult::RejectedOnChain { reason };
                }
                SubmitOutcome::Ack(TxState::Expired {
                    max_ledger,
                    latest_ledger,
                }) => {
                    log.record(format!(
                        "expired on submit (latest ledger {latest_ledger} > max ledger {max_ledger}); safe to rebuild"
                    ));
                    return RecoveryResult::Expired {
                        max_ledger,
                        latest_ledger,
                    };
                }
                SubmitOutcome::Ack(_queued) => {
                    log.record(
                        "provider queued the transaction; polling for a final verdict".to_string(),
                    );
                    return self.poll(tx_hash, bounds, submit_round, log);
                }
                SubmitOutcome::Ambiguous(err) => {
                    log.record(format!(
                        "ambiguous failure ({err}) -- outcome unknown, polling before any retry"
                    ));
                    return self.poll(tx_hash, bounds, submit_round, log);
                }
                SubmitOutcome::Definite(err) => {
                    let backoff = (self.backoff)(
                        submit_round,
                        self.policy.base_backoff,
                        self.policy.max_backoff,
                    );
                    log.record(format!(
                        "definite failure ({err}) -- nothing recorded, safe to retry after {backoff:?}"
                    ));
                    if submit_round >= self.policy.max_submit_rounds {
                        log.record("submit rounds exhausted".to_string());
                        return RecoveryResult::ExhaustedNeedsOperator {
                            last_known: TxState::NotSubmitted,
                        };
                    }
                    (self.sleep)(backoff);
                }
            }
        }
    }

    fn poll(
        &mut self,
        tx_hash: &str,
        bounds: Option<&TxBounds>,
        attempts: u32,
        log: &mut RecoveryLog,
    ) -> RecoveryResult {
        match bounds {
            Some(bounds) => self.poll_until_certain(tx_hash, bounds, attempts, log),
            None => self.poll_until_resolved(tx_hash, attempts, log),
        }
    }

    /// Poll every provider each round and resolve with [`resolve`]. Rounds
    /// are not capped by `max_poll_rounds` while providers keep reporting
    /// the latest ledger, since `maxLedger` guarantees termination. Only
    /// `max_poll_rounds` consecutive rounds in which *no* provider reports a
    /// ledger escalate to the operator.
    fn poll_until_certain(
        &mut self,
        tx_hash: &str,
        bounds: &TxBounds,
        mut attempts: u32,
        log: &mut RecoveryLog,
    ) -> RecoveryResult {
        let mut blind_rounds: u32 = 0;
        let mut poll_round: u32 = 0;
        let mut last_known = TxState::Unknown;

        loop {
            poll_round += 1;
            attempts += 1;
            let mut latest: Option<u32> = None;
            let mut account_seq: Option<i64> = None;

            for provider in self.providers.iter_mut() {
                let observed = match provider.get_transaction(tx_hash) {
                    Ok(state) => state,
                    Err(err) => {
                        log.record(format!(
                            "poll {poll_round} via {}: error ({err})",
                            provider.name()
                        ));
                        continue;
                    }
                };
                if let Ok(l) = provider.latest_ledger() {
                    latest = Some(latest.map_or(l, |cur| cur.max(l)));
                }
                if let Ok(seq) = provider.account_sequence(&bounds.source_account) {
                    account_seq = Some(account_seq.map_or(seq, |cur| cur.max(seq)));
                }

                match resolve(&observed, bounds, latest, account_seq) {
                    Resolution::Included(TxState::Accepted { ledger }) => {
                        let name = provider.name().to_string();
                        log.record(format!(
                            "poll {poll_round} via {name}: accepted at ledger {ledger}"
                        ));
                        return RecoveryResult::Accepted {
                            ledger,
                            provider: name,
                            submit_attempts: attempts,
                        };
                    }
                    Resolution::Included(TxState::Rejected { reason }) => {
                        log.record(format!(
                            "poll {poll_round} via {}: rejected on-chain ({reason})",
                            provider.name()
                        ));
                        return RecoveryResult::RejectedOnChain { reason };
                    }
                    Resolution::Included(other) => last_known = other,
                    Resolution::Expired {
                        max_ledger,
                        latest_ledger,
                    } => {
                        log.record(format!(
                            "poll {poll_round} via {}: hash unknown and ledger {latest_ledger} > max ledger {max_ledger} -- expired, safe to rebuild",
                            provider.name()
                        ));
                        return RecoveryResult::Expired {
                            max_ledger,
                            latest_ledger,
                        };
                    }
                    Resolution::SequenceConsumed { .. } => {
                        let consumed_by = provider
                            .find_transaction_by_sequence(&bounds.source_account, bounds.sequence)
                            .ok()
                            .flatten();
                        log.record(format!(
                            "poll {poll_round} via {}: sequence {} consumed by {}",
                            provider.name(),
                            bounds.sequence,
                            consumed_by.as_deref().unwrap_or("an unknown transaction")
                        ));
                        return RecoveryResult::SequenceConsumed { consumed_by };
                    }
                    Resolution::Uncertain => {
                        log.record(format!(
                            "poll {poll_round} via {}: not yet certain ({observed:?}, latest ledger {latest:?}, max ledger {})",
                            provider.name(),
                            bounds.max_ledger
                        ));
                        last_known = observed;
                    }
                }
            }

            if latest.is_none() {
                blind_rounds += 1;
                if blind_rounds >= self.policy.max_poll_rounds {
                    log.record(
                        "no provider reported the latest ledger -- escalate to operator"
                            .to_string(),
                    );
                    return RecoveryResult::ExhaustedNeedsOperator { last_known };
                }
            } else {
                blind_rounds = 0;
            }

            let backoff = backoff_schedule(
                poll_round,
                self.policy.base_backoff,
                self.policy.max_backoff,
            );
            log.record(format!("backing off {backoff:?} before next poll round"));
        }
    }

    fn poll_until_resolved(
        &mut self,
        tx_hash: &str,
        mut attempts: u32,
        log: &mut RecoveryLog,
    ) -> RecoveryResult {
        let provider_count = self.providers.len();

        for poll_round in 1..=self.policy.max_poll_rounds {
            attempts += 1;

            for i in 0..provider_count {
                let provider = &mut self.providers[i];
                let started = std::time::Instant::now();
                let polled = provider.get_transaction(tx_hash);
                tracing::info!(
                    provider = provider.name(),
                    latency_ms = started.elapsed().as_millis() as u64,
                    outcome = ?polled,
                    poll_round,
                    "rpc get_transaction"
                );
                match polled {
                    Ok(TxState::Accepted { ledger }) => {
                        let name = provider.name().to_string();
                        log.record(format!(
                            "poll {poll_round} via {name}: accepted at ledger {ledger}"
                        ));
                        return RecoveryResult::Accepted {
                            ledger,
                            provider: name,
                            submit_attempts: attempts,
                        };
                    }
                    Ok(TxState::Rejected { reason }) => {
                        log.record(format!(
                            "poll {poll_round} via {}: rejected on-chain ({reason})",
                            provider.name()
                        ));
                        return RecoveryResult::RejectedOnChain { reason };
                    }
                    Ok(TxState::Pending) | Ok(TxState::Submitted) => {
                        log.record(format!(
                            "poll {poll_round} via {}: still pending",
                            provider.name()
                        ));
                    }
                    Ok(TxState::Expired {
                        max_ledger,
                        latest_ledger,
                    }) => {
                        log.record(format!(
                            "poll {poll_round} via {}: expired (latest ledger {latest_ledger} > max ledger {max_ledger})",
                            provider.name()
                        ));
                        return RecoveryResult::Expired {
                            max_ledger,
                            latest_ledger,
                        };
                    }
                    Ok(TxState::Unknown) | Ok(TxState::NotSubmitted) => {
                        log.record(format!(
                            "poll {poll_round} via {}: hash unknown to this provider",
                            provider.name()
                        ));
                    }
                    Err(err) => {
                        log.record(format!(
                            "poll {poll_round} via {}: error ({err})",
                            provider.name()
                        ));
                    }
                }
            }

            let backoff = (self.backoff)(
                poll_round,
                self.policy.base_backoff,
                self.policy.max_backoff,
            );
            log.record(format!("backing off {backoff:?} before next poll round"));
            if poll_round < self.policy.max_poll_rounds {
                (self.sleep)(backoff);
            }
        }

        log.record(
            "poll rounds exhausted without a final verdict -- escalate to operator".to_string(),
        );
        RecoveryResult::ExhaustedNeedsOperator {
            last_known: TxState::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let base = Duration::from_millis(100);
        let max = Duration::from_secs(5);
        assert_eq!(backoff_schedule(1, base, max), Duration::from_millis(100));
        assert_eq!(backoff_schedule(2, base, max), Duration::from_millis(200));
        assert_eq!(backoff_schedule(3, base, max), Duration::from_millis(400));
        assert_eq!(backoff_schedule(6, base, max), Duration::from_millis(3200));
        assert_eq!(
            backoff_schedule(7, base, max),
            max,
            "must cap instead of overflowing"
        );
        assert_eq!(
            backoff_schedule(20, base, max),
            max,
            "large attempts must still cap, not overflow"
        );
    }

    #[test]
    fn jittered_backoff_stays_within_half_to_full_delay() {
        let base = Duration::from_millis(100);
        let max = Duration::from_secs(5);
        for attempt in 1..=10 {
            let full = backoff_schedule(attempt, base, max);
            let d = backoff_with_jitter(attempt, base, max);
            assert!(d >= full / 2 && d <= full, "attempt {attempt}: {d:?}");
        }
    }

    #[test]
    fn classify_matches_the_documented_retry_classes() {
        assert_eq!(
            classify(&SubmitOutcome::Definite(RpcError::Timeout)),
            RetryClass::SafeToRetry
        );
        assert_eq!(
            classify(&SubmitOutcome::Ambiguous(RpcError::Timeout)),
            RetryClass::MustPollFirst
        );
        assert_eq!(
            classify(&SubmitOutcome::Ack(TxState::Rejected {
                reason: "bad auth".into()
            })),
            RetryClass::DoNotRetrySameTx
        );
        assert_eq!(
            classify(&SubmitOutcome::Ack(TxState::Accepted { ledger: 42 })),
            RetryClass::NoRetryNeeded
        );
        assert_eq!(
            classify(&SubmitOutcome::Ack(TxState::Expired {
                max_ledger: 10,
                latest_ledger: 11
            })),
            RetryClass::SafeToRebuild
        );
    }

    fn bounds() -> TxBounds {
        TxBounds {
            max_ledger: 100,
            source_account: "GSOURCE".to_string(),
            sequence: 42,
        }
    }

    #[test]
    fn max_ledger_is_latest_plus_window_and_saturates() {
        assert_eq!(max_ledger_for(1_000, DEFAULT_LEDGER_WINDOW), 1_060);
        assert_eq!(max_ledger_for(u32::MAX - 1, 60), u32::MAX);
    }

    #[test]
    fn resolve_included_states_are_final() {
        let accepted = TxState::Accepted { ledger: 90 };
        assert_eq!(
            resolve(&accepted, &bounds(), Some(200), Some(42)),
            Resolution::Included(accepted)
        );
        let rejected = TxState::Rejected { reason: "x".into() };
        assert_eq!(
            resolve(&rejected, &bounds(), None, None),
            Resolution::Included(rejected)
        );
    }

    #[test]
    fn resolve_unknown_before_max_ledger_is_uncertain() {
        assert_eq!(
            resolve(&TxState::Unknown, &bounds(), Some(100), Some(41)),
            Resolution::Uncertain,
            "maxLedger itself can still include the transaction"
        );
    }

    #[test]
    fn resolve_unknown_after_max_ledger_is_expired() {
        assert_eq!(
            resolve(&TxState::Unknown, &bounds(), Some(101), Some(41)),
            Resolution::Expired {
                max_ledger: 100,
                latest_ledger: 101
            }
        );
    }

    #[test]
    fn resolve_pending_is_never_expired() {
        assert_eq!(
            resolve(&TxState::Pending, &bounds(), Some(500), Some(41)),
            Resolution::Uncertain
        );
    }

    #[test]
    fn resolve_without_ledger_data_is_uncertain() {
        assert_eq!(
            resolve(&TxState::Unknown, &bounds(), None, None),
            Resolution::Uncertain
        );
    }

    #[test]
    fn resolve_sequence_reached_or_passed_is_consumed() {
        for seq in [42, 43] {
            assert_eq!(
                resolve(&TxState::Unknown, &bounds(), Some(50), Some(seq)),
                Resolution::SequenceConsumed { consumed_by: None }
            );
        }
    }

    struct FakeRestoreSubmitter {
        protocol: u32,
        built: Vec<(RestoreFootprint, u64)>,
    }

    impl RestoreSubmitter for FakeRestoreSubmitter {
        fn protocol_version(&self) -> u32 {
            self.protocol
        }

        fn build_restore_tx(
            &mut self,
            footprint: &RestoreFootprint,
            fee: u64,
        ) -> Result<SignedTx, RestoreError> {
            self.built.push((footprint.clone(), fee));
            Ok(SignedTx::new("restore-hash", "restore-xdr"))
        }
    }

    fn archived_simulation() -> SimulationResult {
        SimulationResult {
            restore_preamble: Some(RestorePreamble {
                footprint: RestoreFootprint {
                    keys: vec!["attestation:abc".to_string()],
                },
                min_resource_fee: 100,
            }),
            min_resource_fee: 50,
        }
    }

    #[test]
    fn restore_before_submit_skips_when_nothing_archived() {
        let mut provider = mock::ScriptedProvider::new("p");
        provider.push_simulation(Ok(SimulationResult::default()));
        let mut submitter = FakeRestoreSubmitter {
            protocol: 20,
            built: Vec::new(),
        };
        let mut log = RecoveryLog::new();
        let outcome = restore_before_submit(
            &mut provider,
            &SignedTx::new("h", "x"),
            &mut submitter,
            &mut log,
        )
        .unwrap();
        assert_eq!(outcome, RestoreOutcome::NoRestoreNeeded);
        assert!(submitter.built.is_empty());
    }

    #[test]
    fn restore_before_submit_uses_auto_restore_on_new_protocol() {
        let mut provider = mock::ScriptedProvider::new("p");
        provider.push_simulation(Ok(archived_simulation()));
        let mut submitter = FakeRestoreSubmitter {
            protocol: AUTO_RESTORE_PROTOCOL,
            built: Vec::new(),
        };
        let mut log = RecoveryLog::new();
        let outcome = restore_before_submit(
            &mut provider,
            &SignedTx::new("h", "x"),
            &mut submitter,
            &mut log,
        )
        .unwrap();
        assert!(matches!(outcome, RestoreOutcome::AutoRestored { .. }));
        assert!(
            submitter.built.is_empty(),
            "auto-restore must not submit a separate transaction"
        );
    }

    #[test]
    fn restore_before_submit_submits_explicit_restore_on_old_protocol() {
        let mut provider = mock::ScriptedProvider::new("p");
        provider.push_simulation(Ok(archived_simulation()));
        provider.push_restore(SubmitOutcome::Ack(TxState::Accepted { ledger: 7 }));
        let mut submitter = FakeRestoreSubmitter {
            protocol: 20,
            built: Vec::new(),
        };
        let mut log = RecoveryLog::new();
        let outcome = restore_before_submit(
            &mut provider,
            &SignedTx::new("h", "x"),
            &mut submitter,
            &mut log,
        )
        .unwrap();
        assert_eq!(
            outcome,
            RestoreOutcome::Restored {
                ledger: 7,
                footprint: RestoreFootprint {
                    keys: vec!["attestation:abc".to_string()]
                }
            }
        );
        assert_eq!(submitter.built.len(), 1);
        assert!(
            submitter.built[0].1 >= 100,
            "restore fee must cover the preamble's min resource fee"
        );
    }

    #[test]
    fn restore_before_submit_reports_ambiguous_restore() {
        let mut provider = mock::ScriptedProvider::new("p");
        provider.push_simulation(Ok(archived_simulation()));
        provider.push_restore(SubmitOutcome::Ambiguous(RpcError::Timeout));
        let mut submitter = FakeRestoreSubmitter {
            protocol: 20,
            built: Vec::new(),
        };
        let mut log = RecoveryLog::new();
        let err = restore_before_submit(
            &mut provider,
            &SignedTx::new("h", "x"),
            &mut submitter,
            &mut log,
        )
        .unwrap_err();
        assert!(matches!(err, RestoreError::RestoreAmbiguous(_)));
    }
}
