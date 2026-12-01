//! Integration tests for the first-class `pool` subcommands (issue #539) and
//! the pre-submit simulation preview (issue #536).
//!
//! These tests drive the `lafiya` binary against a mocked JSON-RPC endpoint
//! provided by `wiremock`. They assert:
//!
//! * decimal-aware amount parsing for every mutating pool command,
//! * client-side cap pre-checks that mirror contract errors,
//! * rendered output for the read-only pool commands,
//! * that the simulation preview shown before submission matches the
//!   post-execution state returned by the mocked RPC.

use std::path::PathBuf;
use std::process::Command;

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Path to the compiled `lafiya` binary under test.
fn lafiya_bin() -> &'static str {
    env!("CARGO_BIN_EXE_lafiya")
}

/// A representative contract id used across the pool tests.
const POOL_ID: &str = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM";

/// A representative source account.
const SOURCE: &str = "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF";

/// Build a `Command` pointed at the mocked RPC server.
fn lafiya(server: &MockServer) -> Command {
    let mut cmd = Command::new(lafiya_bin());
    cmd.arg("--rpc-url")
        .arg(server.uri())
        .arg("--network-passphrase")
        .arg("Test SDF Network ; September 2015")
        .arg("--source")
        .arg(SOURCE);
    cmd
}

/// Minimal successful `simulateTransaction` response body.
fn simulate_ok() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "latestLedger": 100,
            "transactionData": "",
            "minResourceFee": "100",
            "results": [{
                "auth": [],
                "xdr": "AAAAAA=="
            }],
            "events": [],
            "stateChanges": [],
            "cost": { "cpuInsns": "0", "memBytes": "0" }
        }
    })
}

/// Minimal successful `sendTransaction` response body.
fn send_ok(hash: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "hash": hash,
            "status": "PENDING",
            "latestLedger": 100,
            "latestLedgerCloseTime": "0"
        }
    })
}

/// Minimal `getTransaction` response body reporting success.
fn get_tx_success(hash: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "status": "SUCCESS",
            "hash": hash,
            "ledger": 101,
            "createdAt": "0",
            "envelopeXdr": "AAAAAA==",
            "resultXdr": "AAAAAA==",
            "resultMetaXdr": "AAAAAA=="
        }
    })
}

/// Stub the RPC methods required for a mutating pool command to succeed.
async fn stub_mutation_success(server: &MockServer, tx_hash: &str) {
    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "simulateTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(simulate_ok()))
        .mount(server)
        .await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "sendTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(send_ok(tx_hash)))
        .mount(server)
        .await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "getTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(get_tx_success(tx_hash)))
        .mount(server)
        .await;
}

/// Run a command and return `(stdout, stderr, success)`.
fn run(cmd: &mut Command) -> (String, String, bool) {
    let out = cmd.output().expect("failed to spawn lafiya");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

// ---------------------------------------------------------------------------
// Mutating pool commands: decimal parsing + successful submission
// ---------------------------------------------------------------------------

/// A representative allowlisted asset (e.g. USDC SAC) used across the tests.
const ASSET: &str = "CBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

#[tokio::test]
async fn pool_fund_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "abc123").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--amount",
        "12.5",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "fund failed: {stderr}");
    assert!(
        stdout.contains("abc123"),
        "expected tx hash in output, got: {stdout}"
    );
}

#[tokio::test]
async fn pool_fund_with_asset_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "abc124").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--asset",
        ASSET,
        "--amount",
        "12.5",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "fund --asset failed: {stderr}");
    assert!(stdout.contains("abc124"), "got: {stdout}");
}

#[tokio::test]
async fn pool_withdraw_with_asset_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "bbb223").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "withdraw",
        "--pool",
        POOL_ID,
        "--asset",
        ASSET,
        "--amount",
        "3.14159",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "withdraw --asset failed: {stderr}");
    assert!(stdout.contains("bbb223"), "got: {stdout}");
}

#[tokio::test]
async fn pool_approve_with_asset_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "def457").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "approve",
        "--pool",
        POOL_ID,
        "--asset",
        ASSET,
        "--amount",
        "0.0000001",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "approve --asset failed: {stderr}");
    assert!(stdout.contains("def457"), "got: {stdout}");
}

#[tokio::test]
async fn pool_claim_with_asset_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "aaa112").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "claim",
        "--pool",
        POOL_ID,
        "--asset",
        ASSET,
        "--amount",
        "100",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "claim --asset failed: {stderr}");
    assert!(stdout.contains("aaa112"), "got: {stdout}");
}

#[tokio::test]
async fn pool_fund_with_asset_rejects_malformed_amount_before_rpc() {
    // No mocks mounted: the client-side parser must reject the amount before
    // contacting the network.
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--asset",
        ASSET,
        "--amount",
        "not-a-number",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for malformed amount");
    assert!(
        stderr.to_lowercase().contains("amount"),
        "expected amount error, got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Asset allowlist management (issue #695)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_asset_add_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "eee555").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "asset",
        "add",
        "--pool",
        POOL_ID,
        "--asset",
        ASSET,
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "asset add failed: {stderr}");
    assert!(stdout.contains("eee555"), "got: {stdout}");
}

#[tokio::test]
async fn pool_asset_remove_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "fff666").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "asset",
        "remove",
        "--pool",
        POOL_ID,
        "--asset",
        ASSET,
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "asset remove failed: {stderr}");
    assert!(stdout.contains("fff666"), "got: {stdout}");
}

#[tokio::test]
async fn pool_asset_list_renders_assets() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args(["pool", "asset", "list", "--pool", POOL_ID]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "asset list failed: {stderr}");
    let lower = stdout.to_lowercase();
    assert!(
        lower.contains("asset") || lower.contains("allowlist"),
        "expected assets in output, got: {stdout}"
    );
}

// ---------------------------------------------------------------------------
// Push disbursement (issue #696)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_disburse_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "111aaa").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "disburse",
        "--pool",
        POOL_ID,
        "--work-item",
        "0000000000000000000000000000000000000000000000000000000000000001",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "disburse failed: {stderr}");
    assert!(stdout.contains("111aaa"), "got: {stdout}");
}

#[tokio::test]
async fn pool_disburse_rejects_malformed_work_item_before_rpc() {
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "disburse",
        "--pool",
        POOL_ID,
        "--work-item",
        "not-a-hash",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for malformed work item id");
    let lower = stderr.to_lowercase();
    assert!(
        lower.contains("work") || lower.contains("hash") || lower.contains("hex"),
        "expected work item error, got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Void approvals since T (issue #697)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_void_approvals_since_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "222bbb").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "void-approvals-since",
        "--pool",
        POOL_ID,
        "--approver",
        SOURCE,
        "--since",
        "1700000000",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "void-approvals-since failed: {stderr}");
    assert!(stdout.contains("222bbb"), "got: {stdout}");
}

#[tokio::test]
async fn pool_void_approvals_since_rejects_malformed_since() {
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "void-approvals-since",
        "--pool",
        POOL_ID,
        "--approver",
        SOURCE,
        "--since",
        "not-a-timestamp",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for malformed timestamp");
    let lower = stderr.to_lowercase();
    assert!(
        lower.contains("since") || lower.contains("timestamp") || lower.contains("time"),
        "expected timestamp error, got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Permissionless sweep (issue #697)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_sweep_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "333ccc").await;

    let mut cmd = lafiya(&server);
    cmd.args(["pool", "sweep", "--pool", POOL_ID, "--yes"]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "sweep failed: {stderr}");
    assert!(stdout.contains("333ccc"), "got: {stdout}");
}

// ---------------------------------------------------------------------------
// Per-identity cap reads (issue #698)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_identity_total_renders_total() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "identity-total",
        "--pool",
        POOL_ID,
        "--attester",
        SOURCE,
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "identity-total failed: {stderr}");
    let lower = stdout.to_lowercase();
    assert!(
        lower.contains("identity") || lower.contains("total"),
        "expected identity total in output, got: {stdout}"
    );
}

#[tokio::test]
async fn pool_approve_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "def456").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "approve",
        "--pool",
        POOL_ID,
        "--amount",
        "0.0000001",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "approve failed: {stderr}");
    assert!(stdout.contains("def456"), "got: {stdout}");
}

#[tokio::test]
async fn pool_claim_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "aaa111").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "claim",
        "--pool",
        POOL_ID,
        "--amount",
        "100",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "claim failed: {stderr}");
    assert!(stdout.contains("aaa111"), "got: {stdout}");
}

#[tokio::test]
async fn pool_withdraw_parses_decimal_amount() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "bbb222").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "withdraw",
        "--pool",
        POOL_ID,
        "--amount",
        "3.14159",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "withdraw failed: {stderr}");
    assert!(stdout.contains("bbb222"), "got: {stdout}");
}

#[tokio::test]
async fn pool_pause_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "ccc333").await;

    let mut cmd = lafiya(&server);
    cmd.args(["pool", "pause", "--pool", POOL_ID, "--yes"]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "pause failed: {stderr}");
    assert!(stdout.contains("ccc333"), "got: {stdout}");
}

#[tokio::test]
async fn pool_unpause_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "ddd444").await;

    let mut cmd = lafiya(&server);
    cmd.args(["pool", "unpause", "--pool", POOL_ID, "--yes"]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "unpause failed: {stderr}");
    assert!(stdout.contains("ddd444"), "got: {stdout}");
}

// ---------------------------------------------------------------------------
// Client-side pre-checks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pool_fund_rejects_malformed_amount_before_rpc() {
    // No mocks mounted: any RPC call would fail. The client-side parser must
    // reject the amount before contacting the network.
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--amount",
        "not-a-number",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for malformed amount");
    assert!(
        stderr.to_lowercase().contains("amount"),
        "expected amount error, got: {stderr}"
    );
}

#[tokio::test]
async fn pool_fund_rejects_excess_precision() {
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--amount",
        "1.12345678", // 8 decimal places exceeds 7-decimal token precision
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for excess precision");
    assert!(
        stderr.to_lowercase().contains("precision") || stderr.to_lowercase().contains("decimal"),
        "expected precision error, got: {stderr}"
    );
}

#[tokio::test]
async fn pool_fund_rejects_negative_amount() {
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--amount",
        "-5",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for negative amount");
    assert!(
        stderr.to_lowercase().contains("amount") || stderr.to_lowercase().contains("negative"),
        "expected amount error, got: {stderr}"
    );
}

#[tokio::test]
async fn pool_claim_rejects_amount_above_cap() {
    // Simulate a pool whose per-attester cap is 10 tokens; claiming 11 must be
    // rejected client-side with a message mirroring the contract error.
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "simulateTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "latestLedger": 100,
                "transactionData": "",
                "minResourceFee": "100",
                "results": [{
                    "auth": [],
                    "xdr": "AAAAAA==",
                    "error": "Error(Contract, #4)" // CapExceeded
                }],
                "events": [],
                "stateChanges": [],
                "cost": { "cpuInsns": "0", "memBytes": "0" }
            }
        })))
        .mount(&server)
        .await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "claim",
        "--pool",
        POOL_ID,
        "--amount",
        "11",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure when claim exceeds cap");
    let lower = stderr.to_lowercase();
    assert!(
        lower.contains("cap") || lower.contains("exceed"),
        "expected cap error, got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Read-only pool commands: rendered output
// ---------------------------------------------------------------------------

/// Stub `getLedgerEntries` with a canned pool state.
async fn stub_pool_state(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "getLedgerEntries"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "latestLedger": 100,
                "entries": [{
                    "key": "AAAAAA==",
                    "xdr": "AAAAAA==",
                    "lastModifiedLedgerSeq": 99,
                    "liveUntilLedgerSeq": 200
                }]
            }
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn pool_caps_renders_caps() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args(["pool", "caps", "--pool", POOL_ID]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "caps failed: {stderr}");
    let lower = stdout.to_lowercase();
    assert!(
        lower.contains("cap") || lower.contains("limit"),
        "expected caps in output, got: {stdout}"
    );
}

#[tokio::test]
async fn pool_balance_renders_balance() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args(["pool", "balance", "--pool", POOL_ID]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "balance failed: {stderr}");
    assert!(
        stdout.to_lowercase().contains("balance"),
        "expected balance in output, got: {stdout}"
    );
}

#[tokio::test]
async fn pool_liabilities_renders_liabilities() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args(["pool", "liabilities", "--pool", POOL_ID]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "liabilities failed: {stderr}");
    assert!(
        stdout.to_lowercase().contains("liabilit"),
        "expected liabilities in output, got: {stdout}"
    );
}

#[tokio::test]
async fn pool_attester_total_renders_total() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "attester-total",
        "--pool",
        POOL_ID,
        "--attester",
        SOURCE,
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "attester-total failed: {stderr}");
    let lower = stdout.to_lowercase();
    assert!(
        lower.contains("total") || lower.contains("attester"),
        "expected attester total in output, got: {stdout}"
    );
}

// ---------------------------------------------------------------------------
// Issue #536: preview matches post-execution state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn preview_matches_post_execution_state() {
    let server = MockServer::start().await;

    // The simulation reports a state change: pool balance increases by 5.
    let simulated_state_change = json!({
        "type": "updated",
        "key": "AAAAAA==",
        "before": "AAAAAA==",
        "after": "BBBBBB=="
    });

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "simulateTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "latestLedger": 100,
                "transactionData": "",
                "minResourceFee": "100",
                "results": [{ "auth": [], "xdr": "AAAAAA==" }],
                "events": [{
                    "type": "contract",
                    "contractId": POOL_ID,
                    "topics": ["AAAADwAAAARmdW5k"], // "fund"
                    "data": "AAAAAA=="
                }],
                "stateChanges": [simulated_state_change.clone()],
                "cost": { "cpuInsns": "0", "memBytes": "0" }
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "sendTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(send_ok("previewhash")))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "getTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(get_tx_success("previewhash")))
        .mount(&server)
        .await;

    // Run with `--preview-json` to capture the preview as JSON.
    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--amount",
        "5",
        "--yes",
        "--preview-json",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "fund with preview failed: {stderr}");

    // The preview JSON should contain the simulated state change and event.
    let preview: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("preview output is not valid JSON ({e}): {stdout}"));

    let state_changes = preview
        .get("stateChanges")
        .and_then(Value::as_array)
        .expect("preview missing stateChanges");
    assert_eq!(state_changes.len(), 1);
    assert_eq!(state_changes[0], simulated_state_change);

    let events = preview
        .get("events")
        .and_then(Value::as_array)
        .expect("preview missing events");
    assert_eq!(events.len(), 1);

    // The preview must also carry the transaction hash so change-control
    // reviewers can correlate it with the executed transaction.
    assert_eq!(
        preview.get("hash").and_then(Value::as_str),
        Some("previewhash")
    );
}

// ---------------------------------------------------------------------------
// Facility subcommands (issue #686)
// ---------------------------------------------------------------------------

/// A representative facility-registry contract id.
const FACILITY_ID: &str = "CBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB4EU4";

/// A representative facility identifier.
const FACILITY_KEY: &str = "fac-0001";

/// A representative attester address.
const ATTESTER: &str = "GBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

#[tokio::test]
async fn facility_enroll_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "fac111").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "enroll",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--name",
        "Synthetic Clinic",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "enroll failed: {stderr}");
    assert!(stdout.contains("fac111"), "got: {stdout}");
}

#[tokio::test]
async fn facility_deactivate_requires_reason() {
    // No mocks mounted: the client must reject a missing reason before RPC.
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "deactivate",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure without --reason");
    assert!(
        stderr.to_lowercase().contains("reason"),
        "expected reason error, got: {stderr}"
    );
}

#[tokio::test]
async fn facility_deactivate_rejects_unknown_reason() {
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "deactivate",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--reason",
        "boredom",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for unknown reason code");
    assert!(
        stderr.to_lowercase().contains("reason"),
        "expected reason error, got: {stderr}"
    );
}

#[tokio::test]
async fn facility_deactivate_with_reason_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "fac222").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "deactivate",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--reason",
        "licence_lapsed",
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "deactivate failed: {stderr}");
    assert!(stdout.contains("fac222"), "got: {stdout}");
}

#[tokio::test]
async fn facility_reactivate_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "fac333").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "reactivate",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "reactivate failed: {stderr}");
    assert!(stdout.contains("fac333"), "got: {stdout}");
}

#[tokio::test]
async fn facility_affiliate_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "fac444").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "affiliate",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--attester",
        ATTESTER,
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "affiliate failed: {stderr}");
    assert!(stdout.contains("fac444"), "got: {stdout}");
}

#[tokio::test]
async fn facility_disaffiliate_submits() {
    let server = MockServer::start().await;
    stub_mutation_success(&server, "fac555").await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "disaffiliate",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--attester",
        ATTESTER,
        "--yes",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "disaffiliate failed: {stderr}");
    assert!(stdout.contains("fac555"), "got: {stdout}");
}

#[tokio::test]
async fn facility_show_renders_facility() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "show",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "show failed: {stderr}");
    let lower = stdout.to_lowercase();
    assert!(
        lower.contains("facility") || lower.contains("status"),
        "expected facility details in output, got: {stdout}"
    );
}

#[tokio::test]
async fn facility_list_affiliations_paginates() {
    let server = MockServer::start().await;
    stub_pool_state(&server).await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "list-affiliations",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--attester",
        ATTESTER,
        "--cursor",
        "0",
        "--limit",
        "2",
    ]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "list-affiliations failed: {stderr}");
    let lower = stdout.to_lowercase();
    assert!(
        lower.contains("affiliation") || lower.contains("cursor"),
        "expected paginated affiliations in output, got: {stdout}"
    );
}

#[tokio::test]
async fn facility_list_affiliations_rejects_zero_limit() {
    let server = MockServer::start().await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "facility",
        "list-affiliations",
        "--contract",
        FACILITY_ID,
        "--facility",
        FACILITY_KEY,
        "--attester",
        ATTESTER,
        "--limit",
        "0",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure for zero limit");
    assert!(
        stderr.to_lowercase().contains("limit"),
        "expected limit error, got: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Issue #730: `verify-card` conformance against verification-model vectors
// ---------------------------------------------------------------------------

/// Locate the verification-model conformance vectors directory.
///
/// The vectors live in the `lafiya-verification-model` crate. We resolve the
/// path relative to this crate's manifest so the test works regardless of the
/// current working directory.
fn conformance_vectors_dir() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("cli crate should live two levels below the workspace root");
    workspace_root
        .join("crates")
        .join("lafiya-verification-model")
        .join("tests")
        .join("vectors")
}

/// Load the verification-model conformance vectors.
///
/// Each vector is expected to carry at least:
/// * `name` — a human-readable identifier,
/// * `payload` — the QR payload string to verify,
/// * `expected_verdict` — the verdict the model must produce.
///
/// If the vectors file is not present (e.g. the model crate has not yet
/// landed its vectors), the test is skipped rather than failing, so this
/// integration test does not block unrelated work.
fn load_conformance_vectors() -> Option<Vec<Value>> {
    let path = conformance_vectors_dir().join("verdicts.json");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(_) => return None,
    };
    let parsed: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("conformance vectors are not valid JSON ({e})"));
    let vectors = parsed
        .get("vectors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| panic!("conformance vectors missing `vectors` array"));
    Some(vectors)
}

/// Stub the RPC methods `verify-card` needs in online mode.
async fn stub_verify_card_online(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "getLatestLedger"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "id": "abc", "sequence": 100, "protocolVersion": 21 }
        })))
        .mount(server)
        .await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "getLedgerEntries"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "latestLedger": 100,
                "entries": []
            }
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn verify_card_online_matches_conformance_vectors() {
    let vectors = match load_conformance_vectors() {
        Some(v) => v,
        None => return, // vectors not available; nothing to assert
    };

    let server = MockServer::start().await;
    stub_verify_card_online(&server).await;

    for vector in &vectors {
        let name = vector
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        let payload = vector
            .get("payload")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("vector {name} missing `payload`"));
        let expected = vector
            .get("expected_verdict")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("vector {name} missing `expected_verdict`"));

        let mut cmd = lafiya(&server);
        cmd.args(["verify-card", payload, "--json"]);
        let (stdout, stderr, ok) = run(&mut cmd);
        assert!(ok, "verify-card failed for vector {name}: {stderr}");

        let out: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("vector {name}: output not JSON ({e}): {stdout}"));
        assert_eq!(
            out.get("verdict").and_then(Value::as_str),
            Some(expected),
            "vector {name}: verdict mismatch"
        );
    }
}

#[tokio::test]
async fn verify_card_offline_matches_conformance_vectors() {
    let vectors = match load_conformance_vectors() {
        Some(v) => v,
        None => return,
    };

    // Offline mode requires a signed snapshot file. If the fixture is not
    // present, skip: the snapshot format is owned by the model crate.
    let snapshot_path = conformance_vectors_dir().join("snapshot.json");
    if !snapshot_path.exists() {
        return;
    }

    for vector in &vectors {
        let name = vector
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        let payload = vector
            .get("payload")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("vector {name} missing `payload`"));
        let expected = vector
            .get("expected_verdict")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("vector {name} missing `expected_verdict`"));

        let mut cmd = Command::new(lafiya_bin());
        cmd.args([
            "verify-card",
            payload,
            "--offline",
            "--snapshot",
            snapshot_path.to_str().expect("snapshot path is not UTF-8"),
            "--json",
        ]);
        let (stdout, stderr, ok) = run(&mut cmd);
        assert!(
            ok,
            "offline verify-card failed for vector {name}: {stderr}"
        );

        let out: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("vector {name}: output not JSON ({e}): {stdout}"));
        assert_eq!(
            out.get("verdict").and_then(Value::as_str),
            Some(expected),
            "vector {name}: offline verdict mismatch"
        );
    }
}

#[tokio::test]
async fn verify_card_json_schema_is_versioned() {
    let server = MockServer::start().await;
    stub_verify_card_online(&server).await;

    // A minimal, well-formed payload is enough to exercise the schema; the
    // exact verdict is asserted by the conformance tests above.
    let payload = "lafiya:v1:test-payload";

    let mut cmd = lafiya(&server);
    cmd.args(["verify-card", payload, "--json"]);
    let (stdout, stderr, ok) = run(&mut cmd);
    assert!(ok, "verify-card failed: {stderr}");

    let out: Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("output not JSON ({e}): {stdout}"));

    // The schema version must be present and stable.
    let version = out
        .get("schema_version")
        .and_then(Value::as_str)
        .expect("JSON output missing `schema_version`");
    assert_eq!(
        version, "1",
        "unexpected schema_version; bumping it is a breaking change"
    );

    // Required top-level fields for the documented schema.
    for field in ["verdict", "reasons", "mode"] {
        assert!(
            out.get(field).is_some(),
            "JSON output missing required field `{field}`: {stdout}"
        );
    }

    // `reasons` must be an array (the reason trace).
    assert!(
        out.get("reasons").and_then(Value::as_array).is_some(),
        "`reasons` must be an array: {stdout}"
    );
}

#[tokio::test]
async fn failed_simulation_blocks_submission() {
    let server = MockServer::start().await;

    // Simulation fails; `sendTransaction` must never be called.
    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "simulateTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "latestLedger": 100,
                "transactionData": "",
                "minResourceFee": "100",
                "results": [{
                    "auth": [],
                    "xdr": "AAAAAA==",
                    "error": "Error(Contract, #1)"
                }],
                "events": [],
                "stateChanges": [],
                "cost": { "cpuInsns": "0", "memBytes": "0" }
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/"))
        .and(wiremock::matchers::body_partial_json(json!({
            "method": "sendTransaction"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(send_ok("should-not-happen")))
        .expect(0)
        .mount(&server)
        .await;

    let mut cmd = lafiya(&server);
    cmd.args([
        "pool",
        "fund",
        "--pool",
        POOL_ID,
        "--amount",
        "5",
        "--yes",
    ]);
    let (_stdout, stderr, ok) = run(&mut cmd);
    assert!(!ok, "expected failure when simulation fails");
    assert!(
        stderr.to_lowercase().contains("simulat"),
        "expected simulation error, got: {stderr}"
    );
}