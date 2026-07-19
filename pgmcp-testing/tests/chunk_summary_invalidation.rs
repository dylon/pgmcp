//! P6c — `file_chunks` content-change summary invalidation.
//!
//! A precomputed `chunk_summary` must survive a re-index that leaves a chunk's
//! content unchanged, but be dropped (→ NULL, so the summary batch regenerates it)
//! when the content actually changes. The invalidation lives in the `ON CONFLICT
//! DO UPDATE` clause of the three `file_chunks` content-upsert paths
//! (`src/db/queries/chunks.rs`) as `chunk_summary = CASE WHEN content IS DISTINCT
//! FROM EXCLUDED.content THEN NULL ELSE chunk_summary END`. This exercises that
//! clause end-to-end through the real `insert_chunk` writer.
//!
//! Requires a provisioned test DB (`require_test_db!`); a no-op where absent.

use pgmcp::db::queries::insert_chunk;
use pgmcp_testing::pool_tool_helpers::{seed_file, seed_project};
use pgmcp_testing::require_test_db;

async fn summary_of(pool: &sqlx::PgPool, file_id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT chunk_summary FROM file_chunks WHERE file_id = $1 AND chunk_index = 0",
    )
    .bind(file_id)
    .fetch_one(pool)
    .await
    .expect("select chunk_summary")
}

async fn set_summary(pool: &sqlx::PgPool, file_id: i64) {
    sqlx::query(
        "UPDATE file_chunks SET chunk_summary = 'defines a thing',
                                chunk_summary_sig = 'test-model/extractive-v1'
         WHERE file_id = $1 AND chunk_index = 0",
    )
    .bind(file_id)
    .execute(pool)
    .await
    .expect("set summary");
}

#[tokio::test(flavor = "multi_thread")]
async fn content_change_invalidates_summary_but_reindex_preserves_it() {
    let db = require_test_db!();
    let pool = db.pool();

    let project = seed_project(pool, "p6c-inval", "/ws/p6c-inval").await;
    let file = seed_file(pool, project, "/ws/p6c-inval/src/lib.rs", "src/lib.rs").await;
    let embedding = vec![0.1_f32; 1024];

    // Initial write, then stamp a summary as if the batch had run.
    insert_chunk(pool, file, 0, "fn original() {}", 1, 1, &embedding)
        .await
        .expect("initial insert");
    set_summary(pool, file).await;
    assert_eq!(
        summary_of(pool, file).await.as_deref(),
        Some("defines a thing"),
        "precondition: summary stamped"
    );

    // Re-index with IDENTICAL content → the summary must be preserved (no wasted
    // regeneration).
    insert_chunk(pool, file, 0, "fn original() {}", 1, 1, &embedding)
        .await
        .expect("reindex identical");
    assert_eq!(
        summary_of(pool, file).await.as_deref(),
        Some("defines a thing"),
        "re-indexing identical content must PRESERVE the summary"
    );

    // Re-index with CHANGED content → the stale summary must be invalidated.
    insert_chunk(pool, file, 0, "fn changed() { todo!() }", 1, 1, &embedding)
        .await
        .expect("reindex changed");
    assert_eq!(
        summary_of(pool, file).await,
        None,
        "changing content must NULL the stale summary so the batch regenerates it"
    );
}
