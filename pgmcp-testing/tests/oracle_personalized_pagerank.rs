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

#[tokio::test]
async fn code_ppr_search_reports_the_weighted_graph_ranking() {
    // Captured from the legacy pgmcp kernel before the libcpg caller swap.
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "code_ppr_search",
            serde_json::json!({
                "project": "graph-proj",
                "query": "personalized graph retrieval",
                "k": 5,
                "max_seeds": 5,
                "alpha": 0.85
            }),
        )
        .await
        .expect("code-PPR search tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(body["project"], serde_json::json!("graph-proj"));
    assert_eq!(body["used_graph"], serde_json::json!(true));
    assert_eq!(body["seed_files"], serde_json::json!(5));
    assert_eq!(body["graph_nodes"], serde_json::json!(5));
    assert_eq!(body["graph_edges"], serde_json::json!(6));
    assert_eq!(body["ppr_iterations"], serde_json::json!(25));
    assert_eq!(body["ppr_converged"], serde_json::json!(false));
    assert_eq!(body["result_count"], serde_json::json!(5));
    assert_eq!(
        body["results"],
        serde_json::json!([
            {
                "file": "core/a.rs",
                "language": "rust",
                "score": "0.294375",
                "score_kind": "ppr",
                "dense_similarity": "0.0417",
                "lines": "1-10",
                "chunk": "synthetic content for core/a.rs"
            },
            {
                "file": "core/b.rs",
                "language": "rust",
                "score": "0.277855",
                "score_kind": "ppr",
                "dense_similarity": "0.0417",
                "lines": "1-10",
                "chunk": "synthetic content for core/b.rs"
            },
            {
                "file": "core/c.rs",
                "language": "rust",
                "score": "0.266005",
                "score_kind": "ppr",
                "dense_similarity": "0.0417",
                "lines": "1-10",
                "chunk": "synthetic content for core/c.rs"
            },
            {
                "file": "util/util.rs",
                "language": "rust",
                "score": "0.091450",
                "score_kind": "ppr",
                "dense_similarity": "0.0457",
                "lines": "1-10",
                "chunk": "synthetic content for util/util.rs"
            },
            {
                "file": "api/api.rs",
                "language": "rust",
                "score": "0.070315",
                "score_kind": "ppr",
                "dense_similarity": "0.0453",
                "lines": "1-10",
                "chunk": "synthetic content for api/api.rs"
            }
        ])
    );
    assert_eq!(body["cross_project_dependencies"], serde_json::json!([]));
    assert_eq!(body["cross_project_dependents"], serde_json::json!([]));

    let repeated = server
        .call_tool_cli(
            "code_ppr_search",
            serde_json::json!({
                "project": "graph-proj",
                "query": "personalized graph retrieval",
                "k": 5,
                "max_seeds": 5,
                "alpha": 0.85
            }),
        )
        .await
        .expect("repeated code-PPR search tool");
    let repeated_body: serde_json::Value =
        serde_json::from_str(&text_of(&repeated)).expect("repeated JSON tool result");
    assert_eq!(repeated_body, body);
}

#[tokio::test]
async fn code_ppr_search_uses_dense_fallback_without_edges_and_rejects_invalid_alpha() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let handles = seed_graph_corpus(&pool).await;
    sqlx::query("DELETE FROM code_graph_edges WHERE project_id = $1")
        .bind(handles.project_id)
        .execute(&pool)
        .await
        .expect("delete graph edges for fallback fixture");
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "code_ppr_search",
            serde_json::json!({
                "project": "graph-proj",
                "query": "personalized graph retrieval",
                "k": 5,
                "max_seeds": 5,
                "alpha": 0.85
            }),
        )
        .await
        .expect("code-PPR dense fallback");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("fallback JSON tool result");

    assert_eq!(body["project"], serde_json::json!("graph-proj"));
    assert_eq!(body["seed_files"], serde_json::json!(5));
    assert_eq!(body["graph_nodes"], serde_json::json!(5));
    assert_eq!(body["graph_edges"], serde_json::json!(0));
    assert_eq!(body["used_graph"], serde_json::json!(false));
    assert_eq!(body["ppr_iterations"], serde_json::json!(0));
    assert_eq!(body["ppr_converged"], serde_json::json!(true));
    assert_eq!(body["result_count"], serde_json::json!(5));
    assert_eq!(
        body["results"],
        serde_json::json!([
            {
                "file": "util/util.rs",
                "language": "rust",
                "score": "0.045653",
                "score_kind": "dense_similarity",
                "dense_similarity": "0.0457",
                "lines": "1-10",
                "chunk": "synthetic content for util/util.rs"
            },
            {
                "file": "api/api.rs",
                "language": "rust",
                "score": "0.045317",
                "score_kind": "dense_similarity",
                "dense_similarity": "0.0453",
                "lines": "1-10",
                "chunk": "synthetic content for api/api.rs"
            },
            {
                "file": "core/a.rs",
                "language": "rust",
                "score": "0.041726",
                "score_kind": "dense_similarity",
                "dense_similarity": "0.0417",
                "lines": "1-10",
                "chunk": "synthetic content for core/a.rs"
            },
            {
                "file": "core/b.rs",
                "language": "rust",
                "score": "0.041726",
                "score_kind": "dense_similarity",
                "dense_similarity": "0.0417",
                "lines": "1-10",
                "chunk": "synthetic content for core/b.rs"
            },
            {
                "file": "core/c.rs",
                "language": "rust",
                "score": "0.041726",
                "score_kind": "dense_similarity",
                "dense_similarity": "0.0417",
                "lines": "1-10",
                "chunk": "synthetic content for core/c.rs"
            }
        ])
    );
    assert_eq!(body["cross_project_dependencies"], serde_json::json!([]));
    assert_eq!(body["cross_project_dependents"], serde_json::json!([]));

    for alpha in [-0.01, 1.01] {
        let error = server
            .call_tool_cli(
                "code_ppr_search",
                serde_json::json!({
                    "project": "graph-proj",
                    "query": "personalized graph retrieval",
                    "alpha": alpha
                }),
            )
            .await
            .expect_err("out-of-range alpha must fail closed");
        assert!(
            error.to_string().contains("alpha must be in [0, 1]"),
            "unexpected invalid-alpha error: {error}"
        );
    }
}
