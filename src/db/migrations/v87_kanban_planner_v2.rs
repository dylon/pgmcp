//! Migration step 87: governed Kanban restructuring and portfolio dependencies.

use std::collections::{HashMap, VecDeque};

use sqlx::PgPool;

pub(super) const KANBAN_PLANNER_V2: i32 = 87;
pub(super) const KANBAN_PLANNER_V2_NAME: &str = "kanban_planner_v2";

fn ordering_graph_has_cycle(edges: &[(i64, i64)]) -> bool {
    let mut indegree = HashMap::<i64, usize>::new();
    let mut outgoing = HashMap::<i64, Vec<i64>>::new();
    for &(pre, post) in edges {
        indegree.entry(pre).or_default();
        *indegree.entry(post).or_default() += 1;
        outgoing.entry(pre).or_default().push(post);
    }
    let node_count = indegree.len();
    let mut ready: VecDeque<i64> = indegree
        .iter()
        .filter_map(|(&node, &degree)| (degree == 0).then_some(node))
        .collect();
    let mut visited = 0_usize;
    while let Some(node) = ready.pop_front() {
        visited += 1;
        for dependent in outgoing.get(&node).into_iter().flatten() {
            let degree = indegree
                .get_mut(dependent)
                .expect("every edge endpoint has an indegree entry");
            *degree -= 1;
            if *degree == 0 {
                ready.push_back(*dependent);
            }
        }
    }
    visited != node_count
}

fn parent_graph_has_cycle(rows: &[(i64, Option<i64>)]) -> bool {
    let parents: HashMap<i64, Option<i64>> = rows.iter().copied().collect();
    let mut state = HashMap::<i64, u8>::new(); // 1 = visiting, 2 = complete
    for &start in parents.keys() {
        if state.get(&start) == Some(&2) {
            continue;
        }
        let mut path = Vec::new();
        let mut current = Some(start);
        while let Some(node) = current {
            match state.get(&node).copied() {
                Some(1) => return true,
                Some(2) => break,
                _ => {
                    state.insert(node, 1);
                    path.push(node);
                    current = parents.get(&node).copied().flatten();
                }
            }
        }
        for node in path {
            state.insert(node, 2);
        }
    }
    false
}

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "ALTER TABLE work_items
         ADD COLUMN IF NOT EXISTS board_position BIGINT NOT NULL DEFAULT 1024",
    )
    .execute(pool)
    .await?;
    // Stable, gapped positions preserve the pre-v87 priority/id order while
    // leaving room for cheap insertions between neighboring cards.
    sqlx::query(
        "WITH ranked AS (
           SELECT id, ROW_NUMBER() OVER (
             PARTITION BY parent_id ORDER BY priority DESC, id
           ) * 1024 AS position
           FROM work_items
         )
         UPDATE work_items w SET board_position = ranked.position
         FROM ranked WHERE ranked.id = w.id AND w.board_position = 1024",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_work_items_board_position
         ON work_items(parent_id, board_position, id)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "ALTER TABLE item_relations
         ADD COLUMN IF NOT EXISTS satisfaction_gate TEXT",
    )
    .execute(pool)
    .await?;
    // Compatibility: old edges treated claimed_done/deferred/cancelled as
    // clear. Backfill to claimed_done, then tighten the semantics in code so
    // disposition states no longer satisfy a prerequisite.
    sqlx::query(
        "UPDATE item_relations SET satisfaction_gate = 'claimed_done'
         WHERE relation_type IN ('depends_on','blocks')
           AND satisfaction_gate IS NULL",
    )
    .execute(pool)
    .await?;
    super::v4_work_items::install_check(
        pool,
        "item_relations",
        "item_relations_satisfaction_gate_check",
        "(relation_type IN ('depends_on','blocks') AND satisfaction_gate IN ('verified','claimed_done'))
         OR (relation_type NOT IN ('depends_on','blocks') AND satisfaction_gate IS NULL)",
    )
    .await?;

    // A trigger protects only writes made after installation. Refuse to bless
    // an already-corrupt ordering graph during upgrade. Kahn's algorithm is
    // linear in vertices plus edges, avoiding path enumeration on large DAGs.
    // The table lock keeps validation and trigger installation atomic with
    // writers.
    let mut ordering_guard_tx = pool.begin().await?;
    sqlx::query("LOCK TABLE item_relations IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *ordering_guard_tx)
        .await?;
    let existing_ordering_edges: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT to_item_id, from_item_id FROM item_relations
          WHERE relation_type = 'depends_on'
         UNION ALL
         SELECT from_item_id, to_item_id FROM item_relations
          WHERE relation_type = 'blocks'",
    )
    .fetch_all(&mut *ordering_guard_tx)
    .await?;
    if ordering_graph_has_cycle(&existing_ordering_edges) {
        return Err(sqlx::Error::Protocol(
            "migration 87 refused: existing ordering dependencies contain a cycle".to_string(),
        ));
    }

    // Enforce serialization and acyclicity at the database boundary as well
    // as in the MCP service. This covers future writers and direct SQL without
    // relying on a check-then-insert convention in application code.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_guard_ordering_relation_cycle()
         RETURNS TRIGGER LANGUAGE plpgsql AS $$
         DECLARE
           edge_pre BIGINT;
           edge_post BIGINT;
           creates_cycle BOOLEAN;
         BEGIN
           IF NEW.relation_type NOT IN ('depends_on','blocks') THEN RETURN NEW; END IF;
           PERFORM pg_advisory_xact_lock(5784677197885690433);
           IF NEW.relation_type = 'depends_on' THEN
             edge_pre := NEW.to_item_id; edge_post := NEW.from_item_id;
           ELSE
             edge_pre := NEW.from_item_id; edge_post := NEW.to_item_id;
           END IF;
           WITH RECURSIVE edges(pre, post) AS (
             SELECT to_item_id, from_item_id FROM item_relations
              WHERE relation_type = 'depends_on' AND id IS DISTINCT FROM NEW.id
             UNION ALL
             SELECT from_item_id, to_item_id FROM item_relations
              WHERE relation_type = 'blocks' AND id IS DISTINCT FROM NEW.id
           ), walk(node) AS (
             SELECT edge_post
             UNION
             SELECT edges.post
             FROM walk JOIN edges ON edges.pre = walk.node
           )
           SELECT EXISTS (SELECT 1 FROM walk WHERE node = edge_pre) INTO creates_cycle;
           IF creates_cycle THEN
             RAISE EXCEPTION 'ordering dependency would introduce a cycle'
               USING ERRCODE = '23514';
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(&mut *ordering_guard_tx)
    .await?;
    sqlx::query("DROP TRIGGER IF EXISTS trg_guard_ordering_relation_cycle ON item_relations")
        .execute(&mut *ordering_guard_tx)
        .await?;
    sqlx::query(
        "CREATE TRIGGER trg_guard_ordering_relation_cycle
         BEFORE INSERT OR UPDATE OF from_item_id, to_item_id, relation_type
         ON item_relations FOR EACH ROW
         EXECUTE FUNCTION pgmcp_guard_ordering_relation_cycle()",
    )
    .execute(&mut *ordering_guard_tx)
    .await?;
    ordering_guard_tx.commit().await?;

    // Likewise, fail the upgrade if legacy/direct SQL has already introduced
    // a parent cycle. The iterative color walk is linear and terminates even
    // on corrupt input. A table lock makes the validation/installation
    // boundary atomic with every legacy or direct structural writer.
    let mut hierarchy_guard_tx = pool.begin().await?;
    sqlx::query("LOCK TABLE work_items IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *hierarchy_guard_tx)
        .await?;
    let existing_parents: Vec<(i64, Option<i64>)> =
        sqlx::query_as("SELECT id, parent_id FROM work_items")
            .fetch_all(&mut *hierarchy_guard_tx)
            .await?;
    if parent_graph_has_cycle(&existing_parents) {
        return Err(sqlx::Error::Protocol(
            "migration 87 refused: existing work-item hierarchy contains a cycle".to_string(),
        ));
    }

    // Parent mutations are a second graph boundary. Serialize every non-root
    // parent write with the restructuring operations and reject direct-SQL
    // cycles too, rather than relying solely on the MCP/REST validation path.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_guard_work_item_parent_cycle()
         RETURNS TRIGGER LANGUAGE plpgsql AS $$
         DECLARE creates_cycle BOOLEAN;
         BEGIN
           IF NEW.parent_id IS NULL THEN RETURN NEW; END IF;
           IF TG_OP = 'UPDATE' THEN
             IF NEW.parent_id IS NOT DISTINCT FROM OLD.parent_id THEN RETURN NEW; END IF;
           END IF;
           PERFORM pg_advisory_xact_lock(5784677197885690434);
           IF NEW.parent_id = NEW.id THEN
             RAISE EXCEPTION 'work-item parent would introduce a hierarchy cycle'
               USING ERRCODE = '23514';
           END IF;
           WITH RECURSIVE ancestors(id, parent_id, path) AS (
             SELECT id, parent_id, ARRAY[id] FROM work_items WHERE id = NEW.parent_id
             UNION ALL
             SELECT parent.id, parent.parent_id, ancestors.path || parent.id
             FROM work_items parent JOIN ancestors ON parent.id = ancestors.parent_id
             WHERE NOT parent.id = ANY(ancestors.path)
           )
           SELECT EXISTS (SELECT 1 FROM ancestors WHERE id = NEW.id) INTO creates_cycle;
           IF creates_cycle THEN
             RAISE EXCEPTION 'work-item parent would introduce a hierarchy cycle'
               USING ERRCODE = '23514';
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(&mut *hierarchy_guard_tx)
    .await?;
    sqlx::query("DROP TRIGGER IF EXISTS trg_guard_work_item_parent_cycle ON work_items")
        .execute(&mut *hierarchy_guard_tx)
        .await?;
    sqlx::query(
        "CREATE TRIGGER trg_guard_work_item_parent_cycle
         BEFORE INSERT OR UPDATE OF parent_id ON work_items
         FOR EACH ROW EXECUTE FUNCTION pgmcp_guard_work_item_parent_cycle()",
    )
    .execute(&mut *hierarchy_guard_tx)
    .await?;

    // Install external-prerequisite invalidation while work-item writers are
    // still excluded. No mutation can slip between hierarchy validation and
    // the new cross-epic schedule-version semantics.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_work_item_schedule_version_trigger()
         RETURNS TRIGGER LANGUAGE plpgsql AS $$
         DECLARE prerequisite BIGINT;
         BEGIN
           IF pg_trigger_depth() > 1 THEN
             IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
           END IF;
           IF TG_OP = 'DELETE' THEN
             PERFORM pgmcp_bump_epic_schedule_version(OLD.parent_id);
             prerequisite := OLD.id;
           ELSE
             PERFORM pgmcp_bump_epic_schedule_version(NEW.id);
             prerequisite := NEW.id;
             IF TG_OP = 'UPDATE' AND OLD.parent_id IS DISTINCT FROM NEW.parent_id THEN
               PERFORM pgmcp_bump_epic_schedule_version(OLD.parent_id);
             END IF;
           END IF;
           PERFORM pgmcp_bump_epic_schedule_version(dependent_id)
           FROM (
             SELECT from_item_id AS dependent_id FROM item_relations
              WHERE relation_type = 'depends_on' AND to_item_id = prerequisite
             UNION
             SELECT to_item_id AS dependent_id FROM item_relations
              WHERE relation_type = 'blocks' AND from_item_id = prerequisite
           ) dependents;
           IF TG_OP = 'DELETE' THEN RETURN OLD; ELSE RETURN NEW; END IF;
         END $$",
    )
    .execute(&mut *hierarchy_guard_tx)
    .await?;
    hierarchy_guard_tx.commit().await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS work_item_reparent_history (
           id                 BIGSERIAL PRIMARY KEY,
           item_id            BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           old_parent_id      BIGINT REFERENCES work_items(id) ON DELETE SET NULL,
           new_parent_id      BIGINT REFERENCES work_items(id) ON DELETE SET NULL,
           phase              TEXT NOT NULL,
           changed_by         TEXT NOT NULL,
           rationale          TEXT,
           impact             TEXT,
           checkpoint_note    TEXT,
           proposal_id        BIGINT,
           created_at         TIMESTAMPTZ NOT NULL DEFAULT NOW(),
           CHECK (phase IN ('planning','execution','transfer'))
         )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_work_item_reparent_history_item
         ON work_item_reparent_history(item_id, created_at DESC)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS work_item_transfer_proposals (
           id                         BIGSERIAL PRIMARY KEY,
           item_id                    BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           source_epic_id             BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           target_epic_id             BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           old_parent_id              BIGINT REFERENCES work_items(id) ON DELETE SET NULL,
           new_parent_id              BIGINT NOT NULL REFERENCES work_items(id) ON DELETE CASCADE,
           source_version             BIGINT NOT NULL,
           target_version             BIGINT NOT NULL,
           snapshot                   JSONB NOT NULL,
           snapshot_sha256            TEXT NOT NULL,
           requested_by               TEXT NOT NULL,
           rationale                  TEXT NOT NULL,
           impact                     TEXT NOT NULL,
           checkpoint_note            TEXT,
           status                     TEXT NOT NULL DEFAULT 'proposed',
           reviewed_by                TEXT,
           approval_client_fingerprint TEXT,
           approval_session_id        TEXT,
           approval_request_nonce     UUID,
           review_reason              TEXT,
           created_at                 TIMESTAMPTZ NOT NULL DEFAULT NOW(),
           expires_at                 TIMESTAMPTZ NOT NULL DEFAULT (NOW() + INTERVAL '24 hours'),
           reviewed_at                TIMESTAMPTZ,
           CHECK (source_epic_id <> target_epic_id),
           CHECK (status IN ('proposed','approved','rejected','expired','stale'))
         )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_transfer_proposals_status
         ON work_item_transfer_proposals(status, expires_at, id)",
    )
    .execute(pool)
    .await?;
    // `old_parent_id` is historical snapshot data. An ON DELETE SET NULL FK
    // would rewrite an immutable proposal after approval, so retain the raw id
    // even if that former parent is later removed.
    sqlx::query(
        "ALTER TABLE work_item_transfer_proposals
         DROP CONSTRAINT IF EXISTS work_item_transfer_proposals_old_parent_id_fkey",
    )
    .execute(pool)
    .await?;
    super::v4_work_items::install_check(
        pool,
        "work_item_transfer_proposals",
        "work_item_transfer_proposals_content_check",
        "btrim(requested_by) <> '' AND btrim(rationale) <> '' AND btrim(impact) <> ''
         AND snapshot_sha256 ~ '^[0-9a-f]{64}$' AND expires_at > created_at",
    )
    .await?;
    super::v4_work_items::install_check(
        pool,
        "work_item_transfer_proposals",
        "work_item_transfer_proposals_review_check",
        "(status = 'proposed' AND reviewed_by IS NULL
             AND approval_client_fingerprint IS NULL AND approval_session_id IS NULL
             AND approval_request_nonce IS NULL AND review_reason IS NULL
             AND reviewed_at IS NULL)
         OR (status IN ('approved','rejected') AND reviewed_by IS NOT NULL
             AND approval_client_fingerprint IS NOT NULL
             AND approval_request_nonce IS NOT NULL AND reviewed_at IS NOT NULL)
         OR (status IN ('expired','stale') AND reviewed_at IS NOT NULL)",
    )
    .await?;

    // Proposal intent and snapshot are append-only. Only the one-way review
    // state and its evidence fields may change, and terminal rows are sealed.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION pgmcp_guard_transfer_proposal_update()
         RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN
           IF ROW(OLD.item_id, OLD.source_epic_id, OLD.target_epic_id,
                  OLD.old_parent_id, OLD.new_parent_id, OLD.source_version,
                  OLD.target_version, OLD.snapshot, OLD.snapshot_sha256,
                  OLD.requested_by, OLD.rationale, OLD.impact,
                  OLD.checkpoint_note, OLD.created_at, OLD.expires_at)
              IS DISTINCT FROM
              ROW(NEW.item_id, NEW.source_epic_id, NEW.target_epic_id,
                  NEW.old_parent_id, NEW.new_parent_id, NEW.source_version,
                  NEW.target_version, NEW.snapshot, NEW.snapshot_sha256,
                  NEW.requested_by, NEW.rationale, NEW.impact,
                  NEW.checkpoint_note, NEW.created_at, NEW.expires_at) THEN
             RAISE EXCEPTION 'transfer proposal immutable fields cannot be changed'
               USING ERRCODE = '23514';
           END IF;
           IF OLD.status <> 'proposed' THEN
             RAISE EXCEPTION 'terminal transfer proposal cannot be changed'
               USING ERRCODE = '23514';
           END IF;
           IF NEW.status NOT IN ('approved','rejected','expired','stale') THEN
             RAISE EXCEPTION 'transfer proposal must transition once from proposed to a terminal status'
               USING ERRCODE = '23514';
           END IF;
           RETURN NEW;
         END $$",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "DROP TRIGGER IF EXISTS trg_guard_transfer_proposal_update
         ON work_item_transfer_proposals",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER trg_guard_transfer_proposal_update
         BEFORE UPDATE ON work_item_transfer_proposals
         FOR EACH ROW EXECUTE FUNCTION pgmcp_guard_transfer_proposal_update()",
    )
    .execute(pool)
    .await?;

    // v66's action check is closed; reinstall it after the enum grows.
    let predicate = format!(
        "action IN ({})",
        crate::api::audit::AuditAction::sql_in_list()
    );
    super::v4_work_items::install_check(
        pool,
        "webui_audit_log",
        "webui_audit_log_action_check",
        &predicate,
    )
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(KANBAN_PLANNER_V2, 87);
        assert_eq!(KANBAN_PLANNER_V2_NAME, "kanban_planner_v2");
    }

    #[test]
    fn migration_cycle_preflights_are_linear_and_fail_closed() {
        assert!(!ordering_graph_has_cycle(&[(1, 2), (1, 3), (2, 4), (3, 4)]));
        assert!(ordering_graph_has_cycle(&[(1, 2), (2, 3), (3, 1)]));
        assert!(!parent_graph_has_cycle(&[
            (1, None),
            (2, Some(1)),
            (3, Some(2)),
        ]));
        assert!(parent_graph_has_cycle(&[
            (1, Some(3)),
            (2, Some(1)),
            (3, Some(2)),
        ]));
    }
}
