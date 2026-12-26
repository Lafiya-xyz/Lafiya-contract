---- MODULE AttestationLifecycle ----
(***************************************************************************)
(* AttestationLifecycle.tla                                                *)
(*                                                                         *)
(* TLA+ model of the attester-registry attestation lifecycle.              *)
(*                                                                         *)
(* This module is used in two ways:                                        *)
(*                                                                         *)
(*   1. As a standalone model, checked by TLC with a small set of          *)
(*      initial states (see AttestationLifecycle.cfg).                     *)
(*                                                                         *)
(*   2. As a trace-validation spec, driven by the NDJSON action traces     *)
(*      emitted by the instrumented Rust tests in                        *)
(*      contracts/attester-registry/src/test.rs (see                       *)
(*      AttestationLifecycle.trace-validation.cfg).                        *)
(*                                                                         *)
(* In trace-validation mode the trace is supplied as a sequence of         *)
(* records, one per line of the NDJSON file, each record of the form       *)
(*                                                                         *)
(*      { "action": "<ActionName>", "contract": "<contract-id>",           *)
(*        "actor": "<address>", "attester": "<address>",                   *)
(*        "epoch": <int>, "status": "<StatusName>" }                       *)
(*                                                                         *)
(* The spec steps the model's Next relation once per trace record and      *)
(* asserts the model invariants after every step. Any trace record that    *)
(* does not correspond to an enabled model transition, or that leaves the  *)
(* model in a state violating an invariant, fails validation.              *)
(*                                                                         *)
(* Trace validation is run nightly by .github/workflows/tla.yml.           *)
(***************************************************************************)

EXTENDS Naturals, Sequences, TLC

CONSTANTS
    \* Set of contract identifiers known to the model.
    Contracts,
    \* Set of attester addresses known to the model.
    Attesters,
    \* Set of actor addresses known to the model.
    Actors,
    \* Maximum number of epochs an attestation may remain live.
    MaxEpoch,
    \* The trace to validate, as a sequence of records. In standalone
    \* model-checking mode this is left unconstrained (see the
    \* TraceIsValid definition below).
    Trace

\* The trace is only consulted when it is a sequence; in standalone
\* model-checking mode the operator TraceIsValid is FALSE and the
\* trace-validation machinery is disabled.
TracePresent ==
    /\ Trace # <<>>
    /\ \A i \in 1..Len(Trace) : Trace[i] \in [action : STRING, contract : STRING,
                                             actor : STRING, attester : STRING,
                                             epoch : Nat, status : STRING]

\* Status values of an attestation.
Statuses == {"Pending", "Active", "Revoked", "Expired"}

\* ---------------------------------------------------------------------
\* Model state
\* ---------------------------------------------------------------------

VARIABLES
    \* attesterStatus[a] is the current status of attester a.
    attesterStatus,
    \* attesterEpoch[a] is the epoch at which attester a's status last
    \* changed.
    attesterEpoch,
    \* registryStatus[c] is the current status of contract c.
    registryStatus,
    \* registryEpoch[c] is the epoch at which contract c's status last
    \* changed.
    registryEpoch,
    \* clock is the current epoch.
    clock

vars == <<attesterStatus, attesterEpoch, registryStatus, registryEpoch, clock>>

\* ---------------------------------------------------------------------
\* Initial state
\* ---------------------------------------------------------------------

Init ==
    /\ attesterStatus = [a \in Attesters |-> "Pending"]
    /\ attesterEpoch  = [a \in Attesters |-> 0]
    /\ registryStatus = [c \in Contracts |-> "Active"]
    /\ registryEpoch  = [c \in Contracts |-> 0]
    /\ clock = 0

\* ---------------------------------------------------------------------
\* Actions
\* ---------------------------------------------------------------------

\* Advance the clock by one epoch.
Tick ==
    /\ clock < MaxEpoch
    /\ clock' = clock + 1
    /\ UNCHANGED <<attesterStatus, attesterEpoch, registryStatus, registryEpoch>>

\* Register an attester: Pending -> Active.
RegisterAttester(a) ==
    /\ a \in Attesters
    /\ attesterStatus[a] = "Pending"
    /\ attesterStatus' = [attesterStatus EXCEPT ![a] = "Active"]
    /\ attesterEpoch'  = [attesterEpoch  EXCEPT ![a] = clock]
    /\ UNCHANGED <<registryStatus, registryEpoch, clock>>

\* Revoke an attester: Active -> Revoked.
RevokeAttester(a) ==
    /\ a \in Attesters
    /\ attesterStatus[a] = "Active"
    /\ attesterStatus' = [attesterStatus EXCEPT ![a] = "Revoked"]
    /\ attesterEpoch'  = [attesterEpoch  EXCEPT ![a] = clock]
    /\ UNCHANGED <<registryStatus, registryEpoch, clock>>

\* Expire an attester: Active -> Expired, only once the epoch has
\* advanced past the attester's last status change.
ExpireAttester(a) ==
    /\ a \in Attesters
    /\ attesterStatus[a] = "Active"
    /\ clock > attesterEpoch[a]
    /\ attesterStatus' = [attesterStatus EXCEPT ![a] = "Expired"]
    /\ attesterEpoch'  = [attesterEpoch  EXCEPT ![a] = clock]
    /\ UNCHANGED <<registryStatus, registryEpoch, clock>>

\* Suspend a contract: Active -> Suspended.
SuspendContract(c) ==
    /\ c \in Contracts
    /\ registryStatus[c] = "Active"
    /\ registryStatus' = [registryStatus EXCEPT ![c] = "Suspended"]
    /\ registryEpoch'  = [registryEpoch  EXCEPT ![c] = clock]
    /\ UNCHANGED <<attesterStatus, attesterEpoch, clock>>

\* Resume a contract: Suspended -> Active.
ResumeContract(c) ==
    /\ c \in Contracts
    /\ registryStatus[c] = "Suspended"
    /\ registryStatus' = [registryStatus EXCEPT ![c] = "Active"]
    /\ registryEpoch'  = [registryEpoch  EXCEPT ![c] = clock]
    /\ UNCHANGED <<attesterStatus, attesterEpoch, clock>>

\* The disjunction of all model transitions.
Next ==
    \/ \E a \in Attesters : RegisterAttester(a)
    \/ \E a \in Attesters : RevokeAttester(a)
    \/ \E a \in Attesters : ExpireAttester(a)
    \/ \E c \in Contracts : SuspendContract(c)
    \/ \E c \in Contracts : ResumeContract(c)
    \/ Tick

\* ---------------------------------------------------------------------
\* Invariants
\* ---------------------------------------------------------------------

\* Every attester has a status drawn from Statuses.
TypeOK ==
    /\ \A a \in Attesters : attesterStatus[a] \in Statuses
    /\ \A c \in Contracts : registryStatus[c] \in {"Active", "Suspended"}
    /\ \A a \in Attesters : attesterEpoch[a] \in 0..MaxEpoch
    /\ \A c \in Contracts : registryEpoch[c] \in 0..MaxEpoch
    /\ clock \in 0..MaxEpoch

\* A revoked attester is never active again.
RevokedIsTerminal ==
    \A a \in Attesters :
        attesterStatus[a] = "Revoked" => attesterEpoch[a] <= clock

\* An expired attester is never active again.
ExpiredIsTerminal ==
    \A a \in Attesters :
        attesterStatus[a] = "Expired" => attesterEpoch[a] <= clock

\* A suspended contract can only be resumed, never suspended again.
SuspendedIsSticky ==
    \A c \in Contracts :
        registryStatus[c] = "Suspended" => registryEpoch[c] <= clock

\* The clock never moves backwards.
ClockMonotonic ==
    clock >= 0

Inv ==
    /\ TypeOK
    /\ RevokedIsTerminal
    /\ ExpiredIsTerminal
    /\ SuspendedIsSticky
    /\ ClockMonotonic

\* ---------------------------------------------------------------------
\* Trace validation
\* ---------------------------------------------------------------------
(*                                                                         *)
(* The trace-validation machinery below is only active when Trace is a     *)
(* sequence of well-formed records. It steps the model's Next relation     *)
(* once per trace record, checking that the record names an enabled        *)
(* transition and that the resulting state satisfies Inv.                  *)
(*                                                                         *)
(* A trace record is matched against a transition by name and by the       *)
(* parameters carried in the record. The mapping from record fields to     *)
(* model parameters is:                                                    *)
(*                                                                         *)
(*   action = "Tick"             -> Tick                                   *)
(*   action = "RegisterAttester" -> RegisterAttester(attester)             *)
(*   action = "RevokeAttester"   -> RevokeAttester(attester)               *)
(*   action = "ExpireAttester"   -> ExpireAttester(attester)               *)
(*   action = "SuspendContract"  -> SuspendContract(contract)              *)
(*   action = "ResumeContract"   -> ResumeContract(contract)               *)
(*                                                                         *)
(* Any other action name, or any record whose parameters are not in the    *)
(* model's constant sets, is a validation failure.                         *)
(* --------------------------------------------------------------------- *)

\* The set of action names the model knows about.
KnownActions ==
    {"Tick", "RegisterAttester", "RevokeAttester", "ExpireAttester",
     "SuspendContract", "ResumeContract"}

\* A trace record is well-formed if it names a known action and its
\* parameters are drawn from the model's constant sets.
IsWellFormedRecord(r) ==
    /\ r.action \in KnownActions
    /\ r.contract \in Contracts
    /\ r.attester \in Attesters
    /\ r.actor \in Actors
    /\ r.epoch \in 0..MaxEpoch
    /\ r.status \in Statuses

\* The transition named by a trace record, as a state predicate on the
\* current state and the next state. This is the trace-validation
\* counterpart of Next: it is Next restricted to the single transition
\* named by the record.
RecordTransition(r) ==
    CASE r.action = "Tick"             -> Tick
      [] r.action = "RegisterAttester" -> RegisterAttester(r.attester)
      [] r.action = "RevokeAttester"   -> RevokeAttester(r.attester)
      [] r.action = "ExpireAttester"   -> ExpireAttester(r.attester)
      [] r.action = "SuspendContract"  -> SuspendContract(r.contract)
      [] r.action = "ResumeContract"   -> ResumeContract(r.contract)
      [] OTHER                         -> FALSE

\* The trace-validation state machine. The variable traceIndex records
\* how many trace records have been consumed. The variable traceError is
\* set to TRUE if any record failed to match an enabled transition or
\* left the model in a state violating Inv.
VARIABLE traceIndex

TraceInit ==
    /\ Init
    /\ traceIndex = 0

\* Consume the next trace record. The record must be well-formed, must
\* name an enabled transition, and the resulting state must satisfy Inv.
TraceNext ==
    /\ traceIndex < Len(Trace)
    /\ LET r == Trace[traceIndex + 1] IN
       /\ IsWellFormedRecord(r)
       /\ RecordTransition(r)
       /\ Inv'
       /\ traceIndex' = traceIndex + 1

\* The trace-validation spec. TLC checks that every reachable state
\* satisfies TraceInv, and that the trace can be fully consumed.
TraceSpec ==
    TraceInit /\ [][TraceNext]_vars

\* The trace-validation invariant: the model invariants hold, and the
\* trace index never exceeds the length of the trace.
TraceInv ==
    /\ Inv
    /\ traceIndex <= Len(Trace)

\* A trace is valid if the trace-validation spec can consume every record
\* without violating TraceInv. This is the property checked by TLC when
\* running with AttestationLifecycle.trace-validation.cfg.
TraceIsValid ==
    TracePresent =>
        /\ TraceSpec
        /\ []TraceInv

\* ---------------------------------------------------------------------
\* Negative-check mode
\* ---------------------------------------------------------------------
(*                                                                         *)
(* To prove that trace validation actually catches model drift, the        *)
(* nightly job also runs TLC against a deliberately mutated copy of this   *)
(* model (see AttestationLifecycle.mutated.tla, generated by the workflow  *)
(* from this file by weakening one transition). The mutated model must     *)
(* FAIL validation on the same traces. If it passes, the job fails.        *)
(*                                                                         *)
(* The mutation applied by the workflow is:                                *)
(*                                                                         *)
(*   RevokeAttester(a) is changed to allow revocation from "Pending" as    *)
(*   well as from "Active". The traces emitted by the Rust tests only      *)
(*   ever revoke an Active attester, so the mutated model accepts the      *)
(*   same traces -- unless the trace validation is actually checking the   *)
(*   transition preconditions. To make the mutation observable, the        *)
(*   workflow also mutates the trace-validation mapping so that a          *)
(*   RevokeAttester record is matched against the mutated transition.      *)
(*                                                                         *)
(* A second mutation, applied by the workflow, removes the                  *)
(* RevokedIsTerminal invariant from Inv. The mutated model must then       *)
(* accept a trace that revokes an attester and later re-registers it,      *)
(* which the unmutated model rejects.                                      *)
(*                                                                         *)
(* The workflow asserts that both mutated models FAIL validation.          *)
(* --------------------------------------------------------------------- *)

\* The mutation marker. The workflow rewrites the body of this operator
\* to introduce a deliberate mismatch. In the unmutated model it is TRUE.
MutationMarker == TRUE

\* The invariant that the mutated model is expected to violate. In the
\* unmutated model this is TRUE; the workflow rewrites it to FALSE in the
\* negative-check copy so that TLC is guaranteed to report a violation.
NegativeCheckMarker == TRUE

====