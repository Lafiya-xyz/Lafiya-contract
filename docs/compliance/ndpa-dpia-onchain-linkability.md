# NDPA 2023 DPIA: linkability of on-chain fields

> **Status:** Draft. Not legal advice. **Counsel / DPO review:** _pending; record
> the reviewer and date in the PR that merges this document._
> **Scope:** `attester-registry` and `attestation-registry` at the current
> `HEAD`, checked against their `DataKey` enums and `#[contractevent]` payloads.
> `facility-registry`, `incentive-pool` and `multisig-account` are not mapped here
> (see M12). Companion to [`ndpa-onchain-analysis.md`](ndpa-onchain-analysis.md),
> which holds the contract-level inventory, risk scores and R-recommendations.
> Where the two differ, this document is the newer source for linkability.

## 1. Question answered

NDPA s.65 treats data as personal when it relates to an identified or
identifiable person. Salted hashes can still be personal data if the hash can
be linked to a person. This document answers, field by field:

1. Can the on-chain value be attached to a natural person by someone holding
   only public chain data and the public inputs an attacker can enumerate?
   This is **linkable without salt**.
2. Once the off-chain salt and the off-chain record are destroyed, can it still be
   attached to a person? This is **linkable after salt destroyed**.

A field that is linkable in column 2 cannot be made unlinkable by erasure alone.
It needs a mitigation, which is tracked in section 5.

## 2. Legend

| Value | Meaning |
| --- | --- |
| **Yes** | The value is, or directly names, a person or a stable pseudonym for one. |
| **Maybe** | The value narrows a person down with auxiliary data, timing, or small cohorts. |
| **No** | Configuration, aggregate, or operational data with no person attached. |
| **Shredded** | Unlinkable once the salt is destroyed. This is only true when the salt is mandatory and at least 128 bits, which the code does not yet enforce (M1). |
| **Persists** | Stays linkable after shredding, because the field names a person directly or through a non-hash key. |

Erasure cannot delete ledger history. Every row's "after salt destroyed" column
describes what remains on the public ledger after erasure.

## 3. Field-by-field table

### 3.1 `attestation-registry`

Record-keyed rows depend on `record_hash`. Their linkability therefore follows
row A1 and is marked "Shredded if M1".

| # | On-chain element (storage or event) | What it holds | Personal data | Linkable without salt | Linkable after salt destroyed | Mitigation |
| --- | --- | --- | --- | --- | --- | --- |
| A1 | `Attestation(record_hash, seq)` → `{attester, timestamp, commitment_version}`; `AttestationRecorded` event | Commitment, CHW address, ledger time, commitment scheme version | **Yes** | **Yes**. For `commitment_version = 0` (legacy, unversioned) the contract accepts any value with no salt requirement. | **Shredded** only for version 1 with a mandatory salt. Persists for version 0. | M1 |
| A2 | Record-keyed entries that share `record_hash`: `AttestationSequence`, `AttestationCount`, `AttestationExpiry`, `AttestationWithdrawn`, `RecordRevoked`, `RevokedThroughSequence`, `RecordClass`, `CoAttesters`, `Disputed`, `DisputeCount`, `DisputeNonce` | Per-record bookkeeping | **Maybe** (Yes for `CoAttesters`, which lists CHW addresses) | **Yes** | **Shredded if M1** (`CoAttesters` persists, since it names CHWs) | M1, M3 |
| A3 | `PatientConsent(record_hash, patient, attester)` and `PatientConsentValidity`; `ConsentRevoked` event | One-time grant, patient address, selected CHW | **Yes** | **Yes**. The patient's Stellar address is public and is not salted. The pending grant is removed when consumed (`lib.rs` `PatientConsent` removal in the attest path), but `ConsentRevoked` and the transaction inputs remain public. | **Persists**: the patient address is in the event and the transaction history. | M2 |
| A4 | `ConsentTokenUsed(digest)` (temporary storage) | Single-use marker for a consent token | **Maybe** | **Maybe**. The digest is one-way, but a token could be guessed from a known patient flow. | Same as before shredding | Accepted: expires with the token (temporary storage) |
| A5 | `Disputed(record_hash, signer)`, `DisputeNonce(signer_key, nonce)`; `AttestationDisputed` event | Dispute overlay, disputing ed25519 signer key | **Maybe** | **Yes** for `signer`, which is a pseudonymous key tied to whoever disputes. | **Persists** for `signer`. The `record_hash` link shreds under M1. | M3 |
| A6 | `AttestationRevoked {record_hash, by}`; `AttestationTtlExtended {record_hash, by}` | Who revoked or extended a record | **Maybe** | **Yes**. `by` is a public address. | `by` persists. The record link shreds under M1. | M1, M4 |
| A7 | `PreviousRecordHash`, `NextRecordHash`; `RecordVersionLinked {previous_record_hash, record_hash}` | Links between versions of one record | **Yes**. These chain one patient's records together. | **Yes**. The chain is public. | **Shredded** per hash, but the chain structure persists and shows how many versions exist for one unknown subject. | M1, M4 |
| A8 | `AttestationCoverage(record_hash, attester)`; `AttestationCoverageRecorded {record_hash, attester, coverage_version, coverage_bitmap}`; `get_record_coverage` | Bitmap of which categories were verified: blood group, genotype, allergies, medications, conditions | **Yes** | **Yes** | **Persists** at category level. The bitmap is health-category information about a person, which conflicts with the wording in ADR-0001 ("no personal health facts"). | **M5 (decision required)** |
| A9 | `AttesterBatch(attester, root)`, `AttestationBatch(root)`, `BatchRevoked`, `BatchLeafRevoked(attester, root, segment)`; `AttestationBatchAnchored`, `AttestationBatchRevoked`, `AttestationBatchLeafRevoked` | Merkle root per CHW, leaf-revocation bitmaps, leaf index | **Maybe** (leaf count and revoked leaves show how many records one CHW verified, and when) | **Yes** for the attester, and **Maybe** for the record | **Shredded only if leaves are LRC-1 salted** (M1). Attester and count persist. | M1 |
| A10 | `StatusListRoot`, `StatusListSegment(index)` | Status-list commitments | **No** | **No** (aggregate) | No | Accepted |
| A11 | `expires_at` in `AttestationRecorded`; `PatientConsentValidity`; `AttestationExpiry(record_hash, seq)` | Patient-selected staleness time | **Maybe** (visit timing) | **Maybe** | **Maybe**. Timestamps persist after shredding. | Accepted; see R5 in `ndpa-onchain-analysis.md` |
| A12 | `RateWindow(attester)` (temporary); `RateLimitHit {attester, retry_after_ledger}` event (permanent); `RateLimitOverride(attester)` | CHW activity rate and throttling | **Yes** (activity pattern of a named CHW) | **Yes** | **Persists** (the event is permanent). The window and override are temporary or config. | M7 |
| A13 | `Admin`, `PendingAdmin`, `Role(role, account)`, `AttesterRegistry`; admin events (`AdminTransferProposed/Cancelled/Transferred`) | Operator addresses | **Maybe** | **Yes** for individual operators | **Persists** | R8 (organisational multisig) |
| A14 | `QuorumPolicy(symbol)`, `MaxAttestationAge`, `RateLimit`, `Paused`, `SchemaVersion`, `RecordClass` per record (see A2) | Configuration | **No** (`RecordClass` is per record: Maybe) | No | No | Accepted |

### 3.2 `attester-registry`

| # | On-chain element (storage or event) | What it holds | Personal data | Linkable without salt | Linkable after salt destroyed | Mitigation |
| --- | --- | --- | --- | --- | --- | --- |
| B1 | `Attester(address)` → `AttesterInfo` | Allowlist entry for a CHW address | **Yes** | **Yes** | **Persists** until the off-chain address↔identity mapping is destroyed; history stays | R2, R3 (see `ndpa-onchain-analysis.md`) |
| B2 | `AttesterInfo.license_hash` | Hash of the licence or credential document | **Yes** | **Yes**. Licence numbers are low-entropy and appear in public registers, so an unsalted hash can be reversed by enumeration. | **Shredded** only if the licence hash is salted with a secret that is destroyed | **M8 (= R3)** |
| B3 | `AttesterIdentity(address)`; `IdentityCanonical(license_hash)` | Stable identity key used across rotations. **In code, the identity is the `license_hash` itself** when one is present (`identity_key`), so it is the same unsalted hash as B2. | **Yes**. This is a persistent pseudonym for one CHW across all of its keys. | **Yes** | **Persists** if the licence hash is unsalted, and the link survives rotation | **M8** |
| B4 | `fallback_identity(address)` (used when no licence hash exists) | Hash of the CHW address | **Yes** | **Yes**. The address is public and the hash is deterministic. | **Persists** | M8 |
| B5 | `AttesterRotation(previous)`, `RotatedFrom(new)`; `AttesterRotated` event | Old-to-new key links | **Yes** | **Yes** | **Persists** | Accepted: continuity is needed. Linkability depends on M8. |
| B6 | `AttesterInfo.valid_from`, `valid_until`; `AttesterValidity(address)` | Authorization period of a named CHW | **Maybe** (**Yes** with B1) | **Yes** with B1 | **Persists** | Accepted: period is needed for verification |
| B7 | `AttesterInfo.region` (ISO 3166-2, for example `NG-LA`) | State-level region, stored per CHW | **Maybe** (**Yes** with B1) | **Maybe**. The field is documented as ISO 3166-2, which is state-level in Nigeria. The earlier analysis assumed LGA granularity. | **Persists** with B1 | **M9** (= R2): keep the value at state level and confirm that the registrar enforces this |
| B8 | `Suspended(address)`, `AttesterInfo.suspended`, `AttesterStatusChange(address, idx)`, `AttesterStatusChangeCount`; `AttesterSuspended`, `AttesterReinstated` | Disciplinary and employment state of a CHW | **Yes** | **Yes** | **Persists** (history is permanent) | R1 (no reason codes on-chain) |
| B9 | `ProbationPolicy`, `ProbationCounters(address)`; related events | Per-CHW probation counters | **Yes** (disciplinary-like state, same class as B8) | **Yes** | **Persists** | **M10**: add to the inventory in `ndpa-onchain-analysis.md` and treat as K4 |
| B10 | `RegionalRegistrar(address)`, `RegionalRegistrarCount(address)`, `RegionalAttester(address)` | Which registrar enrolled a CHW and in what region | **Maybe** (**Yes** with B1) | **Yes** with B1 | **Persists** | M9 |
| B11 | `SessionKey(bytes32)`, `AttesterSessions(address)` | Delegated, scoped, expiring session keys for a CHW | **Yes** (pseudonymous keys tied to a CHW) | **Yes** | Keys expire, but the events persist | **M11**: confirm expiry clears the entries and that no session event carries a patient identifier |
| B12 | `BondToken`, `BondTotal`, `BondSlashedUnswept` | Bond configuration and balances | **No** (aggregate) | No | No | Accepted |
| B13 | `Admin`, `PendingAdmin`, `Role(role, address)`, `Paused`, `MaxAttesters`, `AttesterCount`, `SchemaVersion` | Operators and configuration | **Maybe** (operators); **No** (configuration) | **Yes** for operators | **Persists** | R8 |
| B14 | Allowlist events: `AttesterAdded`, `AttesterRemoved`, `AttesterInfoUpdated`, `AttesterStatusChange`, `AttesterRotated`, `RegistrarQuotaConsumed` | Timestamped history of B1 to B9 | **Yes** | **Yes** | **Persists**, and events are permanent | As for the underlying rows |

## 4. Erasure: does crypto-shredding work?

Crypto-shredding removes the link from a record hash to a person when all of the
following hold:

1. Every record commitment is LRC-1 version 1, with a random salt of at least 128
   bits bound into the commitment, and the salt exists only off-chain.
2. The controller destroys the salt and the off-chain record, and calls
   `revoke_attestation`.
3. No other on-chain field names the person. Rows A3, A5, A6, A12 and B1 to B11
   fail this test today, which is why they carry their own mitigations.

Status against those conditions:

- **Condition 1 is not enforced.** The contract stores the commitment as an
  opaque `BytesN<32>` and accepts `commitment_version = 0` (legacy/unversioned)
  with no salt requirement. A version-0 record cannot be shredded, so an erasure
  request for it cannot be honoured on-chain. This is the blocking gap (M1). ADR-0008
  and ADR-0012 are still **Proposed**.
- **Condition 3 fails for the CHW side.** The address, identity key and history
  in section 3.2 are not hashes of the patient record and persist after shredding.
  Erasure of a CHW's on-chain linkage depends on M8 and M9.

## 5. Mitigations (tracked)

Every row in section 3 that is "Yes" under *Linkable without salt* has a mitigation
below. Issue numbers are placeholders until maintainers file them. Filing them is an
action for maintainers, not part of this document.

| ID | Mitigation | Rows | Tracking |
| --- | --- | --- | --- |
| M1 | Make an LRC-1 version-1 commitment with a random salt of at least 128 bits mandatory for new records. Reject version 0 for new writes, and add a migration plan for existing version-0 records. Apply the same rule to batch leaves. | A1, A2, A6, A7, A9 | Engineering issue to file. Overlaps R4 and ADR-0008. |
| M2 | Confirm that a `PatientConsent` grant is removed on consumption and on expiry, and add a test for both. Document that `ConsentRevoked` and transaction inputs are public. | A3 | Engineering issue to file (contract test plus doc). |
| M3 | Confirm that dispute events and storage carry no free text and no patient identifier beyond the signer key. Decide whether signer keys can be pseudonymous per dispute. | A2, A5 | Engineering issue to file. |
| M4 | Document the version chain (`RecordVersionLinked`) as an accepted, tracked risk with its shredding limits, or propose removing it. | A6, A7 | Decision issue to file. |
| M5 | **Decision required.** Decide whether the `FieldCoverage` bitmap may stay on-chain. ADR-0001 excludes personal health facts, and the bitmap says which health categories exist for a record. Options: remove it, or keep it and amend ADR-0001 with a counsel-reviewed justification. | A8 | Decision issue to file. Blocking for the DPIA sign-off. |
| M6 | Keep `expires_at` coarse (for example, rounded to a day) where the verification model allows it. | A11 | Accepted risk (proposed). |
| M7 | Replace the permanent per-attester `RateLimitHit` event with an aggregate counter, or drop `attester` from the event. | A12 | Engineering issue to file. |
| M8 | Salt the licence hash with a per-programme secret (HMAC) and derive `AttesterIdentity` from that salted value, not from the raw `license_hash`. Migration is needed because the identity equals the licence hash today. Replace `fallback_identity` with a keyed hash. Coordinate with `lafiya-web`. | B2, B3, B4, B5 | Engineering issue to file. Overlaps R3. |
| M9 | Keep `region` at state level, as ISO 3166-2 requires, and reject finer codes at registration. Confirm that the registrar enforces this. | B7, B10 | Engineering issue to file. Overlaps R2. |
| M10 | Add `ProbationPolicy` and `ProbationCounters` to the inventory in `ndpa-onchain-analysis.md` and classify them as K4 (see R1). | B9 | Doc issue to file. |
| M11 | Confirm that session-key expiry deletes `SessionKey` and `AttesterSessions` entries, and that session events carry no patient data. | B11 | Engineering issue to file. |
| M12 | Map `facility-registry` and `incentive-pool` in the same format as section 3. | Not yet mapped | Doc issue to file. |

## 6. Corrections to `ndpa-onchain-analysis.md`

- Section 3.4 said that supersession links "do not exist in the contracts". They do:
  `RecordVersionLinked` and `PreviousRecordHash`/`NextRecordHash` (row A7). Section 3.4
  is corrected in the same PR.
- Section 3.1 described region as narrowing a cohort to an LGA. The field is ISO
  3166-2 (row B7), so the risk should be stated at state level and M9 should be used
  to keep it there.
- Section 3.1 covers `license_hash` but not `AttesterIdentity`, which is the same
  value in code (row B3).
- Coverage bitmaps (row A8) and probation counters (row B9) are missing from the
  inventory.

## 7. Deployer DPIA template

Deployers (controllers) should adapt the following outline for their own DPIA. The
contract-layer rows above are inputs. Items marked *controller* are outside this
repository.

1. **Description of processing.** Controller, processor, programme, and geographic
   scope. *Controller.*
2. **Data flows.** For each step: what leaves the device, what is stored off-chain,
   and what is written on-chain. Use section 3 for the on-chain column.
3. **Lawful basis** for each data subject (CHW, patient, operator), per NDPA s.25.
   *Controller.*
4. **Erasure and rectification procedure.** Destroy the salt and record, call
   `revoke_attestation`, and record the request. Explain which section 3 rows persist
   and why that is acceptable. Deployers should not rely on erasure for rows that
   stay "Yes" after shredding.
5. **Access requests.** The answer lists the subject's hashes and addresses from the
   off-chain mapping, because the ledger is public.
6. **Risk register.** Use the rows in section 3 that are "Yes" under *Linkable without
   salt*, with the mitigation status from section 5.
7. **Sign-off.** Controller DPO, reviewer name and date, and the counsel review
   reference.
