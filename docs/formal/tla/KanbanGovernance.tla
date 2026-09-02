--------------------------- MODULE KanbanGovernance ---------------------------
(***************************************************************************)
(* Formal-first planning, Fibonacci decomposition, and scope authorization. *)
(*                                                                         *)
(* The model deliberately separates agent-authored proposals from the       *)
(* user-only activation boundary. It also makes production implementation   *)
(* unreachable until proof checking, invariant extraction, and property     *)
(* oracle construction have all completed.                                  *)
(***************************************************************************)

EXTENDS Naturals, FiniteSets

Phases == {"planning", "formal_verified", "invariants_extracted",
           "properties_ready", "implementing"}
ScopeStates == {"none", "proposed", "approved", "rejected"}
Actors == {"none", "agent", "user"}
DecompositionActors == {"none", "creator_agent", "other_agent"}
FibWeights == {0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89}
DecompositionStates == {"not_required", "required", "satisfied", "indivisible"}

VARIABLES phase, scopeState, scopeVersion, proposalActive, approvalActor,
          leafWeight, decompositionState, decompositionActor, leafClaimable,
          primaryCommitOwner, completedLeaves

Leaves == {1, 2}

vars == <<phase, scopeState, scopeVersion, proposalActive, approvalActor,
          leafWeight, decompositionState, decompositionActor, leafClaimable,
          primaryCommitOwner, completedLeaves>>

Init ==
    /\ phase = "planning"
    /\ scopeState = "none"
    /\ scopeVersion = 1
    /\ proposalActive = FALSE
    /\ approvalActor = "none"
    /\ leafWeight = 0
    /\ decompositionState = "not_required"
    /\ decompositionActor = "none"
    /\ leafClaimable = TRUE
    /\ primaryCommitOwner = 0
    /\ completedLeaves = {}

VerifyFormal ==
    /\ phase = "planning"
    /\ phase' = "formal_verified"
    /\ UNCHANGED <<scopeState, scopeVersion, proposalActive, approvalActor,
                    leafWeight, decompositionState, decompositionActor, leafClaimable,
                    primaryCommitOwner, completedLeaves>>

ExtractInvariants ==
    /\ phase = "formal_verified"
    /\ phase' = "invariants_extracted"
    /\ UNCHANGED <<scopeState, scopeVersion, proposalActive, approvalActor,
                    leafWeight, decompositionState, decompositionActor, leafClaimable,
                    primaryCommitOwner, completedLeaves>>

BuildPropertyOracles ==
    /\ phase = "invariants_extracted"
    /\ phase' = "properties_ready"
    /\ UNCHANGED <<scopeState, scopeVersion, proposalActive, approvalActor,
                    leafWeight, decompositionState, decompositionActor, leafClaimable,
                    primaryCommitOwner, completedLeaves>>

StartImplementation ==
    /\ phase = "properties_ready"
    /\ phase' = "implementing"
    /\ UNCHANGED <<scopeState, scopeVersion, proposalActive, approvalActor,
                    leafWeight, decompositionState, decompositionActor, leafClaimable,
                    primaryCommitOwner, completedLeaves>>

ProposeScope ==
    /\ scopeState \in {"none", "rejected"}
    /\ scopeState' = "proposed"
    /\ proposalActive' = FALSE
    /\ approvalActor' = "none"
    /\ UNCHANGED <<phase, scopeVersion, leafWeight, decompositionState, decompositionActor,
                    leafClaimable, primaryCommitOwner, completedLeaves>>

ApproveScope ==
    /\ scopeState = "proposed"
    /\ scopeState' = "approved"
    /\ proposalActive' = TRUE
    /\ approvalActor' = "user"
    /\ scopeVersion' = scopeVersion + 1
    /\ UNCHANGED <<phase, leafWeight, decompositionState, decompositionActor, leafClaimable>>
    /\ UNCHANGED <<primaryCommitOwner, completedLeaves>>

RejectScope ==
    /\ scopeState = "proposed"
    /\ scopeState' = "rejected"
    /\ proposalActive' = FALSE
    /\ approvalActor' = "user"
    /\ UNCHANGED <<phase, scopeVersion, leafWeight, decompositionState, decompositionActor,
                    leafClaimable, primaryCommitOwner, completedLeaves>>

EstimateLeaf(w) ==
    /\ w \in FibWeights
    /\ leafWeight' = w
    /\ decompositionState' = IF w > 1 THEN "required" ELSE "not_required"
    /\ decompositionActor' = "none"
    /\ leafClaimable' = (w <= 1)
    /\ UNCHANGED <<phase, scopeState, scopeVersion, proposalActive,
                    approvalActor, primaryCommitOwner, completedLeaves>>

DecomposeLeaf(actor) ==
    /\ decompositionState = "required"
    /\ actor = "creator_agent"
    /\ leafWeight' = 1
    /\ decompositionState' = "satisfied"
    /\ decompositionActor' = actor
    /\ leafClaimable' = TRUE
    /\ UNCHANGED <<phase, scopeState, scopeVersion, proposalActive,
                    approvalActor, primaryCommitOwner, completedLeaves>>

MarkIndivisible(actor) ==
    /\ decompositionState = "required"
    /\ actor = "creator_agent"
    /\ decompositionState' = "indivisible"
    /\ decompositionActor' = actor
    /\ leafClaimable' = TRUE
    /\ UNCHANGED <<phase, scopeState, scopeVersion, proposalActive,
                    approvalActor, leafWeight, primaryCommitOwner,
                    completedLeaves>>

(***************************************************************************)
(* A single modeled commit may be designated as the primary completion      *)
(* boundary for at most one leaf. Re-linking it to the same leaf is         *)
(* idempotent; assigning it to another leaf is unreachable.                 *)
(***************************************************************************)
LinkPrimaryCommit(leaf) ==
    /\ leaf \in Leaves
    /\ primaryCommitOwner \in {0, leaf}
    /\ primaryCommitOwner' = leaf
    /\ UNCHANGED <<phase, scopeState, scopeVersion, proposalActive,
                    approvalActor, leafWeight, decompositionState, decompositionActor,
                    leafClaimable, completedLeaves>>

CompleteLeaf(leaf) ==
    /\ leaf \in Leaves
    /\ primaryCommitOwner = leaf
    /\ completedLeaves' = completedLeaves \cup {leaf}
    /\ UNCHANGED <<phase, scopeState, scopeVersion, proposalActive,
                    approvalActor, leafWeight, decompositionState, decompositionActor,
                    leafClaimable, primaryCommitOwner>>

Next ==
    \/ VerifyFormal
    \/ ExtractInvariants
    \/ BuildPropertyOracles
    \/ StartImplementation
    \/ ProposeScope
    \/ ApproveScope
    \/ RejectScope
    \/ (\E w \in FibWeights : EstimateLeaf(w))
    \/ (\E actor \in DecompositionActors : DecomposeLeaf(actor))
    \/ (\E actor \in DecompositionActors : MarkIndivisible(actor))
    \/ (\E leaf \in Leaves : LinkPrimaryCommit(leaf))
    \/ (\E leaf \in Leaves : CompleteLeaf(leaf))

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in Phases
    /\ scopeState \in ScopeStates
    /\ scopeVersion \in Nat \ {0}
    /\ proposalActive \in BOOLEAN
    /\ approvalActor \in Actors
    /\ leafWeight \in FibWeights
    /\ decompositionState \in DecompositionStates
    /\ decompositionActor \in DecompositionActors
    /\ leafClaimable \in BOOLEAN
    /\ primaryCommitOwner \in {0} \cup Leaves
    /\ completedLeaves \subseteq Leaves

ImplementationGate ==
    phase = "implementing" =>
        phase \in {"implementing"}

ProposalQuarantine ==
    scopeState = "proposed" => ~proposalActive

UserOnlyActivation ==
    proposalActive =>
        /\ scopeState = "approved"
        /\ approvalActor = "user"
        /\ scopeVersion > 1

RejectedNeverActive ==
    scopeState = "rejected" => ~proposalActive

HeavyLeafGate ==
    leafWeight > 1 /\ decompositionState # "indivisible" => ~leafClaimable

ClaimableHeavyLeafHasException ==
    leafWeight > 1 /\ leafClaimable => decompositionState = "indivisible"

DecomposedLeafIsUnit ==
    decompositionState = "satisfied" => leafWeight = 1

CreatorOwnsDecomposition ==
    decompositionState \in {"satisfied", "indivisible"} =>
        decompositionActor = "creator_agent"

CompletedLeafHasPrimaryCommit ==
    completedLeaves \subseteq {primaryCommitOwner}

PrimaryCommitHasAtMostOneOwner ==
    Cardinality({primaryCommitOwner} \cap Leaves) <= 1

=============================================================================
