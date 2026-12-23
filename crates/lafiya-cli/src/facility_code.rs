//! Normalization and hashing of external facility codes.
//!
//! Implements `docs/specs/facility-identifiers.md`. The contract only accepts
//! normalized input, so operators' codes go through here before enrolment.
//! `packages/verifier-sdk/src/facility-code.ts` is the TypeScript twin; both
//! are pinned by `docs/specs/vectors/facility-code-vectors.json`.

use anyhow::{bail, Result};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

const DOMAIN: &[u8] = b"lafiya.facility.v1";
const MAX_CODE_LEN: usize = 64;

/// NFKC, drop ASCII whitespace, require ASCII, uppercase.
fn fold(label: &str, raw: &str) -> Result<String> {
    let folded: String = raw
        .nfkc()
        .filter(|c| !matches!(c, ' ' | '\t'..='\r'))
        .collect();
    if !folded.is_ascii() {
        bail!("{label} `{raw}` contains characters outside ASCII");
    }
    Ok(folded.to_ascii_uppercase())
}

fn is_alnum(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn check_code(label: &str, code: String) -> Result<String> {
    if code.len() > MAX_CODE_LEN {
        bail!("{label} is longer than {MAX_CODE_LEN} characters");
    }
    if !code.split(['-', '/']).all(is_alnum) {
        bail!("{label} `{code}` must be letters and digits separated by single `-` or `/`");
    }
    Ok(code)
}

/// Normalize a jurisdiction to `CC` or `CC-SSS`.
pub fn normalize_jurisdiction(raw: &str) -> Result<String> {
    let value = fold("jurisdiction", raw)?;
    let (country, subdivision) = match value.split_once('-') {
        Some((country, subdivision)) => (country, Some(subdivision)),
        None => (value.as_str(), None),
    };
    let country_ok = country.len() == 2 && country.bytes().all(|b| b.is_ascii_uppercase());
    let subdivision_ok = subdivision.is_none_or(|s| s.len() <= 3 && is_alnum(s));
    if !country_ok || !subdivision_ok {
        bail!("jurisdiction `{raw}` is not an ISO 3166 code such as `NG` or `NG-LA`");
    }
    Ok(value)
}

/// Normalize an issuing authority, e.g. `FMOH`.
pub fn normalize_authority(raw: &str) -> Result<String> {
    check_code("authority", fold("authority", raw)?)
}

/// Normalize a facility code. `jurisdiction` must already be normalized; its
/// country prefix is removed from the code because it is hashed separately.
pub fn normalize_facility_code(jurisdiction: &str, raw: &str) -> Result<String> {
    let folded = fold("facility code", raw)?;
    let prefix = format!("{}-", &jurisdiction[..2]);
    check_code(
        "facility code",
        folded.trim_start_matches(prefix.as_str()).to_string(),
    )
}

/// The contract's `hash_external_code`, for already normalized input.
pub fn external_code_hash(jurisdiction: &str, code: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hasher.update([1]);
    hasher.update(&jurisdiction.as_bytes()[..2]);
    hasher.update([0]);
    hasher.update(code.as_bytes());
    hasher.finalize().into()
}
