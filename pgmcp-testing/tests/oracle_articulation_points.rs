//! Real-PostgreSQL output oracle for the libcpg-backed cut-structure boundary.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

#[tokio::test]
async fn articulation_points_reports_ranked_cut_vertices_and_canonical_bridges() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "articulation_points",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("articulation points tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(body["scope"], "file");
    assert_eq!(body["articulation_point_count"].as_u64(), Some(2));
    assert_eq!(body["bridge_count"].as_u64(), Some(2));
    assert_eq!(
        body["articulation_points"],
        serde_json::json!([
            {"file": "core/a.rs", "degree": 3},
            {"file": "util/util.rs", "degree": 3}
        ])
    );
    assert_eq!(
        body["bridges"],
        serde_json::json!([
            {"from": {"file": "core/a.rs"}, "to": {"file": "util/util.rs"}},
            {"from": {"file": "util/util.rs"}, "to": {"file": "api/api.rs"}}
        ])
    );
}

#[tokio::test]
async fn articulation_points_applies_limit_without_truncating_totals() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "articulation_points",
            serde_json::json!({"project": "graph-proj", "limit": 1}),
        )
        .await
        .expect("limited articulation points tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(body["articulation_point_count"].as_u64(), Some(2));
    assert_eq!(body["bridge_count"].as_u64(), Some(2));
    assert_eq!(
        body["articulation_points"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(body["bridges"].as_array().map(Vec::len), Some(1));
}
