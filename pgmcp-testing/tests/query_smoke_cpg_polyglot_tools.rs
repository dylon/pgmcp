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
use pgmcp_testing::pool_tool_helpers::seed_project;
use pgmcp_testing::require_test_db;
use serde_json::json;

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
