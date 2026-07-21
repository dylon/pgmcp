//! Migration step 81: agent↔file↔project attribution rollup + telemetry index
//! Boy-Scout fixes (ADR-022 attribution refactor; revisit of ADR-008).
//!
//! ## `agent_file_activity` — the durable attribution product
//!
//! `client_file_events` (v26) is a short-retention raw firehose (7 days). Once the
//! ADR-022 attribution filter strips its ~98 % build-artifact noise at ingest, the
//! surviving rows are high-signal source edits — but they still age out in a week.
//! This table is the **durable, pre-aggregated** answer to the table's stated
//! purpose — *which agent worked on which file in which project* — that outlives
//! the raw window: one row per `(attribution_key, abs_path, day)` with edit/read
//! counts and first/last timestamps, upserted from the ingest writer
//! (`src/proc_clients/ingest.rs`).
//!
//! `attribution_key` is a stable, NEVER-NULL identity computed at ingest with the
//! same COALESCE priority the `client_project_matrix` query resolves at read time
//! (`src/db/queries/clients.rs`): `mcp_session_id` → `session_id` → `cgroup:<id>`
//! → `agent:<id>` → `unknown`. The raw components are stored alongside so the
//! webui/tools can still LEFT JOIN `mcp_clients` on `cgroup_id`/`mcp_session_id`
//! for a friendly agent name (exactly as `client_project_matrix` does). Aggregated
//! by day it stays small; the `db-maintenance` cron prunes it past
//! `[clients] agent_activity_retention_days` (default 180).
//!
//! ## Telemetry index Boy-Scout fixes
//!
//! The webui Metrics dashboard (`src/db/queries/dashboard_metrics.rs`) filters two
//! series on columns with no usable index → sequential scans that worsen as the
//! tables grow:
//!   * `cron_run_series` filters/groups `cron_run_history.started_at`, but v40 only
//!     indexed `completed_at`.
//!   * `quality_gpa_series` filters `quality_report_history.computed_at` with no
//!     `project_id` predicate, so v9's leading-`project_id` composite is unusable.
//!
//! Both are fixed here with plain btree-on-time indexes. Additive, idempotent,
//! version-gated.

use sqlx::PgPool;

pub(super) const ATTRIBUTION_AND_TELEMETRY: i32 = 81;
pub(super) const ATTRIBUTION_AND_TELEMETRY_NAME: &str = "attribution_and_telemetry";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    // ── agent_file_activity: durable agent↔file↔project rollup ──────────────
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS agent_file_activity (
            id              BIGSERIAL   PRIMARY KEY,
            attribution_key TEXT        NOT NULL,
            mcp_session_id  TEXT,
            session_id      UUID,
            agent_id        TEXT,
            cgroup_id       BIGINT,
            project_id      INTEGER     REFERENCES projects(id)      ON DELETE SET NULL,
            file_id         BIGINT      REFERENCES indexed_files(id) ON DELETE SET NULL,
            abs_path        TEXT        NOT NULL,
            day             DATE        NOT NULL,
            edit_count      BIGINT      NOT NULL DEFAULT 0,
            read_count      BIGINT      NOT NULL DEFAULT 0,
            first_ts        TIMESTAMPTZ NOT NULL,
            last_ts         TIMESTAMPTZ NOT NULL,
            UNIQUE (attribution_key, abs_path, day)
        )",
    )
    .execute(pool)
    .await?;

    for idx in [
        // Per-project drill-down + most-recent-activity ordering (webui pane).
        "CREATE INDEX IF NOT EXISTS ix_afa_project_last \
            ON agent_file_activity (project_id, last_ts DESC)",
        // Per-agent activity across projects/files.
        "CREATE INDEX IF NOT EXISTS ix_afa_key_last \
            ON agent_file_activity (attribution_key, last_ts DESC)",
        // File-centric attribution (\"who edited this file\").
        "CREATE INDEX IF NOT EXISTS ix_afa_file \
            ON agent_file_activity (file_id) WHERE file_id IS NOT NULL",
        // Retention sweep (db-maintenance) by day.
        "CREATE INDEX IF NOT EXISTS ix_afa_day \
            ON agent_file_activity (day)",
    ] {
        sqlx::query(idx).execute(pool).await?;
    }

    // ── Boy-Scout: telemetry time indexes the Metrics dashboard needs ───────
    for idx in [
        // dashboard_metrics::cron_run_series filters/groups on started_at.
        "CREATE INDEX IF NOT EXISTS ix_cron_history_started \
            ON cron_run_history (started_at)",
        // dashboard_metrics::quality_gpa_series filters computed_at with no
        // project predicate; v9's (project_id, computed_at) can't serve it.
        "CREATE INDEX IF NOT EXISTS ix_qr_history_computed \
            ON quality_report_history (computed_at)",
    ] {
        sqlx::query(idx).execute(pool).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(ATTRIBUTION_AND_TELEMETRY, 81);
        assert_eq!(ATTRIBUTION_AND_TELEMETRY_NAME, "attribution_and_telemetry");
    }
}
