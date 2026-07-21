//! Aggregator queries for the webui "Agent Activity" pane — the durable
//! agent↔file↔project view over `agent_file_activity` (v81, ADR-042).
//!
//! Independent collector per the aggregator convention: it reads the rollup table
//! directly (leaving the ingest/capture path untouched) and resolves a friendly
//! agent name by LEFT JOINing `mcp_clients` on the ingest-resolved
//! `mcp_session_id` — the same identity the `client_project_matrix` query surfaces
//! for the live Clients pane, but sourced from the *durable* rollup so it survives
//! past `client_file_events`' short raw-retention window.

use serde::Serialize;
use sqlx::PgPool;

/// One `(agent, project)` cell of the durable activity matrix.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct AgentActivityCell {
    pub attribution_key: String,
    pub agent_name: String,
    pub project_id: Option<i32>,
    pub project: Option<String>,
    pub edits: i64,
    pub reads: i64,
    pub file_count: i64,
    pub last_activity: chrono::DateTime<chrono::Utc>,
}

/// The agent×project activity matrix over the last `days`, optionally filtered to
/// one project by name. Ordered by edit-weight then recency. `days` is clamped to
/// a sane range by the caller.
pub async fn agent_activity_matrix(
    pool: &PgPool,
    days: i64,
    project: Option<&str>,
) -> Result<Vec<AgentActivityCell>, sqlx::Error> {
    sqlx::query_as::<_, AgentActivityCell>(
        "SELECT
            afa.attribution_key,
            COALESCE(mc.client_name, NULLIF(afa.agent_id, ''),
                     CASE WHEN afa.attribution_key LIKE 'agent:%'
                          THEN substring(afa.attribution_key FROM 7) END,
                     'unknown')                          AS agent_name,
            afa.project_id,
            p.name                                        AS project,
            SUM(afa.edit_count)::int8                     AS edits,
            SUM(afa.read_count)::int8                     AS reads,
            COUNT(DISTINCT afa.abs_path)::int8            AS file_count,
            MAX(afa.last_ts)                              AS last_activity
         FROM agent_file_activity afa
         LEFT JOIN projects p       ON p.id = afa.project_id
         LEFT JOIN mcp_clients mc   ON mc.mcp_session_id = afa.mcp_session_id
         WHERE afa.last_ts > now() - make_interval(days => $1)
           AND ($2::text IS NULL OR p.name = $2)
         GROUP BY afa.attribution_key, agent_name, afa.project_id, p.name
         ORDER BY edits DESC, last_activity DESC",
    )
    .bind(days)
    .bind(project)
    .fetch_all(pool)
    .await
}

/// One recently-touched file attributed to an agent, for the pane's file
/// drill-down.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct AgentActivityFile {
    pub attribution_key: String,
    pub agent_name: String,
    pub project_id: Option<i32>,
    pub project: Option<String>,
    pub abs_path: String,
    pub edits: i64,
    pub reads: i64,
    pub last_activity: chrono::DateTime<chrono::Utc>,
}

/// Recently-touched files (agent × file) over the last `days`, optionally filtered
/// to one project by name, newest-activity first, capped at `limit`.
pub async fn agent_activity_files(
    pool: &PgPool,
    days: i64,
    project: Option<&str>,
    limit: i64,
) -> Result<Vec<AgentActivityFile>, sqlx::Error> {
    sqlx::query_as::<_, AgentActivityFile>(
        "SELECT
            afa.attribution_key,
            COALESCE(mc.client_name, NULLIF(afa.agent_id, ''),
                     CASE WHEN afa.attribution_key LIKE 'agent:%'
                          THEN substring(afa.attribution_key FROM 7) END,
                     'unknown')                          AS agent_name,
            afa.project_id,
            p.name                                        AS project,
            afa.abs_path,
            SUM(afa.edit_count)::int8                     AS edits,
            SUM(afa.read_count)::int8                     AS reads,
            MAX(afa.last_ts)                              AS last_activity
         FROM agent_file_activity afa
         LEFT JOIN projects p       ON p.id = afa.project_id
         LEFT JOIN mcp_clients mc   ON mc.mcp_session_id = afa.mcp_session_id
         WHERE afa.last_ts > now() - make_interval(days => $1)
           AND ($2::text IS NULL OR p.name = $2)
         GROUP BY afa.attribution_key, agent_name, afa.project_id, p.name, afa.abs_path
         ORDER BY last_activity DESC
         LIMIT $3",
    )
    .bind(days)
    .bind(project)
    .bind(limit)
    .fetch_all(pool)
    .await
}
