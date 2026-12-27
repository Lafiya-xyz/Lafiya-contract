//! Rust implementation of the verification-result model
//! (`docs/specs/verification-model.md`).
//!
//! [`evaluate`] maps the normalized inputs of `verification-model.json` to a
//! verdict, the precedence rule that produced it, and the offline qualifier.
//! It must agree with `scripts/verification_model.py` and the TypeScript SDK
//! (`packages/verifier-sdk/src/model.ts`) on every input:
//! `scripts/differential_verification.py` runs all three over generated
//! scenarios and fails on any difference.

use serde::{Deserialize, Serialize};

/// `model_version` of the truth table this crate implements.
pub const MODEL_VERSION: &str = "1.0.0";

/// Verdicts in precedence order (spec section 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    WrongNetwork,
    Indeterminate,
    NotFound,
    Revoked,
    AttesterCompromised,
    AttesterRemoved,
    FacilityUntrusted,
    Expired,
    AttesterSuspended,
    Superseded,
    Verified,
}

/// The precedence rule (spec section 3) that produced a verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NetworkMismatch,
    AttestationReadFailed,
    AttestationMissing,
    Revoked,
    AttesterStatusReadFailed,
    CompromiseWindow,
    AttesterRemoved,
    FacilityDeactivationFraud,
    AgeExceedsPolicy,
    AttesterSuspended,
    Superseded,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Qualifier {
    AsOfBundle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadStatus {
    Ok,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttesterStatus {
    Active,
    Suspended,
    Removed,
}

/// Why a facility was deactivated (spec section 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeactivationReason {
    Closed,
    LicenceLapsed,
    Fraud,
}

/// Facility state as read by the verifier. `deactivated_at` is the ledger
/// timestamp of the deactivation; it is only meaningful when
/// `deactivation_reason` is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FacilityStatus {
    pub deactivation_reason: Option<DeactivationReason>,
    pub deactivated_at: Option<u64>,
}

/// `default_input` of `verification-model.json`. Unknown fields are
/// rejected so a new model input cannot be silently ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub network_matches: bool,
    pub attestation_read: ReadStatus,
    pub attester_status_read: ReadStatus,
    pub attestation_found: bool,
    pub revoked: bool,
    pub attester_status: AttesterStatus,
    pub attested_in_compromise_window: bool,
    /// Ledger timestamp of the attestation, compared against the facility
    /// deactivation timestamp.
    pub attested_at: u64,
    /// `None` when the attestation was not scoped to a facility.
    pub facility: Option<FacilityStatus>,
    pub age_exceeds_policy: bool,
    pub superseded: bool,
    pub offline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub verdict: Verdict,
    pub reason: Reason,
    pub qualifier: Option<Qualifier>,
}

impl Outcome {
    /// Stable, human-readable explanation of the verdict for reason traces.
    pub fn explain(&self) -> &'static str {
        match self.reason {
            Reason::NetworkMismatch => "card was issued for a different network",
            Reason::AttestationReadFailed => "attestation state could not be read",
            Reason::AttestationMissing => "no attestation found for this card",
            Reason::Revoked => "attestation has been revoked",
            Reason::AttesterStatusReadFailed => "attester status could not be read",
            Reason::CompromiseWindow => "attestation falls within an attester compromise window",
            Reason::AttesterRemoved => "attester has been removed",
            Reason::FacilityDeactivationFraud => {
                "attesting facility was deactivated for fraud"
            }
            Reason::AgeExceedsPolicy => "attestation age exceeds the policy limit",
            Reason::AttesterSuspended => "attester is suspended",
            Reason::Superseded => "attestation has been superseded",
            Reason::None => "attestation is valid",
        }
    }
}

/// Evaluate the model for one fully-populated input.
pub fn evaluate(i: &Input) -> Outcome {
    let qualifier = i.offline.then_some(Qualifier::AsOfBundle);
    let (verdict, reason) = if !i.network_matches {
        (Verdict::WrongNetwork, Reason::NetworkMismatch)
    } else if i.attestation_read != ReadStatus::Ok {
        (Verdict::Indeterminate, Reason::AttestationReadFailed)
    } else if !i.attestation_found {
        (Verdict::NotFound, Reason::AttestationMissing)
    } else if i.revoked {
        (Verdict::Revoked, Reason::Revoked)
    // Everything below depends on attester state; never guess it.
    } else if i.attester_status_read != ReadStatus::Ok {
        (Verdict::Indeterminate, Reason::AttesterStatusReadFailed)
    } else if i.attested_in_compromise_window {
        (Verdict::AttesterCompromised, Reason::CompromiseWindow)
    } else if i.attester_status == AttesterStatus::Removed {
        (Verdict::AttesterRemoved, Reason::AttesterRemoved)
    // A facility deactivated for fraud taints the attestations it already
    // made. The registry refuses facility-scoped attestations afterwards.
    } else if facility_untrusted(i) {
        (Verdict::FacilityUntrusted, Reason::FacilityDeactivationFraud)
    } else if i.age_exceeds_policy {
        (Verdict::Expired, Reason::AgeExceedsPolicy)
    } else if i.attester_status == AttesterStatus::Suspended {
        (Verdict::AttesterSuspended, Reason::AttesterSuspended)
    } else if i.superseded {
        (Verdict::Superseded, Reason::Superseded)
    } else {
        (Verdict::Verified, Reason::None)
    };
    Outcome {
        verdict,
        reason,
        qualifier,
    }
}

/// Whether a fraud deactivation taints the attestation, i.e. it was made at
/// or before the deactivation. `closed` and `licence_lapsed` never do.
fn facility_untrusted(i: &Input) -> bool {
    let Some(facility) = i.facility else {
        return false;
    };
    if facility.deactivation_reason != Some(DeactivationReason::Fraud) {
        return false;
    }
    match facility.deactivated_at {
        Some(deactivated_at) => i.attested_at <= deactivated_at,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value};

    const TABLE: &str = include_str!("../../../docs/specs/verification-model.json");

    #[test]
    fn truth_table() {
        let table: Value = serde_json::from_str(TABLE).unwrap();
        assert_eq!(table["model_version"], MODEL_VERSION);
        let defaults = table["default_input"].as_object().unwrap();
        for case in table["cases"].as_array().unwrap() {
            let mut input: Map<String, Value> = defaults.clone();
            for (k, v) in case["input"].as_object().unwrap() {
                input.insert(k.clone(), v.clone());
            }
            let input: Input = serde_json::from_value(Value::Object(input)).unwrap();
            let got = serde_json::to_value(evaluate(&input)).unwrap();
            assert_eq!(got["verdict"], case["verdict"], "case {}", case["id"]);
            assert_eq!(got["reason"], case["reason"], "case {}", case["id"]);
            assert_eq!(
                got["qualifier"],
                case.get("qualifier").cloned().unwrap_or(Value::Null),
                "case {}",
                case["id"]
            );
        }
    }
}
