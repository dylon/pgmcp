//! PostgreSQL projection/persistence layer for the sibling scheduler API.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use super::{WorkItemOpError, WorkItemRow, allocate_board_position_in_tx, get_work_item_subtree};
use crate::scheduler::{BlockedTask, PrerequisiteBlocker, SchedulableTask, SchedulePlan};
use crate::tracker::status::WorkItemStatus;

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
    pub blocked_tasks: Vec<BlockedTask>,
    pub issues: Vec<String>,
    pub incumbent_ids: Vec<i64>,
}

#[derive(Debug, sqlx::FromRow)]
struct EffortAggregate {
    item_id: i64,
    active_seconds: i64,
    spawned_items: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct ProjectionEdge {
    pre: i64,
    post: i64,
    satisfaction_gate: String,
    prerequisite_public_id: String,
    prerequisite_status: String,
}

fn gate_satisfied(gate: &str, status: &str) -> bool {
    match gate {
        "verified" => status == "verified",
        "claimed_done" => matches!(status, "claimed_done" | "verifying" | "verified"),
        _ => false,
    }
}

const CLOSED_STATUSES: &[&str] = &[
    "claimed_done",
    "verifying",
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

    // The dependent belongs to this epic; the prerequisite may belong to any
    // epic or project. This is the cross-epic projection boundary.
    let edges: Vec<ProjectionEdge> = sqlx::query_as(
        "WITH RECURSIVE subtree AS (
           SELECT id FROM work_items WHERE id = $1
           UNION ALL SELECT child.id FROM work_items child
             JOIN subtree ON child.parent_id = subtree.id
         ), edges AS (
           SELECT to_item_id AS pre, from_item_id AS post, satisfaction_gate
             FROM item_relations WHERE relation_type = 'depends_on'
           UNION ALL
           SELECT from_item_id AS pre, to_item_id AS post, satisfaction_gate
             FROM item_relations WHERE relation_type = 'blocks'
         )
         SELECT e.pre, e.post, e.satisfaction_gate,
                prerequisite.public_id AS prerequisite_public_id,
                prerequisite.status AS prerequisite_status
         FROM edges e JOIN subtree dependent ON dependent.id = e.post
         JOIN work_items prerequisite ON prerequisite.id = e.pre",
    )
    .bind(epic.id)
    .fetch_all(pool)
    .await?;
    let mut issues = Vec::new();
    let mut tasks = Vec::new();
    let mut blocked_tasks = Vec::new();
    let projection_time = chrono::Utc::now();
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
        let status = WorkItemStatus::parse(&row.status);
        if status.is_none_or(|status| !status.is_executable()) {
            if matches!(
                status,
                Some(WorkItemStatus::Blocked | WorkItemStatus::Triage)
            ) {
                let reason = if status == Some(WorkItemStatus::Blocked) {
                    "status_blocked"
                } else {
                    "triage_confirmation_required"
                };
                blocked_tasks.push(BlockedTask {
                    public_id: row.public_id.clone(),
                    title: row.title.clone(),
                    reason: reason.to_string(),
                    blockers: Vec::new(),
                });
                issues.push(format!(
                    "{} is unavailable because lifecycle status '{}' is not executable",
                    row.public_id, row.status
                ));
            }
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
        let owner_available = row.claimed_by.as_deref().is_none_or(|owner| {
            Some(owner) == agent_id
                || row
                    .lease_expires_at
                    .is_some_and(|expires| expires < projection_time)
        });
        if !owner_available {
            blocked_tasks.push(BlockedTask {
                public_id: row.public_id.clone(),
                title: row.title.clone(),
                reason: "active_claim".to_string(),
                blockers: Vec::new(),
            });
            issues.push(format!(
                "{} is unavailable while its lease is held by {}",
                row.public_id,
                row.claimed_by.as_deref().unwrap_or("another agent")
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
            board_position: row.board_position,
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
    let mut blockers = HashMap::<i64, Vec<PrerequisiteBlocker>>::new();
    for edge in &edges {
        if let Some(task) = tasks.iter_mut().find(|task| task.id == edge.post) {
            if task_ids.contains(&edge.pre) {
                task.dependencies.push(edge.pre);
            } else if !gate_satisfied(&edge.satisfaction_gate, &edge.prerequisite_status) {
                task.blocked = true;
                blockers
                    .entry(task.id)
                    .or_default()
                    .push(PrerequisiteBlocker {
                        public_id: edge.prerequisite_public_id.clone(),
                        status: edge.prerequisite_status.clone(),
                        satisfaction_gate: edge.satisfaction_gate.clone(),
                        external: !by_id.contains_key(&edge.pre),
                    });
                issues.push(format!(
                    "{} waits for prerequisite {} to reach {} (currently {})",
                    task.public_id,
                    edge.prerequisite_public_id,
                    edge.satisfaction_gate,
                    edge.prerequisite_status,
                ));
            }
        }
    }
    // If A is externally blocked and B depends on A, both stay visible in the
    // structured blocked list while unrelated ready work remains schedulable.
    loop {
        let blocked_ids: HashSet<i64> = blockers.keys().copied().collect();
        let additions: Vec<(i64, PrerequisiteBlocker)> = tasks
            .iter()
            .filter(|task| !blockers.contains_key(&task.id))
            .filter_map(|task| {
                let dep = task
                    .dependencies
                    .iter()
                    .find(|dep| blocked_ids.contains(dep))?;
                let label = tasks
                    .iter()
                    .find(|candidate| candidate.id == *dep)
                    .map_or_else(|| dep.to_string(), |candidate| candidate.public_id.clone());
                Some((
                    task.id,
                    PrerequisiteBlocker {
                        public_id: label,
                        status: "blocked".to_string(),
                        satisfaction_gate: "runnable".to_string(),
                        external: false,
                    },
                ))
            })
            .collect();
        if additions.is_empty() {
            break;
        }
        for (id, blocker) in additions {
            blockers.entry(id).or_default().push(blocker);
        }
    }
    for task in &mut tasks {
        task.dependencies.sort_unstable();
        task.dependencies.dedup();
    }
    tasks.retain(|task| {
        if let Some(task_blockers) = blockers.remove(&task.id) {
            blocked_tasks.push(BlockedTask {
                public_id: task.public_id.clone(),
                title: task.title.clone(),
                reason: "unresolved_prerequisite".to_string(),
                blockers: task_blockers,
            });
            false
        } else {
            true
        }
    });
    let runnable_ids: HashSet<i64> = tasks.iter().map(|task| task.id).collect();
    for task in &mut tasks {
        task.dependencies.retain(|dep| runnable_ids.contains(dep));
        task.blocked = false;
    }
    tasks.sort_by_key(|task| task.id);
    blocked_tasks.sort_by(|a, b| a.public_id.cmp(&b.public_id));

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
        blocked_tasks: &'a [BlockedTask],
        issues: &'a [String],
        unit_prior_seconds: f64,
    }
    let bytes = serde_json::to_vec(&RevisionInput {
        epic_id: epic.id,
        tasks: &tasks,
        blocked_tasks: &blocked_tasks,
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
        blocked_tasks,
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

#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
pub struct TransferProposalRow {
    pub id: i64,
    pub item_id: i64,
    pub source_epic_id: i64,
    pub target_epic_id: i64,
    pub old_parent_id: Option<i64>,
    pub new_parent_id: i64,
    pub source_version: i64,
    pub target_version: i64,
    #[serde(skip_serializing)]
    pub snapshot_text: String,
    pub snapshot_sha256: String,
    pub requested_by: String,
    pub rationale: String,
    pub impact: String,
    pub checkpoint_note: Option<String>,
    pub status: String,
    pub reviewed_by: Option<String>,
    pub approval_client_fingerprint: Option<String>,
    pub approval_session_id: Option<String>,
    pub approval_request_nonce: Option<Uuid>,
    pub review_reason: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub reviewed_at: Option<chrono::DateTime<chrono::Utc>>,
}

const TRANSFER_COLS: &str = "id, item_id, source_epic_id, target_epic_id,
    old_parent_id, new_parent_id, source_version, target_version,
    snapshot::text AS snapshot_text, snapshot_sha256, requested_by, rationale,
    impact, checkpoint_note, status, reviewed_by, approval_client_fingerprint,
    approval_session_id, approval_request_nonce, review_reason, created_at,
    expires_at, reviewed_at";

#[derive(Debug, Clone, Serialize)]
pub struct TransferProposalResult {
    pub proposal: Option<TransferProposalRow>,
    pub item_count: i64,
    pub active_items: i64,
    pub source_epic_id: i64,
    pub target_epic_id: i64,
    pub snapshot_sha256: String,
    pub dry_run: bool,
}

/// Create an immutable, expiring snapshot for a cross-epic move. The proposal
/// is not authority: only a later direct trusted-client elicitation or the
/// authenticated operator route can consume it.
pub async fn create_transfer_proposal(
    pool: &PgPool,
    item_id: i64,
    source_epic_id: i64,
    target_epic_id: i64,
    new_parent_id: i64,
    requested_by: &str,
    rationale: &str,
    impact: &str,
    checkpoint_note: Option<&str>,
    dry_run: bool,
) -> Result<TransferProposalResult, WorkItemOpError> {
    if requested_by.trim().is_empty() || rationale.trim().is_empty() || impact.trim().is_empty() {
        return Err(WorkItemOpError::Planning(
            "requested_by, rationale, and impact must be non-empty".to_string(),
        ));
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(5784677197885690434)")
        .execute(&mut *tx)
        .await?;
    let source: (Option<i32>, String, Option<i64>) = sqlx::query_as(
        "SELECT project_id, kind, parent_id
         FROM work_items WHERE id = $1 FOR UPDATE",
    )
    .bind(item_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(WorkItemOpError::NotFound)?;
    if source.1 == "epic" {
        return Err(WorkItemOpError::Planning(
            "nested epic transfer is not supported".to_string(),
        ));
    }
    let actual_source_epic: Option<i64> = sqlx::query_scalar(
        "WITH RECURSIVE lineage AS (
           SELECT id, parent_id, kind, 0 AS depth, ARRAY[id] AS path
             FROM work_items WHERE id = $1
           UNION ALL SELECT parent.id, parent.parent_id, parent.kind, child.depth + 1,
                            child.path || parent.id
             FROM work_items parent JOIN lineage child ON parent.id = child.parent_id
             WHERE NOT parent.id = ANY(child.path)
         ) SELECT id FROM lineage WHERE kind = 'epic' ORDER BY depth LIMIT 1",
    )
    .bind(item_id)
    .fetch_optional(&mut *tx)
    .await?;
    let actual_target_epic: Option<i64> = sqlx::query_scalar(
        "WITH RECURSIVE lineage AS (
           SELECT id, parent_id, kind, 0 AS depth, ARRAY[id] AS path
             FROM work_items WHERE id = $1
           UNION ALL SELECT parent.id, parent.parent_id, parent.kind, child.depth + 1,
                            child.path || parent.id
             FROM work_items parent JOIN lineage child ON parent.id = child.parent_id
             WHERE NOT parent.id = ANY(child.path)
         ) SELECT id FROM lineage WHERE kind = 'epic' ORDER BY depth LIMIT 1",
    )
    .bind(new_parent_id)
    .fetch_optional(&mut *tx)
    .await?;
    if actual_source_epic != Some(source_epic_id) || actual_target_epic != Some(target_epic_id) {
        return Err(WorkItemOpError::Planning(
            "source_epic_id or target_epic_id does not match the current hierarchy".to_string(),
        ));
    }
    if source_epic_id == target_epic_id {
        return Err(WorkItemOpError::Planning(
            "same-epic moves must use the governed reparent operation".to_string(),
        ));
    }
    let (contains_nested_epic, target_inside_subtree): (bool, bool) = sqlx::query_as(
        "WITH RECURSIVE subtree AS (
           SELECT id, ARRAY[id] AS path FROM work_items WHERE id = $1
           UNION ALL SELECT child.id, subtree.path || child.id
             FROM work_items child JOIN subtree ON child.parent_id = subtree.id
             WHERE NOT child.id = ANY(subtree.path)
         ) SELECT
           EXISTS (SELECT 1 FROM subtree JOIN work_items w USING (id)
                   WHERE subtree.id <> $1 AND w.kind = 'epic'),
           EXISTS (SELECT 1 FROM subtree WHERE id = $2)",
    )
    .bind(item_id)
    .bind(new_parent_id)
    .fetch_one(&mut *tx)
    .await?;
    if contains_nested_epic {
        return Err(WorkItemOpError::Planning(
            "transfer subtree contains a nested epic; epic ownership boundaries cannot move inside a task transfer"
                .to_string(),
        ));
    }
    if target_inside_subtree {
        return Err(WorkItemOpError::Planning(
            "transfer target is inside the moved subtree and would create a hierarchy cycle"
                .to_string(),
        ));
    }
    let source_version: i64 =
        sqlx::query_scalar("SELECT schedule_version FROM work_items WHERE id = $1 FOR UPDATE")
            .bind(source_epic_id)
            .fetch_one(&mut *tx)
            .await?;
    let (target_project, target_version): (Option<i32>, i64) = sqlx::query_as(
        "SELECT project_id, schedule_version FROM work_items WHERE id = $1 FOR UPDATE",
    )
    .bind(target_epic_id)
    .fetch_one(&mut *tx)
    .await?;
    let parent_project: Option<i32> =
        sqlx::query_scalar("SELECT project_id FROM work_items WHERE id = $1")
            .bind(new_parent_id)
            .fetch_one(&mut *tx)
            .await?;
    if source.0 != target_project || source.0 != parent_project {
        return Err(WorkItemOpError::Planning(
            "cross-epic transfer is limited to epics in the same project".to_string(),
        ));
    }
    let (item_count, active_count): (i64, i64) = sqlx::query_as(
        "WITH RECURSIVE subtree AS (
           SELECT id FROM work_items WHERE id = $1
           UNION ALL SELECT child.id FROM work_items child
             JOIN subtree ON child.parent_id = subtree.id
         ) SELECT COUNT(*)::bigint,
                  COUNT(*) FILTER (WHERE w.status = 'in_progress'
                    OR (w.claimed_by IS NOT NULL AND w.lease_expires_at >= NOW()))::bigint
           FROM work_items w JOIN subtree s ON s.id = w.id",
    )
    .bind(item_id)
    .fetch_one(&mut *tx)
    .await?;
    if active_count > 0 && checkpoint_note.is_none_or(|note| note.trim().is_empty()) {
        return Err(WorkItemOpError::Planning(
            "transferring active work requires a non-empty checkpoint_note".to_string(),
        ));
    }
    let snapshot_text: String = sqlx::query_scalar(
        "WITH RECURSIVE subtree AS (
           SELECT id FROM work_items WHERE id = $1
           UNION ALL SELECT child.id FROM work_items child
             JOIN subtree ON child.parent_id = subtree.id
         ) SELECT jsonb_build_object(
             'item_id', $1, 'source_epic_id', $2, 'target_epic_id', $3,
             'new_parent_id', $4, 'source_version', $5, 'target_version', $6,
             'subtree', COALESCE(jsonb_agg(jsonb_build_object(
               'id', w.id, 'public_id', w.public_id, 'parent_id', w.parent_id,
               'status', w.status, 'milestone_id', w.milestone_id,
               'board_position', w.board_position) ORDER BY w.id), '[]'::jsonb)
           )::text FROM work_items w JOIN subtree s ON s.id = w.id",
    )
    .bind(item_id)
    .bind(source_epic_id)
    .bind(target_epic_id)
    .bind(new_parent_id)
    .bind(source_version)
    .bind(target_version)
    .fetch_one(&mut *tx)
    .await?;
    let digest = format!("{:x}", Sha256::digest(snapshot_text.as_bytes()));
    if dry_run {
        tx.rollback().await?;
        return Ok(TransferProposalResult {
            proposal: None,
            item_count,
            active_items: active_count,
            source_epic_id,
            target_epic_id,
            snapshot_sha256: digest,
            dry_run: true,
        });
    }
    let proposal = sqlx::query_as::<_, TransferProposalRow>(sqlx::AssertSqlSafe(format!(
        "INSERT INTO work_item_transfer_proposals
          (item_id, source_epic_id, target_epic_id, old_parent_id, new_parent_id,
           source_version, target_version, snapshot, snapshot_sha256, requested_by,
           rationale, impact, checkpoint_note)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8::jsonb,$9,$10,$11,$12,$13)
         RETURNING {TRANSFER_COLS}"
    )))
    .bind(item_id)
    .bind(source_epic_id)
    .bind(target_epic_id)
    .bind(source.2)
    .bind(new_parent_id)
    .bind(source_version)
    .bind(target_version)
    .bind(snapshot_text)
    .bind(&digest)
    .bind(requested_by.trim())
    .bind(rationale.trim())
    .bind(impact.trim())
    .bind(checkpoint_note.map(str::trim))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(TransferProposalResult {
        proposal: Some(proposal),
        item_count,
        active_items: active_count,
        source_epic_id,
        target_epic_id,
        snapshot_sha256: digest,
        dry_run: false,
    })
}

pub async fn get_transfer_proposal(
    pool: &PgPool,
    proposal_id: i64,
) -> Result<Option<TransferProposalRow>, sqlx::Error> {
    sqlx::query_as::<_, TransferProposalRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {TRANSFER_COLS} FROM work_item_transfer_proposals WHERE id = $1"
    )))
    .bind(proposal_id)
    .fetch_optional(pool)
    .await
}

#[derive(Debug, Clone)]
pub struct TransferApproval<'a> {
    pub reviewed_by: &'a str,
    pub client_fingerprint: &'a str,
    pub session_id: Option<&'a str>,
    pub request_nonce: Uuid,
    pub reason: Option<&'a str>,
}

/// Consume one proposal exactly once. Epic version locks make the immutable
/// snapshot check and hierarchy mutation atomic with concurrent scheduler
/// inputs. No agent-supplied approval value reaches this function.
pub async fn approve_transfer_proposal(
    pool: &PgPool,
    proposal_id: i64,
    approval: TransferApproval<'_>,
) -> Result<TransferProposalRow, WorkItemOpError> {
    approve_transfer_proposal_with_audit(pool, proposal_id, approval, None).await
}

/// Operator variant that commits the closed-vocabulary web audit row in the
/// same transaction as proposal consumption and hierarchy migration.
pub async fn approve_transfer_proposal_with_audit(
    pool: &PgPool,
    proposal_id: i64,
    approval: TransferApproval<'_>,
    audit: Option<&crate::api::audit::AuditEntry>,
) -> Result<TransferProposalRow, WorkItemOpError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(5784677197885690434)")
        .execute(&mut *tx)
        .await?;
    let proposal = sqlx::query_as::<_, TransferProposalRow>(sqlx::AssertSqlSafe(format!(
        "SELECT {TRANSFER_COLS} FROM work_item_transfer_proposals WHERE id = $1 FOR UPDATE"
    )))
    .bind(proposal_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(WorkItemOpError::Planning(
        "transfer proposal not found".to_string(),
    ))?;
    if proposal.status != "proposed" {
        return Err(WorkItemOpError::Planning(format!(
            "transfer proposal is already {} and cannot be reused",
            proposal.status
        )));
    }
    if proposal.expires_at <= chrono::Utc::now() {
        sqlx::query(
            "UPDATE work_item_transfer_proposals
             SET status = 'expired', reviewed_at = NOW() WHERE id = $1",
        )
        .bind(proposal.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(WorkItemOpError::Planning(
            "transfer proposal expired; create a fresh immutable snapshot".to_string(),
        ));
    }
    let snapshot_digest = format!("{:x}", Sha256::digest(proposal.snapshot_text.as_bytes()));
    if snapshot_digest != proposal.snapshot_sha256 {
        sqlx::query(
            "UPDATE work_item_transfer_proposals
             SET status = 'stale', reviewed_at = NOW() WHERE id = $1",
        )
        .bind(proposal.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(WorkItemOpError::Planning(
            "transfer proposal snapshot failed its SHA-256 integrity check".to_string(),
        ));
    }
    let versions: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, schedule_version FROM work_items WHERE id = ANY($1)
         ORDER BY id FOR UPDATE",
    )
    .bind(vec![proposal.source_epic_id, proposal.target_epic_id])
    .fetch_all(&mut *tx)
    .await?;
    let source_current = versions
        .iter()
        .find(|(id, _)| *id == proposal.source_epic_id)
        .map(|(_, version)| *version);
    let target_current = versions
        .iter()
        .find(|(id, _)| *id == proposal.target_epic_id)
        .map(|(_, version)| *version);
    if source_current != Some(proposal.source_version)
        || target_current != Some(proposal.target_version)
    {
        sqlx::query(
            "UPDATE work_item_transfer_proposals
             SET status = 'stale', reviewed_at = NOW() WHERE id = $1",
        )
        .bind(proposal.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(WorkItemOpError::Planning(
            "transfer proposal is stale because a source or target epic changed".to_string(),
        ));
    }
    let current_parent: Option<i64> =
        sqlx::query_scalar("SELECT parent_id FROM work_items WHERE id = $1 FOR UPDATE")
            .bind(proposal.item_id)
            .fetch_one(&mut *tx)
            .await?;
    if current_parent != proposal.old_parent_id {
        sqlx::query(
            "UPDATE work_item_transfer_proposals
             SET status = 'stale', reviewed_at = NOW() WHERE id = $1",
        )
        .bind(proposal.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(WorkItemOpError::Planning(
            "transfer proposal is stale because the item parent changed".to_string(),
        ));
    }
    let target_position =
        allocate_board_position_in_tx(&mut tx, Some(proposal.new_parent_id), None).await?;
    sqlx::query(
        "UPDATE work_items SET parent_id = $2,
           root_id = (SELECT COALESCE(root_id, id) FROM work_items WHERE id = $2),
           board_position = $3, updated_at = NOW() WHERE id = $1",
    )
    .bind(proposal.item_id)
    .bind(proposal.new_parent_id)
    .bind(target_position)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "WITH RECURSIVE moved AS (
           SELECT id, COALESCE(root_id, id) AS new_root FROM work_items WHERE id = $1
           UNION ALL SELECT child.id, moved.new_root FROM work_items child
             JOIN moved ON child.parent_id = moved.id
         ) UPDATE work_items w SET root_id = moved.new_root, updated_at = NOW()
           FROM moved WHERE w.id = moved.id AND w.id <> $1",
    )
    .bind(proposal.item_id)
    .execute(&mut *tx)
    .await?;
    // Milestones are epic-local. Preserve assignments to milestones in the
    // target epic and clear every source-epic assignment in the moved subtree.
    sqlx::query(
        "WITH RECURSIVE moved AS (
           SELECT id FROM work_items WHERE id = $1
           UNION ALL SELECT child.id FROM work_items child JOIN moved ON child.parent_id = moved.id
         ), target AS (
           SELECT id FROM work_items WHERE id = $2
           UNION ALL SELECT child.id FROM work_items child JOIN target ON child.parent_id = target.id
         ) UPDATE work_items w SET milestone_id = NULL, updated_at = NOW()
           WHERE w.id IN (SELECT id FROM moved) AND w.milestone_id IS NOT NULL
             AND w.milestone_id NOT IN (SELECT id FROM target)",
    )
    .bind(proposal.item_id)
    .bind(proposal.target_epic_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO work_item_reparent_history
          (item_id, old_parent_id, new_parent_id, phase, changed_by,
           rationale, impact, checkpoint_note, proposal_id)
         VALUES ($1,$2,$3,'transfer',$4,$5,$6,$7,$8)",
    )
    .bind(proposal.item_id)
    .bind(proposal.old_parent_id)
    .bind(proposal.new_parent_id)
    .bind(approval.reviewed_by)
    .bind(&proposal.rationale)
    .bind(&proposal.impact)
    .bind(&proposal.checkpoint_note)
    .bind(proposal.id)
    .execute(&mut *tx)
    .await?;
    let updated = sqlx::query_as::<_, TransferProposalRow>(sqlx::AssertSqlSafe(format!(
        "UPDATE work_item_transfer_proposals SET status = 'approved', reviewed_by = $2,
           approval_client_fingerprint = $3, approval_session_id = $4,
           approval_request_nonce = $5, review_reason = $6,
           reviewed_at = NOW() WHERE id = $1 RETURNING {TRANSFER_COLS}"
    )))
    .bind(proposal.id)
    .bind(approval.reviewed_by)
    .bind(approval.client_fingerprint)
    .bind(approval.session_id)
    .bind(approval.request_nonce)
    .bind(approval.reason.map(str::trim))
    .fetch_one(&mut *tx)
    .await?;
    if let Some(entry) = audit {
        crate::api::audit::audit_write_tx(&mut tx, entry).await?;
    }
    tx.commit().await?;
    Ok(updated)
}

pub async fn reject_transfer_proposal(
    pool: &PgPool,
    proposal_id: i64,
    reviewed_by: &str,
    client_fingerprint: &str,
    session_id: Option<&str>,
    request_nonce: Uuid,
    reason: Option<&str>,
) -> Result<TransferProposalRow, WorkItemOpError> {
    let row = sqlx::query_as::<_, TransferProposalRow>(sqlx::AssertSqlSafe(format!(
        "UPDATE work_item_transfer_proposals SET status = 'rejected', reviewed_by = $2,
         approval_client_fingerprint = $3, approval_session_id = $4,
         approval_request_nonce = $5, review_reason = $6, reviewed_at = NOW()
         WHERE id = $1 AND status = 'proposed' AND expires_at > NOW()
         RETURNING {TRANSFER_COLS}"
    )))
    .bind(proposal_id)
    .bind(reviewed_by)
    .bind(client_fingerprint)
    .bind(session_id)
    .bind(request_nonce)
    .bind(reason.map(str::trim))
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        WorkItemOpError::Planning("proposal is missing, expired, or already consumed".to_string())
    })?;
    Ok(row)
}

#[cfg(test)]
mod planner_v2_tests {
    use super::gate_satisfied;

    #[test]
    fn dependency_gate_truth_table_is_fail_closed() {
        assert!(gate_satisfied("verified", "verified"));
        assert!(!gate_satisfied("verified", "claimed_done"));
        for status in ["claimed_done", "verifying", "verified"] {
            assert!(gate_satisfied("claimed_done", status));
        }
        for status in ["deferred", "cancelled", "rejected", "pending"] {
            assert!(!gate_satisfied("verified", status));
            assert!(!gate_satisfied("claimed_done", status));
        }
        assert!(!gate_satisfied("unknown", "verified"));
    }
}
