# Runbook: Emergency stop

Use this when an incident needs registry writes frozen: allowlist tampering, fraudulent
attestations, or a suspected admin or guardian key compromise. Background:
[ADR-0021](../adr/0021-coordinated-emergency-stop.md) and the
[pause policy matrix](../PAUSE-POLICY.md).

## What each pause does

| Registry | Who signs `pause` | Effect |
|---|---|---|
| `attester-registry` | Guardian | Freezes the allowlist and halts attestations |
| `attestation-registry` | Guardian | Halts attestations |
| `facility-registry` | Admin | Freezes enrolment, reactivation and new affiliations. Does **not** halt attestations |

`unpause` is signed by the admin on all three.

## Stop

1. Pause all three, attester registry first:

   ```bash
   export LAFIYA_FACILITY_REGISTRY_ID=C...
   ./scripts/admin.sh --network <network> --source <identity> emergency-stop <guardian-address>
   ```

   The script tries every registry even if one fails, then exits non-zero and names the
   ones still running.
2. If the guardian and the facility-registry admin sign with different identities, the
   facility pause fails in step 1. Run it separately:

   ```bash
   ./scripts/admin.sh --network <network> --source <admin-identity> facility pause
   ```

3. Confirm `is_paused` is `true` on each contract, and record the time in the incident log.

## While paused

These facility-registry calls stay available: `deactivate_facility`,
`disaffiliate_attester`, `propose_admin`, `accept_admin`, `cancel_admin_proposal`,
`upgrade`, `migrate` and every read.

- Compromised facility: `deactivate_facility` with reason `Fraud`. This also makes its past
  attestations [`FacilityUntrusted`](../specs/verification-model.md#22-facility-scope-issue-840).
- Hostile admin proposal: `cancel_admin_proposal`, then follow
  [admin key rotation](admin-key-rotation.md).
- Contract bug: follow [contract upgrade](contract-upgrade.md).

## Resume

Unpause in reverse order, `attester-registry` last, once the cause is fixed. For the
facility registry:

```bash
./scripts/admin.sh --network <network> --source <admin-identity> facility unpause
```
