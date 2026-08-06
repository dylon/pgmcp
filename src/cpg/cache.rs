//! Serialization of a libcpg [`CodePropertyGraph`] to/from the `cpg_cache.cpg_blob`
//! BYTEA column (§7.3, migration v79).
//!
//! libcpg is depended on with its `serde` feature, which derives
//! `Serialize`/`Deserialize` for the whole graph model (nodes, edges, the
//! `petgraph` backbone via `petgraph/serde-1`). We encode with **bincode 1.x** —
//! a compact, self-describing-free binary format already in pgmcp's dependency
//! tree — keyed in the table by the source content hash *and* the builder
//! signature below, so neither a re-indexed file nor a libcpg/grammar upgrade can
//! deserialize a stale graph.
//!
//! A deserialize failure is treated by [`crate::cpg::CpgService`] as a cache
//! *miss* (rebuild), so a corrupt or format-shifted blob degrades gracefully
//! rather than failing a tool call.

use libcpg::CodePropertyGraph;
use rmcp::ErrorData as McpError;

/// Identity of the builder that produces a cached CPG, stored in
/// `cpg_cache.builder_sig` (migration v82) and required to match on a cache hit.
///
/// The `content_sha` key alone answers "was this blob built from this source?" but
/// not "was it built by this code?". When libcpg v0.1.1 moved to tree-sitter
/// 0.26.11 and bumped `tree-sitter-rust` 0.23 → 0.24 (ADR-043), every cached blob
/// became the output of a grammar pgmcp no longer links — and, the source bytes
/// being unchanged, would have been served indefinitely.
///
/// **Bump this whenever the graph a build produces can differ:** a libcpg version
/// change, a grammar version change, or a change to `crate::cpg::build`. Bumping
/// invalidates the whole cache, which re-warms lazily on tool use (v79's
/// build-on-demand trade, unchanged). The value is descriptive on purpose — an
/// operator reading `cpg_cache` should be able to tell what produced a row —
/// following the `pgmcp-pattern-embedding-v6` / `pgmcp-topics-v3` idiom.
pub const CPG_BUILDER_SIGNATURE: &str =
    "libcpg-0.1.1+ts-0.26.11+lang-all+scc-complexity-locations-v2";

/// True when a cached row may be served: it must have been built from the same
/// source **and** by the current builder.
///
/// `row_sig` is `None` for rows written before v82 ("unknown builder"), which can
/// never satisfy the second condition — that is how the one-time invalidation
/// happens.
pub fn is_cache_fresh(row_sha: &str, row_sig: Option<&str>, want_sha: &str) -> bool {
    row_sha == want_sha && row_sig == Some(CPG_BUILDER_SIGNATURE)
}

/// Encodes a CPG to a bincode blob for storage in `cpg_cache.cpg_blob`.
pub fn serialize_cpg(cpg: &CodePropertyGraph) -> Result<Vec<u8>, McpError> {
    crate::bincode_compat::serialize(cpg)
        .map_err(|e| McpError::internal_error(format!("CPG serialize failed: {e}"), None))
}

/// Decodes a CPG from a bincode blob read from `cpg_cache.cpg_blob`.
pub fn deserialize_cpg(bytes: &[u8]) -> Result<CodePropertyGraph, McpError> {
    crate::bincode_compat::deserialize(bytes)
        .map_err(|e| McpError::internal_error(format!("CPG deserialize failed: {e}"), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpg::build::build_rust;

    #[test]
    fn round_trips_a_built_cpg() {
        let cpg =
            build_rust("fn g() { let a = 1; let b = a; h(b); }").expect("build should succeed");
        let blob = serialize_cpg(&cpg).expect("serialize should succeed");
        assert!(!blob.is_empty());

        let restored = deserialize_cpg(&blob).expect("deserialize should succeed");
        // Structural identity survives the round trip.
        assert_eq!(restored.node_count(), cpg.node_count());
        assert_eq!(restored.edge_count(), cpg.edge_count());
        assert_eq!(restored.functions().count(), cpg.functions().count());
    }

    #[test]
    fn corrupt_blob_is_an_error_not_a_panic() {
        let garbage = [0xFFu8, 0x00, 0x13, 0x37, 0xAB];
        assert!(deserialize_cpg(&garbage).is_err());
    }

    #[test]
    fn builder_signature_is_descriptive() {
        // An empty or placeholder signature would silently disable the guard.
        assert!(!CPG_BUILDER_SIGNATURE.is_empty());
        assert!(CPG_BUILDER_SIGNATURE.contains("libcpg"));
    }

    #[test]
    fn cache_is_fresh_only_for_same_source_and_same_builder() {
        assert!(is_cache_fresh("abc", Some(CPG_BUILDER_SIGNATURE), "abc"));
        // Source changed → miss (the v79 behavior, preserved).
        assert!(!is_cache_fresh("abc", Some(CPG_BUILDER_SIGNATURE), "def"));
        // Builder changed → miss (what v82 adds).
        assert!(!is_cache_fresh(
            "abc",
            Some("libcpg-0.1.0+ts-rust-0.23"),
            "abc"
        ));
        // Pre-v82 row ("unknown builder") → miss, so the cache invalidates once.
        assert!(!is_cache_fresh("abc", None, "abc"));
    }
}
