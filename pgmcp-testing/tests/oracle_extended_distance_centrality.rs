//! Real-PostgreSQL oracles for libcpg-backed distance centralities.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;
use sqlx::PgPool;

async fn metric(pool: PgPool, metric: &str, limit: Option<u64>) -> serde_json::Value {
    let server = server_with_pool(pool);
    let mut params = serde_json::json!({"project": "graph-proj", "metric": metric});
    if let Some(limit) = limit {
        params["limit"] = limit.into();
    }
    let result = server
        .call_tool_cli("extended_centrality", params)
        .await
        .expect("extended centrality tool");
    serde_json::from_str(&text_of(&result)).expect("JSON tool result")
}

#[tokio::test]
async fn harmonic_reports_exact_ranked_file_scores() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let body = metric(pool, "harmonic", None).await;

    assert_eq!(body["project"], "graph-proj");
    assert_eq!(body["metric"], "harmonic");
    assert_eq!(body["scope"], "file");
    assert_eq!(
        body["results"],
        serde_json::json!([
            {"file": "core/a.rs", "score": 0.875},
            {"file": "util/util.rs", "score": 0.75},
            {"file": "core/b.rs", "score": 0.7083333333333334},
            {"file": "core/c.rs", "score": 0.7083333333333334},
            {"file": "api/api.rs", "score": 0.5416666666666666}
        ])
    );
}

#[tokio::test]
async fn closeness_reports_exact_scores_and_applies_limit() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let body = metric(pool, "closeness", Some(3)).await;

    assert_eq!(body["project"], "graph-proj");
    assert_eq!(body["metric"], "closeness");
    assert_eq!(body["scope"], "file");
    assert_eq!(
        body["results"],
        serde_json::json!([
            {"file": "core/a.rs", "score": 0.8},
            {"file": "util/util.rs", "score": 0.6666666666666666},
            {"file": "core/b.rs", "score": 0.5714285714285714}
        ])
    );
}
