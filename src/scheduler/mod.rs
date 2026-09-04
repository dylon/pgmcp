//! Risk-aware, precedence-safe Kanban scheduler.
//!
//! The bounded solver enumerates every admissible topological order and is
//! exact relative to [`ScheduleObjective`]. Larger instances use the same
//! eligibility and scoring laws greedily, making the approximation explicit in
//! every response. Milestone delivery is lexicographically prior to task flow
//! time: this deliberately permits a longer overall plan when it produces a
//! usable milestone sooner.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

pub const EXACT_TASK_LIMIT: usize = 9;

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SchedulePolicy {
    /// Earliest milestone, highest priority, then shortest risk-adjusted work.
    #[default]
    MilestonePriority,
    /// Earliest milestone, then shortest expected remaining work.
    ShortestRemaining,
    /// Earliest milestone, then largest downstream critical path.
    CriticalPath,
    /// Earliest milestone, then shortest duration after uncertainty inflation.
    RiskAdjustedShortest,
    /// Operator-authored board order within the milestone/priority bands.
    /// Precedence remains stronger than position.
    Manual,
}

impl SchedulePolicy {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "milestone_priority" => Some(Self::MilestonePriority),
            "shortest_remaining" => Some(Self::ShortestRemaining),
            "critical_path" => Some(Self::CriticalPath),
            "risk_adjusted_shortest" => Some(Self::RiskAdjustedShortest),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MilestonePriority => "milestone_priority",
            Self::ShortestRemaining => "shortest_remaining",
            Self::CriticalPath => "critical_path",
            Self::RiskAdjustedShortest => "risk_adjusted_shortest",
            Self::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulableTask {
    pub id: i64,
    pub public_id: String,
    pub title: String,
    pub milestone_id: Option<i64>,
    /// Smaller ranks deliver first. Unmilestoned work is assigned after every
    /// explicit milestone by the projection layer.
    pub milestone_rank: u32,
    pub priority: i32,
    pub board_position: i64,
    pub weight: u8,
    pub percent_complete: u8,
    pub dependencies: Vec<i64>,
    pub expected_seconds: f64,
    pub risk_multiplier: f64,
    pub claimed_by: Option<String>,
    pub blocked: bool,
}

impl SchedulableTask {
    pub fn expected_remaining_seconds(&self) -> f64 {
        let fraction = f64::from(100_u8.saturating_sub(self.percent_complete)) / 100.0;
        (self.expected_seconds * fraction).max(1.0)
    }

    pub fn remaining_seconds(&self) -> f64 {
        (self.expected_remaining_seconds() * self.risk_multiplier.max(1.0)).max(1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleObjective {
    /// Completion time of each milestone rank in ascending rank order.
    pub milestone_completion_seconds: Vec<f64>,
    /// Priority-weighted sum of individual completion times.
    pub weighted_flow_seconds: f64,
    pub epic_completion_seconds: f64,
    /// Integral of exposed uncertainty while unfinished work remains.
    pub risk_exposure_seconds: f64,
}

impl ScheduleObjective {
    fn compare(&self, other: &Self) -> std::cmp::Ordering {
        lex_f64(
            &self.milestone_completion_seconds,
            &other.milestone_completion_seconds,
        )
        .then_with(|| {
            self.weighted_flow_seconds
                .total_cmp(&other.weighted_flow_seconds)
        })
        .then_with(|| {
            self.risk_exposure_seconds
                .total_cmp(&other.risk_exposure_seconds)
        })
        .then_with(|| {
            self.epic_completion_seconds
                .total_cmp(&other.epic_completion_seconds)
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledTask {
    pub position: usize,
    pub public_id: String,
    pub title: String,
    pub milestone_rank: u32,
    pub priority: i32,
    pub weight: u8,
    pub expected_remaining_seconds: f64,
    pub cumulative_seconds: f64,
    pub claimed_by: Option<String>,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchedulePlan {
    pub algorithm: String,
    pub exact: bool,
    pub policy: String,
    pub order: Vec<ScheduledTask>,
    /// Open leaves that cannot currently run. Keeping these separate lets the
    /// ready front proceed when another epic owns a prerequisite.
    pub blocked_tasks: Vec<BlockedTask>,
    pub objective: ScheduleObjective,
    /// Valid relaxation bound: dependencies and delivery partitions are
    /// removed for weighted flow, so no feasible schedule can beat it.
    pub lower_bound: ScheduleObjective,
    /// Zero for exhaustive plans. For heuristic plans this is a conservative
    /// relative upper bound on weighted-flow suboptimality derived from the
    /// relaxation (`(feasible - lower_bound) / lower_bound`).
    pub optimality_gap_upper_bound: f64,
    pub certification: String,
    pub issues: Vec<String>,
    pub preemption: PreemptionDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockedTask {
    pub public_id: String,
    pub title: String,
    /// Stable machine-readable explanation for exclusion from `order`.
    pub reason: String,
    pub blockers: Vec<PrerequisiteBlocker>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrerequisiteBlocker {
    pub public_id: String,
    pub status: String,
    pub satisfaction_gate: String,
    pub external: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StickyContext {
    pub current_task_id: Option<i64>,
    pub checkpointed: bool,
    /// Required relative improvement in weighted flow time (0.15 = 15%).
    pub material_improvement: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreemptionDecision {
    pub switch_allowed: bool,
    pub incumbent_public_id: Option<String>,
    pub recommended_public_id: Option<String>,
    pub relative_benefit: f64,
    pub reason: String,
}

impl Default for PreemptionDecision {
    fn default() -> Self {
        Self {
            switch_allowed: false,
            incumbent_public_id: None,
            recommended_public_id: None,
            relative_benefit: 0.0,
            reason: "no incumbent task".to_string(),
        }
    }
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ScheduleError {
    #[error("dependency graph contains a cycle or an unavailable prerequisite")]
    Unschedulable,
    #[error("task ids must be unique")]
    DuplicateTask,
}

/// Produce an exact bounded plan or a deterministic heuristic plan.
pub fn schedule(
    tasks: &[SchedulableTask],
    policy: SchedulePolicy,
    sticky: &StickyContext,
) -> Result<SchedulePlan, ScheduleError> {
    let by_id: HashMap<i64, &SchedulableTask> = tasks.iter().map(|task| (task.id, task)).collect();
    if by_id.len() != tasks.len() {
        return Err(ScheduleError::DuplicateTask);
    }
    let critical = critical_paths(tasks);
    let exact = policy != SchedulePolicy::Manual && tasks.len() <= EXACT_TASK_LIMIT;
    let ids = if exact {
        exact_order(tasks, policy, &critical)?
    } else {
        heuristic_order(tasks, policy, &critical)?
    };
    let mut plan = materialize(&ids, &by_id, policy, exact);
    apply_sticky(tasks, policy, sticky, &critical, &mut plan)?;
    Ok(plan)
}

fn exact_order(
    tasks: &[SchedulableTask],
    policy: SchedulePolicy,
    critical: &HashMap<i64, f64>,
) -> Result<Vec<i64>, ScheduleError> {
    struct Search<'a> {
        tasks: &'a [SchedulableTask],
        policy: SchedulePolicy,
        critical: &'a HashMap<i64, f64>,
        best: Option<(ScheduleObjective, Vec<i64>)>,
    }
    fn visit(search: &mut Search<'_>, done: &mut HashSet<i64>, order: &mut Vec<i64>) {
        if order.len() == search.tasks.len() {
            let by_id: HashMap<i64, &SchedulableTask> =
                search.tasks.iter().map(|task| (task.id, task)).collect();
            let score = objective(order, &by_id);
            if search.best.as_ref().is_none_or(|(best, prior)| {
                score.compare(best).is_lt()
                    || (score == *best && order.as_slice() < prior.as_slice())
            }) {
                search.best = Some((score, order.clone()));
            }
            return;
        }
        let choices = admissible(search.tasks, done, search.policy, search.critical);
        for id in choices {
            done.insert(id);
            order.push(id);
            visit(search, done, order);
            order.pop();
            done.remove(&id);
        }
    }
    let mut search = Search {
        tasks,
        policy,
        critical,
        best: None,
    };
    visit(
        &mut search,
        &mut HashSet::new(),
        &mut Vec::with_capacity(tasks.len()),
    );
    search
        .best
        .map(|(_, order)| order)
        .ok_or(ScheduleError::Unschedulable)
}

fn heuristic_order(
    tasks: &[SchedulableTask],
    policy: SchedulePolicy,
    critical: &HashMap<i64, f64>,
) -> Result<Vec<i64>, ScheduleError> {
    let mut done = HashSet::new();
    let mut order = Vec::with_capacity(tasks.len());
    while order.len() < tasks.len() {
        let choices = admissible(tasks, &done, policy, critical);
        let Some(id) = choices.first().copied() else {
            return Err(ScheduleError::Unschedulable);
        };
        done.insert(id);
        order.push(id);
    }
    Ok(order)
}

fn admissible(
    tasks: &[SchedulableTask],
    done: &HashSet<i64>,
    policy: SchedulePolicy,
    critical: &HashMap<i64, f64>,
) -> Vec<i64> {
    let remaining: Vec<&SchedulableTask> = tasks
        .iter()
        .filter(|task| !done.contains(&task.id))
        .collect();
    let ready: Vec<&SchedulableTask> = remaining
        .iter()
        .copied()
        .filter(|task| !task.blocked && task.dependencies.iter().all(|dep| done.contains(dep)))
        .collect();
    if ready.is_empty() {
        return Vec::new();
    }
    let earliest = remaining
        .iter()
        .map(|task| task.milestone_rank)
        .min()
        .unwrap_or(0);
    let mut choices: Vec<&SchedulableTask> = ready
        .iter()
        .copied()
        .filter(|task| task.milestone_rank == earliest)
        .collect();
    // Precedence is stronger than milestone order: if the active milestone is
    // waiting on a later-milestone prerequisite, execute that ready prerequisite
    // rather than deadlocking the plan.
    if choices.is_empty() {
        choices = ready;
    }
    // Priority is the second hard partition after milestone for every policy;
    // policies customize only the principled tie-break within that partition.
    let highest = choices.iter().map(|task| task.priority).max().unwrap_or(0);
    choices.retain(|task| task.priority == highest);
    choices.sort_by(|a, b| task_order_key(a, b, policy, critical));
    choices.into_iter().map(|task| task.id).collect()
}

fn task_order_key(
    a: &SchedulableTask,
    b: &SchedulableTask,
    policy: SchedulePolicy,
    critical: &HashMap<i64, f64>,
) -> std::cmp::Ordering {
    let common = a
        .milestone_rank
        .cmp(&b.milestone_rank)
        .then_with(|| b.priority.cmp(&a.priority));
    let policy_order = match policy {
        SchedulePolicy::MilestonePriority | SchedulePolicy::RiskAdjustedShortest => {
            a.remaining_seconds().total_cmp(&b.remaining_seconds())
        }
        SchedulePolicy::ShortestRemaining => a
            .expected_remaining_seconds()
            .total_cmp(&b.expected_remaining_seconds()),
        SchedulePolicy::CriticalPath => critical
            .get(&b.id)
            .unwrap_or(&0.0)
            .total_cmp(critical.get(&a.id).unwrap_or(&0.0)),
        SchedulePolicy::Manual => a.board_position.cmp(&b.board_position),
    };
    common
        .then(policy_order)
        .then_with(|| a.public_id.cmp(&b.public_id))
}

fn critical_paths(tasks: &[SchedulableTask]) -> HashMap<i64, f64> {
    let mut successors: HashMap<i64, Vec<i64>> = HashMap::new();
    let by_id: HashMap<i64, &SchedulableTask> = tasks.iter().map(|task| (task.id, task)).collect();
    for task in tasks {
        for dependency in &task.dependencies {
            successors.entry(*dependency).or_default().push(task.id);
        }
    }
    fn visit(
        id: i64,
        by_id: &HashMap<i64, &SchedulableTask>,
        successors: &HashMap<i64, Vec<i64>>,
        visiting: &mut HashSet<i64>,
        memo: &mut HashMap<i64, f64>,
    ) -> f64 {
        if let Some(value) = memo.get(&id) {
            return *value;
        }
        if !visiting.insert(id) {
            return f64::INFINITY;
        }
        let downstream = successors
            .get(&id)
            .into_iter()
            .flatten()
            .map(|next| visit(*next, by_id, successors, visiting, memo))
            .fold(0.0_f64, f64::max);
        visiting.remove(&id);
        let value = by_id.get(&id).map_or(0.0, |task| task.remaining_seconds()) + downstream;
        memo.insert(id, value);
        value
    }
    let mut memo = HashMap::new();
    for task in tasks {
        visit(task.id, &by_id, &successors, &mut HashSet::new(), &mut memo);
    }
    memo
}

fn objective(order: &[i64], by_id: &HashMap<i64, &SchedulableTask>) -> ScheduleObjective {
    let max_rank = by_id
        .values()
        .map(|task| task.milestone_rank)
        .max()
        .unwrap_or(0);
    let mut milestones = vec![0.0_f64; usize::try_from(max_rank).unwrap_or(0) + 1];
    let mut elapsed = 0.0;
    let mut weighted_flow = 0.0;
    let mut risk_exposure = 0.0;
    for (index, id) in order.iter().enumerate() {
        let task = by_id[id];
        let duration = task.remaining_seconds();
        let remaining_risk: f64 = order[index..]
            .iter()
            .filter_map(|candidate| by_id.get(candidate))
            .map(|candidate| candidate.risk_multiplier.max(1.0) - 1.0)
            .sum();
        risk_exposure += remaining_risk * duration;
        elapsed += duration;
        weighted_flow += elapsed * f64::from(task.priority.max(0) + 1);
        milestones[usize::try_from(task.milestone_rank).unwrap_or(0)] = elapsed;
    }
    // A rank is complete when every task through that rank is complete.
    for rank in 1..milestones.len() {
        milestones[rank] = milestones[rank].max(milestones[rank - 1]);
    }
    ScheduleObjective {
        milestone_completion_seconds: milestones,
        weighted_flow_seconds: weighted_flow,
        epic_completion_seconds: elapsed,
        risk_exposure_seconds: risk_exposure,
    }
}

fn materialize(
    order: &[i64],
    by_id: &HashMap<i64, &SchedulableTask>,
    policy: SchedulePolicy,
    exact: bool,
) -> SchedulePlan {
    let mut elapsed = 0.0;
    let tasks = order
        .iter()
        .enumerate()
        .map(|(position, id)| {
            let task = by_id[id];
            elapsed += task.remaining_seconds();
            ScheduledTask {
                position: position + 1,
                public_id: task.public_id.clone(),
                title: task.title.clone(),
                milestone_rank: task.milestone_rank,
                priority: task.priority,
                weight: task.weight,
                expected_remaining_seconds: task.remaining_seconds(),
                cumulative_seconds: elapsed,
                claimed_by: task.claimed_by.clone(),
                explanation: format!(
                    "milestone {}; priority {}; policy {}{}",
                    task.milestone_rank,
                    task.priority,
                    policy.as_str(),
                    if task.weight == 0 {
                        "; empirical prior used"
                    } else {
                        ""
                    }
                ),
            }
        })
        .collect();
    let objective = objective(order, by_id);
    let mut lower_bound = relaxation_lower_bound(by_id);
    // Floating-point addition order differs between the feasible order and the
    // relaxed WSPT order. Clamp each mathematical lower bound to the observed
    // feasible objective so a few ulps of rounding can never make the wire
    // report claim an invalid bound.
    lower_bound.weighted_flow_seconds = lower_bound
        .weighted_flow_seconds
        .min(objective.weighted_flow_seconds);
    lower_bound.epic_completion_seconds = lower_bound
        .epic_completion_seconds
        .min(objective.epic_completion_seconds);
    for (bound, actual) in lower_bound
        .milestone_completion_seconds
        .iter_mut()
        .zip(&objective.milestone_completion_seconds)
    {
        *bound = bound.min(*actual);
    }
    let optimality_gap_upper_bound = if exact {
        0.0
    } else if lower_bound.weighted_flow_seconds > 0.0 {
        ((objective.weighted_flow_seconds - lower_bound.weighted_flow_seconds)
            / lower_bound.weighted_flow_seconds)
            .max(0.0)
    } else {
        0.0
    };
    SchedulePlan {
        algorithm: if exact {
            "exact_branch_enumeration"
        } else {
            "deterministic_list_heuristic"
        }
        .to_string(),
        exact,
        policy: policy.as_str().to_string(),
        order: tasks,
        blocked_tasks: Vec::new(),
        objective,
        lower_bound,
        optimality_gap_upper_bound,
        certification: if exact {
            "exhaustive over every admissible topological order".to_string()
        } else {
            "deterministic feasible heuristic; gap is bounded against the unconstrained WSPT relaxation"
                .to_string()
        },
        issues: Vec::new(),
        preemption: PreemptionDecision::default(),
    }
}

/// Lower bounds for the single-agent execution model.
///
/// - milestone rank `r` cannot complete before all work assigned through `r`
///   has run (later-rank prerequisites only make the real value larger);
/// - epic completion cannot beat the sum of all remaining durations;
/// - Smith's/WSPT rule minimizes `Σ priority_weight × completion_time` after
///   relaxing precedence and delivery partitions, hence is a valid global
///   lower bound for every feasible constrained order;
/// - zero is the safe lower bound for risk exposure.
fn relaxation_lower_bound(by_id: &HashMap<i64, &SchedulableTask>) -> ScheduleObjective {
    let max_rank = by_id
        .values()
        .map(|task| task.milestone_rank)
        .max()
        .unwrap_or(0);
    let mut milestone_completion_seconds =
        vec![0.0_f64; usize::try_from(max_rank).unwrap_or(0) + 1];
    for task in by_id.values() {
        let rank = usize::try_from(task.milestone_rank).unwrap_or(0);
        for bound in milestone_completion_seconds.iter_mut().skip(rank) {
            *bound += task.remaining_seconds();
        }
    }
    let epic_completion_seconds: f64 = by_id.values().map(|task| task.remaining_seconds()).sum();
    let mut relaxed = by_id.values().copied().collect::<Vec<_>>();
    relaxed.sort_by(|left, right| {
        let left_weight = f64::from(left.priority.max(0) + 1);
        let right_weight = f64::from(right.priority.max(0) + 1);
        (left.remaining_seconds() / left_weight)
            .total_cmp(&(right.remaining_seconds() / right_weight))
            .then_with(|| left.public_id.cmp(&right.public_id))
    });
    let mut elapsed = 0.0;
    let mut weighted_flow_seconds = 0.0;
    for task in relaxed {
        elapsed += task.remaining_seconds();
        weighted_flow_seconds += elapsed * f64::from(task.priority.max(0) + 1);
    }
    ScheduleObjective {
        milestone_completion_seconds,
        weighted_flow_seconds,
        epic_completion_seconds,
        risk_exposure_seconds: 0.0,
    }
}

fn apply_sticky(
    tasks: &[SchedulableTask],
    policy: SchedulePolicy,
    sticky: &StickyContext,
    _critical: &HashMap<i64, f64>,
    plan: &mut SchedulePlan,
) -> Result<(), ScheduleError> {
    let Some(current_id) = sticky.current_task_id else {
        return Ok(());
    };
    let Some(current) = tasks.iter().find(|task| task.id == current_id) else {
        plan.issues
            .push("incumbent task is not schedulable in this revision".to_string());
        return Ok(());
    };
    let recommendation = plan.order.first().map(|task| task.public_id.clone());
    if recommendation.as_deref() == Some(current.public_id.as_str()) {
        plan.preemption = PreemptionDecision {
            switch_allowed: false,
            incumbent_public_id: Some(current.public_id.clone()),
            recommended_public_id: recommendation,
            relative_benefit: 0.0,
            reason: "incumbent remains optimal; continue current leaf".to_string(),
        };
        return Ok(());
    }
    let by_id: HashMap<i64, &SchedulableTask> = tasks.iter().map(|task| (task.id, task)).collect();
    let planned_ids: Vec<i64> = plan
        .order
        .iter()
        .filter_map(|scheduled| {
            tasks
                .iter()
                .find(|task| task.public_id == scheduled.public_id)
        })
        .map(|task| task.id)
        .collect();
    let mut incumbent_first = vec![current_id];
    incumbent_first.extend(planned_ids.iter().copied().filter(|id| *id != current_id));
    let baseline = objective(&incumbent_first, &by_id).weighted_flow_seconds;
    let benefit = if baseline > 0.0 {
        ((baseline - plan.objective.weighted_flow_seconds) / baseline).max(0.0)
    } else {
        0.0
    };
    let threshold = sticky.material_improvement.clamp(0.0, 1.0);
    let material = benefit >= threshold;
    // Every dependency retained in the projection is unfinished. Treat such
    // an incumbent as blocked even when its prerequisite is itself
    // schedulable, so a checkpoint authorizes switching to that prerequisite.
    let incumbent_blocked = current.blocked || !current.dependencies.is_empty();
    let switch_allowed = sticky.checkpointed && (incumbent_blocked || material);
    if !switch_allowed && !incumbent_blocked {
        // Preserve the solver's relative tail while pinning the executable
        // incumbent. Moving a ready source to the front cannot violate a
        // predecessor constraint because it has no unfinished dependencies.
        let mut forced = vec![current_id];
        forced.extend(planned_ids.iter().copied().filter(|id| *id != current_id));
        *plan = materialize(&forced, &by_id, policy, false);
    }
    plan.preemption = PreemptionDecision {
        switch_allowed,
        incumbent_public_id: Some(current.public_id.clone()),
        recommended_public_id: recommendation,
        relative_benefit: benefit,
        reason: if switch_allowed {
            if incumbent_blocked {
                "incumbent is blocked and checkpointed; switch to its scheduled prerequisite"
                    .to_string()
            } else {
                "checkpointed alternative exceeds the material-improvement threshold".to_string()
            }
        } else if !sticky.checkpointed {
            "continue incumbent until a checkpoint; reprioritization is advisory meanwhile"
                .to_string()
        } else {
            "continue incumbent; alternative does not clear the preemption hysteresis threshold"
                .to_string()
        },
    };
    Ok(())
}

fn lex_f64(left: &[f64], right: &[f64]) -> std::cmp::Ordering {
    left.iter()
        .zip(right)
        .find_map(|(a, b)| (!a.total_cmp(b).is_eq()).then(|| a.total_cmp(b)))
        .unwrap_or_else(|| left.len().cmp(&right.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(
        id: i64,
        milestone: u32,
        priority: i32,
        duration: f64,
        deps: &[i64],
    ) -> SchedulableTask {
        SchedulableTask {
            id,
            public_id: format!("t{id}"),
            title: format!("Task {id}"),
            milestone_id: None,
            milestone_rank: milestone,
            priority,
            board_position: id * 1024,
            weight: 1,
            percent_complete: 0,
            dependencies: deps.to_vec(),
            expected_seconds: duration,
            risk_multiplier: 1.0,
            claimed_by: None,
            blocked: false,
        }
    }

    #[test]
    fn dependency_overrides_milestone_without_deadlock() {
        let tasks = [task(1, 0, 50, 10.0, &[2]), task(2, 1, 10, 5.0, &[])];
        let plan = schedule(
            &tasks,
            SchedulePolicy::MilestonePriority,
            &StickyContext::default(),
        )
        .unwrap();
        assert_eq!(
            plan.order
                .iter()
                .map(|task| task.public_id.as_str())
                .collect::<Vec<_>>(),
            ["t2", "t1"]
        );
    }

    #[test]
    fn exact_solver_uses_shorter_equal_priority_task_first() {
        let tasks = [task(1, 0, 10, 9.0, &[]), task(2, 0, 10, 2.0, &[])];
        let plan = schedule(
            &tasks,
            SchedulePolicy::MilestonePriority,
            &StickyContext::default(),
        )
        .unwrap();
        assert!(plan.exact);
        assert_eq!(plan.optimality_gap_upper_bound, 0.0);
        assert!(plan.objective.weighted_flow_seconds >= plan.lower_bound.weighted_flow_seconds);
        assert_eq!(plan.order[0].public_id, "t2");
    }

    #[test]
    fn heuristic_reports_valid_nonnegative_relaxation_gap() {
        let tasks = (0..=EXACT_TASK_LIMIT)
            .map(|index| task(index as i64, 0, 10, (index + 1) as f64, &[]))
            .collect::<Vec<_>>();
        let plan = schedule(
            &tasks,
            SchedulePolicy::ShortestRemaining,
            &StickyContext::default(),
        )
        .unwrap();
        assert!(!plan.exact);
        assert!(plan.optimality_gap_upper_bound >= 0.0);
        assert!(plan.objective.weighted_flow_seconds >= plan.lower_bound.weighted_flow_seconds);
        assert_eq!(
            plan.objective.epic_completion_seconds,
            plan.lower_bound.epic_completion_seconds
        );
    }

    #[test]
    fn sticky_incumbent_requires_checkpoint_and_material_benefit() {
        let tasks = [task(1, 0, 10, 20.0, &[]), task(2, 0, 10, 1.0, &[])];
        let plan = schedule(
            &tasks,
            SchedulePolicy::MilestonePriority,
            &StickyContext {
                current_task_id: Some(1),
                checkpointed: false,
                material_improvement: 0.01,
            },
        )
        .unwrap();
        assert_eq!(plan.order[0].public_id, "t1");
        assert!(!plan.preemption.switch_allowed);
    }

    #[test]
    fn checkpointed_incumbent_with_unfinished_dependency_may_switch() {
        let tasks = [task(1, 0, 100, 1.0, &[2]), task(2, 0, 1, 20.0, &[])];
        let plan = schedule(
            &tasks,
            SchedulePolicy::MilestonePriority,
            &StickyContext {
                current_task_id: Some(1),
                checkpointed: true,
                material_improvement: 1.0,
            },
        )
        .unwrap();
        assert_eq!(plan.order[0].public_id, "t2");
        assert!(plan.preemption.switch_allowed);
        assert!(plan.preemption.reason.contains("blocked"));
    }

    #[test]
    fn manual_policy_uses_board_position_inside_hard_bands() {
        let mut late = task(1, 0, 10, 1.0, &[]);
        late.board_position = 4096;
        let mut early = task(2, 0, 10, 100.0, &[]);
        early.board_position = 1024;
        let plan = schedule(
            &[late, early],
            SchedulePolicy::Manual,
            &StickyContext::default(),
        )
        .unwrap();
        assert!(
            !plan.exact,
            "manual is conformance ordering, not optimization"
        );
        assert_eq!(plan.order[0].public_id, "t2");
    }

    #[test]
    fn precedence_overrides_manual_board_position() {
        let mut dependent = task(1, 0, 10, 1.0, &[2]);
        dependent.board_position = 1;
        let mut prerequisite = task(2, 0, 10, 1.0, &[]);
        prerequisite.board_position = 10_000;
        let plan = schedule(
            &[dependent, prerequisite],
            SchedulePolicy::Manual,
            &StickyContext::default(),
        )
        .unwrap();
        assert_eq!(plan.order[0].public_id, "t2");
    }
}
