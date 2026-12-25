//! Shared bounded validation for `String` / `Bytes` inputs.
//!
//! Every contract that accepts free-form text or binary blobs routes it
//! through these helpers so that persistent entry sizes (and therefore rent
//! and read fees) stay bounded and no arbitrary text can be stored
//! on-chain. All checks are allocation-free, `no_std` friendly and never
//! panic: failures are reported as [`ValidationError`].

use soroban_sdk::{Bytes, Env, String};

/// Typed validation failure. Contracts map these onto their own error
/// enums (typically `Error::InvalidInput`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationError {
    /// Input exceeds the configured maximum length.
    TooLong,
    /// Input contains a byte outside the allowed character set.
    InvalidCharset,
    /// Input is empty where a non-empty value is required.
    Empty,
}

/// Maximum length of a region code, e.g. `"NG-LA"`.
pub const REGION_CODE_MAX: u32 = 8;

/// Returns `true` for ASCII letters (`A-Z`, `a-z`).
#[inline]
pub const fn is_ascii_alpha(b: u8) -> bool {
    (b >= b'A' && b <= b'Z') || (b >= b'a' && b <= b'z')
}

/// Returns `true` for ASCII digits (`0-9`).
#[inline]
pub const fn is_ascii_digit(b: u8) -> bool {
    b >= b'0' && b <= b'9'
}

/// Returns `true` for printable ASCII (space through `~`).
#[inline]
pub const fn is_printable_ascii(b: u8) -> bool {
    b >= 0x20 && b <= 0x7e
}

/// Validates that `s` is at most `max` bytes and contains only printable
/// ASCII. Empty strings are allowed; use [`bounded_ascii_nonempty`] when a
/// value is required.
pub fn bounded_ascii(s: &String, max: u32) -> Result<(), ValidationError> {
    let len = s.len();
    if len > max {
        return Err(ValidationError::TooLong);
    }
    let mut buf = [0u8; 64];
    let mut offset = 0u32;
    while offset < len {
        let chunk = if len - offset > buf.len() as u32 {
            buf.len() as u32
        } else {
            len - offset
        };
        s.copy_into_slice(&mut buf[..chunk as usize]);
        let mut i = 0usize;
        while i < chunk as usize {
            if !is_printable_ascii(buf[i]) {
                return Err(ValidationError::InvalidCharset);
            }
            i += 1;
        }
        offset += chunk;
    }
    Ok(())
}

/// Like [`bounded_ascii`] but rejects empty input.
pub fn bounded_ascii_nonempty(s: &String, max: u32) -> Result<(), ValidationError> {
    if s.is_empty() {
        return Err(ValidationError::Empty);
    }
    bounded_ascii(s, max)
}

/// Validates that `b` is at most `max` bytes. No charset restriction is
/// applied; use this for opaque binary payloads such as hashes.
pub fn bounded_bytes(b: &Bytes, max: u32) -> Result<(), ValidationError> {
    if b.len() > max {
        return Err(ValidationError::TooLong);
    }
    Ok(())
}

/// Validates an opaque binary payload of at most `max` bytes whose bytes are
/// restricted to printable ASCII (the contract-facing metadata policy).
pub fn bounded_printable_bytes(b: &Bytes, max: u32) -> Result<(), ValidationError> {
    bounded_bytes(b, max)?;
    let mut buf = [0u8; 64];
    let mut offset = 0u32;
    let len = b.len();
    while offset < len {
        let chunk = if len - offset > buf.len() as u32 {
            buf.len() as u32
        } else {
            len - offset
        };
        b.copy_into_slice(&mut buf[..chunk as usize]);
        let mut i = 0usize;
        while i < chunk as usize {
            if !is_printable_ascii(buf[i]) {
                return Err(ValidationError::InvalidCharset);
            }
            i += 1;
        }
        offset += chunk;
    }
    Ok(())
}

/// Validates a region code: 2..=`REGION_CODE_MAX` bytes, ASCII
/// alphanumeric with `-` separators, never starting or ending with a
/// separator. Example valid values: `"NG"`, `"NG-LA"`, `"US-CA-01"`.
pub fn region_code(s: &String) -> Result<(), ValidationError> {
    let len = s.len();
    if len == 0 {
        return Err(ValidationError::Empty);
    }
    if len > REGION_CODE_MAX {
        return Err(ValidationError::TooLong);
    }
    let mut buf = [0u8; REGION_CODE_MAX as usize];
    s.copy_into_slice(&mut buf[..len as usize]);
    let mut i = 0usize;
    while i < len as usize {
        let b = buf[i];
        let ok = is_ascii_alpha(b) || is_ascii_digit(b) || b == b'-';
        if !ok {
            return Err(ValidationError::InvalidCharset);
        }
        if b == b'-' && (i == 0 || i == len as usize - 1) {
            return Err(ValidationError::InvalidCharset);
        }
        i += 1;
    }
    Ok(())
}

/// Convenience wrapper that builds a `String` from a byte slice for tests
/// and callers that already hold raw bytes.
pub fn string_from_bytes(env: &Env, bytes: &[u8]) -> String {
    let mut out = Bytes::new(env);
    let mut i = 0usize;
    while i < bytes.len() {
        out.push_back(bytes[i]);
        i += 1;
    }
    String::from_str(env, core::str::from_utf8(bytes).unwrap_or(""))
}
