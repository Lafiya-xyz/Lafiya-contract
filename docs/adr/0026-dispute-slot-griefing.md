# ADR-0026: One open dispute per key and record

- **Status:** Proposed
- **Date:** 2026-12-23
- **Deciders:** Maintainers and relevant reviewers

> **Terminology:** shared terms (*attester*, *record commitment*, …) are defined
> canonically in the [glossary](../glossary.md).

## Context

A record can hold `MAX_DISPUTES_PER_RECORD` (5) disputes and reports `Disputed`
while any is open. This is the dispute flow as it stood before this decision:

- **Who may dispute.** Anyone who can sign the v2 dispute message with an ed25519
  key. The contract cannot tell whether that key belongs to the patient, because
  records carry no patient identity on chain.
- **What it costs.** One transaction fee plus rent for a few small entries.
- **How it is cleared.** An allowlisted attester or the admin calls `clear_dispute`.

It had two weaknesses. Uniqueness was enforced on the `signer` address, which the
caller chooses and never authorizes, so one key could fill all five slots by naming
five addresses. Clearing a dispute also never released its slot: five disputes over a
record's lifetime blocked every later one, and the record stayed `Disputed`.

## Decision

- The disputer is the ed25519 key that signs the message. A key may hold at most one
  open dispute per record. A second one returns `DisputeLimitReached`.
- `clear_dispute` releases the slot and the key's marker. The record stops reporting
  `Disputed` when its last open dispute is cleared.
- The per-record bound stays at 5, now counting open disputes only.
- No function, error or event changes. The two new storage keys are appended to `DataKey`.

## Alternatives considered

### Refundable token deposit, slashed on frivolous disputes

This prices Sybil attacks, but patients would need a funded account and the token to
contest their own record. It also needs a custody model and an adjudicator for
"frivolous". It can be added later on top of this decision.

### Role-gated disputing

This stops outsiders entirely, but it lets the parties who issue and clear
attestations decide who may contest them.

## Consequences

### Positive

- One key can no longer exhaust a record's slots, whatever addresses it names.
- Clearing works as a remedy: it restores the record and makes room for new disputes.

### Trade-offs and risks

- **Sybil keys remain possible.** Five distinct keys can still fill a record. Each
  slot needs its own key and transaction, and any attester or the admin can clear them.
- `signer` is still not authenticated. A griefer can open a dispute naming someone
  else's address, which makes that `signer` value unavailable for the record until it
  is cleared. The real patient can dispute under another address.
- Disputes opened before this change have no recorded key, so their key may open one
  more. Slots leaked by earlier `clear_dispute` calls cannot be recovered on chain. The
  dispute v2 spec states that no deployed network has recorded a dispute.

## Follow-up

- Reconsider a deposit if the watchdog shows multi-key slot exhaustion in practice.

## References

- Issue #820, threat T-153, [dispute signature v2](../specs/dispute-signature-v2.md)
- `contracts/attestation-registry/src/dispute_test.rs` (`sec_t153_*`)
