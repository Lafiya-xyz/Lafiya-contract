//! Re-exports the bounded-input validators from [`crate::storage`].
//!
//! The validators live beside the storage helpers they protect; this module
//! gives them a stable `lafiya_contract_common::validate` path for contracts
//! that validate before persisting.

pub use crate::storage::validate::{
    bounded_ascii, bounded_ascii_nonempty, bounded_bytes, is_ascii_alpha, is_ascii_digit,
    is_printable_ascii, region_code, string_from_bytes, REGION_CODE_MAX, ValidationError,
};
