//! RC2 regression — symbol extraction recovers content-NULL files from disk.
//!
//! The asymmetric-storage policy stores `indexed_files.content = NULL` for
//! plain-text files cheap to re-read from disk (keeping only `content_hash`).
//! The extraction cron must recover such a file's text from disk — verified
//! against `content_hash` — and parse it, instead of skipping it. The old
//! `content IS NOT NULL` gate left ~90% of an actively-reindexed project (incl.
//! pgmcp's own `src/`) unextracted. A hash mismatch (file edited since
//! indexing) must skip the file AND leave the watermark before it (F1) so the
//! next run retries it.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use pgmcp::cron::symbol_extraction;
use pgmcp::db::DbClient;
use pgmcp::db::disk_read::{content_hash_i64, legacy_metadata_content_hash};
use pgmcp::stats::tracker::StatsTracker;
use pgmcp_testing::require_test_db;
use sqlx::PgPool;

async fn seed_project(pool: &PgPool, name: &str, path: &str) -> i32 {
    sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3)
         ON CONFLICT (path) DO UPDATE SET name = $3 RETURNING id",
    )
    .bind("/ws")
    .bind(path)
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("project")
}

/// Insert a content-NULL row whose bytes live on disk at `abs_path`, with the
/// given `content_hash` (pass a deliberately wrong value to exercise the
/// mismatch path).
async fn seed_disk_backed_file(
    pool: &PgPool,
    project_id: i32,
    abs_path: &str,
    relative_path: &str,
    content_hash: i64,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO indexed_files
            (project_id, path, relative_path, language, size_bytes, content,
             content_recoverable_from_disk, content_hash, line_count, modified_at)
         VALUES ($1, $2, $3, 'rust', 1, NULL, TRUE, $4, 1, NOW())
         ON CONFLICT (path) DO UPDATE SET
            content = NULL, content_recoverable_from_disk = TRUE,
            content_hash = $4, modified_at = NOW()
         RETURNING id",
    )
    .bind(project_id)
    .bind(abs_path)
    .bind(relative_path)
    .bind(content_hash)
    .fetch_one(pool)
    .await
    .expect("file")
}

fn scratch_file(tag: &str, body: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("pgmcp_rc2_{}_{}.rs", std::process::id(), tag));
    std::fs::write(&path, body).expect("write scratch source");
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn content_null_on_disk_file_is_extracted_from_disk() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let project_id = seed_project(&pool, "rc2-disk", "/ws/rc2-disk").await;

    let body = "pub fn alpha_beta_gamma() {}\n";
    let path = scratch_file("hit", body);
    let abs = path.to_str().expect("utf8 path").to_string();
    let file_id = seed_disk_backed_file(
        &pool,
        project_id,
        &abs,
        "src/alpha.rs",
        content_hash_i64(body.as_bytes()),
    )
    .await;

    let db_client: Arc<dyn DbClient> = Arc::new(pool.clone());
    let stats = Arc::new(StatsTracker::new());
    symbol_extraction::run_symbol_extraction_for_project(db_client.as_ref(), &stats, "rc2-disk")
        .await;
    let _ = std::fs::remove_file(&path);

    let symbol_present: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM file_symbols WHERE file_id = $1 AND name = 'alpha_beta_gamma')",
    )
    .bind(file_id)
    .fetch_one(&pool)
    .await
    .expect("symbol lookup");
    assert!(
        symbol_present,
        "a content-NULL on-disk file must be extracted via the hash-verified disk fast-path"
    );
    assert!(
        stats.symbol_extraction_disk_reads.load(Ordering::Acquire) >= 1,
        "expected at least one hash-verified disk read counter increment"
    );

    // Incremental-skip (RC2 (c)): force a full re-scan (clear the watermark) and
    // re-run — the unchanged file's content_hash now equals its
    // extracted_content_hash, so it is skipped without a re-parse.
    sqlx::query("DELETE FROM pgmcp_metadata WHERE key = 'symbol_extraction_last_run:' || $1::text")
        .bind(project_id)
        .execute(&pool)
        .await
        .expect("clear watermark");
    let stats2 = Arc::new(StatsTracker::new());
    let path2 = scratch_file("hit", body); // recreate on disk for the (skipped) read path
    symbol_extraction::run_symbol_extraction_for_project(db_client.as_ref(), &stats2, "rc2-disk")
        .await;
    let _ = std::fs::remove_file(&path2);
    assert!(
        stats2
            .symbol_extraction_unchanged_skips
            .load(Ordering::Acquire)
            >= 1,
        "an unchanged file must be incremental-skipped on a full re-scan"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_oversized_file_is_extracted_without_reindex() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let project_id = seed_project(&pool, "rc2-legacy-oversized", "/ws/rc2-legacy-oversized").await;

    let body = "pub fn legacy_oversized_symbol() {}\n";
    let path = scratch_file("legacy_oversized", body);
    let metadata = std::fs::metadata(&path).expect("legacy source metadata");
    let legacy_hash = legacy_metadata_content_hash(&metadata).expect("legacy metadata identity");
    let file_id: i64 = sqlx::query_scalar(
        "INSERT INTO indexed_files
            (project_id, path, relative_path, language, size_bytes, content,
             content_recoverable_from_disk, content_hash, line_count, truncated, modified_at)
         VALUES ($1, $2, 'src/legacy.rs', 'rust', $3, NULL, FALSE, $4, 1, TRUE, NOW())
         RETURNING id",
    )
    .bind(project_id)
    .bind(path.to_str().expect("UTF-8 source path"))
    .bind(body.len() as i64)
    .bind(legacy_hash)
    .fetch_one(&pool)
    .await
    .expect("seed legacy oversized row");

    let db_client: Arc<dyn DbClient> = Arc::new(pool.clone());
    let stats = Arc::new(StatsTracker::new());
    symbol_extraction::run_symbol_extraction_for_project(
        db_client.as_ref(),
        &stats,
        "rc2-legacy-oversized",
    )
    .await;
    let _ = std::fs::remove_file(&path);

    let symbol_present: bool = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM file_symbols
              WHERE file_id = $1 AND name = 'legacy_oversized_symbol'
         )",
    )
    .bind(file_id)
    .fetch_one(&pool)
    .await
    .expect("legacy symbol lookup");
    assert!(
        symbol_present,
        "pre-v85 oversized placeholders must be analyzed without a full reindex"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn content_null_hash_mismatch_is_skipped_and_not_watermarked() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let project_id = seed_project(&pool, "rc2-mismatch", "/ws/rc2-mismatch").await;

    let body = "pub fn delta_epsilon() {}\n";
    let path = scratch_file("mismatch", body);
    let abs = path.to_str().expect("utf8 path").to_string();
    // Deliberately wrong hash → the disk read must be rejected as a mismatch.
    let file_id = seed_disk_backed_file(&pool, project_id, &abs, "src/delta.rs", 0x0bad_c0de).await;
    let modified_at: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT modified_at FROM indexed_files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&pool)
            .await
            .expect("modified_at");

    let db_client: Arc<dyn DbClient> = Arc::new(pool.clone());
    let stats = Arc::new(StatsTracker::new());
    symbol_extraction::run_symbol_extraction_for_project(
        db_client.as_ref(),
        &stats,
        "rc2-mismatch",
    )
    .await;
    let _ = std::fs::remove_file(&path);

    let symbol_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM file_symbols WHERE file_id = $1")
            .bind(file_id)
            .fetch_one(&pool)
            .await
            .expect("symbol count");
    assert_eq!(
        symbol_count, 0,
        "a hash-mismatch file must yield no symbols"
    );
    assert!(
        stats
            .symbol_extraction_disk_hash_mismatches
            .load(Ordering::Acquire)
            >= 1,
        "expected a disk hash-mismatch to be counted"
    );

    // F1: the watermark must stay strictly before the skipped file's
    // modified_at, so the file is re-listed (and retried) on the next run.
    let watermark: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT value::timestamptz FROM pgmcp_metadata
         WHERE key = 'symbol_extraction_last_run:' || $1::text",
    )
    .bind(project_id)
    .fetch_optional(&pool)
    .await
    .expect("watermark query");
    assert!(
        matches!(watermark, Some(wm) if wm < modified_at),
        "F1: watermark must stay before the skipped file's modified_at; got {watermark:?} vs {modified_at}"
    );
}

/// Insert a duplicate-pointer row in the PRE-FIX broken state: `content = NULL`
/// AND `content_recoverable_from_disk = FALSE`. This is exactly the shape that
/// stranded Lean's many generated/duplicate files (3204 files → 289 symbols).
/// Fix 1 (canonical-follow COALESCE in `fetch_file_content_batch`) must repair it
/// WITHOUT a re-index. The duplicate's own `path` need not exist on disk — the
/// fix reads the canonical's path.
async fn seed_duplicate_pointer_legacy(
    pool: &PgPool,
    project_id: i32,
    abs_path: &str,
    relative_path: &str,
    content_hash: i64,
    canonical_file_id: i64,
) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO indexed_files
            (project_id, path, relative_path, language, size_bytes, content,
             content_recoverable_from_disk, content_hash, line_count, modified_at,
             duplicate_of_file_id)
         VALUES ($1, $2, $3, 'rust', 1, NULL, FALSE, $4, 1, NOW(), $5)
         ON CONFLICT (path) DO UPDATE SET
            content = NULL, content_recoverable_from_disk = FALSE,
            content_hash = $4, duplicate_of_file_id = $5, modified_at = NOW()
         RETURNING id",
    )
    .bind(project_id)
    .bind(abs_path)
    .bind(relative_path)
    .bind(content_hash)
    .bind(canonical_file_id)
    .fetch_one(pool)
    .await
    .expect("duplicate file")
}

/// Fix 1 — a duplicate-pointer row (even in the pre-fix `recoverable = FALSE`
/// state) extracts its symbols by following `duplicate_of_file_id` to the
/// canonical, repairing already-indexed duplicates without a re-index, and is
/// NOT counted as `disk_not_recoverable`.
#[tokio::test(flavor = "multi_thread")]
async fn duplicate_pointer_extracts_via_canonical_without_reindex() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let project_id = seed_project(&pool, "rc2-dup", "/ws/rc2-dup").await;

    let body = "pub fn zeta_eta_theta() {}\n";
    let path = scratch_file("dupcanon", body);
    let abs = path.to_str().expect("utf8 path").to_string();
    let hash = content_hash_i64(body.as_bytes());
    // Canonical: content-NULL, recoverable, real bytes on disk.
    let canon_id = seed_disk_backed_file(&pool, project_id, &abs, "src/canon.rs", hash).await;
    // Duplicate pointer in the broken state, at a path that need not exist.
    let dup_id = seed_duplicate_pointer_legacy(
        &pool,
        project_id,
        "/ws/rc2-dup/src/dup.rs",
        "src/dup.rs",
        hash,
        canon_id,
    )
    .await;

    let db_client: Arc<dyn DbClient> = Arc::new(pool.clone());
    let stats = Arc::new(StatsTracker::new());
    symbol_extraction::run_symbol_extraction_for_project(db_client.as_ref(), &stats, "rc2-dup")
        .await;
    let _ = std::fs::remove_file(&path);

    let dup_has_symbol: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM file_symbols WHERE file_id = $1 AND name = 'zeta_eta_theta')",
    )
    .bind(dup_id)
    .fetch_one(&pool)
    .await
    .expect("dup symbol lookup");
    assert!(
        dup_has_symbol,
        "a duplicate-pointer row (even recoverable=FALSE) must extract via the canonical-follow COALESCE — repairing already-indexed duplicates without a re-index"
    );
    assert_eq!(
        stats
            .symbol_extraction_disk_not_recoverable
            .load(Ordering::Acquire),
        0,
        "the duplicate must NOT be counted as not-recoverable (that conflation hid the Lean coverage bug)"
    );
}

/// Fix 2 — `insert_duplicate_file` marks a plain-text duplicate as
/// recoverable-from-disk (defense-in-depth so a direct, un-joined read still
/// recovers its text); a document-language duplicate stays non-recoverable.
#[tokio::test(flavor = "multi_thread")]
async fn insert_duplicate_file_marks_plaintext_recoverable() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let project_id = seed_project(&pool, "rc2-dupins", "/ws/rc2-dupins").await;

    let body = "pub fn iota_kappa() {}\n";
    let path = scratch_file("dupins", body);
    let abs = path.to_str().expect("utf8 path").to_string();
    let hash = content_hash_i64(body.as_bytes());
    let canon_id = seed_disk_backed_file(&pool, project_id, &abs, "src/c2.rs", hash).await;
    let _ = std::fs::remove_file(&path);

    let plain_dup = pgmcp::db::queries::insert_duplicate_file(
        &pool,
        project_id,
        "/ws/rc2-dupins/src/d2.rs",
        "src/d2.rs",
        "rust",
        body.len() as i64,
        hash,
        canon_id,
        chrono::Utc::now(),
    )
    .await
    .expect("insert plain-text duplicate")
    .expect("canonical row still exists");
    let plain_recoverable: bool =
        sqlx::query_scalar("SELECT content_recoverable_from_disk FROM indexed_files WHERE id = $1")
            .bind(plain_dup)
            .fetch_one(&pool)
            .await
            .expect("plain recoverable flag");
    assert!(
        plain_recoverable,
        "a plain-text duplicate must be marked recoverable-from-disk"
    );

    let doc_dup = pgmcp::db::queries::insert_duplicate_file(
        &pool,
        project_id,
        "/ws/rc2-dupins/docs/d2.pdf",
        "docs/d2.pdf",
        "pdf",
        body.len() as i64,
        hash,
        canon_id,
        chrono::Utc::now(),
    )
    .await
    .expect("insert document duplicate")
    .expect("canonical row still exists");
    let doc_recoverable: bool =
        sqlx::query_scalar("SELECT content_recoverable_from_disk FROM indexed_files WHERE id = $1")
            .bind(doc_dup)
            .fetch_one(&pool)
            .await
            .expect("doc recoverable flag");
    assert!(
        !doc_recoverable,
        "a document-language duplicate must stay non-recoverable (its canonical stores inline text)"
    );
}
