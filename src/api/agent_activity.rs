//! `GET /api/agent_activity` — the durable agent↔file↔project feed for the webui
//! "Agent Activity" pane (ADR-042).
//!
//! ## Endpoint contract (the frontend normalizer depends on this exact shape)
//!
//! Request: `?days=<int>&project=<name>&limit=<int>`
//!
//! Response:
//! ```json
//! {"days":30,"project":null,
//!  "agents":[{"attribution_key":"…","agent_name":"claude-code","project_id":1,
//!             "project":"pgmcp","edits":42,"reads":7,"file_count":12,
//!             "last_activity":"2026-07-20T14:00:00Z"}],
//!  "files":[{"attribution_key":"…","agent_name":"claude-code","project_id":1,
//!            "project":"pgmcp","abs_path":"/…/src/main.rs","edits":9,"reads":1,
//!            "last_activity":"2026-07-20T14:00:00Z"}],
//!  "server_seq":0}
//! ```
//!
//! Read-only: it only issues the two aggregate `SELECT`s in
//! [`crate::db::queries::agent_activity`]. `days` defaults to 30 (clamped
//! `1..=365`), `limit` defaults to 200 (clamped `1..=2000`), `project` is an
//! optional exact name filter. Every non-happy path degrades to well-formed empty
//! arrays rather than an HTTP error (null pool → empty; a failed query → logged at
//! `error!` per ADR-021, then empty). `server_seq` is a constant `0`: this feed is
//! a plain aggregate, not reconciled against the realtime event-log sequence.

use axum::Json;
use axum::extract::{Query, State};
use serde::Deserialize;
use serde_json::{Value, json};

use super::ApiState;
use crate::db::queries::agent_activity;

/// Default lookback window (days) when `days` is absent.
const DEFAULT_DAYS: i64 = 30;
/// Clamp bounds for the lookback window.
const MIN_DAYS: i64 = 1;
const MAX_DAYS: i64 = 365;
/// Default / max row cap for the file drill-down.
const DEFAULT_LIMIT: i64 = 200;
const MAX_LIMIT: i64 = 2_000;

/// Query string for `GET /api/agent_activity`. Every field is optional.
#[derive(Debug, Deserialize)]
pub struct AgentActivityParams {
    #[serde(default)]
    pub days: Option<i64>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
}

/// Normalize an optional project filter to a trimmed non-empty name (or `None`).
fn normalize_project(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Serialize a query result set to a JSON array, degrading to `[]` (with an
/// `error!`) if serialization somehow fails.
fn to_array<T: serde::Serialize>(what: &str, rows: T) -> Value {
    serde_json::to_value(rows).unwrap_or_else(|e| {
        tracing::error!(error = %e, what = %what, "agent_activity: serialization failed");
        json!([])
    })
}

pub async fn agent_activity(
    State(state): State<ApiState>,
    Query(params): Query<AgentActivityParams>,
) -> Json<Value> {
    let days = params
        .days
        .unwrap_or(DEFAULT_DAYS)
        .clamp(MIN_DAYS, MAX_DAYS);
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let project = normalize_project(params.project.as_deref());

    // Null pool (CLI mode / mock DbClient): well-formed empty payload, not a 500.
    let Some(pool) = state.db.pool() else {
        return envelope(days, project.as_deref(), json!([]), json!([]));
    };

    let agents = match agent_activity::agent_activity_matrix(pool, days, project.as_deref()).await {
        Ok(rows) => to_array("agents", rows),
        Err(e) => {
            tracing::error!(error = %e, "agent_activity: matrix query failed");
            json!([])
        }
    };
    let files =
        match agent_activity::agent_activity_files(pool, days, project.as_deref(), limit).await {
            Ok(rows) => to_array("files", rows),
            Err(e) => {
                tracing::error!(error = %e, "agent_activity: files query failed");
                json!([])
            }
        };

    envelope(days, project.as_deref(), agents, files)
}

/// Build the response envelope so every exit path shares one shape.
fn envelope(days: i64, project: Option<&str>, agents: Value, files: Value) -> Json<Value> {
    Json(json!({
        "days": days,
        "project": project,
        "agents": agents,
        "files": files,
        "server_seq": 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_project_trims_and_nulls_empty() {
        assert_eq!(normalize_project(None), None);
        assert_eq!(normalize_project(Some("")), None);
        assert_eq!(normalize_project(Some("   ")), None);
        assert_eq!(
            normalize_project(Some("  pgmcp ")),
            Some("pgmcp".to_string())
        );
    }

    #[test]
    fn envelope_has_stable_contract_shape() {
        let Json(v) = envelope(30, None, json!([]), json!([]));
        assert_eq!(v["days"], 30);
        assert!(v["project"].is_null());
        assert!(v["agents"].is_array());
        assert!(v["files"].is_array());
        assert_eq!(v["server_seq"], 0);
    }
}
