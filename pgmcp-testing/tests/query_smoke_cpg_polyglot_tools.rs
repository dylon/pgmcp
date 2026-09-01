//! Integration-coverage smoke tests for the P6f/P7b/P7f tools
//! (`route_query`, `analyze_code`, `program_slice`, `data_flow_query`,
//! `structural_pattern_search`, `polyglot_references`).
//!
//! Satisfies the `query_inventory_vs_coverage::every_dispatched_tool_has_an_
//! integration_test` gate: every dispatched tool must be reachable via
//! `call_tool_cli` in a passing test. Like the other `query_smoke_*` layers,
//! these assert the call returns `Ok` (a well-formed JSON envelope) — not
//! algorithmic correctness. The three CPG tools resolve the project then hit a
//! nonexistent file, so they take their graceful "no CPG for this file" path
//! (Ok, empty); `polyglot_references` queries an empty `polyglot_links`;
//! `route_query` is deterministic and DB-free.

use crate::common::{server_with_pool, text_of};
use pgmcp::db::disk_read::legacy_metadata_content_hash;
use pgmcp_testing::pool_tool_helpers::seed_project;
use pgmcp_testing::require_test_db;
use serde_json::json;
use tempfile::TempDir;

#[tokio::test]
async fn tool_route_query_classifies_ok() {
    let db = require_test_db!();
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli(
            "route_query",
            json!({"query": "how does the embedding cache work"}),
        )
        .await
        .expect("route_query must return Ok");
    let v: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("json");
    assert!(v["intent"].is_string(), "route_query must return an intent");
    assert!(
        v["recommended_tools"].is_array(),
        "route_query must recommend tools"
    );
}

#[tokio::test]
async fn tool_analyze_code_ok_on_empty_project() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    seed_project(&pool, "cpg-analysis", "/ws/cpg-analysis").await;
    let server = server_with_pool(pool);
    let result = server
        .call_tool_cli(
            "analyze_code",
            json!({
                "project": "cpg-analysis",
                "analyses": ["scc", "recursion", "time_complexity", "space_complexity"]
            }),
        )
        .await
        .expect("analyze_code must return Ok on a project with no indexed files");
    let v: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("json envelope");
    assert_eq!(v["project"].as_str(), Some("cpg-analysis"));
    assert_eq!(v["coverage"]["selected_files"].as_u64(), Some(0));
    assert!(v["direct_recursion"].is_array());
    assert!(v["mutual_recursion"].is_array());
}

#[tokio::test]
async fn tool_analyze_code_includes_legacy_oversized_source() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let root = TempDir::new().expect("temporary project root");
    let source_path = root.path().join("src/oversized.rs");
    std::fs::create_dir_all(source_path.parent().expect("source parent"))
        .expect("create source directory");
    let source = "pub fn recursive() { recursive(); }\n";
    std::fs::write(&source_path, source).expect("write oversized fixture");
    let metadata = std::fs::metadata(&source_path).expect("source metadata");
    let legacy_hash = legacy_metadata_content_hash(&metadata).expect("legacy identity");
    let project_id = seed_project(
        &pool,
        "cpg-legacy-oversized",
        root.path().to_str().expect("UTF-8 project root"),
    )
    .await;
    sqlx::query(
        "INSERT INTO indexed_files
            (project_id, path, relative_path, language, size_bytes, content,
             content_hash, line_count, truncated, content_recoverable_from_disk, modified_at)
         VALUES ($1, $2, 'src/oversized.rs', 'rust', $3, NULL, $4, 1, TRUE, FALSE, NOW())",
    )
    .bind(project_id)
    .bind(source_path.to_str().expect("UTF-8 source path"))
    .bind(source.len() as i64)
    .bind(legacy_hash)
    .execute(&pool)
    .await
    .expect("seed legacy oversized source");

    let server = server_with_pool(pool);
    let result = server
        .call_tool_cli(
            "analyze_code",
            json!({
                "project": "cpg-legacy-oversized",
                "file_path": "src/oversized.rs",
                "analyses": ["scc", "recursion", "time_complexity", "space_complexity"]
            }),
        )
        .await
        .expect("legacy oversized file analysis must return an explicit report");
    let report: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("analysis report JSON");

    assert_eq!(report["coverage"]["selected_files"].as_u64(), Some(1));
    assert_eq!(report["coverage"]["analyzed_files"].as_u64(), Some(1));
    assert_eq!(
        report["coverage"]["storage_limited_files_analyzed"].as_u64(),
        Some(1)
    );
    assert_eq!(
        report["coverage"]["oversized_files_skipped"].as_u64(),
        Some(0)
    );
    assert_eq!(report["coverage"]["failed_files"].as_u64(), Some(0));
    assert_eq!(report["coverage"]["complete"].as_bool(), Some(true));
    assert!(
        report["function_total"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "the large source must contribute functions, not merely count as visited"
    );
    assert!(
        report["recursion"]["direct_total"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "the recursive bug pattern in the large source must be reported"
    );
}

#[tokio::test]
async fn tool_analyze_code_reports_storage_limited_source_failure() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let root = TempDir::new().expect("temporary project root");
    let source_path = root.path().join("src/stale.rs");
    std::fs::create_dir_all(source_path.parent().expect("source parent"))
        .expect("create source directory");
    let source = "pub fn current_source() {}\n";
    std::fs::write(&source_path, source).expect("write current source");
    let project_id = seed_project(
        &pool,
        "cpg-storage-limited-failure",
        root.path().to_str().expect("UTF-8 project root"),
    )
    .await;
    sqlx::query(
        "INSERT INTO indexed_files
            (project_id, path, relative_path, language, size_bytes, content,
             content_hash, line_count, truncated, content_recoverable_from_disk, modified_at)
         VALUES ($1, $2, 'src/stale.rs', 'rust', $3, NULL, $4, 1, TRUE, TRUE, NOW())",
    )
    .bind(project_id)
    .bind(source_path.to_str().expect("UTF-8 source path"))
    .bind(source.len() as i64)
    .bind(pgmcp::db::disk_read::content_hash_i64(
        b"pub fn previously_indexed() {}\n",
    ))
    .execute(&pool)
    .await
    .expect("seed stale storage-limited source");

    let server = server_with_pool(pool);
    let result = server
        .call_tool_cli(
            "analyze_code",
            json!({
                "project": "cpg-storage-limited-failure",
                "analyses": ["time_complexity"]
            }),
        )
        .await
        .expect("project analysis should report a per-file failure");
    let report: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("analysis report JSON");

    assert_eq!(report["coverage"]["selected_files"].as_u64(), Some(1));
    assert_eq!(report["coverage"]["analyzed_files"].as_u64(), Some(0));
    assert_eq!(
        report["coverage"]["storage_limited_files_failed"].as_u64(),
        Some(1)
    );
    assert_eq!(report["coverage"]["failed_files"].as_u64(), Some(1));
    assert_eq!(report["coverage"]["complete"].as_bool(), Some(false));
    assert_eq!(
        report["coverage"]["failures_by_kind"]["stale_source"].as_u64(),
        Some(1)
    );
    assert_eq!(
        report["coverage"]["failed_file_examples"][0]["file"].as_str(),
        Some("src/stale.rs")
    );
}

#[tokio::test]
async fn tool_program_slice_ok_on_missing_file() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    seed_project(&pool, "cpg-slice", "/ws/cpg-slice").await;
    let server = server_with_pool(pool);
    server
        .call_tool_cli(
            "program_slice",
            json!({"project": "cpg-slice", "file_path": "src/absent.rs", "line": 1}),
        )
        .await
        .expect("program_slice must return Ok (graceful) for a project with no such file");
}

#[tokio::test]
async fn tool_data_flow_query_ok_on_missing_file() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    seed_project(&pool, "cpg-dfq", "/ws/cpg-dfq").await;
    let server = server_with_pool(pool);
    server
        .call_tool_cli(
            "data_flow_query",
            json!({
                "project": "cpg-dfq",
                "file_path": "src/absent.rs",
                "from": {"variable": "a"},
                "to": {"variable": "b"}
            }),
        )
        .await
        .expect("data_flow_query must return Ok (graceful) for a project with no such file");
}

#[tokio::test]
async fn tool_structural_pattern_search_ok_on_empty_project() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    seed_project(&pool, "cpg-pat", "/ws/cpg-pat").await;
    let server = server_with_pool(pool);
    server
        .call_tool_cli(
            "structural_pattern_search",
            json!({
                "project": "cpg-pat",
                "pattern": {"nodes": [{"index": 0, "kind": "If"}], "edges": []}
            }),
        )
        .await
        .expect("structural_pattern_search must return Ok on a project with no files");
}

#[tokio::test]
async fn tool_polyglot_references_ok_on_empty_links() {
    let db = require_test_db!();
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli(
            "polyglot_references",
            json!({"source": {"name": "some_contract"}}),
        )
        .await
        .expect("polyglot_references must return Ok against an empty polyglot_links table");
    let _v: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("json envelope");
}
