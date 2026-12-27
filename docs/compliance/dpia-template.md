# DPIA template for deployers

This is a fillable Data Protection Impact Assessment template for an
organisation **deploying** Lafiya contracts (as the controller of its own
health programme). It is not legal advice, and filling it in is not a
substitute for review by qualified counsel or your jurisdiction's
data-protection authority (issue #934's proposed approach: "Have counsel
review it, then publish a DPIA template for deployers" — this is the
template; the counsel review is per-deployment and is each deployer's
responsibility, not something this repository can do on your behalf).

The repository-level analyses this template builds on are per-jurisdiction
and already done once, for everyone, in [`docs/compliance/`](.):
[NDPA (Nigeria)](ndpa-onchain-analysis.md),
[Ghana DPA 2012](ghana-dpa-2012-onchain-analysis.md),
[Kenya DPA 2019](kenya-dpa-2019-onchain-analysis.md),
[South Africa POPIA](south-africa-popia-onchain-analysis.md). **Do not
re-derive the data inventory, risk scoring, or erasure strategy below** —
reference the matching jurisdiction analysis's sections 3–6 instead. This
template is for what is specific to *your* deployment: who you are, your
lawful basis, your off-chain design, and your residual-risk decisions.

If you deploy into a jurisdiction with no analysis above yet, start by
copying the structure of the closest existing one (same contracts, same
on-chain data — only the legal basis, rights and regulator change) rather
than writing this template's sections 2–5 from scratch.

---

## 0. Deployment identification

| Field | Value |
| --- | --- |
| Controller (your organisation) | |
| Jurisdiction(s) of operation | |
| Applicable law(s) | e.g. NDPA 2023, or your own jurisdiction's act |
| Matching repository analysis | link to the file in `docs/compliance/` this deployment follows |
| Network (testnet / mainnet) | |
| Deployed contract addresses | attester-registry: … · attestation-registry: … · multisig-account: … |
| Date | |
| Reviewer (DPO / data-protection counsel) | _name, qualification, date of review_ |
| Status | Draft / Under counsel review / Approved |

## 1. Scope of this assessment

- On-chain scope: this template inherits the contract-layer data inventory
  from the linked repository analysis (section 3 there). State here only
  what differs for your deployment — e.g. a custom `record_hash` scheme, or
  additional on-chain fields you have NOT yet proposed upstream (if you
  have added any, stop and run the checklist in
  [CONTRIBUTING.md](../../CONTRIBUTING.md#on-chain-data-review-checklist)
  first; a deployment-specific on-chain field is still subject to the same
  linkability analysis).
- Off-chain scope: describe what your deployment adds that the contracts
  don't cover — the health records themselves, the salt-generation and
  storage scheme, your CHW identity/employment records, your consent flow,
  and whoever operates your indexer and `lafiya-web` instance.

## 2. Necessity and proportionality

- Why does this processing need to happen at all (what problem does
  on-chain attestation solve that your deployment could not solve
  off-chain)?
- Why this contract-layer design specifically, versus a less identifying
  alternative (e.g. could `region` be dropped for your cohort size — see
  recommendation R2 in the NDPA analysis)?
- Data minimisation: confirm you are not disclosing more in
  `disclosed_fields` / LRC-2 disclosures than a verifier actually needs for
  the record class in question.

## 3. Lawful basis (fill in per data subject group)

| Data subject | Lawful basis you rely on | Why it applies to your deployment |
| --- | --- | --- |
| Patient | | |
| CHW / attester | | |
| Admin / signer (if an individual, not an organisation) | | |

The repository analysis gives an *expected* basis per on-chain element
(its section 3 tables); confirm or override each row for your specific
programme and record your reasoning.

## 4. Risk scoring — deployment-specific deltas

Start from the risk table in your jurisdiction analysis (its section 5).
For each risk (K1–K7 in the NDPA analysis, renumbered per-jurisdiction as
applicable), record whether your deployment's residual risk differs from
the repository's assumed baseline, and why.

| Risk ID (from the linked analysis) | Baseline residual risk | Your residual risk | Why it differs (if at all) |
| --- | --- | --- | --- |
| | | | |

Common reasons it differs: your cohort size (small cohorts raise
re-identification risk — K2-equivalent), whether your off-chain salt
storage meets the "mandatory, ≥128-bit, per-record" assumption the erasure
strategy depends on (R4-equivalent), and whether your admin/signers are
organisations or named individuals (K-equivalent for admin rows).

## 5. Erasure (right to erasure / deletion requests)

Confirm, for your deployment specifically:

- [ ] Every `record_hash` your deployment creates includes a random salt of
      at least 128 bits, generated and stored **only off-chain**.
- [ ] You have a documented, tested runbook for destroying a patient's
      off-chain record and salt, then calling `revoke_attestation`, on an
      erasure request (see the repository analysis's erasure strategy
      table and, if one exists for your network, `docs/runbooks/`).
- [ ] `license_hash` values your deployment writes are salted (HMAC or
      equivalent), not a raw hash of a low-entropy licence number.
- [ ] You have told affected data subjects, in your own consent materials,
      that on-chain history (addresses, hashes, timestamps, events) is
      **permanent** even after their off-chain record is destroyed, and
      what "destroying the salt" means for anyone trying to re-identify
      them afterward.

If any box above is unchecked, that is itself a finding: record it under
"Outstanding gaps" (§7) rather than proceeding as if it were resolved.

## 6. Indexer and operational data

If you run your own `lafiya-indexer` instance (or consume someone else's),
confirm its retention configuration against the inventory in the linked
analysis's indexer section (NDPA analysis §7): set
`INDEXER_*_RETENTION_DAYS` values appropriate to your lawful basis and
erasure runbook, and confirm metrics/log labels follow the allowlist
(§7.11 of the NDPA analysis) — this is enforced by a test in
`crates/lafiya-indexer`, but only for the schema; your *retention values*
are a deployment choice this template exists to record.

| Table / log stream | Retention you have configured | Matches the linked analysis's assumption? |
| --- | --- | --- |
| `raw_events` | | |
| `attestations` | | |
| `revocations` | | |
| (others as applicable) | | |

## 7. Outstanding gaps and sign-off

| Gap | Owner | Target date | Status |
| --- | --- | --- | --- |
| | | | |

**Sign-off.** This DPIA was reviewed by: _______________________
(name, role, date). Approval does not transfer to a different jurisdiction,
a different contract version, or a materially different cohort size
without re-review.
