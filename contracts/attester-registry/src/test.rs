extern crate std;

use super::*;
use soroban_sdk::testutils::{Address as _, Events as _};
use soroban_sdk::{Env, Event, IntoVal, String};
use std::io::Write as _;

/// Environment variable naming the file that receives TLA+ action traces.
///
/// When unset (the default) trace emission is a no-op, so ordinary test runs
/// are unaffected. When set, every recorded action is appended as one JSON
/// object per line, suitable for the trace-validation spec in
/// `verification/tla/`.
const TRACE_ENV_VAR: &str = "LAFIYA_TLA_TRACE";

/// Appends one JSON object describing a state-changing action to the trace
/// file named by `LAFIYA_TLA_TRACE`, if that variable is set.
///
/// `action` is the TLA+ action name (e.g. `"AddAttester"`), `args` is a JSON
/// object literal of the action's relevant arguments, and `state` is a JSON
/// object literal describing the resulting state. The line is written as
/// `{"action":<action>,"args":<args>,"state":<state>}`.
fn emit_trace(action: &str, args: &str, state: &str) {
    let Ok(path) = std::env::var(TRACE_ENV_VAR) else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let line = std::format!("{{\"action\":\"{action}\",\"args\":{args},\"state\":{state}}}\n");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("failed to open TLA+ trace file");
    file.write_all(line.as_bytes())
        .expect("failed to write TLA+ trace line");
}

/// JSON-encodes a Soroban `String` value as a quoted string.
fn trace_str(value: &String) -> std::string::String {
    let mut out = std::string::String::from("\"");
    for byte in value.to_string().as_bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            other => out.push(other as char),
        }
    }
    out.push('"');
    out
}

/// JSON-encodes an optional Soroban `String` value.
fn trace_opt_str(value: &Option<String>) -> std::string::String {
    match value {
        Some(v) => trace_str(v),
        None => std::string::String::from("null"),
    }
}

/// JSON-encodes an optional `u64` value.
fn trace_opt_u64(value: &Option<u64>) -> std::string::String {
    match value {
        Some(v) => std::format!("{v}"),
        None => std::string::String::from("null"),
    }
}

/// JSON-encodes an optional 32-byte hash as a hex string.
fn trace_opt_hash(value: &Option<BytesN<32>>) -> std::string::String {
    match value {
        Some(v) => {
            let bytes = v.to_array();
            let mut out = std::string::String::from("\"");
            for byte in bytes {
                out.push_str(&std::format!("{byte:02x}"));
            }
            out.push('"');
            out
        }
        None => std::string::String::from("null"),
    }
}

/// JSON-encodes an `AttesterStatusKind` as its TLA+ variant name.
fn trace_status_kind(kind: &AttesterStatusKind) -> &'static str {
    match kind {
        AttesterStatusKind::Active => "Active",
        AttesterStatusKind::Suspended => "Suspended",
        AttesterStatusKind::NotYetValid => "NotYetValid",
        AttesterStatusKind::Expired => "Expired",
    }
}

/// JSON-encodes the observable post-state of `attester` for trace validation.
fn trace_attester_state(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
) -> std::string::String {
    let count = client.get_attester_count();
    let seq = last_seq(env, &client.address);
    match client.get_attester_status(attester) {
        Some(status) => {
            let info = status.info;
            std::format!(
                "{{\"attester\":\"{attester}\",\"status\":\"{}\",\"suspended\":{},\"region\":{},\"license_hash\":{},\"valid_from\":{},\"valid_until\":{},\"count\":{count},\"seq\":{seq}}}",
                trace_status_kind(&status.status),
                info.suspended,
                trace_opt_str(&info.region),
                trace_opt_hash(&info.license_hash),
                trace_opt_u64(&info.valid_from),
                trace_opt_u64(&info.valid_until),
            )
        }
        None => std::format!(
            "{{\"attester\":\"{attester}\",\"status\":\"Absent\",\"suspended\":false,\"region\":null,\"license_hash\":null,\"valid_from\":null,\"valid_until\":null,\"count\":{count},\"seq\":{seq}}}"
        ),
    }
}

/// Records an `AddAttester` action and the resulting state of `attester`.
fn trace_add_attester(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
) {
    let args = std::format!("{{\"attester\":\"{attester}\"}}");
    let state = trace_attester_state(env, client, attester);
    emit_trace("AddAttester", &args, &state);
}

/// Records an `AddAttesterWithInfo` action and the resulting state.
fn trace_add_attester_with_info(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
    license_hash: &Option<BytesN<32>>,
    region: &Option<String>,
    valid_from: &Option<u64>,
    valid_until: &Option<u64>,
) {
    let args = std::format!(
        "{{\"attester\":\"{attester}\",\"license_hash\":{},\"region\":{},\"valid_from\":{},\"valid_until\":{}}}",
        trace_opt_hash(license_hash),
        trace_opt_str(region),
        trace_opt_u64(valid_from),
        trace_opt_u64(valid_until),
    );
    let state = trace_attester_state(env, client, attester);
    emit_trace("AddAttesterWithInfo", &args, &state);
}

/// Records a `RemoveAttester` action and the resulting state.
fn trace_remove_attester(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
) {
    let args = std::format!("{{\"attester\":\"{attester}\"}}");
    let state = trace_attester_state(env, client, attester);
    emit_trace("RemoveAttester", &args, &state);
}

/// Records a `RevokeAttester` action and the resulting state.
fn trace_revoke_attester(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
) {
    let args = std::format!("{{\"attester\":\"{attester}\"}}");
    let state = trace_attester_state(env, client, attester);
    emit_trace("RevokeAttester", &args, &state);
}

/// Records a `SuspendAttester` action and the resulting state.
fn trace_suspend_attester(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
) {
    let args = std::format!("{{\"attester\":\"{attester}\"}}");
    let state = trace_attester_state(env, client, attester);
    emit_trace("SuspendAttester", &args, &state);
}

/// Records a `ReinstateAttester` action and the resulting state.
fn trace_reinstate_attester(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
) {
    let args = std::format!("{{\"attester\":\"{attester}\"}}");
    let state = trace_attester_state(env, client, attester);
    emit_trace("ReinstateAttester", &args, &state);
}

/// Records an `UpdateAttesterInfo` action and the resulting state.
fn trace_update_attester_info(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
    license_hash: &Option<BytesN<32>>,
    region: &Option<String>,
    valid_from: &Option<u64>,
    valid_until: &Option<u64>,
) {
    let args = std::format!(
        "{{\"attester\":\"{attester}\",\"license_hash\":{},\"region\":{},\"valid_from\":{},\"valid_until\":{}}}",
        trace_opt_hash(license_hash),
        trace_opt_str(region),
        trace_opt_u64(valid_from),
        trace_opt_u64(valid_until),
    );
    let state = trace_attester_state(env, client, attester);
    emit_trace("UpdateAttesterInfo", &args, &state);
}

/// Records a `SetProbation` action and the resulting state.
fn trace_set_probation(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
    on_probation: bool,
) {
    let args = std::format!("{{\"attester\":\"{attester}\",\"on_probation\":{on_probation}}}");
    let state = trace_attester_state(env, client, attester);
    emit_trace("SetProbation", &args, &state);
}

/// Records a `RotateAttester` action and the resulting states of both the old
/// and new attester addresses.
fn trace_rotate_attester(
    env: &Env,
    client: &AttesterRegistryClient,
    old_attester: &Address,
    new_attester: &Address,
) {
    let args = std::format!(
        "{{\"old_attester\":\"{old_attester}\",\"new_attester\":\"{new_attester}\"}}"
    );
    let state = std::format!(
        "{{\"old\":{},\"new\":{}}}",
        trace_attester_state(env, client, old_attester),
        trace_attester_state(env, client, new_attester),
    );
    emit_trace("RotateAttester", &args, &state);
}

fn setup() -> (Env, AttesterRegistryClient<'static>, Address) {
    let system = lafiya_test_utils::SystemBuilder::new().with_attester_registry().build();
    let env = system.env.clone();
    let admin = system.admin.clone();
    let client = system.attester_registry.clone();
    (env, client, admin)
}

/// The sequence number of the most recently emitted event.
fn last_seq(env: &Env, contract: &Address) -> u64 {
    env.as_contract(contract, || {
        storage::get(env, &DataKey::EventSeq).unwrap_or(0)
    })
}

/// The `AttesterStateChanged` event emitted by the most recent mutation.
///
/// Every mutating entry point emits exactly one such event as its last event,
/// so this is the event indexers use to rebuild attester state.
fn last_state_changed(env: &Env, contract: &Address) -> AttesterStateChanged {
    let events = env.events().all();
    let (_, _, data) = events.last().expect("expected at least one event");
    AttesterStateChanged::from_xdr(env, contract, &data)
}

/// The full post-state of `attester` as reported by contract reads.
fn read_state(
    env: &Env,
    client: &AttesterRegistryClient,
    attester: &Address,
) -> Option<AttesterStateChanged> {
    let status = client.get_attester_status(attester)?;
    let info = status.info;
    Some(AttesterStateChanged {
        attester: attester.clone(),
        status: status.status,
        tier: info.tier,
        region: info.region,
        probation: info.probation,
        info_hash: info.license_hash,
        seq: last_seq(env, &client.address),
    })
}

fn initialize_for_tests(client: &AttesterRegistryClient, admin: &Address) {
    client.grant_role(&Role::Registrar, admin);
    client.grant_role(&Role::Guardian, admin);
}

#[test]
fn get_schema_version_succeeds() {
    // Asserts the literal current schema version, not just that the call
    // succeeds. Any change to this expected value is a schema version bump
    // and must be deliberate, paired with a migration plan (see
    // `needs_migration`/`migrate` in lib.rs), and not an accidental side
    // effect of an unrelated change.
    let (_, client, _admin) = setup();
    // Bumped from 5 to 6 to introduce scoped device session keys; the bump is
    // paired with the migration path in `migrate`/`needs_migration`.
    assert_eq!(client.get_schema_version(), 6);
}

#[test]
fn constructor_sets_admin() {
    let (_, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    assert_eq!(client.get_admin(), admin);
}

#[test]
fn is_attester_false_before_allowlisting() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let someone = Address::generate(&env);
    assert!(!client.is_attester(&someone));
    assert!(!client.is_attester_for_region(&someone, &String::from_str(&env, "NG-LA")));
}

#[test]
fn unscoped_attester_remains_valid_for_any_region() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    assert!(client.is_attester_for_region(&attester, &String::from_str(&env, "NG-LA")));
    assert!(client.is_attester_for_region(&attester, &String::from_str(&env, "NG-FC")));
}

#[test]
fn add_attester_allowlists_and_emits_event() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);

    assert_eq!(
        env.auths(),
        std::vec![(
            admin.clone(),
            soroban_sdk::testutils::AuthorizedInvocation {
                function: soroban_sdk::testutils::AuthorizedFunction::Contract((
                    client.address.clone(),
                    soroban_sdk::Symbol::new(&env, "add_attester"),
                    (admin.clone(), attester.clone()).into_val(&env),
                )),
                sub_invocations: std::vec![],
            },
        )]
    );

    // Reading the sequence runs a contract call, which resets the event log.
    let events = env.events().all();
    let expected_event = AttesterAdded {
        seq: last_seq(&env, &client.address),
        attester: attester.clone(),
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    assert_eq!(
        events,
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );

    assert!(client.is_attester(&attester));
}

#[test]
fn remove_attester_revokes_allowlisting() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    assert!(client.is_attester(&attester));

    let expected_event = AttesterRemoved {
        seq: last_seq(&env, &client.address) + 1,
        attester: attester.clone(),
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    client.remove_attester(&admin, &attester);
    trace_remove_attester(&env, &client, &attester);
    assert_eq!(
        env.events().all(),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
    assert!(!client.is_attester(&attester));

    client.remove_attester(&admin, &attester);
    trace_remove_attester(&env, &client, &attester);
    assert!(env.events().all().events().is_empty());
}

#[test]
fn remove_attester_never_added_is_a_no_op() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.remove_attester(&admin, &attester);
    assert!(!client.is_attester(&attester));
    assert!(env.events().all().events().is_empty());

    client.remove_attester(&admin, &attester);
    assert!(env.events().all().events().is_empty());
}

#[test]
fn attester_can_revoke_own_key_and_emits_event() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    assert_eq!(client.get_attester_count(), 1);

    client.revoke_attester(&attester);
    trace_revoke_attester(&env, &client, &attester);
    assert_eq!(
        env.events().all(),
        std::vec![AttesterRevoked {
            seq: last_seq(&env, &client.address),
            attester: attester.clone()
        }
        .to_xdr(&env, &client.address)],
    );

    assert!(!client.is_attester(&attester));
    assert_eq!(client.get_attester_info(&attester), None);
    assert_eq!(client.get_attester_status(&attester), None);
    assert_eq!(client.get_attester_count(), 0);
}

#[test]
fn revoking_unknown_or_already_revoked_attester_is_idempotent() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.revoke_attester(&attester);
    trace_revoke_attester(&env, &client, &attester);
    client.revoke_attester(&attester);
    trace_revoke_attester(&env, &client, &attester);

    assert_eq!(
        env.events().all(),
        std::vec![AttesterRevoked {
            attester,
            seq: last_seq(&env, &client.address)
        }
        .to_xdr(&env, &client.address)],
    );
    assert_eq!(client.get_attester_count(), 0);
}

#[test]
fn attester_can_revoke_own_key_while_paused() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.pause(&admin);

    client.revoke_attester(&attester);
    trace_revoke_attester(&env, &client, &attester);

    assert!(!client.is_attester(&attester));
    assert_eq!(client.get_attester_count(), 0);
}

#[test]
fn add_attester_without_registrar_role_fails() {
    let (env, client, admin) = setup();
    let attester = Address::generate(&env);

    let result = client.try_add_attester(&admin, &attester);
    assert_eq!(result, Err(Ok(Error::RoleNotGranted)));
}

#[test]
fn add_attester_without_admin_auth_fails() {
    // No mock_all_auths(): calls must present a real, matching auth entry.
    let (env, client, admin) = setup();
    let attester = Address::generate(&env);

    env.mock_all_auths();
    initialize_for_tests(&client, &admin);

    // Only mock an auth entry for `attester`, not `admin`, so the registrar's
    // require_auth() has nothing to satisfy it.
    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &attester,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "add_attester",
            args: (admin.clone(), attester.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_add_attester(&admin, &attester);
    assert_eq!(result, Err(Err(soroban_sdk::InvokeError::Abort)));
    assert!(!client.is_attester(&attester));
}

#[test]
fn propose_admin_by_non_admin_fails() {
    let (env, client, admin) = setup();
    let new_admin = Address::generate(&env);
    let malicious = Address::generate(&env);

    env.mock_all_auths();
    initialize_for_tests(&client, &admin);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &malicious,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "propose_admin",
            args: (new_admin.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_propose_admin(&new_admin);
    assert!(result.is_err());
}

#[test]
fn accept_admin_by_wrong_address_fails() {
    let (env, client, admin) = setup();
    let new_admin = Address::generate(&env);
    let malicious = Address::generate(&env);

    env.mock_all_auths();
    initialize_for_tests(&client, &admin);
    client.propose_admin(&new_admin);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &malicious,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "accept_admin",
            args: ().into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_accept_admin();
    assert!(result.is_err());
}

#[test]
fn accept_admin_with_no_pending_proposal_fails() {
    let (_env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let result = client.try_accept_admin();
    assert_eq!(result, Err(Ok(Error::NoPendingTransfer)));
}

#[test]
fn successful_admin_transfer_flow() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let new_admin = Address::generate(&env);

    client.propose_admin(&new_admin);

    assert_eq!(
        env.auths(),
        std::vec![(
            admin.clone(),
            soroban_sdk::testutils::AuthorizedInvocation {
                function: soroban_sdk::testutils::AuthorizedFunction::Contract((
                    client.address.clone(),
                    soroban_sdk::Symbol::new(&env, "propose_admin"),
                    (new_admin.clone(),).into_val(&env),
                )),
                sub_invocations: std::vec![],
            },
        )]
    );

    client.accept_admin();

    assert_eq!(
        env.auths(),
        std::vec![(
            new_admin.clone(),
            soroban_sdk::testutils::AuthorizedInvocation {
                function: soroban_sdk::testutils::AuthorizedFunction::Contract((
                    client.address.clone(),
                    soroban_sdk::Symbol::new(&env, "accept_admin"),
                    ().into_val(&env),
                )),
                sub_invocations: std::vec![],
            },
        )]
    );

    // Reading the sequence runs a contract call, which resets the event log.
    let events = env.events().all();
    let expected_event = AdminTransferred {
        seq: last_seq(&env, &client.address),
        previous_admin: admin.clone(),
        new_admin: new_admin.clone(),
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    assert_eq!(
        events,
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );

    client.revoke_role(&Role::Registrar, &admin);
    client.grant_role(&Role::Registrar, &new_admin);
    let attester = Address::generate(&env);
    client.add_attester(&new_admin, &attester);

    assert_eq!(
        env.auths(),
        std::vec![(
            new_admin.clone(),
            soroban_sdk::testutils::AuthorizedInvocation {
                function: soroban_sdk::testutils::AuthorizedFunction::Contract((
                    client.address.clone(),
                    soroban_sdk::Symbol::new(&env, "add_attester"),
                    (new_admin.clone(), attester.clone()).into_val(&env),
                )),
                sub_invocations: std::vec![],
            },
        )]
    );

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &admin,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "add_attester",
            args: (admin.clone(), attester.clone()).into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_add_attester(&admin, &attester);
    assert!(result.is_err());
}

#[test]
fn add_attester_beyond_cap_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    client.set_max_attesters(&2);

    client.add_attester(&admin, &Address::generate(&env));
    client.add_attester(&admin, &Address::generate(&env));
    assert_eq!(client.get_attester_count(), 2);

    let result = client.try_add_attester(&admin, &Address::generate(&env));
    assert_eq!(result, Err(Ok(Error::AllowlistFull)));
    assert_eq!(client.get_attester_count(), 2);
}

#[test]
fn removing_an_attester_frees_cap_slot() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    client.set_max_attesters(&1);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    assert_eq!(
        client.try_add_attester(&admin, &Address::generate(&env)),
        Err(Ok(Error::AllowlistFull))
    );

    client.remove_attester(&admin, &attester);
    assert_eq!(client.get_attester_count(), 0);
    client.add_attester(&admin, &Address::generate(&env));
    assert_eq!(client.get_attester_count(), 1);
}

#[test]
fn re_adding_an_existing_attester_does_not_consume_cap() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    client.set_max_attesters(&1);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.add_attester(&admin, &attester);
    assert_eq!(client.get_attester_count(), 1);
}

#[test]
fn re_adding_existing_attester_preserves_info_and_emits_no_added_event() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    let original_hash = BytesN::from_array(&env, &[1u8; 32]);
    let original_region = String::from_str(&env, "NG-WE");
    client.add_attester_with_info(
        &admin,
        &attester,
        &Some(original_hash.clone()),
        &Some(original_region.clone()),
        &None,
        &None,
    );
    trace_add_attester_with_info(
        &env,
        &client,
        &attester,
        &Some(original_hash.clone()),
        &Some(original_region.clone()),
        &None,
        &None,
    );

    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    assert_eq!(
        client.get_attester_info(&attester),
        Some(AttesterInfo {
            license_hash: Some(original_hash.clone()),
            region: Some(original_region.clone()),
            valid_from: None,
            valid_until: None,
            suspended: false,
            removed: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: None,
        }),
    );
    assert!(env.events().all().events().is_empty());

    let replacement_hash = BytesN::from_array(&env, &[2u8; 32]);
    let replacement_region = String::from_str(&env, "NG-EA");
    client.add_attester_with_info(
        &admin,
        &attester,
        &Some(replacement_hash.clone()),
        &Some(replacement_region.clone()),
        &None,
        &None,
    );
    trace_add_attester_with_info(
        &env,
        &client,
        &attester,
        &Some(replacement_hash),
        &Some(replacement_region),
        &None,
        &None,
    );
    assert_eq!(
        client.get_attester_info(&attester),
        Some(AttesterInfo {
            license_hash: Some(original_hash),
            region: Some(original_region),
            valid_from: None,
            valid_until: None,
            suspended: false,
            removed: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: None,
        }),
    );
    assert!(env.events().all().events().is_empty());
}

#[test]
fn update_attester_info_on_unknown_attester_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    let license_hash = BytesN::from_array(&env, &[1u8; 32]);
    let region = String::from_str(&env, "NG-WE");
    let result = client.try_update_attester_info(
        &admin,
        &attester,
        &Some(license_hash),
        &Some(region),
        &None,
        &None,
    );
    assert_eq!(result, Err(Ok(Error::AttesterNotFound)));
}

#[test]
fn update_attester_info_on_removed_attester_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.remove_attester(&admin, &attester);
    trace_remove_attester(&env, &client, &attester);

    let result = client.try_update_attester_info(&admin, &attester, &None, &None, &None, &None);
    assert_eq!(result, Err(Ok(Error::AttesterNotFound)));
}

#[test]
fn update_attester_info_updates_metadata_and_emits_distinct_event() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    let initial_hash = BytesN::from_array(&env, &[1u8; 32]);
    let initial_region = String::from_str(&env, "NG-WE");
    client.add_attester_with_info(
        &admin,
        &attester,
        &Some(initial_hash.clone()),
        &Some(initial_region.clone()),
        &None,
        &None,
    );
    trace_add_attester_with_info(
        &env,
        &client,
        &attester,
        &Some(initial_hash),
        &Some(initial_region),
        &None,
        &None,
    );

    // Check event was emitted before any other call clears it.
    // Reading the sequence runs a contract call, which resets the event log.
    let events = env.events().all();
    let expected_added_event = AttesterAdded {
        seq: last_seq(&env, &client.address),
        attester: attester.clone(),
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    assert_eq!(
        events,
        std::vec![expected_added_event.to_xdr(&env, &client.address)],
    );

    let updated_hash = BytesN::from_array(&env, &[2u8; 32]);
    let updated_region = String::from_str(&env, "NG-EA");
    client.update_attester_info(
        &admin,
        &attester,
        &Some(updated_hash.clone()),
        &Some(updated_region.clone()),
        &Some(100),
        &Some(200),
    );
    trace_update_attester_info(
        &env,
        &client,
        &attester,
        &Some(updated_hash.clone()),
        &Some(updated_region.clone()),
        &Some(100),
        &Some(200),
    );

    let updated_events = env.events().all();
    let expected_updated_event = AttesterInfoUpdated {
        seq: last_seq(&env, &client.address),
        attester: attester.clone(),
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    assert_eq!(
        updated_events,
        std::vec![expected_updated_event.to_xdr(&env, &client.address)],
    );

    assert_eq!(
        client.get_attester_info(&attester),
        Some(AttesterInfo {
            license_hash: Some(updated_hash),
            region: Some(updated_region),
            valid_from: Some(100),
            valid_until: Some(200),
            suspended: false,
            removed: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: None,
        }),
    );
}

#[test]
fn update_attester_info_without_admin_auth_fails() {
    let (env, client, admin) = setup();
    let attester = Address::generate(&env);

    env.mock_all_auths();
    initialize_for_tests(&client, &admin);
    client.add_attester(&admin, &attester);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &attester,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "update_attester_info",
            args: (
                admin.clone(),
                attester.clone(),
                None::<BytesN<32>>,
                None::<Symbol>,
                None::<u64>,
                None::<u64>,
            )
                .into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_update_attester_info(&admin, &attester, &None, &None, &None, &None);
    assert_eq!(result, Err(Err(soroban_sdk::InvokeError::Abort)));
}

#[test]
fn update_attester_info_while_paused_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.pause(&admin);

    let result = client.try_update_attester_info(&admin, &attester, &None, &None, &None, &None);
    assert_eq!(result, Err(Ok(Error::ContractPaused)));
}

#[test]
fn get_attester_status_for_unknown_attester_is_none() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    assert_eq!(client.get_attester_status(&attester), None);
}

#[test]
fn get_attester_status_for_removed_attester_is_none() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.remove_attester(&admin, &attester);
    trace_remove_attester(&env, &client, &attester);

    assert_eq!(client.get_attester_status(&attester), None);
}

#[test]
fn lowering_max_attesters_below_current_count_does_not_evict() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    // Add 3 attesters with no cap restriction.
    let attester1 = Address::generate(&env);
    let attester2 = Address::generate(&env);
    let attester3 = Address::generate(&env);
    client.add_attester(&admin, &attester1);
    client.add_attester(&admin, &attester2);
    client.add_attester(&admin, &attester3);
    assert_eq!(client.get_attester_count(), 3);

    // Lower the cap to 1 — well below the current count of 3.
    client.set_max_attesters(&1);
    assert_eq!(client.get_max_attesters(), 1);

    // All previously-added attesters must still be active — no eviction.
    assert!(client.is_attester(&attester1));
    assert!(client.is_attester(&attester2));
    assert!(client.is_attester(&attester3));
    assert_eq!(client.get_attester_count(), 3);

    // Adding a new attester must fail with AllowlistFull because count >= cap.
    let new_attester = Address::generate(&env);
    let result = client.try_add_attester(&admin, &new_attester);
    assert_eq!(result, Err(Ok(Error::AllowlistFull)));
    assert!(!client.is_attester(&new_attester));
}

#[test]
fn suspend_unknown_attester_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let never_added = Address::generate(&env);
    assert!(!client.is_attester(&never_added));

    assert_eq!(
        client.try_suspend_attester(&admin, &never_added),
        Err(Ok(Error::AttesterNotFound))
    );
    assert!(!client.is_attester(&never_added));
    assert_eq!(client.get_attester_status(&never_added), None);
}

#[test]
fn get_attester_status_reports_metadata_and_suspension_consistently() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    let license_hash = BytesN::from_array(&env, &[3u8; 32]);
    let region = String::from_str(&env, "NG-NO");
    client.add_attester_with_info(
        &admin,
        &attester,
        &Some(license_hash.clone()),
        &Some(region.clone()),
        &Some(0),
        &Some(1),
    );
    trace_add_attester_with_info(
        &env,
        &client,
        &attester,
        &Some(license_hash.clone()),
        &Some(region.clone()),
        &Some(0),
        &Some(1),
    );

    assert_eq!(
        client.get_attester_status(&attester),
        Some(AttesterStatus {
            info: AttesterInfo {
                license_hash: Some(license_hash.clone()),
                region: Some(region.clone()),
                valid_from: Some(0),
                valid_until: Some(1),
                suspended: false,
                removed: false,
                suspension_reason: None,
                suspended_since: None,
                trust_revoked_after: None,
            },
            suspended: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: None,
            status: AttesterStatusKind::Active,
        }),
    );
    assert!(client.is_attester(&attester));

    client.suspend_attester(&admin, &attester);
    trace_suspend_attester(&env, &client, &attester);
    assert_eq!(
        client.get_attester_status(&attester),
        Some(AttesterStatus {
            info: AttesterInfo {
                license_hash: Some(license_hash.clone()),
                region: Some(region.clone()),
                valid_from: Some(0),
                valid_until: Some(1),
                suspended: true,
                removed: false,
                suspension_reason: Some(Symbol::new(&env, "administrative")),
                suspended_since: Some(env.ledger().timestamp()),
                trust_revoked_after: Some(env.ledger().timestamp()),
            },
            suspended: true,
            suspension_reason: Some(Symbol::new(&env, "administrative")),
            suspended_since: Some(env.ledger().timestamp()),
            trust_revoked_after: Some(env.ledger().timestamp()),
            status: AttesterStatusKind::Suspended,
        }),
    );
    assert!(!client.is_attester(&attester));

    client.reinstate_attester(&admin, &attester);
    trace_reinstate_attester(&env, &client, &attester);
    assert_eq!(
        client.get_attester_status(&attester),
        Some(AttesterStatus {
            info: AttesterInfo {
                license_hash: Some(license_hash),
                region: Some(region),
                valid_from: Some(0),
                valid_until: Some(1),
                suspended: false,
                removed: false,
                suspension_reason: None,
                suspended_since: None,
                trust_revoked_after: Some(env.ledger().timestamp()),
            },
            suspended: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: Some(env.ledger().timestamp()),
            status: AttesterStatusKind::Active,
        }),
    );
    assert!(client.is_attester(&attester));
}

#[test]
fn validity_window_controls_authorization_and_status() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let future_attester = Address::generate(&env);
    client.add_attester_with_info(
        &admin,
        &future_attester,
        &None,
        &Some(String::from_str(&env, "NG-LA")),
        &Some(1),
        &Some(2),
    );
    assert!(!client.is_attester(&future_attester));
    assert_eq!(
        client.get_attester_status(&future_attester).unwrap().status,
        AttesterStatusKind::NotYetValid
    );

    let active_attester = Address::generate(&env);
    client.add_attester_with_info(&admin, &active_attester, &None, &None, &Some(0), &Some(1));
    assert!(client.is_attester(&active_attester));
    assert_eq!(
        client.get_attester_status(&active_attester).unwrap().status,
        AttesterStatusKind::Active
    );

    let expired_attester = Address::generate(&env);
    client.add_attester_with_info(&admin, &expired_attester, &None, &None, &None, &Some(0));
    assert!(!client.is_attester(&expired_attester));
    assert_eq!(
        client
            .get_attester_status(&expired_attester)
            .unwrap()
            .status,
        AttesterStatusKind::Expired
    );
}

#[test]
fn invalid_validity_window_is_rejected() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    assert_eq!(
        client.try_add_attester_with_info(&admin, &attester, &None, &None, &Some(10), &Some(10),),
        Err(Ok(Error::InvalidValidityWindow))
    );
    assert_eq!(client.get_attester_info(&attester), None);
}

#[test]
fn regional_registrar_is_limited_to_its_region_and_quota() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let registrar = Address::generate(&env);
    let lagos = String::from_str(&env, "NG-LA");
    client.set_regional_registrar(&registrar, &lagos, &1);

    let first = Address::generate(&env);
    client.add_attester(&registrar, &first);
    assert!(client.is_attester(&first));
    assert_eq!(
        client.get_attester_info(&first).unwrap().region,
        Some(lagos.clone())
    );
    assert!(client.is_attester_for_region(&first, &lagos));
    assert!(!client.is_attester_for_region(&first, &String::from_str(&env, "NG-FC")));
    assert_eq!(client.get_regional_registrar_count(&registrar), 1);

    let second = Address::generate(&env);
    assert_eq!(
        client.try_add_attester(&registrar, &second),
        Err(Ok(Error::RegionalQuotaExceeded))
    );

    client.remove_attester(&admin, &first);
    assert_eq!(client.get_regional_registrar_count(&registrar), 0);
    client.add_attester(&registrar, &second);
    assert_eq!(client.get_regional_registrar_count(&registrar), 1);

    assert_eq!(
        client.try_set_regional_registrar(&registrar, &String::from_str(&env, "NG-FC"), &2),
        Err(Ok(Error::RegionalAttestersRemain))
    );
    assert_eq!(
        client.get_regional_registrar(&registrar).unwrap().region,
        lagos
    );

    client.remove_attester(&admin, &second);
    client.set_regional_registrar(&registrar, &String::from_str(&env, "NG-FC"), &2);
    assert_eq!(
        client.get_regional_registrar(&registrar).unwrap().region,
        String::from_str(&env, "NG-FC")
    );

    let third = Address::generate(&env);
    let fourth = Address::generate(&env);
    client.add_attesters(
        &registrar,
        &Vec::from_array(&env, [third.clone(), fourth.clone()]),
    );
    assert_eq!(client.get_regional_registrar_count(&registrar), 2);
    client.remove_attesters(&admin, &Vec::from_array(&env, [third, fourth]));
    assert_eq!(client.get_regional_registrar_count(&registrar), 0);

    client.revoke_regional_registrar(&registrar);
    assert_eq!(client.get_regional_registrar(&registrar), None);
    assert_eq!(
        client.try_add_attester(&registrar, &Address::generate(&env)),
        Err(Ok(Error::RoleNotGranted))
    );
}

#[test]
fn regional_registrar_cannot_assign_a_different_region() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let registrar = Address::generate(&env);
    client.set_regional_registrar(&registrar, &String::from_str(&env, "NG-LA"), &2);
    let attester = Address::generate(&env);

    assert_eq!(
        client.try_add_attester_with_info(
            &registrar,
            &attester,
            &None,
            &Some(String::from_str(&env, "NG-FC")),
            &None,
            &None,
        ),
        Err(Ok(Error::RegionMismatch))
    );
    assert_eq!(client.get_attester_info(&attester), None);
    assert_eq!(client.get_regional_registrar_count(&registrar), 0);

    client.add_attester(&registrar, &attester);
    assert_eq!(
        client.get_attester_info(&attester).unwrap().region,
        Some(String::from_str(&env, "NG-LA"))
    );
    assert_eq!(
        client.try_add_attesters(
            &registrar,
            &Vec::from_array(&env, [Address::generate(&env), Address::generate(&env)]),
        ),
        Err(Ok(Error::RegionalQuotaExceeded))
    );
    assert_eq!(client.get_regional_registrar_count(&registrar), 1);
}

#[test]
fn regional_registrar_cannot_reassign_an_existing_enrollment() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let registrar = Address::generate(&env);
    client.set_regional_registrar(&registrar, &String::from_str(&env, "NG-LA"), &1);

    assert_eq!(
        client.try_add_attester(&registrar, &attester),
        Err(Ok(Error::RegionMismatch))
    );
    assert_eq!(client.get_attester_info(&attester).unwrap().region, None);
    assert_eq!(client.get_regional_registrar_count(&registrar), 0);
}

#[test]
fn regional_registrar_can_suspend_only_its_region() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let registrar = Address::generate(&env);
    client.set_regional_registrar(&registrar, &String::from_str(&env, "NG-LA"), &2);
    let lagos_attester = Address::generate(&env);
    let abuja_attester = Address::generate(&env);
    client.add_attester(&registrar, &lagos_attester);
    client.add_attester_with_info(
        &admin,
        &abuja_attester,
        &None,
        &Some(String::from_str(&env, "NG-FC")),
        &None,
        &None,
    );

    client.suspend_attester(&registrar, &lagos_attester);
    assert!(!client.is_attester(&lagos_attester));
    assert_eq!(
        client.try_suspend_attester(&registrar, &abuja_attester),
        Err(Ok(Error::RegionMismatch))
    );
}

#[test]
fn regional_batch_removal_respects_storage_limit() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let registrar = Address::generate(&env);
    client.set_regional_registrar(&registrar, &String::from_str(&env, "NG-LA"), &9);
    let mut attesters = Vec::new(&env);
    for _ in 0..9 {
        attesters.push_back(Address::generate(&env));
    }
    client.add_attesters(&registrar, &attesters);

    assert_eq!(
        client.try_remove_attesters(&admin, &attesters),
        Err(Ok(Error::BatchTooLarge))
    );
    assert_eq!(client.get_regional_registrar_count(&registrar), 9);

    let mut first_eight = Vec::new(&env);
    for index in 0..8 {
        if let Some(attester) = attesters.get(index) {
            first_eight.push_back(attester);
        }
    }
    client.remove_attesters(&admin, &first_eight);
    assert_eq!(client.get_regional_registrar_count(&registrar), 1);

    if let Some(last_attester) = attesters.get(8) {
        client.remove_attester(&admin, &last_attester);
    }
    assert_eq!(client.get_regional_registrar_count(&registrar), 0);
}

#[test]
fn validity_schema_migration_preserves_legacy_attester_records() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    let license_hash = BytesN::from_array(&env, &[9u8; 32]);
    let region = String::from_str(&env, "NG-WE");
    env.as_contract(&client.address, || {
        env.storage().persistent().set(
            &DataKey::Attester(attester.clone()),
            &StoredAttesterInfo {
                license_hash: Some(license_hash.clone()),
                region: Some(region.clone()),
                suspended: false,
                removed: false,
                suspension_reason: None,
                suspended_since: None,
                trust_revoked_after: None,
            },
        );
        env.storage().instance().set(&DataKey::SchemaVersion, &3u32);
    });

    client.migrate();

    assert_eq!(client.get_schema_version(), 5);
    assert!(client.is_attester(&attester));
    assert_eq!(
        client.get_attester_info(&attester),
        Some(AttesterInfo {
            license_hash: Some(license_hash),
            region: Some(region),
            valid_from: None,
            valid_until: None,
            suspended: false,
            removed: false,
            suspension_reason: None,
            suspended_since: None,
            trust_revoked_after: None,
        })
    );
}

#[test]
fn admin_address_can_be_added_as_attester() {
    let (_env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    // The admin's own address IS permitted as an attester — no special-case rejection exists.
    client.add_attester(&admin, &admin);
    assert!(client.is_attester(&admin));
}

#[test]
fn contract_address_can_be_added_as_attester() {
    let (_env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    // The contract's own address IS permitted as an attester — no special-case rejection exists.
    client.add_attester(&admin, &client.address);
    assert!(client.is_attester(&client.address));
}

#[test]
fn second_propose_admin_call_overwrites_pending_proposal() {
    let (env, client, admin) = setup();
    let address1 = Address::generate(&env);
    let address2 = Address::generate(&env);

    env.mock_all_auths();
    initialize_for_tests(&client, &admin);

    client.propose_admin(&address1);
    client.propose_admin(&address2);

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &address1,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "accept_admin",
            args: ().into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_accept_admin();
    assert!(result.is_err());

    env.mock_auths(&[soroban_sdk::testutils::MockAuth {
        address: &address2,
        invoke: &soroban_sdk::testutils::MockAuthInvoke {
            contract: &client.address,
            fn_name: "accept_admin",
            args: ().into_val(&env),
            sub_invokes: &[],
        },
    }]);

    let result = client.try_accept_admin();
    assert_eq!(result, Ok(Ok(())));
}

#[test]
fn get_interface_reports_kind_versions_and_features() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let info = client.get_interface();
    assert_eq!(
        info.contract_kind,
        Symbol::new(&env, "lafiya_attester_registry")
    );
    assert_eq!(info.interface_version, INTERFACE_VERSION);
    assert_eq!(info.schema_version, client.get_schema_version());
    assert_eq!(info.event_version, EVENT_VERSION);
    assert_eq!(info.features.len(), FEATURES.len() as u32);
    assert!(info.features.contains(Symbol::new(&env, "suspension")));
}

#[test]
fn get_interface_advertises_identity_key_feature() {
    let (env, client, _admin) = setup();

    // The feature flag must be advertised so downstream contracts (e.g. the
    // incentive pool) can negotiate identity-key support and fall back to
    // per-address behavior against older registries.
    let info = client.get_interface();
    assert!(info.features.contains(Symbol::new(&env, "identity_key")));
}

#[test]
fn get_identity_key_is_derived_from_canonical_licence_hash() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    let license_hash = BytesN::from_array(&env, &[42u8; 32]);
    client.add_attester_with_info(
        &admin,
        &attester,
        &Some(license_hash.clone()),
        &Some(String::from_str(&env, "NG-LA")),
        &None,
        &None,
    );

    let identity_key = client.get_identity_key(&attester);
    assert_eq!(identity_key, identity_key_from_licence_hash(&env, &license_hash));

    // Deterministic: repeated lookups return the same key.
    assert_eq!(client.get_identity_key(&attester), identity_key);
}

#[test]
fn get_identity_key_is_stable_across_attester_rotation() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let old_attester = Address::generate(&env);
    let license_hash = BytesN::from_array(&env, &[7u8; 32]);
    let region = String::from_str(&env, "NG-LA");
    client.add_attester_with_info(
        &admin,
        &old_attester,
        &Some(license_hash.clone()),
        &Some(region.clone()),
        &None,
        &None,
    );
    trace_add_attester_with_info(
        &env,
        &client,
        &old_attester,
        &Some(license_hash),
        &Some(region),
        &None,
        &None,
    );
    let identity_key = client.get_identity_key(&old_attester);

    let new_attester = Address::generate(&env);
    client.rotate_attester(&admin, &old_attester, &new_attester);
    trace_rotate_attester(&env, &client, &old_attester, &new_attester);

    // The rotated address resolves to the same identity key, so cumulative
    // per-identity totals carry over across rotations.
    assert_eq!(client.get_identity_key(&new_attester), identity_key);
}

#[test]
fn get_identity_key_for_unknown_attester_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let unknown = Address::generate(&env);
    assert_eq!(
        client.try_get_identity_key(&unknown),
        Err(Ok(Error::AttesterNotFound))
    );
}

#[test]
fn get_interface_works_before_initialize() {
    let (_, client, _) = setup();
    assert_eq!(client.get_interface().interface_version, INTERFACE_VERSION);
}

#[test]
fn delegate_session_key_succeeds_and_emits_event() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);

    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let expires_at = env.ledger().timestamp() + 1_000;
    let scope = Symbol::new(&env, "attest");
    client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);

    let expected_event = SessionKeyDelegated {
        attester: attester.clone(),
        session_pk: session_pk.clone(),
        expires_at,
        scope: scope.clone(),
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    assert_eq!(
        env.events().all(),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );

    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Ok(())
    );
}

#[test]
fn delegate_session_key_for_non_allowlisted_attester_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let expires_at = env.ledger().timestamp() + 1_000;
    let scope = Symbol::new(&env, "attest");

    assert_eq!(
        client.try_delegate_session_key(&attester, &session_pk, &expires_at, &scope),
        Err(Ok(Error::AttesterNotFound))
    );
}

#[test]
fn delegate_session_key_for_suspended_attester_fails() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.suspend_attester(&admin, &attester);

    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let expires_at = env.ledger().timestamp() + 1_000;
    let scope = Symbol::new(&env, "attest");

    assert_eq!(
        client.try_delegate_session_key(&attester, &session_pk, &expires_at, &scope),
        Err(Ok(Error::AttesterSuspended))
    );
}

#[test]
fn is_session_valid_reports_expiry() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);

    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let expires_at = env.ledger().timestamp() + 10;
    let scope = Symbol::new(&env, "attest");
    client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);

    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Ok(())
    );

    env.ledger().set_timestamp(expires_at + 1);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionExpired))
    );
}

#[test]
fn is_session_valid_reports_scope_mismatch() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);

    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let expires_at = env.ledger().timestamp() + 1_000;
    client.delegate_session_key(
        &attester,
        &session_pk,
        &expires_at,
        &Symbol::new(&env, "attest"),
    );

    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &Symbol::new(&env, "revoke")),
        Err(Ok(Error::SessionScopeMismatch))
    );
}

#[test]
fn remove_attester_clears_session_keys() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let scope = Symbol::new(&env, "attest");
    client.delegate_session_key(
        &attester,
        &session_pk,
        &(env.ledger().timestamp() + 1_000),
        &scope,
    );

    client.remove_attester(&admin, &attester);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

#[test]
fn revoke_attester_clears_session_keys() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let scope = Symbol::new(&env, "attest");
    client.delegate_session_key(
        &attester,
        &session_pk,
        &(env.ledger().timestamp() + 1_000),
        &scope,
    );

    client.revoke_attester(&attester);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

#[test]
fn suspend_attester_clears_session_keys() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let scope = Symbol::new(&env, "attest");
    client.delegate_session_key(
        &attester,
        &session_pk,
        &(env.ledger().timestamp() + 1_000),
        &scope,
    );

    client.suspend_attester(&admin, &attester);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

#[test]
fn rotate_attester_clears_session_keys() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let scope = Symbol::new(&env, "attest");
    client.delegate_session_key(
        &attester,
        &session_pk,
        &(env.ledger().timestamp() + 1_000),
        &scope,
    );

    let new_attester = Address::generate(&env);
    client.rotate_attester(&admin, &attester, &new_attester);
    trace_rotate_attester(&env, &client, &attester, &new_attester);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

#[test]
fn suspend_attester_invalidates_all_sessions_with_constant_writes() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    let scope = Symbol::new(&env, "attest");
    let expires_at = env.ledger().timestamp() + 1_000;

    let mut sessions = Vec::new(&env);
    for i in 0..MAX_SESSIONS_PER_ATTESTER {
        let session_pk = BytesN::from_array(&env, &[i as u8; 32]);
        client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);
        sessions.push_back(session_pk);
    }

    // Suspension must invalidate every session without touching each one.
    client.suspend_attester(&admin, &attester);
    trace_suspend_attester(&env, &client, &attester);
    for session_pk in sessions.iter() {
        assert_eq!(
            client.is_session_valid(&attester, &session_pk, &scope),
            Err(Ok(Error::SessionNotFound))
        );
    }
}

#[test]
fn remove_attester_invalidates_all_sessions_with_constant_writes() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let scope = Symbol::new(&env, "attest");
    let expires_at = env.ledger().timestamp() + 1_000;

    let mut sessions = Vec::new(&env);
    for i in 0..MAX_SESSIONS_PER_ATTESTER {
        let session_pk = BytesN::from_array(&env, &[i as u8; 32]);
        client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);
        sessions.push_back(session_pk);
    }

    client.remove_attester(&admin, &attester);
    for session_pk in sessions.iter() {
        assert_eq!(
            client.is_session_valid(&attester, &session_pk, &scope),
            Err(Ok(Error::SessionNotFound))
        );
    }
}

#[test]
fn rotate_attester_invalidates_all_sessions_with_constant_writes() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let scope = Symbol::new(&env, "attest");
    let expires_at = env.ledger().timestamp() + 1_000;

    let mut sessions = Vec::new(&env);
    for i in 0..MAX_SESSIONS_PER_ATTESTER {
        let session_pk = BytesN::from_array(&env, &[i as u8; 32]);
        client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);
        sessions.push_back(session_pk);
    }

    let new_attester = Address::generate(&env);
    client.rotate_attester(&admin, &attester, &new_attester);
    trace_rotate_attester(&env, &client, &attester, &new_attester);
    for session_pk in sessions.iter() {
        assert_eq!(
            client.is_session_valid(&attester, &session_pk, &scope),
            Err(Ok(Error::SessionNotFound))
        );
    }
}

#[test]
fn delegate_session_key_beyond_cap_fails_with_typed_error() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let scope = Symbol::new(&env, "attest");
    let expires_at = env.ledger().timestamp() + 1_000;

    for i in 0..MAX_SESSIONS_PER_ATTESTER {
        let session_pk = BytesN::from_array(&env, &[i as u8; 32]);
        client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);
    }

    let overflow_pk = BytesN::from_array(&env, &[0xffu8; 32]);
    assert_eq!(
        client.try_delegate_session_key(&attester, &overflow_pk, &expires_at, &scope),
        Err(Ok(Error::SessionLimitReached))
    );
    assert_eq!(
        client.is_session_valid(&attester, &overflow_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

#[test]
fn revoke_all_sessions_invalidates_sessions_and_emits_event() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let scope = Symbol::new(&env, "attest");
    let expires_at = env.ledger().timestamp() + 1_000;

    let mut sessions = Vec::new(&env);
    for i in 0..3u8 {
        let session_pk = BytesN::from_array(&env, &[i; 32]);
        client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);
        sessions.push_back(session_pk);
    }

    let expected_event = SessionsRevoked {
        seq: last_seq(&env, &client.address) + 1,
        attester: attester.clone(),
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    client.revoke_all_sessions(&admin, &attester);
    assert_eq!(
        env.events().all(),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );

    for session_pk in sessions.iter() {
        assert_eq!(
            client.is_session_valid(&attester, &session_pk, &scope),
            Err(Ok(Error::SessionNotFound))
        );
    }

    // A fresh session issued after the mass revocation is valid again.
    let fresh_pk = BytesN::from_array(&env, &[9u8; 32]);
    client.delegate_session_key(&attester, &fresh_pk, &expires_at, &scope);
    assert_eq!(client.is_session_valid(&attester, &fresh_pk, &scope), Ok(()));
}

#[test]
fn revoke_session_key_is_idempotent() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let session_pk = BytesN::from_array(&env, &[7u8; 32]);
    let scope = Symbol::new(&env, "attest");
    client.delegate_session_key(
        &attester,
        &session_pk,
        &(env.ledger().timestamp() + 1_000),
        &scope,
    );

    client.revoke_session_key(&attester, &session_pk);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );

    // Revoking an already-revoked (or never-delegated) key is a no-op.
    client.revoke_session_key(&attester, &session_pk);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

// ---------------------------------------------------------------------------
// Bond accounting: reconcile view, balance-delta checks, slash destination and
// sweep authority.
// ---------------------------------------------------------------------------

/// Registers a plain SAC-like token for bond tests and returns its address.
fn setup_bond_token(env: &Env, admin: &Address) -> Address {
    let token_id = env.register(lafiya_test_utils::TestToken, ());
    let token = lafiya_test_utils::TestTokenClient::new(env, &token_id);
    token.initialize(admin, &7u32, &String::from_str(env, "Bond Token"), &String::from_str(env, "BND"));
    token_id
}

#[test]
fn bond_reconcile_reports_balanced_state_after_deposit() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);

    let report = client.bond_reconcile();
    assert_eq!(report.total_bonds, 1_000);
    assert_eq!(report.slashed_unswept, 0);
    assert_eq!(report.token_balance, 1_000);
    assert!(!report.drift_detected);
}

#[test]
fn bond_reconcile_detects_drift_when_tokens_are_removed_out_of_band() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &500);

    // Simulate an out-of-band transfer that breaks the invariant.
    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    token.transfer(&client.address, &Address::generate(&env), &100);

    let report = client.bond_reconcile();
    assert_eq!(report.total_bonds, 500);
    assert_eq!(report.token_balance, 400);
    assert!(report.drift_detected);
}

#[test]
fn bond_deposit_checks_token_balance_delta() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &250);

    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    assert_eq!(token.balance(&client.address), 250);
    assert_eq!(client.get_bond(&attester), 250);
}

#[test]
fn bond_withdraw_checks_token_balance_delta() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &400);
    client.unbond(&attester, &150);

    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    assert_eq!(token.balance(&client.address), 250);
    assert_eq!(token.balance(&attester), 150);
    assert_eq!(client.get_bond(&attester), 250);
}

#[test]
fn bond_slash_checks_token_balance_delta_and_tracks_unswept() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);

    client.slash(&admin, &attester, &300);

    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    // Slashed funds stay in the contract until swept.
    assert_eq!(token.balance(&client.address), 1_000);
    assert_eq!(client.get_bond(&attester), 700);

    let report = client.bond_reconcile();
    assert_eq!(report.total_bonds, 700);
    assert_eq!(report.slashed_unswept, 300);
    assert_eq!(report.token_balance, 1_000);
    assert!(!report.drift_detected);
}

#[test]
fn bond_slash_with_fee_charging_token_keeps_invariant() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    // Configure a 100 bps (1%) transfer fee on the token.
    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    token.set_transfer_fee_bps(&100);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);

    // Deposit delta must be measured net of the fee.
    let report = client.bond_reconcile();
    assert_eq!(report.total_bonds, 990);
    assert_eq!(report.token_balance, 990);
    assert!(!report.drift_detected);

    client.slash(&admin, &attester, &500);
    let report = client.bond_reconcile();
    assert_eq!(report.total_bonds, 490);
    assert_eq!(report.slashed_unswept, 500);
    assert_eq!(report.token_balance, 990);
    assert!(!report.drift_detected);
}

#[test]
fn slash_destination_treasury_receives_swept_funds() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let treasury = Address::generate(&env);
    client.set_slash_destination(&admin, &SlashDestination::Treasury(treasury.clone()));

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);
    client.slash(&admin, &attester, &400);

    client.sweep_slashed(&admin);

    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    assert_eq!(token.balance(&treasury), 400);
    assert_eq!(token.balance(&client.address), 600);
    assert_eq!(client.bond_reconcile().slashed_unswept, 0);
    assert!(!client.bond_reconcile().drift_detected);
}

#[test]
fn slash_destination_burn_removes_funds_from_circulation() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);
    client.set_slash_destination(&admin, &SlashDestination::Burn);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);
    client.slash(&admin, &attester, &250);

    client.sweep_slashed(&admin);

    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    assert_eq!(token.total_supply(), 750);
    assert_eq!(token.balance(&client.address), 750);
    assert_eq!(client.bond_reconcile().slashed_unswept, 0);
}

#[test]
fn sweep_slashed_requires_admin_authority() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);
    client.slash(&admin, &attester, &100);

    let stranger = Address::generate(&env);
    assert_eq!(
        client.try_sweep_slashed(&stranger),
        Err(Ok(Error::Unauthorized))
    );
    assert_eq!(client.bond_reconcile().slashed_unswept, 100);
}

#[test]
fn sweep_slashed_with_nothing_to_sweep_is_a_no_op() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    client.sweep_slashed(&admin);
    assert_eq!(client.bond_reconcile().slashed_unswept, 0);
}

#[test]
fn check_invariants_covers_bond_accounting() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);
    client.slash(&admin, &attester, &200);

    assert_eq!(client.check_invariants(), Ok(()));

    // Break the invariant out-of-band and confirm check_invariants reports it.
    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    token.transfer(&client.address, &Address::generate(&env), &50);
    assert_eq!(
        client.check_invariants(),
        Err(Ok(Error::InvariantViolation))
    );
}

// ---------------------------------------------------------------------------
// Probation: permissionless try_promote and versioned policy.
// ---------------------------------------------------------------------------

#[test]
fn try_promote_succeeds_when_criteria_are_met() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.set_probation(&admin, &attester, &true);
    trace_set_probation(&env, &client, &attester, true);

    // Record enough attestations to satisfy the default policy.
    for _ in 0..client.get_probation_policy().min_attestations {
        client.record_attestation(&attester);
    }

    // Anyone can call try_promote; no admin auth required.
    let caller = Address::generate(&env);
    client.try_promote(&caller, &attester);

    assert!(!client.is_on_probation(&attester));
    let expected_event = ProbationCompleted {
        attester: attester.clone(),
        policy_version: client.get_probation_policy().version,
        contract_kind: Symbol::new(&env, "attester_registry"),
        schema_version: EVENT_SCHEMA_VERSION,
    };
    assert_eq!(
        env.events().all(),
        std::vec![expected_event.to_xdr(&env, &client.address)],
    );
}

#[test]
fn try_promote_refuses_when_attestation_count_is_insufficient() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.set_probation(&admin, &attester, &true);
    trace_set_probation(&env, &client, &attester, true);

    let caller = Address::generate(&env);
    assert_eq!(
        client.try_promote(&caller, &attester),
        Err(Ok(Error::ProbationCriteriaNotMet))
    );
    assert!(client.is_on_probation(&attester));
}

#[test]
fn try_promote_refuses_when_an_upheld_dispute_exists() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.set_probation(&admin, &attester, &true);
    trace_set_probation(&env, &client, &attester, true);
    for _ in 0..client.get_probation_policy().min_attestations {
        client.record_attestation(&attester);
    }
    client.record_dispute_upheld(&attester);

    let caller = Address::generate(&env);
    assert_eq!(
        client.try_promote(&caller, &attester),
        Err(Ok(Error::ProbationCriteriaNotMet))
    );
    assert!(client.is_on_probation(&attester));
}

#[test]
fn try_promote_refuses_when_tenure_is_too_short() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.set_probation(&admin, &attester, &true);
    trace_set_probation(&env, &client, &attester, true);
    for _ in 0..client.get_probation_policy().min_attestations {
        client.record_attestation(&attester);
    }

    // Policy requires a minimum tenure; the ledger clock has not advanced.
    let policy = client.get_probation_policy();
    assert!(policy.min_tenure_secs > 0);
    let caller = Address::generate(&env);
    assert_eq!(
        client.try_promote(&caller, &attester),
        Err(Ok(Error::ProbationCriteriaNotMet))
    );

    env.ledger().set_timestamp(env.ledger().timestamp() + policy.min_tenure_secs);
    client.try_promote(&caller, &attester);
    assert!(!client.is_on_probation(&attester));
}

#[test]
fn admin_can_extend_probation_after_criteria_are_met() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    trace_add_attester(&env, &client, &attester);
    client.set_probation(&admin, &attester, &true);
    trace_set_probation(&env, &client, &attester, true);
    for _ in 0..client.get_probation_policy().min_attestations {
        client.record_attestation(&attester);
    }

    client.extend_probation(&admin, &attester, &1_000);

    let caller = Address::generate(&env);
    assert_eq!(
        client.try_promote(&caller, &attester),
        Err(Ok(Error::ProbationCriteriaNotMet))
    );
    assert!(client.is_on_probation(&attester));
}

#[test]
fn probation_policy_is_versioned_and_bumps_on_update() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let initial = client.get_probation_policy();
    let updated = ProbationPolicy {
        version: initial.version + 1,
        min_attestations: initial.min_attestations + 5,
        min_tenure_secs: initial.min_tenure_secs,
        max_upheld_disputes: initial.max_upheld_disputes,
        max_revocations: initial.max_revocations,
    };
    client.set_probation_policy(&admin, &updated);

    let stored = client.get_probation_policy();
    assert_eq!(stored.version, initial.version + 1);
    assert_eq!(stored.min_attestations, initial.min_attestations + 5);
}

#[test]
fn set_probation_policy_requires_admin() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let stranger = Address::generate(&env);
    let policy = client.get_probation_policy();
    assert_eq!(
        client.try_set_probation_policy(&stranger, &policy),
        Err(Ok(Error::Unauthorized))
    );
}

// ---------------------------------------------------------------------------
// Shared bounded validation for String / Bytes inputs.
// ---------------------------------------------------------------------------

#[test]
fn add_attester_with_info_rejects_oversized_region() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    // Region codes are bounded; a long string must be rejected with a typed error.
    let oversized = String::from_str(&env, "NG-LAGOS-ISLAND-DISTRICT-EXTRA-LONG-CODE");
    assert_eq!(
        client.try_add_attester_with_info(&admin, &attester, &None, &Some(oversized), &None, &None),
        Err(Ok(Error::InputTooLong))
    );
    assert_eq!(client.get_attester_info(&attester), None);
}

#[test]
fn add_attester_with_info_rejects_invalid_region_charset() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    // Lowercase and punctuation are outside the region-code charset.
    let invalid = String::from_str(&env, "ng_la!");
    assert_eq!(
        client.try_add_attester_with_info(&admin, &attester, &None, &Some(invalid), &None, &None),
        Err(Ok(Error::InvalidCharset))
    );
    assert_eq!(client.get_attester_info(&attester), None);
}

#[test]
fn suspend_attester_rejects_oversized_reason() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);

    let oversized = String::from_str(
        &env,
        "this suspension reason is far longer than the documented bound allows",
    );
    assert_eq!(
        client.try_suspend_attester_with_reason(&admin, &attester, &oversized),
        Err(Ok(Error::InputTooLong))
    );
    assert!(client.is_attester(&attester));
}

#[test]
fn set_regional_registrar_rejects_invalid_region_charset() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let registrar = Address::generate(&env);
    let invalid = String::from_str(&env, "NG LA");
    assert_eq!(
        client.try_set_regional_registrar(&registrar, &invalid, &1),
        Err(Ok(Error::InvalidCharset))
    );
    assert_eq!(client.get_regional_registrar(&registrar), None);
}

#[test]
fn update_attester_info_rejects_oversized_license_metadata() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);

    // Bytes metadata is bounded; an oversized blob must be rejected.
    let oversized = Bytes::from_array(&env, &[0u8; 1_024]);
    assert_eq!(
        client.try_update_attester_info(
            &admin,
            &attester,
            &None,
            &None,
            &Some(oversized),
            &None,
        ),
        Err(Ok(Error::InputTooLong))
    );
}

// ---------------------------------------------------------------------------
// Gap invariants (KI-9): each test below names the invariant ID it covers so
// `scripts/check_invariant_traceability.py` can verify traceability against
// `audit/invariants.md`.
// ---------------------------------------------------------------------------

/// INV-AR-01: the stored attester count always equals the number of live
/// (non-removed) attester records.
#[test]
fn inv_ar_01_attester_count_matches_live_records() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let a = Address::generate(&env);
    let b = Address::generate(&env);
    client.add_attester(&admin, &a);
    client.add_attester(&admin, &b);
    assert_eq!(client.get_attester_count(), 2);

    // Re-adding an existing attester must not double count.
    client.add_attester(&admin, &a);
    assert_eq!(client.get_attester_count(), 2);

    client.remove_attester(&admin, &a);
    assert_eq!(client.get_attester_count(), 1);

    // Removing an already-removed attester must not underflow the count.
    client.remove_attester(&admin, &a);
    assert_eq!(client.get_attester_count(), 1);

    client.revoke_attester(&b);
    assert_eq!(client.get_attester_count(), 0);
}

/// INV-AR-02: a suspended attester is never reported as an active attester,
/// and reinstatement restores active status.
#[test]
fn inv_ar_02_suspended_attester_is_never_active() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    assert!(client.is_attester(&attester));

    client.suspend_attester(&admin, &attester);
    assert!(!client.is_attester(&attester));
    assert!(!client.is_attester_for_region(&attester, &String::from_str(&env, "NG-LA")));
    assert_eq!(
        client.get_attester_status(&attester).unwrap().status,
        AttesterStatusKind::Suspended
    );

    client.reinstate_attester(&admin, &attester);
    assert!(client.is_attester(&attester));
    assert_eq!(
        client.get_attester_status(&attester).unwrap().status,
        AttesterStatusKind::Active
    );
}

/// INV-AR-03: a removed or revoked attester leaves no readable status and is
/// never reported as an attester.
#[test]
fn inv_ar_03_removed_attester_has_no_status() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let removed = Address::generate(&env);
    client.add_attester(&admin, &removed);
    client.remove_attester(&admin, &removed);
    assert!(!client.is_attester(&removed));
    assert_eq!(client.get_attester_status(&removed), None);
    assert_eq!(client.get_attester_info(&removed), None);

    let revoked = Address::generate(&env);
    client.add_attester(&admin, &revoked);
    client.revoke_attester(&revoked);
    assert!(!client.is_attester(&revoked));
    assert_eq!(client.get_attester_status(&revoked), None);
    assert_eq!(client.get_attester_info(&revoked), None);
}

/// INV-AR-04: the attester count never exceeds the configured maximum, and
/// lowering the cap never evicts existing attesters.
#[test]
fn inv_ar_04_attester_count_never_exceeds_cap() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    client.set_max_attesters(&2);

    client.add_attester(&admin, &Address::generate(&env));
    client.add_attester(&admin, &Address::generate(&env));
    assert_eq!(client.get_attester_count(), 2);
    assert_eq!(
        client.try_add_attester(&admin, &Address::generate(&env)),
        Err(Ok(Error::AllowlistFull))
    );
    assert_eq!(client.get_attester_count(), 2);

    // Lowering the cap below the current count must not evict anyone.
    client.set_max_attesters(&1);
    assert_eq!(client.get_attester_count(), 2);
    assert_eq!(
        client.try_add_attester(&admin, &Address::generate(&env)),
        Err(Ok(Error::AllowlistFull))
    );
}

/// INV-AR-05: a regional registrar's quota counter always equals the number of
/// live attesters it enrolled in its region.
#[test]
fn inv_ar_05_regional_registrar_count_tracks_enrollments() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let registrar = Address::generate(&env);
    client.set_regional_registrar(&registrar, &String::from_str(&env, "NG-LA"), &2);

    let first = Address::generate(&env);
    let second = Address::generate(&env);
    client.add_attester(&registrar, &first);
    assert_eq!(client.get_regional_registrar_count(&registrar), 1);
    client.add_attester(&registrar, &second);
    assert_eq!(client.get_regional_registrar_count(&registrar), 2);

    // Quota is enforced at the boundary.
    assert_eq!(
        client.try_add_attester(&registrar, &Address::generate(&env)),
        Err(Ok(Error::RegionalQuotaExceeded))
    );

    client.remove_attester(&admin, &first);
    assert_eq!(client.get_regional_registrar_count(&registrar), 1);
    client.remove_attester(&admin, &second);
    assert_eq!(client.get_regional_registrar_count(&registrar), 0);
}

/// INV-AR-06: session keys are only valid for an active attester, within their
/// expiry, and for the scope they were delegated with.
#[test]
fn inv_ar_06_session_keys_require_active_attester_and_matching_scope() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let session_pk = BytesN::from_array(&env, &[11u8; 32]);
    let scope = Symbol::new(&env, "attest");
    let expires_at = env.ledger().timestamp() + 100;
    client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);

    assert_eq!(client.is_session_valid(&attester, &session_pk, &scope), Ok(()));
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &Symbol::new(&env, "revoke")),
        Err(Ok(Error::SessionScopeMismatch))
    );

    // Expiry invalidates the session.
    env.ledger().set_timestamp(expires_at + 1);
    assert_eq!(
        client.is_session_valid(&attester, &session_pk, &scope),
        Err(Ok(Error::SessionExpired))
    );

    // Suspension invalidates every session regardless of expiry.
    env.ledger().set_timestamp(0);
    let fresh_pk = BytesN::from_array(&env, &[12u8; 32]);
    client.delegate_session_key(&attester, &fresh_pk, &expires_at, &scope);
    client.suspend_attester(&admin, &attester);
    assert_eq!(
        client.is_session_valid(&attester, &fresh_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

/// INV-AR-07: the number of session keys per attester never exceeds
/// `MAX_SESSIONS_PER_ATTESTER`.
#[test]
fn inv_ar_07_session_count_is_bounded() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let scope = Symbol::new(&env, "attest");
    let expires_at = env.ledger().timestamp() + 1_000;

    for i in 0..MAX_SESSIONS_PER_ATTESTER {
        let session_pk = BytesN::from_array(&env, &[i as u8; 32]);
        client.delegate_session_key(&attester, &session_pk, &expires_at, &scope);
    }

    let overflow_pk = BytesN::from_array(&env, &[0xeeu8; 32]);
    assert_eq!(
        client.try_delegate_session_key(&attester, &overflow_pk, &expires_at, &scope),
        Err(Ok(Error::SessionLimitReached))
    );
    assert_eq!(
        client.is_session_valid(&attester, &overflow_pk, &scope),
        Err(Ok(Error::SessionNotFound))
    );
}

/// INV-AR-08: the contract's token balance always covers outstanding bonds
/// plus unswept slashed funds.
#[test]
fn inv_ar_08_token_balance_covers_bonds_and_unswept_slashes() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &1_000);
    client.slash(&admin, &attester, &250);

    let report = client.bond_reconcile();
    assert_eq!(report.total_bonds, 750);
    assert_eq!(report.slashed_unswept, 250);
    assert_eq!(report.token_balance, 1_000);
    assert_eq!(
        report.token_balance,
        report.total_bonds + report.slashed_unswept
    );
    assert!(!report.drift_detected);
    assert_eq!(client.check_invariants(), Ok(()));
}

/// INV-AR-09: an attester's bond never exceeds the total bonded balance and
/// unbonding never returns more than was bonded.
#[test]
fn inv_ar_09_bond_balance_is_conserved() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &500);
    assert_eq!(client.get_bond(&attester), 500);

    client.unbond(&attester, &200);
    assert_eq!(client.get_bond(&attester), 300);
    assert_eq!(client.bond_reconcile().total_bonds, 300);

    // Unbonding more than the outstanding bond must not succeed.
    assert!(client.try_unbond(&attester, &1_000).is_err());
    assert_eq!(client.get_bond(&attester), 300);
    assert_eq!(client.bond_reconcile().total_bonds, 300);
}

/// INV-AR-10: the event sequence number is strictly monotonic across every
/// mutating entry point.
#[test]
fn inv_ar_10_event_sequence_is_monotonic() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    let first = last_seq(&env, &client.address);

    client.suspend_attester(&admin, &attester);
    let second = last_seq(&env, &client.address);
    assert!(second > first);

    client.reinstate_attester(&admin, &attester);
    let third = last_seq(&env, &client.address);
    assert!(third > second);

    client.remove_attester(&admin, &attester);
    let fourth = last_seq(&env, &client.address);
    assert!(fourth > third);
}

/// INV-AR-11: the admin address is only changed through the two-step
/// propose/accept handshake, and the pending proposal is cleared on accept.
#[test]
fn inv_ar_11_admin_transfer_requires_acceptance() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);

    let new_admin = Address::generate(&env);
    client.propose_admin(&new_admin);
    // Proposing alone must not change the admin.
    assert_eq!(client.get_admin(), admin);

    client.accept_admin();
    assert_eq!(client.get_admin(), new_admin);

    // The pending proposal is consumed; a second accept must fail.
    assert_eq!(client.try_accept_admin(), Err(Ok(Error::NoPendingTransfer)));
}

/// INV-AR-12: `check_invariants` succeeds on a healthy registry and reports a
/// violation once the accounting invariant is broken out-of-band.
#[test]
fn inv_ar_12_check_invariants_detects_drift() {
    let (env, client, admin) = setup();
    initialize_for_tests(&client, &admin);
    let token_id = setup_bond_token(&env, &admin);
    client.set_bond_token(&admin, &token_id);

    let attester = Address::generate(&env);
    client.add_attester(&admin, &attester);
    client.bond(&attester, &600);

    assert_eq!(client.check_invariants(), Ok(()));

    let token = lafiya_test_utils::TestTokenClient::new(&env, &token_id);
    token.transfer(&client.address, &Address::generate(&env), &100);
    assert_eq!(
        client.check_invariants(),
        Err(Ok(Error::InvariantViolation))
    );
}
