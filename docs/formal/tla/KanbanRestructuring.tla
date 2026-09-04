------------------------- MODULE KanbanRestructuring -------------------------
(***************************************************************************)
(* Planner-v2 refinement: serialized DAG mutation, governed live moves, and *)
(* an authoritative one-use transfer approval boundary.                    *)
(***************************************************************************)

EXTENDS Naturals

ProposalStates == {"proposed", "approved", "rejected", "expired", "stale"}
Channels == {"none", "mcp_form", "operator_rest", "agent_param", "cli"}
MovePhases == {"none", "planning", "execution"}

VARIABLES edge12, edge23, edge31, proposalState, snapshotVersion,
          currentVersion, approvalChannel, nonceUsed, moved,
          proposalAge, approvalFresh, executionStarted, active, checkpointed,
          movePhase, justified

vars == <<edge12, edge23, edge31, proposalState, snapshotVersion,
          currentVersion, approvalChannel, nonceUsed, moved,
          proposalAge, approvalFresh, executionStarted, active, checkpointed,
          movePhase, justified>>

Init ==
    /\ edge12 = FALSE /\ edge23 = FALSE /\ edge31 = FALSE
    /\ proposalState = "proposed"
    /\ snapshotVersion = 1 /\ currentVersion = 1
    /\ approvalChannel = "none" /\ nonceUsed = FALSE /\ moved = FALSE
    /\ proposalAge = 0 /\ approvalFresh = FALSE
    /\ executionStarted = FALSE /\ active = FALSE /\ checkpointed = FALSE
    /\ movePhase = "none" /\ justified = FALSE

Add12 ==
    /\ ~edge12 /\ ~(edge23 /\ edge31) /\ currentVersion < 4
    /\ edge12' = TRUE
    /\ currentVersion' = currentVersion + 1
    /\ UNCHANGED <<edge23, edge31, proposalState, snapshotVersion,
                    approvalChannel, nonceUsed, moved, executionStarted,
                    active, checkpointed, proposalAge, approvalFresh,
                    movePhase, justified>>

Add23 ==
    /\ ~edge23 /\ ~(edge31 /\ edge12) /\ currentVersion < 4
    /\ edge23' = TRUE
    /\ currentVersion' = currentVersion + 1
    /\ UNCHANGED <<edge12, edge31, proposalState, snapshotVersion,
                    approvalChannel, nonceUsed, moved, executionStarted,
                    active, checkpointed, proposalAge, approvalFresh,
                    movePhase, justified>>

Add31 ==
    /\ ~edge31 /\ ~(edge12 /\ edge23) /\ currentVersion < 4
    /\ edge31' = TRUE
    /\ currentVersion' = currentVersion + 1
    /\ UNCHANGED <<edge12, edge23, proposalState, snapshotVersion,
                    approvalChannel, nonceUsed, moved, executionStarted,
                    active, checkpointed, proposalAge, approvalFresh,
                    movePhase, justified>>

StartExecution ==
    /\ ~executionStarted
    /\ executionStarted' = TRUE /\ active' = TRUE
    /\ UNCHANGED <<edge12, edge23, edge31, proposalState, snapshotVersion,
                    currentVersion, approvalChannel, nonceUsed, moved,
                    checkpointed, proposalAge, approvalFresh, movePhase, justified>>

Checkpoint ==
    /\ active /\ checkpointed' = TRUE
    /\ UNCHANGED <<edge12, edge23, edge31, proposalState, snapshotVersion,
                    currentVersion, approvalChannel, nonceUsed, moved,
                    executionStarted, active, proposalAge, approvalFresh,
                    movePhase, justified>>

PlanningMove ==
    /\ ~executionStarted /\ movePhase = "none"
    /\ movePhase' = "planning"
    /\ UNCHANGED <<edge12, edge23, edge31, proposalState, snapshotVersion,
                    currentVersion, approvalChannel, nonceUsed, moved,
                    executionStarted, active, checkpointed, proposalAge,
                    approvalFresh, justified>>

ExecutionMove ==
    /\ executionStarted /\ movePhase = "none"
    /\ (~active \/ checkpointed)
    /\ movePhase' = "execution" /\ justified' = TRUE
    /\ UNCHANGED <<edge12, edge23, edge31, proposalState, snapshotVersion,
                    currentVersion, approvalChannel, nonceUsed, moved,
                    executionStarted, active, checkpointed, proposalAge,
                    approvalFresh>>

MutateSnapshotInput ==
    /\ proposalState = "proposed" /\ currentVersion < 4
    /\ currentVersion' = currentVersion + 1
    /\ UNCHANGED <<edge12, edge23, edge31, proposalState, snapshotVersion,
                    approvalChannel, nonceUsed, moved, executionStarted,
                    active, checkpointed, proposalAge, approvalFresh,
                    movePhase, justified>>

TickProposalClock ==
    /\ proposalState = "proposed" /\ proposalAge < 3
    /\ proposalAge' = proposalAge + 1
    /\ UNCHANGED <<edge12, edge23, edge31, proposalState, snapshotVersion,
                    currentVersion, approvalChannel, nonceUsed, moved,
                    approvalFresh, executionStarted, active, checkpointed,
                    movePhase, justified>>

Approve(channel) ==
    /\ proposalState = "proposed" /\ currentVersion = snapshotVersion
    /\ proposalAge < 3
    /\ channel \in {"mcp_form", "operator_rest"}
    /\ proposalState' = "approved" /\ approvalChannel' = channel
    /\ nonceUsed' = TRUE /\ moved' = TRUE /\ approvalFresh' = TRUE
    /\ UNCHANGED <<edge12, edge23, edge31, snapshotVersion, currentVersion,
                    proposalAge, executionStarted, active, checkpointed,
                    movePhase, justified>>

Reject(channel) ==
    /\ proposalState = "proposed"
    /\ proposalAge < 3
    /\ channel \in {"mcp_form", "operator_rest"}
    /\ proposalState' = "rejected" /\ approvalChannel' = channel
    /\ nonceUsed' = TRUE /\ approvalFresh' = TRUE
    /\ UNCHANGED <<edge12, edge23, edge31, snapshotVersion, currentVersion,
                    moved, proposalAge, executionStarted, active, checkpointed,
                    movePhase, justified>>

Expire ==
    /\ proposalState = "proposed" /\ proposalAge = 3
    /\ proposalState' = "expired"
    /\ UNCHANGED <<edge12, edge23, edge31, snapshotVersion, currentVersion,
                    approvalChannel, nonceUsed, moved, proposalAge, approvalFresh,
                    executionStarted, active, checkpointed, movePhase, justified>>

MarkStale ==
    /\ proposalState = "proposed" /\ currentVersion # snapshotVersion
    /\ proposalState' = "stale"
    /\ UNCHANGED <<edge12, edge23, edge31, snapshotVersion, currentVersion,
                    approvalChannel, nonceUsed, moved, executionStarted,
                    active, checkpointed, proposalAge, approvalFresh,
                    movePhase, justified>>

Next ==
    \/ Add12 \/ Add23 \/ Add31 \/ StartExecution \/ Checkpoint
    \/ PlanningMove \/ ExecutionMove \/ MutateSnapshotInput
    \/ TickProposalClock \/ Expire \/ MarkStale
    \/ (\E channel \in Channels : Approve(channel))
    \/ (\E channel \in Channels : Reject(channel))

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ edge12 \in BOOLEAN /\ edge23 \in BOOLEAN /\ edge31 \in BOOLEAN
    /\ proposalState \in ProposalStates
    /\ snapshotVersion \in Nat \ {0} /\ currentVersion \in Nat \ {0}
    /\ approvalChannel \in Channels /\ nonceUsed \in BOOLEAN /\ moved \in BOOLEAN
    /\ proposalAge \in 0..3 /\ approvalFresh \in BOOLEAN
    /\ executionStarted \in BOOLEAN /\ active \in BOOLEAN
    /\ checkpointed \in BOOLEAN /\ movePhase \in MovePhases /\ justified \in BOOLEAN

GlobalDependencyDAG == ~(edge12 /\ edge23 /\ edge31)
AuthoritativeApproval == moved => approvalChannel \in {"mcp_form", "operator_rest"}
FreshApproval == moved =>
    /\ proposalState = "approved"
    /\ proposalAge < 3
    /\ approvalFresh
OneUseApproval == moved => nonceUsed
NoAgentOrCliApproval == moved => approvalChannel # "agent_param" /\ approvalChannel # "cli"
ExecutionMoveJustified == movePhase = "execution" => justified
ActiveMoveCheckpointed == movePhase = "execution" /\ active => checkpointed

=============================================================================
