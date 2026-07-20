//! Smoke + idempotency coverage for the deferred dense-ANN index ensures:
//! `pgmcp::db::migrations::ensure_file_chunks_diskann_index` (the `diskann`
//! backend) and `pgmcp::db::migrations::ensure_file_chunks_hnsw_dense_ann` (the
//! `hnsw` backend — the default, and the 2026-07-20 reversion path that rebuilds
//! HNSW and drops a leftover diskann index after the pgvectorscale scan-leak OOM).
//!
//! Background: migration v76 used to build the diskann index INLINE on the
//! blocking daemon-startup path. That build (a) launched a parallel worker that
//! aborts `CREATE INDEX CONCURRENTLY` with "cannot assign transaction IDs during
//! a parallel operation", and (b) — being multi-minute — tripped systemd's
//! `TimeoutStartSec` → SIGKILL → crash loop, which the migration runner then
//! retried forever. The fix moves the build into a post-READY background function,
//! spawned from `cli::daemon`, dispatched on `[vector] dense_ann_backend`. Its
//! contract is: **graceful + idempotent + never propagate a build error** (so it
//! can never crash-loop the daemon), keeping a working dense-ANN index whenever
//! the chosen backend's extension is unavailable or its build fails.
//!
//! These tests exercise the always-available paths without requiring a superuser
//! `CREATE EXTENSION vectorscale` in the test DB.

use pgmcp::config::{DenseAnnBackend, VectorConfig};
use pgmcp_testing::require_test_db;

#[tokio::test]
async fn ensure_file_chunks_diskann_index_is_graceful_and_idempotent() {
    let db = require_test_db!();
    let pool = db.pool().clone();

    // Force the diskann backend so the function does not early-return on the
    // default HNSW flag. This exercises the always-available path: in a stock test
    // DB pgvectorscale is (almost certainly) NOT installed, so the `diskann` access
    // method is absent and the function must take the "keep HNSW → return Ok" branch.
    // We do NOT require diskann to be present.
    let config = VectorConfig {
        dense_ann_backend: DenseAnnBackend::Diskann,
        ..VectorConfig::default()
    };

    // First call: detects the absent `diskann` access method and returns Ok
    // without touching the HNSW index.
    pgmcp::db::migrations::ensure_file_chunks_diskann_index(&pool, &config)
        .await
        .expect("first ensure_file_chunks_diskann_index call must succeed (graceful no-op)");

    // Second call: proves the function is safe to run every boot (idempotent).
    pgmcp::db::migrations::ensure_file_chunks_diskann_index(&pool, &config)
        .await
        .expect("second ensure_file_chunks_diskann_index call must succeed (idempotent)");
}

#[tokio::test]
async fn diskann_ensure_is_a_noop_under_default_hnsw_backend() {
    let db = require_test_db!();
    let pool = db.pool().clone();

    // The default backend is HNSW, so the diskann ensure must early-return Ok
    // WITHOUT touching any index — the flag alone governs the backend, even where
    // pgvectorscale happens to be installed.
    let config = VectorConfig::default();
    assert_eq!(config.dense_ann_backend, DenseAnnBackend::Hnsw);

    pgmcp::db::migrations::ensure_file_chunks_diskann_index(&pool, &config)
        .await
        .expect("diskann ensure under the default HNSW backend must be a graceful no-op");
}

#[tokio::test]
async fn ensure_file_chunks_hnsw_dense_ann_is_graceful_and_idempotent() {
    let db = require_test_db!();
    let pool = db.pool().clone();

    // The HNSW-backend ensure builds `idx_file_chunks_embedding_v2` if absent, then
    // drops any leftover diskann index. On a stock test DB migrations already
    // created the HNSW index and no diskann index exists, so both steps no-op.
    // Safe to run twice (idempotent).
    let config = VectorConfig::default();

    pgmcp::db::migrations::ensure_file_chunks_hnsw_dense_ann(&pool, &config)
        .await
        .expect("first ensure_file_chunks_hnsw_dense_ann call must succeed");

    pgmcp::db::migrations::ensure_file_chunks_hnsw_dense_ann(&pool, &config)
        .await
        .expect("second ensure_file_chunks_hnsw_dense_ann call must succeed (idempotent)");
}
