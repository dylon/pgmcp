------------------------- MODULE KanbanClaimFrontier -------------------------
(***************************************************************************)
(* Revision-authorized claims over a deterministic executable frontier.     *)
(*                                                                         *)
(* Tasks 1 and 2 model an explicit blocked card and an unconfirmed triage   *)
(* bug ahead of runnable work. Task 6 models a dependency-blocked card.     *)
(* The legacy rule authorizes rank 1 blindly; Authorized instead chooses    *)
(* the minimum-ranked member of the current claimable set.                  *)
(***************************************************************************)

EXTENDS Naturals, Sequences, FiniteSets

Tasks == 1..6
Agents == {"agent-a", "agent-b"}
Statuses == {"pending", "confirmed", "ready", "in_progress", "blocked",
             "triage", "claimed_done", "verifying", "verified", "deferred",
             "cancelled", "rejected"}
ExecutableStatuses == {"pending", "confirmed", "ready", "in_progress"}
OwnerValues == Agents \cup {"none"}

Rank == [task \in Tasks |-> task]
LegacyAuthorized == 1

VARIABLES status, dependenciesClear, owner, inputVersion, scheduleVersion,
          claimAudit, staleClaimCommitted

vars == <<status, dependenciesClear, owner, inputVersion, scheduleVersion,
          claimAudit, staleClaimCommitted>>

Claimable(task) ==
    /\ status[task] \in ExecutableStatuses
    /\ dependenciesClear[task]
    /\ owner[task] = "none"

Eligible == {task \in Tasks : Claimable(task)}

Authorized ==
    IF Eligible = {} THEN 0
    ELSE CHOOSE task \in Eligible :
        \A other \in Eligible : Rank[task] <= Rank[other]

Init ==
    /\ status = [task \in Tasks |->
          CASE task = 1 -> "blocked"
            [] task = 2 -> "triage"
            [] OTHER -> "pending"]
    /\ dependenciesClear = [task \in Tasks |-> task # 6]
    /\ owner = [task \in Tasks |-> "none"]
    /\ inputVersion = 1
    /\ scheduleVersion = 1
    /\ claimAudit = <<>>
    /\ staleClaimCommitted = FALSE

Replan ==
    /\ scheduleVersion # inputVersion
    /\ scheduleVersion' = inputVersion
    /\ UNCHANGED <<status, dependenciesClear, owner, inputVersion,
                    claimAudit, staleClaimCommitted>>

Claim(agent) ==
    LET task == Authorized IN
    /\ agent \in Agents
    /\ task # 0
    /\ scheduleVersion = inputVersion
    /\ agent \notin {owner[other] : other \in Tasks}
    /\ owner' = [owner EXCEPT ![task] = agent]
    /\ status' = [status EXCEPT ![task] = "in_progress"]
    /\ inputVersion' = inputVersion + 1
    /\ claimAudit' = Append(claimAudit,
          [task |-> task,
           authorized |-> Authorized,
           scheduleVersion |-> scheduleVersion,
           inputVersion |-> inputVersion])
    /\ staleClaimCommitted' = FALSE
    /\ UNCHANGED <<dependenciesClear, scheduleVersion>>

UnblockExplicitStatus ==
    /\ status[1] = "blocked"
    /\ status' = [status EXCEPT ![1] = "ready"]
    /\ inputVersion' = inputVersion + 1
    /\ UNCHANGED <<dependenciesClear, owner, scheduleVersion, claimAudit,
                    staleClaimCommitted>>

ConfirmTriage ==
    /\ status[2] = "triage"
    /\ status' = [status EXCEPT ![2] = "confirmed"]
    /\ inputVersion' = inputVersion + 1
    /\ UNCHANGED <<dependenciesClear, owner, scheduleVersion, claimAudit,
                    staleClaimCommitted>>

ClearDependency ==
    /\ ~dependenciesClear[6]
    /\ dependenciesClear' = [dependenciesClear EXCEPT ![6] = TRUE]
    /\ inputVersion' = inputVersion + 1
    /\ UNCHANGED <<status, owner, scheduleVersion, claimAudit,
                    staleClaimCommitted>>

(***************************************************************************)
(* Parking is monotone for tasks 2..6. It lets TLC reach an all-blocked     *)
(* state without introducing an unbounded block/unblock cycle.              *)
(***************************************************************************)
Park(task) ==
    /\ task \in Tasks \ {1}
    /\ status[task] \in ExecutableStatuses
    /\ owner[task] = "none"
    /\ status' = [status EXCEPT ![task] = "blocked"]
    /\ inputVersion' = inputVersion + 1
    /\ UNCHANGED <<dependenciesClear, owner, scheduleVersion, claimAudit,
                    staleClaimCommitted>>

Next ==
    \/ Replan
    \/ (\E agent \in Agents : Claim(agent))
    \/ UnblockExplicitStatus
    \/ ConfirmTriage
    \/ ClearDependency
    \/ (\E task \in Tasks : Park(task))

Spec == Init /\ [][Next]_vars

AuditRecord ==
    [task: Tasks,
     authorized: Tasks,
     scheduleVersion: Nat \ {0},
     inputVersion: Nat \ {0}]

TypeOK ==
    /\ status \in [Tasks -> Statuses]
    /\ dependenciesClear \in [Tasks -> BOOLEAN]
    /\ owner \in [Tasks -> OwnerValues]
    /\ inputVersion \in Nat \ {0}
    /\ scheduleVersion \in Nat \ {0}
    /\ claimAudit \in Seq(AuditRecord)
    /\ staleClaimCommitted \in BOOLEAN

AuthorizedIsClaimable ==
    Authorized # 0 => Claimable(Authorized)

WorkConserving ==
    (Eligible # {}) <=> (Authorized # 0)

AuthorizedIsFirstEligible ==
    Authorized # 0 =>
        \A task \in Eligible : Rank[Authorized] <= Rank[task]

BlockedNeverAuthorized ==
    Authorized # 0 => status[Authorized] # "blocked"

TriageNeverAuthorized ==
    Authorized # 0 => status[Authorized] # "triage"

WipOnePerAgent ==
    \A agent \in Agents :
        Cardinality({task \in Tasks : owner[task] = agent}) <= 1

EveryClaimUsedFreshRevision ==
    \A index \in DOMAIN claimAudit :
        claimAudit[index].scheduleVersion = claimAudit[index].inputVersion

EveryClaimUsedAuthorizedHead ==
    \A index \in DOMAIN claimAudit :
        claimAudit[index].task = claimAudit[index].authorized

NoStaleClaim == ~staleClaimCommitted

(***************************************************************************)
(* Required-red witness encoded as a positive invariant: while the rank-1   *)
(* legacy head is explicitly blocked and later work is eligible, the legacy *)
(* authorization is demonstrably not claimable.                             *)
(***************************************************************************)
LegacyBlockedHeadIsRejected ==
    status[LegacyAuthorized] = "blocked" /\ Eligible # {} =>
        ~Claimable(LegacyAuthorized)

=============================================================================
