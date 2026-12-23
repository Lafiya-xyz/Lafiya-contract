//! Recomputes `attester-registry`'s rolling commitment over attester-set
//! events (`get_attester_set_commitment`, ADR 0017).

use sha2::{Digest, Sha256};
use stellar_xdr::{Limits, ScVal, WriteXdr};

use crate::decode::parse_scval;

/// Events the contract folds into the commitment. Must match the events
/// published through `publish_set_event` in `attester-registry`.
pub const SET_EVENTS: &[&str] = &[
    "attester_added",
    "attester_info_updated",
    "attester_removed",
    "attester_revoked",
    "attester_suspended",
    "attester_reinstated",
    "attester_rotated",
    "attester_removal_scheduled",
    "attester_removal_cancelled",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetCommitment {
    pub acc: [u8; 32],
    pub mutation_seq: u64,
}

impl SetCommitment {
    /// Parse the `(BytesN<32>, u64)` returned by the contract.
    pub fn parse(v: &ScVal) -> Option<Self> {
        let ScVal::Vec(Some(items)) = v else {
            return None;
        };
        match items.as_slice() {
            [ScVal::Bytes(acc), ScVal::U64(mutation_seq)] => Some(Self {
                acc: acc.as_slice().try_into().ok()?,
                mutation_seq: *mutation_seq,
            }),
            _ => None,
        }
    }

    /// Fold one event: `acc = sha256(acc || topics_xdr || data_xdr)`.
    pub fn fold(&mut self, topics: &[String], value: &str) -> Result<(), String> {
        let mut hasher = Sha256::new();
        hasher.update(self.acc);
        for b64 in topics.iter().map(String::as_str).chain([value]) {
            let xdr = parse_scval(b64)?
                .to_xdr(Limits::none())
                .map_err(|e| e.to_string())?;
            hasher.update(xdr);
        }
        self.acc = hasher.finalize().into();
        self.mutation_seq += 1;
        Ok(())
    }
}
