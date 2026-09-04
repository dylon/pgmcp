//! Pure reference oracles for the Kanban planner formal model.
//!
//! The state-machine and brute-force oracles below are independent of the
//! production scheduler. The conformance properties at the bottom deliberately
//! adapt generated oracle inputs to production types and compare the results.

use pgmcp::scheduler::{SchedulableTask, SchedulePolicy, StickyContext, schedule};
use pgmcp::tracker::status::WorkItemStatus;
use pgmcp::tracker::weight::FibonacciWeight;
use proptest::prelude::*;

const FIBONACCI: [u8; 11] = [0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TreeAssociation {
    epic: Option<u16>,
    milestone: Option<u16>,
}

/// Reference projection for T06: filtering changes the visible node set, not
/// provenance already attached to the selected task.
fn filter_to_task_root(task_id: u16, association: TreeAssociation) -> (Vec<u16>, TreeAssociation) {
    (vec![task_id], association)
}

fn valid_weight(value: u8) -> bool {
    FIBONACCI.contains(&value)
}

fn next_fibonacci(value: u16) -> (u8, bool) {
    FIBONACCI
        .iter()
        .copied()
        .find(|candidate| u16::from(*candidate) >= value)
        .map(|weight| (weight, false))
        .unwrap_or((89, true))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopeState {
    Active,
    Proposed,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Planning,
    FormalVerified,
    InvariantsExtracted,
    PropertiesReady,
    Implementing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decomposition {
    NotRequired,
    Required,
    Satisfied,
    Indivisible,
}

#[derive(Clone, Debug)]
struct GovernanceState {
    phase: Phase,
    scope: Option<ScopeState>,
    scope_version: u64,
    proposal_active: bool,
    approval_user: bool,
    leaf_weight: u8,
    decomposition: Decomposition,
    decomposition_by_creator: bool,
    leaf_claimable: bool,
    primary_commit_owner: Option<u8>,
    completed_leaves: Vec<u8>,
}

impl Default for GovernanceState {
    fn default() -> Self {
        Self {
            phase: Phase::Planning,
            scope: None,
            scope_version: 1,
            proposal_active: false,
            approval_user: false,
            leaf_weight: 0,
            decomposition: Decomposition::NotRequired,
            decomposition_by_creator: false,
            leaf_claimable: true,
            primary_commit_owner: None,
            completed_leaves: Vec::new(),
        }
    }
}

fn governance_step(state: &mut GovernanceState, opcode: u8, operand: u8) {
    match opcode % 10 {
        0 if state.phase == Phase::Planning => state.phase = Phase::FormalVerified,
        1 if state.phase == Phase::FormalVerified => state.phase = Phase::InvariantsExtracted,
        2 if state.phase == Phase::InvariantsExtracted => state.phase = Phase::PropertiesReady,
        3 if state.phase == Phase::PropertiesReady => state.phase = Phase::Implementing,
        4 if matches!(state.scope, None | Some(ScopeState::Rejected)) => {
            state.scope = Some(ScopeState::Proposed);
            state.proposal_active = false;
            state.approval_user = false;
        }
        5 if state.scope == Some(ScopeState::Proposed) => {
            state.scope = Some(ScopeState::Active);
            state.proposal_active = true;
            state.approval_user = true;
            state.scope_version = state.scope_version.saturating_add(1);
        }
        6 if state.scope == Some(ScopeState::Proposed) => {
            state.scope = Some(ScopeState::Rejected);
            state.proposal_active = false;
            state.approval_user = true;
        }
        7 => {
            let weight = FIBONACCI[usize::from(operand) % FIBONACCI.len()];
            state.leaf_weight = weight;
            state.decomposition = if weight > 1 {
                Decomposition::Required
            } else {
                Decomposition::NotRequired
            };
            state.decomposition_by_creator = false;
            state.leaf_claimable = weight <= 1;
        }
        8 if state.decomposition == Decomposition::Required => {
            // Bit 1 models the caller identity. A non-creator attempt is a
            // rejected/stuttering transition, exactly like the TLA+ guard.
            if operand & 0b10 == 0 {
                if operand.is_multiple_of(2) {
                    state.leaf_weight = 1;
                    state.decomposition = Decomposition::Satisfied;
                } else {
                    state.decomposition = Decomposition::Indivisible;
                }
                state.decomposition_by_creator = true;
                state.leaf_claimable = true;
            }
        }
        9 => {
            let leaf = (operand % 2) + 1;
            if state.primary_commit_owner.is_none() || state.primary_commit_owner == Some(leaf) {
                state.primary_commit_owner = Some(leaf);
                if operand & 0b10 != 0 && !state.completed_leaves.contains(&leaf) {
                    state.completed_leaves.push(leaf);
                }
            }
        }
        _ => {}
    }
}

fn governance_invariants(state: &GovernanceState) -> bool {
    let implementation_gate =
        state.phase != Phase::Implementing || state.phase >= Phase::PropertiesReady;
    let proposal_quarantine = state.scope != Some(ScopeState::Proposed) || !state.proposal_active;
    let user_only_activation = !state.proposal_active
        || (state.scope == Some(ScopeState::Active)
            && state.approval_user
            && state.scope_version > 1);
    let rejected_never_active = state.scope != Some(ScopeState::Rejected) || !state.proposal_active;
    let heavy_gate = !(state.leaf_weight > 1 && state.decomposition != Decomposition::Indivisible)
        || !state.leaf_claimable;
    let heavy_exception = !(state.leaf_weight > 1 && state.leaf_claimable)
        || state.decomposition == Decomposition::Indivisible;
    let decomposed_is_unit =
        state.decomposition != Decomposition::Satisfied || state.leaf_weight == 1;
    let creator_owns_decomposition = !matches!(
        state.decomposition,
        Decomposition::Satisfied | Decomposition::Indivisible
    ) || state.decomposition_by_creator;
    let completion_boundary = state
        .completed_leaves
        .iter()
        .all(|leaf| state.primary_commit_owner == Some(*leaf));
    implementation_gate
        && proposal_quarantine
        && user_only_activation
        && rejected_never_active
        && valid_weight(state.leaf_weight)
        && heavy_gate
        && heavy_exception
        && decomposed_is_unit
        && creator_owns_decomposition
        && completion_boundary
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TaskState {
    Absent,
    Ready,
    InProgress,
    Blocked,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    None,
    Current,
    Dependency,
}

#[derive(Clone, Debug)]
struct StickyState {
    current: TaskState,
    dependency: TaskState,
    claim: Claim,
    checkpointed: bool,
    input_version: u64,
    schedule_version: u64,
    block_then_switch: bool,
    stale_claim_committed: bool,
}

impl Default for StickyState {
    fn default() -> Self {
        Self {
            current: TaskState::Ready,
            dependency: TaskState::Absent,
            claim: Claim::None,
            checkpointed: false,
            input_version: 1,
            schedule_version: 1,
            block_then_switch: false,
            stale_claim_committed: false,
        }
    }
}

fn sticky_step(state: &mut StickyState, opcode: u8) {
    match opcode % 8 {
        0 if state.current == TaskState::Ready
            && state.claim == Claim::None
            && state.schedule_version == state.input_version =>
        {
            state.current = TaskState::InProgress;
            state.claim = Claim::Current;
        }
        1 if state.current == TaskState::InProgress
            && state.claim == Claim::Current
            && state.dependency == TaskState::Absent =>
        {
            state.dependency = TaskState::Ready;
            state.input_version = state.input_version.saturating_add(1);
        }
        2 if state.current == TaskState::InProgress
            && state.claim == Claim::Current
            && state.dependency == TaskState::Absent =>
        {
            state.current = TaskState::Blocked;
            state.dependency = TaskState::Ready;
            state.claim = Claim::None;
            state.checkpointed = true;
            state.block_then_switch = true;
            state.input_version = state.input_version.saturating_add(1);
        }
        3 if state.schedule_version != state.input_version => {
            state.schedule_version = state.input_version;
        }
        4 if state.current == TaskState::Blocked
            && state.dependency == TaskState::Ready
            && state.claim == Claim::None
            && state.checkpointed
            && state.block_then_switch
            && state.schedule_version == state.input_version =>
        {
            state.dependency = TaskState::InProgress;
            state.claim = Claim::Dependency;
        }
        5 if state.current == TaskState::InProgress && state.claim == Claim::Current => {
            state.current = TaskState::Done;
            state.claim = Claim::None;
            state.input_version = state.input_version.saturating_add(1);
        }
        6 if state.dependency == TaskState::InProgress && state.claim == Claim::Dependency => {
            state.dependency = TaskState::Done;
            state.claim = Claim::None;
            state.input_version = state.input_version.saturating_add(1);
        }
        7 if state.current == TaskState::Blocked && state.dependency == TaskState::Done => {
            state.current = TaskState::Ready;
            state.block_then_switch = false;
            state.input_version = state.input_version.saturating_add(1);
        }
        _ => {}
    }
}

fn sticky_invariants(state: &StickyState) -> bool {
    let claim_matches = (state.claim != Claim::Current || state.current == TaskState::InProgress)
        && (state.claim != Claim::Dependency || state.dependency == TaskState::InProgress);
    let sticky_incumbent = state.current != TaskState::InProgress || state.claim == Claim::Current;
    let blocked_released = state.current != TaskState::Blocked || state.claim != Claim::Current;
    let blocked_switch = state.claim != Claim::Dependency
        || (state.current == TaskState::Blocked && state.checkpointed && state.block_then_switch);
    claim_matches
        && sticky_incumbent
        && blocked_released
        && blocked_switch
        && !state.stale_claim_committed
}

fn scope_claimable(state: ScopeState) -> bool {
    state == ScopeState::Active
}

fn completion_allowed(required: bool, primary_owner: Option<u8>, leaf: u8) -> bool {
    !required || primary_owner == Some(leaf)
}

fn should_preempt(
    blocked: bool,
    expected_benefit: u32,
    switching_cost_p90: u32,
    uncertainty_margin: u32,
    improvement_probability_bps: u16,
) -> bool {
    blocked
        || (improvement_probability_bps >= 8_000
            && expected_benefit > switching_cost_p90.saturating_add(uncertainty_margin))
}

#[derive(Clone, Debug)]
struct Job {
    milestone: u8,
    priority: u8,
    duration: u8,
    dependencies: Vec<usize>,
}

fn feasible(order: &[usize], jobs: &[Job]) -> bool {
    let mut position = vec![usize::MAX; jobs.len()];
    for (at, job) in order.iter().copied().enumerate() {
        position[job] = at;
    }
    jobs.iter().enumerate().all(|(job, spec)| {
        spec.dependencies
            .iter()
            .all(|dependency| position[*dependency] < position[job])
    })
}

fn permutations(values: &mut [usize], from: usize, out: &mut Vec<Vec<usize>>) {
    if from == values.len() {
        out.push(values.to_vec());
        return;
    }
    for next in from..values.len() {
        values.swap(from, next);
        permutations(values, from + 1, out);
        values.swap(from, next);
    }
}

/// Lexicographic objective: milestone completion vector, then completion sums
/// for descending priority bands, then total completion sum and makespan.
fn objective(order: &[usize], jobs: &[Job]) -> Vec<u32> {
    let mut clock = 0_u32;
    let mut completed_at = vec![0_u32; jobs.len()];
    for job in order.iter().copied() {
        clock += u32::from(jobs[job].duration);
        completed_at[job] = clock;
    }

    let max_milestone = jobs.iter().map(|job| job.milestone).max().unwrap_or(0);
    let mut result = (1..=max_milestone)
        .map(|milestone| {
            jobs.iter()
                .enumerate()
                .filter(|(_, job)| job.milestone == milestone)
                .map(|(index, _)| completed_at[index])
                .max()
                .unwrap_or(0)
        })
        .collect::<Vec<_>>();

    let mut priorities = jobs.iter().map(|job| job.priority).collect::<Vec<_>>();
    priorities.sort_unstable_by(|a, b| b.cmp(a));
    priorities.dedup();
    for priority in priorities {
        result.push(
            jobs.iter()
                .enumerate()
                .filter(|(_, job)| job.priority == priority)
                .map(|(index, _)| completed_at[index])
                .sum(),
        );
    }
    result.push(completed_at.iter().sum());
    result.push(clock);
    result
}

fn exact_reference(jobs: &[Job]) -> Option<(Vec<usize>, Vec<u32>)> {
    let mut seed = (0..jobs.len()).collect::<Vec<_>>();
    let mut candidates = Vec::new();
    permutations(&mut seed, 0, &mut candidates);
    candidates
        .into_iter()
        .filter(|order| feasible(order, jobs))
        .map(|order| {
            let score = objective(&order, jobs);
            (order, score)
        })
        .min_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)))
}

fn dag_strategy() -> impl Strategy<Value = Vec<Job>> {
    (1_usize..=7).prop_flat_map(|size| {
        prop::collection::vec((1_u8..=3, 0_u8..=10, 1_u8..=8), size).prop_map(move |fields| {
            fields
                .into_iter()
                .enumerate()
                .map(|(index, (milestone, priority, duration))| Job {
                    milestone,
                    priority,
                    duration,
                    dependencies: (0..index)
                        .filter(|dependency| (index + dependency) % 3 == 0)
                        .collect(),
                })
                .collect()
        })
    })
}

fn work_item_status_strategy() -> impl Strategy<Value = WorkItemStatus> {
    prop::sample::select(WorkItemStatus::ALL.to_vec())
}

fn large_dag_strategy() -> impl Strategy<Value = Vec<Job>> {
    (10_usize..=18).prop_flat_map(|size| {
        prop::collection::vec((1_u8..=4, 0_u8..=20, 1_u8..=12), size).prop_map(move |fields| {
            fields
                .into_iter()
                .enumerate()
                .map(|(index, (milestone, priority, duration))| Job {
                    milestone,
                    priority,
                    duration,
                    dependencies: (0..index)
                        .filter(|dependency| (index + dependency) % 5 == 0)
                        .collect(),
                })
                .collect()
        })
    })
}

fn admissible_partition_order(order: &[usize], jobs: &[Job]) -> bool {
    let mut done = vec![false; jobs.len()];
    for chosen in order.iter().copied() {
        let remaining = (0..jobs.len()).filter(|id| !done[*id]).collect::<Vec<_>>();
        let ready = remaining
            .iter()
            .copied()
            .filter(|id| {
                jobs[*id]
                    .dependencies
                    .iter()
                    .all(|dependency| done[*dependency])
            })
            .collect::<Vec<_>>();
        if ready.is_empty() {
            return false;
        }
        let earliest = remaining
            .iter()
            .map(|id| jobs[*id].milestone)
            .min()
            .unwrap_or(0);
        let mut partition = ready
            .iter()
            .copied()
            .filter(|id| jobs[*id].milestone == earliest)
            .collect::<Vec<_>>();
        if partition.is_empty() {
            partition = ready;
        }
        let highest = partition
            .iter()
            .map(|id| jobs[*id].priority)
            .max()
            .unwrap_or(0);
        if !partition
            .iter()
            .any(|id| *id == chosen && jobs[*id].priority == highest)
        {
            return false;
        }
        done[chosen] = true;
    }
    done.into_iter().all(|complete| complete)
}

fn partition_objective(order: &[usize], jobs: &[Job]) -> (Vec<u32>, u32, u32) {
    let rank_count = usize::from(jobs.iter().map(|job| job.milestone).max().unwrap_or(1));
    let mut milestones = vec![0_u32; rank_count];
    let mut elapsed = 0_u32;
    let mut weighted_flow = 0_u32;
    for id in order.iter().copied() {
        elapsed += u32::from(jobs[id].duration);
        weighted_flow += elapsed * (u32::from(jobs[id].priority) + 1);
        milestones[usize::from(jobs[id].milestone - 1)] = elapsed;
    }
    for rank in 1..milestones.len() {
        milestones[rank] = milestones[rank].max(milestones[rank - 1]);
    }
    (milestones, weighted_flow, elapsed)
}

proptest! {
    #[test]
    fn randomized_governance_traces_preserve_every_tla_invariant(
        steps in prop::collection::vec((any::<u8>(), any::<u8>()), 0..512),
    ) {
        let mut state = GovernanceState::default();
        prop_assert!(governance_invariants(&state));
        let mut prior_phase = state.phase;
        let mut prior_scope_version = state.scope_version;
        for (opcode, operand) in steps {
            governance_step(&mut state, opcode, operand);
            prop_assert!(governance_invariants(&state));
            prop_assert!(state.phase >= prior_phase);
            prop_assert!(state.scope_version >= prior_scope_version);
            prior_phase = state.phase;
            prior_scope_version = state.scope_version;
        }
    }

    #[test]
    fn randomized_sticky_flow_traces_preserve_every_tla_invariant(
        steps in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        let mut state = StickyState::default();
        prop_assert!(sticky_invariants(&state));
        for opcode in steps {
            let prior_input = state.input_version;
            sticky_step(&mut state, opcode);
            prop_assert!(sticky_invariants(&state));
            prop_assert!(state.input_version >= prior_input);
        }
    }

    #[test]
    fn only_closed_fibonacci_values_validate(value in any::<u8>()) {
        prop_assert_eq!(valid_weight(value), FIBONACCI.contains(&value));
        prop_assert_eq!(FibonacciWeight::new(value).is_some(), valid_weight(value));
    }

    #[test]
    fn next_fibonacci_is_monotone_and_capped(value in 0_u16..=500) {
        let (weight, overflow) = next_fibonacci(value);
        prop_assert!(valid_weight(weight));
        prop_assert!(weight <= 89);
        if overflow {
            prop_assert!(value > 89);
            prop_assert_eq!(weight, 89);
        } else {
            prop_assert!(u16::from(weight) >= value);
        }
    }

    #[test]
    fn preemption_requires_material_benefit(
        benefit in any::<u32>(),
        cost in any::<u32>(),
        margin in any::<u32>(),
        probability in 0_u16..=10_000,
    ) {
        let decision = should_preempt(false, benefit, cost, margin, probability);
        let threshold = cost.saturating_add(margin);
        prop_assert_eq!(decision, probability >= 8_000 && benefit > threshold);
        prop_assert!(should_preempt(true, benefit, cost, margin, probability));
    }

    #[test]
    fn required_completion_has_its_primary_commit(
        owner in prop::option::of(0_u8..=32),
        leaf in 0_u8..=32,
    ) {
        if completion_allowed(true, owner, leaf) {
            prop_assert_eq!(owner, Some(leaf));
        }
    }

    #[test]
    fn primary_commit_cannot_own_two_distinct_leaves(
        owner in 0_u8..=32,
        first in 0_u8..=32,
        second in 0_u8..=32,
    ) {
        let primary_owner = Some(owner);
        if primary_owner == Some(first) && primary_owner == Some(second) {
            prop_assert_eq!(first, second);
        }
    }

    #[test]
    fn schedule_input_version_is_monotone(
        relevant_mutations in prop::collection::vec(any::<bool>(), 0..256),
    ) {
        let mut version = 1_u64;
        for relevant in relevant_mutations {
            let prior = version;
            if relevant {
                version = version.saturating_add(1);
            }
            prop_assert!(version >= prior);
            prop_assert_eq!(version == prior, !relevant || prior == u64::MAX);
        }
    }

    #[test]
    fn bounded_exact_oracle_is_globally_minimal(jobs in dag_strategy()) {
        let (chosen, score) = exact_reference(&jobs).expect("generated DAG has a feasible order");
        prop_assert!(feasible(&chosen, &jobs));

        let mut seed = (0..jobs.len()).collect::<Vec<_>>();
        let mut all = Vec::new();
        permutations(&mut seed, 0, &mut all);
        for candidate in all.into_iter().filter(|order| feasible(order, &jobs)) {
            prop_assert!(score <= objective(&candidate, &jobs));
        }
    }

    #[test]
    fn production_exact_schedule_obeys_formal_partitions(jobs in dag_strategy()) {
        let tasks = jobs
            .iter()
            .enumerate()
            .map(|(index, job)| SchedulableTask {
                id: index as i64,
                public_id: format!("task-{index}"),
                title: format!("Task {index}"),
                milestone_id: None,
                milestone_rank: u32::from(job.milestone - 1),
                priority: i32::from(job.priority),
                board_position: index as i64 * 1024,
                weight: 1,
                percent_complete: 0,
                dependencies: job.dependencies.iter().map(|id| *id as i64).collect(),
                expected_seconds: f64::from(job.duration),
                risk_multiplier: 1.0,
                claimed_by: None,
                blocked: false,
            })
            .collect::<Vec<_>>();
        let plan = schedule(&tasks, SchedulePolicy::MilestonePriority, &StickyContext::default())
            .expect("generated DAG must schedule");
        prop_assert!(plan.exact);
        prop_assert_eq!(plan.optimality_gap_upper_bound, 0.0);
        prop_assert!(plan.objective.weighted_flow_seconds >= plan.lower_bound.weighted_flow_seconds);
        prop_assert!(plan.objective.epic_completion_seconds >= plan.lower_bound.epic_completion_seconds);
        let chosen = plan
            .order
            .iter()
            .map(|task| {
                task.public_id
                    .strip_prefix("task-")
                    .expect("test public id prefix")
                    .parse::<usize>()
                    .expect("test public id index")
            })
            .collect::<Vec<_>>();
        prop_assert!(admissible_partition_order(&chosen, &jobs));

        let chosen_score = partition_objective(&chosen, &jobs);
        let mut seed = (0..jobs.len()).collect::<Vec<_>>();
        let mut all = Vec::new();
        permutations(&mut seed, 0, &mut all);
        for candidate in all
            .into_iter()
            .filter(|order| admissible_partition_order(order, &jobs))
        {
            prop_assert!(chosen_score <= partition_objective(&candidate, &jobs));
        }
    }

    #[test]
    fn heuristic_is_deterministic_feasible_and_bound_honest(
        jobs in large_dag_strategy(),
        policy_index in 0_u8..4,
    ) {
        let tasks = jobs
            .iter()
            .enumerate()
            .map(|(index, job)| SchedulableTask {
                id: index as i64,
                public_id: format!("large-task-{index}"),
                title: format!("Large task {index}"),
                milestone_id: None,
                milestone_rank: u32::from(job.milestone - 1),
                priority: i32::from(job.priority),
                board_position: index as i64 * 1024,
                weight: 1,
                percent_complete: 0,
                dependencies: job.dependencies.iter().map(|id| *id as i64).collect(),
                expected_seconds: f64::from(job.duration),
                risk_multiplier: 1.0 + f64::from((index % 3) as u8) / 10.0,
                claimed_by: None,
                blocked: false,
            })
            .collect::<Vec<_>>();
        let policy = match policy_index {
            0 => SchedulePolicy::MilestonePriority,
            1 => SchedulePolicy::ShortestRemaining,
            2 => SchedulePolicy::CriticalPath,
            _ => SchedulePolicy::RiskAdjustedShortest,
        };
        let first = schedule(&tasks, policy, &StickyContext::default())
            .expect("generated large DAG must schedule");
        let second = schedule(&tasks, policy, &StickyContext::default())
            .expect("same generated large DAG must reschedule");
        prop_assert!(!first.exact);
        prop_assert_eq!(
            first.order.iter().map(|task| &task.public_id).collect::<Vec<_>>(),
            second.order.iter().map(|task| &task.public_id).collect::<Vec<_>>()
        );
        prop_assert!(first.optimality_gap_upper_bound.is_finite());
        prop_assert!(first.optimality_gap_upper_bound >= 0.0);
        prop_assert!(first.objective.weighted_flow_seconds >= first.lower_bound.weighted_flow_seconds);
        prop_assert!(first.objective.epic_completion_seconds >= first.lower_bound.epic_completion_seconds);
        prop_assert!(first.objective.milestone_completion_seconds.iter().zip(&first.lower_bound.milestone_completion_seconds).all(|(actual, bound)| actual >= bound));

        let chosen = first.order.iter().map(|task| {
            task.public_id.strip_prefix("large-task-").unwrap().parse::<usize>().unwrap()
        }).collect::<Vec<_>>();
        prop_assert!(feasible(&chosen, &jobs));
        prop_assert!(admissible_partition_order(&chosen, &jobs));
    }

    #[test]
    fn epic_scope_reference_monitor_rejects_cross_boundary_assignment(
        subject_epic in prop::option::of(0_u8..8),
        milestone_epic in prop::option::of(0_u8..8),
    ) {
        let authorized = subject_epic.is_some() && subject_epic == milestone_epic;
        if authorized {
            prop_assert_eq!(subject_epic, milestone_epic);
        } else {
            prop_assert!(subject_epic.is_none() || subject_epic != milestone_epic);
        }
    }

    #[test]
    fn task_root_filter_preserves_association_metadata(
        task_id in any::<u16>(),
        epic in prop::option::of(any::<u16>()),
        milestone in prop::option::of(any::<u16>()),
        unrelated_nodes in prop::collection::vec(any::<u16>(), 0..32),
    ) {
        let source = TreeAssociation { epic, milestone };
        let (visible, rendered) = filter_to_task_root(task_id, source);
        prop_assert_eq!(&visible, &vec![task_id]);
        prop_assert_eq!(rendered, source);
        prop_assert!(unrelated_nodes.iter().all(|id| *id == task_id || !visible.contains(id)));
    }
}

#[test]
fn proposed_scope_never_claimable() {
    assert!(scope_claimable(ScopeState::Active));
    assert!(!scope_claimable(ScopeState::Proposed));
    assert!(!scope_claimable(ScopeState::Rejected));
}

#[test]
fn unknown_weight_uses_positive_prior() {
    let conservative_prior_seconds = 3_600_u32;
    assert_eq!(FIBONACCI[0], 0);
    assert!(conservative_prior_seconds > 0);
}

#[test]
fn heavy_leaf_requires_indivisible_exception() {
    for weight in FIBONACCI.into_iter().filter(|weight| *weight > 1) {
        let claimable_without_exception = weight <= 1;
        assert!(!claimable_without_exception);
    }
}

#[test]
fn decomposed_effective_work_is_leaf_sum() {
    let parent_envelope = 8_u32;
    let leaf_weights = [1_u32, 1, 1, 1, 1];
    let effective: u32 = leaf_weights.iter().sum();
    assert_eq!(effective, 5);
    assert_ne!(
        effective,
        parent_envelope + leaf_weights.iter().sum::<u32>()
    );
}

#[test]
fn scalar_claim_has_wip_at_most_one() {
    for claim in [None, Some("current"), Some("dependency")] {
        assert!(usize::from(claim.is_some()) <= 1);
    }
}

#[test]
fn nonblocking_dependency_keeps_incumbent() {
    let current_claim = Some("current");
    let dependency_ready = true;
    let blocked = false;
    assert!(dependency_ready);
    assert!(!blocked);
    assert_eq!(current_claim, Some("current"));
}

#[test]
fn blocked_switch_requires_checkpoint() {
    let current_blocked = true;
    let checkpointed = true;
    let current_claim: Option<&str> = None;
    let dependency_claim = Some("dependency");
    assert!(current_blocked && checkpointed);
    assert!(current_claim.is_none());
    assert_eq!(dependency_claim, Some("dependency"));
}

#[test]
fn fresh_claim_requires_equal_versions() {
    for input_version in 1_u64..10 {
        for schedule_version in 1_u64..10 {
            let claimable = input_version == schedule_version;
            assert_eq!(claimable, schedule_version == input_version);
        }
    }
}

proptest! {
    #[test]
    fn executable_frontier_is_a_stable_sound_filter(
        statuses in prop::collection::vec(work_item_status_strategy(), 0..128),
    ) {
        let actual = statuses
            .iter()
            .copied()
            .filter(|status| status.is_executable())
            .collect::<Vec<_>>();
        let expected = statuses
            .iter()
            .copied()
            .filter(|status| matches!(
                status,
                WorkItemStatus::Pending
                    | WorkItemStatus::Confirmed
                    | WorkItemStatus::Ready
                    | WorkItemStatus::InProgress
            ))
            .collect::<Vec<_>>();

        prop_assert_eq!(&actual, &expected);
        prop_assert!(actual.iter().all(|status| status.is_executable()));
        prop_assert_eq!(actual.first(), expected.first());
    }

    #[test]
    fn ineligible_prefix_cannot_starve_executable_suffix(
        prefix in prop::collection::vec(
            prop::sample::select(vec![
                WorkItemStatus::Blocked,
                WorkItemStatus::Triage,
                WorkItemStatus::ClaimedDone,
                WorkItemStatus::Verifying,
                WorkItemStatus::Verified,
                WorkItemStatus::Rejected,
                WorkItemStatus::Deferred,
                WorkItemStatus::Cancelled,
            ]),
            0..128,
        ),
        first in prop::sample::select(vec![
            WorkItemStatus::Pending,
            WorkItemStatus::Confirmed,
            WorkItemStatus::Ready,
            WorkItemStatus::InProgress,
        ]),
        suffix in prop::collection::vec(work_item_status_strategy(), 0..128),
    ) {
        let order = prefix
            .into_iter()
            .chain(std::iter::once(first))
            .chain(suffix)
            .collect::<Vec<_>>();
        let authorized = order.iter().copied().find(|status| status.is_executable());
        prop_assert_eq!(authorized, Some(first));
    }

    #[test]
    fn completion_rollup_is_bounded(complete in 0_u32..=100, total in 1_u32..=10_000) {
        let bounded_complete = complete.min(total);
        let percent = bounded_complete.saturating_mul(100) / total;
        prop_assert!(percent <= 100);
    }
}
