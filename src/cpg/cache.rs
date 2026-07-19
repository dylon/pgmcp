//! Serialization of a libcpg [`CodePropertyGraph`] to/from the `cpg_cache.cpg_blob`
//! BYTEA column (§7.3, migration v79).
//!
//! libcpg is depended on with its `serde` feature, which derives
//! `Serialize`/`Deserialize` for the whole graph model (nodes, edges, the
//! `petgraph` backbone via `petgraph/serde-1`). We encode with **bincode 1.x** —
//! a compact, self-describing-free binary format already in pgmcp's dependency
//! tree — keyed in the table by the source content hash so a re-indexed file
//! never deserializes a stale graph.
//!
//! A deserialize failure is treated by [`crate::cpg::CpgService`] as a cache
//! *miss* (rebuild), so a corrupt or format-shifted blob degrades gracefully
//! rather than failing a tool call.

use libcpg::CodePropertyGraph;
use rmcp::ErrorData as McpError;

/// Encodes a CPG to a bincode blob for storage in `cpg_cache.cpg_blob`.
pub fn serialize_cpg(cpg: &CodePropertyGraph) -> Result<Vec<u8>, McpError> {
    bincode::serialize(cpg)
        .map_err(|e| McpError::internal_error(format!("CPG serialize failed: {e}"), None))
}

/// Decodes a CPG from a bincode blob read from `cpg_cache.cpg_blob`.
pub fn deserialize_cpg(bytes: &[u8]) -> Result<CodePropertyGraph, McpError> {
    bincode::deserialize(bytes)
        .map_err(|e| McpError::internal_error(format!("CPG deserialize failed: {e}"), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpg::build::build_rust;

    #[test]
    fn round_trips_a_built_cpg() {
        let cpg = build_rust("fn g() { let a = 1; let b = a; h(b); }")
            .expect("build should succeed");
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
}
