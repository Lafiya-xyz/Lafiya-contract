# Multisig Account Idle-Archival Recovery Runbook (KI-4)

## Overview

`multisig-account` extends its instance storage TTL inside `__check_auth`, `upgrade`, and
policy mutations using `INSTANCE_LIFETIME_THRESHOLD` (518,400 ledgers ≈ 30 days) and
`INSTANCE_BUMP_AMOUNT` (1,555,200 ledgers ≈ 90 days).

- **Maximum idle window:** `MAX_IDLE_WINDOW_LEDGERS = INSTANCE_BUMP_AMOUNT` (1,555,200 ledgers,
  roughly 90 days at 5s/ledger).
- If the multisig is idle longer than this window without a keeper calling `touch()`, its
  instance storage is archived by Soroban state expiration.

## Proactive Prevention

1. **Watchdog rule (`multisig_ttl_low`):** Alerts when the multisig's remaining instance TTL
   drops below the configured threshold (recommended: 30 days / 518,400 ledgers).
2. **Keeper action (`touch`):** Any account can call the unauthenticated `touch()` method to
   extend the multisig's instance TTL without requiring signer signatures:

```bash
stellar contract invoke \
  --id "$MULTISIG_CONTRACT_ID" \
  --source keeper \
  --network mainnet \
  -- touch
```

## Recovery Procedure (Archived Multisig)

If the multisig has already been archived, registry admin actions will fail with a missing
ledger entry error until the multisig instance is restored.

### 1. Restore the archived multisig instance

```bash
stellar contract restore \
  --id "$MULTISIG_CONTRACT_ID" \
  --source operator \
  --network mainnet \
  --durability persistent
```

### 2. Immediately bump instance TTL

```bash
stellar contract invoke \
  --id "$MULTISIG_CONTRACT_ID" \
  --source operator \
  --network mainnet \
  -- touch
```

### 3. Verify signer configuration and perform an admin action

```bash
stellar contract invoke \
  --id "$MULTISIG_CONTRACT_ID" \
  --source operator \
  --network mainnet \
  -- get_config_version
```

Proceed with the intended registry admin transaction using the restored multisig.
