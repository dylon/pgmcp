//! Migration step 76: adopt pgvectorscale StreamingDiskANN + SBQ for the dense
//! ANN on `file_chunks.embedding_v2` when the extension is available (P6g).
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
//! # This step no longer BUILDS the index — it only records intent
//!
//! Building a StreamingDiskANN index over ~740k vectors takes *minutes* and
//! launches a parallel worker. `apply_step` runs this body INLINE on the BLOCKING
//! daemon-startup path (`run_migrations`, before `notify_ready()`), where two
//! things go wrong:
//!
//!   1. pgvectorscale's diskann build spawns a **parallel worker**, and a
//!      `CREATE INDEX CONCURRENTLY` under a parallel operation aborts hard with
//!      `ERROR: cannot assign transaction IDs during a parallel operation`.
//!   2. Even without that error, a multi-minute build on the startup critical path
//!      blows past systemd's `TimeoutStartSec` (5 min) → SIGKILL → crash loop, and
//!      `run_migrations_with_lock_retry` retries the failing step forever.
//!
//! So this migration is now a **lightweight marker**: it merely detects whether
//! the `diskann` access method is present and logs which path the daemon will
//! take. The actual build is deferred OFF the startup critical path into the
//! post-READY background task
//! [`crate::db::migrations::ensure_file_chunks_diskann_index`], spawned from
//! `cli::daemon` right after the `ensure_memory_unified_views` rebuild (same
//! discipline). That task disables the parallel worker
//! (`max_parallel_maintenance_workers = 0`, the fix for defect 1), builds on a
//! dedicated detached connection, keeps HNSW as a fallback on any failure, and
//! NEVER propagates an error — so it cannot crash-loop the service.
//!
//! # Gated on the extension being present in THIS database
//!
//! `CREATE EXTENSION vectorscale` is `superuser = true` and per-database; the
//! `pgmcp` role cannot self-create it. So both this marker and the deferred build
//! are **graceful**: they act only when the `diskann` access method exists in the
//! current database, and otherwise keep the HNSW index in place. Adoption
//! converges on the next daemon start once a superuser has run
//! `CREATE EXTENSION vectorscale CASCADE;` in the `pgmcp` database. No config flag
//! is needed — the operator controls activation by creating (or not creating) the
//! extension.
//!
//! # Replace, don't duplicate
//!
//! Keeping BOTH an HNSW and a diskann index would DEFEAT the memory goal (HNSW
//! stays resident). So the deferred builder drops the old HNSW index once the
//! diskann index is built and **valid**; the drop is guarded on the diskann
//! index's `indisvalid` so a HNSW fallback survives a failed/aborted build.

use sqlx::PgPool;
use tracing::info;

pub(super) const DISKANN_ANN: i32 = 76;
pub(super) const DISKANN_ANN_NAME: &str = "diskann_ann";

/// Marker-only migration step. The multi-minute StreamingDiskANN build is
/// deferred to the post-READY background task
/// [`crate::db::migrations::ensure_file_chunks_diskann_index`] (see the module
/// doc and `cli::daemon`); here we only record which path the daemon will take.
pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    // Is the diskann access method present in THIS database? (i.e. has a superuser
    // run `CREATE EXTENSION vectorscale` in the pgmcp DB.)
    let diskann_present: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_am WHERE amname = 'diskann')")
            .fetch_one(pool)
            .await?;

    if diskann_present {
        info!(
            "v76 diskann_ann: the `diskann` access method is present — the post-READY background \
             task `ensure_file_chunks_diskann_index` will build the StreamingDiskANN + SBQ index \
             off the startup critical path (idempotent; keeps the HNSW index until the diskann \
             build is valid)."
        );
    } else {
        // Benign, by-design (ADR-021 warn!): pgvectorscale is optional. Keep HNSW.
        tracing::warn!(
            "v76 diskann_ann: the `diskann` access method is not present in this database — \
             keeping the HNSW dense-ANN index. To adopt pgvectorscale StreamingDiskANN + SBQ \
             (½ the ANN RAM, faster p95), a superuser must run \
             `CREATE EXTENSION vectorscale CASCADE;` in the `pgmcp` database; the deferred \
             `ensure_file_chunks_diskann_index` task then builds the diskann index on the next \
             daemon start."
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
