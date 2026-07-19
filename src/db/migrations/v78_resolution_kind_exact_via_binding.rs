//! Migration step 78: re-issue `chk_symbol_refs_resolution_kind` for the
//! widened vocabulary that adds `exact_via_binding` (P7a).
//!
//! P7a adds a new resolution tier, [`crate::parsing::resolution_kind::
//! ResolutionKind::ExactViaBinding`] (0.9) — a bare callee resolved *exactly*
//! because a `use`-binding disambiguated it. The `chk_symbol_refs_resolution_kind`
//! CHECK was last issued by `v14_resolution_kind_vocab` from the 6-value
//! vocabulary; the resolver's new phase-2.5 would write `exact_via_binding`,
//! which that CHECK rejects — and since a resolution phase's UPDATE is one
//! transaction, the violation would roll the phase back (the exact failure mode
//! v14 itself fixed). This step re-issues the constraint from the now-7-value
//! [`crate::parsing::resolution_kind::sql_in_list`].
//!
//! Mirrors `v14_resolution_kind_vocab` verbatim (per ADR-003: never edit v14 —
//! add a new step re-issuing the CHECK). Version-gated + idempotent; the straggler
//! normalize is a no-op here (the new set is a strict superset of v14's, so no
//! existing value becomes invalid) but is kept for symmetry and safety.

use sqlx::PgPool;

use crate::parsing::resolution_kind;

pub(super) const RESOLUTION_KIND_EXACT_VIA_BINDING: i32 = 78;
pub(super) const RESOLUTION_KIND_EXACT_VIA_BINDING_NAME: &str =
    "resolution_kind_exact_via_binding";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    let in_list = resolution_kind::sql_in_list();

    let mut tx = pool.begin().await?;
    // The CHECK validation re-scans `symbol_references`; lift the per-statement
    // timeout for this transaction (reverts at commit) — same discipline as v14.
    sqlx::query("SET LOCAL statement_timeout = 0")
        .execute(&mut *tx)
        .await?;

    // Superset re-issue: no existing value becomes invalid (the new vocabulary
    // strictly adds `exact_via_binding`), so this normalize is a no-op — kept for
    // symmetry with v14 and to defend against any hand-edited straggler.
    let normalize = format!(
        "UPDATE symbol_references
            SET resolution_kind = NULL, resolution_confidence = NULL
          WHERE resolution_kind IS NOT NULL
            AND resolution_kind NOT IN ({in_list})"
    );
    sqlx::query(sqlx::AssertSqlSafe(normalize.as_str()))
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "ALTER TABLE symbol_references DROP CONSTRAINT IF EXISTS chk_symbol_refs_resolution_kind",
    )
    .execute(&mut *tx)
    .await?;
    let add = format!(
        "ALTER TABLE symbol_references ADD CONSTRAINT chk_symbol_refs_resolution_kind
            CHECK (resolution_kind IS NULL OR resolution_kind IN ({in_list}))"
    );
    sqlx::query(sqlx::AssertSqlSafe(add.as_str()))
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(RESOLUTION_KIND_EXACT_VIA_BINDING, 78);
        assert_eq!(
            RESOLUTION_KIND_EXACT_VIA_BINDING_NAME,
            "resolution_kind_exact_via_binding"
        );
    }

    #[test]
    fn constraint_vocabulary_includes_exact_via_binding() {
        let in_list = resolution_kind::sql_in_list();
        assert!(in_list.contains("'exact_via_binding'"));
        // The pre-P7a values remain present (superset).
        assert!(in_list.contains("'exact_via_import'"));
        assert!(in_list.contains("'external'"));
    }
}
