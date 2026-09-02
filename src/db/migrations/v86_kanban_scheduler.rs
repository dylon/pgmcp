//! Migration step 86: formally specified Kanban planning and scheduling.
//!
//! PostgreSQL remains the sole authority for estimates, scope decisions,
//! telemetry, and schedule revisions. A future Valkey integration may cache
//! revision-keyed projections, but may not own or mutate scheduler state.

use sqlx::PgPool;

pub(super) const KANBAN_SCHEDULER: i32 = 86;
pub(super) const KANBAN_SCHEDULER_NAME: &str = "kanban_scheduler_v1";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    // The pre-v86 unitless REAL estimate had a default of 1.0. It cannot be
    // distinguished reliably from an intentional estimate, so the migration
    // follows the compatibility contract: every pre-existing item starts
    // explicitly unweighted and must be amended to enter duration arithmetic.
    sqlx::query("ALTER TABLE work_items ALTER COLUMN weight SET DEFAULT 0.0")
        .execute(pool)
        .await?;
    sqlx::query("ALTER TABLE work_items DROP CONSTRAINT IF EXISTS work_items_weight_check")
        .execute(pool)
        .await?;
    sqlx::query(
        "ALTER TABLE work_items
           ADD COLUMN IF NOT EXISTS milestone_id BIGINT REFERENCES work_items(id) ON DELETE SET NULL,
           ADD COLUMN IF NOT EXISTS indivisible_reason TEXT,
           ADD COLUMN IF NOT EXISTS estimate_revision BIGINT NOT NULL DEFAULT 0,
           ADD COLUMN IF NOT EXISTS estimate_updated_at TIMESTAMPTZ,
           ADD COLUMN IF NOT EXISTS scope_state TEXT NOT NULL DEFAULT 'approved',
           ADD COLUMN IF NOT EXISTS scope_classification TEXT NOT NULL DEFAULT 'legacy_approved',
           ADD COLUMN IF NOT EXISTS scope_rationale TEXT,
           ADD COLUMN IF NOT EXISTS completion_commit_required BOOLEAN NOT NULL DEFAULT FALSE,
           ADD COLUMN IF NOT EXISTS schedule_version BIGINT NOT NULL DEFAULT 0",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "ALTER TABLE work_item_git_links
         ADD COLUMN IF NOT EXISTS completion_boundary BOOLEAN NOT NULL DEFAULT FALSE",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_work_item_completion_boundary
         ON work_item_git_links(ref_value)
         WHERE completion_boundary AND link_type = 'commit'",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "ALTER TABLE work_item_git_links
         DROP CONSTRAINT IF EXISTS work_item_git_links_completion_boundary_check",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "ALTER TABLE work_item_git_links
         ADD CONSTRAINT work_item_git_links_completion_boundary_check
         CHECK (NOT completion_boundary OR link_type = 'commit')",
    )
    .execute(pool)
    .await?;
    sqlx::query("ALTER TABLE work_items DROP CONSTRAINT IF EXISTS work_items_scope_state_check")
        .execute(pool)
        .await?;
    sqlx::query(
        "ALTER TABLE work_items ADD CONSTRAINT work_items_scope_state_check
         CHECK (scope_state IN ('approved','proposed','rejected'))",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "ALTER TABLE work_items
         DROP CONSTRAINT IF EXISTS work_items_scope_classification_check",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "ALTER TABLE work_items ADD CONSTRAINT work_items_scope_classification_check
         CHECK (scope_classification IN
           ('legacy_approved','standalone','planned','dependency','decomposition','scope_change'))",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_work_items_milestone
         ON work_items(milestone_id, priority DESC, id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_work_items_schedule_inputs
         ON work_items(root_id, scope_state, status, updated_at)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS work_item_estimate_history (
           id                 BIGSERIAL PRIMARY KEY,
           item_id            BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           revision           BIGINT NOT NULL,
           previous_weight    REAL NOT NULL,
           new_weight         REAL NOT NULL,
           reason             TEXT NOT NULL,
           source             TEXT NOT NULL DEFAULT 'agent',
           changed_by         TEXT,
           created_at         TIMESTAMPTZ NOT NULL DEFAULT NOW(),
           UNIQUE (item_id, revision),
           CHECK (source IN ('agent','user','telemetry','migration')),
           CHECK (new_weight IN (0.0,1.0,2.0,3.0,5.0,8.0,13.0,21.0,34.0,55.0,89.0))
         )",
    )
    .execute(pool)
    .await?;

    // Capture the pre-v86 estimate and reset it atomically. The durable marker
    // makes this data rewrite idempotent if the version stamp was not recorded
    // after a later statement failed; a second apply must never erase estimates
    // amended after the migration completed.
    let mut reset_tx = pool.begin().await?;
    let reset_required: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (
           SELECT 1 FROM work_item_estimate_history
           WHERE source = 'migration'
             AND reason = 'v86 compatibility reset: pre-existing estimates become unweighted'
         )",
    )
    .fetch_one(&mut *reset_tx)
    .await?;
    if reset_required {
        sqlx::query(
            "INSERT INTO work_item_estimate_history
                (item_id, revision, previous_weight, new_weight, reason, source, changed_by)
             SELECT id, 0, weight, 0.0,
                    'v86 compatibility reset: pre-existing estimates become unweighted',
                    'migration', 'system'
             FROM work_items
             ON CONFLICT (item_id, revision) DO NOTHING",
        )
        .execute(&mut *reset_tx)
        .await?;
        sqlx::query("UPDATE work_items SET weight = 0.0")
            .execute(&mut *reset_tx)
            .await?;
    }
    reset_tx.commit().await?;
    sqlx::query(
        "ALTER TABLE work_items ADD CONSTRAINT work_items_weight_check CHECK
         (weight IN (0.0, 1.0, 2.0, 3.0, 5.0, 8.0, 13.0, 21.0, 34.0, 55.0, 89.0))",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS work_item_effort_observations (
           id                 BIGSERIAL PRIMARY KEY,
           item_id            BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           agent_id           TEXT,
           source             TEXT NOT NULL,
           active_seconds     BIGINT NOT NULL CHECK (active_seconds >= 0),
           spawned_items      INTEGER NOT NULL DEFAULT 0 CHECK (spawned_items >= 0),
           observed_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
           detail             JSONB NOT NULL DEFAULT '{}'::jsonb,
           CHECK (source IN ('claim','progress','tool_telemetry','git','manual'))
         )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_effort_observations_item
         ON work_item_effort_observations(item_id, observed_at)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS work_item_scope_proposals (
           id                 BIGSERIAL PRIMARY KEY,
           epic_id            BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           item_id            BIGINT REFERENCES work_items(id) ON DELETE SET NULL,
           title              TEXT NOT NULL,
           rationale          TEXT NOT NULL,
           impact             TEXT NOT NULL,
           requested_by       TEXT NOT NULL,
           status             TEXT NOT NULL DEFAULT 'proposed',
           reviewed_by        TEXT,
           review_reason      TEXT,
           created_at         TIMESTAMPTZ NOT NULL DEFAULT NOW(),
           reviewed_at        TIMESTAMPTZ,
           CHECK (status IN ('proposed','approved','rejected'))
         )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_scope_proposals_epic
         ON work_item_scope_proposals(epic_id, status, created_at)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS scheduler_revisions (
           id                 BIGSERIAL PRIMARY KEY,
           epic_id            BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           input_version      BIGINT NOT NULL,
           input_revision     TEXT NOT NULL,
           policy             TEXT NOT NULL,
           algorithm          TEXT NOT NULL,
           objective          JSONB NOT NULL,
           schedule           JSONB NOT NULL,
           reason             TEXT NOT NULL,
           created_by         TEXT,
           created_at         TIMESTAMPTZ NOT NULL DEFAULT NOW()
         )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "ALTER TABLE scheduler_revisions
         ADD COLUMN IF NOT EXISTS input_version BIGINT NOT NULL DEFAULT 0",
    )
    .execute(pool)
    .await?;
    // Include the monotonic epic input version in identity. Two projections
    // may have the same content digest after distinct mutations, but claims
    // must never mistake the earlier, consumed revision for the current one.
    sqlx::query(
        "ALTER TABLE scheduler_revisions
         DROP CONSTRAINT IF EXISTS scheduler_revisions_epic_id_input_revision_policy_key",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE UNIQUE INDEX IF NOT EXISTS uq_scheduler_revisions_input
         ON scheduler_revisions(epic_id, input_version, input_revision, policy)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_scheduler_revisions_epic
         ON scheduler_revisions(epic_id, id DESC)",
    )
    .execute(pool)
    .await?;

    // PostgreSQL is the schedule-freshness authority. Every mutation that can
    // affect an epic projection bumps its epic row in the same transaction.
    // A trigger-depth guard prevents the version UPDATE from recursively
    // bumping itself.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_bump_epic_schedule_version(target_item BIGINT)
         RETURNS VOID LANGUAGE plpgsql AS $$
         DECLARE target_epic BIGINT;
         BEGIN
           IF target_item IS NULL THEN RETURN; END IF;
           WITH RECURSIVE ancestors AS (
             SELECT id, parent_id, kind, 0 AS depth
             FROM work_items WHERE id = target_item
             UNION ALL
             SELECT parent.id, parent.parent_id, parent.kind, child.depth + 1
             FROM work_items parent
             JOIN ancestors child ON parent.id = child.parent_id
           )
           SELECT id INTO target_epic FROM ancestors
           WHERE kind = 'epic' ORDER BY depth LIMIT 1;
           IF target_epic IS NOT NULL THEN
             UPDATE work_items SET schedule_version = schedule_version + 1
             WHERE id = target_epic;
           END IF;
         END $$",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_work_item_schedule_version_trigger()
         RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           IF pg_trigger_depth() > 1 THEN
             IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
           END IF;
           IF TG_OP = 'DELETE' THEN
             PERFORM pgmcp_bump_epic_schedule_version(OLD.parent_id);
             RETURN OLD;
           END IF;
           PERFORM pgmcp_bump_epic_schedule_version(NEW.id);
           IF TG_OP = 'UPDATE' AND OLD.parent_id IS DISTINCT FROM NEW.parent_id THEN
             PERFORM pgmcp_bump_epic_schedule_version(OLD.parent_id);
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(pool)
    .await?;
    sqlx::query("DROP TRIGGER IF EXISTS trg_work_items_schedule_version ON work_items")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE TRIGGER trg_work_items_schedule_version
         AFTER INSERT OR UPDATE OR DELETE ON work_items
         FOR EACH ROW EXECUTE FUNCTION pgmcp_work_item_schedule_version_trigger()",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_relation_schedule_version_trigger()
         RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           IF TG_OP = 'DELETE' THEN
             PERFORM pgmcp_bump_epic_schedule_version(OLD.from_item_id);
             PERFORM pgmcp_bump_epic_schedule_version(OLD.to_item_id);
             RETURN OLD;
           END IF;
           PERFORM pgmcp_bump_epic_schedule_version(NEW.from_item_id);
           PERFORM pgmcp_bump_epic_schedule_version(NEW.to_item_id);
           IF TG_OP = 'UPDATE' THEN
             IF OLD.from_item_id IS DISTINCT FROM NEW.from_item_id THEN
               PERFORM pgmcp_bump_epic_schedule_version(OLD.from_item_id);
             END IF;
             IF OLD.to_item_id IS DISTINCT FROM NEW.to_item_id THEN
               PERFORM pgmcp_bump_epic_schedule_version(OLD.to_item_id);
             END IF;
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(pool)
    .await?;
    sqlx::query("DROP TRIGGER IF EXISTS trg_item_relations_schedule_version ON item_relations")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE TRIGGER trg_item_relations_schedule_version
         AFTER INSERT OR UPDATE OR DELETE ON item_relations
         FOR EACH ROW EXECUTE FUNCTION pgmcp_relation_schedule_version_trigger()",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_effort_schedule_version_trigger()
         RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           IF TG_OP = 'DELETE' THEN
             PERFORM pgmcp_bump_epic_schedule_version(OLD.item_id);
             RETURN OLD;
           END IF;
           PERFORM pgmcp_bump_epic_schedule_version(NEW.item_id);
           IF TG_OP = 'UPDATE' AND OLD.item_id IS DISTINCT FROM NEW.item_id THEN
             PERFORM pgmcp_bump_epic_schedule_version(OLD.item_id);
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "DROP TRIGGER IF EXISTS trg_effort_schedule_version ON work_item_effort_observations",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER trg_effort_schedule_version
         AFTER INSERT OR UPDATE OR DELETE ON work_item_effort_observations
         FOR EACH ROW EXECUTE FUNCTION pgmcp_effort_schedule_version_trigger()",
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
        assert_eq!(KANBAN_SCHEDULER, 86);
        assert_eq!(KANBAN_SCHEDULER_NAME, "kanban_scheduler_v1");
    }
}
