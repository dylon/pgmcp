//! Real-PostgreSQL output oracle for the libcpg-backed connectivity boundary.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

#[tokio::test]
async fn graph_connectivity_reports_the_canonical_two_edge_partition() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "graph_connectivity",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("graph connectivity tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");
    let two_edge = &body["two_edge_connected"];

    assert_eq!(body["node_count"].as_u64(), Some(5));
    assert_eq!(two_edge["component_count"].as_u64(), Some(3));
    assert_eq!(two_edge["single_points_of_edge_failure"].as_u64(), Some(2));
    let components = two_edge["components"].as_array().expect("components");
    assert_eq!(
        components
            .iter()
            .map(|component| component["size"].as_u64().expect("component size"))
            .collect::<Vec<_>>(),
        vec![3, 1, 1]
    );
    assert_eq!(
        components[0]["members"].as_array().expect("core members"),
        &[
            serde_json::json!("core/a.rs"),
            serde_json::json!("core/b.rs"),
            serde_json::json!("core/c.rs"),
        ]
    );
}
