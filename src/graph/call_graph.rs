//! Symbol-resolved call graph.
//!
//! Built from `symbol_references` rows where `ref_kind = 'call'`. Each node is
//! a function (one `file_symbols.id`); each edge is a single resolved call
//! (target_symbol_id present) or an unresolved external call (target_symbol_id
//! NULL, `target_raw` carries the unresolved identifier).
//!
//! Persisted via `code_graph_edges` rows with `edge_type = 'call'`. Checked
//! adapters delegate [PageRank](https://doi.org/10.1016/S0169-7552(98)00110-X)
//! directed [Brandes betweenness](https://doi.org/10.1080/0022250X.2001.9990249),
//! and [multi-level Louvain](https://doi.org/10.1088/1742-5468/2008/10/P10008)
//! to libcpg, then remap every dense result to the database symbol identity.
//! These kernels are stack-safe with respect to call depth: they use bounded
//! iteration and explicit heap-allocated work structures rather than recursive
//! graph traversal; Brandes additionally preflights modeled work.

#![allow(dead_code)] // Consumers (taint analysis, dead-code reachability,
// panic-path BFS, feature-envy) land in later phases.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use libcpg::{AnalysisError, BetweennessOptions, PageRankOptions, analysis::k_core_decomposition};
use petgraph::graph::{DiGraph, NodeIndex};
use thiserror::Error;

use crate::graph::algorithms::ParallelBetweennessError;
use crate::graph::libcpg_adapter::{
    CommunityDetectionError, DistanceCentrality, DistanceCentralityError, NodeCentralityError,
    ProjectedNodeCentrality, betweenness_centrality, distance_centrality, louvain_communities,
    pagerank, to_projection,
};
use crate::graph::types::EdgeCost;
use crate::work_pool::pool::WorkPool;

/// Ambiguous bare-name resolution is scored 0.3.  It may be useful as a search
/// hint, but it is not structural evidence and must not alter SCCs,
/// centralities, communities, fan-in, or fan-out.
pub const MIN_STRUCTURAL_CALL_CONFIDENCE: f64 = 0.5;

/// One function node in the call graph.
#[derive(Debug, Clone)]
pub struct FunctionNode {
    pub symbol_id: i64,
    pub file_id: i64,
    pub name: String,
    pub relative_path: String,
    pub language: String,
    /// `true` for methods defined inside `impl`/`class`/`trait` blocks (parent
    /// is a Struct/Class/Trait/Interface symbol).
    pub is_method: bool,
}

/// One edge in the call graph.
#[derive(Debug, Clone, Copy)]
pub struct CallEdge {
    pub weight: f64,
    /// `true` when `target_symbol_id` was Some at construction time. Unresolved
    /// edges (external crates, dynamic dispatch) keep this `false`.
    pub resolved: bool,
}

/// Lets the weighted graph algorithms (Louvain modularity, eigenvector/Katz
/// centrality, Burt constraint) run on the call graph just as they do on the
/// file-level `EdgeWeight` graph.
impl EdgeCost for CallEdge {
    #[inline]
    fn cost(&self) -> f64 {
        self.weight
    }
}

/// One raw edge tuple as read from the database. `source_symbol_id` must be
/// present (enforced by the `cge_call_needs_source_symbol` CHECK); the target
/// pair is optional.
#[derive(Debug, Clone)]
pub struct RawCallEdge {
    pub source_symbol_id: i64,
    pub target_symbol_id: Option<i64>,
    pub target_raw: String,
    pub weight: f64,
}

/// Failure while constructing or analyzing a symbol-resolved call graph.
#[derive(Debug, Error)]
pub enum CallGraphError {
    /// Two function rows claimed the same database symbol identity.
    #[error("call graph contains duplicate function symbol {symbol_id}")]
    DuplicateSymbol {
        /// Repeated `file_symbols.id` value.
        symbol_id: i64,
    },
    /// A call edge's resolution confidence was not a probability.
    #[error(
        "call edge {source_symbol_id} -> {target_symbol_id:?} has invalid resolution confidence {confidence}; expected a finite value in [0, 1]"
    )]
    InvalidConfidence {
        /// Calling symbol identity.
        source_symbol_id: i64,
        /// Resolved callee identity, when present.
        target_symbol_id: Option<i64>,
        /// Invalid confidence value.
        confidence: f64,
    },
    /// A call edge named a source absent from the materialized node set.
    #[error("call edge source symbol {symbol_id} is absent from the function node set")]
    UnknownSource {
        /// Missing source identity.
        symbol_id: i64,
    },
    /// A checked libcpg node-centrality adapter rejected input or output.
    #[error(transparent)]
    NodeCentrality(#[from] NodeCentralityError),
    /// WorkPool orchestration failed before all Brandes sources were reduced.
    #[error(transparent)]
    ParallelBetweenness(#[from] ParallelBetweennessError),
    /// A checked libcpg distance-centrality adapter rejected input or output.
    #[error(transparent)]
    DistanceCentrality(#[from] DistanceCentralityError),
    /// The checked libcpg Louvain adapter rejected input or output.
    #[error(transparent)]
    CommunityDetection(#[from] CommunityDetectionError),
    /// Libcpg rejected the call-graph projection for k-core decomposition.
    #[error("libcpg k-core analysis failed: {source}")]
    KCore {
        /// Structured libcpg failure.
        #[source]
        source: AnalysisError,
    },
    /// A graph analysis omitted one of the call graph's nodes.
    #[error("{analysis} omitted call-graph symbol {symbol_id}")]
    MissingScore {
        /// Analysis whose output was incomplete.
        analysis: &'static str,
        /// Symbol without an output value.
        symbol_id: i64,
    },
    /// A graph analysis returned too many or too few node scores.
    #[error("{analysis} returned {actual} scores for {expected} call-graph nodes")]
    MisalignedScores {
        /// Analysis whose output cardinality was invalid.
        analysis: &'static str,
        /// Number of function nodes in the call graph.
        expected: usize,
        /// Number of scores returned by the analysis.
        actual: usize,
    },
    /// A fixed-point analysis exhausted its iteration bound.
    #[error("{analysis} did not converge within {iterations} iterations")]
    NotConverged {
        /// Iterative analysis that failed to converge.
        analysis: &'static str,
        /// Completed iterations.
        iterations: usize,
    },
}

/// Petgraph wrapper plus a `symbol_id → NodeIndex` lookup table for fast
/// fan_in / fan_out queries keyed on database id.
pub struct CallGraph {
    pub graph: DiGraph<FunctionNode, CallEdge>,
    pub symbol_to_node: HashMap<i64, NodeIndex>,
}

impl CallGraph {
    /// Construct from the materialized function nodes and raw call edges.
    ///
    /// Unresolved calls, cross-project callees, and resolved non-function
    /// targets have no node in this per-project function projection and remain
    /// outside its structural edges. Source identities and confidence values
    /// are checked; duplicate nodes and query drift fail explicitly.
    pub fn build(
        nodes: Vec<FunctionNode>,
        edges: Vec<RawCallEdge>,
    ) -> Result<Self, CallGraphError> {
        let mut graph: DiGraph<FunctionNode, CallEdge> = DiGraph::new();
        let mut symbol_to_node: HashMap<i64, NodeIndex> = HashMap::with_capacity(nodes.len());
        for node in nodes {
            let id = node.symbol_id;
            if symbol_to_node.contains_key(&id) {
                return Err(CallGraphError::DuplicateSymbol { symbol_id: id });
            }
            let idx = graph.add_node(node);
            symbol_to_node.insert(id, idx);
        }
        for edge in edges {
            if !edge.weight.is_finite() || !(0.0..=1.0).contains(&edge.weight) {
                return Err(CallGraphError::InvalidConfidence {
                    source_symbol_id: edge.source_symbol_id,
                    target_symbol_id: edge.target_symbol_id,
                    confidence: edge.weight,
                });
            }
            let &source = symbol_to_node.get(&edge.source_symbol_id).ok_or(
                CallGraphError::UnknownSource {
                    symbol_id: edge.source_symbol_id,
                },
            )?;
            let Some(target_symbol_id) = edge.target_symbol_id else {
                continue;
            };
            let Some(&target) = symbol_to_node.get(&target_symbol_id) else {
                continue;
            };
            if edge.weight >= MIN_STRUCTURAL_CALL_CONFIDENCE {
                graph.add_edge(
                    source,
                    target,
                    CallEdge {
                        weight: edge.weight,
                        resolved: true,
                    },
                );
            }
        }
        Ok(CallGraph {
            graph,
            symbol_to_node,
        })
    }

    /// Number of outgoing resolved edges per function (by symbol_id).
    pub fn fan_out_per_function(&self) -> HashMap<i64, u32> {
        let mut out: HashMap<i64, u32> = HashMap::with_capacity(self.graph.node_count());
        for (sym_id, &node_idx) in &self.symbol_to_node {
            let n = self
                .graph
                .neighbors_directed(node_idx, petgraph::Direction::Outgoing)
                .count() as u32;
            out.insert(*sym_id, n);
        }
        out
    }

    /// Number of incoming resolved edges per function (by symbol_id).
    pub fn fan_in_per_function(&self) -> HashMap<i64, u32> {
        let mut out: HashMap<i64, u32> = HashMap::with_capacity(self.graph.node_count());
        for (sym_id, &node_idx) in &self.symbol_to_node {
            let n = self
                .graph
                .neighbors_directed(node_idx, petgraph::Direction::Incoming)
                .count() as u32;
            out.insert(*sym_id, n);
        }
        out
    }

    /// Tarjan strongly-connected components. SCCs of size ≥ 2 indicate mutual
    /// recursion; single-node SCCs with a self-loop indicate direct recursion.
    pub fn sccs(&self) -> Vec<Vec<NodeIndex>> {
        petgraph::algo::tarjan_scc(&self.graph)
    }

    /// Number of nodes (functions) in the graph.
    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    /// Number of resolved call edges.
    pub fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    /// Remap a `NodeIndex`-keyed result onto `symbol_id` — the database id the
    /// rest of the system speaks. Built by inverting `symbol_to_node`; O(n).
    fn remap<V: Copy>(
        &self,
        analysis: &'static str,
        scores: &HashMap<NodeIndex, V>,
    ) -> Result<HashMap<i64, V>, CallGraphError> {
        if scores.len() != self.graph.node_count() {
            return Err(CallGraphError::MisalignedScores {
                analysis,
                expected: self.graph.node_count(),
                actual: scores.len(),
            });
        }
        let mut out: HashMap<i64, V> = HashMap::with_capacity(self.symbol_to_node.len());
        for (&sym_id, &node_idx) in &self.symbol_to_node {
            let &value = scores.get(&node_idx).ok_or(CallGraphError::MissingScore {
                analysis,
                symbol_id: sym_id,
            })?;
            out.insert(sym_id, value);
        }
        Ok(out)
    }

    fn remap_projected(
        &self,
        centrality: ProjectedNodeCentrality,
    ) -> Result<HashMap<i64, f64>, CallGraphError> {
        let scores = centrality.scores.into_iter().collect();
        self.remap("libcpg centrality", &scores)
    }

    /// PageRank over the resolved call graph, keyed by `symbol_id`. Identifies
    /// the load-bearing *functions* of execution (distinct from file PageRank:
    /// a hub file may hold many trivial functions).
    pub fn pagerank(&self, options: PageRankOptions) -> Result<HashMap<i64, f64>, CallGraphError> {
        let centrality = pagerank(&self.graph, options)?;
        if !centrality.converged {
            return Err(CallGraphError::NotConverged {
                analysis: "pagerank",
                iterations: centrality.iterations,
            });
        }
        self.remap_projected(centrality)
    }

    /// Brandes betweenness centrality over the call graph, keyed by `symbol_id`.
    /// Uses the parallel WorkPool path when `work_pool` is supplied (O(V·E), so
    /// callers gate by node count on large graphs).
    pub fn betweenness(
        &self,
        work_pool: Option<&Arc<WorkPool>>,
    ) -> Result<HashMap<i64, f64>, CallGraphError> {
        match work_pool {
            Some(wp) => {
                let scores = crate::graph::algorithms::betweenness_centrality_parallel(
                    &self.graph,
                    wp,
                    BetweennessOptions::default(),
                    None,
                )?;
                self.remap("parallel betweenness", &scores)
            }
            None => {
                let centrality =
                    betweenness_centrality(&self.graph, BetweennessOptions::default())?;
                self.remap_projected(centrality)
            }
        }
    }

    /// Louvain community assignment over the call graph. Returns
    /// `(symbol_id -> community_id, modularity Q)` — the natural functional
    /// clusters, independent of file/module boundaries.
    pub fn louvain(&self, resolution: f64) -> Result<(BTreeMap<i64, usize>, f64), CallGraphError> {
        let result = louvain_communities(&self.graph, resolution)?;
        if result.communities.len() != self.graph.node_count() {
            return Err(CallGraphError::MisalignedScores {
                analysis: "louvain",
                expected: self.graph.node_count(),
                actual: result.communities.len(),
            });
        }
        let mut communities = BTreeMap::new();
        for (&symbol_id, &node) in &self.symbol_to_node {
            let community =
                result
                    .communities
                    .get(&node)
                    .copied()
                    .ok_or(CallGraphError::MissingScore {
                        analysis: "louvain",
                        symbol_id,
                    })?;
            communities.insert(symbol_id, community);
        }
        Ok((communities, result.modularity))
    }

    /// K-core coreness over the call graph, keyed by `symbol_id` — functions in
    /// the densely interconnected execution core (hard to remove/refactor).
    pub fn kcore(&self) -> Result<HashMap<i64, u32>, CallGraphError> {
        let (projection, back_map) = to_projection(&self.graph, |_| 1.0);
        let decomposition =
            k_core_decomposition(&projection).map_err(|source| CallGraphError::KCore { source })?;
        let scores = back_map
            .into_iter()
            .zip(decomposition.coreness)
            .collect::<HashMap<_, _>>();
        self.remap("k-core", &scores)
    }

    /// Harmonic centrality over the call graph, keyed by `symbol_id`.
    ///
    /// Returns an explicit error if libcpg's default all-sources traversal
    /// budget is exceeded.
    pub fn harmonic(&self) -> Result<HashMap<i64, f64>, CallGraphError> {
        let scores = distance_centrality(
            &self.graph,
            DistanceCentrality::Harmonic,
            libcpg::CentralityBudget::default(),
        )?;
        self.remap("harmonic", &scores)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(sym_id: i64, name: &str) -> FunctionNode {
        FunctionNode {
            symbol_id: sym_id,
            file_id: 1,
            name: name.to_string(),
            relative_path: format!("src/{}.rs", name),
            language: "rust".into(),
            is_method: false,
        }
    }

    fn edge(src: i64, tgt: Option<i64>) -> RawCallEdge {
        RawCallEdge {
            source_symbol_id: src,
            target_symbol_id: tgt,
            target_raw: "x".into(),
            weight: 1.0,
        }
    }

    fn graph(nodes: Vec<FunctionNode>, edges: Vec<RawCallEdge>) -> CallGraph {
        CallGraph::build(nodes, edges).expect("valid call-graph fixture")
    }

    #[test]
    fn build_empty_graph() {
        let g = graph(vec![], vec![]);
        assert_eq!(g.node_count(), 0);
        assert_eq!(g.edge_count(), 0);
    }

    #[test]
    fn build_assigns_node_indices() {
        let g = graph(vec![node(1, "a"), node(2, "b")], vec![edge(1, Some(2))]);
        assert_eq!(g.node_count(), 2);
        assert_eq!(g.edge_count(), 1);
        assert!(g.symbol_to_node.contains_key(&1));
        assert!(g.symbol_to_node.contains_key(&2));
    }

    #[test]
    fn unresolved_edges_are_skipped() {
        let g = graph(vec![node(1, "a"), node(2, "b")], vec![edge(1, None)]);
        assert_eq!(g.node_count(), 2);
        assert_eq!(g.edge_count(), 0);
    }

    #[test]
    fn ambiguous_name_edges_do_not_change_graph_topology() {
        let mut ambiguous = edge(1, Some(2));
        ambiguous.weight = 0.3;
        let g = graph(vec![node(1, "get"), node(2, "get")], vec![ambiguous]);
        assert_eq!(g.edge_count(), 0);
    }

    #[test]
    fn construction_rejects_unknown_sources_duplicate_nodes_and_nonfinite_confidence() {
        assert!(matches!(
            CallGraph::build(vec![node(2, "b")], vec![edge(99, Some(2))]),
            Err(CallGraphError::UnknownSource { symbol_id: 99 })
        ));
        assert!(matches!(
            CallGraph::build(vec![node(1, "a"), node(1, "duplicate")], vec![]),
            Err(CallGraphError::DuplicateSymbol { symbol_id: 1 })
        ));
        let mut nonfinite = edge(1, None);
        nonfinite.weight = f64::NAN;
        assert!(matches!(
            CallGraph::build(vec![node(1, "a")], vec![nonfinite]),
            Err(CallGraphError::InvalidConfidence { .. })
        ));
    }

    #[test]
    fn resolved_external_targets_remain_outside_the_project_projection() {
        let graph = CallGraph::build(vec![node(1, "local")], vec![edge(1, Some(99))])
            .expect("cross-project target is valid non-structural evidence");
        assert_eq!(graph.node_count(), 1);
        assert_eq!(graph.edge_count(), 0);
    }

    #[test]
    fn fan_out_counts_resolved_edges() {
        let g = graph(
            vec![node(1, "a"), node(2, "b"), node(3, "c")],
            vec![edge(1, Some(2)), edge(1, Some(3))],
        );
        let fo = g.fan_out_per_function();
        assert_eq!(fo.get(&1).copied(), Some(2));
        assert_eq!(fo.get(&2).copied(), Some(0));
    }

    #[test]
    fn fan_in_counts_incoming() {
        let g = graph(
            vec![node(1, "a"), node(2, "b"), node(3, "c")],
            vec![edge(1, Some(3)), edge(2, Some(3))],
        );
        let fi = g.fan_in_per_function();
        assert_eq!(fi.get(&3).copied(), Some(2));
        assert_eq!(fi.get(&1).copied(), Some(0));
    }

    #[test]
    fn sccs_detect_mutual_recursion() {
        // a → b → a
        let g = graph(
            vec![node(1, "a"), node(2, "b")],
            vec![edge(1, Some(2)), edge(2, Some(1))],
        );
        let sccs = g.sccs();
        assert!(sccs.iter().any(|c| c.len() == 2));
    }

    #[test]
    fn sccs_separate_acyclic_chain() {
        // a → b → c (no cycles)
        let g = graph(
            vec![node(1, "a"), node(2, "b"), node(3, "c")],
            vec![edge(1, Some(2)), edge(2, Some(3))],
        );
        let sccs = g.sccs();
        // All SCCs are singletons.
        assert!(sccs.iter().all(|c| c.len() == 1));
        assert_eq!(sccs.len(), 3);
    }

    #[test]
    fn kcore_maps_dense_projection_results_back_to_symbol_ids() {
        // The first three functions form a triangle (2-core); the fourth is a
        // leaf (1-core). Non-contiguous symbol identifiers ensure the wrapper
        // is exercising the adapter back-map rather than dense identifiers.
        let graph = graph(
            vec![
                node(41, "parse"),
                node(7, "analyze"),
                node(103, "emit"),
                node(9001, "leaf"),
            ],
            vec![
                edge(41, Some(7)),
                edge(7, Some(103)),
                edge(103, Some(41)),
                edge(41, Some(9001)),
            ],
        );

        assert_eq!(
            graph.kcore().expect("valid k-core projection"),
            HashMap::from([(41, 2), (7, 2), (103, 2), (9001, 1)])
        );
    }

    #[test]
    fn generic_algorithms_run_on_call_graph() {
        // a → b → c → a (3-cycle) plus a → c. Exercises the genericized
        // algorithm library (Phase 1.1) on DiGraph<FunctionNode, CallEdge>.
        let g = graph(
            vec![node(1, "a"), node(2, "b"), node(3, "c")],
            vec![
                edge(1, Some(2)),
                edge(2, Some(3)),
                edge(3, Some(1)),
                edge(1, Some(3)),
            ],
        );

        // PageRank: symbol_id-keyed, covers every node, conserves probability.
        let pr = g
            .pagerank(PageRankOptions::default())
            .expect("convergent call-graph PageRank");
        assert_eq!(pr.len(), 3);
        assert!(pr.contains_key(&1) && pr.contains_key(&2) && pr.contains_key(&3));
        let total: f64 = pr.values().sum();
        assert!((total - 1.0).abs() < 1e-4, "pagerank sum = {}", total);

        // Louvain: every node assigned a community, modularity finite.
        let (comm, q) = g.louvain(1.0).expect("complete Louvain partition");
        assert_eq!(comm.len(), 3);
        assert!(q.is_finite());

        // k-core + harmonic: symbol_id-keyed, cover every node.
        assert_eq!(g.kcore().expect("valid k-core projection").len(), 3);
        assert_eq!(g.harmonic().expect("small call graph").len(), 3);

        // Sequential Brandes betweenness: non-negative for every node.
        for (&sym, &v) in &g
            .betweenness(None)
            .expect("call graph fits the default Brandes budget")
        {
            assert!(v >= 0.0, "negative betweenness for symbol {}", sym);
        }
    }
}
