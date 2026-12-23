//! NDEF external-type record for the same canonical CBOR payload used by QR.

use crate::{decode_payload_cbor, encode_payload_cbor, DecodeError, EncodeError, QrPayload};

/// NDEF external record type used by Lafiya cards.
pub const NDEF_TYPE_NAME: &str = "lafiya.xyz:card";

/// NFC Forum tag capacity profiles (usable NDEF payload bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NdefTagProfile {
    pub name: &'static str,
    pub capacity_bytes: usize,
}

pub const NDEF_TAG_PROFILES: &[NdefTagProfile] = &[
    NdefTagProfile {
        name: "NTAG213",
        capacity_bytes: 144,
    },
    NdefTagProfile {
        name: "NTAG215",
        capacity_bytes: 504,
    },
    NdefTagProfile {
        name: "NTAG216",
        capacity_bytes: 888,
    },
];

/// A compact representation of an NDEF external-type record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NdefRecord {
    pub type_name: String,
    pub payload: Vec<u8>,
}

impl NdefRecord {
    pub fn from_payload(
        payload: &QrPayload,
        profile: Option<&NdefTagProfile>,
    ) -> Result<Self, NdefError> {
        let payload = encode_payload_cbor(payload).map_err(NdefError::Encode)?;
        if let Some(profile) = profile {
            if payload.len() > profile.capacity_bytes {
                return Err(NdefError::PayloadTooLarge {
                    profile: profile.name,
                    actual: payload.len(),
                    capacity: profile.capacity_bytes,
                });
            }
        }
        Ok(Self {
            type_name: NDEF_TYPE_NAME.to_string(),
            payload,
        })
    }

    pub fn decode(&self) -> Result<QrPayload, NdefError> {
        if self.type_name != NDEF_TYPE_NAME {
            return Err(NdefError::UnexpectedType(self.type_name.clone()));
        }
        decode_payload_cbor(&self.payload).map_err(NdefError::Decode)
    }
}

#[derive(Debug)]
pub enum NdefError {
    Encode(EncodeError),
    Decode(DecodeError),
    UnexpectedType(String),
    PayloadTooLarge {
        profile: &'static str,
        actual: usize,
        capacity: usize,
    },
}

impl std::fmt::Display for NdefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encode(error) => write!(f, "NDEF payload encode failed: {error}"),
            Self::Decode(error) => write!(f, "NDEF payload decode failed: {error}"),
            Self::UnexpectedType(record_type) => {
                write!(f, "unexpected NDEF record type: {record_type}")
            }
            Self::PayloadTooLarge {
                profile,
                actual,
                capacity,
            } => write!(
                f,
                "payload is too large for {profile}: {actual} bytes exceeds {capacity}"
            ),
        }
    }
}

impl std::error::Error for NdefError {}
