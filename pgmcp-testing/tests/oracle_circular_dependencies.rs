//! Real-Postgres correctness oracle for `circular_dependencies`.
//! The synthetic graph plants exactly two cycles: a 3-cycle in
//! core/ (a → b → c → a) and a 2-cycle util ↔ api.

use crate::common::{server_with_pool, text_of};
use pgmcp_testing::fixtures::synthetic_corpus::seed_graph_corpus;
use pgmcp_testing::require_test_db;
use uuid::Uuid;

#[tokio::test]
async fn circular_dependencies_finds_both_planted_cycles() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let h = seed_graph_corpus(&pool).await;
    let symbol_id: i64 = sqlx::query_scalar(
        "INSERT INTO file_symbols \
         (file_id, name, kind, start_line, end_line, visibility) \
         VALUES ($1, 'cycle_effect_source', 'function', 1, 2, 'private') \
         RETURNING id",
    )
    .bind(h.files["a"].0)
    .fetch_one(&pool)
    .await
    .expect("effect source symbol");
    for effect in ["pure", "async"] {
        sqlx::query("INSERT INTO symbol_effects (symbol_id, effect) VALUES ($1, $2)")
            .bind(symbol_id)
            .bind(effect)
            .execute(&pool)
            .await
            .expect("project-scoped effect");
    }
    let server = server_with_pool(pool);

    let first = server
        .call_tool_cli(
            "circular_dependencies",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("call");
    let repeated = server
        .call_tool_cli(
            "circular_dependencies",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("repeat call");
    let first_text = text_of(&first);
    let repeated_text = text_of(&repeated);
    assert_eq!(first_text, repeated_text, "tool JSON must be byte-stable");

    let v: serde_json::Value = serde_json::from_str(&first_text).expect("json");
    assert_eq!(v["max_cycle_length"], 10);
    assert_eq!(v["max_cycles"], 10_000);
    assert_eq!(v["scc_count"], 2);
    assert_eq!(v["cycle_count"], 2);
    assert_eq!(
        v["effect_breakdown"],
        serde_json::json!([
            {"effect": "async", "count": 1},
            {"effect": "pure", "count": 1}
        ])
    );
    assert_eq!(
        v["cycles"],
        serde_json::json!([
            {"length": 2, "files": ["util/util.rs", "api/api.rs"]},
            {"length": 3, "files": ["core/a.rs", "core/b.rs", "core/c.rs"]}
        ])
    );
    assert_eq!(v["truncated"], false);
    assert_eq!(v["dropped_cycles"], 0);
    assert!(v["first_dropped_cycle"].is_null());
}

#[tokio::test]
async fn circular_dependencies_clamps_negative_cycle_length() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _h = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "circular_dependencies",
            serde_json::json!({"project": "graph-proj", "max_cycle_length": -10}),
        )
        .await
        .expect("call");
    let v: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("json");

    assert_eq!(v["max_cycle_length"], 1);
    assert_eq!(v["cycle_count"], 0);
    assert_eq!(v["cycles"], serde_json::json!([]));
    assert_eq!(v["truncated"], false);
}

#[tokio::test]
async fn circular_dependencies_caps_large_cycle_length() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _h = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "circular_dependencies",
            serde_json::json!({"project": "graph-proj", "max_cycle_length": 500}),
        )
        .await
        .expect("call");
    let v: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("json");

    assert_eq!(v["max_cycle_length"], 32);
    assert_eq!(
        v["cycles"],
        serde_json::json!([
            {"length": 2, "files": ["util/util.rs", "api/api.rs"]},
            {"length": 3, "files": ["core/a.rs", "core/b.rs", "core/c.rs"]}
        ])
    );
}

#[tokio::test]
async fn circular_dependencies_reports_the_exact_count_cap_witness() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _h = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "circular_dependencies",
            serde_json::json!({
                "project": "graph-proj",
                "max_cycle_length": 32,
                "max_cycles": 1
            }),
        )
        .await
        .expect("bounded call");
    let v: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("json");

    assert_eq!(v["max_cycles"], 1);
    assert_eq!(v["cycle_count"], 1);
    assert_eq!(
        v["cycles"],
        serde_json::json!([
            {"length": 2, "files": ["util/util.rs", "api/api.rs"]}
        ])
    );
    assert_eq!(v["truncated"], true);
    assert_eq!(v["dropped_cycles"], 1);
    assert_eq!(
        v["first_dropped_cycle"],
        serde_json::json!({
            "length": 3,
            "files": ["core/a.rs", "core/b.rs", "core/c.rs"]
        })
    );
}

#[tokio::test]
async fn self_import_is_a_length_one_cycle_with_a_direct_removal_fix() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let h = seed_graph_corpus(&pool).await;
    let a_file = h.files["a"].0;
    sqlx::query(
        "INSERT INTO code_graph_edges \
         (project_id, source_file_id, target_file_id, edge_type, weight) \
         VALUES ($1, $2, $2, 'import', 1.0)",
    )
    .bind(h.project_id)
    .bind(a_file)
    .execute(&pool)
    .await
    .expect("self-import edge");
    let server = server_with_pool(pool);

    let cycles_result = server
        .call_tool_cli(
            "circular_dependencies",
            serde_json::json!({"project": "graph-proj", "max_cycle_length": 1}),
        )
        .await
        .expect("cycle call");
    let cycles: serde_json::Value =
        serde_json::from_str(&text_of(&cycles_result)).expect("cycle json");
    assert_eq!(cycles["cycle_count"], 1);
    assert_eq!(
        cycles["cycles"],
        serde_json::json!([{"length": 1, "files": ["core/a.rs"]}])
    );

    let fixes_result = server
        .call_tool_cli(
            "fix_circular_dependency",
            serde_json::json!({
                "project": "graph-proj",
                "max_cycle_length": 1,
                "limit": 10
            }),
        )
        .await
        .expect("fix call");
    let fixes: serde_json::Value = serde_json::from_str(&text_of(&fixes_result)).expect("fix json");
    assert_eq!(fixes["cycle_count"], 1);
    assert_eq!(fixes["fix_count"], 1);
    assert_eq!(
        fixes["fixes"][0]["cycle_files"],
        serde_json::json!(["core/a.rs"])
    );
    assert_eq!(
        fixes["fixes"][0]["edge_to_break"],
        serde_json::json!({"source": "core/a.rs", "target": "core/a.rs"})
    );
    assert_eq!(
        fixes["fixes"][0]["recommended_fix"]["action"],
        "remove_dependency"
    );
    assert_eq!(
        fixes["fixes"][0]["recommended_fix"]["target"]["paths"][0]["path"],
        "core/a.rs"
    );
    assert_eq!(
        fixes["fixes"][0]["recommended_fix"]["estimated_effort"],
        "small"
    );
    let delta = fixes["fixes"][0]["pagerank_l1_delta"]
        .as_f64()
        .expect("finite PageRank delta");
    assert!(delta.is_finite() && delta >= 0.0);
    assert_eq!(fixes["truncated"], false);
}

#[tokio::test]
async fn cycle_fix_returns_the_canonical_prefix_and_page_rank_candidate() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _h = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let first = server
        .call_tool_cli(
            "fix_circular_dependency",
            serde_json::json!({
                "project": "graph-proj",
                "max_cycle_length": 32,
                "limit": 1
            }),
        )
        .await
        .expect("bounded fix call");
    let repeated = server
        .call_tool_cli(
            "fix_circular_dependency",
            serde_json::json!({
                "project": "graph-proj",
                "max_cycle_length": 32,
                "limit": 1
            }),
        )
        .await
        .expect("repeated bounded fix call");
    let first_text = text_of(&first);
    assert_eq!(
        first_text,
        text_of(&repeated),
        "fix JSON must be byte-stable"
    );
    let fixes: serde_json::Value = serde_json::from_str(&first_text).expect("fix json");

    assert_eq!(fixes["scc_count"], 2);
    assert_eq!(fixes["cycle_count"], 1);
    assert_eq!(fixes["fix_count"], 1);
    assert_eq!(fixes["truncated"], true);
    assert_eq!(fixes["dropped_cycles"], 1);
    assert_eq!(
        fixes["first_dropped_cycle"],
        serde_json::json!(["core/a.rs", "core/b.rs", "core/c.rs"])
    );
    assert_eq!(
        fixes["fixes"][0]["cycle_files"],
        serde_json::json!(["util/util.rs", "api/api.rs"])
    );
    assert_eq!(
        fixes["fixes"][0]["edge_to_break"],
        serde_json::json!({"source": "api/api.rs", "target": "util/util.rs"})
    );
    assert_eq!(
        fixes["fixes"][0]["recommended_fix"]["action"],
        "extract_interface"
    );
    assert_eq!(
        fixes["fixes"][0]["recommended_fix"]["target"]["paths"][0]["suggested_new_path"],
        "util/util_port.rs"
    );
    assert!(
        fixes["fixes"][0]["pagerank_l1_delta"]
            .as_f64()
            .is_some_and(f64::is_finite)
    );
    assert_eq!(fixes["parameters"]["pagerank"]["delta_norm"], "l1");
}

#[tokio::test]
async fn cycle_fix_returns_a_complete_empty_envelope_for_an_acyclic_graph() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let h = seed_graph_corpus(&pool).await;
    sqlx::query("DELETE FROM code_graph_edges WHERE project_id = $1")
        .bind(h.project_id)
        .execute(&pool)
        .await
        .expect("remove planted edges");
    let server = server_with_pool(pool);

    let result = server
        .call_tool_cli(
            "fix_circular_dependency",
            serde_json::json!({"project": "graph-proj"}),
        )
        .await
        .expect("acyclic fix call");
    let fixes: serde_json::Value = serde_json::from_str(&text_of(&result)).expect("fix json");

    assert_eq!(fixes["effect_breakdown"], serde_json::json!({}));
    assert_eq!(fixes["fixes"], serde_json::json!([]));
    assert_eq!(fixes["scc_count"], 0);
    assert_eq!(fixes["cycle_count"], 0);
    assert_eq!(fixes["truncated"], false);
    assert_eq!(fixes["dropped_cycles"], 0);
    assert!(fixes["first_dropped_cycle"].is_null());
    assert_eq!(fixes["parameters"]["max_cycle_length"], 10);
    assert_eq!(fixes["parameters"]["limit"], 20);
    assert!(
        fixes["rebaseline"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
}

#[tokio::test]
async fn cycle_fix_clamps_signed_limits_and_rejects_an_unknown_strategy() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let _h = seed_graph_corpus(&pool).await;
    let server = server_with_pool(pool);

    let bounded = server
        .call_tool_cli(
            "fix_circular_dependency",
            serde_json::json!({
                "project": "graph-proj",
                "max_cycle_length": -7,
                "limit": -5
            }),
        )
        .await
        .expect("signed limits clamp before conversion");
    let fixes: serde_json::Value = serde_json::from_str(&text_of(&bounded)).expect("fix json");
    assert_eq!(fixes["parameters"]["max_cycle_length"], 1);
    assert_eq!(fixes["parameters"]["limit"], 1);
    assert_eq!(fixes["scc_count"], 2);
    assert_eq!(fixes["cycle_count"], 0);
    assert_eq!(fixes["fixes"], serde_json::json!([]));
    assert_eq!(fixes["truncated"], false);

    let error = server
        .call_tool_cli(
            "fix_circular_dependency",
            serde_json::json!({
                "project": "graph-proj",
                "prefer_strategy": "guess"
            }),
        )
        .await
        .expect_err("unknown strategy must fail closed");
    assert!(
        error.to_string().contains("prefer_strategy must be one of"),
        "unexpected strategy error: {error}"
    );
}

#[tokio::test]
async fn circular_dependencies_rejects_ambiguous_project_name() {
    let db = require_test_db!();
    let name = format!("duplicate-cycles-{}", Uuid::now_v7().simple());
    for suffix in ["a", "b"] {
        sqlx::query("INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3)")
            .bind(format!("/ws/{suffix}"))
            .bind(format!("/ws/{suffix}/{name}"))
            .bind(&name)
            .execute(db.pool())
            .await
            .expect("project");
    }

    let server = server_with_pool(db.pool().clone());
    let err = server
        .call_tool_cli(
            "circular_dependencies",
            serde_json::json!({"project": name}),
        )
        .await
        .expect_err("duplicate project display names must fail closed");

    assert!(
        err.to_string().contains("ambiguous project name"),
        "unexpected circular_dependencies ambiguity error: {err}"
    );
}
