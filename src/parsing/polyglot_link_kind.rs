//! Closed vocabulary for cross-language ("polyglot") reference links (P7f).
//!
//! `polyglot_links.link_kind` records HOW a construct in one F1R3FLY language
//! reaches a symbol in another: a Rholang `rho:*` URI binding resolving to its
//! Rust runtime handler, a MeTTa rule mapping to the Rholang contract of the
//! same atom name, a MeTTa `import!` reaching another module, etc. Unlike
//! `symbol_references.resolution_kind` — whose resolver is *project-scoped*
//! (`resolve_symbol_reference_targets`, `WHERE project_id = $1`) — a polyglot
//! link is workspace-wide and cross-*project* (a `.rho` in one project → Rust in
//! `f1r3node`) and frequently *not* a `file_symbols` name match (a `rho:` URI is
//! not a Rust symbol name), so it lives in its own first-class edge table with
//! its own `link_kind` provenance + `confidence`.
//!
//! Per ADR-003 the column is `TEXT` + a `CHECK` built from [`sql_in_list`], with
//! a `#[cfg(test)]` golden test pinning the vocabulary — the same idiom as
//! [`crate::parsing::binding_kind::BindingKind`],
//! [`crate::parsing::resolution_kind::ResolutionKind`], and
//! [`crate::parsing::sync_ops::SyncOpKind`]. The constraint is installed by the
//! `v80_polyglot_links` migration; emitting the enum's `as_db_str()` from the
//! `polyglot_resolution` cron (not string literals) keeps writer ⇄ CHECK in
//! lockstep at compile time.
//!
//! Kept self-contained (no DB dependency) so the parsing layer stays leaf-level.

use serde::{Deserialize, Serialize};

/// How a cross-language reference was established. Ordered most-authoritative
/// first; [`PolyglotLinkKind::ALL`] is the source of the DB CHECK vocabulary and
/// the `confidence` ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolyglotLinkKind {
    /// A Rholang `` new x(`rho:io:stdout`) `` binding whose URI resolves to a
    /// Rust runtime `Definition { urn: "rho:…", handler: … }` registration
    /// (f1r3node `std_system_processes`). The authoritative Rholang↔Rust
    /// interface contract; confidence 0.95.
    RholangSystemProcess,
    /// A MeTTa rule head atom (`(= (foo …) …)` → `foo`) mapping to the Rholang
    /// contract of the same name (MeTTaTron compiles MeTTa → Rholang);
    /// confidence 0.7.
    MettaRuleToRholang,
    /// The inverse view (a Rholang contract reached FROM a MeTTa rule), surfaced
    /// so the tool can answer "which MeTTa rule maps to this Rholang contract";
    /// confidence 0.7.
    RholangContractFromMetta,
    /// A MeTTa `(import! &space file)` reaching another MeTTa / Rholang module
    /// by file basename; confidence 0.6.
    MettaSpaceImport,
    /// A Rholang name bound via `rho:registry:lookup` to a registered contract.
    /// Reserved for a future registry-aware pass; not emitted by the current
    /// cron (confidence 0.5), the same "reserved member" posture as
    /// [`crate::parsing::resolution_kind::ResolutionKind::External`].
    RholangRegistryLookup,
}

impl PolyglotLinkKind {
    /// Canonical ordering (most authoritative first); also the source of the DB
    /// CHECK vocabulary and the `confidence` ladder.
    pub const ALL: &'static [PolyglotLinkKind] = &[
        Self::RholangSystemProcess,
        Self::MettaRuleToRholang,
        Self::RholangContractFromMetta,
        Self::MettaSpaceImport,
        Self::RholangRegistryLookup,
    ];

    /// Stable string stored in `polyglot_links.link_kind`.
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::RholangSystemProcess => "rholang_system_process",
            Self::MettaRuleToRholang => "metta_rule_to_rholang",
            Self::RholangContractFromMetta => "rholang_contract_from_metta",
            Self::MettaSpaceImport => "metta_space_import",
            Self::RholangRegistryLookup => "rholang_registry_lookup",
        }
    }

    /// Parse a DB string back into the enum. Part of the closed surface (read by
    /// query layers that filter `polyglot_links` by kind); `#[allow(dead_code)]`
    /// documents it as a deliberate API member, the same idiom as
    /// `BindingKind::from_db_str` / `ResolutionKind::from_db_str`.
    #[allow(dead_code)]
    pub fn from_db_str(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.as_db_str() == s)
    }

    /// The `confidence` paired with this link kind, in `[0.0, 1.0]`. The single
    /// source of truth for the confidence the `polyglot_resolution` cron writes
    /// alongside `link_kind` — keeps the per-phase INSERTs from drifting from the
    /// kind's meaning (mirrors [`crate::parsing::resolution_kind::ResolutionKind::confidence`]).
    pub fn confidence(self) -> f32 {
        match self {
            Self::RholangSystemProcess => 0.95,
            Self::MettaRuleToRholang => 0.7,
            Self::RholangContractFromMetta => 0.7,
            Self::MettaSpaceImport => 0.6,
            Self::RholangRegistryLookup => 0.5,
        }
    }
}

/// SQL `IN (...)` value list built from [`PolyglotLinkKind::ALL`] — the single
/// source of truth shared with the `chk_polyglot_link_kind` constraint
/// (migration `v80_polyglot_links`).
pub fn sql_in_list() -> String {
    PolyglotLinkKind::ALL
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
    fn polyglot_link_kind_vocabulary_is_pinned() {
        let got: HashSet<&str> = PolyglotLinkKind::ALL
            .iter()
            .map(|k| k.as_db_str())
            .collect();
        let expected: HashSet<&str> = [
            "rholang_system_process",
            "metta_rule_to_rholang",
            "rholang_contract_from_metta",
            "metta_space_import",
            "rholang_registry_lookup",
        ]
        .into_iter()
        .collect();
        assert_eq!(
            got, expected,
            "PolyglotLinkKind vocabulary drifted from pinned set — update the \
             v80_polyglot_links CHECK and the polyglot_resolution cron together"
        );
        assert_eq!(PolyglotLinkKind::ALL.len(), 5);
        assert_eq!(
            got.len(),
            5,
            "duplicate as_db_str() value in PolyglotLinkKind"
        );
    }

    #[test]
    fn parse_roundtrips_for_all() {
        for k in PolyglotLinkKind::ALL {
            assert_eq!(PolyglotLinkKind::from_db_str(k.as_db_str()), Some(*k));
        }
        assert_eq!(PolyglotLinkKind::from_db_str("nonsense"), None);
        assert_eq!(
            PolyglotLinkKind::from_db_str("rholang_uri_to_rust_host"),
            None
        );
    }

    #[test]
    fn sql_in_list_quotes_every_value() {
        let s = sql_in_list();
        assert!(s.starts_with("'rholang_system_process'"), "got: {s}");
        assert!(s.contains("'metta_rule_to_rholang'"));
        assert!(s.contains("'metta_space_import'"));
        assert!(s.contains("'rholang_registry_lookup'"));
        assert_eq!(s.matches('\'').count(), PolyglotLinkKind::ALL.len() * 2);
        assert_eq!(s.matches(',').count(), PolyglotLinkKind::ALL.len() - 1);
    }

    #[test]
    fn confidence_within_bounds() {
        for k in PolyglotLinkKind::ALL {
            let c = k.confidence();
            assert!(
                (0.0..=1.0).contains(&c),
                "{k:?} confidence {c} out of [0,1]"
            );
        }
        // The system-process link is the most authoritative (a compiled Rust
        // interface contract), strictly above the name-convention MeTTa links.
        assert!(
            PolyglotLinkKind::RholangSystemProcess.confidence()
                > PolyglotLinkKind::MettaRuleToRholang.confidence()
        );
        assert!(
            PolyglotLinkKind::MettaSpaceImport.confidence()
                > PolyglotLinkKind::RholangRegistryLookup.confidence()
        );
    }
}
