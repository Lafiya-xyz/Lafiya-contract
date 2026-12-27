--------------------------- MODULE MultisigUpgrade ---------------------------
(*
  Formal specification of the `multisig-account` upgrade timelock and
  renunciation state machine (contracts/multisig-account/src/lib.rs, ADR 0015).

  Models:
    - `clock`:           ledger sequence number
    - `configVersion`:   monotonic signer-policy version (bumped on signer rotation)
    - `pending`:         either "none" or a record [executeAfter, proposedVersion]
    - `renounced`:       permanent upgrade renunciation flag
    - `upgradedAfterRenounce`: violation witness (must always be FALSE)
    - `upgradedStaleConfig`:   violation witness (must always be FALSE)
*)
EXTENDS Naturals

CONSTANTS
    MaxClock,
    MaxConfigVersion,
    UpgradeDelay

VARIABLES
    clock,
    configVersion,
    pending,
    renounced,
    upgradedAfterRenounce,
    upgradedStaleConfig

vars == <<clock, configVersion, pending, renounced, upgradedAfterRenounce, upgradedStaleConfig>>

NoPending == [active |-> FALSE, executeAfter |-> 0, proposedVersion |-> 0]

Init ==
    /\ clock = 0
    /\ configVersion = 1
    /\ pending = NoPending
    /\ renounced = FALSE
    /\ upgradedAfterRenounce = FALSE
    /\ upgradedStaleConfig = FALSE

Tick ==
    /\ clock < MaxClock
    /\ clock' = clock + 1
    /\ UNCHANGED <<configVersion, pending, renounced, upgradedAfterRenounce, upgradedStaleConfig>>

RotateSigners ==
    /\ configVersion < MaxConfigVersion
    /\ configVersion' = configVersion + 1
    /\ UNCHANGED <<clock, pending, renounced, upgradedAfterRenounce, upgradedStaleConfig>>

AnnounceUpgrade ==
    /\ ~renounced
    /\ ~pending.active
    /\ pending' = [active |-> TRUE,
                   executeAfter |-> clock + UpgradeDelay,
                   proposedVersion |-> configVersion]
    /\ UNCHANGED <<clock, configVersion, renounced, upgradedAfterRenounce, upgradedStaleConfig>>

CancelUpgrade ==
    /\ pending.active
    /\ pending' = NoPending
    /\ UNCHANGED <<clock, configVersion, renounced, upgradedAfterRenounce, upgradedStaleConfig>>

RenounceUpgrade ==
    /\ ~renounced
    /\ renounced' = TRUE
    /\ pending' = NoPending
    /\ UNCHANGED <<clock, configVersion, upgradedAfterRenounce, upgradedStaleConfig>>

ExecuteUpgrade ==
    /\ ~renounced
    /\ pending.active
    /\ clock >= pending.executeAfter
    /\ pending.proposedVersion = configVersion
    /\ pending' = NoPending
    /\ upgradedAfterRenounce' = (upgradedAfterRenounce \/ renounced)
    /\ upgradedStaleConfig' = (upgradedStaleConfig \/ (pending.proposedVersion # configVersion))
    /\ UNCHANGED <<clock, configVersion, renounced>>

Next ==
    \/ Tick
    \/ RotateSigners
    \/ AnnounceUpgrade
    \/ CancelUpgrade
    \/ RenounceUpgrade
    \/ ExecuteUpgrade

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
RenouncedNeverUpgrades ==
    /\ ~upgradedAfterRenounce
    /\ (renounced => ~pending.active)

UpgradeMatchesConfigVersion ==
    ~upgradedStaleConfig

TypeOK ==
    /\ clock \in 0..MaxClock
    /\ configVersion \in 1..MaxConfigVersion
    /\ renounced \in BOOLEAN
    /\ pending.active \in BOOLEAN
    /\ upgradedAfterRenounce \in BOOLEAN
    /\ upgradedStaleConfig \in BOOLEAN
=============================================================================
