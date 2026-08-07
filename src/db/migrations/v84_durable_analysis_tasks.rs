//! Migration step 84: make analysis task metadata and completed payloads
//! durable so the standard MCP/REST task APIs can recover them after the
//! in-memory task store is evicted or the daemon restarts.

use sqlx::PgPool;

pub(super) const DURABLE_ANALYSIS_TASKS: i32 = 84;
pub(super) const DURABLE_ANALYSIS_TASKS_NAME: &str = "durable_analysis_tasks";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        r#"
        ALTER TABLE analysis_runs
            ADD COLUMN IF NOT EXISTS run_kind TEXT NOT NULL DEFAULT 'semantic_refresh';
        ALTER TABLE analysis_runs
            ADD COLUMN IF NOT EXISTS request JSONB NOT NULL DEFAULT '{}'::jsonb;
        ALTER TABLE analysis_runs
            ADD COLUMN IF NOT EXISTS result JSONB;

        DO $$
        BEGIN
            ALTER TABLE analysis_runs
                ADD CONSTRAINT analysis_runs_kind_check
                CHECK (run_kind IN ('semantic_refresh', 'classic_code_analysis'));
        EXCEPTION WHEN duplicate_object THEN NULL;
        END $$;

        CREATE INDEX IF NOT EXISTS idx_analysis_runs_task_id
            ON analysis_runs(task_id);
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(DURABLE_ANALYSIS_TASKS, 84);
        assert_eq!(DURABLE_ANALYSIS_TASKS_NAME, "durable_analysis_tasks");
    }
}
