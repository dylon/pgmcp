//! Real-PostgreSQL output oracles for libcpg-backed edge betweenness.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

async fn edge_betweenness_body(pool: sqlx::PgPool, limit: Option<i32>) -> serde_json::Value {
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);
    let mut params = serde_json::json!({"project": "graph-proj"});
    if let Some(limit) = limit {
        params["limit"] = serde_json::json!(limit);
    }
    let result = server
        .call_tool_cli("edge_betweenness", params)
        .await
        .expect("edge-betweenness tool");
    serde_json::from_str(&text_of(&result)).expect("JSON tool result")
}

#[tokio::test]
async fn edge_betweenness_reports_exact_bottleneck_ranking_and_scores() {
    let db = require_test_db!();
    let body = edge_betweenness_body(db.pool().clone(), None).await;

    assert_eq!(body["project"], serde_json::json!("graph-proj"));
    assert_eq!(
        body["edges"],
        serde_json::json!([
            {"source": "core/a.rs", "target": "util/util.rs", "betweenness": 6.0},
            {"source": "util/util.rs", "target": "api/api.rs", "betweenness": 4.0},
            {"source": "core/a.rs", "target": "core/b.rs", "betweenness": 3.0},
            {"source": "core/a.rs", "target": "core/c.rs", "betweenness": 3.0},
            {"source": "core/b.rs", "target": "core/c.rs", "betweenness": 1.0}
        ])
    );
    assert_eq!(body["effect_breakdown"], serde_json::json!([]));
}

#[tokio::test]
async fn edge_betweenness_preserves_the_public_nonnegative_limit_clamp() {
    let db = require_test_db!();
    let body = edge_betweenness_body(db.pool().clone(), Some(i32::MIN)).await;

    assert_eq!(body["edges"], serde_json::json!([]));
}
