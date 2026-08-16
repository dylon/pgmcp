//! Real-PostgreSQL output oracles for libcpg-backed multi-resolution PageRank.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;

#[tokio::test]
async fn multi_resolution_pagerank_reports_the_exact_canonical_decomposition() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _handles = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "multi_resolution_pagerank",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("multi-resolution PageRank tool");
    let body: serde_json::Value =
        serde_json::from_str(&text_of(&result)).expect("JSON tool result");

    let expected = serde_json::json!({
        "communities": 3,
        "effect_breakdown": [],
        "files": [
            {
                "combined_score": 1.4864868931367647,
                "file": "core/a.rs",
                "global_pagerank": 0.2956987138456551,
                "inter_community": 0.48648689313676485,
                "intra_community": 1.0
            },
            {
                "combined_score": 0.9499994887685056,
                "file": "core/c.rs",
                "global_pagerank": 0.2691421676312115,
                "inter_community": 0.46351310686323494,
                "intra_community": 0.649122638064138
            },
            {
                "combined_score": 0.525,
                "file": "api/api.rs",
                "global_pagerank": 0.06692759295499028,
                "inter_community": 0.05,
                "intra_community": 0.5
            },
            {
                "combined_score": 0.525,
                "file": "util/util.rs",
                "global_pagerank": 0.08688845401174174,
                "inter_community": 0.05,
                "intra_community": 0.5
            },
            {
                "combined_score": 0.5135136180947291,
                "file": "core/b.rs",
                "global_pagerank": 0.2813430715564018,
                "inter_community": 0.46351310686323494,
                "intra_community": 0.3508773619358619
            }
        ],
        "guidance": "Multi-resolution PageRank distinguishes within-module importance (intra) from module importance (inter). Both leaders and bridges become visible.",
        "modularity": 0.4444444444444445,
        "project": "graph-proj"
    });
    assert_eq!(body, expected);

    let repeated = server
        .call_tool_cli(
            "multi_resolution_pagerank",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("repeated multi-resolution PageRank tool");
    let repeated_body: serde_json::Value =
        serde_json::from_str(&text_of(&repeated)).expect("repeated JSON tool result");
    assert_eq!(repeated_body, expected, "repeated calls must be bit-stable");

    let limited = server
        .call_tool_cli(
            "multi_resolution_pagerank",
            serde_json::json!({"project": "graph-proj", "limit": 2}),
        )
        .await
        .expect("limited multi-resolution PageRank tool");
    let limited_body: serde_json::Value =
        serde_json::from_str(&text_of(&limited)).expect("limited JSON tool result");
    assert_eq!(
        limited_body["files"],
        serde_json::Value::Array(
            expected["files"].as_array().expect("expected files")[..2].to_vec()
        )
    );

    let negative_limit = server
        .call_tool_cli(
            "multi_resolution_pagerank",
            serde_json::json!({"project": "graph-proj", "limit": -1}),
        )
        .await
        .expect("negative-limit multi-resolution PageRank tool");
    let negative_limit_body: serde_json::Value =
        serde_json::from_str(&text_of(&negative_limit)).expect("negative-limit JSON tool result");
    assert_eq!(negative_limit_body["files"], serde_json::json!([]));

    // The pre-libcpg response is retained as a tolerance oracle. Only the two
    // documented unit-in-the-last-place values differ after deterministic
    // summation.
    let prior = [
        (
            "core/a.rs",
            [
                0.2956987138456551,
                1.0,
                0.48648689313676485,
                1.4864868931367647,
            ],
        ),
        (
            "core/c.rs",
            [
                0.2691421676312115,
                0.649122638064138,
                0.46351310686323494,
                0.9499994887685056,
            ],
        ),
        (
            "util/util.rs",
            [0.08688845401174174, 0.5, 0.05000000000000001, 0.525],
        ),
        (
            "api/api.rs",
            [0.06692759295499028, 0.5, 0.05000000000000001, 0.525],
        ),
        (
            "core/b.rs",
            [
                0.2813430715564018,
                0.35087736193586194,
                0.46351310686323494,
                0.5135136180947291,
            ],
        ),
    ];
    for (path, legacy) in prior {
        let row = body["files"]
            .as_array()
            .expect("files array")
            .iter()
            .find(|row| row["file"] == path)
            .expect("legacy path remains present");
        for (field, prior_score) in [
            "global_pagerank",
            "intra_community",
            "inter_community",
            "combined_score",
        ]
        .into_iter()
        .zip(legacy)
        {
            let actual = row[field].as_f64().expect("finite score");
            assert!(
                (actual - prior_score).abs() <= 1.0e-9,
                "{path} {field} differs from prior kernel: libcpg={actual}, prior={prior_score}"
            );
        }
    }
}
