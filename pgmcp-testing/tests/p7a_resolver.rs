//! P7a — resolver phases 2.5 (`exact_via_binding`) + 3.7 (`external`).
//!
//! Verifies the import-scope resolution and external-emission phases against a
//! seeded fixture project:
//!   1. a callee ambiguous PROJECT-WIDE but UNIQUE in the file's import scope is
//!      resolved `exact_via_binding` (0.9), never reaching the arbitrary-pick
//!      `bare_name_ambiguous` tier;
//!   2. a callee bound to a demonstrably-external target (`is_external = true`)
//!      is emitted as `external`, not dropped as `unresolved`;
//!   3. a genuine intra-project resolver gap (callee with no positive external
//!      evidence) STAYS `unresolved` — the never-mislabel guarantee (§6.5).
//!
//! Requires a provisioned test DB (`require_test_db!`); a no-op where absent.

use pgmcp::db::queries::resolve_symbol_reference_targets;
use pgmcp_testing::pool_tool_helpers::{seed_file, seed_file_symbol, seed_project};
use pgmcp_testing::require_test_db;

async fn insert_ref(
    pool: &sqlx::PgPool,
    source_file_id: i64,
    target_raw: &str,
    source_line: i32,
    ref_kind: &str,
) {
    sqlx::query(
        "INSERT INTO symbol_references
             (source_file_id, target_raw, ref_kind, source_line)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (source_file_id, source_line, target_raw, ref_kind) DO NOTHING",
    )
    .bind(source_file_id)
    .bind(target_raw)
    .bind(ref_kind)
    .bind(source_line)
    .execute(pool)
    .await
    .expect("insert reference");
}

async fn insert_binding(
    pool: &sqlx::PgPool,
    file_id: i64,
    bound_name: &str,
    target_raw: &str,
    is_external: bool,
) {
    sqlx::query(
        "INSERT INTO file_bindings
             (file_id, bound_name, target_raw, binding_kind, source_line, is_external)
         VALUES ($1, $2, $3, 'import', 1, $4)
         ON CONFLICT (file_id, bound_name, source_line, binding_kind) DO NOTHING",
    )
    .bind(file_id)
    .bind(bound_name)
    .bind(target_raw)
    .bind(is_external)
    .execute(pool)
    .await
    .expect("insert binding");
}

async fn kind_of(pool: &sqlx::PgPool, source_file_id: i64, target_raw: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT resolution_kind FROM symbol_references
         WHERE source_file_id = $1 AND target_raw = $2",
    )
    .bind(source_file_id)
    .bind(target_raw)
    .fetch_one(pool)
    .await
    .expect("select resolution_kind")
}

#[tokio::test(flavor = "multi_thread")]
async fn phase_2_5_binding_and_3_7_external_and_no_mislabel() {
    let db = require_test_db!();
    let pool = db.pool();

    let project = seed_project(pool, "p7a", "/ws/p7a").await;
    let caller = seed_file(pool, project, "/ws/p7a/src/caller.rs", "src/caller.rs").await;
    let def_a = seed_file(pool, project, "/ws/p7a/src/a.rs", "src/a.rs").await;
    let def_b = seed_file(pool, project, "/ws/p7a/src/b.rs", "src/b.rs").await;

    // Two project-wide `Widget` symbols → ambiguous by bare name. One has the
    // scope_path the caller's binding names.
    let _w_a = seed_file_symbol(pool, def_a, "Widget", "struct", 1, Some("public")).await;
    let _w_b = seed_file_symbol(pool, def_b, "Widget", "struct", 1, Some("public")).await;
    // Give a.rs's Widget the crate-rooted scope_path the binding targets.
    sqlx::query("UPDATE file_symbols SET scope_path = 'a::Widget' WHERE id = $1")
        .bind(_w_a)
        .execute(pool)
        .await
        .expect("set scope_path");

    // caller.rs: `use a::Widget;` binds Widget → a::Widget (in-project).
    insert_binding(pool, caller, "Widget", "a::Widget", false).await;
    // caller.rs: `use tokio::spawn;` binds spawn → tokio::spawn (external).
    insert_binding(pool, caller, "spawn", "tokio::spawn", true).await;

    // References from caller.rs.
    insert_ref(pool, caller, "Widget", 10, "type_use").await; // → exact_via_binding
    insert_ref(pool, caller, "spawn", 11, "call").await; // → external
    insert_ref(pool, caller, "missing_fn", 12, "call").await; // → unresolved (no binding)

    let _ = resolve_symbol_reference_targets(pool, project)
        .await
        .expect("resolve");

    assert_eq!(
        kind_of(pool, caller, "Widget").await.as_deref(),
        Some("exact_via_binding"),
        "a project-wide-ambiguous name unique in import scope must resolve exact_via_binding"
    );
    assert_eq!(
        kind_of(pool, caller, "spawn").await.as_deref(),
        Some("external"),
        "a callee bound to an external target must be emitted as external, not dropped"
    );
    assert_eq!(
        kind_of(pool, caller, "missing_fn").await.as_deref(),
        Some("unresolved"),
        "a callee with no positive external evidence must stay unresolved (never mislabeled)"
    );
}
