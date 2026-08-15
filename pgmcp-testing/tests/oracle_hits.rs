//! Real-PostgreSQL output oracles for the libcpg-backed HITS boundary.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

#[tokio::test]
async fn hits_reports_ranked_hubs_and_authorities() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli("hits", serde_json::json!({"project": "graph-proj"}))
        .await
        .expect("HITS tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(
        body,
        serde_json::json!({
            "project": "graph-proj",
            "scope": "file",
            "hubs": [
                {"file": "util/util.rs", "score": 0.85065080835204},
                {"file": "core/c.rs", "score": 0.5257311121191336},
                {"file": "core/a.rs", "score": 3.175085544341538e-9},
                {"file": "core/b.rs", "score": 3.175085544341538e-9},
                {"file": "api/api.rs", "score": 3.175085544341538e-9}
            ],
            "authorities": [
                {"file": "core/a.rs", "score": 0.8506508083520399},
                {"file": "api/api.rs", "score": 0.5257311121191336},
                {"file": "core/b.rs", "score": 5.137396327933069e-9},
                {"file": "core/c.rs", "score": 5.137396327933069e-9},
                {"file": "util/util.rs", "score": 5.137396327933069e-9}
            ],
            "guidance": "HITS separates two roles PageRank blends: hubs point to many important nodes (orchestrators / entry points / composition roots), authorities are pointed to by many important nodes (core utilities / foundational modules). On a call graph, top hubs are the functions that drive the most machinery; top authorities are the load-bearing leaves everything funnels into. Read top authorities first to learn the core; treat top hubs as the risky change-amplifiers."
        })
    );
}

#[tokio::test]
async fn hits_limit_truncates_both_rankings() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "hits",
            serde_json::json!({"project": "graph-proj", "limit": 2}),
        )
        .await
        .expect("limited HITS tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(
        body["hubs"],
        serde_json::json!([
            {"file": "util/util.rs", "score": 0.85065080835204},
            {"file": "core/c.rs", "score": 0.5257311121191336}
        ])
    );
    assert_eq!(
        body["authorities"],
        serde_json::json!([
            {"file": "core/a.rs", "score": 0.8506508083520399},
            {"file": "api/api.rs", "score": 0.5257311121191336}
        ])
    );
}
