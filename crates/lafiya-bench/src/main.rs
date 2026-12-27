//! Resource-usage harness for the contract wasm in a build directory.
//!
//! Loads each contract from its `.wasm` bytes, not from the crate, so the
//! harness built from today's tree can measure the wasm of any older commit.
//! That is what `scripts/bench_bisect.py` and the history backfill rely on.
//! Prints one flat JSON object of `contract/scenario/metric -> value`.
//!
//! A scenario that fails (an entry point that did not exist yet, or had a
//! different signature, at the measured commit) is reported under `errors`
//! and its metrics are omitted, rather than failing the whole run.
//!
//! Usage: lafiya-bench [--wasm-dir target/wasm32v1-none/release]

use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::Parser;
use soroban_sdk::testutils::Address as _;
use soroban_sdk::token::StellarAssetClient;
use soroban_sdk::{vec, Address, Bytes, BytesN, Env, IntoVal, Map, Symbol, Val, Vec};

/// Number of attesters enrolled before measuring the "loaded" scenarios.
const LOADED_ATTESTERS: u32 = 50;

/// Number of co-attesters used by the worst-case cross-contract scenarios.
const MAX_CO_ATTESTERS: u32 = 10;

/// Number of prior attestations written before measuring "max history" paths.
const MAX_HISTORY: u32 = 50;

/// Number of attestations recorded inside the rate-limit window before the
/// worst-case rate-limited paths are measured.
const RATE_WINDOW_FILL: u32 = 20;

/// Maximum number of signers the multisig account accepts (`MAX_SIGNERS`).
/// The signature-aggregation budget is measured at this worst-case size.
const MAX_SIGNERS: u32 = 16;

/// Signer-set compositions measured at `MAX_SIGNERS`: (label, passkey count).
/// `None` means every signer is a passkey; `Some(n)` means `n` passkeys and
/// the rest ed25519 keys.
const AUTH_MIXES: &[(&str, Option<u32>)] = &[
    ("all_ed25519", Some(0)),
    ("mixed", Some(MAX_SIGNERS / 2)),
    ("all_passkey", None),
];

#[derive(Parser, Debug)]
#[command(
    name = "lafiya-bench",
    about = "Measure contract resource usage from built wasm"
)]
struct Cli {
    /// Directory holding the contract `.wasm` files
    #[arg(long, default_value = "target/wasm32v1-none/release")]
    wasm_dir: PathBuf,
}

#[derive(Default)]
struct Report {
    metrics: BTreeMap<String, u64>,
    errors: BTreeMap<String, String>,
}

impl Report {
    /// Invoke `func` and record the resources of that single invocation.
    fn measure(
        &mut self,
        env: &Env,
        key: &str,
        contract: &Address,
        func: &str,
        args: Vec<Val>,
    ) -> bool {
        let result = env.try_invoke_contract::<Val, soroban_sdk::Error>(
            contract,
            &Symbol::new(env, func),
            args,
        );
        if let Err(err) = result {
            self.errors.insert(key.to_string(), format!("{err:?}"));
            return false;
        }
        let r = env.cost_estimate().resources();
        let reads = u64::from(r.disk_read_entries) + u64::from(r.memory_read_entries);
        for (metric, value) in [
            ("cpu_instructions", r.instructions.max(0) as u64),
            ("memory_bytes", r.mem_bytes.max(0) as u64),
            ("ledger_read_entries", reads),
            ("ledger_read_bytes", u64::from(r.disk_read_bytes)),
            ("ledger_write_entries", u64::from(r.write_entries)),
            ("ledger_write_bytes", u64::from(r.write_bytes)),
            ("events_size_bytes", u64::from(r.contract_events_size_bytes)),
        ] {
            self.metrics.insert(format!("{key}/{metric}"), value);
        }
        true
    }

    /// Record a growth assertion: `small` and `large` are the measured costs
    /// of the same operation at the smallest and largest state sizes.
    fn assert_growth(&mut self, key: &str, growth: Growth, small: u64, large: u64) {
        let ratio = if small == 0 {
            if large == 0 {
                1.0
            } else {
                f64::INFINITY
            }
        } else {
            large as f64 / small as f64
        };
        let limit = growth.max_ratio(small, large);
        let ok = ratio <= limit;
        self.metrics
            .insert(format!("{key}/growth_ratio_x1000"), (ratio * 1000.0) as u64);
        self.metrics
            .insert(format!("{key}/growth_ok"), u64::from(ok));
        if !ok {
            self.errors.insert(
                format!("{key}/growth"),
                format!(
                    "expected {} but cost grew {:.2}x ({small} -> {large})",
                    growth.as_str(),
                    ratio
                ),
            );
        }
    }

    /// Run setup calls whose cost is not recorded; stop at the first failure.
    fn setup(&mut self, env: &Env, key: &str, calls: &[(&Address, &str, Vec<Val>)]) -> bool {
        for (contract, func, args) in calls {
            let result = env.try_invoke_contract::<Val, soroban_sdk::Error>(
                contract,
                &Symbol::new(env, func),
                args.clone(),
            );
            if let Err(err) = result {
                self.errors
                    .insert(key.to_string(), format!("setup {func}: {err:?}"));
                return false;
            }
        }
        true
    }
}

fn load(dir: &Path, report: &mut Report, contract: &str) -> anyhow::Result<std::vec::Vec<u8>> {
    let path = dir.join(format!("{}.wasm", contract.replace('-', "_")));
    let wasm = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    report
        .metrics
        .insert(format!("{contract}/wasm/size_bytes"), wasm.len() as u64);
    Ok(wasm)
}

/// Grant `admin` the registrar role so it can enrol attesters. Best effort:
/// commits that predate roles let the admin enrol directly.
fn grant_registrar(env: &Env, registry: &Address, admin: &Address) {
    let role: Val = vec![env, Symbol::new(env, "Registrar")].into_val(env);
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        registry,
        &Symbol::new(env, "grant_role"),
        vec![env, role, admin.into_val(env)],
    );
}

/// Register a contract from wasm. Contracts with a `__constructor` get `args`
/// at deploy time; older commits that still used `initialize` get the same
/// args through that call instead.
fn deploy(env: &Env, wasm: &[u8], args: Vec<Val>) -> Address {
    if wasm.windows(13).any(|w| w == b"__constructor") {
        return env.register(wasm, args);
    }
    let id = env.register(wasm, ());
    env.invoke_contract::<Val>(&id, &Symbol::new(env, "initialize"), args);
    id
}

fn new_env() -> Env {
    let env = Env::default();
    env.mock_all_auths_allowing_non_root_auth();
    env.cost_estimate().disable_resource_limits();
    env
}

fn attester_registry(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let wasm = load(dir, report, "attester-registry")?;
    let env = new_env();
    let admin = Address::generate(&env);
    let registry = deploy(&env, &wasm, vec![&env, admin.into_val(&env)]);
    grant_registrar(&env, &registry, &admin);
    let first = Address::generate(&env);
    report.measure(
        &env,
        "attester-registry/add_attester",
        &registry,
        "add_attester",
        vec![&env, admin.into_val(&env), first.into_val(&env)],
    );
    report.measure(
        &env,
        "attester-registry/is_attester",
        &registry,
        "is_attester",
        vec![&env, first.into_val(&env)],
    );

    let fill: std::vec::Vec<(&Address, &str, Vec<Val>)> = (1..LOADED_ATTESTERS)
        .map(|_| {
            let args = vec![
                &env,
                admin.into_val(&env),
                Address::generate(&env).into_val(&env),
            ];
            (&registry, "add_attester", args)
        })
        .collect();
    if report.setup(&env, "attester-registry/add_attester_loaded", &fill) {
        let next = Address::generate(&env);
        report.measure(
            &env,
            "attester-registry/add_attester_loaded",
            &registry,
            "add_attester",
            vec![&env, admin.into_val(&env), next.into_val(&env)],
        );
    }
    report.measure(
        &env,
        "attester-registry/remove_attester",
        &registry,
        "remove_attester",
        vec![&env, admin.into_val(&env), first.into_val(&env)],
    );
    session_invalidation(&env, &registry, &admin, report);
    Ok(())
}

/// Issue `LOADED_SESSIONS` session keys for one attester, then measure the
/// cost of invalidating all of them at once. A generation-counter design
/// should cost the same as invalidating a single session.
fn session_invalidation(env: &Env, registry: &Address, admin: &Address, report: &mut Report) {
    let owner = Address::generate(env);
    let enrol = vec![env, admin.into_val(env), owner.into_val(env)];
    if !report.setup(
        env,
        "attester-registry/revoke_all_sessions_loaded",
        &[(registry, "add_attester", enrol)],
    ) {
        return;
    }
    let mut issued = 0u32;
    for _ in 0..LOADED_SESSIONS {
        let session = Address::generate(env);
        let args = vec![
            env,
            owner.into_val(env),
            session.into_val(env),
            1_000_000u64.into_val(env),
        ];
        let result = env.try_invoke_contract::<Val, soroban_sdk::Error>(
            registry,
            &Symbol::new(env, "delegate_session_key"),
            args,
        );
        if result.is_err() {
            break;
        }
        issued += 1;
    }
    if issued == 0 {
        report.errors.insert(
            "attester-registry/revoke_all_sessions_loaded".to_string(),
            "no session keys could be issued".to_string(),
        );
        return;
    }
    report.measure(
        env,
        "attester-registry/revoke_all_sessions_loaded",
        registry,
        "revoke_all_sessions",
        vec![env, owner.into_val(env)],
    );
    // Suspension must invalidate the same set with O(1) writes.
    report.measure(
        env,
        "attester-registry/suspend_attester_loaded",
        registry,
        "suspend_attester",
        vec![env, admin.into_val(env), owner.into_val(env)],
    );
}

/// Measure `batch_attest` up to `MAX_BATCH_SIZE`, at its worst case (distinct
/// attesters, rate limit on, every record linked to a previous version) and for
/// a single attester. See "Attestation batch size" in `docs/benchmarks.md`.
fn attestation_registry_batch(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let attesters = std::fs::read(dir.join("attester_registry.wasm"))?;
    let wasm = std::fs::read(dir.join("attestation_registry.wasm"))?;
    for worst_case in [false, true] {
        for size in [1u8, 2, 4, 8] {
            let shape = if worst_case { "worst_case" } else { "single_attester" };
            let key = format!("attestation-registry/batch_attest_{shape}_n{size}");
            let env = new_env();
            let admin = Address::generate(&env);
            let allowlist = deploy(&env, &attesters, vec![&env, admin.into_val(&env)]);
            let registry = deploy(
                &env,
                &wasm,
                vec![&env, admin.into_val(&env), allowlist.into_val(&env)],
            );
            grant_registrar(&env, &allowlist, &admin);
            if worst_case {
                let limit = vec![&env, 1_000u32.into_val(&env), 1_000u32.into_val(&env)];
                report.setup(&env, &key, &[(&registry, "set_attestation_rate_limit", limit)]);
            }

            let mut attester = Address::generate(&env);
            let mut requests: Vec<Val> = Vec::new(&env);
            for i in 0..size {
                if i == 0 || worst_case {
                    attester = Address::generate(&env);
                    let enrol = vec![&env, admin.into_val(&env), attester.into_val(&env)];
                    report.setup(&env, &key, &[(&allowlist, "add_attester", enrol)]);
                }
                let patient = Address::generate(&env);
                let consent = |record: &BytesN<32>| {
                    vec![
                        &env,
                        patient.into_val(&env),
                        attester.into_val(&env),
                        record.into_val(&env),
                        1_000_000u64.into_val(&env),
                    ]
                };
                let record = BytesN::from_array(&env, &[i + 1; 32]);
                let mut previous: Val = ().into_val(&env);
                if worst_case {
                    let linked = BytesN::from_array(&env, &[i + 101; 32]);
                    let attest = vec![
                        &env,
                        attester.into_val(&env),
                        patient.into_val(&env),
                        linked.into_val(&env),
                    ];
                    report.setup(
                        &env,
                        &key,
                        &[
                            (&registry, "consent_attestation", consent(&linked)),
                            (&registry, "attest", attest),
                        ],
                    );
                    previous = linked.into_val(&env);
                }
                report.setup(
                    &env,
                    &key,
                    &[(&registry, "consent_attestation", consent(&record))],
                );
                let mut request: Map<Symbol, Val> = Map::new(&env);
                request.set(Symbol::new(&env, "attester"), attester.into_val(&env));
                request.set(Symbol::new(&env, "patient"), patient.into_val(&env));
                request.set(Symbol::new(&env, "record_hash"), record.into_val(&env));
                request.set(Symbol::new(&env, "previous_record_hash"), previous);
                requests.push_back(request.into_val(&env));
            }
            let args = vec![&env, requests.into_val(&env)];
            report.measure(&env, &key, &registry, "batch_attest", args);
        }
    }
    Ok(())
}

fn attestation_registry(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let attesters = std::fs::read(dir.join("attester_registry.wasm"))?;
    let wasm = load(dir, report, "attestation-registry")?;
    let env = new_env();
    let admin = Address::generate(&env);
    let attester_registry = deploy(&env, &attesters, vec![&env, admin.into_val(&env)]);
    let registry = deploy(
        &env,
        &wasm,
        vec![&env, admin.into_val(&env), attester_registry.into_val(&env)],
    );
    grant_registrar(&env, &attester_registry, &admin);
    let attester = Address::generate(&env);
    let patient = Address::generate(&env);
    let record = BytesN::from_array(&env, &[7; 32]);
    let enrol = vec![&env, admin.into_val(&env), attester.into_val(&env)];
    if !report.setup(
        &env,
        "attestation-registry/attest",
        &[(&attester_registry, "add_attester", enrol)],
    ) {
        return Ok(());
    }
    // Best effort: commits that predate patient consent attest without it.
    let consent = vec![
        &env,
        patient.into_val(&env),
        attester.into_val(&env),
        record.into_val(&env),
        1_000_000u64.into_val(&env),
    ];
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &registry,
        &Symbol::new(&env, "consent_attestation"),
        consent,
    );
    report.measure(
        &env,
        "attestation-registry/attest",
        &registry,
        "attest",
        vec![
            &env,
            attester.into_val(&env),
            patient.into_val(&env),
            record.into_val(&env),
        ],
    );
    report.measure(
        &env,
        "attestation-registry/get_attestation",
        &registry,
        "get_attestation",
        vec![&env, record.into_val(&env)],
    );
    report.measure(
        &env,
        "attestation-registry/is_verified",
        &registry,
        "is_verified",
        vec![&env, record.into_val(&env)],
    );
    status_list_publish(&env, &registry, &admin, report);
    Ok(())
}

/// Worst-case, fully featured attestation paths: every cross-contract call
/// (attester-registry allowlist/session/probation, facility-registry
/// affiliation) plus consent, rate-limit and quorum bookkeeping, with storage
/// at realistic sizes (max co-attesters, max history, populated rate window).
///
/// Every setup call is best effort so that commits predating a feature still
/// measure the paths they do have instead of failing the whole scenario.
fn attestation_registry_worst_case(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let attesters = std::fs::read(dir.join("attester_registry.wasm"))?;
    let facilities = std::fs::read(dir.join("facility_registry.wasm"))?;
    let wasm = load(dir, report, "attestation-registry")?;
    let env = new_env();
    let admin = Address::generate(&env);
    let attester_registry = deploy(&env, &attesters, vec![&env, admin.into_val(&env)]);
    let facility_registry = deploy(&env, &facilities, vec![&env, admin.into_val(&env)]);
    let registry = deploy(
        &env,
        &wasm,
        vec![&env, admin.into_val(&env), attester_registry.into_val(&env)],
    );
    grant_registrar(&env, &attester_registry, &admin);

    // Enrol the primary attester and the maximum number of co-attesters.
    let attester = Address::generate(&env);
    let co_attesters: std::vec::Vec<Address> = (0..MAX_CO_ATTESTERS)
        .map(|_| Address::generate(&env))
        .collect();
    let mut enrol: std::vec::Vec<(&Address, &str, Vec<Val>)> = std::vec::Vec::new();
    for who in std::iter::once(&attester).chain(co_attesters.iter()) {
        enrol.push((
            &attester_registry,
            "add_attester",
            vec![&env, admin.into_val(&env), who.into_val(&env)],
        ));
    }
    // Best effort: commits that predate roles let the admin enrol directly.
    let _ = report.setup(&env, "attestation-registry/worst_case", &enrol);

    // Facility scope: register the facility and grant the attester affiliation.
    let facility = Address::generate(&env);
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &facility_registry,
        &Symbol::new(&env, "register_facility"),
        vec![&env, admin.into_val(&env), facility.into_val(&env)],
    );
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &facility_registry,
        &Symbol::new(&env, "add_affiliation"),
        vec![
            &env,
            admin.into_val(&env),
            attester.into_val(&env),
            facility.into_val(&env),
        ],
    );

    // Session key and probation: best effort for commits that predate them.
    let session_key = BytesN::from_array(&env, &[9; 32]);
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &attester_registry,
        &Symbol::new(&env, "register_session_key"),
        vec![
            &env,
            attester.into_val(&env),
            session_key.clone().into_val(&env),
        ],
    );
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &attester_registry,
        &Symbol::new(&env, "set_probation"),
        vec![
            &env,
            admin.into_val(&env),
            attester.into_val(&env),
            true.into_val(&env),
        ],
    );

    // Max history: write prior attestations so the registry's storage is full.
    let patient = Address::generate(&env);
    let mut history: std::vec::Vec<(&Address, &str, Vec<Val>)> = std::vec::Vec::new();
    for i in 0..MAX_HISTORY {
        let record = BytesN::from_array(&env, &[(i % 251) as u8; 32]);
        let consent = vec![
            &env,
            patient.into_val(&env),
            attester.into_val(&env),
            record.clone().into_val(&env),
            1_000_000u64.into_val(&env),
        ];
        let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
            &registry,
            &Symbol::new(&env, "consent_attestation"),
            consent,
        );
        history.push((
            &registry,
            "attest",
            vec![
                &env,
                attester.into_val(&env),
                patient.into_val(&env),
                record.into_val(&env),
            ],
        ));
    }
    let _ = report.setup(&env, "attestation-registry/worst_case", &history);

    // Populated rate window: fill the attester's rate window before measuring.
    let mut rate_fill: std::vec::Vec<(&Address, &str, Vec<Val>)> = std::vec::Vec::new();
    for i in 0..RATE_WINDOW_FILL {
        let record = BytesN::from_array(&env, &[(200 + (i % 50)) as u8; 32]);
        let consent = vec![
            &env,
            patient.into_val(&env),
            attester.into_val(&env),
            record.clone().into_val(&env),
            1_000_000u64.into_val(&env),
        ];
        let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
            &registry,
            &Symbol::new(&env, "consent_attestation"),
            consent,
        );
        rate_fill.push((
            &registry,
            "attest",
            vec![
                &env,
                attester.into_val(&env),
                patient.into_val(&env),
                record.into_val(&env),
            ],
        ));
    }
    let _ = report.setup(&env, "attestation-registry/worst_case", &rate_fill);

    // Worst-case `attest`: every feature enabled, storage fully populated.
    let record = BytesN::from_array(&env, &[42; 32]);
    let consent = vec![
        &env,
        patient.into_val(&env),
        attester.into_val(&env),
        record.clone().into_val(&env),
        1_000_000u64.into_val(&env),
    ];
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &registry,
        &Symbol::new(&env, "consent_attestation"),
        consent,
    );
    report.measure(
        &env,
        "attestation-registry/attest_worst_case",
        &registry,
        "attest",
        vec![
            &env,
            attester.into_val(&env),
            patient.into_val(&env),
            record.into_val(&env),
        ],
    );

    // Worst-case `attest_with_scope`: facility scope plus every feature.
    let scope_record = BytesN::from_array(&env, &[43; 32]);
    let scope_consent = vec![
        &env,
        patient.into_val(&env),
        attester.into_val(&env),
        scope_record.clone().into_val(&env),
        1_000_000u64.into_val(&env),
    ];
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &registry,
        &Symbol::new(&env, "consent_attestation"),
        scope_consent,
    );
    report.measure(
        &env,
        "attestation-registry/attest_with_scope_worst_case",
        &registry,
        "attest_with_scope",
        vec![
            &env,
            attester.into_val(&env),
            patient.into_val(&env),
            scope_record.into_val(&env),
            facility.into_val(&env),
        ],
    );

    // Worst-case `co_attest`: maximum number of co-attesters on one record.
    let co_record = BytesN::from_array(&env, &[44; 32]);
    let co_consent = vec![
        &env,
        patient.into_val(&env),
        attester.into_val(&env),
        co_record.clone().into_val(&env),
        1_000_000u64.into_val(&env),
    ];
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &registry,
        &Symbol::new(&env, "consent_attestation"),
        co_consent,
    );
    let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
        &registry,
        &Symbol::new(&env, "attest"),
        vec![
            &env,
            attester.into_val(&env),
            patient.into_val(&env),
            co_record.clone().into_val(&env),
        ],
    );
    let mut co_fill: std::vec::Vec<(&Address, &str, Vec<Val>)> = std::vec::Vec::new();
    for co in co_attesters.iter().take(MAX_CO_ATTESTERS.saturating_sub(1) as usize) {
        co_fill.push((
            &registry,
            "co_attest",
            vec![
                &env,
                co.into_val(&env),
                co_record.clone().into_val(&env),
            ],
        ));
    }
    let _ = report.setup(&env, "attestation-registry/co_attest_worst_case", &co_fill);
    if let Some(last) = co_attesters.last() {
        report.measure(
            &env,
            "attestation-registry/co_attest_worst_case",
            &registry,
            "co_attest",
            vec![&env, last.into_val(&env), co_record.into_val(&env)],
        );
    }

    // Worst-case reads over the fully populated registry.
    report.measure(
        &env,
        "attestation-registry/get_attestation_worst_case",
        &registry,
        "get_attestation",
        vec![&env, record.into_val(&env)],
    );
    report.measure(
        &env,
        "attestation-registry/is_verified_worst_case",
        &registry,
        "is_verified",
        vec![&env, record.into_val(&env)],
    );
    Ok(())
}

/// Worst-case signature aggregation at `MAX_SIGNERS`: measure `__check_auth`
/// for all-ed25519, mixed and all-passkey signer sets, each combined with the
/// heaviest registry admin call so the per-transaction instruction budget can
/// be derived from the sum of the two.
fn multisig_account_auth_budget(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let wasm = load(dir, report, "multisig-account")?;
    let attesters = std::fs::read(dir.join("attester_registry.wasm"))?;

    for &(label, passkeys) in AUTH_MIXES {
        let passkey_count = passkeys.unwrap_or(MAX_SIGNERS).min(MAX_SIGNERS);
        let key = format!(
            "multisig-account/auth_budget/signers={MAX_SIGNERS}/passkeys={passkey_count}/{label}"
        );
        let env = new_env();
        let mut signer_vals: Vec<Val> = Vec::new(&env);
        for i in 0..MAX_SIGNERS {
            let passkey = i < passkey_count;
            signer_vals.push_back(signer_key(&env, passkey, (i as u8) + 1));
        }
        let account = deploy(
            &env,
            &wasm,
            vec![&env, signer_vals.into_val(&env), MAX_SIGNERS.into_val(&env)],
        );
        let payload = client_data(&env, AUTH_CLIENT_DATA_LENS[0]);
        let auth_args = vec![&env, payload, signer_vals.into_val(&env)];
        report.measure(&env, &key, &account, "__check_auth", auth_args);
    }

    // Heaviest registry admin call, measured on its own so the worst-case
    // transaction cost is the sum of this and the `__check_auth` metrics.
    let env = new_env();
    let admin = Address::generate(&env);
    let registry = deploy(&env, &attesters, vec![&env, admin.into_val(&env)]);
    grant_registrar(&env, &registry, &admin);
    let fill: std::vec::Vec<(&Address, &str, Vec<Val>)> = (1..LOADED_ATTESTERS)
        .map(|_| {
            let args = vec![
                &env,
                admin.into_val(&env),
                Address::generate(&env).into_val(&env),
            ];
            (&registry, "add_attester", args)
        })
        .collect();
    if report.setup(&env, "multisig-account/auth_budget/registry_admin", &fill) {
        let next = Address::generate(&env);
        report.measure(
            &env,
            "multisig-account/auth_budget/registry_admin",
            &registry,
            "add_attester",
            vec![&env, admin.into_val(&env), next.into_val(&env)],
        );
    }
    Ok(())
}

fn multisig_account(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let wasm = load(dir, report, "multisig-account")?;
    {
        let env = new_env();
        let signers: Vec<BytesN<32>> =
            (1..=3u8)
                .map(|i| BytesN::from_array(&env, &[i; 32]))
                .fold(Vec::new(&env), |mut v, k| {
                    v.push_back(k);
                    v
                });
        let account = deploy(
            &env,
            &wasm,
            vec![&env, signers.into_val(&env), 2u32.into_val(&env)],
        );
        report.measure(
            &env,
            "multisig-account/get_signers",
            &account,
            "get_signers",
            vec![&env],
        );
        report.measure(
            &env,
            "multisig-account/set_signers",
            &account,
            "set_signers",
            vec![&env, signers.into_val(&env), 3u32.into_val(&env)],
        );
    }

    for &count in &AUTH_SIGNER_COUNTS {
        for &passkeys in &AUTH_PASSKEY_COUNTS {
            let passkey_count = passkeys.unwrap_or(count).min(count);
            for &data_len in &AUTH_CLIENT_DATA_LENS {
                let key = format!(
                    "multisig-account/check_auth/signers={count}/passkeys={passkey_count}/client_data={data_len}"
                );
                let env = new_env();
                let mut signer_vals: Vec<Val> = Vec::new(&env);
                for i in 0..count {
                    let passkey = i < passkey_count;
                    signer_vals.push_back(signer_key(&env, passkey, (i as u8) + 1));
                }
                let account = deploy(
                    &env,
                    &wasm,
                    vec![
                        &env,
                        signer_vals.into_val(&env),
                        count.into_val(&env),
                    ],
                );
                let payload = client_data(&env, data_len);
                let auth_args = vec![
                    &env,
                    payload,
                    signer_vals.into_val(&env),
                ];
                report.measure(&env, &key, &account, "__check_auth", auth_args);
            }
        }
    }
    Ok(())
}

fn incentive_pool(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let attesters = std::fs::read(dir.join("attester_registry.wasm"))?;
    let wasm = load(dir, report, "incentive-pool")?;
    let env = new_env();
    let admin = Address::generate(&env);
    let token = env
        .register_stellar_asset_contract_v2(admin.clone())
        .address();
    let attester_registry = deploy(&env, &attesters, vec![&env, admin.into_val(&env)]);
    let pool = env.register(wasm.as_slice(), ());
    StellarAssetClient::new(&env, &token).mint(&admin, &1_000_000);
    let init = vec![
        &env,
        admin.into_val(&env),
        admin.into_val(&env),
        token.into_val(&env),
        attester_registry.into_val(&env),
        1_000i128.into_val(&env),
        10_000i128.into_val(&env),
    ];
    if report.measure(&env, "incentive-pool/initialize", &pool, "initialize", init) {
        report.measure(
            &env,
            "incentive-pool/fund",
            &pool,
            "fund",
            vec![&env, 100_000i128.into_val(&env)],
        );
    }
    Ok(())
}

/// Seed `count` attesters into the registry through the public entry point.
/// Returns the enrolled addresses so later scenarios can reuse them.
fn seed_attesters(
    env: &Env,
    registry: &Address,
    admin: &Address,
    count: u32,
) -> std::vec::Vec<Address> {
    (0..count)
        .map(|_| {
            let attester = Address::generate(env);
            let args = vec![env, admin.into_val(env), attester.into_val(env)];
            let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
                registry,
                &Symbol::new(env, "add_attester"),
                args,
            );
            attester
        })
        .collect()
}

/// Populated-state scenario for the attester registry: enrol to the target
/// scale, then measure the hot paths that touch the attester collection.
fn attester_registry_populated(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let wasm = load(dir, report, "attester-registry")?;
    let env = new_env();
    let admin = Address::generate(&env);
    let registry = deploy(&env, &wasm, vec![&env, admin.into_val(&env)]);
    grant_registrar(&env, &registry, &admin);
    let attesters = seed_attesters(&env, &registry, &admin, POPULATED_ATTESTERS);
    report
        .metrics
        .insert("attester-registry/populated/attesters".to_string(), POPULATED_ATTESTERS as u64);

    let probe = Address::generate(&env);
    report.measure(
        &env,
        "attester-registry/populated/add_attester",
        &registry,
        "add_attester",
        vec![&env, admin.into_val(&env), probe.into_val(&env)],
    );
    if let Some(first) = attesters.first() {
        report.measure(
            &env,
            "attester-registry/populated/is_attester",
            &registry,
            "is_attester",
            vec![&env, first.into_val(&env)],
        );
        report.measure(
            &env,
            "attester-registry/populated/remove_attester",
            &registry,
            "remove_attester",
            vec![&env, admin.into_val(&env), first.into_val(&env)],
        );
    }
    Ok(())
}

/// Measure `is_attester` (a membership lookup) at increasing registry sizes
/// and assert the claimed O(1) growth.
fn attester_registry_growth(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let wasm = load(dir, report, "attester-registry")?;
    let mut costs: std::vec::Vec<(u32, u64)> = std::vec::Vec::new();
    for size in GROWTH_SIZES {
        let env = new_env();
        let admin = Address::generate(&env);
        let registry = deploy(&env, &wasm, vec![&env, admin.into_val(&env)]);
        grant_registrar(&env, &registry, &admin);
        let attesters = seed_attesters(&env, &registry, &admin, size);
        let Some(probe) = attesters.last() else {
            continue;
        };
        let key = format!("attester-registry/growth/is_attester_n{size}");
        if report.measure(
            &env,
            &key,
            &registry,
            "is_attester",
            vec![&env, probe.into_val(&env)],
        ) {
            let cpu = report
                .metrics
                .get(&format!("{key}/cpu_instructions"))
                .copied()
                .unwrap_or(0);
            costs.push((size, cpu));
        }
    }
    if let (Some((_, small)), Some((_, large))) = (costs.first(), costs.last()) {
        report.assert_growth(
            "attester-registry/growth/is_attester",
            Growth::Constant,
            *small,
            *large,
        );
    }
    Ok(())
}

/// Populated-state scenario for the attestation registry: seed attesters and
/// a large attestation history, then measure the hot paths.
fn attestation_registry_populated(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let attesters = std::fs::read(dir.join("attester_registry.wasm"))?;
    let wasm = load(dir, report, "attestation-registry")?;
    let env = new_env();
    let admin = Address::generate(&env);
    let attester_registry = deploy(&env, &attesters, vec![&env, admin.into_val(&env)]);
    let registry = deploy(
        &env,
        &wasm,
        vec![&env, admin.into_val(&env), attester_registry.into_val(&env)],
    );
    grant_registrar(&env, &attester_registry, &admin);
    let enrolled = seed_attesters(&env, &attester_registry, &admin, LOADED_ATTESTERS);
    let Some(attester) = enrolled.first() else {
        return Ok(());
    };
    let patient = Address::generate(&env);

    // Simulate a large attestation history by writing records straight into
    // storage, so seeding does not pay the full `attest` cost per record.
    let mut seeded = 0u64;
    for i in 0..POPULATED_ATTESTATIONS {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&i.to_be_bytes());
        let record = BytesN::from_array(&env, &bytes);
        let consent = vec![
            &env,
            patient.into_val(&env),
            attester.into_val(&env),
            record.into_val(&env),
            1_000_000u64.into_val(&env),
        ];
        let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
            &registry,
            &Symbol::new(&env, "consent_attestation"),
            consent,
        );
        let args = vec![
            &env,
            attester.into_val(&env),
            patient.into_val(&env),
            record.into_val(&env),
        ];
        if env
            .try_invoke_contract::<Val, soroban_sdk::Error>(
                &registry,
                &Symbol::new(&env, "attest"),
                args,
            )
            .is_ok()
        {
            seeded += 1;
        }
    }
    report.metrics.insert(
        "attestation-registry/populated/attestations".to_string(),
        seeded,
    );

    let record = BytesN::from_array(&env, &[7; 32]);
    report.measure(
        &env,
        "attestation-registry/populated/get_attestation",
        &registry,
        "get_attestation",
        vec![&env, record.into_val(&env)],
    );
    report.measure(
        &env,
        "attestation-registry/populated/is_verified",
        &registry,
        "is_verified",
        vec![&env, record.into_val(&env)],
    );
    Ok(())
}

/// Measure `get_attestation` (a keyed lookup) at increasing history sizes and
/// assert the claimed O(1) growth.
fn attestation_registry_growth(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let attesters = std::fs::read(dir.join("attester_registry.wasm"))?;
    let wasm = load(dir, report, "attestation-registry")?;
    let mut costs: std::vec::Vec<(u32, u64)> = std::vec::Vec::new();
    for size in GROWTH_SIZES {
        let env = new_env();
        let admin = Address::generate(&env);
        let attester_registry = deploy(&env, &attesters, vec![&env, admin.into_val(&env)]);
        let registry = deploy(
            &env,
            &wasm,
            vec![&env, admin.into_val(&env), attester_registry.into_val(&env)],
        );
        grant_registrar(&env, &attester_registry, &admin);
        let enrolled = seed_attesters(&env, &attester_registry, &admin, 1);
        let Some(attester) = enrolled.first() else {
            continue;
        };
        let patient = Address::generate(&env);
        let mut last = BytesN::from_array(&env, &[0; 32]);
        for i in 0..size {
            let mut bytes = [0u8; 32];
            bytes[..4].copy_from_slice(&i.to_be_bytes());
            last = BytesN::from_array(&env, &bytes);
            let consent = vec![
                &env,
                patient.into_val(&env),
                attester.into_val(&env),
                last.into_val(&env),
                1_000_000u64.into_val(&env),
            ];
            let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
                &registry,
                &Symbol::new(&env, "consent_attestation"),
                consent,
            );
            let args = vec![
                &env,
                attester.into_val(&env),
                patient.into_val(&env),
                last.into_val(&env),
            ];
            let _ = env.try_invoke_contract::<Val, soroban_sdk::Error>(
                &registry,
                &Symbol::new(&env, "attest"),
                args,
            );
        }
        let key = format!("attestation-registry/growth/get_attestation_n{size}");
        if report.measure(
            &env,
            &key,
            &registry,
            "get_attestation",
            vec![&env, last.into_val(&env)],
        ) {
            let cpu = report
                .metrics
                .get(&format!("{key}/cpu_instructions"))
                .copied()
                .unwrap_or(0);
            costs.push((size, cpu));
        }
    }
    if let (Some((_, small)), Some((_, large))) = (costs.first(), costs.last()) {
        report.assert_growth(
            "attestation-registry/growth/get_attestation",
            Growth::Constant,
            *small,
            *large,
        );
    }
    Ok(())
}

/// Populated-state scenario for the multisig account: a large signer set.
fn multisig_account_populated(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let wasm = load(dir, report, "multisig-account")?;
    let env = new_env();
    let signers: Vec<BytesN<32>> = (0..POPULATED_FACILITIES)
        .map(|i| {
            let mut bytes = [0u8; 32];
            bytes[..4].copy_from_slice(&i.to_be_bytes());
            BytesN::from_array(&env, &bytes)
        })
        .fold(Vec::new(&env), |mut v, k| {
            v.push_back(k);
            v
        });
    let account = deploy(
        &env,
        &wasm,
        vec![&env, signers.into_val(&env), 2u32.into_val(&env)],
    );
    report.metrics.insert(
        "multisig-account/populated/signers".to_string(),
        u64::from(POPULATED_FACILITIES),
    );
    report.measure(
        &env,
        "multisig-account/populated/get_signers",
        &account,
        "get_signers",
        vec![&env],
    );
    Ok(())
}

/// Measure `get_signers` at increasing signer-set sizes and assert the
/// claimed O(1) growth of the lookup itself.
fn multisig_account_growth(dir: &Path, report: &mut Report) -> anyhow::Result<()> {
    let wasm = load(dir, report, "multisig-account")?;
    let mut costs: std::vec::Vec<(u32, u64)> = std::vec::Vec::new();
    for size in GROWTH_SIZES {
        let env = new_env();
        let signers: Vec<BytesN<32>> = (0..size)
            .map(|i| {
                let mut bytes = [0u8; 32];
                bytes[..4].copy_from_slice(&i.to_be_bytes());
                BytesN::from_array(&env, &bytes)
            })
            .fold(Vec::new(&env), |mut v, k| {
                v.push_back(k);
                v
            });
        let account = deploy(
            &env,
            &wasm,
            vec![&env, signers.into_val(&env), 2u32.into_val(&env)],
        );
        let key = format!("multisig-account/growth/get_signers_n{size}");
        if report.measure(&env, &key, &account, "get_signers", vec![&env]) {
            let cpu = report
                .metrics
                .get(&format!("{key}/cpu_instructions"))
                .copied()
                .unwrap_or(0);
            costs.push((size, cpu));
        }
    }
    if let (Some((_, small)), Some((_, large))) = (costs.first(), costs.last()) {
        report.assert_growth(
            "multisig-account/growth/get_signers",
            Growth::Constant,
            *small,
            *large,
        );
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    // Setup panics are reported as errors; keep stderr quiet about them.
    panic::set_hook(Box::new(|_| {}));
    let mut report = Report::default();
    for (contract, run) in [
        (
            "attester-registry",
            attester_registry as fn(&Path, &mut Report) -> anyhow::Result<()>,
        ),
        ("attestation-registry", attestation_registry),
        (
            "attestation-registry-worst-case",
            attestation_registry_worst_case,
        ),
        ("multisig-account", multisig_account),
        ("multisig-account-auth-budget", multisig_account_auth_budget),
        ("incentive-pool", incentive_pool),
        ("attester-registry-populated", attester_registry_populated),
        ("attester-registry-growth", attester_registry_growth),
        ("attestation-registry-batch", attestation_registry_batch),
        ("attestation-registry-populated", attestation_registry_populated),
        ("attestation-registry-growth", attestation_registry_growth),
        ("multisig-account-populated", multisig_account_populated),
        ("multisig-account-growth", multisig_account_growth),
    ] {
        // A contract missing from the build (it did not exist yet at the
        // measured commit) or whose constructor differs is an error entry,
        // not a harness failure.
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| run(&cli.wasm_dir, &mut report)));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                report
                    .errors
                    .insert(contract.to_string(), format!("{err:#}"));
            }
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                let msg = msg.lines().next().unwrap_or_default();
                report
                    .errors
                    .insert(contract.to_string(), format!("setup panicked: {msg}"));
            }
        }
    }
    let out = serde_json::json!({
        "schema": 1,
        "metrics": report.metrics,
        "errors": report.errors,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}
