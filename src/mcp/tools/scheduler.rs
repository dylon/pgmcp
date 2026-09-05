//! Sibling scheduling/governance API for the work-item tracker.

use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::context::SystemContext;
use crate::db::queries::{
    NewWorkItem, create_transfer_proposal, get_work_item, get_work_item_by_public_id,
    get_work_item_subtree, insert_work_item_in_tx, load_schedule_projection,
    nearest_effective_milestone_id, persist_schedule_revision,
};
use crate::mcp::server::{
    PortfolioPlanParams, SchedulerPlanParams, SchedulerRevisionListParams,
    ScopeChangeProposeParams, ScopeChangeReviewParams, WorkItemEffortRecordParams,
    WorkItemTransferProposeParams, WorkItemTransferReviewParams, WorkItemTreeRenderParams,
};
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err};
use crate::mcp::tools::work_items::{
    ensure_milestone_in_same_epic, gen_public_id, id_of_public, map_db_err, nearest_epic_id,
    nonblank, require_user_authorized,
};
use crate::scheduler::{SchedulePolicy, StickyContext, schedule};
use crate::tracker::weight::FibonacciWeight;

fn invalid(message: impl Into<String>) -> McpError {
    McpError::invalid_params(message.into(), None)
}

pub async fn tool_scheduler_plan(
    ctx: &SystemContext,
    params: SchedulerPlanParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;
    let epic = get_work_item_by_public_id(pool, params.epic_public_id.trim())
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| invalid(format!("no epic '{}'", params.epic_public_id)))?;
    if epic.kind != "epic" {
        return Err(invalid(format!(
            "scheduler_plan requires kind='epic'; '{}' is kind='{}'",
            epic.public_id, epic.kind
        )));
    }
    let policy_raw = params
        .policy
        .as_deref()
        .unwrap_or("milestone_priority")
        .trim();
    let policy = SchedulePolicy::parse(policy_raw).ok_or_else(|| {
        invalid("policy must be milestone_priority|shortest_remaining|critical_path|risk_adjusted_shortest|manual")
    })?;
    let agent_id = nonblank(&params.agent_id);
    let mut projection = load_schedule_projection(pool, epic, agent_id)
        .await
        .map_err(map_db_err)?;
    let material_improvement = params.material_improvement.unwrap_or(0.15);
    if !material_improvement.is_finite() || !(0.0..=1.0).contains(&material_improvement) {
        return Err(invalid(
            "material_improvement must be a finite fraction between 0 and 1 inclusive",
        ));
    }
    let current_task_id = match nonblank(&params.current_task_public_id) {
        Some(public_id) => {
            let agent_id = agent_id.ok_or_else(|| {
                invalid("agent_id is required when current_task_public_id is supplied")
            })?;
            let id = id_of_public(pool, public_id).await?;
            let Some(task) = projection.tasks.iter().find(|task| task.id == id) else {
                return Err(invalid(format!(
                    "current_task_public_id '{public_id}' is not an executable leaf in epic '{}'",
                    projection.epic.public_id
                )));
            };
            if task.claimed_by.as_deref() != Some(agent_id) {
                return Err(invalid(format!(
                    "current_task_public_id '{public_id}' is not actively claimed by agent '{agent_id}'"
                )));
            }
            Some(id)
        }
        None => projection.incumbent_ids.first().copied(),
    };
    let sticky = StickyContext {
        current_task_id,
        checkpointed: params.checkpointed.unwrap_or(false),
        material_improvement,
    };
    let mut plan = schedule(&projection.tasks, policy, &sticky)
        .map_err(|error| invalid(format!("epic is unschedulable: {error}")))?;
    plan.blocked_tasks = std::mem::take(&mut projection.blocked_tasks);
    plan.issues.append(&mut projection.issues);
    let reason = params
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("on-demand schedule/replan");
    let revision_id = if params.persist.unwrap_or(true) {
        Some(
            persist_schedule_revision(
                pool,
                projection.epic.id,
                projection.input_version,
                &projection.input_revision,
                policy.as_str(),
                &plan,
                reason,
                agent_id,
            )
            .await
            .map_err(map_db_err)?,
        )
    } else {
        None
    };
    json_result(&json!({
        "epic": {
            "public_id": projection.epic.public_id,
            "title": projection.epic.title,
            "percent_complete": projection.epic.claimed_percent,
        },
        "input_revision": projection.input_revision,
        "input_version": projection.input_version,
        "revision_id": revision_id,
        "unit_prior_seconds": projection.unit_prior_seconds,
        "plan": plan,
    }))
}

pub async fn tool_scheduler_revision_list(
    ctx: &SystemContext,
    params: SchedulerRevisionListParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;
    let epic = get_work_item_by_public_id(pool, params.epic_public_id.trim())
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| invalid(format!("no epic '{}'", params.epic_public_id)))?;
    if epic.kind != "epic" {
        return Err(invalid(format!(
            "scheduler_revision_list requires kind='epic'; '{}' is kind='{}'",
            epic.public_id, epic.kind
        )));
    }
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
             'revision_id', id, 'input_version', input_version,
             'input_revision', input_revision, 'policy', policy,
             'algorithm', algorithm, 'objective', objective, 'schedule', schedule,
             'reason', reason, 'created_by', created_by, 'created_at', created_at)
         FROM scheduler_revisions WHERE epic_id = $1 ORDER BY id DESC LIMIT $2",
    )
    .bind(epic.id)
    .bind(params.limit.unwrap_or(20).clamp(1, 200))
    .fetch_all(pool)
    .await
    .map_err(map_db_err)?;
    json_result(&rows)
}

pub async fn tool_work_item_effort_record(
    ctx: &SystemContext,
    params: WorkItemEffortRecordParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    if params.active_seconds < 0 {
        return Err(invalid("active_seconds must be non-negative"));
    }
    let agent_id = params.agent_id.trim();
    if agent_id.is_empty() {
        return Err(invalid("agent_id must be non-empty"));
    }
    let spawned = params.spawned_items.unwrap_or(0);
    if spawned < 0 {
        return Err(invalid("spawned_items must be non-negative"));
    }
    let pool = pool_or_err(ctx)?;
    let id = id_of_public(pool, &params.public_id).await?;
    let mut tx = pool.begin().await.map_err(map_db_err)?;
    sqlx::query(
        "INSERT INTO work_item_effort_observations
            (item_id, agent_id, source, active_seconds, spawned_items, detail)
         VALUES ($1, $2, 'manual', $3, $4, $5)",
    )
    .bind(id)
    .bind(agent_id)
    .bind(params.active_seconds)
    .bind(spawned)
    .bind(params.detail.unwrap_or_else(|| json!({})))
    .execute(&mut *tx)
    .await
    .map_err(map_db_err)?;
    let current = sqlx::query_as::<_, (f32, i64)>(
        "SELECT weight, estimate_revision FROM work_items WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_db_err)?;
    let (observed, total_spawned): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(active_seconds), 0)::bigint,
                COALESCE(SUM(spawned_items), 0)::bigint
         FROM work_item_effort_observations WHERE item_id = $1",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(map_db_err)?;
    let unit_prior = crate::db::queries::empirical_unit_prior_seconds(pool)
        .await
        .map_err(map_db_err)?;
    let raw_units = ((observed as f64 / unit_prior).ceil() as u32)
        .saturating_add(u32::try_from(total_spawned).unwrap_or(u32::MAX));
    let suggested = FibonacciWeight::ceiling(raw_units.max(1));
    let old = FibonacciWeight::from_f32(current.0).unwrap_or_default();
    let has_effort_evidence = observed > 0 || total_spawned > 0;
    let reestimated = has_effort_evidence && suggested > old;
    let estimate_overflow = raw_units > u32::from(FibonacciWeight::MAX.get());
    if reestimated {
        let revision = current.1 + 1;
        sqlx::query(
            "UPDATE work_items SET weight = $2, estimate_revision = $3,
                    estimate_updated_at = NOW(), updated_at = NOW() WHERE id = $1",
        )
        .bind(id)
        .bind(f32::from(suggested.get()))
        .bind(revision)
        .execute(&mut *tx)
        .await
        .map_err(map_db_err)?;
        sqlx::query(
            "INSERT INTO work_item_estimate_history
                (item_id, revision, previous_weight, new_weight, reason, source, changed_by)
             VALUES ($1, $2, $3, $4, $5, 'telemetry', $6)",
        )
        .bind(id)
        .bind(revision)
        .bind(current.0)
        .bind(f32::from(suggested.get()))
        .bind(format!(
            "observed {observed}s active effort and {total_spawned} spawned items"
        ))
        .bind(agent_id)
        .execute(&mut *tx)
        .await
        .map_err(map_db_err)?;
    }
    tx.commit().await.map_err(map_db_err)?;
    let row = get_work_item(pool, id)
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| invalid("work item disappeared"))?;
    let decomposition_required = row.weight > 1.0 && row.indivisible_reason.is_none();
    json_result(&json!({
        "item": row,
        "observed_active_seconds": observed,
        "observed_spawned_items": total_spawned,
        "unit_prior_seconds": unit_prior,
        "estimated_raw_units": raw_units,
        "estimate_overflow": estimate_overflow,
        "reestimated": reestimated,
        "decomposition_required": decomposition_required,
        "reschedule_required": reestimated || spawned > 0,
    }))
}

pub async fn tool_scope_change_propose(
    ctx: &SystemContext,
    params: ScopeChangeProposeParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;
    let epic = get_work_item_by_public_id(pool, params.epic_public_id.trim())
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| invalid("epic not found"))?;
    if epic.kind != "epic" {
        return Err(invalid("scope changes must target an epic"));
    }
    let title = params.title.trim();
    let rationale = params.rationale.trim();
    let impact = params.impact.trim();
    if title.is_empty()
        || rationale.is_empty()
        || impact.is_empty()
        || params.requested_by.trim().is_empty()
    {
        return Err(invalid(
            "title, rationale, impact, and requested_by must be non-empty",
        ));
    }
    let weight = params.weight.unwrap_or(0.0);
    FibonacciWeight::from_f32(weight)
        .ok_or_else(|| invalid("weight must be Fibonacci (0 through 89)"))?;
    let priority = params.priority.unwrap_or(0);
    if !(0..=100).contains(&priority) {
        return Err(invalid("priority must be between 0 and 100"));
    }
    let milestone_id = match nonblank(&params.milestone_public_id) {
        None => None,
        Some(public_id) => {
            let milestone = get_work_item_by_public_id(pool, public_id)
                .await
                .map_err(map_db_err)?
                .ok_or_else(|| invalid("milestone not found"))?;
            if milestone.kind != "milestone" {
                return Err(invalid("milestone_public_id must identify a milestone"));
            }
            Some(milestone.id)
        }
    };
    ensure_milestone_in_same_epic(pool, epic.id, milestone_id).await?;
    let public_id = nonblank(&params.public_id)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| gen_public_id(title));
    let mut tx = pool.begin().await.map_err(map_db_err)?;
    let item_id = insert_work_item_in_tx(
        &mut tx,
        &NewWorkItem {
            public_id: &public_id,
            parent_id: Some(epic.id),
            project_id: epic.project_id,
            kind: "task",
            title,
            body: nonblank(&params.body),
            priority,
            weight,
            milestone_id,
            scope_state: "proposed",
            scope_classification: "scope_change",
            scope_rationale: Some(rationale),
            origin: "agent_write",
            created_by: Some(params.requested_by.trim()),
            ..Default::default()
        },
    )
    .await
    .map_err(map_db_err)?;
    let completion_commit_required = epic.project_id.is_some();
    sqlx::query("UPDATE work_items SET completion_commit_required = $2 WHERE id = $1")
        .bind(item_id)
        .bind(completion_commit_required)
        .execute(&mut *tx)
        .await
        .map_err(map_db_err)?;
    if weight != 0.0 {
        sqlx::query(
            "INSERT INTO work_item_estimate_history
                (item_id, revision, previous_weight, new_weight, reason, source, changed_by)
             VALUES ($1, 0, 0.0, $2, 'initial estimate', 'agent', $3)",
        )
        .bind(item_id)
        .bind(weight)
        .bind(params.requested_by.trim())
        .execute(&mut *tx)
        .await
        .map_err(map_db_err)?;
    }
    let proposal_id: i64 = sqlx::query_scalar(
        "INSERT INTO work_item_scope_proposals
            (epic_id, item_id, title, rationale, impact, requested_by)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(epic.id)
    .bind(item_id)
    .bind(title)
    .bind(rationale)
    .bind(impact)
    .bind(params.requested_by.trim())
    .fetch_one(&mut *tx)
    .await
    .map_err(map_db_err)?;
    tx.commit().await.map_err(map_db_err)?;
    json_result(&json!({
        "proposal_id": proposal_id,
        "task_public_id": public_id,
        "scope_state": "proposed",
        "claimable": false,
        "guidance": "Present this proposal to the user. Do not execute it until scope_change_review approves it.",
    }))
}

pub async fn tool_scope_change_review(
    ctx: &SystemContext,
    params: ScopeChangeReviewParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    require_user_authorized(params.user_authorized)?;
    let decision = params.decision.trim();
    if !matches!(decision, "approve" | "reject") {
        return Err(invalid("decision must be approve|reject"));
    }
    if params.reason.trim().is_empty() {
        return Err(invalid("reason must be non-empty"));
    }
    let state = if decision == "approve" {
        "approved"
    } else {
        "rejected"
    };
    let reviewer = nonblank(&params.reviewed_by).unwrap_or("user");
    let pool = pool_or_err(ctx)?;
    let mut tx = pool.begin().await.map_err(map_db_err)?;
    let item_id: i64 = sqlx::query_scalar(
        "UPDATE work_item_scope_proposals SET status = $2, reviewed_by = $3,
                review_reason = $4, reviewed_at = NOW()
         WHERE id = $1 AND status = 'proposed' RETURNING item_id",
    )
    .bind(params.proposal_id)
    .bind(state)
    .bind(reviewer)
    .bind(params.reason.trim())
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_db_err)?
    .flatten()
    .ok_or_else(|| invalid("proposal not found or already reviewed"))?;
    sqlx::query("UPDATE work_items SET scope_state = $2, updated_at = NOW() WHERE id = $1")
        .bind(item_id)
        .bind(state)
        .execute(&mut *tx)
        .await
        .map_err(map_db_err)?;
    tx.commit().await.map_err(map_db_err)?;
    json_result(&json!({
        "proposal_id": params.proposal_id,
        "scope_state": state,
        "claimable": state == "approved",
        "reviewed_by": reviewer,
    }))
}

pub async fn tool_work_item_tree_render(
    ctx: &SystemContext,
    params: WorkItemTreeRenderParams,
) -> Result<CallToolResult, McpError> {
    use std::collections::{HashMap, HashSet};

    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;
    let requested_root = get_work_item_by_public_id(pool, params.root_public_id.trim())
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| invalid("tree root not found"))?;
    let requested_rows =
        crate::db::queries::get_work_item_subtree(pool, requested_root.id, 100_000)
            .await
            .map_err(map_db_err)?;
    let requested_ids: HashSet<i64> = requested_rows.iter().map(|row| row.id).collect();
    let root = match nonblank(&params.task_public_id) {
        None => requested_root.clone(),
        Some(public_id) => {
            let candidate = get_work_item_by_public_id(pool, public_id)
                .await
                .map_err(map_db_err)?
                .ok_or_else(|| invalid("task filter not found"))?;
            if !requested_ids.contains(&candidate.id) {
                return Err(invalid("task_public_id is outside root_public_id's tree"));
            }
            candidate
        }
    };
    let epic_public_id = match nearest_epic_id(pool, root.id).await? {
        Some(epic_id) => get_work_item(pool, epic_id)
            .await
            .map_err(map_db_err)?
            .map(|epic| epic.public_id),
        None => None,
    };
    let root_effective_milestone_id = nearest_effective_milestone_id(pool, root.id)
        .await
        .map_err(map_db_err)?;
    let mut rows = crate::db::queries::get_work_item_subtree(
        pool,
        root.id,
        params.max_rows.unwrap_or(10_000).clamp(1, 100_000),
    )
    .await
    .map_err(map_db_err)?;
    let project_id = match nonblank(&params.project) {
        None => None,
        Some(project) => Some(
            crate::db::queries::resolve_project_id(pool, Some(project))
                .await
                .map_err(map_db_err)?
                .ok_or_else(|| invalid(format!("unknown project '{project}'")))?,
        ),
    };
    let milestone_id = match nonblank(&params.milestone_public_id) {
        None => None,
        Some(public_id) => {
            let milestone = get_work_item_by_public_id(pool, public_id)
                .await
                .map_err(map_db_err)?
                .ok_or_else(|| invalid("milestone filter not found"))?;
            if milestone.kind != "milestone" {
                return Err(invalid("milestone_public_id must identify a milestone"));
            }
            Some(milestone.id)
        }
    };
    let all_by_id: HashMap<i64, crate::db::queries::WorkItemRow> =
        rows.iter().cloned().map(|row| (row.id, row)).collect();
    let mut depth_by_id = HashMap::<i64, u32>::new();
    let mut path_by_id = HashMap::<i64, Vec<String>>::new();
    let mut effective_milestone_by_id = HashMap::<i64, Option<i64>>::new();
    for row in &rows {
        let (depth, mut path) = row
            .parent_id
            .and_then(|parent| {
                depth_by_id
                    .get(&parent)
                    .copied()
                    .map(|depth| (parent, depth))
            })
            .map_or_else(
                || (0, Vec::new()),
                |(parent, depth)| {
                    (
                        depth + 1,
                        path_by_id.get(&parent).cloned().unwrap_or_default(),
                    )
                },
            );
        path.push(row.public_id.clone());
        depth_by_id.insert(row.id, depth);
        path_by_id.insert(row.id, path);
        let effective_milestone = row
            .milestone_id
            .or_else(|| (row.kind == "milestone").then_some(row.id))
            .or_else(|| {
                row.parent_id
                    .and_then(|parent| effective_milestone_by_id.get(&parent).copied().flatten())
            })
            .or_else(|| {
                (row.id == root.id)
                    .then_some(root_effective_milestone_id)
                    .flatten()
            });
        effective_milestone_by_id.insert(row.id, effective_milestone);
    }
    // A task-root projection may refer to a milestone outside the visible
    // subtree. Preserve that association as context without adding the
    // milestone itself to the rendered nodes.
    let mut milestones_by_id: HashMap<i64, crate::db::queries::WorkItemRow> = all_by_id
        .values()
        .filter(|row| row.kind == "milestone")
        .cloned()
        .map(|row| (row.id, row))
        .collect();
    let effective_milestone_ids: HashSet<i64> = effective_milestone_by_id
        .values()
        .filter_map(|milestone| *milestone)
        .collect();
    for id in effective_milestone_ids {
        if !milestones_by_id.contains_key(&id)
            && let Some(milestone) = get_work_item(pool, id).await.map_err(map_db_err)?
        {
            milestones_by_id.insert(id, milestone);
        }
    }
    let closed = [
        "claimed_done",
        "verified",
        "deferred",
        "cancelled",
        "rejected",
    ];
    let has_match_filters = project_id.is_some()
        || milestone_id.is_some()
        || nonblank(&params.agent_id).is_some()
        || nonblank(&params.kind).is_some()
        || nonblank(&params.status).is_some()
        || params.include_completed == Some(false);
    let directly_visible: HashSet<i64> = rows
        .iter()
        .filter(|row| {
            project_id.is_none_or(|id| row.project_id == Some(id))
                && milestone_id.is_none_or(|id| {
                    effective_milestone_by_id.get(&row.id).copied().flatten() == Some(id)
                })
                && nonblank(&params.agent_id).is_none_or(|agent| {
                    row.claimed_by.as_deref() == Some(agent)
                        || row.assignee.as_deref() == Some(agent)
                        || row.created_by.as_deref() == Some(agent)
                })
                && nonblank(&params.kind).is_none_or(|kind| row.kind == kind)
                && nonblank(&params.status).is_none_or(|status| row.status == status)
                && (params.include_completed.unwrap_or(true)
                    || !closed.contains(&row.status.as_str()))
                && params.max_depth.is_none_or(|max_depth| {
                    depth_by_id.get(&row.id).copied().unwrap_or(0) <= max_depth
                })
        })
        .map(|row| row.id)
        .collect();
    let mut visible_ids = directly_visible.clone();
    if has_match_filters {
        for id in directly_visible {
            let mut cursor = all_by_id.get(&id).and_then(|row| row.parent_id);
            while let Some(parent) = cursor {
                if !visible_ids.insert(parent) {
                    break;
                }
                cursor = all_by_id.get(&parent).and_then(|row| row.parent_id);
            }
        }
    }
    rows.retain(|row| visible_ids.contains(&row.id));

    let mut children = HashMap::<i64, Vec<i64>>::new();
    for row in all_by_id.values() {
        if let Some(parent) = row.parent_id {
            children.entry(parent).or_default().push(row.id);
        }
    }
    for ids in children.values_mut() {
        ids.sort_unstable();
    }

    fn rollup(
        id: i64,
        rows: &HashMap<i64, crate::db::queries::WorkItemRow>,
        children: &HashMap<i64, Vec<i64>>,
        memo: &mut HashMap<i64, (f64, f64, f64)>,
    ) -> (f64, f64, f64) {
        if let Some(value) = memo.get(&id) {
            return *value;
        }
        let row = &rows[&id];
        // Quarantined scope remains visible for audit, but it is outside the
        // accepted outcome and therefore contributes neither numerator nor
        // denominator to any completion rollup.
        let result = if row.scope_state != "approved" {
            (0.0, 0.0, 0.0)
        } else {
            match children.get(&id).filter(|ids| !ids.is_empty()) {
                None => {
                    let weight = if row.weight <= 0.0 {
                        1.0
                    } else {
                        f64::from(row.weight)
                    };
                    let claimed = if matches!(row.status.as_str(), "claimed_done" | "verified") {
                        100.0
                    } else {
                        f64::from(row.claimed_percent)
                    };
                    let verified = if row.status == "verified" { 100.0 } else { 0.0 };
                    (claimed * weight, verified * weight, weight)
                }
                Some(ids) => ids.iter().fold((0.0, 0.0, 0.0), |sum, child| {
                    let next = rollup(*child, rows, children, memo);
                    (sum.0 + next.0, sum.1 + next.1, sum.2 + next.2)
                }),
            }
        };
        memo.insert(id, result);
        result
    }
    let mut memo = HashMap::new();
    let mut nodes = Vec::with_capacity(rows.len());
    for row in rows {
        let totals = rollup(row.id, &all_by_id, &children, &mut memo);
        let claimed = if totals.2 > 0.0 {
            totals.0 / totals.2
        } else {
            0.0
        };
        let verified = if totals.2 > 0.0 {
            totals.1 / totals.2
        } else {
            0.0
        };
        let short_description = row
            .body
            .as_deref()
            .map(str::trim)
            .filter(|body| !body.is_empty())
            .map(|body| body.chars().take(160).collect::<String>())
            .unwrap_or_else(|| row.title.clone());
        let child_public_ids: Vec<&str> = children
            .get(&row.id)
            .into_iter()
            .flatten()
            .filter(|id| visible_ids.contains(id))
            .filter_map(|id| all_by_id.get(id).map(|child| child.public_id.as_str()))
            .collect();
        let effective_milestone_id = effective_milestone_by_id.get(&row.id).copied().flatten();
        let milestone = effective_milestone_id
            .and_then(|id| milestones_by_id.get(&id))
            .map(|item| json!({"id": item.id, "public_id": item.public_id, "title": item.title}));
        nodes.push(json!({
            "id": row.id,
            "task_id": row.public_id,
            "parent_task_id": row.parent_id.and_then(|id| all_by_id.get(&id)).map(|item| item.public_id.as_str()),
            "child_task_ids": child_public_ids,
            "path": path_by_id.get(&row.id),
            "depth": depth_by_id.get(&row.id).copied().unwrap_or(0),
            "kind": row.kind,
            "status": row.status,
            "scope_state": row.scope_state,
            "scope_classification": row.scope_classification,
            "scope_rationale": row.scope_rationale,
            "title": row.title,
            "short_description": short_description,
            "percent_complete": claimed.round() as u8,
            "verified_percent_complete": verified.round() as u8,
            "weight": row.weight,
            "priority": row.priority,
            "board_position": row.board_position,
            "milestone": milestone,
            "epic_id": epic_public_id.as_deref(),
            "working_agent": row.claimed_by,
            "assignee": row.assignee,
            "created_by": row.created_by,
            "completion_commit_required": row.completion_commit_required,
            "decomposition_required": row.weight > 1.0 && children.get(&row.id).is_none_or(Vec::is_empty) && row.indivisible_reason.is_none(),
        }));
    }
    json_result(&json!({
        "root_task_id": root.public_id,
        "epic_task_id": epic_public_id,
        "count": nodes.len(),
        "filters": {
            "agent": params.agent_id,
            "project": params.project,
            "task": params.task_public_id,
            "milestone": params.milestone_public_id,
            "kind": params.kind,
            "status": params.status,
        },
        "nodes": nodes,
    }))
}

pub async fn tool_work_item_transfer_propose(
    ctx: &SystemContext,
    params: WorkItemTransferProposeParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;
    let requested_by = params.requested_by.trim();
    let rationale = params.rationale.trim();
    let impact = params.impact.trim();
    if requested_by.is_empty() || rationale.is_empty() || impact.is_empty() {
        return Err(invalid(
            "requested_by, rationale, and impact must be non-empty",
        ));
    }
    let item = get_work_item_by_public_id(pool, params.public_id.trim())
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| invalid("item not found"))?;
    let parent = get_work_item_by_public_id(pool, params.new_parent_public_id.trim())
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| invalid("new parent not found"))?;
    if item.kind == "epic" {
        return Err(invalid("nested epic transfer is not supported"));
    }
    let source_epic_id = nearest_epic_id(pool, item.id)
        .await?
        .ok_or_else(|| invalid("item is not currently inside an epic"))?;
    let target_epic_id = nearest_epic_id(pool, parent.id)
        .await?
        .ok_or_else(|| invalid("new parent is not inside an epic"))?;
    if source_epic_id == target_epic_id {
        return Err(invalid(
            "source and target are in the same epic; use work_item_reparent",
        ));
    }
    if item.project_id != parent.project_id {
        return Err(invalid(
            "work-item ownership transfers are same-project only; use a cross-project dependency instead",
        ));
    }
    let dry_run = params.dry_run.unwrap_or(false);
    let result = create_transfer_proposal(
        pool,
        item.id,
        source_epic_id,
        target_epic_id,
        parent.id,
        requested_by,
        rationale,
        impact,
        nonblank(&params.checkpoint_note),
        dry_run,
    )
    .await
    .map_err(crate::mcp::tools::work_items::map_op_err)?;
    if dry_run {
        return json_result(&json!({
            "dry_run": true,
            "would_create_proposal": true,
            "item": item.public_id,
            "new_parent": parent.public_id,
            "source_epic_id": result.source_epic_id,
            "target_epic_id": result.target_epic_id,
            "item_count": result.item_count,
            "active_items": result.active_items,
            "snapshot_sha256": result.snapshot_sha256,
            "schedule_invalidated": [result.source_epic_id, result.target_epic_id],
            "milestones": "source-epic milestone assignments will be cleared",
        }));
    }
    let proposal = result.proposal.ok_or_else(|| {
        McpError::internal_error("transfer proposal transaction returned no proposal", None)
    })?;
    json_result(&json!({
        "proposal": proposal,
        "item_public_id": item.public_id,
        "new_parent_public_id": parent.public_id,
        "item_count": result.item_count,
        "active_items": result.active_items,
        "approval_required": true,
        "approval_channel": "trusted MCP client form elicitation or authenticated operator REST",
        "guidance": "Call work_item_transfer_review with only proposal_id. It has no approval parameter and fails closed for CLI/untrusted clients.",
    }))
}

/// CLI/meta-tool fallback for the catalog-wide dispatcher. It intentionally
/// cannot review transfers because it has no protected MCP request context.
pub async fn tool_work_item_transfer_review(
    _ctx: &SystemContext,
    _params: WorkItemTransferReviewParams,
) -> Result<CallToolResult, McpError> {
    Err(McpError::invalid_params(
        "transfer approval requires a trusted interactive MCP client or authenticated operator REST; CLI dispatch has no approval authority",
        None,
    ))
}

pub async fn tool_portfolio_plan(
    ctx: &SystemContext,
    params: PortfolioPlanParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;
    let epics: Vec<crate::db::queries::WorkItemRow> = sqlx::query_as(sqlx::AssertSqlSafe(
        format!(
            "SELECT {} FROM work_items w
             LEFT JOIN projects p ON p.id = w.project_id
             WHERE w.kind = 'epic' AND w.status NOT IN ('verified','cancelled','deferred','rejected')
               AND ($1::text IS NULL OR p.name = $1)
             ORDER BY w.priority DESC, w.board_position, w.id",
            crate::db::queries::work_item_columns_qualified()
        ),
    ))
    .bind(nonblank(&params.project))
    .fetch_all(pool)
    .await
    .map_err(map_db_err)?;
    let mut lanes = Vec::new();
    let mut version_vector = serde_json::Map::new();
    let mut ready_count = 0_usize;
    for epic in epics {
        version_vector.insert(epic.public_id.clone(), json!(epic.schedule_version));
        match load_schedule_projection(pool, epic.clone(), None).await {
            Ok(projection) => {
                let blocked_tasks = projection.blocked_tasks.clone();
                match schedule(
                    &projection.tasks,
                    SchedulePolicy::CriticalPath,
                    &StickyContext::default(),
                ) {
                    Ok(plan) => {
                        let ready_front = plan.order.first().map(|task| task.public_id.clone());
                        ready_count += usize::from(ready_front.is_some());
                        lanes.push(json!({
                            "epic": {"public_id": epic.public_id, "title": epic.title, "priority": epic.priority},
                            "schedule_version": epic.schedule_version,
                            "ready_front": ready_front,
                            "eta_seconds": plan.objective.epic_completion_seconds,
                            "critical_chain": plan.order.iter().map(|task| task.public_id.as_str()).collect::<Vec<_>>(),
                            "blocked_tasks": blocked_tasks,
                            "issues": projection.issues,
                        }));
                    }
                    Err(error) => lanes.push(json!({
                        "epic": {"public_id": epic.public_id, "title": epic.title},
                        "schedule_version": epic.schedule_version,
                        "error": error.to_string(),
                        "blocked_tasks": blocked_tasks,
                    })),
                }
            }
            Err(error) => lanes.push(json!({
                "epic": {"public_id": epic.public_id, "title": epic.title},
                "schedule_version": epic.schedule_version,
                "error": error.to_string(),
            })),
        }
    }
    #[derive(sqlx::FromRow, serde::Serialize)]
    struct CrossEdge {
        prerequisite: String,
        dependent: String,
        prerequisite_epic: Option<String>,
        dependent_epic: Option<String>,
        satisfaction_gate: String,
        prerequisite_status: String,
    }
    let cross_edges: Vec<CrossEdge> = sqlx::query_as(
        "WITH RECURSIVE edges AS (
           SELECT to_item_id AS pre, from_item_id AS post, satisfaction_gate
             FROM item_relations WHERE relation_type = 'depends_on'
           UNION ALL
           SELECT from_item_id, to_item_id, satisfaction_gate
             FROM item_relations WHERE relation_type = 'blocks'
         ), endpoints AS (
           SELECT pre AS id FROM edges UNION SELECT post FROM edges
         ), lineage(start_id, id, parent_id, kind, depth, path) AS (
           SELECT w.id, w.id, w.parent_id, w.kind, 0, ARRAY[w.id]
             FROM work_items w JOIN endpoints ON endpoints.id = w.id
           UNION ALL
           SELECT child.start_id, parent.id, parent.parent_id, parent.kind,
                  child.depth + 1, child.path || parent.id
             FROM lineage child JOIN work_items parent ON parent.id = child.parent_id
            WHERE NOT parent.id = ANY(child.path)
         ), epic_map AS (
           SELECT DISTINCT ON (start_id) start_id, id AS epic_id
             FROM lineage WHERE kind = 'epic' ORDER BY start_id, depth
         ) SELECT pre.public_id AS prerequisite, post.public_id AS dependent,
                  pre_epic.public_id AS prerequisite_epic,
                  post_epic.public_id AS dependent_epic,
                  e.satisfaction_gate, pre.status AS prerequisite_status
         FROM edges e JOIN work_items pre ON pre.id = e.pre
         JOIN work_items post ON post.id = e.post
         LEFT JOIN epic_map pre_map ON pre_map.start_id = pre.id
         LEFT JOIN epic_map post_map ON post_map.start_id = post.id
         LEFT JOIN work_items pre_epic ON pre_epic.id = pre_map.epic_id
         LEFT JOIN work_items post_epic ON post_epic.id = post_map.epic_id
         LEFT JOIN projects pre_project
           ON pre_project.id = COALESCE(pre_epic.project_id, pre.project_id)
         LEFT JOIN projects post_project
           ON post_project.id = COALESCE(post_epic.project_id, post.project_id)
         WHERE pre_map.epic_id IS DISTINCT FROM post_map.epic_id
           AND ($1::text IS NULL OR pre_project.name = $1 OR post_project.name = $1)
         ORDER BY pre.public_id, post.public_id",
    )
    .bind(nonblank(&params.project))
    .fetch_all(pool)
    .await
    .map_err(map_db_err)?;
    let capacity = params.capacity.unwrap_or(4).max(1);
    json_result(&json!({
        "authority": "advisory_only",
        "lanes": lanes,
        "cross_epic_edges": cross_edges,
        "version_vector": version_vector,
        "capacity": capacity,
        "ready_lane_count": ready_count,
        "capacity_warning": (ready_count > capacity).then(|| format!("{ready_count} epic fronts are ready for capacity {capacity}")),
    }))
}
