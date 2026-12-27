//! wasm-bindgen surface for the `lafiya-qr` codec (issue #911).
//!
//! Compiled only with `--features wasm`. The exported functions mirror the
//! TypeScript decoder in `packages/verifier-sdk/src/qr.ts` so the SDK can use
//! the Rust codec in the browser and fall back to TypeScript when the WASM
//! bundle is unavailable.
//!
//! The payload is returned as a JSON string rather than a `JsValue` so the
//! module stays free of `serde-wasm-bindgen` and the bundle stays small.

use wasm_bindgen::prelude::*;

/// Parse a `lafiya:v1?...` payload, returning a JSON object on success and a
/// JSON-encoded error message on failure.
///
/// JSON shape (all numeric fields are decimal strings, absent when unset):
/// `{ "network", "contractId", "recordHash", "facilityId"?, "facilitySeq"?,
///    "attestedAt"?, "issuedAt"?, "validUntil"? }`
#[wasm_bindgen]
pub fn parse_qr_payload(text: &str) -> Result<String, JsValue> {
    let payload = crate::parse_v1_payload(text).map_err(|e| JsValue::from_str(&e))?;
    Ok(payload.to_json())
}

/// Encode a payload given as the same JSON shape returned by
/// [`parse_qr_payload`] back into a `lafiya:v1?...` string.
#[wasm_bindgen]
pub fn encode_qr_payload(json: &str) -> Result<String, JsValue> {
    let payload = crate::V1Payload::from_json(json).map_err(|e| JsValue::from_str(&e))?;
    payload.to_qr_string().map_err(|e| JsValue::from_str(&e))
}

/// Version of the WASM codec, used by the SDK to detect a stale bundle.
#[wasm_bindgen]
pub fn codec_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}
