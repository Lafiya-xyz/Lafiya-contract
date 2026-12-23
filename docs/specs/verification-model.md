# Verification-result model

- **Status:** Normative
- **Model version:** 2.0.0
- **Truth table:** [`verification-model.json`](verification-model.json)
- **Reference implementation:** [`scripts/verification_model.py`](../../scripts/verification_model.py)

The key words **MUST**, **MUST NOT**, **SHOULD**, **SHOULD NOT**, and **MAY** in this
document are to be interpreted as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

This spec defines what "verified" means for a Lafiya card. The contract views, the
TypeScript SDK, the CLI, `lafiya-web`, `lafiya-verifier`, and third-party verifiers
**MUST** implement this model, so that two verifiers never disagree about the same card
given the same inputs. Terms in *italics* are defined in the [glossary](../glossary.md).

## 1. Inputs

A verifier evaluates a card from the following inputs:

| Input | Source | Notes |
|---|---|---|
| Card payload | QR code / deep link | Includes the *record commitment* and the network the card was issued on. |
| Disclosed fields | Card holder | Used to recompute the *record commitment* ([LRC-1](../glossary.md#lrc-1-lafiya-record-commitment-v1)). |
| Chain state | `attestation-registry`, `attester-registry` | *Attestations* and history, revocation tombstones, *attester* lifecycle (active, *suspended*, removed), and attester compromise windows. |
| Verifier policy | Verifier configuration | Maximum attestation age; required attester status. |
| Trust anchors | Release manifest / `config/networks.toml` | The registry contract IDs and network passphrase the verifier trusts. |
| Current time | Verifier clock (or bundle time when offline) | Used for age and compromise-window checks. |

The truth table encodes these as the normalized boolean/enum fields in
`default_input` of `verification-model.json`. Implementations **MUST** reduce their raw
inputs to those fields before choosing a verdict.

## 2. Verdicts

| Verdict | Definition |
|---|---|
| `WrongNetwork` | The card was issued for a network (passphrase or registry contract ID) other than the verifier's trust anchors. |
| `Indeterminate` | A read that the verdict depends on failed (RPC error, timeout, or partial read). The card is neither accepted nor rejected. |
| `NotFound` | The chain was read successfully and no *attestation* exists for the *record commitment*. |
| `Revoked` | The latest attestation for the commitment has been revoked, or the commitment is set in the status list (section 8). |
| `AttesterCompromised` | The attestation was made inside a compromise window declared for its attester. |
| `AttesterRemoved` | The attester has been removed from the *allowlist*. |
| `FacilityUntrusted` | The attesting facility was deactivated for fraud at or before the time of the attestation. |
| `Expired` | The attestation is older than the verifier's maximum-age policy. |
| `AttesterSuspended` | The attester is currently *suspended*. |
| `Superseded` | A newer attestation for the same record has replaced this one. |
| `Disputed` | A patient-signed *dispute* is active for the commitment (section 7). |
| `QuorumNotMet` | The record class requires N distinct attesters and fewer than N valid co-attestations exist (section 6). |
| `Verified` | None of the above hold. |

Only `Verified` is a positive result. Implementations **MUST NOT** add verdicts outside
this list; they **MAY** attach extra diagnostic detail alongside a verdict.

`Verified` **MUST** additionally report quorum satisfaction (section 6): the number of
distinct valid attesters, the policy threshold, and whether the policy is satisfied.
A `Verified` result whose quorum policy is not satisfied is not permitted; such a card
**MUST** be reported as `QuorumNotMet`.

An offline evaluation (from a signed bundle rather than a live read) **MUST** return the
same verdict as the online evaluation of the bundle's state, with the qualifier
`as_of_bundle`, and **MUST** show the bundle date to the user.

### 2.1 Annotations

Verifiers **MUST** display, and **MUST NOT** use to change the verdict, the following
annotations. They describe *who* attested and under what authority; every verdict-changing
condition is already covered by the attester status inputs above. The truth table lists them
in `annotations` and includes cases proving they leave the verdict unchanged.

| Annotation | Source | Display |
|---|---|---|
| `attester_tier` | `attester-registry.get_attester_tier` | `CHW`, `Nurse` or `Physician`. Unassigned attesters show `CHW`. |
| `attestation_class` | `attestation-registry.get_attestation_scope` | The class the attester attested under, if any. |
| `attester_on_probation` | `attester-registry.get_probation_state` | Show a "new attester" notice while `Probation` or `Flagged`. |
| `facility_id` | `attestation-registry.get_attestation_scope` | The facility named at attestation time, if any. |
| `facility_affiliated_at_attestation` | `facility-registry.was_affiliated_at` | Evaluated at the attestation timestamp, so later disaffiliation does not hide it. |
| `facility_active` | `facility-registry.is_facility_active` | Show a warning when a named facility is deactivated. |

Tier and class are enforced when the attestation is made (`attest_with_scope`), so a
later capability-matrix change does not invalidate existing attestations; verifiers show
the attester's *current* tier and never re-derive class eligibility.

## 3. Precedence

When several conditions hold, the verdict is the first match in this order. The
`precedence` list in `verification-model.json` is the machine-readable form of this
table: implementations are tested against it, so changing the order means changing it.

| # | Verdict | Condition (`reason`) | Why it ranks here |
|---|---|---|---|
| 1 | `WrongNetwork` | `network_mismatch` | Nothing else about the card can be trusted on the wrong network. |
| 2 | `Indeterminate` | `attestation_read_failed` | Without the attestation there is nothing to judge. |
| 3 | `NotFound` | `attestation_missing` | |
| 4 | `Revoked` | `revoked`, then `status_list_revoked` | An explicit negative decision wins over derived ones. It is reported even when the attester read failed. |
| 5 | `Indeterminate` | `status_list_unverified`, then `attester_status_read_failed` | Every verdict below depends on these reads. |
| 6 | `AttesterCompromised` | `compromise_window` | The attestation itself may be forged, which is worse than being stale. |
| 7 | `AttesterRemoved` | `attester_removed` | |
| 8 | `FacilityUntrusted` | `facility_untrusted` | Fraud at the facility taints the attestation permanently. |
| 9 | `Expired` | `age_exceeds_policy` | Stale data is a stronger reason to reject than a temporary suspension. |
| 10 | `AttesterSuspended` | `attester_suspended` | Suspension may be lifted, so it ranks below permanent conditions. |
| 11 | `Superseded` | `superseded` | The record was valid but a newer one exists. |
| 12 | `Disputed` | `disputed` | Otherwise valid, but the patient contests it. A superseding record resolves the dispute. |
| 13 | `QuorumNotMet` | `quorum_not_met` | Individually valid, but too few distinct attesters. |
| 14 | `Verified` | `none` | |

### 3.1 On-chain `get_verification_state`

The contract read reports the record's lifecycle only. Its table is `contract_state`
in the JSON model:

| # | State | Condition |
|---|---|---|
| 1 | `Revoked` | The record hash was revoked. |
| 2 | `NeverAttested` | No attestation exists. |
| 3 | `Withdrawn` | Attestations exist, but none is active. |
| 4 | `Disputed` | At least one dispute is open. |
| 5 | `Verified` | None of the above. |

Expiry, maximum age, quorum, attester suspension, batch-leaf revocation and facility
affiliation never change this state. A record that is both disputed and expired is
therefore `Disputed` on chain, while a verifier applying section 3 reports `Expired`.

### 3.2 Exhaustive vectors

`scripts/gen_verification_vectors.py` evaluates both tables on every combination of
inputs and writes
[`vectors/verification-vectors.json`](vectors/verification-vectors.json). The Rust
crate, the contract tests and the TypeScript SDK (`evaluateModel` and `verdictOf`)
assert against that file, and CI fails if it does not match the JSON model.

## 4. Degraded modes

- **RPC failure:** if the attestation cannot be read, the verifier **MUST** return
  `Indeterminate` (unless `WrongNetwork` already applies).
- **Partial read failure:** a verifier **MUST NOT** return `Verified`, or any verdict
  ranked below position 5, when the attester status could not be read. It **MAY** still
  return `Revoked` or `NotFound`, which do not depend on attester state.
- **Offline mode:** see section 2. An offline verifier **MUST NOT** claim a live check.
- Implementations **MUST NOT** retry into a different network or registry to obtain a
  positive result.

## 6. Quorum policy

A record class **MAY** declare a *quorum policy*: a minimum number `N` of **distinct**
attesters whose valid attestations for the same *record commitment* are required before
the record is reported as `Verified`. High-assurance classes (for example genotype)
**SHOULD** set `N >= 2`. The policy is stored per record class in `attestation-registry`
and is public.

Rules:

- **Distinct-attester rule.** Co-attestations are aggregated by attester identity. A
  second attestation from an attester that already attested the commitment **MUST NOT**
  increase the count; the contract **MUST** treat it as a no-op (it **MAY** return an
  error instead, but **MUST NOT** count it twice).
- **Validity of a co-attestation.** A co-attestation counts toward quorum only if, on
  its own, it would not yield any verdict ranked above `QuorumNotMet` in section 3
  (i.e. it is not revoked, compromised, removed, expired, suspended, or superseded).
- **Monotonicity under revocation.** Revoking any single co-attestation **MUST NOT**
  increase the distinct-attester count. The count is non-increasing as attestations are
  revoked; a verifier **MUST** re-evaluate quorum after applying revocations.
- **Supersession.** Supersession applies per record, not per attester: when a newer
  attestation supersedes the record, the quorum is evaluated over the attesters of the
  current (non-superseded) attestation set only.
- **Privacy.** The verification view **MUST** return only the count, the threshold, and
  the satisfaction boolean. It **MUST NOT** reveal which attesters contributed beyond
  what is already public on chain.

## 7. Disputed overlay

A patient (the holder of the card) **MAY** flag an attestation as disputed by submitting
a signature over the *record commitment* using the patient signature scheme defined in
the QR spec. The dispute is stored as a `Disputed` overlay keyed by (record hash, signer)
and **MUST NOT** delete or mutate the underlying attestation.

- **Domain separation.** The signed message **MUST** be domain-separated from all other
  patient signatures (e.g. a distinct prefix/tag and the registry contract ID and network
  passphrase), so a dispute signature cannot be replayed as any other authorization and
  vice versa. Dispute signatures **MUST** be replay-safe: a replayed submission is a
  no-op.
- **Clearing.** Only an attester or an admin **MAY** clear a dispute. The patient cannot
  clear or delete it.
- **Anti-abuse.** The number of active disputes per signer and per commitment **MUST** be
  bounded; submissions beyond the bound are rejected.
- **Responder guidance.** When a verifier returns `Disputed`, it **MUST** surface the
  state to the user and **SHOULD** advise re-checking the disclosed fields with the
  issuing facility; it **MUST NOT** present the card as verified.
- **Privacy note.** A dispute is a linkability signal: it ties a patient key to a
  commitment on chain. This trade-off is documented in the privacy review.

## 8. Status-list revocation checks

For offline and bandwidth-constrained verifiers, revocation **MAY** be checked against a
*status list* (a bitstring) instead of per-record lookups. The status list follows W3C
Bitstring Status List semantics where practical.

- **Index allocation.** Each commitment is assigned a status-list index that does not
  reveal record identity (indices are allocated without deriving them from the record
  hash in a reversible way).
- **Versioned segments.** The contract stores segments with versioned commitments; a
  verifier validates inclusion against a signed root.
- **Interplay with verdicts.** A set bit for a commitment's index yields `Revoked` at the
  same precedence as a per-record revocation (position 4 in section 3). A status list
  that cannot be validated (bad signature, stale root) yields `Indeterminate`.
- **Supersession.** Status-list bits track revocation only; supersession is still
  determined from the attestation set.

## 5. Truth table

`verification-model.json` lists `default_input` and a set of `cases`. Each case overrides
some inputs and gives the required `verdict` (and `qualifier`, when present). Every
implementation **MUST** run the whole table in CI and fail on any mismatch.

| Implementation | Runs the table in CI |
|---|---|
| Reference (`scripts/verification_model.py`) | Yes (`ci.yml`, `docs-checks` job) |
| TypeScript SDK | Yes (`packages/verifier-sdk/test/model.test.ts`) |
| `attestation-registry` `verify()` view | Pending (view not yet implemented) |
| Rust (`crates/lafiya-verification-model`) | Yes (`cargo test`) |

The truth table **MUST** include cases for quorum satisfaction and non-satisfaction, the
distinct-attester no-op rule, monotonicity of the count under revocation, the `Disputed`
state and its precedence, and status-list-based `Revoked`/`Indeterminate` results.

## 9. Versioning

`model_version` in the truth table follows semantic versioning:

- **Major:** a verdict is added, removed, or renamed, or the precedence changes.
  Consumers **MUST** be updated before relying on the new version.
- **Minor:** new inputs or cases that do not change the verdict of any existing case.
- **Patch:** wording and clarifications only.

Implementations **SHOULD** report the model version they implement.

## 7. `lafiya-cli verify-card`

`lafiya-cli verify-card <payload|image>` is the human-facing entry point to this model.
It **MUST** produce the same verdict as any other implementation for the same inputs
(section 5) and **MUST** be covered by the conformance vectors in CI.

### 7.1 Inputs

- A raw QR payload string, or a path to a PNG/JPEG image containing the QR code
  (decoded with `rqrr`). The payload is decoded with `lafiya-qr`.
- Disclosed fields, when supplied, are used to recompute the *record commitment*
  ([LRC-1](../glossary.md#lrc-1-lafiya-record-commitment-v1)); otherwise only the
  commitment from the payload is used.

### 7.2 Modes

| Mode | Chain state source | Notes |
|---|---|---|
| Online (default) | RPC reads of `attestation-registry` and `attester-registry` | Quorum reads **MAY** be enabled with `--quorum`. |
| Offline | A signed snapshot file (`--snapshot <file>`) | No network access; the verifier **MUST NOT** claim a live check. |

An offline evaluation **MUST** return the same verdict as the online evaluation of the
snapshot's state, with the qualifier `as_of_bundle` (section 2), and **MUST** report the
snapshot's staleness: the snapshot date and its age relative to the verifier clock. A
snapshot whose signature cannot be validated, or whose age exceeds the configured
maximum, **MUST** yield `Indeterminate`.

### 7.3 Output

By default the command prints a human-readable verdict, the precedence reason that
matched (section 3), the quorum summary for `Verified` (section 6), any annotations
(section 2.1), and, in offline mode, the snapshot date and staleness.

With `--json` it prints a single object with this stable, versioned schema:

```json
{
  "schema_version": "1",
  "model_version": "2.0.0",
  "verdict": "Verified",
  "reason": "verified",
  "qualifier": "as_of_bundle",
  "quorum": { "distinct_attesters": 2, "threshold": 2, "satisfied": true },
  "annotations": { "attester_tier": "Nurse", "attestation_class": null },
  "snapshot": { "as_of": "2025-01-01T00:00:00Z", "age_seconds": 3600, "stale": false },
  "warnings": []
}
```

- `schema_version` is bumped on any breaking change to this object; consumers **MUST**
  check it. `model_version` reports the model version implemented (section 6).
- `verdict`, `reason`, and `qualifier` use the same names as the truth table.
- `snapshot` is `null` in online mode.

### 7.4 Privacy

The command **MUST NOT** print patient data. It prints commitments only. If the payload
unexpectedly contains plaintext fields, the command **MUST** warn (via `warnings`) and
**MUST NOT** echo the plaintext.

## 8. Differential testing
=======

The truth table pins chosen cases; it cannot show that two implementations agree
everywhere else. `scripts/differential_verification.py` runs the reference, the
Rust crate (`lafiya-verification-model`, JSON lines on stdin/stdout), and the
TypeScript SDK (`packages/verifier-sdk/scripts/model-eval.mjs`) over generated
scenarios and compares verdict, `reason` (the precedence rule that matched), and
qualifier:

- **Generator.** Input domains come from this model: booleans take both values,
  enum inputs take every value appearing in `default_input` or any case. Every
  case, the whole input space (while it has at most 262,144 points), and 500
  seeded random samples per seed are evaluated.
- **On every PR** (`ci.yml`, `differential` job) with the fixed seeds `1..5`;
  **nightly** (`differential-nightly.yml`) with a fresh random seed printed in
  the log and job summary.
- **Failure.** Any discrepancy fails the job and prints a minimal reproducing
  scenario: the inputs are greedily reset to `default_input` while the
  implementations still disagree, leaving only the overrides that matter, in
  the shape of a `cases[].input` entry.
- **Coverage.** The number of scenarios per verdict and per reason is printed
  (and written to the GitHub job summary); a verdict that is never reached fails
  the run.

### Expiry composition (on-chain)

The contract input to `age_exceeds_policy` is the attestation's stored
effective expiry: `effective_expires_at = min(patient_expiry, attested_at +
max_age_at_attest_time)`, snapshotted when the attestation is recorded.
`consent_attestation` rejects a patient expiry greater than `now + max_age`.
Later `set_max_attestation_age` changes are prospective: they never expire or
revive existing attestations, so the same state at the same time always yields
the same verdict. Each change emits `MaxAttestationAgeChanged { old, new }`,
which the watchdog alerts on (`max_attestation_age_changed`, high). A
retroactive tightening, if ever needed, must be an explicit, event-emitting
operation. Attestations recorded before snapshotting (no stored expiry) fall
back to the current max age.

### Extending the model

When adding an input, an enum value, or a verdict:

1. Update `verification-model.json` (`default_input`, `domains`, `verdicts`,
   `precedence`, then run `scripts/gen_verification_vectors.py`; and at least
   one case exercising each new value, which is also what puts a new enum
   value into the generator's domain) and bump `model_version` (section 6).
2. The reference interprets `precedence` directly. Mirror the change in
   `crates/lafiya-verification-model/src/lib.rs` (`Input`, `Verdict`,
   `Reason`, `evaluate`) and `packages/verifier-sdk/src/model.ts`
   (`ModelInput`, `MODEL_VERDICTS`, `ModelReason`, `evaluateModel`), and the
   `MODEL_VERSION` constants. The Rust `Input` rejects unknown fields, so a
   forgotten input fails loudly. Update the `verify-card` JSON schema
   (section 7.3) if the output shape changes.
3. Run `python3 scripts/verification_model.py`, `cargo test -p
   lafiya-verification-model`, `pnpm test` in `packages/verifier-sdk`, then
   `pnpm build` there and `python3 scripts/differential_verification.py`.
4. If the input space grows past `--max-exhaustive`, the run falls back to
   seeded sampling; raise `--samples` in CI so every verdict stays covered.

## 9. On-chain conformance

`contracts/attestation-registry/src/conformance_test.rs` builds every scenario
of a bounded corpus in the Soroban test environment against the real
attester-registry and compares the contract's reads with
`lafiya-verification-model`. The corpus is every combination of record
lifecycle (never attested, active, withdrawn, revoked) x attester status
(active, suspended, removed) x disputed x expired (48 scenarios); withdrawn and
revoked, and suspended and removed, are mutually exclusive on-chain. Inputs the
contract cannot express (network, read failures, compromise window,
superseded, offline, quorum, status list) stay at `default_input`. It runs with
the Rust test suite in CI on changes to `contracts/**`, `crates/**` or
`docs/specs/verification-model.json`. The TypeScript SDK and the Rust crate are
checked against each other over the full input space by section 7.

Checked agreement:

- `NotFound` iff `get_verification_state` is `NeverAttested` or `Withdrawn`.
- `Revoked` iff `get_verification_state` is `Revoked`.
- `is_verified` is `true` iff the model verdict is `Verified`.

Intentional divergences:

- **D1 — dispute overlay.** `get_verification_state` reports `Disputed`, while
  `is_verified` ignores disputes. The test asserts `Disputed` iff the scenario
  is disputed, and agreement of `is_verified` with the dispute-free verdict.
- **D2 — expiry and attester status.** `get_verification_state` reports
  lifecycle only and returns `Verified`/`Disputed` for an attested,
  unrevoked record even when the model verdict is `Expired`,
  `AttesterSuspended` or `AttesterRemoved`. Verifiers combine it with the stored
  expiry and attester-registry status (as `is_verified` does).
