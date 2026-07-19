//! Migration step 80: `file_bindings.target_language` + the first-class
//! `polyglot_links` cross-language edge table (P7f).
//!
//! # What & why
//!
//! P7a's `file_bindings` lowers every language's imports into in-scope bindings,
//! so a Rholang `` new stdout(`rho:io:stdout`) `` already produces a binding row
//! (`bound_name="stdout"`, `target_raw="rho:io:stdout"`) — but with
//! `target_language = NULL`, because `is_external` classification is Rust-only.
//! P7f resolves that binding's `target_raw` against the *other* language's symbol
//! substrate (the f1r3node URI registry for Rholang→Rust, cross-language
//! `file_symbols` name-matching for MeTTa↔Rholang) and records the result.
//!
//! This migration adds:
//!
//! **(a) `file_bindings.target_language`** — the language of the resolved FOREIGN
//! symbol when it differs from the source file's language (`'rust'` for a matched
//! `rho:` URI, `'rholang'` for a matched MeTTa rule). Nullable; the
//! `polyglot_resolution` cron fills it.
//!
//! **(b) `polyglot_links`** — a first-class cross-language edge from a source
//! construct (a Rholang URI binding / a MeTTa rule / a Rholang contract) to a
//! FOREIGN symbol. It is kept SEPARATE from `symbol_references` because that
//! table's resolver is PROJECT-SCOPED (`resolve_symbol_reference_targets`,
//! `WHERE project_id = $1`) whereas these links are workspace-wide and
//! cross-project — the same rationale ADR-031 used to put cross-project edges
//! behind `code_graph_edges.target_project_id`. Each edge carries its own
//! `link_kind` provenance + `confidence`.
//!
//! # Vocabulary
//!
//! `link_kind` is the ADR-003 closed vocabulary from
//! [`crate::parsing::polyglot_link_kind`] — the CHECK is built from its
//! `sql_in_list()` so the writer and the constraint cannot drift
//! (golden-test-pinned).
//!
//! Idempotent: `ADD COLUMN IF NOT EXISTS` + `CREATE TABLE IF NOT EXISTS` +
//! `CREATE INDEX IF NOT EXISTS`. Never edit v77/v78/v79.

use sqlx::PgPool;

use crate::parsing::polyglot_link_kind;

pub(super) const POLYGLOT_LINKS: i32 = 80;
pub(super) const POLYGLOT_LINKS_NAME: &str = "polyglot_links";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    // (a) tag a binding with the language of its resolved FOREIGN target.
    sqlx::query("ALTER TABLE file_bindings ADD COLUMN IF NOT EXISTS target_language TEXT")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS ix_file_bindings_target_language \
         ON file_bindings (target_language) WHERE target_language IS NOT NULL",
    )
    .execute(pool)
    .await?;

    // (b) the first-class cross-language edge table. The CHECK vocabulary is
    // interpolated from the closed PolyglotLinkKind enum — the only dynamic
    // fragment, a fixed set of string literals (no user input), so AssertSqlSafe
    // is sound (mirrors v77_file_bindings).
    let create_sql = format!(
        "CREATE TABLE IF NOT EXISTS polyglot_links (
            id                 BIGSERIAL PRIMARY KEY,
            -- source side (the construct that references across the boundary)
            source_binding_id  BIGINT      REFERENCES file_bindings(id)  ON DELETE CASCADE,
            source_file_id     BIGINT NOT NULL REFERENCES indexed_files(id) ON DELETE CASCADE,
            source_symbol_id   BIGINT      REFERENCES file_symbols(id)   ON DELETE SET NULL,
            source_language    TEXT   NOT NULL,
            source_name        TEXT   NOT NULL,
            source_line        INT    NOT NULL,
            -- target side (the FOREIGN symbol reached)
            target_project_id  INT         REFERENCES projects(id)       ON DELETE SET NULL,
            target_file_id     BIGINT      REFERENCES indexed_files(id)  ON DELETE SET NULL,
            target_symbol_id   BIGINT      REFERENCES file_symbols(id)   ON DELETE SET NULL,
            target_language    TEXT   NOT NULL,
            target_raw         TEXT   NOT NULL,
            link_kind          TEXT   NOT NULL,
            confidence         REAL   NOT NULL DEFAULT 0.0
                               CHECK (confidence >= 0.0 AND confidence <= 1.0),
            computed_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
            CONSTRAINT chk_polyglot_link_kind CHECK (link_kind IN ({kinds})),
            CONSTRAINT uq_polyglot_link
                UNIQUE (source_file_id, source_name, source_line, link_kind, target_raw)
        )",
        kinds = polyglot_link_kind::sql_in_list(),
    );
    sqlx::query(sqlx::AssertSqlSafe(create_sql))
        .execute(pool)
        .await?;

    for stmt in [
        // Tool: "which Rholang contract calls this Rust host fn?" — anchor on the
        // FOREIGN (target) side, by symbol or by URI/name.
        "CREATE INDEX IF NOT EXISTS ix_polyglot_links_target \
         ON polyglot_links (target_language, target_symbol_id)",
        "CREATE INDEX IF NOT EXISTS ix_polyglot_links_target_raw \
         ON polyglot_links (target_raw)",
        // Tool: "what does this Rholang/MeTTa construct reach?" — anchor on source.
        "CREATE INDEX IF NOT EXISTS ix_polyglot_links_source \
         ON polyglot_links (source_language, source_symbol_id)",
        "CREATE INDEX IF NOT EXISTS ix_polyglot_links_source_file \
         ON polyglot_links (source_file_id)",
        // The send-site join (sync_ops.resource_key = source_name) and the
        // binding-back-reference both key off source_binding_id.
        "CREATE INDEX IF NOT EXISTS ix_polyglot_links_binding \
         ON polyglot_links (source_binding_id) WHERE source_binding_id IS NOT NULL",
    ] {
        sqlx::query(stmt).execute(pool).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(POLYGLOT_LINKS, 80);
        assert_eq!(POLYGLOT_LINKS_NAME, "polyglot_links");
    }

    #[test]
    fn check_vocabulary_is_the_closed_enum() {
        // Boy-Scout: a new PolyglotLinkKind that forgot this migration fails here
        // (CHECK list incomplete), not silently at insert time.
        let list = polyglot_link_kind::sql_in_list();
        assert!(list.contains("'rholang_system_process'"));
        assert!(list.contains("'metta_rule_to_rholang'"));
        assert!(list.contains("'rholang_registry_lookup'"));
    }
}
