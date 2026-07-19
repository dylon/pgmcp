//! Migration step 72: add the missing referencing-side FK indexes into
//! `file_symbols`, eliminating the symbol-extraction delete-timeout storm.
//!
//! # The bug (RC1)
//!
//! `symbol_occurrences` (the largest table in the schema — ~20 M rows / ~4 GB)
//! has two foreign keys into `file_symbols`, both `ON DELETE SET NULL`:
//!   - `enclosing_symbol_id` — indexed by `ix_symbol_occ_enclosing` (v45).
//!   - `resolved_target_id`  — **had NO index**. v45 created the `enclosing`
//!     index but forgot the twin on `resolved_target_id`.
//!
//! Every `DELETE FROM file_symbols WHERE file_id = $1` — the symbol-extraction
//! cron's per-file scrub in `src/cron/symbol_extraction.rs` — fires PostgreSQL's
//! referential-integrity `SET NULL` action once **per deleted symbol row**.
//! Without an index on the referencing column, each RI check is a full
//! sequential scan of the 20 M-row table. Measured live with `EXPLAIN ANALYZE`:
//!   - `WHERE resolved_target_id = X` → Parallel Seq Scan, ~384 ms, ~2.4 GB read.
//!   - `WHERE enclosing_symbol_id = X` (indexed) → Index Only Scan, ~3.5 ms.
//!
//! A symbol-dense file (~40 symbols) therefore burns ~40 × 384 ms ≈ 15 s in RI
//! checks and hits the `SET LOCAL statement_timeout = '15s'` cap, aborting the
//! whole per-file transaction. This produced thousands of daily
//! `canceling statement due to statement timeout` errors, dropped extraction for
//! those files, pinned the per-project watermark (turning every 2 h pass into a
//! full re-scan), and — via lock/IO contention — inflated interactive MCP tool
//! tail latencies (`read_file`/`grep`/`file_info` into the tens of seconds).
//!
//! # The fix
//!
//! Add `ix_symbol_occ_resolved_target` (the missing twin) plus the two other
//! referencing-side FKs into `file_symbols` that also lacked a leading index —
//! `work_item_code_anchor.symbol_id` and `concurrency_findings.symbol_id`. Those
//! two tables are empty today, but **every** `file_symbols` delete also fires
//! their RI checks, so indexing them is correct and future-proofs the path
//! (Boy-Scout rule).
//!
//! # Why `CONCURRENTLY` is legal here
//!
//! `CREATE INDEX CONCURRENTLY` cannot run inside a transaction block. `apply_step`
//! (`src/db/migrations.rs`) runs this body with **no wrapping transaction**, and
//! `sqlx`'s `.execute(pool)` autocommits each statement, so CONCURRENTLY is legal.
//! CONCURRENTLY avoids the `ACCESS EXCLUSIVE`/`SHARE` write-lock a plain
//! `CREATE INDEX` would hold for minutes on the live 20 M-row table (the
//! extraction cron inserts into it continuously). The partial predicate
//! `WHERE resolved_target_id IS NOT NULL` mirrors the `ix_symbol_occ_enclosing`
//! idiom and keeps the index small — most occurrences resolve no target.
//!
//! # Idempotency + invalid-index safety
//!
//! A CONCURRENTLY build that aborts (e.g. a daemon restart mid-build) leaves an
//! **INVALID** index behind. `apply_step` re-runs this body until it records the
//! version, so we `DROP INDEX IF EXISTS` the concurrently-built index first
//! (clearing any invalid remnant), then rebuild. The two small, non-concurrent
//! indexes use plain `IF NOT EXISTS`. On a fresh install the table is empty and
//! all three build instantly.

use sqlx::PgPool;

pub(super) const SYMBOL_OCC_FK_INDEXES: i32 = 72;
pub(super) const SYMBOL_OCC_FK_INDEXES_NAME: &str = "symbol_occ_fk_indexes";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    // Clear any INVALID remnant from a previously-aborted CONCURRENTLY build,
    // then rebuild concurrently (no write-lock on the live 20 M-row table).
    // DROP of a non-existent/invalid index is instant.
    sqlx::query("DROP INDEX IF EXISTS ix_symbol_occ_resolved_target")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS ix_symbol_occ_resolved_target \
         ON symbol_occurrences (resolved_target_id) \
         WHERE resolved_target_id IS NOT NULL",
    )
    .execute(pool)
    .await?;

    // The other two referencing-side FKs into `file_symbols` that lacked a
    // leading index. Empty today, so a plain (non-concurrent) build is cheap.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS ix_work_item_code_anchor_symbol \
         ON work_item_code_anchor (symbol_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS ix_concurrency_findings_symbol \
         ON concurrency_findings (symbol_id)",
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
        assert_eq!(SYMBOL_OCC_FK_INDEXES, 72);
        assert_eq!(SYMBOL_OCC_FK_INDEXES_NAME, "symbol_occ_fk_indexes");
    }
}
