--------------------------- MODULE KanbanStickyFlow ----------------------------
(***************************************************************************)
(* Sticky WIP=1 execution with dependency discovery, checkpoints, schedule  *)
(* invalidation, and fresh-claim enforcement.                               *)
(***************************************************************************)

EXTENDS Naturals

TaskStates == {"absent", "ready", "in_progress", "blocked", "done"}
Claims == {"none", "current", "dependency"}
Decisions == {"continue_current", "block_then_switch", "finish_then_switch"}

VARIABLES currentState, dependencyState, claim, checkpointed,
          inputVersion, scheduleVersion, decision, staleClaimCommitted

vars == <<currentState, dependencyState, claim, checkpointed,
          inputVersion, scheduleVersion, decision, staleClaimCommitted>>

Init ==
    /\ currentState = "ready"
    /\ dependencyState = "absent"
    /\ claim = "none"
    /\ checkpointed = FALSE
    /\ inputVersion = 1
    /\ scheduleVersion = 1
    /\ decision = "continue_current"
    /\ staleClaimCommitted = FALSE

ClaimCurrent ==
    /\ currentState = "ready"
    /\ claim = "none"
    /\ scheduleVersion = inputVersion
    /\ currentState' = "in_progress"
    /\ claim' = "current"
    /\ staleClaimCommitted' = FALSE
    /\ UNCHANGED <<dependencyState, checkpointed, inputVersion,
                    scheduleVersion, decision>>

DiscoverNonBlockingDependency ==
    /\ currentState = "in_progress"
    /\ claim = "current"
    /\ dependencyState = "absent"
    /\ dependencyState' = "ready"
    /\ inputVersion' = inputVersion + 1
    /\ decision' = "continue_current"
    /\ UNCHANGED <<currentState, claim, checkpointed, scheduleVersion,
                    staleClaimCommitted>>

DiscoverBlockingDependency ==
    /\ currentState = "in_progress"
    /\ claim = "current"
    /\ dependencyState = "absent"
    /\ currentState' = "blocked"
    /\ dependencyState' = "ready"
    /\ claim' = "none"
    /\ checkpointed' = TRUE
    /\ inputVersion' = inputVersion + 1
    /\ decision' = "block_then_switch"
    /\ UNCHANGED <<scheduleVersion, staleClaimCommitted>>

Replan ==
    /\ scheduleVersion # inputVersion
    /\ scheduleVersion' = inputVersion
    /\ UNCHANGED <<currentState, dependencyState, claim, checkpointed,
                    inputVersion, decision, staleClaimCommitted>>

ClaimDependency ==
    /\ currentState = "blocked"
    /\ dependencyState = "ready"
    /\ claim = "none"
    /\ checkpointed
    /\ decision = "block_then_switch"
    /\ scheduleVersion = inputVersion
    /\ dependencyState' = "in_progress"
    /\ claim' = "dependency"
    /\ staleClaimCommitted' = FALSE
    /\ UNCHANGED <<currentState, checkpointed, inputVersion,
                    scheduleVersion, decision>>

FinishCurrent ==
    /\ currentState = "in_progress"
    /\ claim = "current"
    /\ currentState' = "done"
    /\ claim' = "none"
    /\ inputVersion' = inputVersion + 1
    /\ decision' = "finish_then_switch"
    /\ UNCHANGED <<dependencyState, checkpointed, scheduleVersion,
                    staleClaimCommitted>>

FinishDependency ==
    /\ dependencyState = "in_progress"
    /\ claim = "dependency"
    /\ dependencyState' = "done"
    /\ claim' = "none"
    /\ inputVersion' = inputVersion + 1
    /\ UNCHANGED <<currentState, checkpointed, scheduleVersion, decision,
                    staleClaimCommitted>>

AutoUnblock ==
    /\ currentState = "blocked"
    /\ dependencyState = "done"
    /\ currentState' = "ready"
    /\ inputVersion' = inputVersion + 1
    /\ decision' = "continue_current"
    /\ UNCHANGED <<dependencyState, claim, checkpointed, scheduleVersion,
                    staleClaimCommitted>>

Next ==
    \/ ClaimCurrent
    \/ DiscoverNonBlockingDependency
    \/ DiscoverBlockingDependency
    \/ Replan
    \/ ClaimDependency
    \/ FinishCurrent
    \/ FinishDependency
    \/ AutoUnblock

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ currentState \in TaskStates \ {"absent"}
    /\ dependencyState \in TaskStates
    /\ claim \in Claims
    /\ checkpointed \in BOOLEAN
    /\ inputVersion \in Nat \ {0}
    /\ scheduleVersion \in Nat \ {0}
    /\ decision \in Decisions
    /\ staleClaimCommitted \in BOOLEAN

WipOne == claim \in Claims

ClaimMatchesWork ==
    /\ (claim = "current" => currentState = "in_progress")
    /\ (claim = "dependency" => dependencyState = "in_progress")

StickyIncumbent ==
    currentState = "in_progress" => claim = "current"

BlockedWorkReleased ==
    currentState = "blocked" => claim # "current"

BlockedSwitchCheckpointed ==
    claim = "dependency" =>
        /\ currentState = "blocked"
        /\ checkpointed
        /\ decision = "block_then_switch"

NoStaleClaim == ~staleClaimCommitted

=============================================================================
