//! Stable serialization of a libcpg [`CodePropertyGraph`] to/from the
//! `cpg_cache.cpg_blob` BYTEA column (§7.3, migration v79).
//!
//! The cache owns its wire model instead of serializing petgraph's private
//! representation. A petgraph 0.6 → 0.7 upgrade demonstrated why that boundary
//! matters: both versions implement serde, but their binary layouts are not a
//! pgmcp storage contract. The version-1 envelope stores libcpg's public nodes,
//! edges, and graph metadata; canonicalizes identifiers and property keys; and
//! reconstructs the graph exclusively through libcpg's explicit-ID APIs.
//!
//! Every blob begins with [`CPG_CACHE_WIRE_PREFIX`]. The prefix is checked before
//! parsing the canonical JSON payload. Property values embed libcpg's bounded,
//! versioned `CPV1` byte form, whose node and edge tapes are flat and validated
//! before the graph is reconstructed. The table is also keyed by source content
//! hash *and* [`CPG_BUILDER_SIGNATURE`], so a source, builder, grammar, or
//! wire-format change causes a cache miss rather than interpreting stale bytes.
//!
//! A deserialize failure is treated by [`crate::cpg::CpgService`] as a cache
//! *miss* (rebuild), so a corrupt or format-shifted blob degrades gracefully
//! rather than failing a tool call.

use std::collections::HashSet;

use libcpg::{
    CodePropertyGraph, CpgEdge, CpgNode, CpgNodeKind, Language, LiteralKind, LockKind, MsgKind,
    NameOperationKind, NodeId, OwnershipOperationKind, PropertyKey, PropertyValue, SourceRange,
    TypeInfo,
};
use rmcp::ErrorData as McpError;
use serde::{Deserialize, Serialize};

/// Prefix for the current pgmcp-owned CPG cache wire format.
///
/// Keeping framing outside the payload lets the decoder reject old whole-graph
/// bincode blobs and arbitrary input before invoking serde_json.
const CPG_CACHE_WIRE_PREFIX: &[u8] = b"PGMCP-CPG\0\x03";

/// Maximum encoded CPG cache blob accepted or produced (256 MiB).
///
/// Indexed source files default to a 1 MiB cap. This deliberately generous
/// multiplier admits dense graphs while bounding a corrupt PostgreSQL BYTEA
/// value's allocation claim. Larger valid graphs remain usable in memory; the
/// service skips their best-effort cache write.
const MAX_CPG_CACHE_BLOB_BYTES: usize = 256 * 1024 * 1024;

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
pub const CPG_BUILDER_SIGNATURE: &str = "libcpg-0.1.1+petgraph-0.7+cache-wire-v3+property-cpv1+normalized-node-metadata+ts-0.26.11+lang-all+resolved-calls-dfg-v3";

/// True when a cached row may be served: it must have been built from the same
/// source **and** by the current builder.
///
/// `row_sig` is `None` for rows written before v82 ("unknown builder"), which can
/// never satisfy the second condition — that is how the one-time invalidation
/// happens.
pub fn is_cache_fresh(row_sha: &str, row_sig: Option<&str>, want_sha: &str) -> bool {
    row_sha == want_sha && row_sig == Some(CPG_BUILDER_SIGNATURE)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CpgCacheWireV3 {
    language: Language,
    source_path: Option<String>,
    source_code: Option<String>,
    root: Option<NodeId>,
    cfg_entries: Vec<NodeId>,
    cfg_exits: Vec<NodeId>,
    nodes: Vec<CachedNode>,
    edges: Vec<CpgEdge>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CachedNode {
    id: NodeId,
    kind: CpgNodeKind,
    literal_float_bits: Option<u64>,
    range: SourceRange,
    text: Option<String>,
    message_kind: Option<MsgKind>,
    name_operation: Option<NameOperationKind>,
    ownership_operation: Option<OwnershipOperationKind>,
    lock_kind: Option<LockKind>,
    allocation_type: Option<Box<TypeInfo>>,
    properties: Vec<(PropertyKey, PropertyValue)>,
    children: Vec<NodeId>,
    parent: Option<NodeId>,
}

impl CachedNode {
    fn from_node(node: &CpgNode) -> Result<Self, String> {
        let mut properties = Vec::with_capacity(
            node.properties
                .as_deref()
                .map_or(0, |properties| properties.len()),
        );
        if let Some(property_map) = node.properties.as_deref() {
            for (key, value) in property_map {
                value
                    .validate_with_limits(Default::default())
                    .map_err(|error| error.to_string())?;
                properties.push((key.clone(), value.clone()));
            }
        }
        properties.sort_by(|(left, _), (right, _)| {
            property_key_sort_key(left).cmp(&property_key_sort_key(right))
        });

        let mut kind = node.kind.clone();
        let literal_float_bits = match &mut kind {
            CpgNodeKind::Literal {
                kind: LiteralKind::Float(value),
            } => {
                let bits = value.to_bits();
                *value = 0.0;
                Some(bits)
            }
            _ => None,
        };

        Ok(Self {
            id: node.id,
            kind,
            literal_float_bits,
            range: node.range,
            text: node.text.as_deref().map(str::to_owned),
            message_kind: node.message_kind,
            name_operation: node.name_operation,
            ownership_operation: node.ownership_operation,
            lock_kind: node.lock_kind,
            allocation_type: node.allocation_type.clone(),
            properties,
            children: node.children.iter().copied().collect(),
            parent: node.parent,
        })
    }

    fn into_node(self) -> Result<CpgNode, String> {
        let mut kind = self.kind;
        if let Some(bits) = self.literal_float_bits {
            let CpgNodeKind::Literal {
                kind: LiteralKind::Float(value),
            } = &mut kind
            else {
                return Err(format!(
                    "node {} records float bits for a non-float literal",
                    self.id.as_u32()
                ));
            };
            *value = f64::from_bits(bits);
        }

        let mut properties = Vec::with_capacity(self.properties.len());
        for (key, value) in self.properties {
            value
                .validate_with_limits(Default::default())
                .map_err(|error| error.to_string())?;
            properties.push((key, value));
        }

        let mut node = CpgNode::new(self.id, kind, self.range);
        node.text = self.text.map(Into::into);
        node.message_kind = self.message_kind;
        node.name_operation = self.name_operation;
        node.ownership_operation = self.ownership_operation;
        node.lock_kind = self.lock_kind;
        node.allocation_type = self.allocation_type;
        node.properties =
            (!properties.is_empty()).then(|| Box::new(properties.into_iter().collect()));
        node.children = self.children.into_iter().collect();
        node.parent = self.parent;
        Ok(node)
    }
}

fn property_key_sort_key(key: &PropertyKey) -> (u8, &str) {
    match key {
        PropertyKey::Name => (0, ""),
        PropertyKey::Type => (1, ""),
        PropertyKey::Scope => (2, ""),
        PropertyKey::Visibility => (3, ""),
        PropertyKey::Mutable => (4, ""),
        PropertyKey::Static => (5, ""),
        PropertyKey::Async => (6, ""),
        PropertyKey::Custom(name) => (7, name),
    }
}

impl CpgCacheWireV3 {
    fn from_cpg(cpg: &CodePropertyGraph) -> Result<Self, String> {
        let mut nodes: Vec<_> = cpg
            .nodes()
            .map(CachedNode::from_node)
            .collect::<Result<_, _>>()?;
        nodes.sort_by_key(|node| node.id);

        let mut edges: Vec<_> = cpg.edges().cloned().collect();
        edges.sort_by_key(|edge| edge.id.as_u32());

        Ok(Self {
            language: cpg.language(),
            source_path: cpg.source_path().map(str::to_owned),
            source_code: cpg.source_code().map(str::to_owned),
            root: cpg.root(),
            cfg_entries: cpg.cfg_entries().to_vec(),
            cfg_exits: cpg.cfg_exits().to_vec(),
            nodes,
            edges,
        })
    }

    fn into_cpg(self) -> Result<CodePropertyGraph, String> {
        self.validate()?;

        let Self {
            language,
            source_path,
            source_code,
            root,
            cfg_entries,
            cfg_exits,
            mut nodes,
            edges,
        } = self;

        // libcpg defines the first explicitly inserted node as the root. Move
        // the recorded root to the front, then retain canonical identifier
        // order for every other node.
        if let Some(root) = root {
            let root_index = nodes
                .iter()
                .position(|node| node.id == root)
                .expect("validated root must exist");
            let root_node = nodes.remove(root_index);
            nodes.insert(0, root_node);
        }

        let mut cpg = CodePropertyGraph::new(language);
        if let Some(path) = source_path {
            cpg = cpg.with_source_path(path);
        }
        if let Some(code) = source_code {
            cpg = cpg.with_source_code(code);
        }

        for node in nodes {
            cpg.add_node_with_id(node.into_node()?);
        }
        for edge in edges {
            let id = edge.id;
            cpg.add_edge_with_id(edge).ok_or_else(|| {
                format!(
                    "edge {} references a node absent from the cache",
                    id.as_u32()
                )
            })?;
        }
        for entry in cfg_entries {
            cpg.add_cfg_entry(entry);
        }
        for exit in cfg_exits {
            cpg.add_cfg_exit(exit);
        }

        Ok(cpg)
    }

    fn validate(&self) -> Result<(), String> {
        let mut node_ids = HashSet::with_capacity(self.nodes.len());
        for node in &self.nodes {
            if node.id.as_u32() == u32::MAX {
                return Err("node id u32::MAX cannot be followed by a generated id".to_owned());
            }
            if !node_ids.insert(node.id) {
                return Err(format!("duplicate node id {}", node.id.as_u32()));
            }
        }
        if self.nodes.windows(2).any(|pair| pair[0].id >= pair[1].id) {
            return Err("nodes are not in canonical identifier order".to_owned());
        }

        match (self.nodes.is_empty(), self.root) {
            (true, Some(root)) => {
                return Err(format!("empty graph records root node {}", root.as_u32()));
            }
            (false, None) => return Err("non-empty graph has no root node".to_owned()),
            (_, Some(root)) if !node_ids.contains(&root) => {
                return Err(format!("root node {} is absent", root.as_u32()));
            }
            _ => {}
        }

        validate_node_list("CFG entry", &self.cfg_entries, &node_ids)?;
        validate_node_list("CFG exit", &self.cfg_exits, &node_ids)?;

        for node in &self.nodes {
            node.validate(&node_ids)?;
        }

        let mut edge_ids = HashSet::with_capacity(self.edges.len());
        for edge in &self.edges {
            if edge.id.as_u32() == u32::MAX {
                return Err("edge id u32::MAX cannot be followed by a generated id".to_owned());
            }
            if !edge_ids.insert(edge.id.as_u32()) {
                return Err(format!("duplicate edge id {}", edge.id.as_u32()));
            }
            if !node_ids.contains(&edge.source) || !node_ids.contains(&edge.target) {
                return Err(format!(
                    "edge {} has absent endpoint {} -> {}",
                    edge.id.as_u32(),
                    edge.source.as_u32(),
                    edge.target.as_u32()
                ));
            }
        }
        if self
            .edges
            .windows(2)
            .any(|pair| pair[0].id.as_u32() >= pair[1].id.as_u32())
        {
            return Err("edges are not in canonical identifier order".to_owned());
        }

        Ok(())
    }
}

impl CachedNode {
    fn validate(&self, node_ids: &HashSet<NodeId>) -> Result<(), String> {
        if self
            .properties
            .windows(2)
            .any(|pair| property_key_sort_key(&pair[0].0) >= property_key_sort_key(&pair[1].0))
        {
            return Err(format!(
                "node {} properties are not in canonical key order",
                self.id.as_u32()
            ));
        }
        for (_, value) in &self.properties {
            value
                .validate_with_limits(Default::default())
                .map_err(|error| format!("node {}: {error}", self.id.as_u32()))?;
        }

        match (&self.kind, self.literal_float_bits) {
            (
                CpgNodeKind::Literal {
                    kind: LiteralKind::Float(value),
                },
                Some(_),
            ) if value.to_bits() == 0.0f64.to_bits() => {}
            (CpgNodeKind::Literal { .. }, Some(_)) => {
                return Err(format!(
                    "node {} has non-canonical float literal framing",
                    self.id.as_u32()
                ));
            }
            (_, Some(_)) => {
                return Err(format!(
                    "node {} records float bits for a non-float literal",
                    self.id.as_u32()
                ));
            }
            (
                CpgNodeKind::Literal {
                    kind: LiteralKind::Float(_),
                },
                None,
            ) => {
                return Err(format!(
                    "node {} omits its float literal bit pattern",
                    self.id.as_u32()
                ));
            }
            _ => {}
        }

        if let Some(parent) = self.parent {
            validate_node_reference("AST parent", self.id, parent, node_ids)?;
        }
        validate_node_list(
            &format!("AST child of node {}", self.id.as_u32()),
            &self.children,
            node_ids,
        )?;

        match &self.kind {
            CpgNodeKind::Call {
                target: Some(target),
                ..
            } => validate_node_reference("call target", self.id, *target, node_ids)?,
            CpgNodeKind::Identifier {
                definition: Some(definition),
                ..
            } => validate_node_reference("identifier definition", self.id, *definition, node_ids)?,
            CpgNodeKind::Lambda { captures } => validate_node_list(
                &format!("lambda capture of node {}", self.id.as_u32()),
                captures,
                node_ids,
            )?,
            _ => {}
        }

        Ok(())
    }
}

fn validate_node_reference(
    label: &str,
    owner: NodeId,
    reference: NodeId,
    node_ids: &HashSet<NodeId>,
) -> Result<(), String> {
    if !node_ids.contains(&reference) {
        return Err(format!(
            "{label} {} on node {} is absent",
            reference.as_u32(),
            owner.as_u32()
        ));
    }
    Ok(())
}

fn validate_node_list(
    label: &str,
    ids: &[NodeId],
    node_ids: &HashSet<NodeId>,
) -> Result<(), String> {
    let mut seen = HashSet::with_capacity(ids.len());
    for id in ids {
        if !node_ids.contains(id) {
            return Err(format!("{label} node {} is absent", id.as_u32()));
        }
        if !seen.insert(*id) {
            return Err(format!("duplicate {label} node {}", id.as_u32()));
        }
    }
    Ok(())
}

fn validate_blob_len(len: usize) -> Result<(), McpError> {
    if len > MAX_CPG_CACHE_BLOB_BYTES {
        return Err(McpError::internal_error(
            format!("CPG cache blob is {len} bytes; maximum is {MAX_CPG_CACHE_BLOB_BYTES} bytes"),
            None,
        ));
    }
    Ok(())
}

/// Encodes a CPG in the canonical version-3 cache envelope.
pub fn serialize_cpg(cpg: &CodePropertyGraph) -> Result<Vec<u8>, McpError> {
    let wire = CpgCacheWireV3::from_cpg(cpg)
        .map_err(|e| McpError::internal_error(format!("CPG serialize failed: {e}"), None))?;
    wire.validate()
        .map_err(|e| McpError::internal_error(format!("CPG serialize failed: {e}"), None))?;
    let payload = serde_json::to_vec(&wire)
        .map_err(|e| McpError::internal_error(format!("CPG serialize failed: {e}"), None))?;
    let blob_len = CPG_CACHE_WIRE_PREFIX
        .len()
        .checked_add(payload.len())
        .ok_or_else(|| McpError::internal_error("CPG cache blob length overflow", None))?;
    validate_blob_len(blob_len)?;

    let mut blob = Vec::with_capacity(blob_len);
    blob.extend_from_slice(CPG_CACHE_WIRE_PREFIX);
    blob.extend_from_slice(&payload);
    Ok(blob)
}

/// Decodes and validates a version-3 CPG cache envelope.
pub fn deserialize_cpg(bytes: &[u8]) -> Result<CodePropertyGraph, McpError> {
    validate_blob_len(bytes.len())?;
    let payload = bytes.strip_prefix(CPG_CACHE_WIRE_PREFIX).ok_or_else(|| {
        McpError::internal_error("CPG deserialize failed: unknown cache wire prefix", None)
    })?;
    let wire: CpgCacheWireV3 = serde_json::from_slice(payload)
        .map_err(|e| McpError::internal_error(format!("CPG deserialize failed: {e}"), None))?;
    wire.into_cpg()
        .map_err(|e| McpError::internal_error(format!("CPG deserialize failed: {e}"), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpg::build::build_rust;
    use libcpg::{CpgEdgeKind, EdgeId, LiteralKind, PropertyValueKind};
    use proptest::prelude::*;

    fn assert_graph_identity(actual: &CodePropertyGraph, expected: &CodePropertyGraph) {
        assert_eq!(
            serialize_cpg(actual).expect("actual graph must be cacheable"),
            serialize_cpg(expected).expect("expected graph must be cacheable")
        );
    }

    fn insert_property(node: &mut CpgNode, key: PropertyKey, value: PropertyValue) {
        node.properties
            .get_or_insert_with(|| Box::new(Default::default()))
            .insert(key, value);
    }

    fn property<'a>(node: &'a CpgNode, key: &PropertyKey) -> Option<&'a PropertyValue> {
        node.properties
            .as_deref()
            .and_then(|properties| properties.get(key))
    }

    #[test]
    fn round_trips_a_built_cpg() {
        let cpg =
            build_rust("fn g() { let a = 1; let b = a; h(b); }").expect("build should succeed");
        let blob = serialize_cpg(&cpg).expect("serialize should succeed");
        assert!(!blob.is_empty());
        let payload = serde_json::to_vec(&CpgCacheWireV3::from_cpg(&cpg).expect("wire"))
            .expect("JSON payload");
        assert_eq!(blob.len(), CPG_CACHE_WIRE_PREFIX.len() + payload.len());

        let restored = deserialize_cpg(&blob).expect("deserialize should succeed");
        assert_graph_identity(&restored, &cpg);
        assert_eq!(serialize_cpg(&restored).expect("re-encode"), blob);
    }

    #[test]
    fn round_trips_empty_graph_metadata() {
        let cpg = CodePropertyGraph::new(Language::Python)
            .with_source_path("pkg/module.py")
            .with_source_code("");
        let restored = deserialize_cpg(&serialize_cpg(&cpg).expect("encode"))
            .expect("empty graph should decode");

        assert_graph_identity(&restored, &cpg);
        assert_eq!(restored.root(), None);
        assert_eq!(restored.source_path(), Some("pkg/module.py"));
        assert_eq!(restored.source_code(), Some(""));
    }

    #[test]
    fn round_trips_sparse_properties_and_all_normalized_node_metadata() {
        let mut cpg = CodePropertyGraph::new(Language::Rust);
        let root = CpgNode::new(
            NodeId::new(0),
            CpgNodeKind::Root,
            SourceRange::from_bytes(1, 2),
        )
        .with_message_kind(MsgKind::SendSync)
        .with_name_operation(NameOperationKind::Quote)
        .with_ownership_operation(OwnershipOperationKind::MutableBorrow)
        .with_lock_kind(LockKind::AcquireWrite)
        .with_allocation_type(
            TypeInfo::new("Vec")
                .with_reference(true)
                .with_mutable(true)
                .with_generic("u8"),
        );
        assert!(root.properties.is_none());
        cpg.add_node(root);

        let restored = deserialize_cpg(&serialize_cpg(&cpg).expect("encode metadata"))
            .expect("decode metadata");
        let restored = restored.node(NodeId::new(0)).expect("restored root");
        assert_eq!(restored.message_kind, Some(MsgKind::SendSync));
        assert_eq!(restored.name_operation, Some(NameOperationKind::Quote));
        assert_eq!(
            restored.ownership_operation,
            Some(OwnershipOperationKind::MutableBorrow)
        );
        assert_eq!(restored.lock_kind, Some(LockKind::AcquireWrite));
        assert_eq!(
            restored.allocation_type.as_deref(),
            Some(
                &TypeInfo::new("Vec")
                    .with_reference(true)
                    .with_mutable(true)
                    .with_generic("u8")
            )
        );
        assert!(restored.properties.is_none());
    }

    #[test]
    fn canonical_bytes_ignore_property_insertion_order() {
        fn graph(reverse: bool) -> CodePropertyGraph {
            let mut cpg = CodePropertyGraph::new(Language::Rust);
            let properties = [
                (PropertyKey::Custom("zeta".into()), PropertyValue::Int(7)),
                (PropertyKey::Name, PropertyValue::String("root".into())),
                (PropertyKey::Async, PropertyValue::Bool(true)),
            ];
            let mut node = CpgNode::new(
                NodeId::new(17),
                CpgNodeKind::Root,
                SourceRange::from_bytes(2, 9),
            );
            let indices: &[usize] = if reverse { &[2, 1, 0] } else { &[0, 1, 2] };
            for &index in indices {
                insert_property(
                    &mut node,
                    properties[index].0.clone(),
                    properties[index].1.clone(),
                );
            }
            cpg.add_node_with_id(node);
            cpg
        }

        assert_eq!(
            serialize_cpg(&graph(false)).expect("forward properties"),
            serialize_cpg(&graph(true)).expect("reverse properties")
        );
    }

    #[test]
    fn preserves_a_non_minimum_root_and_explicit_identifiers() {
        let mut cpg = CodePropertyGraph::new(Language::Rust);
        let root = cpg.add_node_with_id(CpgNode::new(
            NodeId::new(9),
            CpgNodeKind::Root,
            SourceRange::default(),
        ));
        let child = cpg.add_node_with_id(
            CpgNode::new(
                NodeId::new(2),
                CpgNodeKind::Literal {
                    kind: LiteralKind::Integer(42),
                },
                SourceRange::from_bytes(4, 6),
            )
            .with_parent(root),
        );
        cpg.node_mut(root).expect("root").children.push(child);
        cpg.add_edge_with_id(CpgEdge::new(
            EdgeId::new(23),
            root,
            child,
            CpgEdgeKind::AstChild,
        ));
        cpg.add_cfg_entry(root);
        cpg.add_cfg_exit(child);

        let restored = deserialize_cpg(&serialize_cpg(&cpg).expect("encode")).expect("decode");
        assert_graph_identity(&restored, &cpg);
        assert_eq!(restored.root(), Some(NodeId::new(9)));
    }

    #[test]
    fn flat_properties_round_trip_at_depth_100k_on_a_small_stack() {
        const DEPTH: usize = 100_000;
        let handle = std::thread::Builder::new()
            .name("pgmcp-property-cache-small-stack".into())
            .stack_size(256 * 1024)
            .spawn(|| {
                let mut value = PropertyValue::Null;
                for _ in 0..DEPTH {
                    value = PropertyValue::List(vec![value]);
                }

                let mut cpg = CodePropertyGraph::new(Language::Rust);
                let mut root =
                    CpgNode::new(NodeId::new(0), CpgNodeKind::Root, SourceRange::default());
                insert_property(&mut root, PropertyKey::Custom("deep".into()), value);
                cpg.add_node(root);

                let blob = serialize_cpg(&cpg).expect("deep property should encode iteratively");
                let restored =
                    deserialize_cpg(&blob).expect("deep property should decode iteratively");
                let value = restored
                    .node(NodeId::new(0))
                    .and_then(|node| property(node, &PropertyKey::Custom("deep".into())))
                    .expect("deep property");
                let mut cursor = value.as_ref();
                let mut depth = 0;
                loop {
                    match cursor.kind() {
                        PropertyValueKind::List(children) => {
                            assert_eq!(children.len(), 1);
                            cursor = children.get(0).expect("unary child");
                            depth += 1;
                        }
                        PropertyValueKind::Null => break,
                        _ => panic!("deep property shape changed"),
                    }
                }
                assert_eq!(depth, DEPTH);
            })
            .expect("spawn pgmcp property-cache small-stack test");

        handle
            .join()
            .expect("pgmcp property cache remains stack-safe at depth 100k");
    }

    #[test]
    fn all_float_bit_patterns_round_trip_exactly() {
        let literal_bits = 0x7FF8_0000_0000_0042;
        let property_bits = [
            0x8000_0000_0000_0000,
            0x7FF0_0000_0000_0000,
            0xFFF0_0000_0000_0000,
            0x7FF8_0000_0000_1234,
        ];

        let mut cpg = CodePropertyGraph::new(Language::Rust);
        let mut root = CpgNode::new(
            NodeId::new(0),
            CpgNodeKind::Literal {
                kind: LiteralKind::Float(f64::from_bits(literal_bits)),
            },
            SourceRange::default(),
        );
        insert_property(
            &mut root,
            PropertyKey::Custom("floats".into()),
            PropertyValue::List(
                property_bits
                    .into_iter()
                    .map(|bits| PropertyValue::Float(f64::from_bits(bits)))
                    .collect(),
            ),
        );
        cpg.add_node(root);

        let restored =
            deserialize_cpg(&serialize_cpg(&cpg).expect("encode floats")).expect("decode floats");
        let node = restored.node(NodeId::new(0)).expect("literal node");
        let CpgNodeKind::Literal {
            kind: LiteralKind::Float(literal),
        } = &node.kind
        else {
            panic!("literal kind changed");
        };
        assert_eq!(literal.to_bits(), literal_bits);

        let values = property(node, &PropertyKey::Custom("floats".into()))
            .expect("float property")
            .as_list()
            .expect("float property shape changed");
        assert_eq!(
            values
                .iter()
                .map(|value| value.as_float().expect("float property variant").to_bits())
                .collect::<Vec<_>>(),
            property_bits
        );
    }

    #[test]
    fn corrupt_blob_is_an_error_not_a_panic() {
        let garbage = [0xFFu8, 0x00, 0x13, 0x37, 0xAB];
        assert!(deserialize_cpg(&garbage).is_err());
    }

    #[test]
    fn wrong_prefix_and_trailing_bytes_are_rejected() {
        let cpg = CodePropertyGraph::new(Language::Rust);
        let mut blob = serialize_cpg(&cpg).expect("encode");
        blob[0] ^= 0xFF;
        assert!(deserialize_cpg(&blob).is_err());

        let mut blob = serialize_cpg(&cpg).expect("encode");
        blob.push(0xAA);
        assert!(deserialize_cpg(&blob).is_err());
    }

    #[test]
    fn invalid_inner_property_version_is_rejected() {
        let mut cpg = CodePropertyGraph::new(Language::Rust);
        let mut root = CpgNode::new(NodeId::new(0), CpgNodeKind::Root, SourceRange::default());
        insert_property(&mut root, PropertyKey::Name, PropertyValue::Bool(true));
        cpg.add_node(root);

        let wire = CpgCacheWireV3::from_cpg(&cpg).expect("wire");
        let mut payload = serde_json::to_value(wire).expect("JSON value");
        let encoded_property = payload["nodes"][0]["properties"][0][1]
            .as_array_mut()
            .expect("PropertyValue serializes as CPV1 bytes");
        assert_eq!(encoded_property[0], serde_json::json!(b'C'));
        assert_eq!(encoded_property[1], serde_json::json!(b'P'));
        assert_eq!(encoded_property[2], serde_json::json!(b'V'));
        assert_eq!(encoded_property[3], serde_json::json!(1));
        encoded_property[3] = serde_json::json!(2);

        let mut blob = CPG_CACHE_WIRE_PREFIX.to_vec();
        blob.extend_from_slice(&serde_json::to_vec(&payload).expect("mutated JSON payload"));
        assert!(deserialize_cpg(&blob).is_err());
    }

    #[test]
    fn invalid_wire_invariants_are_rejected() {
        let empty = CpgCacheWireV3 {
            language: Language::Rust,
            source_path: None,
            source_code: None,
            root: Some(NodeId::new(1)),
            cfg_entries: Vec::new(),
            cfg_exits: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
        };
        assert!(empty.clone().into_cpg().is_err());

        let node = CachedNode::from_node(&CpgNode::new(
            NodeId::new(1),
            CpgNodeKind::Root,
            SourceRange::default(),
        ))
        .expect("cache node");
        let duplicate = CpgCacheWireV3 {
            root: Some(NodeId::new(1)),
            nodes: vec![node.clone(), node],
            ..empty
        };
        assert!(duplicate.into_cpg().is_err());
    }

    #[test]
    fn oversized_blob_length_is_rejected_without_allocating_it() {
        assert!(validate_blob_len(MAX_CPG_CACHE_BLOB_BYTES).is_ok());
        assert!(validate_blob_len(MAX_CPG_CACHE_BLOB_BYTES + 1).is_err());
    }

    #[test]
    fn builder_signature_is_descriptive() {
        // An empty or placeholder signature would silently disable the guard.
        assert!(!CPG_BUILDER_SIGNATURE.is_empty());
        assert!(CPG_BUILDER_SIGNATURE.contains("libcpg"));
        assert!(CPG_BUILDER_SIGNATURE.contains("cache-wire-v3"));
        assert!(CPG_BUILDER_SIGNATURE.contains("normalized-node-metadata"));
        assert!(CPG_BUILDER_SIGNATURE.contains("property-cpv1"));
        assert!(CPG_BUILDER_SIGNATURE.contains("resolved-calls-dfg"));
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

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

        #[test]
        fn generated_graphs_round_trip_canonically(
            node_count in 1u32..24,
            root_seed in any::<u32>(),
            values in prop::collection::vec(any::<i64>(), 1..24),
            edge_seeds in prop::collection::vec((any::<u32>(), any::<u32>()), 0..48),
        ) {
            let root_offset = root_seed % node_count;
            let id = |offset: u32| NodeId::new(100 + offset * 3);
            let root = id(root_offset);
            let mut cpg = CodePropertyGraph::new(Language::Rust)
                .with_source_path("generated.rs")
                .with_source_code("property fixture");

            let mut order = vec![root_offset];
            order.extend((0..node_count).filter(|offset| *offset != root_offset));
            for offset in order {
                let value = values[(offset as usize) % values.len()];
                let mut node = CpgNode::new(
                    id(offset),
                    if offset == root_offset {
                        CpgNodeKind::Root
                    } else if offset % 2 == 0 {
                        CpgNodeKind::Literal {
                            kind: LiteralKind::Float(f64::from_bits(value as u64)),
                        }
                    } else {
                        CpgNodeKind::Literal { kind: LiteralKind::Integer(value) }
                    },
                    SourceRange::from_bytes(offset, offset.saturating_add(1)),
                );
                insert_property(&mut node, PropertyKey::Name, PropertyValue::Int(value));
                insert_property(&mut node,
                    PropertyKey::Custom(format!("key-{offset}").into()),
                    PropertyValue::List(vec![
                        PropertyValue::Uint(u64::from(offset)),
                        PropertyValue::Float(f64::from_bits(value as u64)),
                        PropertyValue::List(vec![PropertyValue::Bool(offset % 2 == 0)]),
                    ]),
                );
                cpg.add_node_with_id(node);
            }

            for (source_seed, target_seed) in edge_seeds {
                let source = id(source_seed % node_count);
                let target = id(target_seed % node_count);
                cpg.connect(source, target, CpgEdgeKind::ControlDependence);
            }
            cpg.add_cfg_entry(root);
            cpg.add_cfg_exit(id(node_count - 1));

            let blob = serialize_cpg(&cpg).expect("generated graph should encode");
            let restored = deserialize_cpg(&blob).expect("generated graph should decode");
            prop_assert_eq!(serialize_cpg(&restored).expect("canonical re-encode"), blob);
        }
    }
}
