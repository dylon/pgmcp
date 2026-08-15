//! Real-PostgreSQL output oracles for libcpg-backed spectral analysis and WL
//! structural clones.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

async fn spectral_body(pool: sqlx::PgPool, wl_iterations: Option<i32>) -> serde_json::Value {
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);
    let mut params = serde_json::json!({"project": "graph-proj"});
    if let Some(iterations) = wl_iterations {
        params["wl_iterations"] = serde_json::json!(iterations);
    }

    let result = server
        .call_tool_cli("spectral_analysis", params)
        .await
        .expect("spectral-analysis tool");
    serde_json::from_str(&text_of(&result)).expect("JSON tool result")
}

#[tokio::test]
async fn spectral_analysis_reports_exact_default_spectral_partition_and_wl_classes() {
    let db = require_test_db!();
    let body = spectral_body(db.pool().clone(), None).await;

    assert_eq!(body["project"], serde_json::json!("graph-proj"));
    assert_eq!(body["scope"], serde_json::json!("file"));
    assert_eq!(body["node_count"], serde_json::json!(5));
    assert_eq!(
        body["spectral_skipped_large_graph"],
        serde_json::json!(false)
    );
    assert_eq!(
        body["spectral"],
        serde_json::json!({
            "algebraic_connectivity": "0.5188",
            "band": "robustly connected",
            "converged": true,
            "bisection_size_a": 3,
            "bisection_size_b": 2,
            "bisection_a_sample": ["core/a.rs", "core/b.rs", "core/c.rs"],
            "bisection_b_sample": ["util/util.rs", "api/api.rs"]
        })
    );
    assert_eq!(body["wl_iterations"], serde_json::json!(2));
    assert_eq!(body["structural_clone_class_count"], serde_json::json!(1));
    assert_eq!(
        body["structural_clone_classes"],
        serde_json::json!([{
            "size": 2,
            "members": ["core/b.rs", "core/c.rs"]
        }])
    );
}

#[tokio::test]
async fn spectral_analysis_preserves_the_public_wl_iteration_cap() {
    let db = require_test_db!();
    let body = spectral_body(db.pool().clone(), Some(i32::MAX)).await;

    assert_eq!(body["wl_iterations"], serde_json::json!(6));
    assert_eq!(body["structural_clone_class_count"], serde_json::json!(1));
    assert_eq!(
        body["structural_clone_classes"],
        serde_json::json!([{
            "size": 2,
            "members": ["core/b.rs", "core/c.rs"]
        }])
    );
}
