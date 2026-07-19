//! Language mapping + CPG construction (the Mode A / Mode B seam of §7.3).
//!
//! At P7b bring-up only **Rust** is wired, via **Mode A**: libcpg parses the
//! source itself with its vendored `tree-sitter-rust` (feature `lang-rust`).
//! pgmcp parses Rust with `syn`, not tree-sitter, so there is *zero* grammar
//! overlap and hence no duplicate-C-symbol link hazard (design §4.3, D1). Every
//! other language returns [`None`] from [`map_language`] — the tools then report
//! "no CPG backend for this language yet" rather than failing. Mode B
//! (`TreeSitterCpgBuilder::build_from_tree` with a pgmcp-supplied tree) is the
//! forward path for the pgmcp-parsed languages and is left for a later step.

use libcpg::{CodePropertyGraph, CpgBuilder, Language, TreeSitterCpgBuilder};
use rmcp::ErrorData as McpError;

/// Maps a pgmcp language string (the `indexed_files.language` column, e.g.
/// `"rust"`, `"Rust"`) to the libcpg [`Language`] that has a working CPG backend
/// *today*. Returns [`None`] for languages pgmcp cannot yet build a CPG for.
///
/// Case-insensitive. Only Rust is supported at bring-up (§7.3).
pub fn map_language(pgmcp_language: &str) -> Option<Language> {
    match pgmcp_language.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some(Language::Rust),
        _ => None,
    }
}

/// Builds a full CPG (AST + CFG + intraprocedural DFG — the default
/// [`CpgBuilderConfig`](libcpg::CpgBuilderConfig) enables both) for a Rust
/// source string using Mode A (libcpg's internal tree-sitter parse).
///
/// The Program Dependence Graph is **not** built here — it is per-function and
/// added on demand by the slicing backend ([`crate::cpg::slice`]) via
/// `PdgBuilder`, so the cached blob stays small and language-general.
pub fn build_rust(source: &str) -> Result<CodePropertyGraph, McpError> {
    TreeSitterCpgBuilder::new()
        .build(source, Language::Rust)
        .map_err(|e| {
            McpError::internal_error(format!("CPG construction failed: {e}"), None)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_language_maps_case_insensitively() {
        assert_eq!(map_language("rust"), Some(Language::Rust));
        assert_eq!(map_language("Rust"), Some(Language::Rust));
        assert_eq!(map_language(" RS "), Some(Language::Rust));
    }

    #[test]
    fn other_languages_have_no_backend_yet() {
        assert_eq!(map_language("python"), None);
        assert_eq!(map_language("typescript"), None);
        assert_eq!(map_language("go"), None);
        assert_eq!(map_language(""), None);
    }

    #[test]
    fn builds_a_nontrivial_rust_cpg() {
        let cpg = build_rust("fn f(x: i32) -> i32 { let y = x + 1; y }")
            .expect("rust build should succeed");
        assert!(cpg.node_count() > 1);
        assert_eq!(cpg.functions().count(), 1);
    }
}
