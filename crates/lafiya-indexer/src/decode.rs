//! Raw `getEvents` entries and their decoding into typed Lafiya events
//! (schemas in `docs/events.md`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use stellar_xdr::{Limits, ReadXdr, ScVal};

// Decoders for every known event are generated from the shared event spec in
// `crates/lafiya-events/build.rs` (see `docs/events.md`). The handwritten
// helpers below only cover the shared XDR plumbing and the admin/unknown
// fallbacks.
include!(concat!(env!("OUT_DIR"), "/event_decoders.rs"));

/// A contract event as returned by Soroban RPC `getEvents` (and as read from
/// a backfill export).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawEvent {
    pub id: String,
    pub ledger: u32,
    pub ledger_closed_at: String,
    pub contract_id: String,
    pub tx_hash: String,
    /// Base64 XDR `ScVal` topics.
    pub topic: Vec<String>,
    /// Base64 XDR `ScVal` data.
    pub value: String,
    #[serde(default = "default_true")]
    pub in_successful_contract_call: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LafiyaEvent {
    AttesterAdded {
        attester: String,
    },
    AttesterRemoved {
        attester: String,
    },
    AttesterSuspended {
        attester: String,
    },
    AttesterReinstated {
        attester: String,
    },
    AttesterInfoUpdated {
        attester: String,
    },
    /// Full post-state of an attester after any mutation, so indexers can
    /// rebuild the attesters table without storage reads.
    AttesterStateChanged {
        attester: String,
        status: String,
        tier: String,
        region: String,
        probation: bool,
        info_hash: String,
        seq: u64,
    },
    AttestationRecorded {
        record_hash: String,
        attester: String,
        timestamp: u64,
    },
    AttestationRevoked {
        record_hash: String,
    },
    /// A status-list segment published for a given epoch.
    StatusListSegmentPublished {
        epoch: u64,
        index: u64,
        segment_hash: String,
    },
    /// A status-list root activated for a given epoch.
    StatusListRootSet {
        epoch: u64,
        root: String,
    },
    /// A revocation bit explicitly cleared via the unrevoke path.
    StatusListUnrevoked {
        epoch: u64,
        index: u64,
        bit: u64,
    },
    /// An approval of a work item by an attester.
    WorkItemApproved {
        work_item_id: u64,
        attester: String,
        amount: i128,
    },
    /// A claim (payout) against an approved work item.
    WorkItemClaimed {
        work_item_id: u64,
        attester: String,
        amount: i128,
    },
    /// A withdrawal of funds from the incentive pool.
    PoolWithdrawn {
        recipient: String,
        amount: i128,
    },
    /// The incentive pool was paused.
    PoolPaused {
        by: String,
    },
    /// The incentive pool was unpaused.
    PoolUnpaused {
        by: String,
    },
    /// An attester exited probation through the objective criteria.
    ProbationCompleted {
        attester: String,
    },
    /// A vesting grant was created for an attester.
    VestingGrantCreated {
        grant_id: u64,
        attester: String,
        amount: i128,
    },
    /// A vested amount was claimed from a grant.
    VestingClaimed {
        grant_id: u64,
        attester: String,
        amount: i128,
    },
    /// The unvested remainder of a grant was forfeited back to the pool.
    VestingForfeited {
        grant_id: u64,
        attester: String,
        amount: i128,
    },
    /// Slashed bond funds were swept to their destination.
    BondSwept {
        recipient: String,
        amount: i128,
    },
    /// The bond module's accounting was reconciled.
    BondReconciled {
        by: String,
    },
    /// Administration events, with their topic fields rendered as strings.
    Admin {
        name: String,
        fields: Map<String, Value>,
    },
    /// An event name this indexer does not know; kept in `raw_events` only.
    Unknown {
        name: String,
    },
}

impl LafiyaEvent {
    pub fn name(&self) -> &str {
        match self {
            Self::AttesterAdded { .. } => "attester_added",
            Self::AttesterRemoved { .. } => "attester_removed",
            Self::AttesterSuspended { .. } => "attester_suspended",
            Self::AttesterReinstated { .. } => "attester_reinstated",
            Self::AttesterInfoUpdated { .. } => "attester_info_updated",
            Self::AttesterStateChanged { .. } => "attester_state_changed",
            Self::AttestationRecorded { .. } => "attestation_recorded",
            Self::AttestationRevoked { .. } => "attestation_revoked",
            Self::StatusListSegmentPublished { .. } => "status_list_segment_published",
            Self::StatusListRootSet { .. } => "status_list_root_set",
            Self::StatusListUnrevoked { .. } => "status_list_unrevoked",
            Self::WorkItemApproved { .. } => "work_item_approved",
            Self::WorkItemClaimed { .. } => "work_item_claimed",
            Self::PoolWithdrawn { .. } => "pool_withdrawn",
            Self::PoolPaused { .. } => "pool_paused",
            Self::PoolUnpaused { .. } => "pool_unpaused",
            Self::ProbationCompleted { .. } => "probation_completed",
            Self::VestingGrantCreated { .. } => "vesting_grant_created",
            Self::VestingClaimed { .. } => "vesting_claimed",
            Self::VestingForfeited { .. } => "vesting_forfeited",
            Self::BondSwept { .. } => "bond_swept",
            Self::BondReconciled { .. } => "bond_reconciled",
            Self::Admin { name, .. } | Self::Unknown { name } => name,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("event {id}: {reason}")]
pub struct DecodeError {
    pub id: String,
    pub reason: String,
}

/// Topic field names (after the prefix symbol) of administration events.
const ADMIN_EVENTS: &[(&str, &[&str])] = &[
    ("admin_transferred", &["previous_admin", "new_admin"]),
    ("initialized", &["admin"]),
    ("paused", &["by"]),
    ("unpaused", &["by"]),
    ("upgraded", &["new_wasm_hash"]),
    ("attester_registry_repointed", &["previous", "new"]),
];

/// Highest event schema version this decoder understands. Bumping this
/// requires golden fixtures under `tests/fixtures/events/v{n}/` (enforced by
/// `tests/schema_fixtures.rs`).
pub const SUPPORTED_EVENT_SCHEMA_VERSION: u32 = 2;

/// Schema version of an event, read from the `schema_version` field of its
/// data map. Events emitted before versioning carry no field and are v1.
pub fn schema_version(raw: &RawEvent) -> u32 {
    match parse_scval(&raw.value) {
        Ok(data) => match map_field(&data, "schema_version") {
            Some(ScVal::U32(v)) => *v,
            Some(ScVal::U64(v)) => u32::try_from(*v).unwrap_or(u32::MAX),
            _ => 1,
        },
        Err(_) => 1,
    }
}

/// The (contract, topic, version) triple of an event that the indexer does
/// not know how to decode. These are quarantined into `raw_events_unknown`
/// rather than dropped or mis-parsed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnknownEvent {
    pub contract_id: String,
    pub topic: String,
    pub version: u32,
    pub reason: String,
}

/// Outcome of decoding a raw event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedEvent {
    /// A known event decoded by the generated decoders.
    Known(LafiyaEvent),
    /// An unknown (contract, topic, version) triple; quarantine it.
    Unknown(UnknownEvent),
}

/// Decode an event using the generated decoders. Known events are decoded
/// strictly; unknown event names, unknown future schema versions and
/// undecodable topics are returned as [`DecodedEvent::Unknown`] so callers
/// can quarantine them instead of silently dropping them.
pub fn decode_event(raw: &RawEvent) -> Result<DecodedEvent, DecodeError> {
    let err = |reason: String| DecodeError {
        id: raw.id.clone(),
        reason,
    };
    let topics = raw
        .topic
        .iter()
        .map(|t| parse_scval(t))
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    let name = match topics.first().and_then(symbol) {
        Some(name) => name,
        None => {
            return Ok(DecodedEvent::Unknown(UnknownEvent {
                contract_id: raw.contract_id.clone(),
                topic: String::new(),
                version: schema_version(raw),
                reason: "first topic is not a symbol".into(),
            }))
        }
    };
    let version = schema_version(raw);
    if version > SUPPORTED_EVENT_SCHEMA_VERSION {
        tracing::warn!(
            event_id = %raw.id,
            contract_id = %raw.contract_id,
            topic = %name,
            schema_version = version,
            supported = SUPPORTED_EVENT_SCHEMA_VERSION,
            "unknown future event schema version; quarantining raw event"
        );
        return Ok(DecodedEvent::Unknown(UnknownEvent {
            contract_id: raw.contract_id.clone(),
            topic: name,
            version,
            reason: format!(
                "unsupported schema version {version} (max {SUPPORTED_EVENT_SCHEMA_VERSION})"
            ),
        }));
    }
    match decode_generated(&name, &topics, raw).map_err(err)? {
        Some(event) => Ok(DecodedEvent::Known(event)),
        None => match ADMIN_EVENTS.iter().find(|(n, _)| *n == name) {
            Some((_, field_names)) => {
                let mut fields = Map::new();
                for (i, field) in field_names.iter().enumerate() {
                    let v = topics
                        .get(i + 1)
                        .ok_or_else(|| err(format!("missing topic {}", i + 1)))?;
                    fields.insert((*field).into(), Value::String(render(v)));
                }
                Ok(DecodedEvent::Known(LafiyaEvent::Admin {
                    name,
                    fields,
                }))
            }
            None => Ok(DecodedEvent::Unknown(UnknownEvent {
                contract_id: raw.contract_id.clone(),
                topic: name,
                version,
                reason: "unknown event topic".into(),
            })),
        },
    }
}

/// Decode a known event, returning `LafiyaEvent::Unknown` for unknown event
/// names and unknown future schema versions (preserving the raw event).
pub fn decode(raw: &RawEvent) -> Result<LafiyaEvent, DecodeError> {
    match decode_event(raw)? {
        DecodedEvent::Known(event) => Ok(event),
        DecodedEvent::Unknown(unknown) => Ok(LafiyaEvent::Unknown {
            name: unknown.topic,
        }),
    }
}

/// Decode an event, preserving events from unknown future schema versions
/// raw and flagged instead of guessing at their shape.
pub fn decode_versioned(raw: &RawEvent) -> Result<LafiyaEvent, DecodeError> {
    decode(raw)
}

pub fn parse_scval(b64: &str) -> Result<ScVal, String> {
    ScVal::from_xdr_base64(b64, Limits::none()).map_err(|e| format!("invalid ScVal XDR: {e}"))
}

pub fn symbol(v: &ScVal) -> Option<String> {
    match v {
        ScVal::Symbol(s) => std::str::from_utf8(s.as_slice()).ok().map(Into::into),
        _ => None,
    }
}

pub fn address(v: &ScVal) -> Option<String> {
    match v {
        ScVal::Address(a) => Some(a.to_string()),
        _ => None,
    }
}

pub fn bytes_hex(v: &ScVal) -> Option<String> {
    match v {
        ScVal::Bytes(b) => Some(hex::encode(b.as_slice())),
        _ => None,
    }
}

/// Look up an `i128`-valued symbol-keyed field of a contract struct encoded as
/// an `ScMap`.
pub fn map_i128(v: &ScVal, key: &str) -> Option<i128> {
    match map_field(v, key) {
        Some(ScVal::I128(p)) => Some(i128::from_le_bytes(
            p.0.to_le_bytes()
                .iter()
                .chain(p.1.to_le_bytes().iter())
                .copied()
                .collect::<Vec<_>>()
                .try_into()
                .ok()?,
        )),
        _ => None,
    }
}

/// Look up a symbol-keyed field of a contract struct encoded as an `ScMap`.
pub fn map_field<'a>(v: &'a ScVal, key: &str) -> Option<&'a ScVal> {
    match v {
        ScVal::Map(Some(m)) => m
            .iter()
            .find(|e| symbol(&e.key).as_deref() == Some(key))
            .map(|e| &e.val),
        _ => None,
    }
}

fn render(v: &ScVal) -> String {
    address(v)
        .or_else(|| bytes_hex(v))
        .or_else(|| symbol(v))
        .unwrap_or_else(|| format!("{v:?}"))
}

/// Ledger sequence encoded in an RPC event id / cursor
/// (`<19-digit TOID>-<10-digit index>`, TOID = ledger << 32 | ...).
pub fn cursor_ledger(cursor: &str) -> Option<u32> {
    let toid: u64 = cursor.split('-').next()?.parse().ok()?;
    u32::try_from(toid >> 32).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellar_xdr::{
        AccountId, PublicKey, ScAddress, ScMap, ScMapEntry, ScSymbol, Uint256, WriteXdr,
    };

    fn addr() -> (ScVal, String) {
        let a = ScAddress::Account(AccountId(PublicKey::PublicKeyTypeEd25519(Uint256([7; 32]))));
        let s = a.to_string();
        (ScVal::Address(a), s)
    }

    fn b64(v: ScVal) -> String {
        v.to_xdr_base64(Limits::none()).unwrap()
    }

    fn sym(s: &str) -> ScVal {
        ScVal::Symbol(ScSymbol(s.try_into().unwrap()))
    }

    fn raw(topic: Vec<ScVal>, value: ScVal) -> RawEvent {
        RawEvent {
            id: "0000000429496733696-0000000000".into(),
            ledger: 100,
            ledger_closed_at: "2026-01-01T00:00:00Z".into(),
            contract_id: "C".into(),
            tx_hash: "00".into(),
            topic: topic.into_iter().map(b64).collect(),
            value: b64(value),
            in_successful_contract_call: true,
        }
    }

    #[test]
    fn decodes_attestation_recorded() {
        let (addr, addr_str) = addr();
        let data = ScVal::Map(Some(ScMap(
            vec![
                ScMapEntry {
                    key: sym("attester"),
                    val: addr,
                },
                ScMapEntry {
                    key: sym("timestamp"),
                    val: ScVal::U64(42),
                },
            ]
            .try_into()
            .unwrap(),
        )));
        let hash = ScVal::Bytes(vec![0xab; 32].try_into().unwrap());
        let ev = decode(&raw(vec![sym("attestation_recorded"), hash], data)).unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::AttestationRecorded {
                record_hash: "ab".repeat(32),
                attester: addr_str,
                timestamp: 42,
            }
        );
    }

    #[test]
    fn decodes_admin_and_unknown_events() {
        let (addr, addr_str) = addr();
        let ev = decode(&raw(vec![sym("paused"), addr], ScVal::Map(None))).unwrap();
        assert_eq!(ev.name(), "paused");
        assert!(
            matches!(ev, LafiyaEvent::Admin { fields, .. } if fields["by"] == addr_str.as_str())
        );
        let ev = decode(&raw(vec![sym("something_new")], ScVal::Void)).unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::Unknown {
                name: "something_new".into()
            }
        );
    }

    #[test]
    fn rejects_malformed_known_event() {
        assert!(decode(&raw(vec![sym("attester_added")], ScVal::Void)).is_err());
    }

    #[test]
    fn decodes_attester_state_changed() {
        let (addr, addr_str) = addr();
        let data = ScVal::Map(Some(ScMap(
            vec![
                ScMapEntry {
                    key: sym("status"),
                    val: sym("active"),
                },
                ScMapEntry {
                    key: sym("tier"),
                    val: sym("gold"),
                },
                ScMapEntry {
                    key: sym("region"),
                    val: sym("north"),
                },
                ScMapEntry {
                    key: sym("probation"),
                    val: ScVal::Bool(true),
                },
                ScMapEntry {
                    key: sym("info_hash"),
                    val: ScVal::Bytes(vec![0xcd; 32].try_into().unwrap()),
                },
                ScMapEntry {
                    key: sym("seq"),
                    val: ScVal::U64(9),
                },
            ]
            .try_into()
            .unwrap(),
        )));
        let ev = decode(&raw(vec![sym("attester_state_changed"), addr], data)).unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::AttesterStateChanged {
                attester: addr_str,
                status: "active".into(),
                tier: "gold".into(),
                region: "north".into(),
                probation: true,
                info_hash: "cd".repeat(32),
                seq: 9,
            }
        );
        assert_eq!(ev.name(), "attester_state_changed");
    }

    #[test]
    fn rejects_malformed_attester_state_changed() {
        let (addr, _) = addr();
        assert!(decode(&raw(
            vec![sym("attester_state_changed"), addr],
            ScVal::Map(None)
        ))
        .is_err());
    }

    fn amount_map(amount: i128) -> ScVal {
        let (hi, lo) = ((amount >> 64) as u64, amount as u64);
        ScVal::Map(Some(ScMap(
            vec![ScMapEntry {
                key: sym("amount"),
                val: ScVal::I128(stellar_xdr::Int128Parts { hi, lo }),
            }]
            .try_into()
            .unwrap(),
        )))
    }

    #[test]
    fn decodes_pool_events() {
        let (addr, addr_str) = addr();
        let ev = decode(&raw(
            vec![sym("work_item_approved"), ScVal::U64(7), addr.clone()],
            amount_map(1_000),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::WorkItemApproved {
                work_item_id: 7,
                attester: addr_str.clone(),
                amount: 1_000,
            }
        );
        let ev = decode(&raw(
            vec![sym("work_item_claimed"), ScVal::U64(7), addr.clone()],
            amount_map(500),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::WorkItemClaimed {
                work_item_id: 7,
                attester: addr_str.clone(),
                amount: 500,
            }
        );
        let ev = decode(&raw(
            vec![sym("pool_withdrawn"), addr.clone()],
            amount_map(250),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::PoolWithdrawn {
                recipient: addr_str.clone(),
                amount: 250,
            }
        );
        let ev = decode(&raw(vec![sym("pool_paused"), addr.clone()], ScVal::Void)).unwrap();
        assert_eq!(ev, LafiyaEvent::PoolPaused { by: addr_str.clone() });
        let ev = decode(&raw(vec![sym("pool_unpaused"), addr], ScVal::Void)).unwrap();
        assert_eq!(ev, LafiyaEvent::PoolUnpaused { by: addr_str });
    }

    fn bytes_map(key: &str, bytes: &[u8]) -> ScVal {
        ScVal::Map(Some(ScMap(
            vec![ScMapEntry {
                key: sym(key),
                val: ScVal::Bytes(bytes.to_vec().try_into().unwrap()),
            }]
            .try_into()
            .unwrap(),
        )))
    }

    #[test]
    fn decodes_status_list_events() {
        let ev = decode(&raw(
            vec![
                sym("status_list_segment_published"),
                ScVal::U64(3),
                ScVal::U64(1),
            ],
            bytes_map("segment_hash", &[0xcd; 32]),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::StatusListSegmentPublished {
                epoch: 3,
                index: 1,
                segment_hash: "cd".repeat(32),
            }
        );
        let ev = decode(&raw(
            vec![sym("status_list_root_set"), ScVal::U64(3)],
            bytes_map("root", &[0xef; 32]),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::StatusListRootSet {
                epoch: 3,
                root: "ef".repeat(32),
            }
        );
        let ev = decode(&raw(
            vec![
                sym("status_list_unrevoked"),
                ScVal::U64(3),
                ScVal::U64(1),
            ],
            ScVal::Map(Some(ScMap(
                vec![ScMapEntry {
                    key: sym("bit"),
                    val: ScVal::U64(9),
                }]
                .try_into()
                .unwrap(),
            ))),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::StatusListUnrevoked {
                epoch: 3,
                index: 1,
                bit: 9,
            }
        );
    }

    #[test]
    fn rejects_malformed_status_list_event() {
        assert!(decode(&raw(
            vec![sym("status_list_root_set"), ScVal::U64(1)],
            ScVal::Void
        ))
        .is_err());
        assert!(decode(&raw(
            vec![sym("status_list_segment_published"), ScVal::U64(1)],
            bytes_map("segment_hash", &[0; 32])
        ))
        .is_err());
    }

    #[test]
    fn rejects_malformed_pool_event() {
        assert!(decode(&raw(vec![sym("work_item_approved")], ScVal::Void)).is_err());
        assert!(decode(&raw(
            vec![sym("pool_withdrawn"), ScVal::U64(1)],
            amount_map(1)
        ))
        .is_err());
    }

    #[test]
    fn decodes_probation_completed() {
        let (addr, addr_str) = addr();
        let ev = decode(&raw(vec![sym("probation_completed"), addr], ScVal::Void)).unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::ProbationCompleted {
                attester: addr_str
            }
        );
    }

    #[test]
    fn decodes_vesting_events() {
        let (addr, addr_str) = addr();
        let ev = decode(&raw(
            vec![sym("vesting_grant_created"), ScVal::U64(3), addr.clone()],
            amount_map(1_000),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::VestingGrantCreated {
                grant_id: 3,
                attester: addr_str.clone(),
                amount: 1_000,
            }
        );
        let ev = decode(&raw(
            vec![sym("vesting_claimed"), ScVal::U64(3), addr.clone()],
            amount_map(400),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::VestingClaimed {
                grant_id: 3,
                attester: addr_str.clone(),
                amount: 400,
            }
        );
        let ev = decode(&raw(
            vec![sym("vesting_forfeited"), ScVal::U64(3), addr],
            amount_map(600),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::VestingForfeited {
                grant_id: 3,
                attester: addr_str,
                amount: 600,
            }
        );
    }

    #[test]
    fn decodes_bond_events() {
        let (addr, addr_str) = addr();
        let ev = decode(&raw(
            vec![sym("bond_swept"), addr.clone()],
            amount_map(75),
        ))
        .unwrap();
        assert_eq!(
            ev,
            LafiyaEvent::BondSwept {
                recipient: addr_str.clone(),
                amount: 75,
            }
        );
        let ev = decode(&raw(vec![sym("bond_reconciled"), addr], ScVal::Void)).unwrap();
        assert_eq!(ev, LafiyaEvent::BondReconciled { by: addr_str });
    }

    #[test]
    fn rejects_malformed_new_events() {
        assert!(decode(&raw(vec![sym("probation_completed")], ScVal::Void)).is_err());
        assert!(decode(&raw(
            vec![sym("vesting_grant_created"), ScVal::U64(1)],
            amount_map(1)
        ))
        .is_err());
        assert!(decode(&raw(vec![sym("bond_swept")], amount_map(1))).is_err());
        assert!(decode(&raw(vec![sym("bond_reconciled")], ScVal::Void)).is_err());
    }

    #[test]
    fn cursor_ledger_extracts_ledger() {
        let toid = 123u64 << 32 | 1 << 12;
        assert_eq!(cursor_ledger(&format!("{toid:019}-0000000003")), Some(123));
        assert_eq!(cursor_ledger("garbage"), None);
    }

    #[test]
    fn unknown_event_version_is_quarantined() {
        let (addr, _) = addr();
        let data = ScVal::Map(Some(ScMap(
            vec![ScMapEntry {
                key: sym("schema_version"),
                val: ScVal::U32(SUPPORTED_EVENT_SCHEMA_VERSION + 1),
            }]
            .try_into()
            .unwrap(),
        )));
        let raw = raw(vec![sym("attester_added"), addr], data);
        let decoded = decode_event(&raw).unwrap();
        match decoded {
            DecodedEvent::Unknown(unknown) => {
                assert_eq!(unknown.contract_id, "C");
                assert_eq!(unknown.topic, "attester_added");
                assert_eq!(unknown.version, SUPPORTED_EVENT_SCHEMA_VERSION + 1);
            }
            other => panic!("expected quarantine, got {other:?}"),
        }
    }

    #[test]
    fn unknown_event_topic_is_quarantined() {
        let raw = raw(vec![sym("something_new")], ScVal::Void);
        match decode_event(&raw).unwrap() {
            DecodedEvent::Unknown(unknown) => {
                assert_eq!(unknown.topic, "something_new");
                assert_eq!(unknown.version, 1);
            }
            other => panic!("expected quarantine, got {other:?}"),
        }
    }
}
