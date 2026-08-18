//! Deterministic adapters from pgmcp's petgraph graphs to libcpg projections.
//!
//! The adapter is deliberately one-way: pgmcp retains its node and edge
//! payloads while libcpg receives a compact, read-only compressed-sparse-row
//! (CSR) graph kernel. The returned back-map translates every dense projection
//! identifier to the corresponding petgraph [`NodeIndex`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use libcpg::{
    AnalysisError, CentralityBudget, CentralityKind, CentralityScores,
    CommunityAssignment as LibcpgCommunityAssignment, CommunityKind, CycleSet as LibcpgCycleSet,
    EdgeCentralityScores, IterationOptions, KTrussDecomposition as LibcpgKTrussDecomposition,
    KatzOptions, MotifCensus as LibcpgMotifCensus, NodeId, Spectral as LibcpgSpectral,
    SpectralOptions,
    analysis::{GraphProjection, ProjectionKind},
};
pub use libcpg::{
    BetweennessOptions, CycleOptions, LouvainOptions, MAX_GRAPHLET_NODES, MAX_TRIAD_NODES,
    MotifOptions, PageRankOptions, TRIAD_NAMES,
};
use petgraph::{
    graph::{DiGraph, NodeIndex},
    visit::EdgeRef,
};
use thiserror::Error;

use crate::graph::types::EdgeCost;

/// Libcpg Louvain communities remapped to pgmcp's petgraph indices.
///
/// The ordered map is part of the adapter contract: iterating or serializing a
/// result is stable across repeated runs and edge-insertion permutations.
/// Community identifiers are contiguous from zero and canonicalized by the
/// smallest [`NodeIndex`] in each community.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedCommunityAssignment {
    /// Petgraph node to canonical community identifier.
    pub communities: BTreeMap<NodeIndex, usize>,
    /// Number of distinct communities in `communities`.
    pub num_communities: usize,
    /// Generalized weighted-undirected modularity of this exact partition.
    pub modularity: f64,
}

/// Failure at the checked petgraph-to-libcpg Louvain boundary.
#[derive(Debug, Error)]
pub enum CommunityDetectionError {
    /// Libcpg rejected the graph projection or Louvain options.
    #[error("libcpg Louvain analysis failed: {source}")]
    Analysis {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg returned a non-Louvain community assignment.
    #[error("libcpg Louvain analysis returned unexpected assignment kind {actual:?}")]
    UnexpectedKind {
        /// Returned community-analysis kind.
        actual: CommunityKind,
    },
    /// Libcpg returned an assignment labeled with a different resolution.
    #[error("libcpg Louvain analysis returned resolution {actual}; requested {requested}")]
    ResolutionMismatch {
        /// Requested generalized-modularity resolution.
        requested: f64,
        /// Resolution stored on the returned assignment.
        actual: f64,
    },
    /// Libcpg returned vectors that do not cover the projection exactly.
    #[error(
        "libcpg Louvain analysis returned misaligned vectors: projected={projected}, nodes={nodes}, communities={communities}"
    )]
    Misaligned {
        /// Number of projected petgraph nodes.
        projected: usize,
        /// Number of stable identifiers returned by libcpg.
        nodes: usize,
        /// Number of aligned community identifiers returned by libcpg.
        communities: usize,
    },
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg Louvain analysis returned unknown dense node {node}")]
    UnknownNode {
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned the same stable identifier more than once.
    #[error("libcpg Louvain analysis returned duplicate dense node {node}")]
    DuplicateNode {
        /// Repeated dense identifier.
        node: u32,
    },
    /// Libcpg returned stable nodes out of canonical projection order.
    #[error(
        "libcpg Louvain analysis returned dense node {actual} at position {position}; expected {expected}"
    )]
    NonCanonicalNodeOrder {
        /// Position in the aligned result vectors.
        position: usize,
        /// Dense identifier required at that position.
        expected: u32,
        /// Dense identifier actually returned.
        actual: u32,
    },
    /// An aligned community identifier exceeds the reported community count.
    #[error(
        "libcpg Louvain analysis assigned dense node {node} to community {community}, outside reported count {num_communities}"
    )]
    InvalidCommunity {
        /// Dense node whose assignment is invalid.
        node: u32,
        /// Invalid community identifier.
        community: u32,
        /// Reported number of communities.
        num_communities: usize,
    },
    /// Community identifiers were not canonical by smallest member.
    #[error(
        "libcpg Louvain analysis first assigned dense node {node} to community {actual}; expected next canonical id {expected}"
    )]
    NonCanonicalCommunity {
        /// Dense node introducing the non-canonical identifier.
        node: u32,
        /// Next canonical identifier required at this node.
        expected: usize,
        /// Identifier actually returned.
        actual: u32,
    },
    /// The distinct assignment count disagreed with the result envelope.
    #[error(
        "libcpg Louvain analysis reported {reported} communities but assigned {distinct} distinct identifiers"
    )]
    InconsistentCommunityCount {
        /// Community count in the libcpg result envelope.
        reported: usize,
        /// Number of distinct aligned identifiers.
        distinct: usize,
    },
    /// The modularity score cannot be ranked or serialized reliably.
    #[error("libcpg Louvain analysis returned non-finite modularity {modularity}")]
    NonFiniteModularity {
        /// Invalid modularity value.
        modularity: f64,
    },
}

/// Libcpg k-truss edge assignments remapped to pgmcp's petgraph indices.
///
/// Every key is a canonical `(smaller, larger)` simple edge. The ordered map
/// makes iteration and serialization independent of hash state or source-edge
/// insertion order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedKTrussDecomposition {
    /// Canonical simple edge to its largest containing truss order.
    pub edge_trussness: BTreeMap<(NodeIndex, NodeIndex), u32>,
    /// Largest edge trussness present, or zero when the graph has no edges.
    pub max_truss: u32,
}

/// Failure at the checked petgraph-to-libcpg k-truss boundary.
#[derive(Debug, Error)]
pub enum KTrussDecompositionError {
    /// Libcpg rejected the graph projection or its simple-edge budget.
    #[error("libcpg k-truss analysis failed: {source}")]
    Analysis {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg returned an endpoint outside the dense adapter domain.
    #[error("libcpg k-truss analysis returned unknown dense {role} endpoint {node}")]
    UnknownNode {
        /// Endpoint role used in the diagnostic.
        role: &'static str,
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned a loop although k-truss uses a simple topology.
    #[error("libcpg k-truss analysis returned self-loop at dense node {node}")]
    SelfLoop {
        /// Dense endpoint of the invalid loop.
        node: u32,
    },
    /// Libcpg returned a simple edge with descending endpoints.
    #[error(
        "libcpg k-truss analysis returned non-canonical dense edge ({edge_source}, {edge_target})"
    )]
    NonCanonicalEndpoint {
        /// Returned source identifier.
        edge_source: u32,
        /// Returned target identifier.
        edge_target: u32,
    },
    /// Libcpg returned canonical edges outside lexicographic order.
    #[error(
        "libcpg k-truss analysis returned dense edge ({edge_source}, {edge_target}) after ({previous_source}, {previous_target})"
    )]
    NonCanonicalEdgeOrder {
        /// Source of the previous edge.
        previous_source: u32,
        /// Target of the previous edge.
        previous_target: u32,
        /// Source of the out-of-order edge.
        edge_source: u32,
        /// Target of the out-of-order edge.
        edge_target: u32,
    },
    /// Libcpg returned one canonical simple edge more than once.
    #[error("libcpg k-truss analysis returned duplicate dense edge ({edge_source}, {edge_target})")]
    DuplicateEdge {
        /// Repeated source identifier.
        edge_source: u32,
        /// Repeated target identifier.
        edge_target: u32,
    },
    /// Libcpg returned an edge absent from the projected simple topology.
    #[error(
        "libcpg k-truss analysis returned edge ({source_index}, {target_index}) outside the projected graph"
    )]
    UnexpectedEdge {
        /// Petgraph source index of the unexpected edge.
        source_index: usize,
        /// Petgraph target index of the unexpected edge.
        target_index: usize,
    },
    /// Libcpg did not return exactly one result for every projected simple edge.
    #[error(
        "libcpg k-truss analysis returned {returned} edges for a {projected}-edge simple projection"
    )]
    EdgeSetMismatch {
        /// Number of canonical projected edges.
        projected: usize,
        /// Number of distinct returned edges.
        returned: usize,
    },
    /// Edge trussness must be at least two.
    #[error(
        "libcpg k-truss analysis assigned invalid trussness {trussness} to dense edge ({edge_source}, {edge_target})"
    )]
    InvalidTrussness {
        /// Returned source identifier.
        edge_source: u32,
        /// Returned target identifier.
        edge_target: u32,
        /// Invalid trussness.
        trussness: u32,
    },
    /// The envelope maximum disagrees with its edge assignments.
    #[error(
        "libcpg k-truss analysis reported max_truss={reported}; edge assignments imply {actual}"
    )]
    InconsistentMaxTruss {
        /// Maximum stored in the libcpg result envelope.
        reported: u32,
        /// Maximum recomputed from returned edges.
        actual: u32,
    },
}

/// Libcpg simple cycles remapped to pgmcp's petgraph indices.
///
/// Every retained cycle is rotation-normalized to its smallest node and the
/// collection is sorted by `(length, lexicographic node order)`. The closing
/// edge from the final node to the first is implicit. A count-cap breach is
/// never silent: `first_dropped_cycle` witnesses one omitted cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedCycleSet {
    /// Canonical retained simple directed cycles.
    pub cycles: Vec<Vec<NodeIndex>>,
    /// Effective cycle-length limit after libcpg's hard ceiling is applied.
    pub max_length: usize,
    /// Effective retained-cycle limit after libcpg's hard ceiling is applied.
    pub max_cycles: usize,
    /// Whether at least one unique cycle was omitted by `max_cycles`.
    pub truncated: bool,
    /// Proven lower bound on omitted cycles: zero when complete, one when capped.
    pub dropped_cycles: usize,
    /// Canonical first omitted cycle when `truncated` is true.
    pub first_dropped_cycle: Option<Vec<NodeIndex>>,
}

/// Failure at the checked petgraph-to-libcpg simple-cycle boundary.
#[derive(Debug, Error)]
pub enum CycleEnumerationError {
    /// Libcpg rejected the graph projection.
    #[error("libcpg simple-cycle analysis failed: {source}")]
    Analysis {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg did not return exactly the projected dense-node sequence.
    #[error(
        "libcpg simple-cycle analysis returned {returned} nodes for a {projected}-node projection"
    )]
    MisalignedNodes {
        /// Number of projected petgraph nodes.
        projected: usize,
        /// Number of dense identifiers in the result envelope.
        returned: usize,
    },
    /// Libcpg returned dense nodes out of canonical projection order.
    #[error(
        "libcpg simple-cycle analysis returned dense node {actual} at position {position}; expected {expected}"
    )]
    NonCanonicalNodeOrder {
        /// Position in the result's node sequence.
        position: usize,
        /// Dense identifier required at that position.
        expected: u32,
        /// Dense identifier actually returned.
        actual: u32,
    },
    /// A returned effective resource limit disagreed with the public contract.
    #[error(
        "libcpg simple-cycle analysis returned effective {limit}={actual}; expected {expected}"
    )]
    EffectiveLimitMismatch {
        /// Limit whose value disagreed.
        limit: &'static str,
        /// Effective value required by the requested options and hard ceiling.
        expected: usize,
        /// Effective value returned by libcpg.
        actual: usize,
    },
    /// The retained collection itself exceeds its reported count limit.
    #[error(
        "libcpg simple-cycle analysis retained {returned} cycles despite max_cycles={max_cycles}"
    )]
    TooManyCycles {
        /// Number of retained cycles.
        returned: usize,
        /// Effective count limit.
        max_cycles: usize,
    },
    /// A cycle contains a stable identifier outside the dense adapter domain.
    #[error(
        "libcpg simple-cycle analysis returned unknown dense node {node} in {role} cycle {cycle}"
    )]
    UnknownNode {
        /// Whether the cycle was retained or the first dropped witness.
        role: &'static str,
        /// Zero-based cycle ordinal within its role.
        cycle: usize,
        /// Unknown dense identifier.
        node: u32,
    },
    /// A returned cycle contains no vertices.
    #[error("libcpg simple-cycle analysis returned an empty {role} cycle at position {cycle}")]
    EmptyCycle {
        /// Whether the cycle was retained or the first dropped witness.
        role: &'static str,
        /// Zero-based cycle ordinal within its role.
        cycle: usize,
    },
    /// A returned cycle exceeds the effective length limit.
    #[error(
        "libcpg simple-cycle analysis returned {role} cycle {cycle} with length {length}, exceeding max_length={max_length}"
    )]
    CycleTooLong {
        /// Whether the cycle was retained or the first dropped witness.
        role: &'static str,
        /// Zero-based cycle ordinal within its role.
        cycle: usize,
        /// Returned cycle length.
        length: usize,
        /// Effective length limit.
        max_length: usize,
    },
    /// A returned simple cycle repeats a vertex.
    #[error("libcpg simple-cycle analysis repeated dense node {node} in {role} cycle {cycle}")]
    DuplicateCycleNode {
        /// Whether the cycle was retained or the first dropped witness.
        role: &'static str,
        /// Zero-based cycle ordinal within its role.
        cycle: usize,
        /// Repeated dense identifier.
        node: u32,
    },
    /// A cycle does not begin with its smallest dense identifier.
    #[error(
        "libcpg simple-cycle analysis returned non-canonical {role} cycle {cycle}: first={first}, minimum={minimum}"
    )]
    NonCanonicalRotation {
        /// Whether the cycle was retained or the first dropped witness.
        role: &'static str,
        /// Zero-based cycle ordinal within its role.
        cycle: usize,
        /// First dense identifier in the returned representation.
        first: u32,
        /// Smallest dense identifier in the cycle.
        minimum: u32,
    },
    /// Two consecutive cycle vertices lack the required directed edge.
    #[error(
        "libcpg simple-cycle analysis returned {role} cycle {cycle} with absent edge {edge_source}->{edge_target}"
    )]
    MissingEdge {
        /// Whether the cycle was retained or the first dropped witness.
        role: &'static str,
        /// Zero-based cycle ordinal within its role.
        cycle: usize,
        /// Dense source identifier.
        edge_source: u32,
        /// Dense target identifier.
        edge_target: u32,
    },
    /// The retained collection contains the same canonical cycle twice.
    #[error("libcpg simple-cycle analysis returned duplicate retained cycle at position {cycle}")]
    DuplicateCycle {
        /// Position of the repeated cycle.
        cycle: usize,
    },
    /// Retained cycles are not in the promised canonical total order.
    #[error("libcpg simple-cycle analysis returned retained cycle {cycle} out of canonical order")]
    NonCanonicalCycleOrder {
        /// Position of the out-of-order cycle.
        cycle: usize,
    },
    /// Count-cap flags, omitted count, witness, and retained prefix disagree.
    #[error("libcpg simple-cycle analysis returned an invalid truncation envelope: {reason}")]
    InvalidTruncationEnvelope {
        /// Stable diagnostic for the violated envelope invariant.
        reason: &'static str,
    },
}

/// Complete libcpg motif census over pgmcp's directed projection.
///
/// Triad indices use [`TRIAD_NAMES`]. Four-node index zero is the complete
/// bidirected clique count; index one is the directed out-star count.
pub type ProjectedMotifCensus = LibcpgMotifCensus;

/// Failure at the checked petgraph-to-libcpg motif-census boundary.
#[derive(Debug, Error)]
pub enum MotifCensusError {
    /// Libcpg rejected the projection or an effective vertex budget.
    #[error("libcpg motif census failed: {source}")]
    Analysis {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// The returned triads do not classify every projected vertex triple.
    #[error("libcpg motif census returned {actual} triads for {nodes} nodes; expected {expected}")]
    InvalidTriadTotal {
        /// Number of projected nodes.
        nodes: usize,
        /// Binomial coefficient choosing three projected nodes.
        expected: u64,
        /// Sum of the sixteen returned class counts.
        actual: u64,
    },
    /// More complete bidirected cliques were returned than vertex quadruples.
    #[error(
        "libcpg motif census returned {actual} four-cliques for {nodes} nodes; maximum is {maximum}"
    )]
    InvalidCliqueCount {
        /// Number of projected nodes.
        nodes: usize,
        /// Number of returned complete bidirected cliques.
        actual: u64,
        /// Number of projected vertex quadruples.
        maximum: u64,
    },
    /// More out-star embeddings were returned than possible centered quadruples.
    #[error(
        "libcpg motif census returned {actual} out-stars for {nodes} nodes; maximum is {maximum}"
    )]
    InvalidOutStarCount {
        /// Number of projected nodes.
        nodes: usize,
        /// Number of returned out-star embeddings.
        actual: u64,
        /// Projected vertex quadruples, each admitting at most one center.
        maximum: u64,
    },
}

/// Libcpg node-centrality scores remapped to pgmcp's petgraph indices.
///
/// Scores are aligned with ascending [`NodeIndex`] values so callers can
/// preserve graph identity while applying their own presentation ranking.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedNodeCentrality {
    /// Petgraph nodes paired with their finite centrality scores.
    pub scores: Vec<(NodeIndex, f64)>,
    /// Number of fixed-point iterations completed.
    pub iterations: usize,
    /// Whether the configured componentwise tolerance was reached.
    pub converged: bool,
}

/// Failure at a petgraph-to-libcpg node-centrality boundary.
#[derive(Debug, Error)]
pub enum NodeCentralityError {
    /// A petgraph seed does not belong to the projected graph.
    #[error("{analysis} seed node {node} does not belong to the graph")]
    SeedOutsideGraph {
        /// Analysis that rejected the seed.
        analysis: &'static str,
        /// Petgraph index of the missing seed.
        node: usize,
    },
    /// Libcpg rejected the projection or seed weights.
    #[error("libcpg {analysis} analysis failed: {source}")]
    Analysis {
        /// Analysis that failed.
        analysis: &'static str,
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg returned a different measure than the adapter requested.
    #[error(
        "libcpg {analysis} analysis returned unexpected kind {actual:?}; expected {expected:?}"
    )]
    UnexpectedKind {
        /// Analysis whose output kind was checked.
        analysis: &'static str,
        /// Requested centrality kind.
        expected: CentralityKind,
        /// Returned centrality kind.
        actual: CentralityKind,
    },
    /// Libcpg returned vectors that do not cover the projection exactly.
    #[error(
        "libcpg {analysis} analysis returned misaligned vectors: projected={projected}, nodes={nodes}, scores={scores}"
    )]
    Misaligned {
        /// Analysis whose output was checked.
        analysis: &'static str,
        /// Number of projected petgraph nodes.
        projected: usize,
        /// Number of stable identifiers returned by libcpg.
        nodes: usize,
        /// Number of centrality scores returned by libcpg.
        scores: usize,
    },
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg {analysis} analysis returned unknown dense node {node}")]
    UnknownNode {
        /// Analysis whose output was checked.
        analysis: &'static str,
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned the same stable identifier more than once.
    #[error("libcpg {analysis} analysis returned duplicate dense node {node}")]
    DuplicateNode {
        /// Analysis whose output was checked.
        analysis: &'static str,
        /// Repeated dense identifier.
        node: u32,
    },
    /// Libcpg returned a score that cannot be ranked or serialized reliably.
    #[error("libcpg {analysis} analysis returned non-finite score {score} for dense node {node}")]
    NonFiniteScore {
        /// Analysis whose output was checked.
        analysis: &'static str,
        /// Dense identifier aligned with the invalid score.
        node: u32,
        /// Non-finite score.
        score: f64,
    },
}

/// One checked attack-simulation observation remapped to a petgraph node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectedAttackStep {
    /// One-based removal number.
    pub step: u32,
    /// Petgraph node removed at this step.
    pub removed: NodeIndex,
    /// Size of the largest remaining connected component.
    pub largest_component: usize,
    /// Number of vertices still present.
    pub remaining_nodes: usize,
}

/// Checked libcpg attack simulation in pgmcp node identity.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedAttackResult {
    /// Removal observations in the caller-supplied order.
    pub trace: Vec<ProjectedAttackStep>,
    /// Normalized trapezoidal robustness area.
    pub auc: f64,
    /// Whether `max_steps` intentionally left an order suffix unprocessed.
    pub truncated: bool,
}

/// Checked libcpg global minimum cut in pgmcp node identity.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedGlobalMinCut {
    /// Total crossing weight.
    pub weight: f64,
    /// Canonical smaller-or-lexicographically-first side of the cut.
    pub partition: Vec<NodeIndex>,
}

/// Failure at a checked non-centrality petgraph-to-libcpg boundary.
#[derive(Debug, Error)]
pub enum ProjectedGraphAnalysisError {
    /// Libcpg rejected the projection, options, or work budget.
    #[error("libcpg {analysis} analysis failed: {source}")]
    Analysis {
        /// Analysis that failed.
        analysis: &'static str,
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// A caller-supplied petgraph node was absent from the projection.
    #[error("{analysis} input node {node} does not belong to the graph")]
    NodeOutsideGraph {
        /// Analysis that rejected the node.
        analysis: &'static str,
        /// Missing petgraph index.
        node: usize,
    },
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg {analysis} analysis returned unknown dense node {node}")]
    UnknownNode {
        /// Analysis whose result was checked.
        analysis: &'static str,
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg repeated a stable identifier where uniqueness is required.
    #[error("libcpg {analysis} analysis returned duplicate dense node {node}")]
    DuplicateNode {
        /// Analysis whose result was checked.
        analysis: &'static str,
        /// Repeated dense identifier.
        node: u32,
    },
    /// A numeric result cannot be ranked or serialized reliably.
    #[error("libcpg {analysis} analysis returned non-finite {field} {value}")]
    NonFinite {
        /// Analysis whose result was checked.
        analysis: &'static str,
        /// Invalid numeric field.
        field: &'static str,
        /// Non-finite value.
        value: f64,
    },
    /// A libcpg result envelope violated an adapter invariant.
    #[error("libcpg {analysis} analysis returned an invalid result: {reason}")]
    InvalidResult {
        /// Analysis whose result was checked.
        analysis: &'static str,
        /// Stable invariant description.
        reason: &'static str,
    },
}

/// General hierarchy metrics remapped from libcpg's dense identifier domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectedHierarchyMetrics {
    /// Longest root-to-node path after cyclic components are condensed.
    pub depth: u32,
    /// Number of distinct direct children.
    pub direct_children: u32,
}

/// Robert C. Martin package metrics remapped to pgmcp module names.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedMartinMetrics {
    /// Caller-defined module bucket.
    pub module: String,
    /// Distinct external nodes depending on this module.
    pub afferent_coupling: usize,
    /// Distinct external nodes this module depends on.
    pub efferent_coupling: usize,
    /// `Ce / (Ca + Ce)`, with isolated modules defined as zero.
    pub instability: f64,
}

/// SCC-condensation layering remapped to pgmcp node identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedLayeringReport {
    /// SCC members in libcpg's canonical component order.
    pub components: Vec<Vec<NodeIndex>>,
    /// Petgraph node to canonical SCC component identifier.
    pub component_by_node: BTreeMap<NodeIndex, usize>,
    /// Bottom-first layers of SCC component identifiers.
    pub layers: Vec<Vec<usize>>,
    /// Bottom-first layer index aligned with `components`.
    pub layer_of: Vec<u32>,
    /// Canonical cyclic, skip-layer, and upward component witnesses.
    pub violations: Vec<libcpg::LayeringViolation>,
}

/// Libcpg edge-betweenness scores remapped to pgmcp's petgraph indices.
///
/// Each edge is undirected and stored in ascending [`NodeIndex`] order. The
/// vector itself is sorted by that canonical edge key, while callers may rank
/// a copy by score for presentation.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedEdgeCentrality {
    /// Canonical petgraph edge keys paired with their Brandes scores.
    pub scores: Vec<((NodeIndex, NodeIndex), f64)>,
    /// Number of all-source shortest-path traversals completed.
    pub iterations: usize,
    /// Whether the bounded traversal completed.
    pub converged: bool,
}

/// Failure at the petgraph-to-libcpg edge-betweenness boundary.
#[derive(Debug, Error)]
pub enum EdgeBetweennessError {
    /// Libcpg rejected the projection or its modeled-work budget.
    #[error("libcpg edge-betweenness analysis failed: {source}")]
    Analysis {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg returned edge and score vectors of different lengths.
    #[error(
        "libcpg edge-betweenness analysis returned misaligned vectors: edges={edges}, scores={scores}"
    )]
    Misaligned {
        /// Number of canonical edges returned by libcpg.
        edges: usize,
        /// Number of scores returned by libcpg.
        scores: usize,
    },
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg edge-betweenness analysis returned unknown dense {role} node {node}")]
    UnknownNode {
        /// Endpoint role in the malformed edge.
        role: &'static str,
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned a self-loop even though self-loops are analytically inert.
    #[error("libcpg edge-betweenness analysis returned self-loop at dense node {node}")]
    SelfLoop {
        /// Dense self-loop endpoint.
        node: u32,
    },
    /// Libcpg returned the same undirected edge more than once.
    #[error("libcpg edge-betweenness analysis returned duplicate dense edge ({left}, {right})")]
    DuplicateEdge {
        /// First dense endpoint as returned by libcpg.
        left: u32,
        /// Second dense endpoint as returned by libcpg.
        right: u32,
    },
    /// Libcpg returned a score that cannot be ranked or serialized reliably.
    #[error(
        "libcpg edge-betweenness analysis returned non-finite score {score} for dense edge ({left}, {right})"
    )]
    NonFiniteScore {
        /// First dense endpoint as returned by libcpg.
        left: u32,
        /// Second dense endpoint as returned by libcpg.
        right: u32,
        /// Non-finite score.
        score: f64,
    },
}

/// Libcpg spectral result remapped to pgmcp's petgraph indices.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedSpectral {
    /// Second-smallest eigenvalue of the combinatorial Laplacian.
    pub algebraic_connectivity: f64,
    /// Canonical Fiedler components paired with their petgraph nodes.
    pub fiedler: Vec<(NodeIndex, f64)>,
    /// Whether libcpg met the requested eigenpair tolerance.
    pub converged: bool,
}

/// Failure at the petgraph-to-libcpg spectral-analysis boundary.
#[derive(Debug, Error)]
pub enum SpectralAnalysisError {
    /// Libcpg rejected the projection or iteration options.
    #[error("libcpg spectral analysis failed: {source}")]
    Analysis {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg returned vectors that do not cover the projected graph exactly.
    #[error(
        "libcpg spectral analysis returned misaligned vectors: projected={projected}, nodes={nodes}, fiedler={fiedler}, partition={partition}"
    )]
    Misaligned {
        /// Number of projected petgraph nodes.
        projected: usize,
        /// Number of stable identifiers returned by libcpg.
        nodes: usize,
        /// Number of Fiedler components returned by libcpg.
        fiedler: usize,
        /// Number of partition entries returned by libcpg.
        partition: usize,
    },
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg spectral analysis returned unknown dense node {node}")]
    UnknownNode {
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned the same stable identifier more than once.
    #[error("libcpg spectral analysis returned duplicate dense node {node}")]
    DuplicateNode {
        /// Repeated dense identifier.
        node: u32,
    },
    /// Libcpg returned a partition entry that disagrees with its Fiedler sign.
    #[error(
        "libcpg spectral analysis returned inconsistent partition for dense node {node}: component={component}, partition={partition}"
    )]
    InconsistentPartition {
        /// Dense identifier whose aligned values disagree.
        node: u32,
        /// Returned Fiedler component.
        component: f64,
        /// Returned sign-partition entry.
        partition: bool,
    },
}

/// Failure while remapping libcpg structural-clone classes to petgraph nodes.
#[derive(Debug, Error)]
pub enum StructuralCloneError {
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg structural-clone analysis returned unknown dense node {node}")]
    UnknownNode {
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned one node in more than one class position.
    #[error("libcpg structural-clone analysis returned duplicate dense node {node}")]
    DuplicateNode {
        /// Repeated dense identifier.
        node: u32,
    },
}

/// Failure at the petgraph-to-libcpg dominator-tree boundary.
#[derive(Debug, Error)]
pub enum DominatorTreeError {
    /// The requested petgraph root does not belong to the projected graph.
    #[error("dominator root {root} does not belong to the graph")]
    RootOutsideGraph {
        /// Petgraph index of the missing root.
        root: usize,
    },
    /// Libcpg rejected the projection or failed to converge within its bound.
    #[error("libcpg dominator analysis failed: {source}")]
    Analysis {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg dominator analysis returned unknown dense {role} node {node}")]
    UnknownNode {
        /// Role of the invalid identifier in the immediate-dominator relation.
        role: &'static str,
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned the root or another child more than once.
    #[error("libcpg dominator analysis returned duplicate dense child node {node}")]
    DuplicateNode {
        /// Repeated dense child identifier.
        node: u32,
    },
}

/// Distance measure computed by libcpg over pgmcp's graph projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistanceCentrality {
    /// Mean reciprocal shortest-path distance.
    Harmonic,
    /// Wasserman–Faust normalized inverse mean distance.
    Closeness,
}

impl DistanceCentrality {
    fn name(self) -> &'static str {
        match self {
            Self::Harmonic => "harmonic",
            Self::Closeness => "closeness",
        }
    }
}

/// Failure at the petgraph-to-libcpg distance-centrality boundary.
#[derive(Debug, Error)]
pub enum DistanceCentralityError {
    /// Libcpg rejected the projection or requested work budget.
    #[error("libcpg {analysis} analysis failed: {source}")]
    Analysis {
        /// Analysis name used in diagnostics.
        analysis: &'static str,
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// Libcpg returned vectors that do not cover the projected graph exactly.
    #[error(
        "libcpg {analysis} returned misaligned centrality vectors: projected={projected}, nodes={nodes}, scores={scores}"
    )]
    Misaligned {
        /// Analysis name used in diagnostics.
        analysis: &'static str,
        /// Number of projected petgraph nodes.
        projected: usize,
        /// Number of stable identifiers returned by libcpg.
        nodes: usize,
        /// Number of scores returned by libcpg.
        scores: usize,
    },
    /// Libcpg returned a stable identifier outside the dense adapter domain.
    #[error("libcpg {analysis} returned unknown dense node {node}")]
    UnknownNode {
        /// Analysis name used in diagnostics.
        analysis: &'static str,
        /// Unknown dense identifier.
        node: u32,
    },
    /// Libcpg returned the same dense identifier more than once.
    #[error("libcpg {analysis} returned duplicate dense node {node}")]
    DuplicateNode {
        /// Analysis name used in diagnostics.
        analysis: &'static str,
        /// Repeated dense identifier.
        node: u32,
    },
}

/// Projects a petgraph directed graph into libcpg's deterministic CSR kernel.
///
/// Nodes are enumerated in [`petgraph::graph::Graph::node_indices`] order and
/// assigned the dense identifiers `0..node_count`. Position `d` in the returned
/// vector is therefore the original petgraph node for dense identifier `d`.
/// Edges are translated through that map, and `weight` supplies the numeric
/// weight stored in the projection. Parallel edges are combined according to
/// [`GraphProjection::from_edges`].
///
/// The conversion does not mutate `graph` or retain references to it.
/// Repeating it with the same graph and weight function returns equal values.
///
/// # Panics
///
/// Panics only when the node count exceeds libcpg's documented `u32` dense-ID
/// domain.
pub fn to_projection<N, E>(
    graph: &DiGraph<N, E>,
    weight: impl Fn(&E) -> f64,
) -> (GraphProjection, Vec<NodeIndex>) {
    let back_map: Vec<_> = graph.node_indices().collect();
    let mut dense_by_node = BTreeMap::new();
    for (dense, node) in back_map.iter().copied().enumerate() {
        let dense =
            u32::try_from(dense).expect("petgraph node count exceeds libcpg's u32 dense-ID domain");
        dense_by_node.insert(node, NodeId::new(dense));
    }
    let nodes = (0..back_map.len()).map(|dense| {
        NodeId::new(
            u32::try_from(dense).expect("petgraph node count exceeds libcpg's u32 dense-ID domain"),
        )
    });
    let edges = graph.edge_references().map(|edge| {
        let source = dense_by_node
            .get(&edge.source())
            .copied()
            .expect("every petgraph edge source belongs to the graph");
        let target = dense_by_node
            .get(&edge.target())
            .copied()
            .expect("every petgraph edge target belongs to the graph");
        (source, target, weight(edge.weight()))
    });

    let projection = GraphProjection::from_edges(ProjectionKind::External, nodes, edges);
    (projection, back_map)
}

/// Computes stack-safe hierarchy depth and direct-child counts for arbitrary
/// ordered identities through libcpg's SCC-condensation engine.
///
/// Duplicate nodes and relations are canonicalized by libcpg. Relations with
/// an endpoint outside `nodes` are inert. The returned map covers every
/// distinct input node exactly once.
pub fn hierarchy_metrics<K>(
    nodes: &[K],
    child_to_parent: &[(K, K)],
) -> Result<BTreeMap<K, ProjectedHierarchyMetrics>, ProjectedGraphAnalysisError>
where
    K: Copy + Ord,
{
    const ANALYSIS: &str = "hierarchy_metrics";
    let ordered_nodes = nodes.iter().copied().collect::<BTreeSet<_>>();
    let dense_by_node: BTreeMap<_, _> = ordered_nodes
        .iter()
        .copied()
        .enumerate()
        .map(|(dense, node)| {
            (
                node,
                NodeId::new(
                    u32::try_from(dense)
                        .expect("hierarchy node count exceeds libcpg's u32 dense-ID domain"),
                ),
            )
        })
        .collect();
    let dense_nodes = dense_by_node.values().copied().collect::<Vec<_>>();
    let dense_relations = child_to_parent
        .iter()
        .filter_map(|(child, parent)| {
            Some((
                dense_by_node.get(child).copied()?,
                dense_by_node.get(parent).copied()?,
            ))
        })
        .collect::<Vec<_>>();
    let metrics = libcpg::hierarchy_metrics(&dense_nodes, &dense_relations);
    if metrics.len() != ordered_nodes.len() {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "result does not cover the canonical hierarchy domain",
        });
    }

    let mut output = BTreeMap::new();
    for (expected_dense, (node, metrics)) in ordered_nodes.into_iter().zip(metrics).enumerate() {
        let expected_dense = u32::try_from(expected_dense)
            .expect("hierarchy node count fits libcpg's u32 dense-ID domain");
        if metrics.node.as_u32() != expected_dense {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "result nodes are not in canonical dense order",
            });
        }
        output.insert(
            node,
            ProjectedHierarchyMetrics {
                depth: metrics.depth,
                direct_children: metrics.direct_children,
            },
        );
    }
    Ok(output)
}

/// Computes Martin coupling and instability for caller-defined graph buckets.
///
/// Each petgraph node is assigned exactly once through `module_of`. Libcpg then
/// counts distinct cross-module source and target nodes over the deterministic
/// projection. Abstractness is deliberately left to pgmcp's persisted semantic
/// evidence; this boundary owns only the structural Martin kernel.
pub fn martin_metrics<N, E>(
    graph: &DiGraph<N, E>,
    module_of: impl Fn(NodeIndex, &N) -> String,
) -> Result<Vec<ProjectedMartinMetrics>, ProjectedGraphAnalysisError> {
    const ANALYSIS: &str = "martin_metrics";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let mut expected_modules = BTreeSet::new();
    let assignments = back_map
        .iter()
        .copied()
        .enumerate()
        .map(|(dense, node)| {
            let module = module_of(
                node,
                graph
                    .node_weight(node)
                    .expect("every projected petgraph node retains its payload"),
            );
            expected_modules.insert(module.clone());
            (
                NodeId::new(
                    u32::try_from(dense)
                        .expect("petgraph node count fits libcpg's dense-ID domain"),
                ),
                module,
            )
        })
        .collect::<Vec<_>>();
    let assignment = libcpg::ModuleAssignment::from_pairs(assignments);
    let cpg = libcpg::CodePropertyGraph::default();
    let metrics = libcpg::martin_metrics(&cpg, &assignment, &projection);
    if metrics.len() != expected_modules.len() {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "result does not cover every distinct module bucket",
        });
    }

    let mut previous = None;
    let mut output = Vec::with_capacity(metrics.len());
    for metric in metrics {
        let module = metric.module.to_string();
        if !expected_modules.contains(&module)
            || previous.as_ref().is_some_and(|prior| prior >= &module)
        {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "result modules are unknown, duplicated, or non-canonical",
            });
        }
        if !metric.instability.is_finite() || !(0.0..=1.0).contains(&metric.instability) {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "instability is non-finite or outside [0, 1]",
            });
        }
        previous = Some(module.clone());
        output.push(ProjectedMartinMetrics {
            module,
            afferent_coupling: metric.ca as usize,
            efferent_coupling: metric.ce as usize,
            instability: metric.instability,
        });
    }
    Ok(output)
}

/// Infers bottom-first architectural layers from libcpg's SCC condensation.
///
/// SCC discovery, condensation metrics, longest-path layering, and cyclic
/// witness construction all use libcpg's deterministic stack-safe kernels.
/// Incomplete or capped results fail closed rather than exposing a partial
/// architecture.
pub fn infer_layering<N, E>(
    graph: &DiGraph<N, E>,
) -> Result<ProjectedLayeringReport, ProjectedGraphAnalysisError> {
    const ANALYSIS: &str = "infer_layering";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let decomposition = libcpg::projection_sccs(&projection);
    let metrics =
        libcpg::condensation_metrics(&decomposition, &libcpg::CondensationOptions::default());
    let report = libcpg::infer_layering(&decomposition, &metrics);
    if !report.complete || report.capped {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "SCC condensation or layering was incomplete or capped",
        });
    }
    if report.layer_of.len() != decomposition.components.len()
        || report.layers.iter().flatten().count() != decomposition.components.len()
    {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "layer vectors do not cover the SCC component domain",
        });
    }

    let mut component_by_node = BTreeMap::new();
    let mut components = Vec::with_capacity(decomposition.components.len());
    for component in &decomposition.components {
        if component.id != components.len() || component.nodes.is_empty() {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "SCC components are empty or outside canonical order",
            });
        }
        let mut members = Vec::with_capacity(component.nodes.len());
        for node in &component.nodes {
            let dense = node.as_u32();
            let mapped = back_map.get(dense as usize).copied().ok_or(
                ProjectedGraphAnalysisError::UnknownNode {
                    analysis: ANALYSIS,
                    node: dense,
                },
            )?;
            if component_by_node.insert(mapped, component.id).is_some() {
                return Err(ProjectedGraphAnalysisError::DuplicateNode {
                    analysis: ANALYSIS,
                    node: dense,
                });
            }
            members.push(mapped);
        }
        components.push(members);
    }
    if component_by_node.len() != back_map.len() {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "SCC components do not cover every projected node",
        });
    }

    Ok(ProjectedLayeringReport {
        components,
        component_by_node,
        layers: report.layers,
        layer_of: report.layer_of,
        violations: report.violations,
    })
}

/// Computes deterministic multi-level Louvain communities with libcpg.
///
/// Louvain maximizes generalized modularity over a weighted undirected view of
/// `graph`. Reciprocal and parallel directed edge weights are summed, zero
/// weights are inert, and negative or non-finite weights are rejected. Libcpg
/// bounds local-moving passes and aggregation levels; this convenience entry
/// point uses those documented hard-capped defaults with the supplied
/// `resolution`.
///
/// The implementation is stack-safe with respect to graph depth: projection,
/// local moving, aggregation, canonicalization, and remapping all use
/// heap-allocated vectors, maps, or explicit iteration rather than recursive
/// graph traversal.
pub fn louvain_communities<N, E: EdgeCost>(
    graph: &DiGraph<N, E>,
    resolution: f64,
) -> Result<ProjectedCommunityAssignment, CommunityDetectionError> {
    louvain_communities_with_options(
        graph,
        LouvainOptions {
            resolution,
            ..LouvainOptions::default()
        },
    )
}

/// Computes deterministic multi-level Louvain with explicit bounded options.
///
/// Values above libcpg's public pass and level ceilings are clamped by libcpg;
/// zero passes or levels request the canonical singleton partition. The
/// returned assignment is checked before it crosses into pgmcp: analysis kind,
/// resolution, node alignment, dense-node uniqueness and order, canonical
/// contiguous community identifiers, community count, and modularity
/// finiteness must all agree.
pub fn louvain_communities_with_options<N, E: EdgeCost>(
    graph: &DiGraph<N, E>,
    options: LouvainOptions,
) -> Result<ProjectedCommunityAssignment, CommunityDetectionError> {
    let (projection, back_map) = to_projection(graph, EdgeCost::cost);
    let assignment = libcpg::louvain(&projection, options)
        .map_err(|source| CommunityDetectionError::Analysis { source })?;
    remap_community_assignment(
        &assignment,
        options.resolution,
        ExpectedCommunityKind::Louvain,
        &back_map,
    )
}

#[derive(Debug, Clone, Copy)]
enum ExpectedCommunityKind {
    Louvain,
    ConnectedRefinement,
}

fn remap_community_assignment(
    assignment: &LibcpgCommunityAssignment,
    requested_resolution: f64,
    expected_kind: ExpectedCommunityKind,
    back_map: &[NodeIndex],
) -> Result<ProjectedCommunityAssignment, CommunityDetectionError> {
    let actual_resolution = match (expected_kind, assignment.kind) {
        (ExpectedCommunityKind::Louvain, CommunityKind::Louvain { resolution })
        | (
            ExpectedCommunityKind::ConnectedRefinement,
            CommunityKind::ConnectedRefinement { resolution },
        ) => resolution,
        (_, actual) => return Err(CommunityDetectionError::UnexpectedKind { actual }),
    };
    if actual_resolution.to_bits() != requested_resolution.to_bits() {
        return Err(CommunityDetectionError::ResolutionMismatch {
            requested: requested_resolution,
            actual: actual_resolution,
        });
    }
    if assignment.nodes.len() != assignment.community.len()
        || assignment.nodes.len() != back_map.len()
    {
        return Err(CommunityDetectionError::Misaligned {
            projected: back_map.len(),
            nodes: assignment.nodes.len(),
            communities: assignment.community.len(),
        });
    }
    if !assignment.modularity.is_finite() {
        return Err(CommunityDetectionError::NonFiniteModularity {
            modularity: assignment.modularity,
        });
    }

    let mut seen_nodes = HashSet::with_capacity(back_map.len());
    let mut seen_communities = BTreeSet::new();
    let mut communities = BTreeMap::new();
    for (position, (&node, &community)) in assignment
        .nodes
        .iter()
        .zip(&assignment.community)
        .enumerate()
    {
        let mapped = back_map.get(node.as_u32() as usize).copied().ok_or(
            CommunityDetectionError::UnknownNode {
                node: node.as_u32(),
            },
        )?;
        if !seen_nodes.insert(mapped) {
            return Err(CommunityDetectionError::DuplicateNode {
                node: node.as_u32(),
            });
        }
        let expected_node =
            u32::try_from(position).expect("petgraph node count fits libcpg's dense-ID domain");
        if node.as_u32() != expected_node {
            return Err(CommunityDetectionError::NonCanonicalNodeOrder {
                position,
                expected: expected_node,
                actual: node.as_u32(),
            });
        }
        let community_index = community as usize;
        if community_index >= assignment.num_communities {
            return Err(CommunityDetectionError::InvalidCommunity {
                node: node.as_u32(),
                community,
                num_communities: assignment.num_communities,
            });
        }
        if !seen_communities.contains(&community) {
            let expected = seen_communities.len();
            if community_index != expected {
                return Err(CommunityDetectionError::NonCanonicalCommunity {
                    node: node.as_u32(),
                    expected,
                    actual: community,
                });
            }
            seen_communities.insert(community);
        }
        communities.insert(mapped, community_index);
    }
    if seen_communities.len() != assignment.num_communities {
        return Err(CommunityDetectionError::InconsistentCommunityCount {
            reported: assignment.num_communities,
            distinct: seen_communities.len(),
        });
    }

    Ok(ProjectedCommunityAssignment {
        communities,
        num_communities: assignment.num_communities,
        modularity: assignment.modularity,
    })
}

/// Splits every Louvain community into connected induced components with
/// libcpg's deterministic refinement kernel.
///
/// The supplied assignment must cover the graph exactly and use canonical
/// contiguous identifiers. Libcpg validates that contract, performs iterative
/// breadth-first refinement, and recomputes modularity at `resolution`; this
/// adapter then rechecks and remaps the complete result.
pub fn refine_communities_connected<N, E: EdgeCost>(
    graph: &DiGraph<N, E>,
    assignment: &ProjectedCommunityAssignment,
    resolution: f64,
) -> Result<ProjectedCommunityAssignment, CommunityDetectionError> {
    let (projection, back_map) = to_projection(graph, EdgeCost::cost);
    if assignment.communities.len() != back_map.len() {
        return Err(CommunityDetectionError::Misaligned {
            projected: back_map.len(),
            nodes: back_map.len(),
            communities: assignment.communities.len(),
        });
    }
    let communities = back_map
        .iter()
        .map(|node| {
            assignment
                .communities
                .get(node)
                .copied()
                .and_then(|community| u32::try_from(community).ok())
                .ok_or(CommunityDetectionError::Misaligned {
                    projected: back_map.len(),
                    nodes: back_map.len(),
                    communities: assignment.communities.len(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let input = LibcpgCommunityAssignment {
        kind: CommunityKind::Louvain { resolution },
        nodes: projection.nodes.clone(),
        community: communities,
        num_communities: assignment.num_communities,
        modularity: assignment.modularity,
    };
    let refined = libcpg::try_refine_connected(&projection, &input)
        .map_err(|source| CommunityDetectionError::Analysis { source })?;
    remap_community_assignment(
        &refined,
        resolution,
        ExpectedCommunityKind::ConnectedRefinement,
        &back_map,
    )
}

/// Computes deterministic canonical edge trussness with libcpg.
///
/// Direction is forgotten, reciprocal and parallel edges are deduplicated,
/// and self-loops are ignored. Libcpg rejects more than its documented
/// 200,000 simple-edge ceiling before triangle work. The kernel discovers
/// triangles from bounded adjacency storage and peels iteratively, so graph
/// depth and triangle count do not consume the native call stack.
pub fn k_truss_decomposition<N, E>(
    graph: &DiGraph<N, E>,
) -> Result<ProjectedKTrussDecomposition, KTrussDecompositionError> {
    let mut expected_edges = BTreeSet::new();
    for edge in graph.edge_references() {
        let (source, target) = canonical_node_pair(edge.source(), edge.target());
        if source != target
            && expected_edges.insert((source, target))
            && expected_edges.len() > libcpg::MAX_K_TRUSS_EDGES
        {
            return Err(KTrussDecompositionError::Analysis {
                source: AnalysisError::BudgetExceeded {
                    analysis: "k_truss_decomposition",
                    unit: "undirected edges",
                    needed: expected_edges.len() as u64,
                    cap: libcpg::MAX_K_TRUSS_EDGES as u64,
                },
            });
        }
    }
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let decomposition = libcpg::k_truss_decomposition(&projection)
        .map_err(|source| KTrussDecompositionError::Analysis { source })?;
    remap_k_truss_decomposition(&decomposition, &back_map, &expected_edges)
}

fn remap_k_truss_decomposition(
    decomposition: &LibcpgKTrussDecomposition,
    back_map: &[NodeIndex],
    expected_edges: &BTreeSet<(NodeIndex, NodeIndex)>,
) -> Result<ProjectedKTrussDecomposition, KTrussDecompositionError> {
    let mut edge_trussness = BTreeMap::new();
    let mut returned_edges = BTreeSet::new();
    let mut previous_dense = None;

    for edge in &decomposition.edges {
        let source_id = edge.source.as_u32();
        let target_id = edge.target.as_u32();
        let source = back_map.get(source_id as usize).copied().ok_or(
            KTrussDecompositionError::UnknownNode {
                role: "source",
                node: source_id,
            },
        )?;
        let target = back_map.get(target_id as usize).copied().ok_or(
            KTrussDecompositionError::UnknownNode {
                role: "target",
                node: target_id,
            },
        )?;
        if source_id == target_id {
            return Err(KTrussDecompositionError::SelfLoop { node: source_id });
        }
        if source_id > target_id {
            return Err(KTrussDecompositionError::NonCanonicalEndpoint {
                edge_source: source_id,
                edge_target: target_id,
            });
        }
        let dense_edge = (source_id, target_id);
        if !returned_edges.insert(dense_edge) {
            return Err(KTrussDecompositionError::DuplicateEdge {
                edge_source: source_id,
                edge_target: target_id,
            });
        }
        if let Some((previous_source, previous_target)) = previous_dense
            && dense_edge < (previous_source, previous_target)
        {
            return Err(KTrussDecompositionError::NonCanonicalEdgeOrder {
                previous_source,
                previous_target,
                edge_source: source_id,
                edge_target: target_id,
            });
        }
        previous_dense = Some(dense_edge);
        if edge.trussness < 2 {
            return Err(KTrussDecompositionError::InvalidTrussness {
                edge_source: source_id,
                edge_target: target_id,
                trussness: edge.trussness,
            });
        }
        let mapped_edge = canonical_node_pair(source, target);
        if !expected_edges.contains(&mapped_edge) {
            return Err(KTrussDecompositionError::UnexpectedEdge {
                source_index: mapped_edge.0.index(),
                target_index: mapped_edge.1.index(),
            });
        }
        edge_trussness.insert(mapped_edge, edge.trussness);
    }

    if edge_trussness.len() != expected_edges.len() {
        return Err(KTrussDecompositionError::EdgeSetMismatch {
            projected: expected_edges.len(),
            returned: edge_trussness.len(),
        });
    }
    let actual_max = edge_trussness.values().copied().max().unwrap_or(0);
    if decomposition.max_truss != actual_max {
        return Err(KTrussDecompositionError::InconsistentMaxTruss {
            reported: decomposition.max_truss,
            actual: actual_max,
        });
    }

    Ok(ProjectedKTrussDecomposition {
        edge_trussness,
        max_truss: decomposition.max_truss,
    })
}

/// Computes libcpg's bounded deterministic global minimum cut and remaps it.
pub fn global_min_cut<N, E>(
    graph: &DiGraph<N, E>,
    weight: impl Fn(&E) -> f64,
) -> Result<Option<ProjectedGlobalMinCut>, ProjectedGraphAnalysisError> {
    const ANALYSIS: &str = "global_min_cut";
    let (projection, back_map) = to_projection(graph, weight);
    let Some(cut) = libcpg::global_min_cut(&projection).map_err(|source| {
        ProjectedGraphAnalysisError::Analysis {
            analysis: ANALYSIS,
            source,
        }
    })?
    else {
        return Ok(None);
    };
    if !cut.weight.is_finite() {
        return Err(ProjectedGraphAnalysisError::NonFinite {
            analysis: ANALYSIS,
            field: "weight",
            value: cut.weight,
        });
    }
    if cut.partition.is_empty() || cut.partition.len() >= back_map.len() {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "cut partition must be a non-empty proper node subset",
        });
    }
    let mut seen = BTreeSet::new();
    let mut previous = None;
    let mut partition = Vec::with_capacity(cut.partition.len());
    for node in cut.partition {
        let dense = node.as_u32();
        if previous.is_some_and(|prior| dense <= prior) {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "cut partition is not in strict canonical order",
            });
        }
        previous = Some(dense);
        let mapped = back_map.get(dense as usize).copied().ok_or(
            ProjectedGraphAnalysisError::UnknownNode {
                analysis: ANALYSIS,
                node: dense,
            },
        )?;
        if !seen.insert(mapped) {
            return Err(ProjectedGraphAnalysisError::DuplicateNode {
                analysis: ANALYSIS,
                node: dense,
            });
        }
        partition.push(mapped);
    }
    Ok(Some(ProjectedGlobalMinCut {
        weight: cut.weight,
        partition,
    }))
}

/// Simulates caller-ordered node removal through libcpg's bounded kernel.
pub fn attack_simulation<N, E>(
    graph: &DiGraph<N, E>,
    order: &[NodeIndex],
    max_steps: usize,
) -> Result<ProjectedAttackResult, ProjectedGraphAnalysisError> {
    const ANALYSIS: &str = "attack_simulation";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let dense_by_node: BTreeMap<_, _> = back_map
        .iter()
        .copied()
        .enumerate()
        .map(|(dense, node)| {
            (
                node,
                NodeId::new(
                    u32::try_from(dense)
                        .expect("petgraph node count fits libcpg's dense-ID domain"),
                ),
            )
        })
        .collect();
    let dense_order = order
        .iter()
        .map(|node| {
            dense_by_node
                .get(node)
                .copied()
                .ok_or(ProjectedGraphAnalysisError::NodeOutsideGraph {
                    analysis: ANALYSIS,
                    node: node.index(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let result =
        libcpg::attack_simulation(&projection, &dense_order, max_steps).map_err(|source| {
            ProjectedGraphAnalysisError::Analysis {
                analysis: ANALYSIS,
                source,
            }
        })?;
    if !result.auc.is_finite() {
        return Err(ProjectedGraphAnalysisError::NonFinite {
            analysis: ANALYSIS,
            field: "normalized AUC",
            value: result.auc,
        });
    }
    if !(0.0..=1.0).contains(&result.auc) {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "normalized AUC is outside the closed unit interval",
        });
    }
    let expected_steps = order.len().min(max_steps);
    if result.trace.len() != expected_steps || result.truncated != (expected_steps < order.len()) {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "trace length or truncation flag disagrees with the requested prefix",
        });
    }
    let mut trace = Vec::with_capacity(result.trace.len());
    for (index, step) in result.trace.into_iter().enumerate() {
        let dense = step.removed.as_u32();
        let removed = back_map.get(dense as usize).copied().ok_or(
            ProjectedGraphAnalysisError::UnknownNode {
                analysis: ANALYSIS,
                node: dense,
            },
        )?;
        if step.step as usize != index + 1
            || removed != order[index]
            || step.remaining_nodes != graph.node_count() - index - 1
            || step.largest_component > step.remaining_nodes
        {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "trace order, counters, or component size is inconsistent",
            });
        }
        trace.push(ProjectedAttackStep {
            step: step.step,
            removed,
            largest_component: step.largest_component,
            remaining_nodes: step.remaining_nodes,
        });
    }
    Ok(ProjectedAttackResult {
        trace,
        auc: result.auc,
        truncated: result.truncated,
    })
}

/// Enumerates deterministic bounded simple directed cycles with libcpg.
///
/// Self-loops are length-one cycles, reciprocal edges form length-two cycles,
/// and opposite orientations remain distinct. Libcpg clamps `max_length` and
/// `max_cycles` to its public hard ceilings. Reaching the count limit records
/// the first omitted canonical cycle instead of silently returning a prefix.
///
/// Projection, strongly connected component discovery, depth-first search,
/// canonicalization, and remapping are iterative. Graph depth therefore does
/// not consume the native call stack.
pub fn simple_cycles<N, E>(
    graph: &DiGraph<N, E>,
    options: &CycleOptions,
) -> Result<ProjectedCycleSet, CycleEnumerationError> {
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let expected_edges: BTreeSet<_> = projection
        .edges()
        .map(|(source, target, _)| (source, target))
        .collect();
    let cycles = libcpg::simple_cycles(&projection, options)
        .map_err(|source| CycleEnumerationError::Analysis { source })?;
    remap_cycle_set(&cycles, options, &back_map, &expected_edges)
}

/// Counts strongly connected components that contain a directed cycle.
///
/// Multi-node components are cyclic by definition; a singleton contributes
/// only when it has a self-loop. Libcpg's iterative Tarjan implementation makes
/// this summary stack-safe on deep dependency graphs.
pub fn cyclic_component_count<N, E>(graph: &DiGraph<N, E>) -> usize {
    let (projection, _) = to_projection(graph, |_| 1.0);
    libcpg::projection_sccs(&projection)
        .cyclic_components()
        .count()
}

/// Remaps libcpg's complete iterative SCC decomposition to petgraph nodes.
pub fn strongly_connected_components<N, E>(
    graph: &DiGraph<N, E>,
) -> Result<Vec<Vec<NodeIndex>>, ProjectedGraphAnalysisError> {
    const ANALYSIS: &str = "strongly_connected_components";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let decomposition = libcpg::projection_sccs(&projection);
    let mut seen = BTreeSet::new();
    let mut components = Vec::with_capacity(decomposition.components.len());
    for component in decomposition.components {
        if component.id != components.len() || component.nodes.is_empty() {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "SCC components are empty or outside canonical order",
            });
        }
        let mut members = Vec::with_capacity(component.nodes.len());
        for node in component.nodes {
            let dense = node.as_u32();
            let mapped = back_map.get(dense as usize).copied().ok_or(
                ProjectedGraphAnalysisError::UnknownNode {
                    analysis: ANALYSIS,
                    node: dense,
                },
            )?;
            if !seen.insert(mapped) {
                return Err(ProjectedGraphAnalysisError::DuplicateNode {
                    analysis: ANALYSIS,
                    node: dense,
                });
            }
            members.push(mapped);
        }
        components.push(members);
    }
    if seen.len() != back_map.len() {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "SCC components do not cover every projected node",
        });
    }
    Ok(components)
}

/// Computes petgraph in/out edge counts at the adapter boundary.
///
/// Unlike libcpg's simple or CSR projections, this compatibility view retains
/// parallel-edge multiplicity because pgmcp's persisted degree contract counts
/// individual dependency observations.
pub fn degrees<N, E>(graph: &DiGraph<N, E>) -> HashMap<NodeIndex, (usize, usize)> {
    graph
        .node_indices()
        .map(|node| {
            (
                node,
                (
                    graph
                        .neighbors_directed(node, petgraph::Direction::Incoming)
                        .count(),
                    graph
                        .neighbors_directed(node, petgraph::Direction::Outgoing)
                        .count(),
                ),
            )
        })
        .collect()
}

/// Computes libcpg k-core numbers and checks complete node alignment.
pub fn k_core_numbers<N, E>(
    graph: &DiGraph<N, E>,
) -> Result<HashMap<NodeIndex, u32>, ProjectedGraphAnalysisError> {
    const ANALYSIS: &str = "k_core_decomposition";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let result = libcpg::k_core_decomposition(&projection).map_err(|source| {
        ProjectedGraphAnalysisError::Analysis {
            analysis: ANALYSIS,
            source,
        }
    })?;
    if result.nodes.len() != back_map.len() || result.coreness.len() != back_map.len() {
        return Err(ProjectedGraphAnalysisError::InvalidResult {
            analysis: ANALYSIS,
            reason: "node and coreness vectors do not cover the projection",
        });
    }
    let mut output = HashMap::with_capacity(back_map.len());
    for (position, (node, coreness)) in result.nodes.into_iter().zip(result.coreness).enumerate() {
        if node.as_u32() as usize != position {
            return Err(ProjectedGraphAnalysisError::InvalidResult {
                analysis: ANALYSIS,
                reason: "result nodes are not in canonical dense order",
            });
        }
        output.insert(back_map[position], coreness);
    }
    Ok(output)
}

/// Computes the complete directed motif census with libcpg.
///
/// Directions are preserved while edge weights, parallel-edge multiplicity,
/// and self-loops are analytically inert. Libcpg checks both effective vertex
/// ceilings before allocating adjacency rows or beginning combinatorial work;
/// success therefore never means a silently partial census. This adapter also
/// checks the triad conservation law and upper bounds for both four-node
/// graphlets before exposing the result to pgmcp.
///
/// Projection, dense-bit adjacency construction, and enumeration are all
/// iterative. Graph depth therefore does not consume the native call stack.
pub fn motif_census<N, E>(
    graph: &DiGraph<N, E>,
    options: &MotifOptions,
) -> Result<ProjectedMotifCensus, MotifCensusError> {
    let (projection, _) = to_projection(graph, |_| 1.0);
    let census = libcpg::motif_census(&projection, options)
        .map_err(|source| MotifCensusError::Analysis { source })?;
    validate_motif_census(&census, graph.node_count())?;
    Ok(census)
}

fn validate_motif_census(
    census: &LibcpgMotifCensus,
    node_count: usize,
) -> Result<(), MotifCensusError> {
    let expected_triads = binomial(node_count, 3);
    let actual_triads = census.triads.iter().sum();
    if actual_triads != expected_triads {
        return Err(MotifCensusError::InvalidTriadTotal {
            nodes: node_count,
            expected: expected_triads,
            actual: actual_triads,
        });
    }

    let quadruples = binomial(node_count, 4);
    if census.graphlets_4[0] > quadruples {
        return Err(MotifCensusError::InvalidCliqueCount {
            nodes: node_count,
            actual: census.graphlets_4[0],
            maximum: quadruples,
        });
    }
    let maximum_out_stars = quadruples;
    if census.graphlets_4[1] > maximum_out_stars {
        return Err(MotifCensusError::InvalidOutStarCount {
            nodes: node_count,
            actual: census.graphlets_4[1],
            maximum: maximum_out_stars,
        });
    }
    Ok(())
}

fn binomial(n: usize, k: usize) -> u64 {
    if n < k {
        return 0;
    }
    let mut value = 1_u64;
    for divisor in 1..=k {
        let factor = n - k + divisor;
        value = value
            .checked_mul(factor as u64)
            .expect("libcpg motif hard ceilings keep binomial coefficients in u64")
            / divisor as u64;
    }
    value
}

fn remap_cycle_set(
    result: &LibcpgCycleSet,
    requested: &CycleOptions,
    back_map: &[NodeIndex],
    expected_edges: &BTreeSet<(u32, u32)>,
) -> Result<ProjectedCycleSet, CycleEnumerationError> {
    if result.nodes.len() != back_map.len() {
        return Err(CycleEnumerationError::MisalignedNodes {
            projected: back_map.len(),
            returned: result.nodes.len(),
        });
    }
    for (position, node) in result.nodes.iter().copied().enumerate() {
        let expected =
            u32::try_from(position).expect("petgraph node count fits libcpg's dense-ID domain");
        if node.as_u32() != expected {
            return Err(CycleEnumerationError::NonCanonicalNodeOrder {
                position,
                expected,
                actual: node.as_u32(),
            });
        }
    }

    let expected_max_length = requested.max_length.min(libcpg::MAX_CYCLE_LENGTH);
    if result.max_length != expected_max_length {
        return Err(CycleEnumerationError::EffectiveLimitMismatch {
            limit: "max_length",
            expected: expected_max_length,
            actual: result.max_length,
        });
    }
    let expected_max_cycles = requested.max_cycles.min(libcpg::MAX_SIMPLE_CYCLES);
    if result.max_cycles != expected_max_cycles {
        return Err(CycleEnumerationError::EffectiveLimitMismatch {
            limit: "max_cycles",
            expected: expected_max_cycles,
            actual: result.max_cycles,
        });
    }
    if result.cycles.len() > result.max_cycles {
        return Err(CycleEnumerationError::TooManyCycles {
            returned: result.cycles.len(),
            max_cycles: result.max_cycles,
        });
    }

    let mut cycles = Vec::with_capacity(result.cycles.len());
    let mut seen = BTreeSet::new();
    let mut previous_dense: Option<Vec<u32>> = None;
    for (cycle_index, cycle) in result.cycles.iter().enumerate() {
        let (mapped, dense) = validate_and_remap_cycle(
            cycle,
            "retained",
            cycle_index,
            result.max_length,
            back_map,
            expected_edges,
        )?;
        if !seen.insert(dense.clone()) {
            return Err(CycleEnumerationError::DuplicateCycle { cycle: cycle_index });
        }
        if let Some(previous) = &previous_dense
            && (previous.len(), previous.as_slice()) >= (dense.len(), dense.as_slice())
        {
            return Err(CycleEnumerationError::NonCanonicalCycleOrder { cycle: cycle_index });
        }
        previous_dense = Some(dense);
        cycles.push(mapped);
    }

    let first_dropped_cycle = match (
        result.truncated,
        result.dropped_cycles,
        result.first_dropped_cycle.as_ref(),
    ) {
        (false, 0, None) => None,
        (true, 1, Some(witness)) => {
            if result.cycles.len() != result.max_cycles {
                return Err(CycleEnumerationError::InvalidTruncationEnvelope {
                    reason: "a truncated result must retain exactly max_cycles cycles",
                });
            }
            let (mapped, dense) = validate_and_remap_cycle(
                witness,
                "first-dropped",
                0,
                result.max_length,
                back_map,
                expected_edges,
            )?;
            if seen.contains(&dense) {
                return Err(CycleEnumerationError::InvalidTruncationEnvelope {
                    reason: "the first dropped witness duplicates a retained cycle",
                });
            }
            if let Some(previous) = &previous_dense
                && (previous.len(), previous.as_slice()) >= (dense.len(), dense.as_slice())
            {
                return Err(CycleEnumerationError::InvalidTruncationEnvelope {
                    reason: "the first dropped witness does not follow the retained prefix",
                });
            }
            Some(mapped)
        }
        _ => {
            return Err(CycleEnumerationError::InvalidTruncationEnvelope {
                reason: "truncated, dropped_cycles, and first_dropped_cycle disagree",
            });
        }
    };

    Ok(ProjectedCycleSet {
        cycles,
        max_length: result.max_length,
        max_cycles: result.max_cycles,
        truncated: result.truncated,
        dropped_cycles: result.dropped_cycles,
        first_dropped_cycle,
    })
}

fn validate_and_remap_cycle(
    cycle: &[NodeId],
    role: &'static str,
    cycle_index: usize,
    max_length: usize,
    back_map: &[NodeIndex],
    expected_edges: &BTreeSet<(u32, u32)>,
) -> Result<(Vec<NodeIndex>, Vec<u32>), CycleEnumerationError> {
    if cycle.is_empty() {
        return Err(CycleEnumerationError::EmptyCycle {
            role,
            cycle: cycle_index,
        });
    }
    if cycle.len() > max_length {
        return Err(CycleEnumerationError::CycleTooLong {
            role,
            cycle: cycle_index,
            length: cycle.len(),
            max_length,
        });
    }

    let dense: Vec<_> = cycle.iter().map(|node| node.as_u32()).collect();
    let mapped = dense
        .iter()
        .copied()
        .map(|node| {
            back_map
                .get(node as usize)
                .copied()
                .ok_or(CycleEnumerationError::UnknownNode {
                    role,
                    cycle: cycle_index,
                    node,
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut unique_nodes = BTreeSet::new();
    for &node in &dense {
        if !unique_nodes.insert(node) {
            return Err(CycleEnumerationError::DuplicateCycleNode {
                role,
                cycle: cycle_index,
                node,
            });
        }
    }
    let minimum = *dense
        .iter()
        .min()
        .expect("non-empty cycle has a minimum dense identifier");
    if dense[0] != minimum {
        return Err(CycleEnumerationError::NonCanonicalRotation {
            role,
            cycle: cycle_index,
            first: dense[0],
            minimum,
        });
    }
    for position in 0..dense.len() {
        let source = dense[position];
        let target = dense[(position + 1) % dense.len()];
        if !expected_edges.contains(&(source, target)) {
            return Err(CycleEnumerationError::MissingEdge {
                role,
                cycle: cycle_index,
                edge_source: source,
                edge_target: target,
            });
        }
    }

    Ok((mapped, dense))
}

fn canonical_node_pair(a: NodeIndex, b: NodeIndex) -> (NodeIndex, NodeIndex) {
    if a.index() <= b.index() {
        (a, b)
    } else {
        (b, a)
    }
}

/// Computes libcpg immediate dominators and remaps them to petgraph indices.
///
/// Only nodes reachable from `root` are returned. To preserve pgmcp's public
/// tool semantics, the root maps to itself; every other entry maps a reachable
/// node to its unique immediate dominator. The conversion and analysis do not
/// mutate `graph`.
pub fn dominator_tree<N, E>(
    graph: &DiGraph<N, E>,
    root: NodeIndex,
) -> Result<HashMap<NodeIndex, NodeIndex>, DominatorTreeError> {
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let root_dense = back_map
        .iter()
        .position(|&node| node == root)
        .ok_or(DominatorTreeError::RootOutsideGraph { root: root.index() })?;
    let root_dense = NodeId::new(
        u32::try_from(root_dense).expect("petgraph node count fits libcpg's dense-ID domain"),
    );
    let tree = libcpg::dominator_tree(&projection, root_dense)
        .map_err(|source| DominatorTreeError::Analysis { source })?;
    remap_dominator_tree(tree.root, &tree.idom, &back_map)
}

/// Computes libcpg Weisfeiler–Lehman structural-clone classes and remaps them.
///
/// Edge weights and payloads are intentionally ignored. Libcpg bounds the
/// requested refinement rounds, returns members in stable-node order, and
/// orders classes by descending size then smallest member. `min_class` values
/// below two retain the mathematical minimum clone size of two.
pub fn structural_clone_classes<N, E>(
    graph: &DiGraph<N, E>,
    iterations: usize,
    min_class: usize,
) -> Result<Vec<Vec<NodeIndex>>, StructuralCloneError> {
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let classes = libcpg::structural_clone_classes(&projection, iterations, min_class);
    remap_structural_clone_classes(&classes, &back_map)
}

/// Computes libcpg algebraic connectivity and remaps its Fiedler vector.
///
/// Direction, numeric weights, self-loops, and duplicate undirected topology
/// are intentionally ignored by libcpg. Graphs with fewer than two nodes
/// return `Ok(None)`; invalid options and malformed analyses remain typed.
pub fn spectral_analysis<N, E>(
    graph: &DiGraph<N, E>,
    options: &SpectralOptions,
) -> Result<Option<ProjectedSpectral>, SpectralAnalysisError> {
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    libcpg::try_algebraic_connectivity(&projection, options)
        .map_err(|source| SpectralAnalysisError::Analysis { source })?
        .as_ref()
        .map(|spectral| remap_spectral(spectral, &back_map))
        .transpose()
}

/// Computes undirected edge betweenness with libcpg and remaps every edge.
///
/// Edge direction, numeric weights, reciprocal duplicates, parallel edges,
/// and self-loops are intentionally forgotten by libcpg. For each unordered
/// endpoint pair, the score accumulates the fraction of its shortest paths that
/// use the corresponding simple edge. [`CentralityBudget`] bounds modeled
/// adjacency visits so an MCP request fails explicitly instead of monopolizing
/// the server.
pub fn edge_betweenness<N, E>(
    graph: &DiGraph<N, E>,
    budget: CentralityBudget,
) -> Result<ProjectedEdgeCentrality, EdgeBetweennessError> {
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let centrality = libcpg::edge_betweenness(&projection, budget)
        .map_err(|source| EdgeBetweennessError::Analysis { source })?;
    remap_edge_centrality(&centrality, &back_map)
}

/// Computes [PageRank](https://doi.org/10.1016/S0169-7552(98)00110-X) with
/// uniform teleportation and remaps every libcpg score to its petgraph node.
///
/// Edge weights are ignored, while edge direction and uniform dangling-node
/// redistribution are retained. Returned scores are ordered by ascending
/// [`NodeIndex`] rather than by rank.
pub fn pagerank<N, E>(
    graph: &DiGraph<N, E>,
    options: PageRankOptions,
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    const ANALYSIS: &str = "pagerank";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let centrality = libcpg::pagerank(&projection, options);
    remap_node_centrality(ANALYSIS, CentralityKind::PageRank, &centrality, &back_map)
}

/// Computes directed vertex betweenness with libcpg and remaps every node.
///
/// [Brandes' algorithm](https://doi.org/10.1080/0022250X.2001.9990249)
/// accumulates shortest-path dependency ratios for every source. Libcpg uses
/// explicit heap-allocated queues and vectors, rescales deep path counts before
/// they can overflow, and rejects requests whose modeled edge visits exceed
/// `options.max_work` before traversal begins.
pub fn betweenness_centrality<N, E>(
    graph: &DiGraph<N, E>,
    options: BetweennessOptions,
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    const ANALYSIS: &str = "betweenness";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let centrality = libcpg::betweenness_centrality(&projection, options).map_err(|source| {
        NodeCentralityError::Analysis {
            analysis: ANALYSIS,
            source,
        }
    })?;
    remap_node_centrality(
        ANALYSIS,
        CentralityKind::Betweenness,
        &centrality,
        &back_map,
    )
}

/// Checks and remaps an already-computed libcpg Brandes score vector.
///
/// This crate-visible seam lets pgmcp's WorkPool coordinator retain the same
/// identity, alignment, and finite-score checks as the sequential adapter
/// without duplicating them in its scheduling layer.
pub(crate) fn remap_betweenness_centrality(
    centrality: &CentralityScores,
    back_map: &[NodeIndex],
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    remap_node_centrality(
        "betweenness",
        CentralityKind::Betweenness,
        centrality,
        back_map,
    )
}

/// Computes reverse PageRank with libcpg and remaps every node score.
///
/// The projection reverses edge direction inside libcpg while retaining
/// uniform teleportation and dangling-node redistribution. Edge weights are
/// intentionally ignored, matching ordinary PageRank.
pub fn reverse_pagerank<N, E>(
    graph: &DiGraph<N, E>,
    options: PageRankOptions,
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    const ANALYSIS: &str = "reverse_pagerank";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let centrality = libcpg::reverse_pagerank(&projection, options);
    remap_node_centrality(
        ANALYSIS,
        CentralityKind::ReversePageRank,
        &centrality,
        &back_map,
    )
}

/// Computes weighted undirected eigenvector centrality with libcpg.
///
/// `weight` supplies each projected edge's nonnegative influence. Libcpg uses
/// bounded shifted power iteration, which preserves the principal eigenvector
/// while avoiding the two-cycle oscillation of an unshifted bipartite graph.
pub fn eigenvector_centrality<N, E>(
    graph: &DiGraph<N, E>,
    weight: impl Fn(&E) -> f64,
    options: IterationOptions,
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    const ANALYSIS: &str = "eigenvector";
    let (projection, back_map) = to_projection(graph, weight);
    let centrality = libcpg::eigenvector_centrality(&projection, options);
    remap_node_centrality(
        ANALYSIS,
        CentralityKind::Eigenvector,
        &centrality,
        &back_map,
    )
}

/// Computes weighted undirected Katz centrality with libcpg.
///
/// Libcpg bounds fixed-point iteration and reports non-convergence explicitly
/// when the attenuation is outside its documented sufficient convergence
/// region. This adapter validates alignment and finiteness without discarding
/// that convergence signal.
pub fn katz_centrality<N, E>(
    graph: &DiGraph<N, E>,
    weight: impl Fn(&E) -> f64,
    options: KatzOptions,
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    const ANALYSIS: &str = "katz";
    let (projection, back_map) = to_projection(graph, weight);
    let centrality = libcpg::katz_centrality(&projection, options);
    remap_node_centrality(ANALYSIS, CentralityKind::Katz, &centrality, &back_map)
}

/// Computes Burt's weighted structural-holes constraint with libcpg.
///
/// Reciprocal and parallel edge weights are combined in the undirected view,
/// self-loops are inert, and non-finite weights fail closed. The modeled
/// neighborhood work is checked before the kernel begins.
pub fn burt_constraint<N, E>(
    graph: &DiGraph<N, E>,
    weight: impl Fn(&E) -> f64,
    budget: CentralityBudget,
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    const ANALYSIS: &str = "burt_constraint";
    let (projection, back_map) = to_projection(graph, weight);
    let centrality = libcpg::burt_constraint(&projection, budget).map_err(|source| {
        NodeCentralityError::Analysis {
            analysis: ANALYSIS,
            source,
        }
    })?;
    remap_node_centrality(
        ANALYSIS,
        CentralityKind::BurtConstraint,
        &centrality,
        &back_map,
    )
}

/// Computes personalized PageRank with libcpg and remaps every node score.
///
/// The restart weights are sorted by projected identifier before entering
/// libcpg, making results independent of [`HashMap`] iteration order. Libcpg
/// L1-normalizes finite nonnegative weights; if every supplied weight is zero,
/// it assigns uniform restart mass across the distinct seeds. Edge weights are
/// ignored, while edge direction and dangling-node redistribution are retained.
pub fn personalized_pagerank<N, E>(
    graph: &DiGraph<N, E>,
    seeds: &HashMap<NodeIndex, f64>,
    options: PageRankOptions,
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    const ANALYSIS: &str = "personalized_pagerank";
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let dense_by_node: HashMap<_, _> = back_map
        .iter()
        .copied()
        .enumerate()
        .map(|(dense, node)| {
            (
                node,
                NodeId::new(
                    u32::try_from(dense)
                        .expect("petgraph node count fits libcpg's dense-ID domain"),
                ),
            )
        })
        .collect();
    let mut projected_seeds = seeds
        .iter()
        .map(|(&node, &weight)| {
            dense_by_node
                .get(&node)
                .copied()
                .map(|dense| (dense, weight))
                .ok_or(NodeCentralityError::SeedOutsideGraph {
                    analysis: ANALYSIS,
                    node: node.index(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    projected_seeds.sort_by_key(|&(node, _)| node.as_u32());
    let centrality = libcpg::personalized_pagerank(&projection, &projected_seeds, options)
        .map_err(|source| NodeCentralityError::Analysis {
            analysis: ANALYSIS,
            source,
        })?;
    remap_node_centrality(
        ANALYSIS,
        CentralityKind::PersonalizedPageRank,
        &centrality,
        &back_map,
    )
}

fn remap_node_centrality(
    analysis: &'static str,
    expected: CentralityKind,
    centrality: &CentralityScores,
    back_map: &[NodeIndex],
) -> Result<ProjectedNodeCentrality, NodeCentralityError> {
    if centrality.kind != expected {
        return Err(NodeCentralityError::UnexpectedKind {
            analysis,
            expected,
            actual: centrality.kind,
        });
    }
    if centrality.nodes.len() != centrality.scores.len() || centrality.nodes.len() != back_map.len()
    {
        return Err(NodeCentralityError::Misaligned {
            analysis,
            projected: back_map.len(),
            nodes: centrality.nodes.len(),
            scores: centrality.scores.len(),
        });
    }
    let mut seen = HashSet::with_capacity(back_map.len());
    let mut scores = Vec::with_capacity(back_map.len());
    for (&node, &score) in centrality.nodes.iter().zip(&centrality.scores) {
        let mapped = back_map.get(node.as_u32() as usize).copied().ok_or(
            NodeCentralityError::UnknownNode {
                analysis,
                node: node.as_u32(),
            },
        )?;
        if !seen.insert(mapped) {
            return Err(NodeCentralityError::DuplicateNode {
                analysis,
                node: node.as_u32(),
            });
        }
        if !score.is_finite() {
            return Err(NodeCentralityError::NonFiniteScore {
                analysis,
                node: node.as_u32(),
                score,
            });
        }
        scores.push((mapped, score));
    }
    scores.sort_by_key(|&(node, _)| node.index());
    Ok(ProjectedNodeCentrality {
        scores,
        iterations: centrality.iterations,
        converged: centrality.converged,
    })
}

fn remap_edge_centrality(
    centrality: &EdgeCentralityScores,
    back_map: &[NodeIndex],
) -> Result<ProjectedEdgeCentrality, EdgeBetweennessError> {
    if centrality.edges.len() != centrality.scores.len() {
        return Err(EdgeBetweennessError::Misaligned {
            edges: centrality.edges.len(),
            scores: centrality.scores.len(),
        });
    }
    let remap = |node: NodeId, role| {
        back_map
            .get(node.as_u32() as usize)
            .copied()
            .ok_or(EdgeBetweennessError::UnknownNode {
                role,
                node: node.as_u32(),
            })
    };
    let mut seen = HashSet::with_capacity(centrality.edges.len());
    let mut scores = Vec::with_capacity(centrality.edges.len());
    for ((left, right), score) in centrality
        .edges
        .iter()
        .copied()
        .zip(centrality.scores.iter().copied())
    {
        let mapped_left = remap(left, "left")?;
        let mapped_right = remap(right, "right")?;
        if mapped_left == mapped_right {
            return Err(EdgeBetweennessError::SelfLoop {
                node: left.as_u32(),
            });
        }
        let edge = if mapped_left.index() < mapped_right.index() {
            (mapped_left, mapped_right)
        } else {
            (mapped_right, mapped_left)
        };
        if !seen.insert(edge) {
            return Err(EdgeBetweennessError::DuplicateEdge {
                left: left.as_u32(),
                right: right.as_u32(),
            });
        }
        if !score.is_finite() {
            return Err(EdgeBetweennessError::NonFiniteScore {
                left: left.as_u32(),
                right: right.as_u32(),
                score,
            });
        }
        scores.push((edge, score));
    }
    scores.sort_by_key(|&((left, right), _)| (left.index(), right.index()));
    Ok(ProjectedEdgeCentrality {
        scores,
        iterations: centrality.iterations,
        converged: centrality.converged,
    })
}

fn remap_spectral(
    spectral: &LibcpgSpectral,
    back_map: &[NodeIndex],
) -> Result<ProjectedSpectral, SpectralAnalysisError> {
    if spectral.nodes.len() != spectral.fiedler.len()
        || spectral.nodes.len() != spectral.partition.len()
        || spectral.nodes.len() != back_map.len()
    {
        return Err(SpectralAnalysisError::Misaligned {
            projected: back_map.len(),
            nodes: spectral.nodes.len(),
            fiedler: spectral.fiedler.len(),
            partition: spectral.partition.len(),
        });
    }
    let mut seen = HashSet::with_capacity(back_map.len());
    let mut fiedler = Vec::with_capacity(back_map.len());
    for ((&node, &value), &partition) in spectral
        .nodes
        .iter()
        .zip(&spectral.fiedler)
        .zip(&spectral.partition)
    {
        let mapped = back_map.get(node.as_u32() as usize).copied().ok_or(
            SpectralAnalysisError::UnknownNode {
                node: node.as_u32(),
            },
        )?;
        if !seen.insert(mapped) {
            return Err(SpectralAnalysisError::DuplicateNode {
                node: node.as_u32(),
            });
        }
        if partition != (value >= 0.0) {
            return Err(SpectralAnalysisError::InconsistentPartition {
                node: node.as_u32(),
                component: value,
                partition,
            });
        }
        fiedler.push((mapped, value));
    }
    Ok(ProjectedSpectral {
        algebraic_connectivity: spectral.algebraic_connectivity,
        fiedler,
        converged: spectral.converged,
    })
}

fn remap_structural_clone_classes(
    classes: &[Vec<NodeId>],
    back_map: &[NodeIndex],
) -> Result<Vec<Vec<NodeIndex>>, StructuralCloneError> {
    let mut seen = HashSet::new();
    classes
        .iter()
        .map(|class| {
            class
                .iter()
                .copied()
                .map(|node| {
                    let mapped = back_map.get(node.as_u32() as usize).copied().ok_or(
                        StructuralCloneError::UnknownNode {
                            node: node.as_u32(),
                        },
                    )?;
                    if !seen.insert(mapped) {
                        return Err(StructuralCloneError::DuplicateNode {
                            node: node.as_u32(),
                        });
                    }
                    Ok(mapped)
                })
                .collect()
        })
        .collect()
}

fn remap_dominator_tree(
    root: NodeId,
    idom: &BTreeMap<NodeId, NodeId>,
    back_map: &[NodeIndex],
) -> Result<HashMap<NodeIndex, NodeIndex>, DominatorTreeError> {
    let remap = |node: NodeId, role: &'static str| {
        back_map
            .get(node.as_u32() as usize)
            .copied()
            .ok_or(DominatorTreeError::UnknownNode {
                role,
                node: node.as_u32(),
            })
    };
    let mapped_root = remap(root, "root")?;
    let mut remapped = HashMap::with_capacity(idom.len().saturating_add(1));
    remapped.insert(mapped_root, mapped_root);
    for (&node, &parent) in idom {
        let mapped_node = remap(node, "child")?;
        let mapped_parent = remap(parent, "parent")?;
        if remapped.insert(mapped_node, mapped_parent).is_some() {
            return Err(DominatorTreeError::DuplicateNode {
                node: node.as_u32(),
            });
        }
    }
    Ok(remapped)
}

/// Computes and remaps a libcpg distance centrality over a petgraph graph.
///
/// Edge direction is intentionally forgotten by both measures. Reciprocal and
/// parallel edges collapse to one adjacency, and self-loops do not affect
/// distances. The returned map covers every petgraph node exactly once.
pub fn distance_centrality<N, E>(
    graph: &DiGraph<N, E>,
    metric: DistanceCentrality,
    budget: CentralityBudget,
) -> Result<HashMap<NodeIndex, f64>, DistanceCentralityError> {
    let analysis = metric.name();
    let (projection, back_map) = to_projection(graph, |_| 1.0);
    let scores = match metric {
        DistanceCentrality::Harmonic => libcpg::harmonic_centrality(&projection, budget),
        DistanceCentrality::Closeness => libcpg::closeness_centrality(&projection, budget),
    }
    .map_err(|source| DistanceCentralityError::Analysis { analysis, source })?;
    remap_distance_scores(analysis, &scores, &back_map)
}

fn remap_distance_scores(
    analysis: &'static str,
    centrality: &CentralityScores,
    back_map: &[NodeIndex],
) -> Result<HashMap<NodeIndex, f64>, DistanceCentralityError> {
    if centrality.nodes.len() != centrality.scores.len() || centrality.nodes.len() != back_map.len()
    {
        return Err(DistanceCentralityError::Misaligned {
            analysis,
            projected: back_map.len(),
            nodes: centrality.nodes.len(),
            scores: centrality.scores.len(),
        });
    }
    let mut remapped = HashMap::with_capacity(back_map.len());
    for (node, score) in centrality
        .nodes
        .iter()
        .copied()
        .zip(centrality.scores.iter().copied())
    {
        let mapped = back_map.get(node.as_u32() as usize).copied().ok_or(
            DistanceCentralityError::UnknownNode {
                analysis,
                node: node.as_u32(),
            },
        )?;
        if remapped.insert(mapped, score).is_some() {
            return Err(DistanceCentralityError::DuplicateNode {
                analysis,
                node: node.as_u32(),
            });
        }
    }
    Ok(remapped)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use proptest::{collection::vec, prelude::*};

    use super::*;

    fn projection_edges(projection: &GraphProjection) -> Vec<(u32, u32, f64)> {
        projection.edges().collect()
    }

    fn centrality(nodes: Vec<NodeId>, scores: Vec<f64>) -> CentralityScores {
        CentralityScores {
            kind: libcpg::CentralityKind::Harmonic,
            nodes,
            scores,
            iterations: 1,
            converged: true,
        }
    }

    fn edge_centrality(edges: Vec<(NodeId, NodeId)>, scores: Vec<f64>) -> EdgeCentralityScores {
        EdgeCentralityScores {
            edges,
            scores,
            iterations: 2,
            converged: true,
        }
    }

    fn community_assignment(
        kind: CommunityKind,
        nodes: Vec<NodeId>,
        community: Vec<u32>,
        num_communities: usize,
        modularity: f64,
    ) -> LibcpgCommunityAssignment {
        LibcpgCommunityAssignment {
            kind,
            nodes,
            community,
            num_communities,
            modularity,
        }
    }

    fn k_truss_result(edges: Vec<libcpg::TrussEdge>, max_truss: u32) -> LibcpgKTrussDecomposition {
        LibcpgKTrussDecomposition { edges, max_truss }
    }

    fn cycle_set(
        node_count: u32,
        cycles: Vec<Vec<u32>>,
        max_length: usize,
        max_cycles: usize,
        truncated: bool,
        dropped_cycles: usize,
        first_dropped_cycle: Option<Vec<u32>>,
    ) -> LibcpgCycleSet {
        LibcpgCycleSet {
            nodes: (0..node_count).map(NodeId::new).collect(),
            cycles: cycles
                .into_iter()
                .map(|cycle| cycle.into_iter().map(NodeId::new).collect())
                .collect(),
            max_length,
            max_cycles,
            truncated,
            dropped_cycles,
            first_dropped_cycle: first_dropped_cycle
                .map(|cycle| cycle.into_iter().map(NodeId::new).collect()),
        }
    }

    fn truss_edge(source: u32, target: u32, trussness: u32) -> libcpg::TrussEdge {
        libcpg::TrussEdge {
            source: NodeId::new(source),
            target: NodeId::new(target),
            trussness,
        }
    }

    fn node_centrality(
        kind: CentralityKind,
        nodes: Vec<NodeId>,
        scores: Vec<f64>,
    ) -> CentralityScores {
        CentralityScores {
            kind,
            nodes,
            scores,
            iterations: 2,
            converged: true,
        }
    }

    #[test]
    fn adapter_round_trips_nodes_edges_and_weights() {
        let mut graph = DiGraph::<&str, f64>::new();
        let parse = graph.add_node("parse");
        let analyze = graph.add_node("analyze");
        let report = graph.add_node("report");
        graph.add_edge(parse, analyze, 2.5);
        graph.add_edge(analyze, report, 4.0);
        graph.add_edge(parse, report, 1.0);

        let (projection, back_map) = to_projection(&graph, |edge| *edge);

        assert_eq!(back_map, vec![parse, analyze, report]);
        assert_eq!(projection.kind, ProjectionKind::External);
        assert_eq!(
            projection.nodes,
            vec![NodeId::new(0), NodeId::new(1), NodeId::new(2)]
        );
        assert_eq!(
            projection_edges(&projection),
            vec![(0, 1, 2.5), (0, 2, 1.0), (1, 2, 4.0)]
        );
        assert!(projection.is_well_formed());
    }

    #[test]
    fn louvain_adapter_recovers_weighted_planted_partition_canonically() {
        use crate::graph::types::{EdgeType, EdgeWeight};

        let mut graph = DiGraph::<(), EdgeWeight>::new();
        let nodes: Vec<_> = (0..8).map(|_| graph.add_node(())).collect();
        let mut add = |source: usize, target: usize, weight: f64| {
            graph.add_edge(
                nodes[source],
                nodes[target],
                EdgeWeight {
                    edge_type: EdgeType::Import,
                    weight,
                },
            );
        };
        for start in [0usize, 4] {
            for left in start..start + 4 {
                for right in left + 1..start + 4 {
                    add(left, right, 1.0);
                }
            }
        }
        add(3, 4, 0.1);

        let result =
            louvain_communities(&graph, 1.0).expect("finite nonnegative planted partition");

        assert_eq!(
            result.communities,
            nodes
                .iter()
                .copied()
                .enumerate()
                .map(|(index, node)| (node, usize::from(index >= 4)))
                .collect()
        );
        assert_eq!(result.num_communities, 2);
        assert!(result.modularity > 0.4);
    }

    #[test]
    fn louvain_adapter_propagates_invalid_options_and_weights() {
        use crate::graph::types::{EdgeType, EdgeWeight};

        let mut graph = DiGraph::<(), EdgeWeight>::new();
        let left = graph.add_node(());
        let right = graph.add_node(());
        graph.add_edge(
            left,
            right,
            EdgeWeight {
                edge_type: EdgeType::Import,
                weight: -1.0,
            },
        );
        assert!(matches!(
            louvain_communities(&graph, 1.0),
            Err(CommunityDetectionError::Analysis { .. })
        ));

        graph
            .edge_weight_mut(petgraph::graph::EdgeIndex::new(0))
            .expect("inserted edge")
            .weight = 1.0;
        assert!(matches!(
            louvain_communities(&graph, f64::NAN),
            Err(CommunityDetectionError::Analysis { .. })
        ));
    }

    #[test]
    fn community_remapping_rejects_every_malformed_result_shape() {
        let back_map = [NodeIndex::new(8), NodeIndex::new(3)];
        let louvain_kind = CommunityKind::Louvain { resolution: 1.0 };
        let valid_nodes = vec![NodeId::new(0), NodeId::new(1)];

        assert!(matches!(
            remap_community_assignment(
                &community_assignment(
                    CommunityKind::ConnectedRefinement { resolution: 1.0 },
                    valid_nodes.clone(),
                    vec![0, 1],
                    2,
                    0.0,
                ),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::UnexpectedKind { .. })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(
                    CommunityKind::Louvain { resolution: 0.5 },
                    valid_nodes.clone(),
                    vec![0, 1],
                    2,
                    0.0,
                ),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::ResolutionMismatch { .. })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(louvain_kind, vec![NodeId::new(0)], vec![0], 1, 0.0),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::Misaligned { .. })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(
                    louvain_kind,
                    vec![NodeId::new(0), NodeId::new(7)],
                    vec![0, 1],
                    2,
                    0.0,
                ),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::UnknownNode { node: 7 })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(
                    louvain_kind,
                    vec![NodeId::new(0), NodeId::new(0)],
                    vec![0, 1],
                    2,
                    0.0,
                ),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::DuplicateNode { node: 0 })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(
                    louvain_kind,
                    vec![NodeId::new(1), NodeId::new(0)],
                    vec![0, 1],
                    2,
                    0.0,
                ),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::NonCanonicalNodeOrder {
                position: 0,
                expected: 0,
                actual: 1,
            })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(louvain_kind, valid_nodes.clone(), vec![0, 2], 2, 0.0,),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::InvalidCommunity {
                node: 1,
                community: 2,
                num_communities: 2,
            })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(louvain_kind, valid_nodes.clone(), vec![1, 0], 2, 0.0,),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::NonCanonicalCommunity {
                node: 0,
                expected: 0,
                actual: 1,
            })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(louvain_kind, valid_nodes.clone(), vec![0, 0], 2, 0.0,),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::InconsistentCommunityCount {
                reported: 2,
                distinct: 1,
            })
        ));
        assert!(matches!(
            remap_community_assignment(
                &community_assignment(
                    louvain_kind,
                    valid_nodes,
                    vec![0, 1],
                    2,
                    f64::INFINITY,
                ),
                1.0,
                ExpectedCommunityKind::Louvain,
                &back_map,
            ),
            Err(CommunityDetectionError::NonFiniteModularity { modularity })
                if modularity.is_infinite()
        ));
    }

    #[test]
    fn cohesion_and_structural_hole_adapters_remap_complete_results() {
        let mut graph = DiGraph::<(), ()>::new();
        let nodes = (0..5).map(|_| graph.add_node(())).collect::<Vec<_>>();
        for pair in nodes.windows(2) {
            graph.add_edge(pair[0], pair[1], ());
        }

        let cut = global_min_cut(&graph, |_| 1.0)
            .expect("path weights are valid")
            .expect("five-node path has a cut");
        assert_eq!(cut.weight, 1.0);
        assert!(!cut.partition.is_empty());
        assert!(cut.partition.len() < graph.node_count());

        let attack = attack_simulation(&graph, &nodes, 3).expect("bounded distinct order");
        assert_eq!(attack.trace.len(), 3);
        assert!(attack.truncated);
        assert_eq!(attack.trace[0].removed, nodes[0]);
        assert_eq!(attack.trace[2].remaining_nodes, 2);
        assert!((0.0..=1.0).contains(&attack.auc));

        let constraint = burt_constraint(&graph, |_| 1.0, CentralityBudget::default())
            .expect("small path fits the default budget");
        assert_eq!(constraint.scores.len(), graph.node_count());
        assert!(constraint.scores.iter().all(|(_, score)| score.is_finite()));
    }

    #[test]
    fn martin_adapter_counts_distinct_external_nodes_by_caller_bucket() {
        let mut graph = DiGraph::<&str, ()>::new();
        let a1 = graph.add_node("a/one.rs");
        let a2 = graph.add_node("a/two.rs");
        let b1 = graph.add_node("b/one.rs");
        graph.add_edge(a1, b1, ());
        graph.add_edge(a1, b1, ());
        graph.add_edge(a2, b1, ());

        let metrics = martin_metrics(&graph, |_, path| path.split('/').next().unwrap().into())
            .expect("canonical projection and module assignment");
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].module, "a");
        assert_eq!(metrics[0].afferent_coupling, 0);
        assert_eq!(metrics[0].efferent_coupling, 1);
        assert_eq!(metrics[0].instability, 1.0);
        assert_eq!(metrics[1].module, "b");
        assert_eq!(metrics[1].afferent_coupling, 2);
        assert_eq!(metrics[1].efferent_coupling, 0);
        assert_eq!(metrics[1].instability, 0.0);
    }

    #[test]
    fn layering_adapter_reports_skip_edges_and_cyclic_components() {
        let mut dag = DiGraph::<(), ()>::new();
        let nodes = (0..3).map(|_| dag.add_node(())).collect::<Vec<_>>();
        dag.add_edge(nodes[0], nodes[1], ());
        dag.add_edge(nodes[1], nodes[2], ());
        dag.add_edge(nodes[0], nodes[2], ());
        let report = infer_layering(&dag).expect("small condensation is complete");
        assert_eq!(report.components.len(), 3);
        assert_eq!(report.layers.len(), 3);
        assert!(report.violations.iter().any(|violation| {
            violation.kind == libcpg::LayeringViolationKind::SkipLayer
                && violation.layers_crossed == 2
        }));

        let mut cycle = DiGraph::<(), ()>::new();
        let left = cycle.add_node(());
        let right = cycle.add_node(());
        cycle.add_edge(left, right, ());
        cycle.add_edge(right, left, ());
        let report = infer_layering(&cycle).expect("cyclic SCC still has a complete condensation");
        assert_eq!(report.components, vec![vec![left, right]]);
        assert!(
            report.violations.iter().any(|violation| {
                violation.kind == libcpg::LayeringViolationKind::CyclicComponent
            })
        );
    }

    #[test]
    fn layering_adapter_is_stack_safe_on_a_deep_dependency_chain() {
        std::thread::Builder::new()
            .name("pgmcp-layering-small-stack".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: usize = 20_000;
                let mut graph = DiGraph::<(), ()>::new();
                let nodes = (0..NODE_COUNT)
                    .map(|_| graph.add_node(()))
                    .collect::<Vec<_>>();
                for edge in nodes.windows(2) {
                    graph.add_edge(edge[0], edge[1], ());
                }
                let report = infer_layering(&graph).expect("deep condensation remains complete");
                assert_eq!(report.components.len(), NODE_COUNT);
                assert_eq!(report.layers.len(), NODE_COUNT);
                assert!(report.violations.is_empty());
            })
            .expect("spawn constrained-stack layering test")
            .join()
            .expect("layering adapter remains stack safe");
    }

    #[test]
    fn connected_refinement_delegates_to_libcpg_and_stays_canonical() {
        let mut graph = DiGraph::<(), ()>::new();
        let nodes = (0..4).map(|_| graph.add_node(())).collect::<Vec<_>>();
        graph.add_edge(nodes[0], nodes[1], ());
        graph.add_edge(nodes[2], nodes[3], ());
        let assignment = ProjectedCommunityAssignment {
            communities: nodes.iter().copied().map(|node| (node, 0)).collect(),
            num_communities: 1,
            modularity: 0.0,
        };

        let refined = refine_communities_connected(&graph, &assignment, 1.0)
            .expect("complete canonical assignment");
        assert_eq!(refined.num_communities, 2);
        assert_eq!(
            refined.communities[&nodes[0]],
            refined.communities[&nodes[1]]
        );
        assert_eq!(
            refined.communities[&nodes[2]],
            refined.communities[&nodes[3]]
        );
        assert_ne!(
            refined.communities[&nodes[0]],
            refined.communities[&nodes[2]]
        );
    }

    #[test]
    fn arbitrary_identity_hierarchy_adapter_preserves_external_ids() {
        let nodes = [9001_i64, -4, 77, 12];
        let metrics = hierarchy_metrics(
            &nodes,
            &[(77, -4), (12, 77), (9001, 77), (77, -4), (1_000_000, 12)],
        )
        .expect("libcpg hierarchy results cover the dense adapter domain");

        assert_eq!(metrics[&-4].depth, 0);
        assert_eq!(metrics[&-4].direct_children, 1);
        assert_eq!(metrics[&77].depth, 1);
        assert_eq!(metrics[&77].direct_children, 2);
        assert_eq!(metrics[&12].depth, 2);
        assert_eq!(metrics[&9001].depth, 2);
    }

    #[test]
    fn hierarchy_adapter_is_stack_safe_on_a_deep_external_chain() {
        std::thread::Builder::new()
            .name("pgmcp-hierarchy-small-stack".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: i64 = 20_000;
                let nodes = (0..NODE_COUNT).collect::<Vec<_>>();
                let relations = (1..NODE_COUNT)
                    .map(|child| (child, child - 1))
                    .collect::<Vec<_>>();
                let metrics = hierarchy_metrics(&nodes, &relations)
                    .expect("deep dense remapping remains aligned");
                assert_eq!(metrics.len(), NODE_COUNT as usize);
                assert_eq!(metrics[&(NODE_COUNT - 1)].depth, (NODE_COUNT - 1) as u32);
            })
            .expect("spawn constrained-stack adapter test")
            .join()
            .expect("adapter and libcpg hierarchy analysis remain stack safe");
    }

    #[test]
    fn louvain_adapter_is_stack_safe_on_a_deep_path() {
        std::thread::Builder::new()
            .name("deep-libcpg-louvain-adapter".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: usize = 4_096;
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..NODE_COUNT).map(|_| graph.add_node(())).collect();
                for edge in nodes.windows(2) {
                    graph.add_edge(edge[0], edge[1], ());
                }
                let result = louvain_communities_with_options(
                    &graph,
                    LouvainOptions {
                        resolution: 1.0,
                        max_passes: 4,
                        max_levels: 4,
                    },
                )
                .expect("deep path has finite unit weights");
                assert_eq!(result.communities.len(), NODE_COUNT);
                assert!(result.num_communities > 0);
                assert!(result.modularity.is_finite());
            })
            .expect("small-stack Louvain test thread")
            .join()
            .expect("adapter and libcpg Louvain remain stack safe");
    }

    #[test]
    fn k_truss_adapter_returns_exact_canonical_triangle_and_bridge() {
        let mut graph = DiGraph::<(), ()>::new();
        let nodes: Vec<_> = (0..4).map(|_| graph.add_node(())).collect();
        graph.add_edge(nodes[0], nodes[1], ());
        graph.add_edge(nodes[1], nodes[0], ());
        graph.add_edge(nodes[1], nodes[2], ());
        graph.add_edge(nodes[2], nodes[0], ());
        graph.add_edge(nodes[2], nodes[3], ());
        graph.add_edge(nodes[3], nodes[3], ());

        let result = k_truss_decomposition(&graph).expect("small simple projection is bounded");
        assert_eq!(
            result.edge_trussness,
            BTreeMap::from([
                ((nodes[0], nodes[1]), 3),
                ((nodes[0], nodes[2]), 3),
                ((nodes[1], nodes[2]), 3),
                ((nodes[2], nodes[3]), 2),
            ])
        );
        assert_eq!(result.max_truss, 3);

        let empty = k_truss_decomposition(&DiGraph::<(), ()>::new())
            .expect("an empty graph has no triangle work");
        assert!(empty.edge_trussness.is_empty());
        assert_eq!(empty.max_truss, 0);
    }

    #[test]
    fn k_truss_remapping_rejects_every_malformed_result_shape() {
        let back_map = [NodeIndex::new(3), NodeIndex::new(8), NodeIndex::new(9)];
        let expected_edges = BTreeSet::from([
            (NodeIndex::new(3), NodeIndex::new(8)),
            (NodeIndex::new(8), NodeIndex::new(9)),
        ]);

        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(7, 1, 2)], 2),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::UnknownNode {
                role: "source",
                node: 7,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(0, 7, 2)], 2),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::UnknownNode {
                role: "target",
                node: 7,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(0, 0, 2)], 2),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::SelfLoop { node: 0 })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(1, 0, 2)], 2),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::NonCanonicalEndpoint {
                edge_source: 1,
                edge_target: 0,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(0, 1, 2), truss_edge(0, 1, 2)], 2,),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::DuplicateEdge {
                edge_source: 0,
                edge_target: 1,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(1, 2, 2), truss_edge(0, 1, 2)], 2,),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::NonCanonicalEdgeOrder {
                previous_source: 1,
                previous_target: 2,
                edge_source: 0,
                edge_target: 1,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(0, 1, 1)], 1),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::InvalidTrussness {
                edge_source: 0,
                edge_target: 1,
                trussness: 1,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(0, 2, 2)], 2),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::UnexpectedEdge {
                source_index: 3,
                target_index: 9,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(0, 1, 2)], 2),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::EdgeSetMismatch {
                projected: 2,
                returned: 1,
            })
        ));
        assert!(matches!(
            remap_k_truss_decomposition(
                &k_truss_result(vec![truss_edge(0, 1, 3), truss_edge(1, 2, 2)], 2,),
                &back_map,
                &expected_edges,
            ),
            Err(KTrussDecompositionError::InconsistentMaxTruss {
                reported: 2,
                actual: 3,
            })
        ));
    }

    #[test]
    fn k_truss_adapter_is_stack_safe_on_a_deep_path() {
        std::thread::Builder::new()
            .name("deep-libcpg-k-truss-adapter".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: usize = 4_096;
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..NODE_COUNT).map(|_| graph.add_node(())).collect();
                for edge in nodes.windows(2) {
                    graph.add_edge(edge[0], edge[1], ());
                }
                let result = k_truss_decomposition(&graph)
                    .expect("deep path is below libcpg's simple-edge cap");
                assert_eq!(result.edge_trussness.len(), NODE_COUNT - 1);
                assert!(result.edge_trussness.values().all(|&value| value == 2));
                assert_eq!(result.max_truss, 2);
            })
            .expect("small-stack k-truss test thread")
            .join()
            .expect("adapter and libcpg k-truss remain stack safe");
    }

    #[test]
    fn k_truss_adapter_rejects_the_first_edge_beyond_the_libcpg_cap() {
        let edge_count = libcpg::MAX_K_TRUSS_EDGES + 1;
        let mut graph = DiGraph::<(), ()>::with_capacity(edge_count + 1, edge_count);
        let nodes: Vec<_> = (0..=edge_count).map(|_| graph.add_node(())).collect();
        for edge in nodes.windows(2) {
            graph.add_edge(edge[0], edge[1], ());
        }

        assert!(matches!(
            k_truss_decomposition(&graph),
            Err(KTrussDecompositionError::Analysis {
                source: AnalysisError::BudgetExceeded {
                    analysis: "k_truss_decomposition",
                    unit: "undirected edges",
                    needed,
                    cap,
                },
            }) if needed == edge_count as u64 && cap == libcpg::MAX_K_TRUSS_EDGES as u64
        ));
    }

    #[test]
    fn cycle_adapter_returns_self_loop_reciprocal_and_triangle_canonically() {
        let mut graph = DiGraph::<(), ()>::new();
        let nodes: Vec<_> = (0..5).map(|_| graph.add_node(())).collect();
        graph.add_edge(nodes[0], nodes[0], ());
        graph.add_edge(nodes[1], nodes[2], ());
        graph.add_edge(nodes[2], nodes[1], ());
        graph.add_edge(nodes[2], nodes[3], ());
        graph.add_edge(nodes[3], nodes[4], ());
        graph.add_edge(nodes[4], nodes[2], ());

        let result = simple_cycles(
            &graph,
            &CycleOptions {
                max_length: 3,
                max_cycles: 10,
            },
        )
        .expect("bounded graph has a well-formed projection");

        assert_eq!(
            result.cycles,
            vec![
                vec![nodes[0]],
                vec![nodes[1], nodes[2]],
                vec![nodes[2], nodes[3], nodes[4]],
            ]
        );
        assert_eq!(result.max_length, 3);
        assert_eq!(result.max_cycles, 10);
        assert!(!result.truncated);
        assert_eq!(result.dropped_cycles, 0);
        assert_eq!(result.first_dropped_cycle, None);
    }

    #[test]
    fn cycle_adapter_reports_count_cap_with_first_omitted_witness() {
        let mut graph = DiGraph::<(), ()>::new();
        let nodes: Vec<_> = (0..3).map(|_| graph.add_node(())).collect();
        graph.add_edge(nodes[0], nodes[0], ());
        graph.add_edge(nodes[1], nodes[2], ());
        graph.add_edge(nodes[2], nodes[1], ());

        let result = simple_cycles(
            &graph,
            &CycleOptions {
                max_length: 2,
                max_cycles: 1,
            },
        )
        .expect("count cap returns an explicit truncation envelope");

        assert_eq!(result.cycles, vec![vec![nodes[0]]]);
        assert!(result.truncated);
        assert_eq!(result.dropped_cycles, 1);
        assert_eq!(result.first_dropped_cycle, Some(vec![nodes[1], nodes[2]]));
    }

    #[test]
    fn cycle_remapping_rejects_every_malformed_result_shape() {
        let back_map = [NodeIndex::new(3), NodeIndex::new(8), NodeIndex::new(9)];
        let edges = BTreeSet::from([(0, 0), (1, 2), (2, 1)]);
        let requested = CycleOptions {
            max_length: 3,
            max_cycles: 2,
        };
        let valid = cycle_set(3, vec![vec![0], vec![1, 2]], 3, 2, false, 0, None);

        let mut malformed = valid.clone();
        malformed.nodes.pop();
        assert!(matches!(
            remap_cycle_set(&malformed, &requested, &back_map, &edges),
            Err(CycleEnumerationError::MisalignedNodes { .. })
        ));

        let mut malformed = valid.clone();
        malformed.nodes.swap(0, 1);
        assert!(matches!(
            remap_cycle_set(&malformed, &requested, &back_map, &edges),
            Err(CycleEnumerationError::NonCanonicalNodeOrder { position: 0, .. })
        ));

        let mut malformed = valid.clone();
        malformed.max_length = 2;
        assert!(matches!(
            remap_cycle_set(&malformed, &requested, &back_map, &edges),
            Err(CycleEnumerationError::EffectiveLimitMismatch {
                limit: "max_length",
                ..
            })
        ));

        let mut malformed = valid.clone();
        malformed.max_cycles = 1;
        assert!(matches!(
            remap_cycle_set(&malformed, &requested, &back_map, &edges),
            Err(CycleEnumerationError::EffectiveLimitMismatch {
                limit: "max_cycles",
                ..
            })
        ));

        let malformed = cycle_set(3, vec![vec![0], vec![1, 2]], 3, 1, false, 0, None);
        let one_cycle = CycleOptions {
            max_length: 3,
            max_cycles: 1,
        };
        assert!(matches!(
            remap_cycle_set(&malformed, &one_cycle, &back_map, &edges),
            Err(CycleEnumerationError::TooManyCycles { .. })
        ));

        for (cycles, expected) in [
            (vec![Vec::new()], "empty"),
            (vec![vec![7]], "unknown"),
            (vec![vec![1, 1]], "duplicate-node"),
            (vec![vec![2, 1]], "rotation"),
            (vec![vec![0, 1]], "missing-edge"),
        ] {
            let malformed = cycle_set(3, cycles, 3, 2, false, 0, None);
            let error = remap_cycle_set(&malformed, &requested, &back_map, &edges)
                .expect_err("malformed cycle must fail closed");
            assert!(
                matches!(
                    (&error, expected),
                    (CycleEnumerationError::EmptyCycle { .. }, "empty")
                        | (CycleEnumerationError::UnknownNode { .. }, "unknown")
                        | (
                            CycleEnumerationError::DuplicateCycleNode { .. },
                            "duplicate-node"
                        )
                        | (
                            CycleEnumerationError::NonCanonicalRotation { .. },
                            "rotation"
                        )
                        | (CycleEnumerationError::MissingEdge { .. }, "missing-edge")
                ),
                "unexpected error for {expected}: {error}"
            );
        }

        let short_request = CycleOptions {
            max_length: 1,
            max_cycles: 2,
        };
        let malformed = cycle_set(3, vec![vec![1, 2]], 1, 2, false, 0, None);
        assert!(matches!(
            remap_cycle_set(&malformed, &short_request, &back_map, &edges),
            Err(CycleEnumerationError::CycleTooLong { .. })
        ));

        let malformed = cycle_set(3, vec![vec![0], vec![0]], 3, 2, false, 0, None);
        assert!(matches!(
            remap_cycle_set(&malformed, &requested, &back_map, &edges),
            Err(CycleEnumerationError::DuplicateCycle { cycle: 1 })
        ));

        let malformed = cycle_set(3, vec![vec![1, 2], vec![0]], 3, 2, false, 0, None);
        assert!(matches!(
            remap_cycle_set(&malformed, &requested, &back_map, &edges),
            Err(CycleEnumerationError::NonCanonicalCycleOrder { cycle: 1 })
        ));

        let malformed = cycle_set(3, vec![vec![0]], 3, 2, true, 0, None);
        assert!(matches!(
            remap_cycle_set(&malformed, &requested, &back_map, &edges),
            Err(CycleEnumerationError::InvalidTruncationEnvelope { .. })
        ));

        let capped_request = CycleOptions {
            max_length: 3,
            max_cycles: 1,
        };
        let malformed = cycle_set(3, vec![vec![0]], 3, 1, true, 1, Some(vec![0]));
        assert!(matches!(
            remap_cycle_set(&malformed, &capped_request, &back_map, &edges),
            Err(CycleEnumerationError::InvalidTruncationEnvelope { .. })
        ));

        let malformed = cycle_set(3, vec![vec![1, 2]], 3, 1, true, 1, Some(vec![0]));
        assert!(matches!(
            remap_cycle_set(&malformed, &capped_request, &back_map, &edges),
            Err(CycleEnumerationError::InvalidTruncationEnvelope { .. })
        ));
    }

    #[test]
    fn cycle_adapter_is_stack_safe_on_a_deep_graph() {
        std::thread::Builder::new()
            .name("deep-libcpg-cycle-adapter".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: usize = 4_096;
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..NODE_COUNT).map(|_| graph.add_node(())).collect();
                for edge in nodes.windows(2) {
                    graph.add_edge(edge[0], edge[1], ());
                }
                graph.add_edge(nodes[NODE_COUNT - 1], nodes[NODE_COUNT - 2], ());

                let result = simple_cycles(
                    &graph,
                    &CycleOptions {
                        max_length: 2,
                        max_cycles: 1,
                    },
                )
                .expect("deep graph is represented and traversed iteratively");
                assert_eq!(
                    result.cycles,
                    vec![vec![nodes[NODE_COUNT - 2], nodes[NODE_COUNT - 1]]]
                );
                assert!(!result.truncated);
            })
            .expect("small-stack cycle test thread")
            .join()
            .expect("adapter and libcpg cycle enumeration remain stack safe");
    }

    #[test]
    fn motif_adapter_preserves_all_sixteen_directed_triad_classes() {
        const FIXTURES: [(&str, &[(usize, usize)]); 16] = [
            ("003", &[]),
            ("012", &[(0, 1)]),
            ("102", &[(0, 1), (1, 0)]),
            ("021D", &[(0, 1), (0, 2)]),
            ("021U", &[(1, 0), (2, 0)]),
            ("021C", &[(1, 0), (0, 2)]),
            ("111D", &[(0, 1), (1, 0), (2, 0)]),
            ("111U", &[(0, 1), (1, 0), (0, 2)]),
            ("030T", &[(0, 1), (0, 2), (1, 2)]),
            ("030C", &[(0, 1), (1, 2), (2, 0)]),
            ("201", &[(0, 1), (1, 0), (0, 2), (2, 0)]),
            ("120D", &[(1, 0), (0, 2), (2, 0), (1, 2)]),
            ("120U", &[(0, 1), (1, 0), (0, 2), (1, 2)]),
            ("120C", &[(0, 1), (1, 0), (2, 0), (1, 2)]),
            ("210", &[(0, 1), (1, 0), (0, 2), (2, 0), (1, 2)]),
            ("300", &[(0, 1), (1, 0), (0, 2), (2, 0), (1, 2), (2, 1)]),
        ];

        assert_eq!(
            TRIAD_NAMES.map(str::to_owned),
            FIXTURES.map(|item| item.0.to_owned())
        );
        for (expected_class, (name, edges)) in FIXTURES.iter().enumerate() {
            let mut graph = DiGraph::<(), ()>::new();
            let nodes: Vec<_> = (0..3).map(|_| graph.add_node(())).collect();
            for &(source, target) in *edges {
                graph.add_edge(nodes[source], nodes[target], ());
            }
            let result = motif_census(&graph, &MotifOptions::default())
                .expect("three-node fixture fits both motif budgets");
            let mut expected = [0; 16];
            expected[expected_class] = 1;
            assert_eq!(result.triads, expected, "fixture {name}");
            assert_eq!(result.graphlets_4, [0, 0], "fixture {name}");
        }
    }

    #[test]
    fn motif_adapter_counts_graphlets_and_ignores_loops_and_multiplicity() {
        let mut graph = DiGraph::<(), i32>::new();
        let nodes: Vec<_> = (0..8).map(|_| graph.add_node(())).collect();
        for source in 0..4 {
            for target in 0..4 {
                if source != target {
                    graph.add_edge(nodes[source], nodes[target], 1);
                }
            }
        }
        for leaf in 5..8 {
            graph.add_edge(nodes[4], nodes[leaf], 1);
        }
        graph.add_edge(nodes[4], nodes[4], 7);
        graph.add_edge(nodes[4], nodes[5], 9);

        let result = motif_census(&graph, &MotifOptions::default())
            .expect("eight-node fixture fits both motif budgets");
        assert_eq!(result.triads.iter().sum::<u64>(), 56);
        assert_eq!(result.graphlets_4, [1, 1]);
    }

    #[test]
    fn motif_adapter_fails_closed_on_budgets_and_malformed_result_totals() {
        let mut graph = DiGraph::<(), ()>::new();
        for _ in 0..4 {
            graph.add_node(());
        }
        assert!(matches!(
            motif_census(
                &graph,
                &MotifOptions {
                    max_nodes_triads: 3,
                    max_nodes_graphlets: libcpg::MAX_GRAPHLET_NODES,
                },
            ),
            Err(MotifCensusError::Analysis {
                source: AnalysisError::BudgetExceeded {
                    analysis: "motif_census",
                    unit: "triad nodes",
                    needed: 4,
                    cap: 3,
                },
            })
        ));

        assert!(matches!(
            validate_motif_census(
                &LibcpgMotifCensus {
                    triads: [0; 16],
                    graphlets_4: [0, 0],
                },
                3,
            ),
            Err(MotifCensusError::InvalidTriadTotal {
                nodes: 3,
                expected: 1,
                actual: 0,
            })
        ));
        let valid_triads = {
            let mut counts = [0; 16];
            counts[0] = 4;
            counts
        };
        assert!(matches!(
            validate_motif_census(
                &LibcpgMotifCensus {
                    triads: valid_triads,
                    graphlets_4: [2, 0],
                },
                4,
            ),
            Err(MotifCensusError::InvalidCliqueCount {
                nodes: 4,
                actual: 2,
                maximum: 1,
            })
        ));
        assert!(matches!(
            validate_motif_census(
                &LibcpgMotifCensus {
                    triads: valid_triads,
                    graphlets_4: [0, 2],
                },
                4,
            ),
            Err(MotifCensusError::InvalidOutStarCount {
                nodes: 4,
                actual: 2,
                maximum: 1,
            })
        ));
    }

    #[test]
    fn motif_adapter_is_stack_safe_at_the_complete_census_ceiling() {
        std::thread::Builder::new()
            .name("bounded-libcpg-motif-adapter".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..libcpg::MAX_GRAPHLET_NODES)
                    .map(|_| graph.add_node(()))
                    .collect();
                for edge in nodes.windows(2) {
                    graph.add_edge(edge[0], edge[1], ());
                }
                let result = motif_census(&graph, &MotifOptions::default())
                    .expect("ceiling-sized path is enumerated with heap-backed state");
                assert_eq!(
                    result.triads.iter().sum::<u64>(),
                    binomial(libcpg::MAX_GRAPHLET_NODES, 3),
                );
            })
            .expect("small-stack motif test thread")
            .join()
            .expect("adapter and libcpg motif enumeration remain stack safe");
    }

    #[test]
    fn distance_score_remapping_rejects_misalignment_unknowns_and_duplicates() {
        let back_map = [NodeIndex::new(8), NodeIndex::new(3)];
        assert!(matches!(
            remap_distance_scores(
                "harmonic",
                &centrality(vec![NodeId::new(0)], vec![1.0]),
                &back_map,
            ),
            Err(DistanceCentralityError::Misaligned { .. })
        ));
        assert!(matches!(
            remap_distance_scores(
                "harmonic",
                &centrality(vec![NodeId::new(0), NodeId::new(7)], vec![1.0, 0.5]),
                &back_map,
            ),
            Err(DistanceCentralityError::UnknownNode { node: 7, .. })
        ));
        assert!(matches!(
            remap_distance_scores(
                "harmonic",
                &centrality(vec![NodeId::new(0), NodeId::new(0)], vec![1.0, 0.5]),
                &back_map,
            ),
            Err(DistanceCentralityError::DuplicateNode { node: 0, .. })
        ));
    }

    #[test]
    fn dominator_adapter_preserves_root_reachability_and_immediate_parents() {
        let mut graph = DiGraph::<&str, ()>::new();
        let root = graph.add_node("root");
        let left = graph.add_node("left");
        let right = graph.add_node("right");
        let join = graph.add_node("join");
        let unreachable = graph.add_node("unreachable");
        graph.add_edge(root, left, ());
        graph.add_edge(root, right, ());
        graph.add_edge(left, join, ());
        graph.add_edge(right, join, ());

        let idom = dominator_tree(&graph, root).expect("root belongs to the graph");

        assert_eq!(idom.len(), 4);
        assert_eq!(idom[&root], root);
        assert_eq!(idom[&left], root);
        assert_eq!(idom[&right], root);
        assert_eq!(idom[&join], root);
        assert!(!idom.contains_key(&unreachable));
    }

    #[test]
    fn dominator_remapping_rejects_unknown_and_duplicate_children() {
        let back_map = [NodeIndex::new(8), NodeIndex::new(3)];
        let unknown = BTreeMap::from([(NodeId::new(1), NodeId::new(7))]);
        assert!(matches!(
            remap_dominator_tree(NodeId::new(0), &unknown, &back_map),
            Err(DominatorTreeError::UnknownNode {
                role: "parent",
                node: 7
            })
        ));

        let duplicate_root = BTreeMap::from([(NodeId::new(0), NodeId::new(0))]);
        assert!(matches!(
            remap_dominator_tree(NodeId::new(0), &duplicate_root, &back_map),
            Err(DominatorTreeError::DuplicateNode { node: 0 })
        ));
    }

    #[test]
    fn structural_clone_adapter_maps_star_leaves_in_stable_order() {
        let mut graph = DiGraph::<&str, ()>::new();
        let center = graph.add_node("center");
        let leaves: Vec<_> = (0..3).map(|_| graph.add_node("leaf")).collect();
        for &leaf in &leaves {
            graph.add_edge(center, leaf, ());
        }

        assert_eq!(
            structural_clone_classes(&graph, 1, 2).expect("well-formed projection"),
            vec![leaves]
        );
    }

    #[test]
    fn structural_clone_remapping_rejects_unknowns_and_cross_class_duplicates() {
        let back_map = [NodeIndex::new(8), NodeIndex::new(3), NodeIndex::new(5)];
        assert!(matches!(
            remap_structural_clone_classes(&[vec![NodeId::new(0), NodeId::new(7)]], &back_map),
            Err(StructuralCloneError::UnknownNode { node: 7 })
        ));
        assert!(matches!(
            remap_structural_clone_classes(
                &[
                    vec![NodeId::new(0), NodeId::new(1)],
                    vec![NodeId::new(1), NodeId::new(2)],
                ],
                &back_map,
            ),
            Err(StructuralCloneError::DuplicateNode { node: 1 })
        ));
    }

    #[test]
    fn spectral_adapter_preserves_closed_form_connectivity_and_fiedler_alignment() {
        let mut graph = DiGraph::<&str, ()>::new();
        let nodes: Vec<_> = (0..4).map(|_| graph.add_node("path")).collect();
        for pair in nodes.windows(2) {
            graph.add_edge(pair[0], pair[1], ());
        }

        let spectral = spectral_analysis(&graph, &SpectralOptions::default())
            .expect("valid projection and options")
            .expect("four-node path");
        let expected = 2.0 - 2.0 * (std::f64::consts::PI / 4.0).cos();
        assert!((spectral.algebraic_connectivity - expected).abs() <= 1.0e-8);
        assert!(spectral.converged);
        assert_eq!(
            spectral
                .fiedler
                .iter()
                .map(|&(node, _)| node)
                .collect::<Vec<_>>(),
            nodes
        );
        assert!(spectral.fiedler[0].1 * spectral.fiedler[3].1 < 0.0);
    }

    #[test]
    fn spectral_remapping_rejects_malformed_identifiers_and_partitions() {
        let back_map = [NodeIndex::new(8), NodeIndex::new(3)];
        let mut spectral = LibcpgSpectral {
            nodes: vec![NodeId::new(0), NodeId::new(1)],
            algebraic_connectivity: 1.0,
            fiedler: vec![0.5],
            partition: vec![true, false],
            iterations: 2,
            starts: 2,
            converged: true,
            residual_norm: 0.0,
        };
        assert!(matches!(
            remap_spectral(&spectral, &back_map),
            Err(SpectralAnalysisError::Misaligned { .. })
        ));

        spectral.fiedler.push(-0.5);
        spectral.nodes[1] = NodeId::new(7);
        assert!(matches!(
            remap_spectral(&spectral, &back_map),
            Err(SpectralAnalysisError::UnknownNode { node: 7 })
        ));

        spectral.nodes[1] = NodeId::new(0);
        assert!(matches!(
            remap_spectral(&spectral, &back_map),
            Err(SpectralAnalysisError::DuplicateNode { node: 0 })
        ));

        spectral.nodes[1] = NodeId::new(1);
        spectral.partition[1] = true;
        assert!(matches!(
            remap_spectral(&spectral, &back_map),
            Err(SpectralAnalysisError::InconsistentPartition {
                node: 1,
                component: -0.5,
                partition: true,
            })
        ));
    }

    #[test]
    fn edge_betweenness_adapter_preserves_path_closed_form_and_canonical_edges() {
        let mut graph = DiGraph::<&str, ()>::new();
        let nodes: Vec<_> = (0..4).map(|_| graph.add_node("path")).collect();
        for pair in nodes.windows(2) {
            graph.add_edge(pair[0], pair[1], ());
        }

        let result = edge_betweenness(&graph, CentralityBudget::default())
            .expect("four-node path is within the default work budget");
        assert_eq!(
            result.scores,
            vec![
                ((nodes[0], nodes[1]), 3.0),
                ((nodes[1], nodes[2]), 4.0),
                ((nodes[2], nodes[3]), 3.0),
            ]
        );
        assert_eq!(result.iterations, 4);
        assert!(result.converged);
    }

    #[test]
    fn edge_betweenness_remapping_rejects_every_malformed_result_shape() {
        let back_map = [NodeIndex::new(8), NodeIndex::new(3), NodeIndex::new(5)];
        assert!(matches!(
            remap_edge_centrality(
                &edge_centrality(vec![(NodeId::new(0), NodeId::new(1))], vec![]),
                &back_map,
            ),
            Err(EdgeBetweennessError::Misaligned {
                edges: 1,
                scores: 0,
            })
        ));
        assert!(matches!(
            remap_edge_centrality(
                &edge_centrality(vec![(NodeId::new(0), NodeId::new(7))], vec![1.0]),
                &back_map,
            ),
            Err(EdgeBetweennessError::UnknownNode {
                role: "right",
                node: 7,
            })
        ));
        assert!(matches!(
            remap_edge_centrality(
                &edge_centrality(vec![(NodeId::new(1), NodeId::new(1))], vec![1.0]),
                &back_map,
            ),
            Err(EdgeBetweennessError::SelfLoop { node: 1 })
        ));
        assert!(matches!(
            remap_edge_centrality(
                &edge_centrality(
                    vec![
                        (NodeId::new(0), NodeId::new(1)),
                        (NodeId::new(1), NodeId::new(0)),
                    ],
                    vec![1.0, 1.0],
                ),
                &back_map,
            ),
            Err(EdgeBetweennessError::DuplicateEdge { left: 1, right: 0 })
        ));
        assert!(matches!(
            remap_edge_centrality(
                &edge_centrality(
                    vec![(NodeId::new(0), NodeId::new(2))],
                    vec![f64::NAN],
                ),
                &back_map,
            ),
            Err(EdgeBetweennessError::NonFiniteScore { left: 0, right: 2, score })
                if score.is_nan()
        ));
    }

    #[test]
    fn personalized_pagerank_adapter_preserves_two_cycle_closed_form_and_seed_identity() {
        let mut graph = DiGraph::<&str, ()>::new();
        let left = graph.add_node("left");
        let right = graph.add_node("right");
        graph.add_edge(left, right, ());
        graph.add_edge(right, left, ());
        let seeds = HashMap::from([(left, 1.0)]);

        let result = personalized_pagerank(
            &graph,
            &seeds,
            PageRankOptions {
                damping: 0.5,
                max_iterations: 1_000,
                tolerance: 1.0e-12,
            },
        )
        .expect("two-cycle seed and options are valid");
        assert!(result.converged);
        assert!((result.scores[0].1 - 2.0 / 3.0).abs() <= 1.0e-12);
        assert!((result.scores[1].1 - 1.0 / 3.0).abs() <= 1.0e-12);
        assert_eq!(result.scores[0].0, left);
        assert_eq!(result.scores[1].0, right);

        let outside = HashMap::from([(NodeIndex::new(99), 1.0)]);
        assert!(matches!(
            personalized_pagerank(&graph, &outside, PageRankOptions::default()),
            Err(NodeCentralityError::SeedOutsideGraph { node: 99, .. })
        ));
        let invalid = HashMap::from([(left, -1.0)]);
        assert!(matches!(
            personalized_pagerank(&graph, &invalid, PageRankOptions::default()),
            Err(NodeCentralityError::Analysis { .. })
        ));
    }

    #[test]
    fn pagerank_adapter_preserves_uniform_cycle_empty_and_invalid_option_boundaries() {
        let mut cycle = DiGraph::<&str, ()>::new();
        let nodes: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|name| cycle.add_node(name))
            .collect();
        cycle.add_edge(nodes[0], nodes[1], ());
        cycle.add_edge(nodes[1], nodes[2], ());
        cycle.add_edge(nodes[2], nodes[0], ());

        let result = pagerank(
            &cycle,
            PageRankOptions {
                damping: 0.85,
                max_iterations: 100,
                tolerance: 1.0e-12,
            },
        )
        .expect("cycle projection is valid");
        assert!(result.converged);
        assert_eq!(result.iterations, 1);
        assert_eq!(result.scores.len(), 3);
        for (position, &(node, score)) in result.scores.iter().enumerate() {
            assert_eq!(node, nodes[position]);
            assert!((score - 1.0 / 3.0).abs() <= f64::EPSILON);
        }

        let empty = DiGraph::<(), ()>::new();
        let empty_result = pagerank(&empty, PageRankOptions::default())
            .expect("empty projection has a defined PageRank");
        assert!(empty_result.scores.is_empty());
        assert_eq!(empty_result.iterations, 0);
        assert!(empty_result.converged);

        let invalid = pagerank(
            &cycle,
            PageRankOptions {
                damping: 1.01,
                ..PageRankOptions::default()
            },
        )
        .expect("invalid numerical options produce an explicit non-converged result");
        assert_eq!(invalid.iterations, 0);
        assert!(!invalid.converged);
        assert_eq!(
            invalid.scores,
            vec![
                (nodes[0], 1.0 / 3.0),
                (nodes[1], 1.0 / 3.0),
                (nodes[2], 1.0 / 3.0)
            ]
        );
    }

    #[test]
    fn iterative_centrality_adapters_preserve_identity_symmetry_and_convergence() {
        let mut path = DiGraph::<&str, f64>::new();
        let left = path.add_node("left");
        let middle = path.add_node("middle");
        let right = path.add_node("right");
        path.add_edge(left, middle, 1.0);
        path.add_edge(middle, right, 1.0);
        let iterations = IterationOptions {
            max_iterations: 1_000,
            tolerance: 1.0e-12,
        };

        let eigen = eigenvector_centrality(&path, |weight| *weight, iterations)
            .expect("finite path projection");
        assert!(eigen.converged);
        assert_eq!(eigen.scores[0].0, left);
        assert_eq!(eigen.scores[1].0, middle);
        assert_eq!(eigen.scores[2].0, right);
        assert!((eigen.scores[0].1 - 0.5).abs() <= 1.0e-10);
        assert!((eigen.scores[1].1 - 2.0_f64.sqrt().recip()).abs() <= 1.0e-10);
        assert!((eigen.scores[2].1 - 0.5).abs() <= 1.0e-10);

        let katz = katz_centrality(
            &path,
            |weight| *weight,
            KatzOptions {
                alpha: 0.1,
                beta: 1.0,
                max_iterations: 1_000,
                tolerance: 1.0e-12,
            },
        )
        .expect("convergent Katz path");
        assert!(katz.converged);
        assert!((katz.scores[0].1 - katz.scores[2].1).abs() <= f64::EPSILON);
        assert!(katz.scores[1].1 > katz.scores[0].1);

        let divergent = katz_centrality(
            &path,
            |weight| *weight,
            KatzOptions {
                alpha: 1.0,
                ..KatzOptions::default()
            },
        )
        .expect("invalid numerical options remain an aligned result");
        assert!(!divergent.converged);
        assert_eq!(divergent.iterations, 0);

        let mut cycle = DiGraph::<(), ()>::new();
        let cycle_nodes: Vec<_> = (0..4).map(|_| cycle.add_node(())).collect();
        for index in 0..cycle_nodes.len() {
            cycle.add_edge(
                cycle_nodes[index],
                cycle_nodes[(index + 1) % cycle_nodes.len()],
                (),
            );
        }
        let reverse = reverse_pagerank(&cycle, PageRankOptions::default())
            .expect("uniform reverse PageRank cycle");
        assert!(reverse.converged);
        assert_eq!(reverse.iterations, 1);
        assert_eq!(
            reverse.scores,
            cycle_nodes
                .into_iter()
                .map(|node| (node, 0.25))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn betweenness_adapter_preserves_directed_path_closed_form_and_budget_failure() {
        let mut path = DiGraph::<&str, ()>::new();
        let nodes: Vec<_> = ["source", "left", "right", "sink"]
            .into_iter()
            .map(|name| path.add_node(name))
            .collect();
        for edge in nodes.windows(2) {
            path.add_edge(edge[0], edge[1], ());
        }

        let result = betweenness_centrality(&path, BetweennessOptions::default())
            .expect("four-node path fits the default Brandes budget");
        assert!(result.converged);
        assert_eq!(result.iterations, nodes.len());
        assert_eq!(
            result.scores,
            vec![
                (nodes[0], 0.0),
                (nodes[1], 1.0 / 3.0),
                (nodes[2], 1.0 / 3.0),
                (nodes[3], 0.0),
            ]
        );

        let error = betweenness_centrality(
            &path,
            BetweennessOptions {
                normalized: true,
                max_work: 0,
            },
        )
        .expect_err("non-empty traversal must respect a zero work budget");
        assert!(matches!(
            error,
            NodeCentralityError::Analysis {
                source: AnalysisError::BudgetExceeded {
                    analysis: "betweenness",
                    unit: "edge visits",
                    cap: 0,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn betweenness_adapter_is_stack_safe_on_a_deep_directed_path() {
        std::thread::Builder::new()
            .name("deep-libcpg-brandes-adapter".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: usize = 2_048;
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..NODE_COUNT).map(|_| graph.add_node(())).collect();
                for edge in nodes.windows(2) {
                    graph.add_edge(edge[0], edge[1], ());
                }
                let result = betweenness_centrality(&graph, BetweennessOptions::default())
                    .expect("deep path fits the default Brandes budget");
                assert_eq!(result.scores.len(), NODE_COUNT);
                assert_eq!(result.iterations, NODE_COUNT);
                assert!(result.converged);
                assert!(result.scores.iter().all(|(_, score)| score.is_finite()));
            })
            .expect("small-stack Brandes test thread")
            .join()
            .expect("adapter and libcpg Brandes remain stack safe");
    }

    #[test]
    fn node_centrality_remapping_rejects_every_malformed_result_shape() {
        const ANALYSIS: &str = "personalized_pagerank";
        let kind = CentralityKind::PersonalizedPageRank;
        let back_map = [NodeIndex::new(8), NodeIndex::new(3)];
        assert!(matches!(
            remap_node_centrality(
                ANALYSIS,
                kind,
                &node_centrality(CentralityKind::PageRank, vec![], vec![]),
                &back_map,
            ),
            Err(NodeCentralityError::UnexpectedKind { .. })
        ));
        assert!(matches!(
            remap_node_centrality(
                ANALYSIS,
                kind,
                &node_centrality(kind, vec![NodeId::new(0)], vec![1.0]),
                &back_map,
            ),
            Err(NodeCentralityError::Misaligned { .. })
        ));
        assert!(matches!(
            remap_node_centrality(
                ANALYSIS,
                kind,
                &node_centrality(kind, vec![NodeId::new(0), NodeId::new(7)], vec![0.5, 0.5],),
                &back_map,
            ),
            Err(NodeCentralityError::UnknownNode { node: 7, .. })
        ));
        assert!(matches!(
            remap_node_centrality(
                ANALYSIS,
                kind,
                &node_centrality(kind, vec![NodeId::new(0), NodeId::new(0)], vec![0.5, 0.5],),
                &back_map,
            ),
            Err(NodeCentralityError::DuplicateNode { node: 0, .. })
        ));
        assert!(matches!(
            remap_node_centrality(
                ANALYSIS,
                kind,
                &node_centrality(
                    kind,
                    vec![NodeId::new(0), NodeId::new(1)],
                    vec![0.5, f64::INFINITY],
                ),
                &back_map,
            ),
            Err(NodeCentralityError::NonFiniteScore { node: 1, score, .. })
                if score.is_infinite()
        ));
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

        #[test]
        fn louvain_adapter_is_repeatable_permutation_invariant_and_byte_stable(
            node_count in 1usize..10,
            edge_specs in vec((0usize..10, 0usize..10, 1u8..=5), 0..48),
            resolution in 0.25f64..2.5,
        ) {
            use crate::graph::types::{EdgeType, EdgeWeight};

            let edges = edge_specs
                .into_iter()
                .filter(|&(source, target, _)| source < node_count && target < node_count)
                .collect::<Vec<_>>();
            let build = |ordered: &[(usize, usize, u8)]| {
                let mut graph = DiGraph::<(), EdgeWeight>::new();
                let nodes: Vec<_> = (0..node_count).map(|_| graph.add_node(())).collect();
                for &(source, target, weight) in ordered {
                    graph.add_edge(
                        nodes[source],
                        nodes[target],
                        EdgeWeight {
                            edge_type: EdgeType::Import,
                            weight: f64::from(weight),
                        },
                    );
                }
                graph
            };
            let forward = build(&edges);
            let mut reversed_edges = edges.clone();
            reversed_edges.reverse();
            let reversed = build(&reversed_edges);

            let first = louvain_communities(&forward, resolution)
                .expect("generated weights and resolution are valid");
            let repeated = louvain_communities(&forward, resolution)
                .expect("repeated generated run is valid");
            let permuted = louvain_communities(&reversed, resolution)
                .expect("edge-order permutation is valid");
            prop_assert_eq!(&first, &repeated);
            prop_assert_eq!(&first, &permuted);
            prop_assert_eq!(
                first.communities.keys().copied().collect::<Vec<_>>(),
                forward.node_indices().collect::<Vec<_>>(),
            );
            let distinct = first.communities.values().copied().collect::<BTreeSet<_>>();
            prop_assert_eq!(distinct, (0..first.num_communities).collect());

            let bytes = |assignment: &ProjectedCommunityAssignment| {
                serde_json::to_vec(&(
                    assignment
                        .communities
                        .iter()
                        .map(|(node, community)| (node.index(), *community))
                        .collect::<Vec<_>>(),
                    assignment.num_communities,
                    assignment.modularity,
                ))
                .expect("deterministic projection tuple is serializable")
            };
            prop_assert_eq!(bytes(&first), bytes(&repeated));
            prop_assert_eq!(bytes(&first), bytes(&permuted));
        }

        #[test]
        fn k_truss_adapter_is_repeatable_permutation_invariant_and_byte_stable(
            node_count in 0usize..10,
            edge_specs in vec((0usize..10, 0usize..10), 0..48),
        ) {
            let edges = edge_specs
                .into_iter()
                .filter(|&(source, target)| source < node_count && target < node_count)
                .collect::<Vec<_>>();
            let build = |ordered: &[(usize, usize)]| {
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..node_count).map(|_| graph.add_node(())).collect();
                for &(source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(&edges);
            let mut reversed_edges = edges.clone();
            reversed_edges.reverse();
            let reversed = build(&reversed_edges);

            let first = k_truss_decomposition(&forward)
                .expect("generated graph is below libcpg's simple-edge cap");
            let repeated = k_truss_decomposition(&forward)
                .expect("repeated generated graph remains bounded");
            let permuted = k_truss_decomposition(&reversed)
                .expect("edge-order permutation remains bounded");
            prop_assert_eq!(&first, &repeated);
            prop_assert_eq!(&first, &permuted);

            let expected_edges = edges
                .iter()
                .filter(|(source, target)| source != target)
                .map(|&(source, target)| {
                    canonical_node_pair(NodeIndex::new(source), NodeIndex::new(target))
                })
                .collect::<BTreeSet<_>>();
            prop_assert_eq!(
                first.edge_trussness.keys().copied().collect::<BTreeSet<_>>(),
                expected_edges,
            );
            prop_assert!(first.edge_trussness.values().all(|&value| value >= 2));
            prop_assert_eq!(
                first.max_truss,
                first.edge_trussness.values().copied().max().unwrap_or(0),
            );

            let bytes = |decomposition: &ProjectedKTrussDecomposition| {
                serde_json::to_vec(&(
                    decomposition
                        .edge_trussness
                        .iter()
                        .map(|((source, target), trussness)| {
                            (source.index(), target.index(), *trussness)
                        })
                        .collect::<Vec<_>>(),
                    decomposition.max_truss,
                ))
                .expect("deterministic k-truss projection tuple is serializable")
            };
            prop_assert_eq!(bytes(&first), bytes(&repeated));
            prop_assert_eq!(bytes(&first), bytes(&permuted));
        }

        #[test]
        fn cycle_adapter_is_repeatable_permutation_invariant_and_byte_stable(
            node_count in 0usize..9,
            max_length in 0usize..9,
            max_cycles in 0usize..33,
            edge_specs in vec((0usize..9, 0usize..9), 0..64),
        ) {
            let edges = edge_specs
                .into_iter()
                .filter(|&(source, target)| source < node_count && target < node_count)
                .collect::<Vec<_>>();
            let build = |ordered: &[(usize, usize)]| {
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..node_count).map(|_| graph.add_node(())).collect();
                for &(source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(&edges);
            let mut reversed_edges = edges.clone();
            reversed_edges.reverse();
            let reversed = build(&reversed_edges);
            let options = CycleOptions {
                max_length,
                max_cycles,
            };

            let first = simple_cycles(&forward, &options)
                .expect("generated graph has a well-formed projection");
            let repeated = simple_cycles(&forward, &options)
                .expect("repeated generated graph remains well formed");
            let permuted = simple_cycles(&reversed, &options)
                .expect("edge-order permutation remains well formed");
            prop_assert_eq!(&first, &repeated);
            prop_assert_eq!(&first, &permuted);

            prop_assert_eq!(first.max_length, max_length.min(libcpg::MAX_CYCLE_LENGTH));
            prop_assert_eq!(first.max_cycles, max_cycles.min(libcpg::MAX_SIMPLE_CYCLES));
            prop_assert!(first.cycles.len() <= first.max_cycles);
            for cycle in first.cycles.iter().chain(first.first_dropped_cycle.iter()) {
                prop_assert!(!cycle.is_empty());
                prop_assert!(cycle.len() <= first.max_length);
                prop_assert_eq!(
                    cycle.first().map(|node| node.index()),
                    cycle.iter().map(|node| node.index()).min(),
                );
                prop_assert_eq!(
                    cycle.iter().copied().collect::<BTreeSet<_>>().len(),
                    cycle.len(),
                );
                for position in 0..cycle.len() {
                    prop_assert!(forward.contains_edge(
                        cycle[position],
                        cycle[(position + 1) % cycle.len()],
                    ));
                }
            }
            if first.truncated {
                prop_assert_eq!(first.cycles.len(), first.max_cycles);
                prop_assert_eq!(first.dropped_cycles, 1);
                prop_assert!(first.first_dropped_cycle.is_some());
            } else {
                prop_assert_eq!(first.dropped_cycles, 0);
                prop_assert!(first.first_dropped_cycle.is_none());
            }

            let bytes = |cycles: &ProjectedCycleSet| {
                serde_json::to_vec(&(
                    cycles
                        .cycles
                        .iter()
                        .map(|cycle| cycle.iter().map(|node| node.index()).collect::<Vec<_>>())
                        .collect::<Vec<_>>(),
                    cycles.max_length,
                    cycles.max_cycles,
                    cycles.truncated,
                    cycles.dropped_cycles,
                    cycles
                        .first_dropped_cycle
                        .as_ref()
                        .map(|cycle| cycle.iter().map(|node| node.index()).collect::<Vec<_>>()),
                ))
                .expect("deterministic cycle projection tuple is serializable")
            };
            prop_assert_eq!(bytes(&first), bytes(&repeated));
            prop_assert_eq!(bytes(&first), bytes(&permuted));
        }

        #[test]
        fn motif_adapter_matches_libcpg_and_is_permutation_invariant_and_byte_stable(
            node_count in 0usize..=8,
            edge_specs in vec((0usize..8, 0usize..8), 0..64),
        ) {
            let edges = edge_specs
                .into_iter()
                .filter(|&(source, target)| source < node_count && target < node_count)
                .collect::<Vec<_>>();
            let build = |ordered: &[(usize, usize)]| {
                let mut graph = DiGraph::<(), ()>::new();
                let nodes: Vec<_> = (0..node_count).map(|_| graph.add_node(())).collect();
                for &(source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(&edges);
            let mut reversed_edges = edges.clone();
            reversed_edges.reverse();
            let reversed = build(&reversed_edges);

            let first = motif_census(&forward, &MotifOptions::default())
                .expect("generated graph fits both motif budgets");
            let repeated = motif_census(&forward, &MotifOptions::default())
                .expect("repeated generated graph remains bounded");
            let permuted = motif_census(&reversed, &MotifOptions::default())
                .expect("edge-order permutation remains bounded");
            prop_assert_eq!(&first, &repeated);
            prop_assert_eq!(&first, &permuted);
            prop_assert_eq!(first.triads.iter().sum::<u64>(), binomial(node_count, 3));

            let (projection, _) = to_projection(&forward, |_| 1.0);
            let direct = libcpg::motif_census(&projection, &MotifOptions::default())
                .expect("adapter projection is a valid direct libcpg input");
            prop_assert_eq!(&first, &direct);

            let bytes = |census: &ProjectedMotifCensus| {
                serde_json::to_vec(&(census.triads, census.graphlets_4))
                    .expect("fixed-array motif result is serializable")
            };
            prop_assert_eq!(bytes(&first), bytes(&repeated));
            prop_assert_eq!(bytes(&first), bytes(&permuted));
        }

        #[test]
        fn adapter_is_deterministic_and_preserves_generated_graphs(
            node_count in 0usize..32,
            edge_specs in vec((0usize..32, 0usize..32, -1_000i16..=1_000), 0..128),
        ) {
            let mut canonical = BTreeMap::new();
            if node_count > 0 {
                for (source, target, weight) in edge_specs {
                    canonical.insert((source % node_count, target % node_count), weight);
                }
            }

            let mut forward = DiGraph::<usize, i16>::new();
            let forward_nodes: Vec<_> =
                (0..node_count).map(|node| forward.add_node(node)).collect();
            for (&(source, target), &weight) in &canonical {
                forward.add_edge(forward_nodes[source], forward_nodes[target], weight);
            }

            let mut reversed = DiGraph::<usize, i16>::new();
            let reversed_nodes: Vec<_> =
                (0..node_count).map(|node| reversed.add_node(node)).collect();
            for (&(source, target), &weight) in canonical.iter().rev() {
                reversed.add_edge(reversed_nodes[source], reversed_nodes[target], weight);
            }

            let (first, first_back_map) = to_projection(&forward, |edge| f64::from(*edge));
            let (repeated, repeated_back_map) =
                to_projection(&forward, |edge| f64::from(*edge));
            let (permuted, permuted_back_map) =
                to_projection(&reversed, |edge| f64::from(*edge));
            let expected_edges: Vec<_> = canonical
                .iter()
                .map(|(&(source, target), &weight)| {
                    (
                        u32::try_from(source).expect("generated source fits u32"),
                        u32::try_from(target).expect("generated target fits u32"),
                        f64::from(weight),
                    )
                })
                .collect();

            prop_assert_eq!(first_back_map.as_slice(), forward.node_indices().collect::<Vec<_>>());
            prop_assert_eq!(&repeated_back_map, &first_back_map);
            prop_assert_eq!(permuted_back_map.as_slice(), reversed.node_indices().collect::<Vec<_>>());
            prop_assert_eq!(&first, &repeated);
            prop_assert_eq!(&first, &permuted);
            prop_assert_eq!(projection_edges(&first), expected_edges);
            prop_assert!(first.is_well_formed());

            for metric in [DistanceCentrality::Harmonic, DistanceCentrality::Closeness] {
                let mapped = distance_centrality(&forward, metric, CentralityBudget::default())
                    .expect("generated graph fits the default traversal budget");
                let direct = match metric {
                    DistanceCentrality::Harmonic => {
                        libcpg::harmonic_centrality(&first, CentralityBudget::default())
                    }
                    DistanceCentrality::Closeness => {
                        libcpg::closeness_centrality(&first, CentralityBudget::default())
                    }
                }
                .expect("generated projection fits the default traversal budget");
                prop_assert_eq!(mapped.len(), node_count);
                for (dense, &node) in first_back_map.iter().enumerate() {
                    prop_assert_eq!(mapped[&node], direct.scores[dense]);
                }
            }
        }

        #[test]
        fn dominator_adapter_matches_libcpg_for_generated_graphs_and_edge_orders(
            node_count in 1usize..32,
            root in 0usize..32,
            edge_specs in vec((0usize..32, 0usize..32), 0..128),
        ) {
            let root = root % node_count;
            let canonical: BTreeMap<_, _> = edge_specs
                .into_iter()
                .map(|(source, target)| ((source % node_count, target % node_count), ()))
                .collect();
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, ()>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.keys().copied().collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for (source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                (graph, nodes)
            };
            let (forward, forward_nodes) = build(false);
            let (permuted, permuted_nodes) = build(true);

            let actual = dominator_tree(&forward, forward_nodes[root])
                .expect("generated root belongs to the graph");
            let repeated = dominator_tree(&forward, forward_nodes[root])
                .expect("repeated generated analysis");
            let reordered = dominator_tree(&permuted, permuted_nodes[root])
                .expect("edge-permuted generated analysis");
            prop_assert_eq!(&actual, &repeated);
            prop_assert_eq!(&actual, &reordered);

            let (projection, back_map) = to_projection(&forward, |_| 1.0);
            let direct = libcpg::dominator_tree(
                &projection,
                NodeId::new(u32::try_from(root).expect("generated root fits u32")),
            )
            .expect("generated projection has a valid root");
            let expected = remap_dominator_tree(direct.root, &direct.idom, &back_map)
                .expect("libcpg returns in-domain identifiers");
            prop_assert_eq!(actual, expected);
        }
        #[test]
        fn structural_clone_adapter_matches_libcpg_and_ignores_edge_order(
            node_count in 0usize..32,
            iterations in 0usize..24,
            min_class in 0usize..10,
            edge_specs in vec((0usize..32, 0usize..32), 0..128),
        ) {
            let canonical: BTreeSet<_> = if node_count == 0 {
                BTreeSet::new()
            } else {
                edge_specs
                    .into_iter()
                    .map(|(source, target)| (source % node_count, target % node_count))
                    .collect()
            };
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, ()>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.iter().copied().collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for (source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(false);
            let permuted = build(true);

            let actual = structural_clone_classes(&forward, iterations, min_class)
                .expect("generated projection maps completely");
            let repeated = structural_clone_classes(&forward, iterations, min_class)
                .expect("repeated generated projection maps completely");
            let reordered = structural_clone_classes(&permuted, iterations, min_class)
                .expect("edge-permuted generated projection maps completely");
            prop_assert_eq!(&actual, &repeated);
            prop_assert_eq!(&actual, &reordered);

            let (projection, back_map) = to_projection(&forward, |_| 1.0);
            let direct = libcpg::structural_clone_classes(
                &projection,
                iterations,
                min_class,
            );
            let expected = remap_structural_clone_classes(&direct, &back_map)
                .expect("libcpg returns in-domain unique identifiers");
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn spectral_adapter_matches_libcpg_and_is_edge_order_deterministic(
            node_count in 0usize..24,
            max_iterations in 0usize..40,
            edge_specs in vec((0usize..24, 0usize..24), 0..96),
        ) {
            let canonical: BTreeSet<_> = if node_count == 0 {
                BTreeSet::new()
            } else {
                edge_specs
                    .into_iter()
                    .map(|(source, target)| (source % node_count, target % node_count))
                    .collect()
            };
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, ()>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.iter().copied().collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for (source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(false);
            let permuted = build(true);
            let options = SpectralOptions {
                max_iterations,
                tolerance: 1.0e-9,
            };

            let actual = spectral_analysis(&forward, &options)
                .expect("generated projection and options are valid");
            let repeated = spectral_analysis(&forward, &options)
                .expect("repeated generated spectral analysis");
            let reordered = spectral_analysis(&permuted, &options)
                .expect("edge-permuted generated spectral analysis");
            prop_assert_eq!(&actual, &repeated);
            prop_assert_eq!(&actual, &reordered);

            let (projection, back_map) = to_projection(&forward, |_| 1.0);
            let direct = libcpg::try_algebraic_connectivity(&projection, &options)
                .expect("generated libcpg inputs are valid")
                .as_ref()
                .map(|spectral| remap_spectral(spectral, &back_map))
                .transpose()
                .expect("libcpg returns aligned identifiers");
            prop_assert_eq!(actual, direct);
        }

        #[test]
        fn edge_betweenness_adapter_matches_libcpg_and_is_edge_order_deterministic(
            node_count in 0usize..24,
            edge_specs in vec((0usize..24, 0usize..24), 0..96),
        ) {
            let canonical: BTreeSet<_> = if node_count == 0 {
                BTreeSet::new()
            } else {
                edge_specs
                    .into_iter()
                    .map(|(source, target)| (source % node_count, target % node_count))
                    .collect()
            };
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, ()>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.iter().copied().collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for (source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(false);
            let permuted = build(true);
            let budget = CentralityBudget::default();

            let actual = edge_betweenness(&forward, budget)
                .expect("generated graph is within the default work budget");
            let repeated = edge_betweenness(&forward, budget)
                .expect("repeated generated edge-betweenness analysis");
            let reordered = edge_betweenness(&permuted, budget)
                .expect("edge-permuted generated edge-betweenness analysis");
            prop_assert_eq!(&actual, &repeated);
            prop_assert_eq!(&actual, &reordered);

            let (projection, back_map) = to_projection(&forward, |_| 1.0);
            let direct = libcpg::edge_betweenness(&projection, budget)
                .expect("generated projection is within the default work budget");
            let expected = remap_edge_centrality(&direct, &back_map)
                .expect("libcpg returns canonical in-domain edges");
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn node_betweenness_adapter_matches_libcpg_and_is_edge_order_deterministic(
            node_count in 1usize..24,
            normalized in any::<bool>(),
            edge_specs in vec((0usize..24, 0usize..24), 0..96),
        ) {
            let canonical: BTreeSet<_> = edge_specs
                .into_iter()
                .map(|(source, target)| (source % node_count, target % node_count))
                .collect();
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, ()>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.iter().copied().collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for (source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(false);
            let permuted = build(true);
            let options = BetweennessOptions {
                normalized,
                max_work: u64::MAX,
            };

            let actual = betweenness_centrality(&forward, options)
                .expect("generated Brandes projection");
            let repeated = betweenness_centrality(&forward, options)
                .expect("repeated generated Brandes projection");
            let reordered = betweenness_centrality(&permuted, options)
                .expect("edge-permuted generated Brandes projection");
            prop_assert_eq!(&actual, &repeated);
            prop_assert_eq!(&actual, &reordered);

            let (projection, back_map) = to_projection(&forward, |_| 1.0);
            let direct = remap_node_centrality(
                "betweenness",
                CentralityKind::Betweenness,
                &libcpg::betweenness_centrality(&projection, options)
                    .expect("generated direct libcpg Brandes projection"),
                &back_map,
            )
            .expect("direct libcpg Brandes result remains aligned");
            prop_assert_eq!(actual, direct);
        }

        #[test]
        fn personalized_pagerank_adapter_matches_libcpg_and_is_edge_order_deterministic(
            node_count in 1usize..24,
            primary_seed in 0usize..24,
            seed_specs in vec((0usize..24, 0u16..=1_000), 0..24),
            damping_millis in 0u16..=1_000,
            max_iterations in 0usize..40,
            edge_specs in vec((0usize..24, 0usize..24), 0..96),
        ) {
            let canonical: BTreeSet<_> = edge_specs
                .into_iter()
                .map(|(source, target)| (source % node_count, target % node_count))
                .collect();
            let mut seed_weights: BTreeMap<usize, f64> = seed_specs
                .into_iter()
                .map(|(node, weight)| (node % node_count, f64::from(weight)))
                .collect();
            seed_weights.insert(primary_seed % node_count, 1.0);
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, ()>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.iter().copied().collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for (source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                (graph, nodes)
            };
            let (forward, forward_nodes) = build(false);
            let (permuted, permuted_nodes) = build(true);
            let seeds: HashMap<_, _> = seed_weights
                .iter()
                .map(|(&node, &weight)| (forward_nodes[node], weight))
                .collect();
            let permuted_seeds: HashMap<_, _> = seed_weights
                .iter()
                .map(|(&node, &weight)| (permuted_nodes[node], weight))
                .collect();
            let options = PageRankOptions {
                damping: f64::from(damping_millis) / 1_000.0,
                max_iterations,
                tolerance: 1.0e-9,
            };

            let actual = personalized_pagerank(&forward, &seeds, options)
                .expect("generated seeds and options are valid");
            let repeated = personalized_pagerank(&forward, &seeds, options)
                .expect("repeated generated personalized PageRank");
            let reordered = personalized_pagerank(&permuted, &permuted_seeds, options)
                .expect("edge-permuted generated personalized PageRank");
            prop_assert_eq!(&actual, &repeated);
            prop_assert_eq!(&actual, &reordered);

            let (projection, back_map) = to_projection(&forward, |_| 1.0);
            let projected_seeds: Vec<_> = seed_weights
                .iter()
                .map(|(&node, &weight)| {
                    (
                        NodeId::new(u32::try_from(node).expect("generated node fits u32")),
                        weight,
                    )
                })
                .collect();
            let direct = libcpg::personalized_pagerank(&projection, &projected_seeds, options)
                .expect("generated libcpg seeds and options are valid");
            let expected = remap_node_centrality(
                "personalized_pagerank",
                CentralityKind::PersonalizedPageRank,
                &direct,
                &back_map,
            )
            .expect("libcpg returns finite in-domain node scores");
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn pagerank_adapter_matches_libcpg_with_edge_order_determinism(
            node_count in 1usize..24,
            damping_millis in 0u16..=1_000,
            max_iterations in 0usize..40,
            edge_specs in vec((0usize..24, 0usize..24), 0..96),
        ) {
            let canonical: BTreeSet<_> = edge_specs
                .into_iter()
                .map(|(source, target)| (source % node_count, target % node_count))
                .collect();
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, ()>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.iter().copied().collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for (source, target) in ordered {
                    graph.add_edge(nodes[source], nodes[target], ());
                }
                graph
            };
            let forward = build(false);
            let permuted = build(true);
            let options = PageRankOptions {
                damping: f64::from(damping_millis) / 1_000.0,
                max_iterations,
                tolerance: 1.0e-9,
            };

            let actual = pagerank(&forward, options)
                .expect("generated PageRank projection is valid");
            let repeated = pagerank(&forward, options)
                .expect("repeated generated PageRank projection is valid");
            let reordered = pagerank(&permuted, options)
                .expect("edge-permuted generated PageRank projection is valid");
            prop_assert_eq!(&actual, &repeated);
            prop_assert_eq!(&actual, &reordered);

            let (projection, back_map) = to_projection(&forward, |_| 1.0);
            let direct = libcpg::pagerank(&projection, options);
            let expected = remap_node_centrality(
                "pagerank",
                CentralityKind::PageRank,
                &direct,
                &back_map,
            )
            .expect("libcpg returns finite in-domain PageRank scores");
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn iterative_node_adapters_match_libcpg_and_are_edge_order_deterministic(
            node_count in 1usize..24,
            max_iterations in 0usize..40,
            alpha_millis in 0u16..=100,
            beta_millis in 0u16..=2_000,
            edge_specs in vec((0usize..24, 0usize..24, 0u16..=1_000), 0..96),
        ) {
            let canonical: BTreeMap<_, _> = edge_specs
                .into_iter()
                .map(|(source, target, weight)| {
                    ((source % node_count, target % node_count), f64::from(weight) / 1_000.0)
                })
                .collect();
            let build = |reverse: bool| {
                let mut graph = DiGraph::<usize, f64>::new();
                let nodes: Vec<_> =
                    (0..node_count).map(|node| graph.add_node(node)).collect();
                let edges: Vec<_> = canonical.iter().map(|(&edge, &weight)| (edge, weight)).collect();
                let ordered: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(edges.into_iter().rev())
                } else {
                    Box::new(edges.into_iter())
                };
                for ((source, target), weight) in ordered {
                    graph.add_edge(nodes[source], nodes[target], weight);
                }
                graph
            };
            let forward = build(false);
            let permuted = build(true);
            let iteration_options = IterationOptions {
                max_iterations,
                tolerance: 1.0e-9,
            };
            let page_options = PageRankOptions {
                damping: 0.85,
                max_iterations,
                tolerance: 1.0e-9,
            };
            let katz_options = KatzOptions {
                alpha: f64::from(alpha_millis) / 1_000.0,
                beta: f64::from(beta_millis) / 1_000.0,
                max_iterations,
                tolerance: 1.0e-9,
            };

            let actual_reverse = reverse_pagerank(&forward, page_options)
                .expect("generated reverse PageRank projection");
            let repeated_reverse = reverse_pagerank(&forward, page_options)
                .expect("repeated reverse PageRank projection");
            let reordered_reverse = reverse_pagerank(&permuted, page_options)
                .expect("edge-permuted reverse PageRank projection");
            prop_assert_eq!(&actual_reverse, &repeated_reverse);
            prop_assert_eq!(&actual_reverse, &reordered_reverse);

            let actual_eigen = eigenvector_centrality(&forward, |weight| *weight, iteration_options)
                .expect("generated eigenvector projection");
            let repeated_eigen = eigenvector_centrality(&forward, |weight| *weight, iteration_options)
                .expect("repeated eigenvector projection");
            let reordered_eigen = eigenvector_centrality(&permuted, |weight| *weight, iteration_options)
                .expect("edge-permuted eigenvector projection");
            prop_assert_eq!(&actual_eigen, &repeated_eigen);
            prop_assert_eq!(&actual_eigen, &reordered_eigen);

            let actual_katz = katz_centrality(&forward, |weight| *weight, katz_options)
                .expect("generated Katz projection");
            let repeated_katz = katz_centrality(&forward, |weight| *weight, katz_options)
                .expect("repeated Katz projection");
            let reordered_katz = katz_centrality(&permuted, |weight| *weight, katz_options)
                .expect("edge-permuted Katz projection");
            prop_assert_eq!(&actual_katz, &repeated_katz);
            prop_assert_eq!(&actual_katz, &reordered_katz);

            let (weighted_projection, back_map) = to_projection(&forward, |weight| *weight);
            let expected_eigen = remap_node_centrality(
                "eigenvector",
                CentralityKind::Eigenvector,
                &libcpg::eigenvector_centrality(&weighted_projection, iteration_options),
                &back_map,
            )
            .expect("libcpg returns aligned eigenvector scores");
            let expected_katz = remap_node_centrality(
                "katz",
                CentralityKind::Katz,
                &libcpg::katz_centrality(&weighted_projection, katz_options),
                &back_map,
            )
            .expect("libcpg returns aligned Katz scores");
            prop_assert_eq!(actual_eigen, expected_eigen);
            prop_assert_eq!(actual_katz, expected_katz);

            let (unweighted_projection, back_map) = to_projection(&forward, |_| 1.0);
            let expected_reverse = remap_node_centrality(
                "reverse_pagerank",
                CentralityKind::ReversePageRank,
                &libcpg::reverse_pagerank(&unweighted_projection, page_options),
                &back_map,
            )
            .expect("libcpg returns aligned reverse PageRank scores");
            prop_assert_eq!(actual_reverse, expected_reverse);
        }
    }
}
