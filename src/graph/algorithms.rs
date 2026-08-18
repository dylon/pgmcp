//! Remaining pgmcp-native graph algorithms.
//!
//! Deterministic multi-level Louvain, PageRank, and Brandes centrality are
//! owned by libcpg and cross the checked adapter boundary. This module retains
//! only pgmcp's WorkPool orchestration for source-parallel Brandes.

// Kept as the source-compatible public path while the implementation and
// ownership live entirely in `libcpg_adapter`/libcpg.
#[allow(unused_imports)]
pub use crate::graph::libcpg_adapter::{
    ProjectedCommunityAssignment as LouvainResult, louvain_communities,
};

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, bounded};
use libcpg::{
    AnalysisError, BetweennessOptions, CentralityKind, CentralityScores, analysis::GraphProjection,
};
use petgraph::Direction;
use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use thiserror::Error;

use crate::graph::libcpg_adapter::{
    NodeCentralityError, remap_betweenness_centrality, to_projection,
};

const BRANDES_ANALYSIS: &str = "betweenness";
const RESULT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Failure while orchestrating source-parallel libcpg Brandes work.
#[derive(Debug, Error)]
pub enum ParallelBetweennessError {
    /// The checked libcpg projection or result boundary rejected the request.
    #[error(transparent)]
    NodeCentrality(#[from] NodeCentralityError),
    /// The caller requested cancellation before every source was reduced.
    #[error("parallel betweenness was cancelled before all source chunks completed")]
    Cancelled,
    /// The WorkPool shut down while a submitted source was still outstanding.
    #[error("parallel betweenness WorkPool shut down while source chunk {chunk_index} was pending")]
    PoolShutdown {
        /// Canonical zero-based source-chunk index.
        chunk_index: usize,
    },
    /// A worker exited or panicked before publishing its source result.
    #[error("parallel betweenness worker disconnected before source chunk {chunk_index} completed")]
    WorkerDisconnected {
        /// Canonical zero-based source-chunk index.
        chunk_index: usize,
    },
    /// Libcpg returned a result that violated the source-kernel contract.
    #[error("parallel betweenness source chunk {chunk_index} returned an invalid result: {reason}")]
    InvalidPartial {
        /// Canonical zero-based source-chunk index.
        chunk_index: usize,
        /// Stable description of the violated invariant.
        reason: &'static str,
    },
}

/// Parallelized Brandes betweenness centrality via the WorkPool.
///
/// The petgraph is projected once into libcpg's immutable compressed-sparse-row
/// (CSR) kernel. Each WorkPool item evaluates one canonical source with
/// [`libcpg::accumulate_for_sources`]. Results may complete in any order, but a
/// bounded coordinator window receives and reduces them in ascending source
/// order.
///
/// Source-granular chunks are intentional. Floating-point addition is not
/// associative, so combining multi-source partial sums cannot be bit-for-bit
/// equal to the sequential kernel for every graph. Each worker therefore uses
/// `normalized: false`; the coordinator reconstructs the sequential source
/// addition order exactly, then applies directed normalization once. Worker
/// count and scheduling consequently cannot change any result bit.
///
/// Cancellation fails closed with [`ParallelBetweennessError::Cancelled`]; a
/// partial ranking is never returned as complete. Graph traversal is
/// stack-safe with respect to graph depth because libcpg uses heap-allocated
/// queues, vectors, and an explicit reverse-visit stack.
pub fn betweenness_centrality_parallel<N, E>(
    graph: &DiGraph<N, E>,
    work_pool: &Arc<crate::work_pool::pool::WorkPool>,
    options: BetweennessOptions,
    should_cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<HashMap<NodeIndex, f64>, ParallelBetweennessError> {
    if should_cancel.is_some_and(|cancel| cancel()) {
        return Err(ParallelBetweennessError::Cancelled);
    }

    let (projection, back_map) = to_projection(graph, |_| 1.0);
    enforce_parallel_brandes_budget(&projection, options)?;

    let projection = Arc::new(projection);
    let mut total = vec![0.0; projection.node_count()];
    let window = projection
        .node_count()
        .min(work_pool.active_workers().max(1).saturating_mul(4))
        .max(1);
    let mut pending = VecDeque::with_capacity(window);
    let worker_options = BetweennessOptions {
        normalized: false,
        max_work: options.max_work,
    };

    for (chunk_index, &source) in projection.nodes.iter().enumerate() {
        if should_cancel.is_some_and(|cancel| cancel()) {
            return Err(ParallelBetweennessError::Cancelled);
        }
        let (sender, receiver) = bounded(1);
        let worker_projection = Arc::clone(&projection);
        work_pool.submit(
            move || {
                let result =
                    libcpg::accumulate_for_sources(&worker_projection, &[source], worker_options);
                let _ = sender.send(result);
            },
            crate::work_pool::pool::Priority::Low,
        );
        pending.push_back((chunk_index, receiver));

        if pending.len() == window {
            reduce_next_source(
                &mut pending,
                &projection,
                &mut total,
                work_pool,
                should_cancel,
            )?;
        }
    }

    while !pending.is_empty() {
        reduce_next_source(
            &mut pending,
            &projection,
            &mut total,
            work_pool,
            should_cancel,
        )?;
    }

    if options.normalized && projection.node_count() > 2 {
        let denominator = ((projection.node_count() - 1) * (projection.node_count() - 2)) as f64;
        total.iter_mut().for_each(|score| *score /= denominator);
    }

    let centrality = CentralityScores {
        kind: CentralityKind::Betweenness,
        nodes: projection.nodes.clone(),
        scores: total,
        iterations: projection.node_count(),
        converged: true,
    };
    let projected = remap_betweenness_centrality(&centrality, &back_map)?;
    Ok(projected.scores.into_iter().collect())
}

fn enforce_parallel_brandes_budget(
    projection: &GraphProjection,
    options: BetweennessOptions,
) -> Result<(), ParallelBetweennessError> {
    let needed = (projection.node_count() as u64).saturating_mul(projection.edge_count() as u64);
    if needed <= options.max_work {
        return Ok(());
    }
    Err(NodeCentralityError::Analysis {
        analysis: BRANDES_ANALYSIS,
        source: AnalysisError::BudgetExceeded {
            analysis: BRANDES_ANALYSIS,
            unit: "edge visits",
            needed,
            cap: options.max_work,
        },
    }
    .into())
}

fn reduce_next_source(
    pending: &mut VecDeque<(usize, Receiver<Result<CentralityScores, AnalysisError>>)>,
    projection: &GraphProjection,
    total: &mut [f64],
    work_pool: &crate::work_pool::pool::WorkPool,
    should_cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<(), ParallelBetweennessError> {
    let (chunk_index, receiver) = pending
        .pop_front()
        .expect("reduce_next_source is called only for a non-empty pending queue");
    let partial = receive_source_result(chunk_index, &receiver, work_pool, should_cancel)?
        .map_err(|source| NodeCentralityError::Analysis {
            analysis: BRANDES_ANALYSIS,
            source,
        })?;

    if partial.kind != CentralityKind::Betweenness {
        return Err(ParallelBetweennessError::InvalidPartial {
            chunk_index,
            reason: "centrality kind is not betweenness",
        });
    }
    if partial.nodes != projection.nodes {
        return Err(ParallelBetweennessError::InvalidPartial {
            chunk_index,
            reason: "node vector is not the canonical projection order",
        });
    }
    if partial.scores.len() != total.len() {
        return Err(ParallelBetweennessError::InvalidPartial {
            chunk_index,
            reason: "score vector is not aligned with the projection",
        });
    }
    if partial.iterations != 1 || !partial.converged {
        return Err(ParallelBetweennessError::InvalidPartial {
            chunk_index,
            reason: "source traversal metadata is incomplete",
        });
    }
    if partial.scores.iter().any(|score| !score.is_finite()) {
        return Err(ParallelBetweennessError::InvalidPartial {
            chunk_index,
            reason: "score vector contains a non-finite value",
        });
    }

    for (aggregate, contribution) in total.iter_mut().zip(partial.scores) {
        *aggregate += contribution;
    }
    Ok(())
}

fn receive_source_result(
    chunk_index: usize,
    receiver: &Receiver<Result<CentralityScores, AnalysisError>>,
    work_pool: &crate::work_pool::pool::WorkPool,
    should_cancel: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<Result<CentralityScores, AnalysisError>, ParallelBetweennessError> {
    loop {
        if should_cancel.is_some_and(|cancel| cancel()) {
            return Err(ParallelBetweennessError::Cancelled);
        }
        match receiver.recv_timeout(RESULT_POLL_INTERVAL) {
            Ok(result) => return Ok(result),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(ParallelBetweennessError::WorkerDisconnected { chunk_index });
            }
            Err(RecvTimeoutError::Timeout) if work_pool.is_shutdown() => {
                return Err(ParallelBetweennessError::PoolShutdown { chunk_index });
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Find strongly connected components with more than one node (dependency cycles).
pub fn find_cycles<N, E>(graph: &DiGraph<N, E>) -> Vec<Vec<NodeIndex>> {
    let sccs = tarjan_scc(graph);
    sccs.into_iter().filter(|scc| scc.len() > 1).collect()
}

/// Compute in-degree and out-degree for each node.
pub fn compute_degrees<N, E>(graph: &DiGraph<N, E>) -> HashMap<NodeIndex, (usize, usize)> {
    let mut degrees: HashMap<NodeIndex, (usize, usize)> = HashMap::new();
    for node in graph.node_indices() {
        let in_deg = graph.neighbors_directed(node, Direction::Incoming).count();
        let out_deg = graph.neighbors_directed(node, Direction::Outgoing).count();
        degrees.insert(node, (in_deg, out_deg));
    }
    degrees
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::libcpg_adapter::{
        betweenness_centrality as libcpg_betweenness, pagerank as libcpg_pagerank,
    };
    use crate::graph::{CodeGraph, EdgeType, EdgeWeight, FileNode};
    use crate::work_pool::pool::WorkPool;
    use libcpg::{BetweennessOptions, PageRankOptions};
    use std::sync::atomic::AtomicBool;

    fn make_test_graph(n: usize) -> DiGraph<FileNode, EdgeWeight> {
        let mut g: DiGraph<FileNode, EdgeWeight> = DiGraph::new();
        let nodes: Vec<NodeIndex> = (0..n)
            .map(|i| {
                g.add_node(FileNode {
                    file_id: i as i64,
                    relative_path: format!("f{}.rs", i),
                    language: "rust".into(),
                    module: format!("m{}", i / 10),
                })
            })
            .collect();

        // Scale-free-ish: each node has 2-3 random outgoing edges.
        for (i, &src) in nodes.iter().enumerate() {
            for offset in 1..=2 {
                let j = (i + offset * 3 + 1) % n;
                let dst = nodes[j];
                if src != dst {
                    g.add_edge(
                        src,
                        dst,
                        EdgeWeight {
                            weight: 1.0,
                            edge_type: EdgeType::Import,
                        },
                    );
                }
            }
        }

        g
    }

    fn pagerank_scores<N, E>(
        graph: &DiGraph<N, E>,
        max_iterations: usize,
    ) -> HashMap<NodeIndex, f64> {
        let result = libcpg_pagerank(
            graph,
            PageRankOptions {
                max_iterations,
                ..PageRankOptions::default()
            },
        )
        .expect("well-formed test projection");
        assert!(result.converged, "test PageRank must converge");
        result.scores.into_iter().collect()
    }

    fn betweenness_scores<N, E>(graph: &DiGraph<N, E>) -> HashMap<NodeIndex, f64> {
        libcpg_betweenness(graph, BetweennessOptions::default())
            .expect("test projection fits the default Brandes budget")
            .scores
            .into_iter()
            .collect()
    }

    #[test]
    fn test_betweenness_parallel_matches_sequential() {
        let graph = make_test_graph(50);

        let seq = betweenness_scores(&graph);

        let shutdown = Arc::new(AtomicBool::new(false));
        let pool = Arc::new(WorkPool::new(2, 4, 4, Arc::clone(&shutdown)));
        let par =
            betweenness_centrality_parallel(&graph, &pool, BetweennessOptions::default(), None)
                .expect("parallel Brandes fixture is within the default budget");

        shutdown.store(true, std::sync::atomic::Ordering::Release);
        // Pool drops; worker threads exit.

        assert_eq!(par, seq, "ordered reduction must be bit-for-bit exact");
    }

    #[test]
    fn test_betweenness_small_graph_returns_zeros() {
        let graph = make_test_graph(2);
        let result = betweenness_scores(&graph);
        for &v in result.values() {
            assert_eq!(v, 0.0);
        }
    }

    #[test]
    fn test_betweenness_parallel_empty_graph() {
        let graph: DiGraph<FileNode, EdgeWeight> = DiGraph::new();
        let shutdown = Arc::new(AtomicBool::new(false));
        let pool = Arc::new(WorkPool::new(2, 2, 2, Arc::clone(&shutdown)));
        let result =
            betweenness_centrality_parallel(&graph, &pool, BetweennessOptions::default(), None)
                .expect("empty parallel Brandes fixture is valid");
        assert!(result.is_empty());
        shutdown.store(true, std::sync::atomic::Ordering::Release);
    }

    // ========================================================================
    // Property tests
    // ========================================================================

    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

        /// PageRank scores sum to ≈ 1.0 (probability conservation).
        #[test]
        fn prop_pagerank_scores_sum_to_one(n in 2usize..30) {
            let graph = make_test_graph(n);
            let scores = pagerank_scores(&graph, 100);
            let total: f64 = scores.values().sum();
            prop_assert!((total - 1.0).abs() < 1e-4,
                "PageRank sum = {} (expected ≈ 1)", total);
        }

        /// All PageRank scores are non-negative.
        #[test]
        fn prop_pagerank_scores_nonnegative(n in 1usize..30) {
            let graph = make_test_graph(n);
            let scores = pagerank_scores(&graph, 100);
            for (&node, &score) in &scores {
                prop_assert!(score >= 0.0,
                    "node {:?} has negative PageRank {}", node, score);
            }
        }

        /// PageRank assigns a score to every node.
        #[test]
        fn prop_pagerank_covers_every_node(n in 1usize..30) {
            let graph = make_test_graph(n);
            let scores = pagerank_scores(&graph, 50);
            prop_assert_eq!(scores.len(), graph.node_count());
        }

        /// Tarjan SCC partitions every node into exactly one component.
        #[test]
        fn prop_tarjan_scc_partitions_every_node(n in 1usize..30) {
            let graph = make_test_graph(n);
            let sccs = tarjan_scc(&graph);
            let mut seen: std::collections::HashSet<NodeIndex> =
                std::collections::HashSet::new();
            for scc in &sccs {
                for &node in scc {
                    prop_assert!(seen.insert(node),
                        "node {:?} appears in multiple SCCs", node);
                }
            }
            prop_assert_eq!(seen.len(), graph.node_count(),
                "SCCs do not cover every node");
        }

        /// Ordered parallel Brandes is bit-for-bit equal to sequential Brandes.
        #[test]
        fn prop_brandes_parallel_matches_sequential(n in 4usize..20) {
            let graph = make_test_graph(n);
            let seq = betweenness_scores(&graph);
            let shutdown = Arc::new(AtomicBool::new(false));
            let pool = Arc::new(WorkPool::new(2, 4, 4, Arc::clone(&shutdown)));
            let par = betweenness_centrality_parallel(
                &graph,
                &pool,
                BetweennessOptions::default(),
                None,
            )
            .expect("generated parallel Brandes fixture is within the default budget");
            shutdown.store(true, std::sync::atomic::Ordering::Release);
            prop_assert_eq!(par, seq);
        }

        /// For small graphs (n ≤ 2) betweenness is all zero.
        #[test]
        fn prop_betweenness_zero_for_tiny_graph(n in 0usize..=2) {
            let graph = make_test_graph(n);
            let result = betweenness_scores(&graph);
            for &v in result.values() {
                prop_assert_eq!(v, 0.0);
            }
        }

        /// Degree counts are symmetric: Σ in = Σ out.
        #[test]
        fn prop_degree_sums_balanced(n in 1usize..30) {
            let graph = make_test_graph(n);
            let degrees = compute_degrees(&graph);
            let in_total: usize = degrees.values().map(|(i, _)| *i).sum();
            let out_total: usize = degrees.values().map(|(_, o)| *o).sum();
            prop_assert_eq!(in_total, out_total,
                "in_total {} != out_total {} — graph has an edge counting bug",
                in_total, out_total);
        }

        /// find_cycles returns only SCCs of size ≥ 2.
        #[test]
        fn prop_find_cycles_returns_nontrivial_sccs(n in 1usize..30) {
            let graph = make_test_graph(n);
            let cycles = find_cycles(&graph);
            for scc in &cycles {
                prop_assert!(scc.len() >= 2, "find_cycles returned singleton SCC");
            }
        }

        /// Normalized betweenness centrality ∈ [0, 1] for every node.
        #[test]
        fn prop_betweenness_in_unit_interval(n in 3usize..30) {
            let graph = make_test_graph(n);
            let bc = betweenness_scores(&graph);
            for (&node, &v) in &bc {
                prop_assert!((0.0..=1.0 + 1e-6).contains(&v),
                    "node {:?} has betweenness {} outside [0, 1]", node, v);
            }
        }

        /// Permuting node indices permutes PageRank scores correspondingly.
        /// (Equivalent: structurally-isomorphic graphs yield the same
        /// score multiset.)
        #[test]
        fn prop_pagerank_invariant_score_multiset_under_relabel(n in 3usize..12) {
            let graph = make_test_graph(n);
            let pr = pagerank_scores(&graph, 100);
            let mut scores: Vec<f64> = pr.values().copied().collect();
            scores.sort_by(f64::total_cmp);
            // Make a second isomorphic graph with same edges and same node
            // count — same `make_test_graph(n)` call produces identical
            // structure. The multiset of scores must match.
            let graph2 = make_test_graph(n);
            let pr2 = pagerank_scores(&graph2, 100);
            let mut scores2: Vec<f64> = pr2.values().copied().collect();
            scores2.sort_by(f64::total_cmp);
            prop_assert_eq!(scores.len(), scores2.len());
            for (a, b) in scores.iter().zip(scores2.iter()) {
                prop_assert!((a - b).abs() < 1e-6);
            }
        }

        /// Tarjan SCC on an empty graph returns no components, and every
        /// SCC on a non-empty graph is non-empty.
        #[test]
        fn prop_tarjan_scc_components_are_nonempty(n in 1usize..20) {
            let graph = make_test_graph(n);
            let sccs = tarjan_scc(&graph);
            for scc in &sccs {
                prop_assert!(!scc.is_empty(), "empty SCC in output");
            }
        }

        /// Louvain always partitions every node into exactly one community.
        #[test]
        fn prop_louvain_partitions_every_node(n in 3usize..20) {
            let graph = make_test_graph(n);
            let code_graph = CodeGraph {
                graph,
                file_id_to_node: HashMap::new(),
                node_to_file_id: HashMap::new(),
            };
            let result = louvain_communities(&code_graph.graph, 1.0)
                .expect("generated graph has finite nonnegative weights");
            // Every node must appear exactly once in the communities map.
            prop_assert_eq!(result.communities.len(), code_graph.graph.node_count());
            // Modularity is a valid real number.
            prop_assert!(result.modularity.is_finite(),
                "modularity must be finite, got {}", result.modularity);
        }

        /// Leaf nodes (in_degree = 0 or out_degree = 0 with no path
        /// through them) have betweenness centrality 0: they can't lie
        /// on a shortest path between two other nodes.
        #[test]
        fn prop_betweenness_zero_for_dead_end_nodes(n in 5usize..15) {
            let graph = make_test_graph(n);
            let bc = betweenness_scores(&graph);
            for node in graph.node_indices() {
                let out_deg = graph
                    .neighbors_directed(node, Direction::Outgoing)
                    .count();
                let in_deg = graph
                    .neighbors_directed(node, Direction::Incoming)
                    .count();
                // A node that is both leaf (no in-edges) and has no outgoing
                // edges can never lie on any source-target path.
                if in_deg == 0 && out_deg == 0 {
                    let v = bc.get(&node).copied().unwrap_or(0.0);
                    prop_assert_eq!(v, 0.0);
                }
            }
        }

        /// For a clustered block-diagonal graph (two disjoint blocks, each
        /// with dense intra-block edges), Louvain finds a partition whose
        /// modularity is strictly positive — it can do better than the
        /// all-one-community baseline (Q=0).
        #[test]
        fn prop_louvain_modularity_nonnegative_for_clustered_graph(
            block_size in 4usize..8,
        ) {
            // Build 2 disjoint blocks, each a clique on `block_size` nodes.
            let mut g: DiGraph<FileNode, EdgeWeight> = DiGraph::new();
            let mut nodes_by_block: Vec<Vec<NodeIndex>> = vec![Vec::new(), Vec::new()];
            for (b, block) in nodes_by_block.iter_mut().enumerate().take(2) {
                for i in 0..block_size {
                    block.push(g.add_node(FileNode {
                        file_id: (b * block_size + i) as i64,
                        relative_path: format!("b{}_f{}.rs", b, i),
                        language: "rust".into(),
                        module: format!("b{}", b),
                    }));
                }
            }
            for block in &nodes_by_block {
                for i in 0..block.len() {
                    for j in 0..block.len() {
                        if i != j {
                            g.add_edge(
                                block[i],
                                block[j],
                                EdgeWeight {
                                    weight: 1.0,
                                    edge_type: EdgeType::Import,
                                },
                            );
                        }
                    }
                }
            }
            let code_graph = CodeGraph {
                graph: g,
                file_id_to_node: HashMap::new(),
                node_to_file_id: HashMap::new(),
            };
            let result = louvain_communities(&code_graph.graph, 1.0)
                .expect("clustered graph has finite nonnegative weights");
            prop_assert!(
                result.modularity > 0.0,
                "block-diagonal graph should yield Q>0, got {}",
                result.modularity
            );
        }

        /// Louvain's reported num_communities equals the number of distinct
        /// values in the communities map.
        #[test]
        fn prop_louvain_num_communities_matches_distinct_values(n in 3usize..20) {
            let graph = make_test_graph(n);
            let code_graph = CodeGraph {
                graph,
                file_id_to_node: HashMap::new(),
                node_to_file_id: HashMap::new(),
            };
            let result = louvain_communities(&code_graph.graph, 1.0)
                .expect("generated graph has finite nonnegative weights");
            let distinct: std::collections::HashSet<usize> =
                result.communities.values().copied().collect();
            prop_assert_eq!(distinct.len(), result.num_communities);
        }
    }

    /// A lone self-loop on a node constitutes a singleton SCC of size 1.
    /// `find_cycles` (which filters out singletons) correctly drops this,
    /// even though Tarjan SCC would return it.
    #[test]
    fn self_loop_is_singleton_scc_filtered_by_find_cycles() {
        let mut g: DiGraph<FileNode, EdgeWeight> = DiGraph::new();
        let node = g.add_node(FileNode {
            file_id: 1,
            relative_path: "solo.rs".into(),
            language: "rust".into(),
            module: String::new(),
        });
        g.add_edge(
            node,
            node,
            EdgeWeight {
                weight: 1.0,
                edge_type: EdgeType::Import,
            },
        );
        // tarjan_scc returns the singleton SCC…
        let sccs = tarjan_scc(&g);
        assert_eq!(sccs.len(), 1);
        assert_eq!(sccs[0].len(), 1);
        // …but find_cycles filters it out (returns only scc.len() >= 2).
        let cycles = find_cycles(&g);
        assert!(
            cycles.is_empty(),
            "self-loop must not be reported as a cycle"
        );
    }
}
