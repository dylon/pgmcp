//! Per-language extraction signatures — the staleness gate for re-parsing.
//!
//! # Why this exists
//!
//! The symbol-extraction cron re-parses a file only when its content changed:
//! `indexed_files.extracted_content_hash != content_hash` (the RC2
//! incremental-skip in `src/cron/symbol_extraction.rs`). That gate is content-
//! addressed and therefore *blind to changes in the parser itself*. Swap a
//! grammar, fix a tree-sitter query, teach a backend a new symbol kind — every
//! already-extracted file keeps its stale symbols forever, because its content
//! never changed. The same blindness produced the topic-model regression that
//! sat unnoticed for three weeks until `TOPICS_ALGO_SIGNATURE`
//! (`src/cron/topic_clustering.rs`) closed it for topics; this module closes it
//! for parsing.
//!
//! # Mechanism
//!
//! Each backend language carries an opaque signature naming the parsing stack
//! that produced its symbols. The map is persisted as JSON in
//! `pgmcp_metadata['symbol_extraction_signatures']`
//! (`db::queries::get_symbol_extraction_signatures`). On every cron pass the
//! stored map is compared against [`LANGUAGE_EXTRACTION_SIGNATURES`]; for each
//! language whose signature moved, the cron clears `extracted_content_hash` for
//! that language's files and drops the affected projects' watermarks, so Phase A
//! lists them again and Phase B re-parses them. Languages whose signature is
//! unchanged are untouched, so an invalidation costs exactly the re-parse it
//! needs and nothing more.
//!
//! # Bootstrap semantics
//!
//! An absent stored entry is read as [`BOOTSTRAP_SIGNATURE`] (`"v1"`) rather
//! than "unknown": every symbol row that predates this module was produced by
//! the parsing stack as it stood when the mechanism landed, and that state is
//! defined to be `v1`. This makes the first pass after deployment invalidate
//! exactly the languages whose signature has since moved past `v1` — not the
//! whole corpus (which a "stamp-only bootstrap" would have to avoid by never
//! invalidating, silently keeping stale rows).
//!
//! # When to bump a signature
//!
//! Bump the entry for every language whose *parse trees or extraction output*
//! can change:
//!
//! - the grammar crate is swapped or its version moves (a different generated
//!   parser),
//! - a tree-sitter query or node-kind match in `src/parsing/<lang>.rs` changes
//!   what is emitted,
//! - the backend starts emitting a new `SymbolKind`, import form, or reference
//!   kind.
//!
//! Do *not* bump for a change that cannot alter output — a tree-sitter *core*
//! upgrade that keeps the same grammar and ABI (0.25 → 0.26, ABI window
//! 13..=15) parses identically, and a grammar swap whose node-type set is
//! provably identical (the 58/58 Clojure case in ADR-043) emits identical
//! symbols. A needless bump costs a full re-parse of that language.

use std::collections::BTreeMap;

/// Signature attributed to symbols extracted before this mechanism existed.
///
/// Also the starting value for a newly added language: its files have no
/// `extracted_content_hash` yet, so they are extracted by the ordinary path and
/// need no invalidation.
pub const BOOTSTRAP_SIGNATURE: &str = "v1";

/// The parsing-stack signature of every backend language.
///
/// Must stay in bijection with `cron::symbol_extraction::BACKEND_LANGUAGES`
/// (pinned by `backend_languages_all_have_signatures` there) so no backend can
/// be added without deciding its signature.
///
/// | Language | Signature | Rationale for the current value |
/// |---|---|---|
/// | `lean` | `v2` | ADR-043 repointed `tree-sitter-lean4` from the published 0.3.0 crate to the patched upstream `main` clone, whose grammar has moved on (`decorated_declaration` wrapper, dotted `structure`/`inductive` names, doc comments on constructors, `BRACE_FIELD_SEP` external token). Same eight queried node types, but different trees. |
/// | everything else | `v1` | Unchanged parsing stack. The tree-sitter 0.25 → 0.26 core bump keeps the same grammars and ABI window, and the Clojure grammar swap is node-type-identical (58/58), so neither can change extraction output. |
pub const LANGUAGE_EXTRACTION_SIGNATURES: &[(&str, &str)] = &[
    ("rust", "v1"),
    ("python", "v1"),
    ("javascript", "v1"),
    ("typescript", "v1"),
    ("tsx", "v1"),
    ("java", "v1"),
    ("scala", "v1"),
    ("c", "v1"),
    ("cpp", "v1"),
    ("rholang", "v1"),
    ("metta", "v1"),
    ("clojure", "v1"),
    ("clojurescript", "v1"),
    ("coq", "v1"),
    ("tlaplus", "v1"),
    ("lean", "v2"),
    ("sage", "v1"),
    ("isabelle", "v1"),
    ("metamath", "v1"),
    ("why3", "v1"),
    ("tamarin", "v1"),
];

/// The current signature of `language`, or `None` if it has no backend.
pub fn extraction_signature(language: &str) -> Option<&'static str> {
    LANGUAGE_EXTRACTION_SIGNATURES
        .iter()
        .find(|(lang, _)| *lang == language)
        .map(|(_, sig)| *sig)
}

/// The full current signature map, in the form persisted to `pgmcp_metadata`.
pub fn current_signature_map() -> BTreeMap<String, String> {
    LANGUAGE_EXTRACTION_SIGNATURES
        .iter()
        .map(|(lang, sig)| ((*lang).to_string(), (*sig).to_string()))
        .collect()
}

/// Languages whose stored signature differs from the current one, i.e. whose
/// already-extracted symbols were produced by a different parsing stack and must
/// be re-extracted.
///
/// A language missing from `stored` is compared against [`BOOTSTRAP_SIGNATURE`]
/// (see the module docs). A language present in `stored` but absent from
/// [`LANGUAGE_EXTRACTION_SIGNATURES`] — a backend that was removed — is ignored:
/// there is nothing left to re-extract it with.
pub fn stale_languages(stored: &BTreeMap<String, String>) -> Vec<&'static str> {
    LANGUAGE_EXTRACTION_SIGNATURES
        .iter()
        .filter(|(lang, sig)| {
            stored
                .get(*lang)
                .map_or(BOOTSTRAP_SIGNATURE, |s| s.as_str())
                != *sig
        })
        .map(|(lang, _)| *lang)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn signature_table_has_no_duplicate_languages() {
        let mut seen = std::collections::HashSet::new();
        for (lang, _) in LANGUAGE_EXTRACTION_SIGNATURES {
            assert!(seen.insert(*lang), "duplicate signature entry for {lang}");
        }
    }

    #[test]
    fn signatures_are_non_empty() {
        for (lang, sig) in LANGUAGE_EXTRACTION_SIGNATURES {
            assert!(!sig.is_empty(), "empty signature for {lang}");
        }
    }

    #[test]
    fn bootstrap_invalidates_exactly_the_languages_past_v1() {
        // A fresh install (or the first pass after this module landed) has no
        // stored map; the absent entries read as BOOTSTRAP_SIGNATURE, so exactly
        // the languages whose signature has moved past it are invalidated —
        // never the whole corpus.
        let expected: Vec<&str> = LANGUAGE_EXTRACTION_SIGNATURES
            .iter()
            .filter(|(_, sig)| *sig != BOOTSTRAP_SIGNATURE)
            .map(|(lang, _)| *lang)
            .collect();
        assert_eq!(stale_languages(&BTreeMap::new()), expected);
    }

    #[test]
    fn lean_is_invalidated_by_the_adr_043_grammar_swap() {
        // Pins the concrete outcome of ADR-043: the Lean grammar changed, so its
        // symbols must be re-extracted; the node-type-identical Clojure swap and
        // the tree-sitter core bump must NOT trigger one.
        let stale = stale_languages(&BTreeMap::new());
        assert!(stale.contains(&"lean"));
        assert!(!stale.contains(&"clojure"));
        assert!(!stale.contains(&"clojurescript"));
        assert!(!stale.contains(&"rust"));
        assert!(!stale.contains(&"metta"));
    }

    #[test]
    fn stamped_map_is_a_fixpoint() {
        // After the cron stamps the current map, a second pass must invalidate
        // nothing — otherwise every pass would re-parse the corpus.
        assert!(stale_languages(&current_signature_map()).is_empty());
    }

    #[test]
    fn only_the_changed_language_is_stale() {
        let mut stored = current_signature_map();
        stored.insert("python".to_string(), "v0-old".to_string());
        assert_eq!(stale_languages(&stored), vec!["python"]);
    }

    #[test]
    fn partial_stored_map_reads_absent_entries_as_bootstrap() {
        // A map stamped before some languages had signatures: each absent entry is
        // compared against BOOTSTRAP_SIGNATURE, so an absent language is stale only
        // if its current signature has moved past it.
        let stored = map(&[("rust", "v1"), ("python", "v9-elsewhere")]);
        let stale = stale_languages(&stored);
        assert!(stale.contains(&"python"), "explicit mismatch is stale");
        assert!(stale.contains(&"lean"), "absent v1 vs current v2 is stale");
        assert!(!stale.contains(&"rust"), "explicit match is fresh");
        assert!(
            !stale.contains(&"metta"),
            "absent v1 vs current v1 is fresh"
        );
    }

    #[test]
    fn unknown_stored_language_is_ignored() {
        let mut stored = current_signature_map();
        stored.insert("cobol".to_string(), "v9".to_string());
        assert!(stale_languages(&stored).is_empty());
    }

    #[test]
    fn extraction_signature_lookup() {
        assert_eq!(extraction_signature("lean"), Some("v2"));
        assert_eq!(extraction_signature("rust"), Some(BOOTSTRAP_SIGNATURE));
        assert_eq!(extraction_signature("cobol"), None);
    }

    #[test]
    fn every_signature_language_has_a_backend() {
        for (lang, _) in LANGUAGE_EXTRACTION_SIGNATURES {
            assert!(
                crate::parsing::LanguageRegistry::for_language(lang).is_some(),
                "signature entry for {lang} has no registered LanguageBackend"
            );
        }
    }
}
