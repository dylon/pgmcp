//! Real-PostgreSQL output oracle for the libcpg-backed DSM boundary.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

#[tokio::test]
async fn architecture_dsm_reports_exact_visibility_classes_and_cyclic_core() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "architecture_dsm",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("architecture DSM tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(body["scope"], "file");
    assert_eq!(body["node_count"].as_u64(), Some(5));
    assert_eq!(body["propagation_cost"], "0.5600");
    assert_eq!(body["vfi_threshold"], "4.0");
    assert_eq!(body["vfo_threshold"], "2.0");
    assert_eq!(
        body["class_counts"],
        serde_json::json!({
            "core": 3,
            "shared": 0,
            "control": 2,
            "peripheral": 0
        })
    );
    assert_eq!(body["cyclic_core_size"].as_u64(), Some(3));
    assert_eq!(
        body["cyclic_core"],
        serde_json::json!([
            {"file": "core/a.rs"},
            {"file": "core/b.rs"},
            {"file": "core/c.rs"}
        ])
    );

    let fan_in = body["top_by_visibility_fan_in"]
        .as_array()
        .expect("fan-in rows");
    assert_eq!(
        fan_in
            .iter()
            .map(|row| row["node"]["file"].as_str().expect("file"))
            .collect::<Vec<_>>(),
        vec![
            "core/a.rs",
            "core/b.rs",
            "core/c.rs",
            "util/util.rs",
            "api/api.rs"
        ]
    );
    assert_eq!(fan_in[0]["visibility_fan_in"].as_u64(), Some(4));
    assert_eq!(fan_in[0]["visibility_fan_out"].as_u64(), Some(2));
    assert_eq!(fan_in[0]["class"], "core");

    let fan_out = body["top_by_visibility_fan_out"]
        .as_array()
        .expect("fan-out rows");
    assert_eq!(
        fan_out
            .iter()
            .map(|row| row["node"]["file"].as_str().expect("file"))
            .collect::<Vec<_>>(),
        vec![
            "util/util.rs",
            "api/api.rs",
            "core/a.rs",
            "core/b.rs",
            "core/c.rs"
        ]
    );
    assert_eq!(fan_out[0]["visibility_fan_in"].as_u64(), Some(1));
    assert_eq!(fan_out[0]["visibility_fan_out"].as_u64(), Some(4));
    assert_eq!(fan_out[0]["class"], "control");
}

#[tokio::test]
async fn architecture_dsm_limit_truncates_lists_but_not_totals() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "architecture_dsm",
            serde_json::json!({"project": "graph-proj", "limit": 1}),
        )
        .await
        .expect("limited architecture DSM tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(body["node_count"].as_u64(), Some(5));
    assert_eq!(body["cyclic_core_size"].as_u64(), Some(3));
    assert_eq!(body["cyclic_core"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        body["top_by_visibility_fan_in"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        body["top_by_visibility_fan_out"].as_array().map(Vec::len),
        Some(1)
    );
}
