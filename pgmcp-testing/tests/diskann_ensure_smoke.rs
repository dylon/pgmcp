//! Smoke + idempotency coverage for the deferred pgvectorscale StreamingDiskANN
//! builder `pgmcp::db::migrations::ensure_file_chunks_diskann_index`.
//!
//! Background: migration v76 used to build the diskann index INLINE on the
//! blocking daemon-startup path. That build (a) launched a parallel worker that
//! aborts `CREATE INDEX CONCURRENTLY` with "cannot assign transaction IDs during
//! a parallel operation", and (b) — being multi-minute — tripped systemd's
//! `TimeoutStartSec` → SIGKILL → crash loop, which the migration runner then
//! retried forever. The fix moves the build into this post-READY background
//! function, spawned from `cli::daemon`. Its contract is: **graceful + idempotent
//! + never propagate a build error** (so it can never crash-loop the daemon), and
//! keep the HNSW index as the dense-ANN fallback whenever diskann is unavailable
//! or the build fails.
//!
//! This test exercises the intended, always-available path: in the test database
//! pgvectorscale is (almost certainly) NOT installed, so the `diskann` access
//! method is absent and the function must take the "keep HNSW → return Ok" branch.
//! We call it TWICE to prove it is safe to invoke every boot (idempotent). We do
//! NOT require diskann to be present — that would need a superuser
//! `CREATE EXTENSION vectorscale` in the test DB.

use pgmcp_testing::require_test_db;

#[tokio::test]
async fn ensure_file_chunks_diskann_index_is_graceful_and_idempotent() {
    let db = require_test_db!();
    let pool = db.pool().clone();

    // First call: on a stock test DB (no pgvectorscale), this detects the absent
    // `diskann` access method and returns Ok without touching the HNSW index.
    pgmcp::db::migrations::ensure_file_chunks_diskann_index(&pool)
        .await
        .expect("first ensure_file_chunks_diskann_index call must succeed (graceful no-op)");

    // Second call: proves the function is safe to run every boot — no state from
    // the first call makes the second fail.
    pgmcp::db::migrations::ensure_file_chunks_diskann_index(&pool)
        .await
        .expect("second ensure_file_chunks_diskann_index call must succeed (idempotent)");
}
