//! Migration step 76: replace the dense-ANN index with pgvectorscale
//! StreamingDiskANN + SBQ when the extension is available (P6g).
//!
//! # What & why
//!
//! `file_chunks.embedding_v2` (752k × `vector(1024)`, 4 bytes/dim) is served by an
//! HNSW index (`idx_file_chunks_embedding_v2`, `vector_cosine_ops`). HNSW keeps the
//! full fp32 graph resident, which dominates RAM and drives the semantic_search
//! p95 latency. pgvectorscale's **StreamingDiskANN** index with **SBQ (Statistical
//! Binary Quantization)** compresses each vector to a compact binary code for a
//! fast, memory-light coarse scan, then **reranks the top candidates against the
//! full-precision vectors** — the plan's "cheap coarse → exact rerank" goal, by
//! data-driven quantization rather than dimension truncation (so it needs no
//! Matryoshka training, which BGE-M3 lacks).
//!
//! # Gated on the extension being present in THIS database
//!
//! `CREATE EXTENSION vectorscale` is `superuser = true` and per-database; the
//! `pgmcp` role cannot self-create it. So this migration is **graceful**: it builds
//! the diskann index only when the `diskann` access method exists in the current
//! database, and otherwise logs a one-line notice (a superuser must
//! `CREATE EXTENSION vectorscale` in the `pgmcp` DB) and leaves the HNSW index in
//! place. It converges on the next migration run once the extension is enabled.
//! No config flag is needed — the operator controls activation by creating (or
//! not creating) the extension.
//!
//! # Replace, don't duplicate
//!
//! Keeping BOTH an HNSW and a diskann index would DEFEAT the memory goal (HNSW
//! stays resident). So once the diskann index is built and **valid**, the old HNSW
//! index is dropped to reclaim its RAM. The drop is guarded on the diskann index's
//! `indisvalid` so a HNSW fallback survives a failed/aborted diskann build.
//!
//! # Idempotency + concurrency
//!
//! The diskann index is built `CONCURRENTLY` (no `ACCESS EXCLUSIVE` lock on the
//! live table — the indexer inserts continuously). `apply_step` runs this body
//! with no wrapping transaction and `.execute(pool)` autocommits, so CONCURRENTLY
//! is legal (same discipline as v72/v75). An aborted CONCURRENTLY build leaves an
//! INVALID index; we DROP-IF-EXISTS it first so a re-run converges. The search SQL
//! is unchanged: the planner serves the same `<=>` cosine operator from whichever
//! index exists, and the existing `SET LOCAL hnsw.ef_search` is a harmless no-op
//! under diskann (a pgvector GUC, always valid).

use sqlx::PgPool;
use tracing::{info, warn};

pub(super) const DISKANN_ANN: i32 = 76;
pub(super) const DISKANN_ANN_NAME: &str = "diskann_ann";

const DISKANN_INDEX: &str = "idx_file_chunks_embedding_v2_diskann";
const HNSW_INDEX: &str = "idx_file_chunks_embedding_v2";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    // Is the diskann access method present in THIS database? (i.e. has a superuser
    // run `CREATE EXTENSION vectorscale` in the pgmcp DB.)
    let diskann_present: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_am WHERE amname = 'diskann')")
            .fetch_one(pool)
            .await?;

    if !diskann_present {
        // Benign, by-design (ADR-021 warn!): pgvectorscale is optional. Keep HNSW.
        warn!(
            "v76 diskann_ann: the `diskann` access method is not present in this database — \
             keeping the HNSW dense-ANN index. To adopt pgvectorscale StreamingDiskANN + SBQ \
             (½ the ANN RAM, faster p95), a superuser must run \
             `CREATE EXTENSION vectorscale CASCADE;` in the `pgmcp` database; this migration \
             then builds the diskann index on the next daemon start."
        );
        return Ok(());
    }

    // Clear any INVALID remnant from a previously-aborted CONCURRENTLY build, then
    // build the StreamingDiskANN index (default storage = SBQ memory-optimized in
    // pgvectorscale 0.9). Cosine opclass to match the existing HNSW / search path.
    // The interpolated names are compile-time consts (no user input), so
    // AssertSqlSafe is sound — the sqlx guard only rejects non-'static strings.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP INDEX IF EXISTS {DISKANN_INDEX}"
    )))
    .execute(pool)
    .await?;
    info!("v76 diskann_ann: building StreamingDiskANN + SBQ index (may take minutes on 752k rows)");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS {DISKANN_INDEX} \
         ON file_chunks USING diskann (embedding_v2 vector_cosine_ops)"
    )))
    .execute(pool)
    .await?;

    // Reclaim the HNSW index's RAM — but only once the diskann index is VALID, so a
    // failed/aborted build leaves the HNSW fallback intact.
    let diskann_valid: Option<bool> = sqlx::query_scalar(
        "SELECT i.indisvalid FROM pg_class c JOIN pg_index i ON i.indexrelid = c.oid \
         WHERE c.relname = $1",
    )
    .bind(DISKANN_INDEX)
    .fetch_optional(pool)
    .await?;

    if diskann_valid == Some(true) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP INDEX IF EXISTS {HNSW_INDEX}"
        )))
        .execute(pool)
        .await?;
        info!(
            "v76 diskann_ann: diskann index valid; dropped the HNSW index {HNSW_INDEX} to reclaim RAM"
        );
    } else {
        warn!(
            "v76 diskann_ann: diskann index did not report valid; keeping the HNSW index as a \
             fallback (a re-run will retry the diskann build)"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(DISKANN_ANN, 76);
        assert_eq!(DISKANN_ANN_NAME, "diskann_ann");
    }
}
