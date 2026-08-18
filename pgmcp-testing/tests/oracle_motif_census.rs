//! Real-PostgreSQL output oracles for the libcpg-backed directed motif census.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::pool_tool_helpers::{seed_file, seed_project};
use pgmcp_testing::require_test_db;

async fn insert_import(pool: &sqlx::PgPool, project: i32, source: i64, target: i64) {
    sqlx::query(
        "INSERT INTO code_graph_edges
             (project_id, source_file_id, target_file_id, edge_type, weight)
         VALUES ($1, $2, $3, 'import', 1.0)",
    )
    .bind(project)
    .bind(source)
    .bind(target)
    .execute(pool)
    .await
    .expect("insert motif-fixture import");
}

async fn seed_triad(pool: &sqlx::PgPool, project_name: &str, edges: &[(usize, usize)]) {
    let root = format!("/ws/{project_name}");
    let project = seed_project(pool, project_name, &root).await;
    let mut files = Vec::with_capacity(3);
    for name in ["a.rs", "b.rs", "c.rs"] {
        files.push(seed_file(pool, project, &format!("{root}/{name}"), name).await);
    }
    for &(source, target) in edges {
        insert_import(pool, project, files[source], files[target]).await;
    }
}

#[tokio::test]
async fn motif_census_rebaselines_the_planted_graph_exactly_and_byte_stably() {
    let db = require_test_db!();
    let _handles = seed_graph_corpus(db.pool()).await;
    let server = server_with_pool(db.pool().clone());

    let first = server
        .call_tool_cli("motif_census", serde_json::json!({"project": "graph-proj"}))
        .await
        .expect("first motif census");
    let repeated = server
        .call_tool_cli("motif_census", serde_json::json!({"project": "graph-proj"}))
        .await
        .expect("repeated motif census");
    let first_text = text_of(&first);
    assert_eq!(
        first_text.as_bytes(),
        text_of(&repeated).as_bytes(),
        "deterministic libcpg census must produce byte-identical tool output",
    );

    let actual: serde_json::Value = serde_json::from_str(&first_text).expect("motif JSON");
    assert_eq!(
        actual,
        serde_json::json!({
            "complete": true,
            "effect_breakdown": [],
            "graphlets_4": {
                "cliques": 0,
                "directed_stars": 0
            },
            "guidance": "The complete Davis–Leinhardt census classifies every unordered file triple exactly once. High 030T can indicate transitive layering; 030C is a directed three-cycle; dense 300 and four-clique counts can indicate tightly coupled clusters. Treat counts as topology evidence, not a diagnosis in isolation.",
            "limits": {
                "max_nodes_graphlets": 50,
                "max_nodes_triads": 512
            },
            "n_edges": 6,
            "n_nodes": 5,
            "project": "graph-proj",
            "rebaseline": "libcpg's complete 16-class taxonomy replaces pgmcp's former collapsed 111D/111U and 120D/120U/120C buckets. Both node budgets are checked before enumeration, so success is complete and oversized projects fail explicitly instead of silently omitting four-node graphlets.",
            "triads": [
                {"count": 0, "motif": "003"},
                {"count": 4, "motif": "012"},
                {"count": 2, "motif": "102"},
                {"count": 0, "motif": "021D"},
                {"count": 1, "motif": "021U"},
                {"count": 1, "motif": "021C"},
                {"count": 0, "motif": "111D"},
                {"count": 1, "motif": "111U"},
                {"count": 0, "motif": "030T"},
                {"count": 1, "motif": "030C"},
                {"count": 0, "motif": "201"},
                {"count": 0, "motif": "120D"},
                {"count": 0, "motif": "120U"},
                {"count": 0, "motif": "120C"},
                {"count": 0, "motif": "210"},
                {"count": 0, "motif": "300"}
            ]
        }),
    );
}

#[tokio::test]
async fn motif_census_keeps_the_formerly_collapsed_120_classes_distinct() {
    let db = require_test_db!();
    let fixtures = [
        ("motif-120d", "120D", vec![(1, 0), (0, 2), (2, 0), (1, 2)]),
        ("motif-120u", "120U", vec![(0, 1), (1, 0), (0, 2), (1, 2)]),
        ("motif-120c", "120C", vec![(0, 1), (1, 0), (2, 0), (1, 2)]),
    ];
    for (project, _, edges) in &fixtures {
        seed_triad(db.pool(), project, edges).await;
    }
    let server = server_with_pool(db.pool().clone());

    for (project, expected_name, _) in fixtures {
        let result = server
            .call_tool_cli("motif_census", serde_json::json!({"project": project}))
            .await
            .expect("three-node motif census");
        let value: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("motif JSON");
        let populated: Vec<_> = value["triads"]
            .as_array()
            .expect("triad array")
            .iter()
            .filter(|row| row["count"] != 0)
            .collect();
        assert_eq!(populated.len(), 1, "fixture {project}");
        assert_eq!(populated[0]["motif"], expected_name, "fixture {project}");
        assert_eq!(populated[0]["count"], 1, "fixture {project}");
    }
}

#[tokio::test]
async fn motif_census_rejects_oversized_projects_instead_of_returning_partial_graphlets() {
    let db = require_test_db!();
    let project = seed_project(db.pool(), "motif-over-budget", "/ws/motif-over-budget").await;
    for index in 0..=pgmcp::graph::libcpg_adapter::MAX_GRAPHLET_NODES {
        let name = format!("file-{index:02}.rs");
        seed_file(
            db.pool(),
            project,
            &format!("/ws/motif-over-budget/{name}"),
            &name,
        )
        .await;
    }
    let server = server_with_pool(db.pool().clone());

    let error = server
        .call_tool_cli(
            "motif_census",
            serde_json::json!({"project": "motif-over-budget"}),
        )
        .await
        .expect_err("a complete four-node census must respect its hard ceiling");
    let message = error.to_string();
    assert!(
        message.contains("motif_census needs 51 graphlet nodes"),
        "unexpected error: {message}",
    );
    assert!(
        message.contains("configured cap of 50"),
        "unexpected error: {message}",
    );
}

#[tokio::test]
async fn motif_census_surfaces_effect_breakdown_query_failures() {
    let db = require_test_db!();
    let _handles = seed_graph_corpus(db.pool()).await;
    sqlx::query("ALTER TABLE symbol_effects RENAME TO symbol_effects_unavailable")
        .execute(db.pool())
        .await
        .expect("make the effect relation unavailable in this isolated database");
    let server = server_with_pool(db.pool().clone());

    let error = server
        .call_tool_cli("motif_census", serde_json::json!({"project": "graph-proj"}))
        .await
        .expect_err("effect-query failure must not become an empty finding set");
    assert!(
        error
            .to_string()
            .contains("motif-census effect-breakdown query failed"),
        "unexpected motif effect error: {error}",
    );
}
