//! Sibling scheduling/governance API for the work-item tracker.

use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::context::SystemContext;
use crate::db::queries::{
    NewWorkItem, get_work_item, get_work_item_by_public_id, insert_work_item_in_tx,
    load_schedule_projection, nearest_effective_milestone_id, persist_schedule_revision,
};
use crate::mcp::server::{
    SchedulerPlanParams, SchedulerRevisionListParams, ScopeChangeProposeParams,
    ScopeChangeReviewParams, WorkItemEffortRecordParams, WorkItemTreeRenderParams,
};
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err};
use crate::mcp::tools::work_items::{
    check_user_token, ensure_milestone_in_same_epic, gen_public_id, id_of_public, map_db_err,
    nearest_epic_id, nonblank,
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
        invalid("policy must be milestone_priority|shortest_remaining|critical_path|risk_adjusted_shortest")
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
            priority: params.priority.unwrap_or(0).clamp(0, 100),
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
    check_user_token(ctx, &params.user_token)?;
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
