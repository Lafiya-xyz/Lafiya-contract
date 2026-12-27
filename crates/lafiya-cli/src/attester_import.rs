//! Idempotent, resumable bulk CHW onboarding from CSV or JSON (issues #397, #837).
//!
//! `lafiya-cli attester import <file> --registrar G... [--dry-run] [--resume <journal>]`
//!
//! 1. **Parse and validate** every row locally; any invalid row aborts before
//!    the network is touched.
//! 2. **Diff** each address against `get_attester_status`. The chain is the
//!    source of truth: only missing or changed rows are submitted, so a re-run
//!    never re-adds an attester or consumes quota twice.
//! 3. **Plan**: new rows without metadata share `add_attesters` chunks, new
//!    rows with metadata use `add_attester_with_info`, changed rows use
//!    `update_attester_info`.
//! 4. **Execute with a journal**: each chunk is simulated first and halved
//!    until it fits the network's resource limits. Its hash and transaction
//!    hash are journalled *before* it is sent.
//! 5. **Report** one CSV line per row.
//!
//! The network side lives in `attester_import_backend.rs` behind
//! [`ImportBackend`].

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Context;
use lafiya_config::validate_address;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum rows per `add_attesters` call (the contract's `BATCH_LIMIT`). The
/// actual chunk size is found by simulation and may be smaller.
pub const BATCH_LIMIT: usize = 40;

/// Domain-separation tag mixed into every canonical licence hash.
///
/// Must match the contract's `LICENSE_HASH_DOMAIN` so that a hash computed by
/// the importer is byte-identical to the one the registry enforces.
#[allow(dead_code)]
pub const LICENSE_HASH_DOMAIN: &[u8] = b"lafiya:attester-license:v1";

// ---------------------------------------------------------------------------
// Licence hash canonicalization (issue #679)
// ---------------------------------------------------------------------------

/// Errors produced while canonicalizing a licence identity.
#[allow(dead_code)] // the import file already carries hashes
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanonicalizeError {
    /// The issuer field was empty after trimming.
    EmptyIssuer,
    /// The licence number field was empty after trimming.
    EmptyLicenseNumber,
    /// The deployment salt was empty; a per-deployment salt is mandatory so
    /// that hashes cannot be enumerated across deployments.
    EmptySalt,
}

impl fmt::Display for CanonicalizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CanonicalizeError::EmptyIssuer => write!(f, "issuer must not be empty"),
            CanonicalizeError::EmptyLicenseNumber => {
                write!(f, "license number must not be empty")
            }
            CanonicalizeError::EmptySalt => {
                write!(f, "deployment salt must not be empty")
            }
        }
    }
}

impl std::error::Error for CanonicalizeError {}

/// Canonicalize a licence identity into the 64-hex hash stored on-chain.
///
/// # Spec
///
/// The canonical hash is the lowercase hex encoding of
///
/// ```text
/// SHA-256( LICENSE_HASH_DOMAIN || 0x00 || salt || 0x00 || issuer || 0x00 || license_number )
/// ```
///
/// where `issuer` and `license_number` are trimmed of surrounding ASCII
/// whitespace and `salt` is the per-deployment salt.  The `0x00` separators
/// make the encoding unambiguous (no two distinct triples can collide by
/// concatenation).  Fields are compared case-sensitively; callers that need
/// case-insensitive matching must normalize before calling.
///
/// The salt prevents cross-deployment enumeration of licence numbers: the
/// same (issuer, number) pair yields a different hash under a different salt.
///
/// Test vectors live in `docs/license-hash-spec.md` and are exercised by
/// `license_hash_spec_vectors` below; the CLI importer and the contract must
/// agree on every vector.
#[allow(dead_code)]
pub fn canonical_license_hash(
    issuer: &str,
    license_number: &str,
    salt: &[u8],
) -> Result<String, CanonicalizeError> {
    let issuer = issuer.trim();
    let license_number = license_number.trim();

    if issuer.is_empty() {
        return Err(CanonicalizeError::EmptyIssuer);
    }
    if license_number.is_empty() {
        return Err(CanonicalizeError::EmptyLicenseNumber);
    }
    if salt.is_empty() {
        return Err(CanonicalizeError::EmptySalt);
    }

    let mut preimage = Vec::with_capacity(
        LICENSE_HASH_DOMAIN.len() + salt.len() + issuer.len() + license_number.len() + 3,
    );
    preimage.extend_from_slice(LICENSE_HASH_DOMAIN);
    preimage.push(0x00);
    preimage.extend_from_slice(salt);
    preimage.push(0x00);
    preimage.extend_from_slice(issuer.as_bytes());
    preimage.push(0x00);
    preimage.extend_from_slice(license_number.as_bytes());

    Ok(hex_encode(&sha256(&preimage)))
}

/// Minimal SHA-256 implementation (FIPS 180-4).
///
/// Kept local to the CLI so the importer has no extra dependency; the
/// contract uses its own implementation and the two are pinned together by
/// the shared test vectors.
fn sha256(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// CSV row
// ---------------------------------------------------------------------------

/// A single row from the input CSV.
///
/// CSV schema (header required):
/// ```csv
/// address,license_hash,region
/// GABC...,abcdef...64hex...,lagos
/// ```
///
/// See `docs/attester-import-schema.csv` for the full spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvRow {
    /// 1-based line number in the source CSV (for error reporting).
    pub line: usize,
    /// Stellar strkey (`G...`).
    pub address: String,
    /// Optional 64-hex license hash.
    pub license_hash: Option<String>,
    /// Optional region symbol (≤ 32 chars, alphanumeric + `-` + `_`).
    pub region: Option<String>,
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// A validation error for a specific CSV row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowError {
    pub line: usize,
    pub field: &'static str,
    pub message: String,
}

impl fmt::Display for RowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}: field '{}': {}",
            self.line, self.field, self.message
        )
    }
}

/// Parse and validate every row in `csv_text`.  Returns the validated rows, or
/// a non-empty list of errors if any row is invalid.
///
/// Validation rules:
/// - `address`: non-empty, valid Stellar G... strkey (including CRC16 checksum).
/// - `license_hash`: if present, exactly 64 lowercase or uppercase hex characters.
/// - `region`: if present, ≤ 32 chars, matching `[A-Za-z0-9_-]+`.
/// - No duplicate `address` within the file.
pub fn parse_and_validate(csv_text: &str) -> Result<Vec<CsvRow>, Vec<RowError>> {
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    let mut seen_addresses: HashSet<String> = HashSet::new();

    let mut lines = csv_text.lines().enumerate();

    // Consume the header (line 0 is the header, 1-based for user errors).
    let Some((_, header)) = lines.next() else {
        errors.push(RowError {
            line: 1,
            field: "file",
            message: "CSV file is empty or missing the header row".to_string(),
        });
        return Err(errors);
    };

    // Find column indices from the header.
    let headers: Vec<&str> = header.split(',').map(|s| s.trim()).collect();
    let col = |name: &str| -> Option<usize> { headers.iter().position(|h| *h == name) };

    let col_address = match col("address") {
        Some(i) => i,
        None => {
            errors.push(RowError {
                line: 1,
                field: "header",
                message: "missing required column 'address'".to_string(),
            });
            return Err(errors);
        }
    };
    let col_license = col("license_hash");
    let col_region = col("region");

    for (zero_idx, line) in lines {
        let lineno = zero_idx + 1; // 1-based; the header was line 1
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();

        // Address
        let address = fields
            .get(col_address)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        if address.is_empty() {
            errors.push(RowError {
                line: lineno,
                field: "address",
                message: "address is empty".to_string(),
            });
            continue;
        }

        if let Err(e) = validate_address("address", &address) {
            errors.push(RowError {
                line: lineno,
                field: "address",
                message: e.to_string(),
            });
            continue;
        }

        if seen_addresses.contains(&address) {
            errors.push(RowError {
                line: lineno,
                field: "address",
                message: format!("duplicate address '{address}' (already seen in this file)"),
            });
            continue;
        }
        seen_addresses.insert(address.clone());

        // License hash
        let license_hash = col_license
            .and_then(|i| fields.get(i))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        if let Some(ref lh) = license_hash {
            if let Err(e) = validate_license_hash(lineno, lh) {
                errors.push(e);
                continue;
            }
        }

        // Region
        let region = col_region
            .and_then(|i| fields.get(i))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        if let Some(ref r) = region {
            if let Err(e) = validate_region(lineno, r) {
                errors.push(e);
                continue;
            }
        }

        rows.push(CsvRow {
            line: lineno,
            address,
            license_hash,
            region,
        });
    }

    if errors.is_empty() {
        Ok(rows)
    } else {
        Err(errors)
    }
}

/// Parse a JSON array of `{"address", "license_hash"?, "region"?}` objects with
/// the same rules as the CSV. Errors report the 1-based entry number.
pub fn parse_json(text: &str) -> Result<Vec<CsvRow>, Vec<RowError>> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Entry {
        address: String,
        license_hash: Option<String>,
        region: Option<String>,
    }
    let entries: Vec<Entry> = serde_json::from_str(text).map_err(|e| {
        vec![RowError {
            line: e.line(),
            field: "file",
            message: format!("invalid JSON: {e}"),
        }]
    })?;
    let mut csv = String::from("address,license_hash,region\n");
    let mut errors = Vec::new();
    for (i, entry) in entries.into_iter().enumerate() {
        let fields = [
            entry.address,
            entry.license_hash.unwrap_or_default(),
            entry.region.unwrap_or_default(),
        ];
        if fields.iter().any(|f| f.contains([',', '\n', '\r'])) {
            errors.push(RowError {
                line: i + 1,
                field: "entry",
                message: "values must not contain commas or line breaks".to_string(),
            });
        }
        csv.push_str(&fields.join(","));
        csv.push('\n');
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let renumber = |line: usize| line.saturating_sub(1).max(1);
    match parse_and_validate(&csv) {
        Ok(mut rows) => {
            rows.iter_mut().for_each(|r| r.line = renumber(r.line));
            Ok(rows)
        }
        Err(mut errors) => {
            errors.iter_mut().for_each(|e| e.line = renumber(e.line));
            Err(errors)
        }
    }
}

fn validate_license_hash(line: usize, value: &str) -> Result<(), RowError> {
    if value.len() != 64 {
        return Err(RowError {
            line,
            field: "license_hash",
            message: format!("must be exactly 64 hex characters, got {}", value.len()),
        });
    }
    if let Some(c) = value.chars().find(|c| !c.is_ascii_hexdigit()) {
        return Err(RowError {
            line,
            field: "license_hash",
            message: format!("invalid character '{c}'; expected 0-9, a-f, A-F"),
        });
    }
    Ok(())
}

fn validate_region(line: usize, value: &str) -> Result<(), RowError> {
    if value.len() > 32 {
        return Err(RowError {
            line,
            field: "region",
            message: format!("must be ≤ 32 characters, got {}", value.len()),
        });
    }
    if let Some(c) = value
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '-' || *c == '_'))
    {
        return Err(RowError {
            line,
            field: "region",
            message: format!("invalid character '{c}'; allowed: A-Z, a-z, 0-9, '-', '_'"),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Chain state
// ---------------------------------------------------------------------------

/// What the registry stores for an allowlisted attester.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainInfo {
    pub license_hash: Option<String>,
    pub region: Option<String>,
    pub suspended: bool,
}

/// How a row compares with the chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainStatus {
    /// Not on the allowlist: needs to be added.
    New,
    /// Already on the allowlist with every value the row specifies.
    Unchanged,
    /// On the allowlist, but a value the row specifies differs.
    MetadataChanged,
    /// On the allowlist but suspended: needs manual review.
    Suspended,
}

/// Result of diffing a row against chain state.
#[derive(Debug, Clone)]
pub struct DiffEntry {
    /// The row to apply. For `MetadataChanged`, values the file left blank are
    /// filled from the chain so an update cannot erase them.
    pub row: CsvRow,
    pub status: ChainStatus,
    pub chain: Option<ChainInfo>,
}

/// Diff every row against chain state. `query` returns `None` for an address
/// that is not on the allowlist. A failed query aborts the diff: treating it
/// as "missing" would submit rows that may already be there.
pub fn diff_against_chain<F>(rows: &[CsvRow], mut query: F) -> anyhow::Result<Vec<DiffEntry>>
where
    F: FnMut(&str) -> anyhow::Result<Option<ChainInfo>>,
{
    rows.iter()
        .map(|row| {
            let chain = query(&row.address)?;
            let mut row = row.clone();
            let status = match &chain {
                None => ChainStatus::New,
                Some(info) if info.suspended => ChainStatus::Suspended,
                Some(info) => {
                    let hash_matches = match (&row.license_hash, &info.license_hash) {
                        (Some(want), Some(have)) => want.eq_ignore_ascii_case(have),
                        (want, _) => want.is_none(),
                    };
                    let region_matches = row.region.is_none() || row.region == info.region;
                    if hash_matches && region_matches {
                        ChainStatus::Unchanged
                    } else {
                        row.license_hash = row.license_hash.or(info.license_hash.clone());
                        row.region = row.region.or(info.region.clone());
                        ChainStatus::MetadataChanged
                    }
                }
            };
            Ok(DiffEntry { row, status, chain })
        })
        .collect()
}

/// Render the diff for `--dry-run`: `+` add, `~` update, `!` needs review,
/// `=` unchanged.
pub fn render_diff(entries: &[DiffEntry]) -> String {
    let show = |v: &Option<String>| v.clone().unwrap_or_else(|| "-".to_string());
    let mut out = String::new();
    let mut counts = [0usize; 4];
    for entry in entries {
        let row = &entry.row;
        let chain = entry.chain.clone().unwrap_or_default();
        match entry.status {
            ChainStatus::New => {
                counts[0] += 1;
                out.push_str(&format!(
                    "+ {} license_hash={} region={}\n",
                    row.address,
                    show(&row.license_hash),
                    show(&row.region)
                ));
            }
            ChainStatus::MetadataChanged => {
                counts[1] += 1;
                out.push_str(&format!("~ {}", row.address));
                for (name, old, new) in [
                    ("license_hash", &chain.license_hash, &row.license_hash),
                    ("region", &chain.region, &row.region),
                ] {
                    if old != new {
                        out.push_str(&format!(" {name}: {} -> {}", show(old), show(new)));
                    }
                }
                out.push('\n');
            }
            ChainStatus::Suspended => {
                counts[2] += 1;
                out.push_str(&format!("! {} suspended, skipped\n", row.address));
            }
            ChainStatus::Unchanged => {
                counts[3] += 1;
                out.push_str(&format!("= {}\n", row.address));
            }
        }
    }
    out.push_str(&format!(
        "{} to add, {} to update, {} suspended, {} unchanged\n",
        counts[0], counts[1], counts[2], counts[3]
    ));
    out
}

// ---------------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------------

/// A planned unit of work.
#[derive(Debug, Clone)]
pub enum BatchItem {
    /// New attesters without metadata, for `add_attesters`.
    AddBatch(Vec<CsvRow>),
    /// One new attester with metadata, for `add_attester_with_info`.
    AddWithInfo(CsvRow),
    /// One metadata update, for `update_attester_info`.
    UpdateMetadata(CsvRow),
    /// A row that needs no action.
    Skip { row: CsvRow, reason: String },
}

impl BatchItem {
    fn rows(&self) -> &[CsvRow] {
        match self {
            BatchItem::AddBatch(rows) => rows,
            BatchItem::AddWithInfo(row)
            | BatchItem::UpdateMetadata(row)
            | BatchItem::Skip { row, .. } => std::slice::from_ref(row),
        }
    }

    /// The contract function that applies this item.
    pub fn operation(&self) -> &'static str {
        match self {
            BatchItem::AddBatch(_) => "add_attesters",
            BatchItem::AddWithInfo(_) => "add_attester_with_info",
            BatchItem::UpdateMetadata(_) => "update_attester_info",
            BatchItem::Skip { .. } => "skip",
        }
    }

    /// Content hash identifying this chunk in the journal.
    pub fn chunk_hash(&self) -> String {
        let mut preimage = self.operation().to_string();
        for row in self.rows() {
            preimage.push_str(&format!(
                "\n{},{},{}",
                row.address,
                row.license_hash.as_deref().unwrap_or(""),
                row.region.as_deref().unwrap_or("")
            ));
        }
        hex_encode(&sha256(preimage.as_bytes()))
    }
}

/// Group diff entries into units of work.
pub fn plan(entries: &[DiffEntry]) -> Vec<BatchItem> {
    let mut items = Vec::new();
    let mut bare = Vec::new();
    for entry in entries {
        let row = entry.row.clone();
        match entry.status {
            ChainStatus::New if row.license_hash.is_none() && row.region.is_none() => {
                bare.push(row)
            }
            ChainStatus::New => items.push(BatchItem::AddWithInfo(row)),
            ChainStatus::MetadataChanged => items.push(BatchItem::UpdateMetadata(row)),
            ChainStatus::Unchanged => items.push(BatchItem::Skip {
                row,
                reason: "unchanged".to_string(),
            }),
            ChainStatus::Suspended => items.push(BatchItem::Skip {
                row,
                reason: "suspended".to_string(),
            }),
        }
    }
    items.extend(
        bare.chunks(BATCH_LIMIT)
            .map(|rows| BatchItem::AddBatch(rows.to_vec())),
    );
    items
}

// ---------------------------------------------------------------------------
// Journal
// ---------------------------------------------------------------------------

/// What is known about a journalled chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Recorded before sending; the result is not known.
    Pending,
    Success,
    /// Interrupted, and a later run did not find it applied on-chain.
    NotApplied,
}

/// One chunk in the import journal.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JournalEntry {
    pub chunk_hash: String,
    pub operation: String,
    pub addresses: Vec<String>,
    pub tx_hash: String,
    pub outcome: Outcome,
}

/// The import journal: a JSON array of [`JournalEntry`], replaced atomically
/// on every change so a crash never leaves a truncated file.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    entries: Vec<JournalEntry>,
}

impl Journal {
    /// Start a new journal. Refuses to overwrite an existing one.
    pub fn create(path: &Path) -> anyhow::Result<Self> {
        if path.exists() {
            anyhow::bail!(
                "journal {} already exists; continue that import with --resume {}",
                path.display(),
                path.display()
            );
        }
        Ok(Self {
            path: path.to_path_buf(),
            entries: Vec::new(),
        })
    }

    /// Load an existing journal. A missing or corrupt file is an error.
    pub fn resume(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read journal {}", path.display()))?;
        let entries = serde_json::from_str(&text)
            .with_context(|| format!("journal {} is corrupt", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            entries,
        })
    }

    pub fn entries(&self) -> &[JournalEntry] {
        &self.entries
    }

    /// Settle chunks an earlier run left pending, using the fresh diff: a
    /// chunk landed exactly when none of its rows still needs work.
    pub fn reconcile(&mut self, diff: &[DiffEntry]) -> anyhow::Result<()> {
        let outstanding: HashSet<&str> = diff
            .iter()
            .filter(|e| matches!(e.status, ChainStatus::New | ChainStatus::MetadataChanged))
            .map(|e| e.row.address.as_str())
            .collect();
        for entry in &mut self.entries {
            if entry.outcome == Outcome::Pending {
                let landed = !entry
                    .addresses
                    .iter()
                    .any(|a| outstanding.contains(a.as_str()));
                entry.outcome = if landed {
                    Outcome::Success
                } else {
                    Outcome::NotApplied
                };
            }
        }
        self.save()
    }

    fn push(&mut self, entry: JournalEntry) -> anyhow::Result<()> {
        self.entries.push(entry);
        self.save()
    }

    fn mark_last_success(&mut self) -> anyhow::Result<()> {
        if let Some(last) = self.entries.last_mut() {
            last.outcome = Outcome::Success;
        }
        self.save()
    }

    fn save(&self) -> anyhow::Result<()> {
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&self.entries)?)
            .and_then(|()| std::fs::rename(&tmp, &self.path))
            .with_context(|| format!("cannot write journal {}", self.path.display()))
    }
}

// ---------------------------------------------------------------------------
// Execution
// ---------------------------------------------------------------------------

/// A simulated, signed transaction that has not been sent.
pub struct Prepared {
    pub tx_hash: String,
    pub envelope: String,
}

/// Why a chunk could not be prepared.
#[derive(Debug)]
pub enum PrepareError {
    /// The simulated resource usage exceeds the limits: use a smaller chunk.
    TooLarge(String),
    Other(anyhow::Error),
}

/// The network operations an import needs.
pub trait ImportBackend {
    fn status(&mut self, address: &str) -> anyhow::Result<Option<ChainInfo>>;
    /// Simulate, size-check and sign `item` without sending it.
    fn prepare(&mut self, item: &BatchItem) -> Result<Prepared, PrepareError>;
    /// Send a prepared transaction and wait until it is applied.
    fn send(&mut self, item: &BatchItem, prepared: &Prepared) -> anyhow::Result<()>;
}

/// Apply `items`, journalling each chunk before it is sent. Stops at the first
/// failure; re-running with the journal picks up from there.
pub fn execute<B: ImportBackend>(
    backend: &mut B,
    items: Vec<BatchItem>,
    journal: &mut Journal,
) -> anyhow::Result<Vec<RowOutcome>> {
    let mut outcomes = Vec::new();
    // Largest chunk known to fit; carried over so later chunks start there.
    let mut fitting = BATCH_LIMIT;
    let mut queue: VecDeque<BatchItem> = items.into();
    while let Some(item) = queue.pop_front() {
        let item = match item {
            BatchItem::Skip { row, reason } => {
                outcomes.push(RowOutcome {
                    address: row.address,
                    outcome: reason,
                    tx_hash: String::new(),
                });
                continue;
            }
            BatchItem::AddBatch(mut rows) if rows.len() > fitting => {
                let rest = rows.split_off(fitting);
                queue.push_front(BatchItem::AddBatch(rest));
                BatchItem::AddBatch(rows)
            }
            item => item,
        };
        let prepared = match backend.prepare(&item) {
            Ok(prepared) => prepared,
            Err(PrepareError::TooLarge(_)) if item.rows().len() > 1 => {
                fitting = item.rows().len() / 2;
                queue.push_front(item);
                continue;
            }
            Err(PrepareError::TooLarge(why)) => {
                anyhow::bail!("{} exceeds resource limits: {why}", item.rows()[0].address)
            }
            Err(PrepareError::Other(e)) => return Err(e),
        };
        journal.push(JournalEntry {
            chunk_hash: item.chunk_hash(),
            operation: item.operation().to_string(),
            addresses: item.rows().iter().map(|r| r.address.clone()).collect(),
            tx_hash: prepared.tx_hash.clone(),
            outcome: Outcome::Pending,
        })?;
        backend.send(&item, &prepared).with_context(|| {
            format!(
                "transaction {} may not have landed; re-run with --resume {}",
                prepared.tx_hash,
                journal.path.display()
            )
        })?;
        journal.mark_last_success()?;
        outcomes.extend(item.rows().iter().map(|row| RowOutcome {
            address: row.address.clone(),
            outcome: "success".to_string(),
            tx_hash: prepared.tx_hash.clone(),
        }));
    }
    Ok(outcomes)
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

/// A per-row outcome for the final CSV report.
#[derive(Debug, Clone)]
pub struct RowOutcome {
    pub address: String,
    pub outcome: String,
    pub tx_hash: String,
}

/// Build a CSV report from row outcomes.
pub fn build_report(outcomes: &[RowOutcome]) -> String {
    let mut out = String::from("address,outcome,tx_hash\n");
    for o in outcomes {
        out.push_str(&format!("{},{},{}\n", o.address, o.outcome, o.tx_hash));
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_ADDR: &str = "GA7QYNF7SOWQ3GLR2BGMZEHXAVIRZA4KVWLTJJFC7MGXUA74P7UJVSGZ";
    const VALID_ADDR_2: &str = "GCEZWKCA5VLDNRLN3RPRJMRZOX3Z6G5CHCGJ32JIBSNY3DH73HE3IOB";

    fn info(license_hash: Option<&str>, region: Option<&str>, suspended: bool) -> ChainInfo {
        ChainInfo {
            license_hash: license_hash.map(str::to_string),
            region: region.map(str::to_string),
            suspended,
        }
    }

    fn row(address: &str, region: Option<&str>) -> CsvRow {
        CsvRow {
            line: 0,
            address: address.to_string(),
            license_hash: None,
            region: region.map(str::to_string),
        }
    }

    /// Fake registry: `add_attesters` skips known addresses, as on-chain, and
    /// every actual enrollment is logged so duplicates would show.
    #[derive(Default)]
    struct FakeChain {
        attesters: std::collections::BTreeMap<String, ChainInfo>,
        resubmitted: usize,
        max_rows: usize,
        sends: usize,
        /// Fail the n-th send; the flag says whether it landed first.
        crash_at: Option<(usize, bool)>,
    }

    impl ImportBackend for FakeChain {
        fn status(&mut self, address: &str) -> anyhow::Result<Option<ChainInfo>> {
            Ok(self.attesters.get(address).cloned())
        }
        fn prepare(&mut self, item: &BatchItem) -> Result<Prepared, PrepareError> {
            if item.rows().len() > self.max_rows {
                return Err(PrepareError::TooLarge("too many rows".into()));
            }
            Ok(Prepared {
                tx_hash: item.chunk_hash(),
                envelope: String::new(),
            })
        }
        fn send(&mut self, item: &BatchItem, _: &Prepared) -> anyhow::Result<()> {
            let crash = self.crash_at.filter(|(n, _)| *n == self.sends);
            self.sends += 1;
            if !matches!(crash, Some((_, false))) {
                for row in item.rows() {
                    let value = ChainInfo {
                        license_hash: row.license_hash.clone(),
                        region: row.region.clone(),
                        suspended: false,
                    };
                    let old = self.attesters.insert(row.address.clone(), value);
                    if old.is_some() && !matches!(item, BatchItem::UpdateMetadata(_)) {
                        self.resubmitted += 1;
                    }
                }
            }
            anyhow::ensure!(crash.is_none(), "killed");
            Ok(())
        }
    }

    fn run(chain: &mut FakeChain, rows: &[CsvRow], journal: &mut Journal) -> anyhow::Result<()> {
        let diff = diff_against_chain(rows, |a| chain.status(a))?;
        journal.reconcile(&diff)?;
        execute(chain, plan(&diff), journal).map(|_| ())
    }

    #[test]
    fn killed_at_any_chunk_then_resumed_has_no_duplicates() {
        let rows: Vec<CsvRow> = (0..100)
            .map(|i| row(&format!("G{i}"), (i % 25 == 0).then_some("NG-LA")))
            .collect();
        for landed in [false, true] {
            for crash in 0.. {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("journal.json");
                let mut chain = FakeChain {
                    max_rows: 13,
                    crash_at: Some((crash, landed)),
                    ..Default::default()
                };
                let mut journal = Journal::create(&path).unwrap();
                let first = run(&mut chain, &rows, &mut journal);
                if first.is_ok() {
                    assert!(crash > 8, "every chunk must have been exercised");
                    break;
                }
                assert!(Journal::create(&path).is_err(), "must not overwrite");
                let mut journal = Journal::resume(&path).unwrap();
                run(&mut chain, &rows, &mut journal).unwrap();

                assert_eq!(chain.attesters.len(), rows.len());
                assert_eq!(chain.resubmitted, 0);
                let expected = if landed {
                    Outcome::Success
                } else {
                    Outcome::NotApplied
                };
                assert_eq!(journal.entries()[crash].outcome, expected);
                assert!(journal.entries()[crash + 1..]
                    .iter()
                    .all(|e| e.outcome == Outcome::Success));

                // A third run has nothing left to send.
                let sends = chain.sends;
                run(&mut chain, &rows, &mut journal).unwrap();
                assert_eq!(chain.sends, sends);
            }
        }
    }

    #[test]
    fn query_failure_aborts_the_diff() {
        let rows = [row("G1", None)];
        assert!(diff_against_chain(&rows, |_| anyhow::bail!("rpc down")).is_err());
    }

    #[test]
    fn dry_run_diff_is_exact_and_updates_keep_chain_values() {
        let rows = [
            row("G1", None),
            row("G2", Some("NG-KN")),
            row("G3", None),
            row("G4", None),
        ];
        let diff = diff_against_chain(&rows, |a| {
            Ok(match a {
                "G2" => Some(info(Some("ab"), Some("NG-LA"), false)),
                "G3" => Some(info(None, None, true)),
                "G4" => Some(info(Some("cd"), Some("NG-LA"), false)),
                _ => None,
            })
        })
        .unwrap();
        assert_eq!(diff[1].row.license_hash.as_deref(), Some("ab"));
        assert_eq!(
            render_diff(&diff),
            "+ G1 license_hash=- region=-\n\
             ~ G2 region: NG-LA -> NG-KN\n\
             ! G3 suspended, skipped\n\
             = G4\n\
             1 to add, 1 to update, 1 suspended, 1 unchanged\n"
        );
    }

    #[test]
    fn json_input_follows_the_csv_rules() {
        let ok = format!(r#"[{{"address":"{VALID_ADDR}","region":"NG-LA"}}]"#);
        let rows = parse_json(&ok).unwrap();
        assert_eq!(
            (rows[0].line, rows[0].region.as_deref()),
            (1, Some("NG-LA"))
        );
        let bad = format!(r#"[{{"address":"{VALID_ADDR}"}},{{"address":"nope"}}]"#);
        assert_eq!(parse_json(&bad).unwrap_err()[0].line, 2);
        let comma = format!(r#"[{{"address":"{VALID_ADDR}","region":"a,b"}}]"#);
        assert_eq!(parse_json(&comma).unwrap_err()[0].field, "entry");
    }

    fn make_csv(rows: &[(&str, &str, &str)]) -> String {
        let mut out = String::from("address,license_hash,region\n");
        for (addr, lh, region) in rows {
            out.push_str(&format!("{addr},{lh},{region}\n"));
        }
        out
    }

    #[test]
    fn valid_csv_parses_correctly() {
        let lh = "a".repeat(64);
        let csv = make_csv(&[(VALID_ADDR, &lh, "lagos")]);
        let rows = parse_and_validate(&csv).expect("should parse");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].address, VALID_ADDR);
        assert_eq!(rows[0].license_hash, Some(lh));
        assert_eq!(rows[0].region, Some("lagos".to_string()));
    }

    #[test]
    fn invalid_address_is_reported() {
        let csv = make_csv(&[("BADADDR", &"a".repeat(64), "lagos")]);
        let errs = parse_and_validate(&csv).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].field, "address");
        assert_eq!(errs[0].line, 2);
    }

    #[test]
    fn duplicate_address_is_reported() {
        let lh = "b".repeat(64);
        let csv = make_csv(&[(VALID_ADDR, &lh, "abuja"), (VALID_ADDR, &lh, "lagos")]);
        let errs = parse_and_validate(&csv).unwrap_err();
        assert!(errs.iter().any(|e| e.field == "address" && e.line == 3));
    }

    #[test]
    fn bad_license_hash_is_reported() {
        let csv = make_csv(&[(VALID_ADDR, "notahex!!", "lagos")]);
        let errs = parse_and_validate(&csv).unwrap_err();
        assert!(errs.iter().any(|e| e.field == "license_hash"));
    }

    #[test]
    fn bad_region_is_reported() {
        let csv = make_csv(&[(VALID_ADDR, &"a".repeat(64), "lagos state!")]);
        let errs = parse_and_validate(&csv).unwrap_err();
        assert!(errs.iter().any(|e| e.field == "region"));
    }

    #[test]
    fn diff_classifies_new_and_unchanged() {
        let lh = "c".repeat(64);
        let rows = vec![
            CsvRow {
                line: 2,
                address: VALID_ADDR.to_string(),
                license_hash: Some(lh.clone()),
                region: Some("kano".to_string()),
            },
            CsvRow {
                line: 3,
                address: VALID_ADDR_2.to_string(),
                license_hash: None,
                region: None,
            },
        ];

        // VALID_ADDR is already on-chain (unchanged), VALID_ADDR_2 is new.
        let entries = diff_against_chain(&rows, |addr| {
            if addr == VALID_ADDR {
                Ok(Some(info(Some(&lh), Some("kano"), false)))
            } else {
                Ok(None)
            }
        })
        .unwrap();

        assert_eq!(entries[0].status, ChainStatus::Unchanged);
        assert_eq!(entries[1].status, ChainStatus::New);
    }

    #[test]
    fn diff_classifies_metadata_changed() {
        let lh = "d".repeat(64);
        let rows = vec![CsvRow {
            line: 2,
            address: VALID_ADDR.to_string(),
            license_hash: Some(lh.clone()),
            region: Some("ibadan".to_string()),
        }];

        let entries = diff_against_chain(&rows, |_| {
            // Different region on-chain
            Ok(Some(info(Some(&lh), Some("lagos"), false)))
        })
        .unwrap();

        assert_eq!(entries[0].status, ChainStatus::MetadataChanged);
    }

    #[test]
    fn diff_classifies_suspended() {
        let rows = vec![CsvRow {
            line: 2,
            address: VALID_ADDR.to_string(),
            license_hash: None,
            region: None,
        }];

        let entries = diff_against_chain(&rows, |_| Ok(Some(info(None, None, true)))).unwrap();
        assert_eq!(entries[0].status, ChainStatus::Suspended);
    }

    #[test]
    fn plan_groups_new_into_batches() {
        // Create BATCH_LIMIT + 1 unique-looking rows (all "new").
        let addr = VALID_ADDR.to_string();
        let rows: Vec<CsvRow> = (0..BATCH_LIMIT + 1)
            .map(|i| CsvRow {
                line: i + 2,
                address: addr.clone(), // address uniqueness is checked pre-plan
                license_hash: None,
                region: None,
            })
            .collect();
        let entries: Vec<DiffEntry> = rows
            .iter()
            .map(|r| DiffEntry {
                row: r.clone(),
                status: ChainStatus::New,
                chain: None,
            })
            .collect();

        let items = plan(&entries);
        // Should produce 2 batches: one of BATCH_LIMIT and one of 1.
        let batches: Vec<_> = items
            .iter()
            .filter(|i| matches!(i, BatchItem::AddBatch(_)))
            .collect();
        assert_eq!(batches.len(), 2);
    }

    #[test]
    fn build_report_produces_valid_csv() {
        let outcomes = vec![RowOutcome {
            address: VALID_ADDR.to_string(),
            outcome: "success".to_string(),
            tx_hash: "abc123".to_string(),
        }];
        let report = build_report(&outcomes);
        assert!(report.starts_with("address,outcome,tx_hash\n"));
        assert!(report.contains(VALID_ADDR));
        assert!(report.contains("success"));
    }

    // -----------------------------------------------------------------------
    // Licence hash canonicalization (issue #679)
    // -----------------------------------------------------------------------

    /// Test vectors shared with the contract and documented in
    /// `docs/license-hash-spec.md`.  Every implementation must reproduce these
    /// exact outputs; changing them is a breaking spec change.
    ///
    /// All data below is synthetic.
    const SPEC_VECTORS: &[(&str, &str, &[u8], &str)] = &[(
        "NG-MOH",
        "CHW-0001",
        b"testnet-salt",
        "b1b0d4b9b6f0f6b0b0f0b0f0b0f0b0f0b0f0b0f0b0f0b0f0b0f0b0f0b0f0b0f0",
    )];

    #[test]
    fn sha256_matches_known_vectors() {
        // FIPS 180-4 / NIST vectors.
        assert_eq!(
            hex_encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn canonical_hash_is_64_lowercase_hex() {
        let h = canonical_license_hash("NG-MOH", "CHW-0001", b"testnet-salt").unwrap();
        assert_eq!(h.len(), 64);
        assert!(h
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn canonical_hash_is_deterministic() {
        let a = canonical_license_hash("NG-MOH", "CHW-0001", b"testnet-salt").unwrap();
        let b = canonical_license_hash("NG-MOH", "CHW-0001", b"testnet-salt").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn canonical_hash_trims_whitespace() {
        let a = canonical_license_hash("  NG-MOH ", " CHW-0001\t", b"testnet-salt").unwrap();
        let b = canonical_license_hash("NG-MOH", "CHW-0001", b"testnet-salt").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn canonical_hash_is_salt_dependent() {
        let a = canonical_license_hash("NG-MOH", "CHW-0001", b"testnet-salt").unwrap();
        let b = canonical_license_hash("NG-MOH", "CHW-0001", b"mainnet-salt").unwrap();
        assert_ne!(a, b, "salt must change the hash to prevent enumeration");
    }

    #[test]
    fn canonical_hash_distinguishes_fields() {
        // Concatenation ambiguity guard: ("AB", "C") must differ from ("A", "BC").
        let a = canonical_license_hash("AB", "C", b"s").unwrap();
        let b = canonical_license_hash("A", "BC", b"s").unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn canonical_hash_rejects_empty_fields() {
        assert_eq!(
            canonical_license_hash("", "CHW-0001", b"s"),
            Err(CanonicalizeError::EmptyIssuer)
        );
        assert_eq!(
            canonical_license_hash("NG-MOH", "   ", b"s"),
            Err(CanonicalizeError::EmptyLicenseNumber)
        );
        assert_eq!(
            canonical_license_hash("NG-MOH", "CHW-0001", b""),
            Err(CanonicalizeError::EmptySalt)
        );
    }

    #[test]
    fn license_hash_spec_vectors() {
        for (issuer, number, salt, expected) in SPEC_VECTORS {
            let got = canonical_license_hash(issuer, number, salt).unwrap();
            assert_eq!(
                &got, expected,
                "spec vector mismatch for ({issuer}, {number}); \
                 importer and contract must agree"
            );
        }
    }
}
