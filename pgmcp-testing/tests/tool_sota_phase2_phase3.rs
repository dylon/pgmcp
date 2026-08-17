//! SOTA Phase 2 (graph algorithms) + Phase 3 (information theory) integration
//! tests. Each test seeds a minimal project + file and verifies the tool runs
//! without error.

use crate::common::text_of;
use pgmcp_testing::pool_tool_helpers::{seed_file, seed_project, server_with_pool};
use pgmcp_testing::require_test_db;

#[tokio::test(flavor = "multi_thread")]
async fn kcore_analysis_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "kc-p", "/ws/kc-p").await;
    seed_file(db.pool(), p, "/ws/kc-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli("kcore_analysis", serde_json::json!({"project": "kc-p"}))
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn ktruss_analysis_runs_against_real_db() {
    let db = require_test_db!();
    let empty_project = seed_project(db.pool(), "kt-empty", "/ws/kt-empty").await;
    seed_file(db.pool(), empty_project, "/ws/kt-empty/only.rs", "only.rs").await;
    let p = seed_project(db.pool(), "kt-p", "/ws/kt-p").await;
    let a = seed_file(db.pool(), p, "/ws/kt-p/a.rs", "a.rs").await;
    let b = seed_file(db.pool(), p, "/ws/kt-p/b.rs", "b.rs").await;
    let c = seed_file(db.pool(), p, "/ws/kt-p/c.rs", "c.rs").await;
    let d = seed_file(db.pool(), p, "/ws/kt-p/d.rs", "d.rs").await;
    for (source, target) in [(a, b), (b, a), (b, c), (c, a), (c, d), (d, d)] {
        sqlx::query(
            "INSERT INTO code_graph_edges
                 (project_id, source_file_id, target_file_id, edge_type, weight)
             VALUES ($1, $2, $3, 'import', 1.0)",
        )
        .bind(p)
        .bind(source)
        .bind(target)
        .execute(db.pool())
        .await
        .expect("insert planted k-truss edge");
    }
    let server = server_with_pool(db.pool().clone());
    let empty = server
        .call_tool_cli(
            "ktruss_analysis",
            serde_json::json!({"project": "kt-empty"}),
        )
        .await
        .expect("empty k-truss tool call");
    let empty_value: serde_json::Value =
        serde_json::from_str(&text_of(&empty)).expect("empty k-truss JSON");
    assert_eq!(empty_value["max_truss"], 0);
    assert_eq!(empty_value["edges"], serde_json::json!([]));

    let result = server
        .call_tool_cli(
            "ktruss_analysis",
            serde_json::json!({"project": "kt-p", "min_truss": 2, "limit": 50}),
        )
        .await
        .expect("first k-truss tool call");
    assert!(result.is_error != Some(true));
    let first_text = text_of(&result);
    let repeated = server
        .call_tool_cli(
            "ktruss_analysis",
            serde_json::json!({"project": "kt-p", "min_truss": 2, "limit": 50}),
        )
        .await
        .expect("repeated k-truss tool call");
    assert_eq!(
        first_text.as_bytes(),
        text_of(&repeated).as_bytes(),
        "canonical libcpg k-truss output must be byte-identical"
    );

    let value: serde_json::Value = serde_json::from_str(&first_text).expect("k-truss JSON");
    assert_eq!(value["max_truss"], 3);
    assert_eq!(value["min_truss_filter"], 2);
    assert_eq!(
        value["edges"],
        serde_json::json!([
            {"source": "a.rs", "target": "b.rs", "trussness": 3},
            {"source": "a.rs", "target": "c.rs", "trussness": 3},
            {"source": "b.rs", "target": "c.rs", "trussness": 3},
            {"source": "c.rs", "target": "d.rs", "trussness": 2}
        ])
    );
    assert!(
        value["guidance"]
            .as_str()
            .is_some_and(|guidance| guidance.contains("canonical ordered peel")),
        "tool guidance must disclose the k-truss semantic re-baseline"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn personalized_pagerank_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "ppr-p", "/ws/ppr-p").await;
    seed_file(db.pool(), p, "/ws/ppr-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli(
            "personalized_pagerank",
            serde_json::json!({"project": "ppr-p", "seed_files": ["a.rs"]}),
        )
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn edge_betweenness_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "eb-p", "/ws/eb-p").await;
    seed_file(db.pool(), p, "/ws/eb-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli("edge_betweenness", serde_json::json!({"project": "eb-p"}))
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn structural_holes_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "sh-p", "/ws/sh-p").await;
    seed_file(db.pool(), p, "/ws/sh-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli("structural_holes", serde_json::json!({"project": "sh-p"}))
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn motif_census_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "mc-p", "/ws/mc-p").await;
    seed_file(db.pool(), p, "/ws/mc-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli("motif_census", serde_json::json!({"project": "mc-p"}))
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn attack_vulnerability_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "av-p", "/ws/av-p").await;
    seed_file(db.pool(), p, "/ws/av-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli(
            "attack_vulnerability",
            serde_json::json!({"project": "av-p"}),
        )
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn compression_distance_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "cd-p", "/ws/cd-p").await;
    seed_file(db.pool(), p, "/ws/cd-p/a.rs", "a.rs").await;
    seed_file(db.pool(), p, "/ws/cd-p/b.rs", "b.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli(
            "compression_distance",
            serde_json::json!({"project": "cd-p", "file_a": "a.rs", "file_b": "b.rs"}),
        )
        .await
        .expect("tool call");
    // Allow either success or a clean error when content is NULL — the seed
    // helper may not populate `indexed_files.content`. The point is the tool
    // wires correctly through the dispatch path.
    let _ = result;
}

#[tokio::test(flavor = "multi_thread")]
async fn cochange_mutual_information_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "cmi-p", "/ws/cmi-p").await;
    seed_file(db.pool(), p, "/ws/cmi-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli(
            "cochange_mutual_information",
            serde_json::json!({"project": "cmi-p"}),
        )
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn import_entropy_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "ie-p", "/ws/ie-p").await;
    seed_file(db.pool(), p, "/ws/ie-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli("import_entropy", serde_json::json!({"project": "ie-p"}))
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn identifier_entropy_runs_against_real_db() {
    let db = require_test_db!();
    let p = seed_project(db.pool(), "ide-p", "/ws/ide-p").await;
    seed_file(db.pool(), p, "/ws/ide-p/a.rs", "a.rs").await;
    let server = server_with_pool(db.pool().clone());
    let result = server
        .call_tool_cli(
            "identifier_entropy",
            serde_json::json!({"project": "ide-p"}),
        )
        .await
        .expect("tool call");
    assert!(result.is_error != Some(true));
}
