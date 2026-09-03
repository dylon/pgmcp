//! PostgreSQL projection/persistence layer for the sibling scheduler API.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use super::{WorkItemRow, fetch_constraint_edges, get_work_item_subtree};
use crate::scheduler::{SchedulableTask, SchedulePlan};

/// Resolve the milestone that governs an item, including an assignment made
/// by an ancestor outside a subsequently filtered subtree. The nearest direct
/// assignment wins; a milestone ancestor assigns itself to its descendants.
pub async fn nearest_effective_milestone_id(
    pool: &PgPool,
    item_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "WITH RECURSIVE lineage AS (
           SELECT id, parent_id, kind, milestone_id, 0 AS depth,
                  ARRAY[id] AS path
           FROM work_items WHERE id = $1
           UNION ALL
           SELECT parent.id, parent.parent_id, parent.kind,
                  parent.milestone_id, child.depth + 1,
                  child.path || parent.id
           FROM work_items parent
           JOIN lineage child ON parent.id = child.parent_id
           WHERE NOT parent.id = ANY(child.path)
             AND cardinality(child.path) < 100000
         )
         SELECT CASE WHEN kind = 'milestone' THEN id ELSE milestone_id END
         FROM lineage
         WHERE kind = 'milestone' OR milestone_id IS NOT NULL
         ORDER BY depth
         LIMIT 1",
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await
}

#[derive(Debug, Clone, Serialize)]
pub struct ScheduleProjection {
    pub epic: WorkItemRow,
    pub input_revision: String,
    pub input_version: i64,
    pub unit_prior_seconds: f64,
    pub tasks: Vec<SchedulableTask>,
    pub issues: Vec<String>,
    pub incumbent_ids: Vec<i64>,
}

#[derive(Debug, sqlx::FromRow)]
struct EffortAggregate {
    item_id: i64,
    active_seconds: i64,
    spawned_items: i64,
}

const CLOSED_STATUSES: &[&str] = &[
    "claimed_done",
    "verified",
    "deferred",
    "cancelled",
    "rejected",
];

fn is_actionable_kind(kind: &str) -> bool {
    matches!(
        kind,
        "task"
            | "sub_task"
            | "todo"
            | "fixme"
            | "bug"
            | "nice_to_have"
            | "action_item"
            | "experiment"
    )
}

/// Robust duration prior for one weight-1 unit: median observed active seconds
/// across completed unit leaves, with a conservative one-hour cold-start.
pub async fn empirical_unit_prior_seconds(pool: &PgPool) -> Result<f64, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, Option<f64>>(
        "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY observed_seconds)
         FROM (
           SELECT SUM(o.active_seconds)::float8 AS observed_seconds
           FROM work_item_effort_observations o
           JOIN work_items w ON w.id = o.item_id
           WHERE w.weight = 1.0 AND w.status IN ('claimed_done','verified')
           GROUP BY o.item_id
         ) samples",
    )
    .fetch_one(pool)
    .await?
    .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
    .unwrap_or(3_600.0))
}

/// Materialize one epic's open executable leaves, empirical duration prior,
/// milestone ranks, dependencies, and risk multipliers in one revision.
pub async fn load_schedule_projection(
    pool: &PgPool,
    epic: WorkItemRow,
    agent_id: Option<&str>,
) -> Result<ScheduleProjection, sqlx::Error> {
    let rows = get_work_item_subtree(pool, epic.id, 100_000).await?;
    let by_id: HashMap<i64, &WorkItemRow> = rows.iter().map(|row| (row.id, row)).collect();
    let parents: HashMap<i64, i64> = rows
        .iter()
        .filter_map(|row| row.parent_id.map(|parent| (row.id, parent)))
        .collect();
    let parents_with_children: HashSet<i64> = parents.values().copied().collect();

    let mut milestones: Vec<&WorkItemRow> =
        rows.iter().filter(|row| row.kind == "milestone").collect();
    milestones.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.id.cmp(&b.id)));
    let milestone_ranks: HashMap<i64, u32> = milestones
        .iter()
        .enumerate()
        .map(|(rank, row)| (row.id, u32::try_from(rank).unwrap_or(u32::MAX)))
        .collect();
    let unmilestoned_rank = u32::try_from(milestones.len()).unwrap_or(u32::MAX);
    let mut effective_milestones = HashMap::<i64, Option<i64>>::new();
    for row in &rows {
        let milestone = row
            .milestone_id
            .or_else(|| (row.kind == "milestone").then_some(row.id))
            .or_else(|| {
                row.parent_id
                    .and_then(|parent| effective_milestones.get(&parent).copied().flatten())
            });
        effective_milestones.insert(row.id, milestone);
    }

    let unit_prior_seconds = empirical_unit_prior_seconds(pool).await?;

    let effort_rows = sqlx::query_as::<_, EffortAggregate>(
        "SELECT item_id, SUM(active_seconds)::bigint AS active_seconds,
                SUM(spawned_items)::bigint AS spawned_items
         FROM work_item_effort_observations
         WHERE item_id = ANY($1)
         GROUP BY item_id",
    )
    .bind(rows.iter().map(|row| row.id).collect::<Vec<_>>())
    .fetch_all(pool)
    .await?;
    let efforts: HashMap<i64, EffortAggregate> = effort_rows
        .into_iter()
        .map(|aggregate| (aggregate.item_id, aggregate))
        .collect();

    let edges = fetch_constraint_edges(pool, Some(epic.id)).await?;
    let mut issues = Vec::new();
    let mut tasks = Vec::new();
    for row in &rows {
        if row.id == epic.id
            || parents_with_children.contains(&row.id)
            || !is_actionable_kind(&row.kind)
            || CLOSED_STATUSES.contains(&row.status.as_str())
        {
            continue;
        }
        if row.scope_state != "approved" {
            issues.push(format!(
                "{} is quarantined in scope_state={}; user review is required before execution",
                row.public_id, row.scope_state
            ));
            continue;
        }
        let weight = row.weight as u8;
        if weight > 1 && row.indivisible_reason.as_deref().is_none_or(str::is_empty) {
            issues.push(format!(
                "{} is a weight-{weight} leaf and must be decomposed by {} before it can be scheduled",
                row.public_id,
                row.created_by.as_deref().unwrap_or("its creating agent")
            ));
            continue;
        }
        let milestone_id = effective_milestones.get(&row.id).copied().flatten();
        let milestone_rank = milestone_id
            .and_then(|id| milestone_ranks.get(&id).copied())
            .unwrap_or(unmilestoned_rank);
        let expected_seconds =
            unit_prior_seconds * if weight == 0 { 1.0 } else { f64::from(weight) };
        let effort = efforts.get(&row.id);
        let observed_ratio = effort
            .map(|value| value.active_seconds as f64 / expected_seconds.max(1.0))
            .unwrap_or(0.0);
        let spawn_inflation = effort.map_or(0.0, |value| value.spawned_items as f64 * 0.15);
        let risk_multiplier = observed_ratio.clamp(1.0, 3.0) + spawn_inflation.min(1.5);
        if weight == 0 {
            issues.push(format!(
                "{} is unweighted; the {:.0}s empirical unit prior is used until it is estimated",
                row.public_id, unit_prior_seconds
            ));
        }
        tasks.push(SchedulableTask {
            id: row.id,
            public_id: row.public_id.clone(),
            title: row.title.clone(),
            milestone_id,
            milestone_rank,
            priority: row.priority,
            weight,
            percent_complete: u8::try_from(row.claimed_percent).unwrap_or(0).min(100),
            dependencies: Vec::new(),
            expected_seconds,
            risk_multiplier,
            claimed_by: row.claimed_by.clone(),
            blocked: false,
        });
    }

    let task_ids: HashSet<i64> = tasks.iter().map(|task| task.id).collect();
    for (pre, post) in &edges {
        if let Some(task) = tasks.iter_mut().find(|task| task.id == *post) {
            if task_ids.contains(pre) {
                task.dependencies.push(*pre);
            } else if by_id
                .get(pre)
                .is_some_and(|dependency| !CLOSED_STATUSES.contains(&dependency.status.as_str()))
            {
                task.blocked = true;
                issues.push(format!(
                    "{} has an unavailable prerequisite {}; decompose/approve/estimate it before rescheduling",
                    task.public_id,
                    by_id.get(pre).map_or("outside the executable projection", |row| row.public_id.as_str())
                ));
            }
        }
    }
    for task in &mut tasks {
        task.dependencies.sort_unstable();
        task.dependencies.dedup();
    }
    tasks.sort_by_key(|task| task.id);

    let incumbent_ids = agent_id.map_or_else(Vec::new, |agent| {
        tasks
            .iter()
            .filter(|task| task.claimed_by.as_deref() == Some(agent))
            .map(|task| task.id)
            .collect()
    });
    if incumbent_ids.len() > 1 {
        issues.push(format!(
            "agent {} has {} active claims; WIP=1 requires releasing all but the incumbent",
            agent_id.unwrap_or("unknown"),
            incumbent_ids.len()
        ));
    }

    #[derive(Serialize)]
    struct RevisionInput<'a> {
        epic_id: i64,
        tasks: &'a [SchedulableTask],
        issues: &'a [String],
        unit_prior_seconds: f64,
    }
    let bytes = serde_json::to_vec(&RevisionInput {
        epic_id: epic.id,
        tasks: &tasks,
        issues: &issues,
        unit_prior_seconds,
    })
    .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let input_revision = format!("{:x}", Sha256::digest(bytes));
    let current_version: i64 =
        sqlx::query_scalar("SELECT schedule_version FROM work_items WHERE id = $1")
            .bind(epic.id)
            .fetch_one(pool)
            .await?;
    if current_version != epic.schedule_version {
        return Err(sqlx::Error::Protocol(
            "epic changed while its schedule projection was being loaded; retry scheduling"
                .to_string(),
        ));
    }
    Ok(ScheduleProjection {
        input_version: epic.schedule_version,
        epic,
        input_revision,
        unit_prior_seconds,
        tasks,
        issues,
        incumbent_ids,
    })
}

pub async fn persist_schedule_revision(
    pool: &PgPool,
    epic_id: i64,
    input_version: i64,
    input_revision: &str,
    policy: &str,
    plan: &SchedulePlan,
    reason: &str,
    created_by: Option<&str>,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "WITH inserted AS (
           INSERT INTO scheduler_revisions
              (epic_id, input_version, input_revision, policy, algorithm, objective, schedule, reason, created_by)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
           ON CONFLICT (epic_id, input_version, input_revision, policy) DO NOTHING
           RETURNING id
         )
         SELECT id FROM inserted
         UNION ALL
         SELECT id FROM scheduler_revisions
          WHERE epic_id = $1 AND input_version = $2
            AND input_revision = $3 AND policy = $4
         LIMIT 1",
    )
    .bind(epic_id)
    .bind(input_version)
    .bind(input_revision)
    .bind(policy)
    .bind(&plan.algorithm)
    .bind(sqlx::types::Json(&plan.objective))
    .bind(sqlx::types::Json(plan))
    .bind(reason)
    .bind(created_by)
    .fetch_one(pool)
    .await
}
