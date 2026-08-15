//! Real-PostgreSQL output oracles for the libcpg-backed dominator boundary.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

#[tokio::test]
async fn dominator_tree_reports_exact_default_root_chokepoints() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "dominator_tree",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("dominator-tree tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(
        body,
        serde_json::json!({
            "project": "graph-proj",
            "scope": "file",
            "root": {"file": "util/util.rs"},
            "reachable_nodes": 5,
            "chokepoints": [
                {"file": "util/util.rs", "dominates": 4},
                {"file": "core/a.rs", "dominates": 2},
                {"file": "core/b.rs", "dominates": 1}
            ],
            "guidance": "From the chosen root, each chokepoint's `dominates` count is how many reachable nodes have it as a dominator — i.e. every path from the root to those nodes must pass through it. High-`dominates` nodes are mandatory funnels: removing/breaking one severs the whole subtree from the entry point, and they're the highest-leverage places to add caching, validation, or an interface boundary. Pick `root` to match the entry point you care about (a handler, `main`, a public API); the default is the highest-out-degree node."
        })
    );
}

#[tokio::test]
async fn dominator_tree_preserves_explicit_root_and_limit() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "dominator_tree",
            serde_json::json!({
                "project": "graph-proj",
                "root": "core/a.rs",
                "limit": 1
            }),
        )
        .await
        .expect("limited rooted dominator-tree tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    assert_eq!(body["root"], serde_json::json!({"file": "core/a.rs"}));
    assert_eq!(body["reachable_nodes"], serde_json::json!(3));
    assert_eq!(
        body["chokepoints"],
        serde_json::json!([{"file": "core/a.rs", "dominates": 2}])
    );
}
