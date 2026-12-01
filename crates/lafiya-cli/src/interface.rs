//! Runtime interface negotiation against a deployed contract.
//!
//! Every Lafiya contract exposes `get_interface() -> InterfaceInfo`. The CLI
//! calls it once per session and refuses to operate, with a clear message,
//! when the contract is of the wrong kind or older than this CLI requires.
//! `contract_kind` is a weak identity check, not proof of authenticity.

use serde::Deserialize;

/// The `Command` trait and `Context`/`Output` types live in `commands/mod.rs`.
/// Command modules (`commands/attester.rs`, `commands/attestation.rs`, …)
/// implement `Command` for their clap `Subcommand` derives and are unit-tested
/// against a mock RPC. This module only holds the shared argument parsers and
/// interface negotiation used by those commands.

/// Arguments for the `restore` subcommand: re-fund (restore) an archived
/// attestation entry so proofs over it become readable again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreArgs {
    /// Hex-encoded record hash of the archived attestation.
    pub record_hash: String,
    /// Optional ledger horizon to extend the entry's TTL to. When `None` the
    /// contract applies its default restoration horizon.
    pub extend_to: Option<u32>,
}

impl RestoreArgs {
    /// Parse `restore <record_hash> [--extend-to <ledger>]`.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut record_hash: Option<String> = None;
        let mut extend_to: Option<u32> = None;
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if arg == "--extend-to" {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| "--extend-to requires a ledger value".to_string())?;
                let parsed = value
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --extend-to value {value:?}: {e}"))?;
                extend_to = Some(parsed);
                i += 2;
                continue;
            }
            if arg.starts_with("--") {
                return Err(format!("unknown flag {arg}"));
            }
            if record_hash.is_some() {
                return Err(format!("unexpected extra argument {arg}"));
            }
            record_hash = Some(arg.clone());
            i += 1;
        }
        let record_hash = record_hash.ok_or_else(|| "restore requires <record_hash>".to_string())?;
        Ok(Self {
            record_hash,
            extend_to,
        })
    }
}

/// Arguments for the `dispute` subcommand: a patient-signed flag over an
/// attestation commitment. The signature uses the QR-spec patient scheme with
/// domain separation; the CLI only transports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisputeArgs {
    /// Hex-encoded record hash being disputed.
    pub record_hash: String,
    /// Hex-encoded patient signer public key.
    pub signer: String,
    /// Hex-encoded signature over the domain-separated dispute commitment.
    pub signature: String,
}

impl DisputeArgs {
    /// Parse `dispute <record_hash> --signer <key> --signature <sig>`.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut record_hash: Option<String> = None;
        let mut signer: Option<String> = None;
        let mut signature: Option<String> = None;
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            let mut take_value = |name: &str| -> Result<String, String> {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| format!("{name} requires a value"))?;
                Ok(value.clone())
            };
            match arg.as_str() {
                "--signer" => {
                    signer = Some(take_value("--signer")?);
                    i += 2;
                }
                "--signature" => {
                    signature = Some(take_value("--signature")?);
                    i += 2;
                }
                other if other.starts_with("--") => {
                    return Err(format!("unknown flag {other}"));
                }
                other => {
                    if record_hash.is_some() {
                        return Err(format!("unexpected extra argument {other}"));
                    }
                    record_hash = Some(other.to_string());
                    i += 1;
                }
            }
        }
        let record_hash =
            record_hash.ok_or_else(|| "dispute requires <record_hash>".to_string())?;
        let signer = signer.ok_or_else(|| "dispute requires --signer <key>".to_string())?;
        let signature =
            signature.ok_or_else(|| "dispute requires --signature <sig>".to_string())?;
        Ok(Self {
            record_hash,
            signer,
            signature,
        })
    }
}

/// Decoded `InterfaceInfo` as printed (JSON) by `stellar contract invoke`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct InterfaceInfo {
    pub contract_kind: String,
    pub interface_version: u32,
    pub features: Vec<String>,
    pub schema_version: u32,
    pub event_version: u32,
}

impl InterfaceInfo {
    #[allow(dead_code)]
    pub fn supports(&self, feature: &str) -> bool {
        self.features.iter().any(|f| f == feature)
    }
}

/// What this CLI build needs from a contract of a given kind.
#[derive(Debug, Clone, Copy)]
pub struct Requirement {
    pub contract_kind: &'static str,
    pub min_interface_version: u32,
}

pub const ATTESTER_REGISTRY: Requirement = Requirement {
    contract_kind: "lafiya_attester_registry",
    min_interface_version: 2,
};

pub const ATTESTATION_REGISTRY: Requirement = Requirement {
    contract_kind: "lafiya_attestation_registry",
    min_interface_version: 1,
};

pub const INCENTIVE_POOL: Requirement = Requirement {
    contract_kind: "lafiya_incentive_pool",
    min_interface_version: 2,
};

/// Feature flag: the pool keys accounting per asset and accepts an asset
/// parameter on deposit/claim/payout operations.
pub const FEATURE_MULTI_ASSET: &str = "multi_asset";

/// Feature flag: the approver can push disbursements to opt-in payout
/// bindings via `disburse`.
pub const FEATURE_PUSH_DISBURSEMENT: &str = "push_disbursement";

/// Feature flag: approvals issued by a compromised approver can be voided
/// with `void_approvals_since`.
pub const FEATURE_APPROVER_REVOCATION: &str = "approver_revocation";

/// Feature flag: payout caps are enforced per stable identity key rather than
/// per attester address.
pub const FEATURE_IDENTITY_CAPS: &str = "identity_caps";

/// Capabilities the CLI expects from an incentive pool. Each is negotiated
/// through `get_interface()`; a pool missing any of them is too old to operate
/// against safely.
pub const INCENTIVE_POOL_FEATURES: &[&str] = &[
    FEATURE_MULTI_ASSET,
    FEATURE_PUSH_DISBURSEMENT,
    FEATURE_APPROVER_REVOCATION,
    FEATURE_IDENTITY_CAPS,
];

/// Check the raw `get_interface` output against `req` and, when `features` is
/// non-empty, require every listed feature to be advertised.
///
/// This is the strict form used for contracts whose newer capabilities change
/// on-chain semantics (e.g. the incentive pool). Callers that only need the
/// version check use [`negotiate`].
pub fn negotiate_with_features(
    contract_id: &str,
    raw: Option<&str>,
    req: Requirement,
    features: &[&str],
) -> Result<InterfaceInfo, String> {
    let info = negotiate(contract_id, raw, req)?;
    let missing: Vec<&str> = features
        .iter()
        .copied()
        .filter(|f| !info.supports(f))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "contract {contract_id} is a {} interface v{} but does not advertise required \
             feature(s) {}; upgrade the contract or use an older CLI",
            info.contract_kind,
            info.interface_version,
            missing.join(", ")
        ));
    }
    Ok(info)
}

/// Negotiate the incentive pool, requiring every capability in
/// [`INCENTIVE_POOL_FEATURES`].
pub fn negotiate_incentive_pool(
    contract_id: &str,
    raw: Option<&str>,
) -> Result<InterfaceInfo, String> {
    negotiate_with_features(contract_id, raw, INCENTIVE_POOL, INCENTIVE_POOL_FEATURES)
}

/// Feature flag: attester-registry exposes `bond_reconcile()` and includes the
/// bond accounting invariant in `check_invariants()`.
pub const FEATURE_BOND_RECONCILE: &str = "bond_reconcile";

/// Feature flag: attester-registry exposes permissionless `try_promote()` with
/// a versioned probation policy.
pub const FEATURE_PROBATION_PROMOTION: &str = "probation_promotion";

/// Feature flag: incentive-pool supports vesting grants (`claim_vested`,
/// `forfeit`) with reserved vesting liabilities in its solvency accounting.
pub const FEATURE_VESTING: &str = "vesting";

/// Features this CLI build knows how to drive, per contract kind.
pub fn required_features(req: Requirement) -> &'static [&'static str] {
    match req.contract_kind {
        "lafiya_attester_registry" => &[FEATURE_BOND_RECONCILE, FEATURE_PROBATION_PROMOTION],
        "lafiya_incentive_pool" => &[FEATURE_VESTING],
        _ => &[],
    }
}

/// Check the raw `get_interface` output against `req`.
///
/// `raw` is `None` when the call failed, which means the contract predates
/// `get_interface` (interface v0).
pub fn negotiate(
    contract_id: &str,
    raw: Option<&str>,
    req: Requirement,
) -> Result<InterfaceInfo, String> {
    let Some(raw) = raw else {
        return Err(format!(
            "contract {contract_id} does not implement get_interface (interface v0); \
             this CLI requires {} >= v{}",
            req.contract_kind, req.min_interface_version
        ));
    };
    let info: InterfaceInfo = serde_json::from_str(raw.trim()).map_err(|e| {
        format!("contract {contract_id} returned an unreadable get_interface result: {e}")
    })?;
    if info.contract_kind != req.contract_kind {
        return Err(format!(
            "contract {contract_id} is a {}, expected {}",
            info.contract_kind, req.contract_kind
        ));
    }
    if info.interface_version < req.min_interface_version {
        return Err(format!(
            "contract {contract_id} is interface v{}; this CLI requires >= v{}",
            info.interface_version, req.min_interface_version
        ));
    }
    let missing: Vec<&str> = required_features(req)
        .iter()
        .copied()
        .filter(|f| !info.supports(f))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "contract {contract_id} ({}) is missing required feature(s): {}; \
             upgrade the contract or use an older CLI",
            info.contract_kind,
            missing.join(", ")
        ));
    }
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW: &str = r#"{"contract_kind":"lafiya_attester_registry","interface_version":2,
        "features":["pause","roles","bond_reconcile","probation_promotion"],
        "schema_version":2,"event_version":1}"#;

    const POOL: &str = r#"{"contract_kind":"lafiya_incentive_pool","interface_version":2,
        "features":["pause","vesting"],"schema_version":2,"event_version":1}"#;

    #[test]
    fn accepts_current_contract_and_reports_features() {
        let info = negotiate("CDX", Some(NEW), ATTESTER_REGISTRY).unwrap();
        assert_eq!(info.interface_version, 2);
        assert!(info.supports("pause"));
        assert!(info.supports(FEATURE_BOND_RECONCILE));
        assert!(!info.supports("attest_many"));
    }

    #[test]
    fn accepts_pool_with_vesting() {
        let info = negotiate("CDX", Some(POOL), INCENTIVE_POOL).unwrap();
        assert!(info.supports(FEATURE_VESTING));
    }

    #[test]
    fn rejects_contract_missing_required_features() {
        let old = r#"{"contract_kind":"lafiya_attester_registry","interface_version":2,
            "features":["pause","roles"],"schema_version":2,"event_version":1}"#;
        let err = negotiate("CDX", Some(old), ATTESTER_REGISTRY).unwrap_err();
        assert!(err.contains(FEATURE_BOND_RECONCILE), "{err}");
        assert!(err.contains(FEATURE_PROBATION_PROMOTION), "{err}");
    }

    #[test]
    fn rejects_pool_without_vesting() {
        let old = r#"{"contract_kind":"lafiya_incentive_pool","interface_version":2,
            "features":["pause"],"schema_version":2,"event_version":1}"#;
        let err = negotiate("CDX", Some(old), INCENTIVE_POOL).unwrap_err();
        assert!(err.contains(FEATURE_VESTING), "{err}");
    }

    #[test]
    fn rejects_old_contract_without_get_interface() {
        let err = negotiate("CDX", None, ATTESTER_REGISTRY).unwrap_err();
        assert!(err.contains("interface v0"), "{err}");
    }

    #[test]
    fn rejects_older_interface_version() {
        let req = Requirement {
            min_interface_version: 3,
            ..ATTESTER_REGISTRY
        };
        let err = negotiate("CDX", Some(NEW), req).unwrap_err();
        assert_eq!(err, "contract CDX is interface v2; this CLI requires >= v3");
    }

    #[test]
    fn rejects_wrong_contract_kind() {
        let err = negotiate("CDX", Some(NEW), ATTESTATION_REGISTRY).unwrap_err();
        assert!(
            err.contains("expected lafiya_attestation_registry"),
            "{err}"
        );
    }

    #[test]
    fn rejects_garbage_output() {
        let err = negotiate("CDX", Some("not json"), ATTESTER_REGISTRY).unwrap_err();
        assert!(err.contains("unreadable"), "{err}");
    }

    const POOL_V2: &str = r#"{"contract_kind":"lafiya_incentive_pool","interface_version":2,
        "features":["vesting","multi_asset","push_disbursement","approver_revocation","identity_caps"],
        "schema_version":3,"event_version":2}"#;

    #[test]
    fn accepts_pool_with_all_required_features() {
        let info = negotiate_incentive_pool("CPOOL", Some(POOL_V2)).unwrap();
        assert_eq!(info.interface_version, 2);
        for feature in INCENTIVE_POOL_FEATURES {
            assert!(info.supports(feature), "missing {feature}");
        }
    }

    #[test]
    fn rejects_pool_at_old_interface_version() {
        let old = r#"{"contract_kind":"lafiya_incentive_pool","interface_version":1,
            "features":["vesting","multi_asset","push_disbursement","approver_revocation","identity_caps"],
            "schema_version":2,"event_version":1}"#;
        let err = negotiate_incentive_pool("CPOOL", Some(old)).unwrap_err();
        assert!(err.contains("interface v1"), "{err}");
        assert!(err.contains(">= v2"), "{err}");
    }

    #[test]
    fn rejects_pool_missing_a_feature() {
        let partial = r#"{"contract_kind":"lafiya_incentive_pool","interface_version":2,
            "features":["vesting","multi_asset","push_disbursement"],
            "schema_version":3,"event_version":2}"#;
        let err = negotiate_incentive_pool("CPOOL", Some(partial)).unwrap_err();
        assert!(err.contains("approver_revocation"), "{err}");
        assert!(err.contains("identity_caps"), "{err}");
        assert!(!err.contains("multi_asset"), "{err}");
    }

    #[test]
    fn rejects_pool_without_get_interface() {
        let err = negotiate_incentive_pool("CPOOL", None).unwrap_err();
        assert!(err.contains("interface v0"), "{err}");
    }

    #[test]
    fn rejects_non_pool_contract_as_pool() {
        let err = negotiate_incentive_pool("CDX", Some(NEW)).unwrap_err();
        assert!(err.contains("expected lafiya_incentive_pool"), "{err}");
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_restore_with_and_without_horizon() {
        let bare = RestoreArgs::parse(&argv(&["abcd"])).unwrap();
        assert_eq!(bare.record_hash, "abcd");
        assert_eq!(bare.extend_to, None);

        let with = RestoreArgs::parse(&argv(&["abcd", "--extend-to", "1000"])).unwrap();
        assert_eq!(with.record_hash, "abcd");
        assert_eq!(with.extend_to, Some(1000));
    }

    #[test]
    fn restore_rejects_missing_hash_and_bad_horizon() {
        assert!(RestoreArgs::parse(&argv(&[])).unwrap_err().contains("record_hash"));
        assert!(RestoreArgs::parse(&argv(&["abcd", "--extend-to", "x"]))
            .unwrap_err()
            .contains("invalid --extend-to"));
        assert!(RestoreArgs::parse(&argv(&["abcd", "--bogus"]))
            .unwrap_err()
            .contains("unknown flag"));
    }

    #[test]
    fn parses_dispute_with_signer_and_signature() {
        let args = DisputeArgs::parse(&argv(&[
            "abcd",
            "--signer",
            "key",
            "--signature",
            "sig",
        ]))
        .unwrap();
        assert_eq!(args.record_hash, "abcd");
        assert_eq!(args.signer, "key");
        assert_eq!(args.signature, "sig");
    }

    #[test]
    fn dispute_requires_signer_and_signature() {
        assert!(DisputeArgs::parse(&argv(&["abcd"]))
            .unwrap_err()
            .contains("--signer"));
        assert!(DisputeArgs::parse(&argv(&["abcd", "--signer", "key"]))
            .unwrap_err()
            .contains("--signature"));
    }

    #[test]
    fn accepts_facility_registry_contract() {
        let raw = r#"{"contract_kind":"lafiya_facility_registry","interface_version":1,
            "features":["portable_ids"],"schema_version":1,"event_version":1}"#;
        let info = negotiate("CDX", Some(raw), FACILITY_REGISTRY).unwrap();
        assert!(info.supports("portable_ids"));
    }

    #[test]
    fn deactivation_reason_round_trips() {
        for reason in [
            DeactivationReason::Closed,
            DeactivationReason::LicenceLapsed,
            DeactivationReason::Fraud,
        ] {
            assert_eq!(DeactivationReason::parse(reason.code()).unwrap(), reason);
        }
        assert_eq!(
            DeactivationReason::parse("licence-lapsed").unwrap(),
            DeactivationReason::LicenceLapsed
        );
        assert!(DeactivationReason::parse("bogus")
            .unwrap_err()
            .contains("invalid --reason"));
    }

    #[test]
    fn parses_facility_enroll() {
        let args = FacilityEnrollArgs::parse(&argv(&[
            "ab",
            "--jurisdiction",
            "NG",
            "--issuing-authority",
            "FMOH",
            "--facility-code",
            "F-001",
            "--operator",
            "key",
        ]))
        .unwrap();
        assert_eq!(args.facility_id, "ab");
        assert_eq!(args.jurisdiction, "NG");
        assert_eq!(args.issuing_authority, "FMOH");
        assert_eq!(args.facility_code, "F-001");
        assert_eq!(args.operator, "key");
    }

    #[test]
    fn facility_enroll_requires_all_fields() {
        assert!(FacilityEnrollArgs::parse(&argv(&["ab"]))
            .unwrap_err()
            .contains("--jurisdiction"));
        assert!(FacilityEnrollArgs::parse(&argv(&["ab", "--jurisdiction", "NG"]))
            .unwrap_err()
            .contains("--issuing-authority"));
    }

    #[test]
    fn parses_facility_deactivate() {
        let args = FacilityDeactivateArgs::parse(&argv(&[
            "ab",
            "--reason",
            "fraud",
            "--effective-at",
            "1700",
            "--operator",
            "key",
        ]))
        .unwrap();
        assert_eq!(args.facility_id, "ab");
        assert_eq!(args.reason, DeactivationReason::Fraud);
        assert_eq!(args.effective_at, 1700);
        assert_eq!(args.operator, "key");
    }

    #[test]
    fn facility_deactivate_rejects_bad_reason_and_timestamp() {
        assert!(FacilityDeactivateArgs::parse(&argv(&[
            "ab",
            "--reason",
            "bogus",
            "--effective-at",
            "1",
            "--operator",
            "k",
        ]))
        .unwrap_err()
        .contains("invalid --reason"));
        assert!(FacilityDeactivateArgs::parse(&argv(&[
            "ab",
            "--reason",
            "closed",
            "--effective-at",
            "x",
            "--operator",
            "k",
        ]))
        .unwrap_err()
        .contains("invalid --effective-at"));
    }

    #[test]
    fn parses_facility_reactivate() {
        let args =
            FacilityReactivateArgs::parse(&argv(&["ab", "--operator", "key"])).unwrap();
        assert_eq!(args.facility_id, "ab");
        assert_eq!(args.operator, "key");
        assert!(FacilityReactivateArgs::parse(&argv(&["ab"]))
            .unwrap_err()
            .contains("--operator"));
    }

    #[test]
    fn parses_facility_affiliation() {
        let args = FacilityAffiliationArgs::parse(
            &argv(&["ab", "--attester", "att", "--operator", "key"]),
            "affiliate",
        )
        .unwrap();
        assert_eq!(args.facility_id, "ab");
        assert_eq!(args.attester, "att");
        assert_eq!(args.operator, "key");
        assert!(FacilityAffiliationArgs::parse(&argv(&["ab"]), "disaffiliate")
            .unwrap_err()
            .contains("--attester"));
    }

    #[test]
    fn parses_facility_show_and_list_affiliations() {
        let show = FacilityShowArgs::parse(&argv(&["ab"])).unwrap();
        assert_eq!(show.facility_id, "ab");
        assert!(FacilityShowArgs::parse(&argv(&[])).unwrap_err().contains("facility_id"));

        let list = FacilityListAffiliationsArgs::parse(&argv(&[
            "ab", "--cursor", "c1", "--limit", "10",
        ]))
        .unwrap();
        assert_eq!(list.facility_id, "ab");
        assert_eq!(list.cursor.as_deref(), Some("c1"));
        assert_eq!(list.limit, Some(10));
        assert!(FacilityListAffiliationsArgs::parse(&argv(&["ab", "--limit", "x"]))
            .unwrap_err()
            .contains("invalid --limit"));
    }

    #[test]
    fn decodes_facility_record_and_affiliations() {
        let record: FacilityRecord = serde_json::from_str(
            r#"{"facility_id":"ab","legacy_id":7,"jurisdiction":"NG",
                "issuing_authority":"FMOH","facility_code":"F-001","operator":"key",
                "active":false,"deactivation_reason":"fraud","deactivated_at":1700}"#,
        )
        .unwrap();
        assert_eq!(record.legacy_id, Some(7));
        assert_eq!(record.deactivation_reason.as_deref(), Some("fraud"));
        assert_eq!(record.deactivated_at, Some(1700));

        let affiliations: FacilityAffiliations =
            serde_json::from_str(r#"{"attesters":["a","b"],"next_cursor":"c2"}"#).unwrap();
        assert_eq!(affiliations.attesters.len(), 2);
        assert_eq!(affiliations.next_cursor.as_deref(), Some("c2"));
    }

    #[test]
    fn decodes_simulation_preview() {
        let preview: FacilitySimulationPreview =
            serde_json::from_str(r#"{"success":true,"fee_stroops":100}"#).unwrap();
        assert!(preview.success);
        assert_eq!(preview.fee_stroops, Some(100));
        assert_eq!(preview.result, None);
    }
}
