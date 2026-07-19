//! Closed vocabulary for how a name is bound in a file's lexical scope (P7a).
//!
//! `file_bindings.binding_kind` records how each in-scope name was introduced
//! (an import, an aliased use, a glob, an extern-crate root). The resolver reads
//! these back to resolve a bare callee to the qualified target its `use` binding
//! names — turning a name that is ambiguous project-wide into an *exact*
//! resolution when the file's import scope disambiguates it.
//!
//! Per ADR-003 the column is `TEXT` + a `CHECK` built from [`sql_in_list`], with
//! a `#[cfg(test)]` golden test pinning the vocabulary — the same idiom as
//! [`crate::parsing::resolution_kind::ResolutionKind`]. The constraint is
//! installed by the `v77_file_bindings` migration; emitting the enum's
//! `as_db_str()` at the write site (not string literals) keeps writer ⇄ CHECK in
//! lockstep.
//!
//! `local_let` / `param` bindings (a full lexical symbol table with receiver
//! types) are intentionally deferred to the CPG layer (P7b) — the `file_bindings`
//! table shape already carries the `type_raw` / `type_tags` columns for them, so
//! adding them later needs no schema change.

/// How a name is bound in a file's import scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindingKind {
    /// `use foo::Bar;` — `bound_name = Bar`, `target_raw = foo::Bar`.
    Import,
    /// `use foo::Bar as B;` — `bound_name = B`, `target_raw = foo::Bar`.
    UseAlias,
    /// `use foo::*;` — `bound_name = *`, `target_raw = foo`. Does not
    /// disambiguate a single name (the exact-join won't fire), but still carries
    /// external classification for the module.
    GlobImport,
    /// `extern crate foo;` / a top-level dependency root.
    ExternCrate,
}

impl BindingKind {
    /// Canonical ordering; the source of the DB CHECK vocabulary.
    pub const ALL: &'static [BindingKind] = &[
        Self::Import,
        Self::UseAlias,
        Self::GlobImport,
        Self::ExternCrate,
    ];

    /// Stable string stored in `file_bindings.binding_kind`.
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::UseAlias => "use_alias",
            Self::GlobImport => "glob_import",
            Self::ExternCrate => "extern_crate",
        }
    }

    /// Parse a DB string back into the enum. Part of the closed surface (read by
    /// query layers); `#[allow(dead_code)]` documents it as a deliberate API
    /// member, the same idiom as `ResolutionKind::from_db_str`.
    #[allow(dead_code)]
    pub fn from_db_str(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.as_db_str() == s)
    }
}

/// SQL `IN (...)` value list built from [`BindingKind::ALL`] — the single source
/// of truth shared with the `chk_file_bindings_kind` constraint (migration
/// `v77_file_bindings`).
pub fn sql_in_list() -> String {
    BindingKind::ALL
        .iter()
        .map(|k| format!("'{}'", k.as_db_str()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn binding_kind_vocabulary_is_pinned() {
        let got: HashSet<&str> = BindingKind::ALL.iter().map(|k| k.as_db_str()).collect();
        let expected: HashSet<&str> = ["import", "use_alias", "glob_import", "extern_crate"]
            .into_iter()
            .collect();
        assert_eq!(
            got, expected,
            "BindingKind vocabulary drifted — update the v77_file_bindings CHECK together"
        );
        assert_eq!(BindingKind::ALL.len(), 4);
        assert_eq!(got.len(), 4, "duplicate as_db_str() value in BindingKind");
    }

    #[test]
    fn parse_roundtrips_for_all() {
        for k in BindingKind::ALL {
            assert_eq!(BindingKind::from_db_str(k.as_db_str()), Some(*k));
        }
        assert_eq!(BindingKind::from_db_str("nonsense"), None);
    }

    #[test]
    fn sql_in_list_quotes_every_value() {
        let s = sql_in_list();
        assert!(s.contains("'import'"), "got: {s}");
        assert!(s.contains("'use_alias'"));
        assert!(s.contains("'glob_import'"));
        assert!(s.contains("'extern_crate'"));
        assert_eq!(s.matches('\'').count(), BindingKind::ALL.len() * 2);
        assert_eq!(s.matches(',').count(), BindingKind::ALL.len() - 1);
    }
}
