//! Real-PostgreSQL examples for libcpg-backed iterative centralities.

use std::collections::BTreeMap;

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;
use serde_json::Value;
use sqlx::PgPool;

async fn metric(pool: PgPool, params: Value) -> Result<Value, rmcp::ErrorData> {
    let server = server_with_pool(pool);
    let result = server.call_tool_cli("extended_centrality", params).await?;
    Ok(serde_json::from_str(&text_of(&result)).expect("JSON tool result"))
}

fn scores(body: &Value) -> BTreeMap<String, f64> {
    body["results"]
        .as_array()
        .expect("centrality results")
        .iter()
        .map(|entry| {
            (
                entry["file"].as_str().expect("file path").to_owned(),
                entry["score"].as_f64().expect("finite centrality score"),
            )
        })
        .collect()
}

fn assert_scores(actual: &BTreeMap<String, f64>, expected: &[(&str, f64)]) {
    assert_eq!(actual.len(), expected.len());
    for &(path, expected_score) in expected {
        let actual_score = actual.get(path).unwrap_or_else(|| panic!("missing {path}"));
        assert!(
            (actual_score - expected_score).abs() <= 2.0e-6,
            "{path}: expected {expected_score}, got {actual_score}"
        );
    }
}

#[tokio::test]
async fn iterative_centralities_match_independent_five_node_references() {
    let db = require_test_db!();
    let _handles = seed_graph_corpus(db.pool()).await;

    let default = metric(
        db.pool().clone(),
        serde_json::json!({"project": "graph-proj"}),
    )
    .await
    .expect("default eigenvector centrality");
    let eigen = metric(
        db.pool().clone(),
        serde_json::json!({"project": "graph-proj", "metric": "eigenvector"}),
    )
    .await
    .expect("explicit eigenvector centrality");
    assert_eq!(default, eigen);
    assert_eq!(eigen["metric"], "eigenvector");
    assert_eq!(eigen["scope"], "file");
    assert_eq!(
        eigen["results"]
            .as_array()
            .expect("eigenvector results")
            .iter()
            .map(|entry| entry["file"].as_str().expect("file"))
            .collect::<Vec<_>>(),
        [
            "util/util.rs",
            "core/a.rs",
            "api/api.rs",
            "core/b.rs",
            "core/c.rs"
        ]
    );
    assert_scores(
        &scores(&eigen),
        &[
            ("core/a.rs", 0.497_086_377_479_760_4),
            ("core/b.rs", 0.334_505_608_306_110_1),
            ("core/c.rs", 0.334_505_608_306_110_1),
            ("util/util.rs", 0.566_763_686_274_888_2),
            ("api/api.rs", 0.455_956_196_654_533_6),
        ],
    );

    let katz = metric(
        db.pool().clone(),
        serde_json::json!({"project": "graph-proj", "metric": "katz"}),
    )
    .await
    .expect("Katz centrality");
    assert_scores(
        &scores(&katz),
        &[
            ("core/a.rs", 0.471_446_700_952_441_84),
            ("core/b.rs", 0.428_514_276_063_094_2),
            ("core/c.rs", 0.428_514_276_063_094_2),
            ("util/util.rs", 0.472_256_743_551_422_8),
            ("api/api.rs", 0.432_969_521_735_085_9),
        ],
    );

    let reverse = metric(
        db.pool().clone(),
        serde_json::json!({"project": "graph-proj", "metric": "reverse_pagerank"}),
    )
    .await
    .expect("reverse PageRank");
    assert_scores(
        &scores(&reverse),
        &[
            ("core/a.rs", 0.111_373_680_887_668_44),
            ("core/b.rs", 0.095_733_742_220_786_4),
            ("core/c.rs", 0.077_333_814_377_395_75),
            ("util/util.rs", 0.370_572_717_168_046_6),
            ("api/api.rs", 0.344_986_045_346_103_33),
        ],
    );
}

#[tokio::test]
async fn extended_centrality_rejects_invalid_parameters_before_project_loading() {
    let db = require_test_db!();
    let server = server_with_pool(db.pool().clone());

    let invalid_metric = server
        .call_tool_cli(
            "extended_centrality",
            serde_json::json!({"project": "missing-project", "metric": "degree"}),
        )
        .await
        .expect_err("unknown metric must fail closed");
    assert!(invalid_metric.to_string().contains("metric must be one of"));

    let invalid_scope = server
        .call_tool_cli(
            "extended_centrality",
            serde_json::json!({"project": "missing-project", "scope": "module"}),
        )
        .await
        .expect_err("unknown scope must fail closed");
    assert!(invalid_scope.to_string().contains("scope must be one of"));

    let invalid_alpha = server
        .call_tool_cli(
            "extended_centrality",
            serde_json::json!({"project": "missing-project", "alpha": -0.1}),
        )
        .await
        .expect_err("negative attenuation must fail closed");
    assert!(
        invalid_alpha
            .to_string()
            .contains("alpha must be finite and nonnegative")
    );
}

#[tokio::test]
async fn katz_nonconvergence_is_an_error_instead_of_a_zero_ranking() {
    let db = require_test_db!();
    let _handles = seed_graph_corpus(db.pool()).await;
    let error = metric(
        db.pool().clone(),
        serde_json::json!({
            "project": "graph-proj",
            "metric": "katz",
            "alpha": 1.0
        }),
    )
    .await
    .expect_err("non-convergent Katz request must fail closed");
    assert!(error.to_string().contains("did not converge"));
}
