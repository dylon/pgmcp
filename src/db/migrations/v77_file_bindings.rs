//! Migration step 77: `file_bindings` — per-file import-scope binding table (P7a).
//!
//! # What & why
//!
//! The symbol resolver classifies each `symbol_references` row by *name* only.
//! Import aliases (`use foo::Bar as B`) — which bind an in-scope name to a
//! qualified target — were extracted but **dropped at persistence**
//! (`bulk_insert_symbol_references` keeps only `target_raw`+`ref_kind`). So a
//! callee `B(...)` that is a `use`-alias for `foo::Bar` could only be matched by
//! bare name, and a name ambiguous project-wide fell into the arbitrary-pick
//! `bare_name_ambiguous` tier.
//!
//! `file_bindings` stores each file's in-scope bindings so the resolver can map a
//! bare callee to the qualified target its `use` names, and resolve that target
//! to a unique in-project symbol — an *exact* resolution (`exact_via_binding`,
//! 0.9) for a name that is ambiguous project-wide. It also carries **positive
//! external evidence** (`is_external` / `target_project_id`, computed once at
//! extraction from the `CrateLayout` / `WorkspaceCrateMap`, ADR-031) so the
//! resolver can emit `external` for a genuine third-party/cross-project target
//! WITHOUT mislabeling an intra-project resolver gap (which has no positive
//! external evidence and correctly stays `unresolved`).
//!
//! # Vocabulary
//!
//! `binding_kind` is the ADR-003 closed vocabulary from
//! [`crate::parsing::binding_kind`] — the CHECK is built from its `sql_in_list()`
//! so the writer and the constraint cannot drift (golden-test-pinned).
//!
//! Idempotent: `CREATE TABLE IF NOT EXISTS` + `CREATE INDEX IF NOT EXISTS`.

use sqlx::PgPool;

use crate::parsing::binding_kind;

pub(super) const FILE_BINDINGS: i32 = 77;
pub(super) const FILE_BINDINGS_NAME: &str = "file_bindings";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    // The CHECK vocabulary is interpolated from the closed BindingKind enum — the
    // only dynamic fragment, and it is a fixed set of string literals (no user
    // input), so AssertSqlSafe is sound.
    let create_sql = format!(
        "CREATE TABLE IF NOT EXISTS file_bindings (
            id                BIGSERIAL PRIMARY KEY,
            file_id           BIGINT NOT NULL REFERENCES indexed_files(id) ON DELETE CASCADE,
            bound_name        TEXT NOT NULL,
            target_raw        TEXT NOT NULL,
            binding_kind      TEXT NOT NULL,
            target_path       TEXT,
            type_raw          TEXT,
            type_tags         TEXT[] NOT NULL DEFAULT '{{}}',
            scope_path        TEXT,
            scope_depth       INT,
            source_line       INT NOT NULL,
            is_external       BOOLEAN NOT NULL DEFAULT FALSE,
            target_project_id INT REFERENCES projects(id) ON DELETE SET NULL,
            computed_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            CONSTRAINT chk_file_bindings_kind CHECK (binding_kind IN ({kinds})),
            CONSTRAINT uq_file_bindings UNIQUE (file_id, bound_name, source_line, binding_kind)
        )",
        kinds = binding_kind::sql_in_list(),
    );
    sqlx::query(sqlx::AssertSqlSafe(create_sql))
        .execute(pool)
        .await?;

    // Resolver lookup index: (file_id, bound_name) is the phase-2.5 / phase-3.7
    // join key.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS ix_file_bindings_file_name \
         ON file_bindings (file_id, bound_name)",
    )
    .execute(pool)
    .await?;
    // Partial index for the external-classification arm.
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS ix_file_bindings_external \
         ON file_bindings (file_id) WHERE is_external",
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(FILE_BINDINGS, 77);
        assert_eq!(FILE_BINDINGS_NAME, "file_bindings");
    }
}
