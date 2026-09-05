# Kanban planner and scheduler formal traceability

## Scope and proof boundary

This ledger is the implementation gate for
`epic-fibonacci-milestone-scheduler-pi-parity`. The TLA+ models explore the
authorization, decomposition, and sticky-flow state machines; the Rocq kernel
proves the corresponding pure propositions without axioms. Property oracles
then connect those abstractions to generated Rust values and, after the gate,
to production and PostgreSQL behavior.

The two randomized reference-machine properties apply generated legal and
illegal action attempts and assert **every named TLA+ invariant after every
accepted step**. The remaining generated properties cover the Rocq definitions,
numeric bounds, scope reference monitor, and production conformance. The proofs
establish correctness relative to a frozen input snapshot and its
duration model. They do not claim that uncertain real-world durations are
known perfectly. Exact scheduling proves the bounded combinatorial optimum;
the large-DAG policy must report a lower bound and must not claim optimality.

## Invariant ledger

| ID | Invariant | Formal evidence | Property/conformance evidence | Production chokepoint |
|---|---|---|---|---|
| G01 | Production implementation cannot start before formal verification, invariant extraction, and reference properties. | `KanbanGovernance!ImplementationGate`; `implementation_requires_properties` | `randomized_governance_traces_preserve_every_tla_invariant` | Epic dependency DAG and formal verification script |
| W01 | Persisted weights belong to `0,1,2,3,5,8,13,21,34,55,89`. | `KanbanGovernance!TypeOK`; `fib_weight` | `only_closed_fibonacci_values_validate` | Weight newtype plus database check |
| W02 | Every pre-migration item becomes weight zero and the reset is audited. | Migration obligation derived from W01 | v86 execution in `kanban_scheduler_smoke`; migration marker/reapply conformance | Atomic, marker-guarded weight migration transaction |
| W03 | Zero is unknown work, not zero predicted duration. | Zero remains claimable in `KanbanGovernance!Init` | `unknown_weight_uses_positive_prior` | Duration estimator fallback |
| W04 | A leaf above one is unclaimable until decomposed or excepted. | `HeavyLeafGate`; `heavy_leaf_requires_exception` | `heavy_leaf_requires_indivisible_exception` | Eligibility chokepoint |
| W05 | A satisfied decomposition has unit leaves. | `DecomposedLeafIsUnit` | `decomposed_effective_work_is_leaf_sum` | Atomic decomposition service |
| W06 | Parent envelope and descendant estimates are never double counted. | Aggregation theorem obligation | `decomposed_effective_work_is_leaf_sum` | Rollup/estimator service |
| W07 | Automatic re-estimation is monotone and capped at 89 with overflow. | Closed order over `FibWeights` | `next_fibonacci_is_monotone_and_capped` | Re-estimation service |
| W08 | Only the agent recorded as creator may decompose a heavy item or declare it indivisible. | `CreatorOwnsDecomposition`; `completed_decomposition_was_creator_authorized` | randomized governance trace plus creator/non-creator PostgreSQL smoke | Creator-attributed create/update reference monitor |
| S01 | Agent-authored proposed scope is inactive. | `ProposalQuarantine`; `proposed_scope_is_quarantined` | `proposed_scope_never_claimable` | Scope/eligibility reference monitor |
| S02 | Only a user-authorized judgment path can activate a proposal. | `UserOnlyActivation` | `randomized_governance_traces_preserve_every_tla_invariant`; scope-review attestation smoke | Agent-attested user-authority transaction |
| S03 | Rejected scope remains inactive and auditable. | `RejectedNeverActive` | `randomized_governance_traces_preserve_every_tla_invariant` | Proposal state transition |
| S04 | Approval creates a strictly newer immutable scope version. | `UserOnlyActivation` | randomized governance scope-version monotonicity | Approval transaction |
| S05 | Ambiguous classification fails closed. | Fail-closed refinement obligation | `epic_scope_reference_monitor_rejects_cross_boundary_assignment`; unclassified-create smoke | `work_item_create` scope classifier |
| S06 | In-scope dependency creation cannot change the approved outcome. | Refinement relation obligation | epic scope reference-monitor property and classified-create smoke | Required `planned`, `dependency`, or `decomposition` classification plus rationale |
| S07 | Proposed tasks affect no active rollup, milestone, claim, schedule, or completion evidence. | `ProposalQuarantine` | `proposed_scope_never_claimable`; scheduler scope-proposal smoke | Shared `scope_state='approved'` eligibility predicate |
| S08 | Scope cannot be widened through create, reparent, milestone, ordering-relation, or commit APIs. | Reference-monitor completeness obligation | epic scope reference-monitor property; unclassified-create/milestone/reparent smoke | Shared nearest-epic guard and scope proposal API |
| F01 | At most one active leaf is claimed per agent under default WIP. | `WipOne`; `scalar_claim_enforces_wip_one` | `randomized_sticky_flow_traces_preserve_every_tla_invariant`; `scalar_claim_has_wip_at_most_one` | Atomic claim service |
| F02 | A claim names work whose state is in progress. | `ClaimMatchesWork` | `randomized_sticky_flow_traces_preserve_every_tla_invariant` | Claim/status transaction |
| F03 | A nonblocking dependency does not displace the incumbent. | `StickyIncumbent` | `nonblocking_dependency_keeps_incumbent` | Replanner incumbent rule |
| F04 | A blocked incumbent is checkpointed and released before switching. | `BlockedWorkReleased`; `BlockedSwitchCheckpointed` | `blocked_switch_requires_checkpoint` | Checkpoint/block/release transaction |
| F05 | Discretionary preemption requires benefit beyond p90 switch cost and uncertainty margin. | `sticky_without_material_benefit` | `preemption_requires_material_benefit` | Preemption policy |
| F06 | The scheduler, never task creation alone, authorizes a new claim. | `ClaimDependency` guards | randomized sticky traces; stale/fresh revision PostgreSQL smoke | Scheduler claim chokepoint |
| F07 | Verifying a dependency may unblock but cannot complete its dependent. | `AutoUnblock` | Existing auto-unblock integration plus property trace | System transition arm |
| F08 | A revision authorizes only a candidate whose lifecycle status, dependency gates, scope, decomposition, and ownership permit execution. | `KanbanClaimFrontier!AuthorizedIsClaimable`; Rocq `authorized_candidate_sound`; SMT soundness query | Generated frontier-soundness property; mixed blocked-status/dependency PostgreSQL smoke | Projection eligibility and claim SQL predicates |
| F09 | If a revision contains claimable work, its executable frontier has a deterministic first member; a blocked or triage head cannot starve later work. | `WorkConserving`, `AuthorizedIsFirstEligible`, and `LegacyBlockedHeadIsRejected`; Rocq `claimable_work_is_not_starved` and legacy counterexample; SMT conservation/minimum/mutant queries | Generated work-conservation and stable-filter properties; blocked-head PostgreSQL smoke | Stable projection filter before scheduler optimization |
| F10 | A revision with no claimable work exposes an empty executable order rather than authorizing blocked work. | Rocq `empty_frontier_has_no_claimable_work`; SMT empty-frontier query | Generated all-ineligible property; all-blocked PostgreSQL smoke | Projection filter plus structured `blocked_tasks` |
| R01 | Every relevant mutation increases the epic input version atomically. | Version transition obligations in `KanbanStickyFlow` | `schedule_input_version_is_monotone`; stale-revision PostgreSQL smoke | PostgreSQL mutation triggers |
| R02 | New claims require schedule/input version equality. | Claim action guards; `NoStaleClaim` | `fresh_claim_requires_equal_versions`; stale/fresh claim smoke | Scheduler revision + epic-row lock transaction |
| R03 | Lost, duplicate, or delayed notifications cannot authorize work. | Notifications absent from state authority | Notification permutation property | PostgreSQL reload/version check |
| R04 | Fixed snapshots produce deterministic schedules and renderings. | Pure rank relation | `heuristic_is_deterministic_feasible_and_bound_honest` | Scheduler/order/stable-ID tie break |
| O01 | Dependencies are respected by every returned order. | Flow action guards | Generated DAG topological property | Exact and heuristic schedulers |
| O02 | Earlier milestones dominate later milestones. | `outranks` milestone clause | Exact brute-force objective property | Objective comparator |
| O03 | Descending priority dominates within one milestone. | `outranks` priority clause | Exact brute-force objective property | Objective comparator |
| O04 | A certified exact choice has no better feasible candidate. | `certified_choice_has_no_better_candidate` | `bounded_exact_oracle_is_globally_minimal` | Exact branch-and-bound |
| O05 | Heuristic lower bounds are valid and gaps nonnegative. | Arithmetic proof obligation | `heuristic_is_deterministic_feasible_and_bound_honest` plus saved floating-point regression seed | Conservatively clamped heuristic report builder |
| T01 | Each tree node has one stable public ID and ancestry path. | Projection functional obligation | Generated tree property | Canonical tree service |
| T02 | Filtered trees include matches plus required ancestors only. | Projection noninterference obligation | agent and inherited-milestone PostgreSQL tree smoke | Tree filter service |
| T03 | Full and visible completion rollups remain in `0..100`. | Bounded aggregation obligation | `completion_rollup_is_bounded` | Rollup service |
| T04 | Verified and reported completion remain separate. | Trust-label obligation | Projection schema/database test | Tree DTO builder |
| T05 | Long bodies and private payloads are absent from tree responses. | Information-flow obligation | API serialization property | Tree DTO builder |
| T06 | Selecting a task as the subtree root changes visible nodes but preserves that task's epic and effective milestone association, even when the milestone node or assigning ancestor is outside the selected subtree. | `WorkItemTreeScope!FilteredRootPreservesAssociations`; `filtered_subtree_preserves_associations` | `task_root_filter_preserves_association_metadata`; task-filter PostgreSQL smoke | Root-lineage milestone lookup plus association DTO map |
| D01 | Configured actionable leaves require one primary completion commit. | `CompletedLeafHasPrimaryCommit`; `required_completion_has_primary_commit` | `required_completion_has_its_primary_commit`; PostgreSQL lifecycle smoke | Claimed-done transition chokepoint |
| D02 | One commit is primary for at most one leaf. | `PrimaryCommitHasAtMostOneOwner`; `primary_commit_has_one_owner` | `primary_commit_cannot_own_two_distinct_leaves`; unique-index smoke | Commit link transaction |
| D03 | Agent-grade Git evidence cannot verify a task. | Existing tracker trust theorem | Existing git/CI integration tests | Transition gatekeeper |
| P01 | Claude, Codex, and Pi expose equivalent scope/task/scheduler capabilities. | Closed-client parity obligation | client-profile and per-client banner unit tests | Profiles, banners, routers |
| P02 | Pi ingestion excludes credentials, reasoning internals, cache/state, and oversized output. | Information-flow obligation | Pi allowlist, credential, malformed, and generated-sensitive-argument tests | Pi scanner/chunker |
| P03 | A Pi A2A leaf invokes only a fingerprinted coding-agent executable and cannot load tools or extension resources. | Executable/resource-boundary obligation derived from P01 | coding-agent signature and fixed-argv unit tests plus CLI conformance | Canonical executable resolver and fixed leaf argv |
| V201 | Concurrent ordering-edge inserts cannot commit a global cycle. | `KanbanRestructuring!GlobalDependencyDAG` | cycle witness and transaction-lock query tests | `insert_relation_guarded` advisory-lock transaction |
| V202 | New dependency gates default to verified; disposition states never satisfy an edge. | `KanbanPlannerV2.disposition_never_satisfies` | scheduler gate truth-table tests | claim, scheduler, and auto-unblock predicates |
| V203 | Same-epic execution moves require rationale/impact; live moves require a checkpoint. | `ExecutionMoveJustified`; `ActiveMoveCheckpointed` | reparent/reorder validation tests | hierarchy mutation transactions |
| V204 | An agent parameter or generic CLI call cannot approve a transfer. | `AuthoritativeApproval`; `NoAgentOrCliApproval`; Rocq channel-exclusion lemmas | tool-schema and CLI refusal tests | trusted-client elicitation / operator router |
| V205 | A transfer approval is fresh, expiring, and consumed once. | `FreshApproval`; `OneUseApproval` | proposal stale/reuse integration tests | proposal row + ordered epic locks + status CAS |
| V206 | Cross-epic blockers do not suppress unrelated runnable work. | projection refinement obligation | blocked-task scheduler test | runnable projection + structured `blocked_tasks` |

## Verification commands

```bash
scripts/tlc-capped.sh docs/formal/tla/KanbanGovernance.tla
scripts/tlc-capped.sh docs/formal/tla/KanbanStickyFlow.tla
scripts/tlc-capped.sh docs/formal/tla/KanbanClaimFrontier.tla
scripts/tlc-capped.sh docs/formal/tla/KanbanRestructuring.tla
coqc docs/formal/rocq/KanbanScheduler.v
coqc docs/formal/rocq/KanbanClaimFrontier.v
coqc docs/formal/rocq/KanbanPlannerV2.v
scripts/z3-capped.sh docs/formal/smt/KanbanClaimFrontier.smt2
cargo test -p pgmcp-testing --test all kanban_scheduler_properties
```

The final implementation gate remains `./scripts/verify.sh`.
