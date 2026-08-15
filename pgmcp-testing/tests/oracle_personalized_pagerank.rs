//! Real-PostgreSQL output oracles for libcpg-backed personalized PageRank.

use crate::common::{server_with_pool, text_of};
use pgmcp::mcp::server::McpServer;
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

async fn personalized_pagerank_body(
    server: &McpServer,
    seed_files: serde_json::Value,
    limit: Option<i32>,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "project": "graph-proj",
        "seed_files": seed_files,
        "damping": 0.85
    });
    if let Some(limit) = limit {
        params["limit"] = serde_json::json!(limit);
    }
    let result = server
        .call_tool_cli("personalized_pagerank", params)
        .await
        .expect("personalized-PageRank tool");
    serde_json::from_str(&text_of(&result)).expect("JSON tool result")
}

#[tokio::test]
async fn personalized_pagerank_reports_the_exact_seeded_file_ranking() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);
    let body = personalized_pagerank_body(&server, serde_json::json!(["core/a.rs"]), None).await;

    assert_eq!(
        body,
        serde_json::json!({
            "project": "graph-proj",
            "seeds": ["core/a.rs"],
            "damping": 0.85,
            "files": [
                {
                    "path": "core/a.rs",
                    "ppr_score": 0.38872663809005625
                },
                {
                    "path": "core/b.rs",
                    "ppr_score": 0.3304176423765478
                },
                {
                    "path": "core/c.rs",
                    "ppr_score": 0.28085571953339594
                },
                {
                    "path": "api/api.rs",
                    "ppr_score": 0.0
                },
                {
                    "path": "util/util.rs",
                    "ppr_score": 0.0
                }
            ],
            "iterations": 86,
            "converged": true,
            "effect_breakdown": [],
            "guidance": "Personalized PageRank rates every file by its proximity to the seed set under random-walk-with-restart. Use for blast-radius / impact analysis from a known change."
        })
    );
}

#[tokio::test]
async fn personalized_pagerank_preserves_envelopes_and_rejects_invalid_damping() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);
    let unmatched =
        personalized_pagerank_body(&server, serde_json::json!(["missing.rs"]), None).await;
    assert_eq!(
        unmatched,
        serde_json::json!({
            "project": "graph-proj",
            "error": "No seed files matched any indexed paths",
            "seed_files": ["missing.rs"]
        })
    );

    let limited =
        personalized_pagerank_body(&server, serde_json::json!(["core/a.rs"]), Some(i32::MIN)).await;
    assert_eq!(limited["files"], serde_json::json!([]));

    for damping in [-0.01, 1.01] {
        let error = server
            .call_tool_cli(
                "personalized_pagerank",
                serde_json::json!({
                    "project": "graph-proj",
                    "seed_files": ["core/a.rs"],
                    "damping": damping
                }),
            )
            .await
            .expect_err("out-of-range damping must fail closed");
        assert!(
            error
                .to_string()
                .contains("damping must be finite and in [0, 1]"),
            "unexpected invalid-damping error: {error}"
        );
    }
}
