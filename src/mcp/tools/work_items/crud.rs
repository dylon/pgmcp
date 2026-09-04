//! CRUD + hierarchy tool bodies for the work-item tracker: create, get,
//! update, list, tree, reparent. Status transitions live in `lifecycle.rs`.

#![allow(unused_imports)]

use std::sync::atomic::Ordering;

use chrono::{DateTime, Utc};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::db::queries::{
    BugDetailFields, NewWorkItem, ReparentRequest, WorkItemFilter, WorkItemOpError,
    fetch_bug_details, get_work_item, get_work_item_by_public_id, get_work_item_subtree,
    insert_work_item_in_tx, list_work_items, reorder_work_item, reparent_work_item,
    update_work_item_fields_in_tx, update_work_item_planning_fields_in_tx,
    upsert_bug_details_in_tx,
};
use crate::mcp::server::{
    WorkItemCreateParams, WorkItemGetParams, WorkItemListParams, WorkItemReorderParams,
    WorkItemReparentParams, WorkItemTreeParams, WorkItemUpdateParams,
};
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err};
use crate::mcp::tools::work_items::{gen_public_id, nonblank};
use crate::tracker::kind::WorkItemKind;
use crate::tracker::severity::Severity;
use crate::tracker::status::WorkItemStatus;
use crate::tracker::weight::FibonacciWeight;

/// Map a fallible-tracker-op error to the right MCP error class: a refused
/// transition or a missing item is a caller mistake (`invalid_params`); a raw
/// DB failure is internal. Shared with the verify/lifecycle tool bodies.
pub(crate) fn map_op_err(e: WorkItemOpError) -> McpError {
    match e {
        WorkItemOpError::Transition(_)
        | WorkItemOpError::NotFound
        | WorkItemOpError::Planning(_) => McpError::invalid_params(e.to_string(), None),
        WorkItemOpError::Db(_) => McpError::internal_error(e.to_string(), None),
    }
}

/// Map a bare `sqlx::Error` (from the non-`WorkItemOpError` query helpers) to an
/// internal MCP error. Shared with the Phase-2 tag/progress tool bodies.
pub(crate) fn map_db_err(e: sqlx::Error) -> McpError {
    McpError::internal_error(format!("db error: {e}"), None)
}

fn map_create_db_err(e: sqlx::Error) -> McpError {
    if matches!(&e, sqlx::Error::RowNotFound) {
        return McpError::invalid_params("referenced parent no longer exists", None);
    }
    if let Some(db) = e.as_database_error() {
        let code = db.code().map(|code| code.into_owned());
        return match code.as_deref() {
            Some("23505") => McpError::invalid_params("public_id already exists", None),
            Some("23503") => {
                McpError::invalid_params("referenced parent or project no longer exists", None)
            }
            Some("23514") => McpError::invalid_params("work item rejected by DB constraint", None),
            _ => McpError::internal_error(format!("db error: {e}"), None),
        };
    }
    map_db_err(e)
}

pub(crate) async fn resolve_existing_project_id_param(
    pool: &sqlx::PgPool,
    project: Option<&str>,
) -> Result<Option<i32>, McpError> {
    let Some(name) = project.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(None);
    };
    let rows =
        sqlx::query_scalar::<_, i32>("SELECT id FROM projects WHERE name = $1 ORDER BY id LIMIT 2")
            .bind(name)
            .fetch_all(pool)
            .await
            .map_err(map_db_err)?;
    match rows.as_slice() {
        [] => Err(McpError::invalid_params(
            format!("unknown project '{name}'"),
            None,
        )),
        [id] => Ok(Some(*id)),
        _ => Err(McpError::invalid_params(
            format!("project name '{name}' is ambiguous"),
            None,
        )),
    }
}

async fn resolve_milestone_id(
    pool: &sqlx::PgPool,
    public_id: Option<&str>,
) -> Result<Option<i64>, McpError> {
    let Some(public_id) = public_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let row = get_work_item_by_public_id(pool, public_id)
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| McpError::invalid_params(format!("no milestone '{public_id}'"), None))?;
    if row.kind != WorkItemKind::Milestone.as_str() {
        return Err(McpError::invalid_params(
            format!("'{public_id}' is kind='{}', not a milestone", row.kind),
            None,
        ));
    }
    Ok(Some(row.id))
}

/// Resolve the nearest epic containing an item. All hierarchy-changing and
/// milestone-assignment entrypoints use this same reference monitor so an
/// agent cannot widen an approved epic by moving work across its boundary.
pub(crate) async fn nearest_epic_id(
    pool: &sqlx::PgPool,
    item_id: i64,
) -> Result<Option<i64>, McpError> {
    sqlx::query_scalar(
        "WITH RECURSIVE ancestors AS (
           SELECT id, parent_id, kind, 0 AS depth FROM work_items WHERE id = $1
           UNION ALL
           SELECT parent.id, parent.parent_id, parent.kind, child.depth + 1
           FROM work_items parent JOIN ancestors child ON parent.id = child.parent_id
         )
         SELECT id FROM ancestors WHERE kind = 'epic' ORDER BY depth LIMIT 1",
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await
    .map_err(map_db_err)
}

pub(crate) async fn ensure_milestone_in_same_epic(
    pool: &sqlx::PgPool,
    subject_id: i64,
    milestone_id: Option<i64>,
) -> Result<(), McpError> {
    let Some(milestone_id) = milestone_id else {
        return Ok(());
    };
    let subject_epic = nearest_epic_id(pool, subject_id).await?;
    let milestone_epic = nearest_epic_id(pool, milestone_id).await?;
    if subject_epic.is_none() || subject_epic != milestone_epic {
        return Err(McpError::invalid_params(
            "milestone and task must belong to the same epic",
            None,
        ));
    }
    Ok(())
}

fn required_nonblank<'a>(value: &'a str, field: &str) -> Result<&'a str, McpError> {
    let value = value.trim();
    if value.is_empty() {
        Err(McpError::invalid_params(
            format!("{field} must be non-empty"),
            None,
        ))
    } else {
        Ok(value)
    }
}

/// Resolve a `public_id` to its numeric id, erroring with `invalid_params` if
/// no such item exists. Shared with the Phase-2 tag/progress tool bodies.
pub(crate) async fn id_of_public(pool: &sqlx::PgPool, public_id: &str) -> Result<i64, McpError> {
    let public_id = required_nonblank(public_id, "public_id")?;
    let row = get_work_item_by_public_id(pool, public_id)
        .await
        .map_err(map_db_err)?;
    row.map(|r| r.id)
        .ok_or_else(|| McpError::invalid_params(format!("no work item '{public_id}'"), None))
}

/// Parse a schedule field (`due_at`/`snooze_until`) param into the query layer's
/// three-way `(set, clear)` form: `None` → leave unchanged; an empty /
/// `none`/`clear`/`null` sentinel → clear (NULL); an RFC3339 timestamp → set.
/// An unparseable timestamp is an `invalid_params` error.
pub(crate) fn parse_schedule_field(
    opt: &Option<String>,
    field: &str,
) -> Result<(Option<DateTime<Utc>>, bool), McpError> {
    match opt.as_deref().map(str::trim) {
        None => Ok((None, false)),
        Some(s)
            if s.is_empty()
                || matches!(s.to_ascii_lowercase().as_str(), "none" | "clear" | "null") =>
        {
            Ok((None, true))
        }
        Some(s) => DateTime::parse_from_rfc3339(s)
            .map(|d| (Some(d.with_timezone(&Utc)), false))
            .map_err(|e| {
                McpError::invalid_params(
                    format!("{field} must be an RFC3339 timestamp (or empty/none to clear): {e}"),
                    None,
                )
            }),
    }
}

// ============================================================================
// work_item_create
// ============================================================================

pub async fn tool_work_item_create(
    ctx: &SystemContext,
    params: WorkItemCreateParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    // Validate the kind against the closed vocabulary. `sql_in_list` is a
    // module-level free function (not an associated item) — see
    // `crate::tracker::kind`.
    let kind_raw = params.kind.trim();
    let kind = WorkItemKind::parse(kind_raw).ok_or_else(|| {
        McpError::invalid_params(
            format!(
                "unknown kind '{}'; expected one of {}",
                kind_raw,
                crate::tracker::kind::sql_in_list()
            ),
            None,
        )
    })?;

    let title = params.title.trim();
    if title.is_empty() {
        return Err(McpError::invalid_params("title must be non-empty", None));
    }

    // Resolve an optional parent public_id to its numeric id.
    let parent_id = match nonblank(&params.parent_public_id) {
        None => None,
        Some(p) => Some(id_of_public(pool, p).await?),
    };
    let parent = match parent_id {
        None => None,
        Some(id) => Some(
            get_work_item(pool, id)
                .await
                .map_err(map_db_err)?
                .ok_or_else(|| McpError::invalid_params("parent work item not found", None))?,
        ),
    };

    let containing_epic = match parent_id {
        Some(parent) => nearest_epic_id(pool, parent).await?,
        None => None,
    };
    let supplied_classification = nonblank(&params.scope_classification);
    let scope_rationale = nonblank(&params.scope_rationale);
    let scope_classification = match (containing_epic, supplied_classification) {
        (Some(_), Some(classification @ ("planned" | "dependency" | "decomposition"))) => {
            if scope_rationale.is_none() {
                return Err(McpError::invalid_params(
                    "scope_rationale is required for new work inside an epic",
                    None,
                ));
            }
            classification
        }
        (Some(_), Some("scope_change")) => {
            return Err(McpError::invalid_params(
                "out-of-scope work must use scope_change_propose for user review",
                None,
            ));
        }
        (Some(_), Some(other)) => {
            return Err(McpError::invalid_params(
                format!(
                    "invalid epic scope_classification '{other}'; expected planned|dependency|decomposition"
                ),
                None,
            ));
        }
        (Some(_), None) => {
            return Err(McpError::invalid_params(
                "new work inside an epic requires scope_classification=planned|dependency|decomposition and scope_rationale; use scope_change_propose for tangents",
                None,
            ));
        }
        (
            None,
            Some(classification @ ("standalone" | "planned" | "dependency" | "decomposition")),
        ) => classification,
        (None, Some(other)) => {
            return Err(McpError::invalid_params(
                format!("invalid scope_classification '{other}'"),
                None,
            ));
        }
        (None, None) => "standalone",
    };

    if let Some(parent) = parent.as_ref().filter(|parent| parent.weight > 1.0) {
        if scope_classification != "decomposition" {
            return Err(McpError::invalid_params(
                format!(
                    "children of weight-{} item '{}' must use scope_classification='decomposition'",
                    parent.weight, parent.public_id
                ),
                None,
            ));
        }
        let child_creator = nonblank(&params.created_by).unwrap_or("mcp-agent");
        let parent_creator = parent.created_by.as_deref().unwrap_or("mcp-agent");
        if child_creator != parent_creator {
            return Err(McpError::invalid_params(
                format!(
                    "weight-{} item '{}' must be decomposed by its creating agent '{}'",
                    parent.weight, parent.public_id, parent_creator
                ),
                None,
            ));
        }
    }

    let requested_project_id =
        resolve_existing_project_id_param(pool, params.project.as_deref()).await?;
    let inherited_project_id = match containing_epic {
        Some(epic_id) => get_work_item(pool, epic_id)
            .await
            .map_err(map_db_err)?
            .and_then(|epic| epic.project_id),
        None => parent.as_ref().and_then(|parent| parent.project_id),
    };
    if requested_project_id.is_some()
        && inherited_project_id.is_some()
        && requested_project_id != inherited_project_id
    {
        return Err(McpError::invalid_params(
            "a child work item cannot cross its parent epic/project boundary",
            None,
        ));
    }
    if containing_epic.is_some() && requested_project_id.is_some() && inherited_project_id.is_none()
    {
        return Err(McpError::invalid_params(
            "a child inside a workspace-global epic cannot introduce a project boundary",
            None,
        ));
    }
    let project_id = inherited_project_id.or(requested_project_id);

    let public_id = nonblank(&params.public_id)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| gen_public_id(title));
    let body = params
        .body
        .as_deref()
        .filter(|body| !body.trim().is_empty());

    // Bug fields. Severity is validated against the closed vocabulary; a bug is
    // born in `triage` (awaiting agent-attested user confirmation); and a
    // severity with no explicit priority seeds a default urgency (never
    // clobbering an explicit priority).
    let is_bug = kind == WorkItemKind::Bug;
    let bug_field_supplied = nonblank(&params.severity).is_some()
        || nonblank(&params.reproduction_steps).is_some()
        || nonblank(&params.expected_behavior).is_some()
        || nonblank(&params.actual_behavior).is_some()
        || nonblank(&params.environment).is_some()
        || nonblank(&params.affected_version).is_some()
        || params.is_regression.is_some()
        || nonblank(&params.reported_by).is_some();
    if !is_bug && bug_field_supplied {
        return Err(McpError::invalid_params(
            "severity and structured bug fields require kind='bug'",
            None,
        ));
    }
    let severity = match nonblank(&params.severity) {
        Some(s) => Some(Severity::parse(s).ok_or_else(|| {
            McpError::invalid_params(
                format!(
                    "unknown severity '{s}'; expected one of {}",
                    crate::tracker::severity::sql_in_list()
                ),
                None,
            )
        })?),
        None => None,
    };
    let status = if is_bug { "triage" } else { "pending" };
    let priority = params
        .priority
        .or_else(|| severity.map(Severity::default_priority))
        .unwrap_or(0);
    if !(0..=100).contains(&priority) {
        return Err(McpError::invalid_params(
            "priority must be between 0 and 100",
            None,
        ));
    }
    let weight = params.weight.unwrap_or(0.0);
    let parsed_weight = FibonacciWeight::from_f32(weight).ok_or_else(|| {
        McpError::invalid_params(
            "weight must be one of 0,1,2,3,5,8,13,21,34,55,89 (0 = unweighted)",
            None,
        )
    })?;
    let indivisible_reason = nonblank(&params.indivisible_reason);
    if indivisible_reason.is_some() && !parsed_weight.requires_decomposition() {
        return Err(McpError::invalid_params(
            "indivisible_reason is meaningful only for a Fibonacci weight greater than 1",
            None,
        ));
    }
    let milestone_id = resolve_milestone_id(pool, params.milestone_public_id.as_deref()).await?;
    if milestone_id.is_some() {
        let parent_id = parent_id.ok_or_else(|| {
            McpError::invalid_params("a milestone-assigned task must have an epic parent", None)
        })?;
        ensure_milestone_in_same_epic(pool, parent_id, milestone_id).await?;
    }
    let actionable = matches!(
        kind,
        WorkItemKind::Task
            | WorkItemKind::SubTask
            | WorkItemKind::Todo
            | WorkItemKind::Fixme
            | WorkItemKind::Bug
            | WorkItemKind::NiceToHave
            | WorkItemKind::ActionItem
            | WorkItemKind::Experiment
    );
    let completion_commit_required = params
        .completion_commit_required
        .unwrap_or(project_id.is_some() && actionable);

    // Fold the descriptive bug text into the embedding input so "find similar
    // bugs" semantic search sees reproduction / expected-vs-actual. (root_cause
    // is set later, during triage; the cron's work_items backfill composes it
    // from the sidecar.)
    let bug_embed_extra: Option<String> = {
        let parts: Vec<&str> = [
            nonblank(&params.reproduction_steps),
            nonblank(&params.expected_behavior),
            nonblank(&params.actual_behavior),
        ]
        .into_iter()
        .flatten()
        .collect();
        (!parts.is_empty()).then(|| parts.join("\n"))
    };
    let embedding = super::embed_title_body(ctx, title, body, bug_embed_extra.as_deref()).await;

    let new_item = NewWorkItem {
        public_id: &public_id,
        parent_id,
        project_id,
        kind: kind.as_str(),
        status,
        title,
        body,
        priority,
        weight,
        milestone_id,
        indivisible_reason,
        scope_classification,
        scope_rationale,
        parametric: params.parametric.unwrap_or(false),
        parametric_corpus: nonblank(&params.parametric_corpus),
        origin: "agent_write",
        created_by: nonblank(&params.created_by).or(Some("mcp-agent")),
        severity: severity.map(Severity::as_str),
        embedding,
        ..Default::default()
    };

    // Persist the structured bug-detail sidecar only for first-class bugs.
    let bug_fields = BugDetailFields {
        reproduction_steps: nonblank(&params.reproduction_steps),
        expected_behavior: nonblank(&params.expected_behavior),
        actual_behavior: nonblank(&params.actual_behavior),
        environment: nonblank(&params.environment),
        affected_version: nonblank(&params.affected_version),
        is_regression: params.is_regression,
        reported_by: nonblank(&params.reported_by),
        ..Default::default()
    };

    let mut tx = pool.begin().await.map_err(map_db_err)?;
    let new_id = insert_work_item_in_tx(&mut tx, &new_item)
        .await
        .map_err(map_create_db_err)?;
    sqlx::query("UPDATE work_items SET completion_commit_required = $2 WHERE id = $1")
        .bind(new_id)
        .bind(completion_commit_required)
        .execute(&mut *tx)
        .await
        .map_err(map_create_db_err)?;
    if weight != 0.0 {
        sqlx::query(
            "INSERT INTO work_item_estimate_history
                (item_id, revision, previous_weight, new_weight, reason, source, changed_by)
             VALUES ($1, 0, 0.0, $2, 'initial estimate', 'agent', $3)",
        )
        .bind(new_id)
        .bind(weight)
        .bind(nonblank(&params.created_by).unwrap_or("mcp-agent"))
        .execute(&mut *tx)
        .await
        .map_err(map_create_db_err)?;
    }
    if is_bug {
        upsert_bug_details_in_tx(&mut tx, new_id, &bug_fields)
            .await
            .map_err(map_create_db_err)?;
    }
    tx.commit().await.map_err(map_db_err)?;

    let row = get_work_item(pool, new_id)
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| McpError::internal_error("inserted work item vanished", None))?;

    ctx.stats()
        .work_items_created
        .fetch_add(1, Ordering::Relaxed);
    json_result(&row)
}

// ============================================================================
// work_item_get
// ============================================================================

pub async fn tool_work_item_get(
    ctx: &SystemContext,
    params: WorkItemGetParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    let public_id = required_nonblank(&params.public_id, "public_id")?;
    let row = get_work_item_by_public_id(pool, public_id)
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| McpError::invalid_params(format!("no work item '{public_id}'"), None))?;

    // Include the bug-detail sidecar (NULL for non-bug items).
    let bug_details = fetch_bug_details(pool, row.id).await.map_err(map_db_err)?;
    if params.include_subtree.unwrap_or(false) {
        let subtree = get_work_item_subtree(pool, row.id, 10_000)
            .await
            .map_err(map_db_err)?;
        json_result(&json!({ "item": row, "bug_details": bug_details, "subtree": subtree }))
    } else {
        json_result(&json!({ "item": row, "bug_details": bug_details }))
    }
}

// ============================================================================
// work_item_update
// ============================================================================

pub async fn tool_work_item_update(
    ctx: &SystemContext,
    params: WorkItemUpdateParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    let id = id_of_public(pool, &params.public_id).await?;
    let current = get_work_item(pool, id)
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| McpError::invalid_params("work item not found", None))?;
    let title = match params.title.as_deref() {
        None => None,
        Some(title) => Some(required_nonblank(title, "title")?),
    };
    let body = params.body.as_deref().map(str::trim);
    if let Some(priority) = params.priority
        && !(0..=100).contains(&priority)
    {
        return Err(McpError::invalid_params(
            "priority must be between 0 and 100",
            None,
        ));
    }
    let parsed_weight = params
        .weight
        .map(|weight| {
            FibonacciWeight::from_f32(weight).ok_or_else(|| {
                McpError::invalid_params(
                    "weight must be one of 0,1,2,3,5,8,13,21,34,55,89 (0 = unweighted)",
                    None,
                )
            })
        })
        .transpose()?;
    if params.weight.is_some() && nonblank(&params.estimate_reason).is_none() {
        return Err(McpError::invalid_params(
            "estimate_reason is required when amending weight",
            None,
        ));
    }
    let set_milestone = params.milestone_public_id.is_some();
    let milestone_id = if set_milestone {
        resolve_milestone_id(pool, params.milestone_public_id.as_deref()).await?
    } else {
        None
    };
    ensure_milestone_in_same_epic(pool, current.id, milestone_id).await?;
    let set_indivisible = params.indivisible_reason.is_some();
    let indivisible_reason = nonblank(&params.indivisible_reason);
    let resulting_weight = parsed_weight
        .map(FibonacciWeight::get)
        .map(f32::from)
        .unwrap_or(current.weight);
    if indivisible_reason.is_some() && resulting_weight <= 1.0 {
        return Err(McpError::invalid_params(
            "indivisible_reason is meaningful only for a Fibonacci weight greater than 1",
            None,
        ));
    }
    let changed_by = nonblank(&params.changed_by)
        .or(current.claimed_by.as_deref())
        .or(current.created_by.as_deref());
    if indivisible_reason.is_some() {
        let changed_by = nonblank(&params.changed_by).ok_or_else(|| {
            McpError::invalid_params(
                "changed_by is required when declaring a heavy leaf indivisible",
                None,
            )
        })?;
        let creator = current.created_by.as_deref().unwrap_or("mcp-agent");
        if changed_by != creator {
            return Err(McpError::invalid_params(
                format!(
                    "only the creating agent '{creator}' may declare this heavy leaf indivisible"
                ),
                None,
            ));
        }
    }
    let (due_at, clear_due) = parse_schedule_field(&params.due_at, "due_at")?;
    let (snooze_until, clear_snooze) = parse_schedule_field(&params.snooze_until, "snooze_until")?;
    let bug_field_supplied = nonblank(&params.severity).is_some()
        || nonblank(&params.reproduction_steps).is_some()
        || nonblank(&params.expected_behavior).is_some()
        || nonblank(&params.actual_behavior).is_some()
        || nonblank(&params.environment).is_some()
        || nonblank(&params.affected_version).is_some()
        || nonblank(&params.fixed_in_version).is_some()
        || nonblank(&params.root_cause).is_some()
        || params.is_regression.is_some();
    if current.kind != WorkItemKind::Bug.as_str() && bug_field_supplied {
        return Err(McpError::invalid_params(
            "severity and structured bug fields require kind='bug'",
            None,
        ));
    }
    let severity = match nonblank(&params.severity) {
        Some(s) => Some(Severity::parse(s).ok_or_else(|| {
            McpError::invalid_params(
                format!(
                    "unknown severity '{s}'; expected one of {}",
                    crate::tracker::severity::sql_in_list()
                ),
                None,
            )
        })?),
        None => None,
    };

    // Fill in any structured bug fields supplied alongside the update.
    let bug_fields = BugDetailFields {
        reproduction_steps: nonblank(&params.reproduction_steps),
        expected_behavior: nonblank(&params.expected_behavior),
        actual_behavior: nonblank(&params.actual_behavior),
        environment: nonblank(&params.environment),
        affected_version: nonblank(&params.affected_version),
        fixed_in_version: nonblank(&params.fixed_in_version),
        root_cause: nonblank(&params.root_cause),
        is_regression: params.is_regression,
        ..Default::default()
    };
    let mut tx = pool.begin().await.map_err(map_db_err)?;
    update_work_item_fields_in_tx(
        &mut tx,
        id,
        title,
        body,
        params.priority,
        None,
        due_at,
        clear_due,
        snooze_until,
        clear_snooze,
        severity.map(Severity::as_str),
    )
    .await
    .map_err(map_op_err)?;
    let row = update_work_item_planning_fields_in_tx(
        &mut tx,
        id,
        params.weight,
        nonblank(&params.estimate_reason),
        milestone_id,
        set_milestone,
        indivisible_reason,
        set_indivisible,
        changed_by,
        params.completion_commit_required,
    )
    .await
    .map_err(map_op_err)?;
    if !bug_fields.is_empty() {
        upsert_bug_details_in_tx(&mut tx, id, &bug_fields)
            .await
            .map_err(map_db_err)?;
    }
    tx.commit().await.map_err(map_db_err)?;

    json_result(&row)
}

// ============================================================================
// work_item_list
// ============================================================================

pub async fn tool_work_item_list(
    ctx: &SystemContext,
    params: WorkItemListParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    let project_id = resolve_existing_project_id_param(pool, params.project.as_deref()).await?;
    let parent_id = match nonblank(&params.parent_public_id) {
        None => None,
        Some(p) => Some(id_of_public(pool, p).await?),
    };
    let kind = match nonblank(&params.kind) {
        None => None,
        Some(kind) => Some(WorkItemKind::parse(kind).ok_or_else(|| {
            McpError::invalid_params(
                format!(
                    "unknown kind '{kind}'; expected one of {}",
                    crate::tracker::kind::sql_in_list()
                ),
                None,
            )
        })?),
    };
    let status = match nonblank(&params.status) {
        None => None,
        Some(status) => Some(WorkItemStatus::parse(status).ok_or_else(|| {
            McpError::invalid_params(
                format!(
                    "unknown status '{status}'; expected one of {}",
                    crate::tracker::status::sql_in_list()
                ),
                None,
            )
        })?),
    };

    let filter = WorkItemFilter {
        project_id,
        kind: kind.map(WorkItemKind::as_str),
        status: status.map(WorkItemStatus::as_str),
        parent_id,
        overdue: params.overdue.unwrap_or(false),
        include_snoozed: params.include_snoozed.unwrap_or(false),
        limit: params.limit.unwrap_or(50),
        ..Default::default()
    };
    let rows = list_work_items(pool, &filter).await.map_err(map_db_err)?;

    ctx.stats()
        .work_item_queries
        .fetch_add(1, Ordering::Relaxed);
    json_result(&rows)
}

// ============================================================================
// work_item_tree
// ============================================================================

pub async fn tool_work_item_tree(
    ctx: &SystemContext,
    params: WorkItemTreeParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    let id = id_of_public(pool, &params.public_id).await?;
    let rows = get_work_item_subtree(pool, id, params.max_rows.unwrap_or(10_000))
        .await
        .map_err(map_db_err)?;

    ctx.stats()
        .work_item_queries
        .fetch_add(1, Ordering::Relaxed);
    json_result(&rows)
}

// ============================================================================
// work_item_reparent
// ============================================================================

pub async fn tool_work_item_reparent(
    ctx: &SystemContext,
    params: WorkItemReparentParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    let id = id_of_public(pool, &params.public_id).await?;
    let new_parent_id = match params.new_parent_public_id.as_deref() {
        None => None,
        Some(p) => Some(id_of_public(pool, p).await?),
    };

    let impact = reparent_work_item(
        pool,
        id,
        new_parent_id,
        ReparentRequest {
            changed_by: &params.changed_by,
            rationale: params.rationale.as_deref(),
            impact: params.impact.as_deref(),
            checkpoint_note: params.checkpoint_note.as_deref(),
            dry_run: params.dry_run.unwrap_or(false),
        },
    )
    .await
    .map_err(map_op_err)?;

    if impact.dry_run {
        return json_result(&serde_json::json!({ "impact": impact }));
    }

    // Re-fetch to return the updated row (root_id/parent_id now reflect the move).
    let row = get_work_item(pool, id)
        .await
        .map_err(map_db_err)?
        .ok_or_else(|| McpError::internal_error("reparented work item vanished", None))?;
    json_result(&serde_json::json!({ "item": row, "impact": impact }))
}

pub async fn tool_work_item_reorder(
    ctx: &SystemContext,
    params: WorkItemReorderParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;
    let id = id_of_public(pool, &params.public_id).await?;
    let before_id = match params.before_public_id.as_deref() {
        Some(public_id) => Some(id_of_public(pool, public_id).await?),
        None => None,
    };
    let after_id = match params.after_public_id.as_deref() {
        Some(public_id) => Some(id_of_public(pool, public_id).await?),
        None => None,
    };
    let impact = reorder_work_item(
        pool,
        id,
        before_id,
        after_id,
        ReparentRequest {
            changed_by: &params.changed_by,
            rationale: params.rationale.as_deref(),
            impact: params.impact.as_deref(),
            checkpoint_note: params.checkpoint_note.as_deref(),
            dry_run: params.dry_run.unwrap_or(false),
        },
    )
    .await
    .map_err(map_op_err)?;
    let item = if impact.dry_run {
        None
    } else {
        get_work_item(pool, id).await.map_err(map_db_err)?
    };
    json_result(&serde_json::json!({ "item": item, "impact": impact }))
}
