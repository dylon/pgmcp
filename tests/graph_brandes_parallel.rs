//! Integration tests for ordered source-parallel Brandes betweenness.
//!
//! The oracle is libcpg's all-source sequential kernel. Equality is exact: the
//! WorkPool path must preserve every result bit across worker counts, schedules,
//! generated topologies, and repeated executions.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use libcpg::{AnalysisError, BetweennessOptions};
use petgraph::graph::DiGraph;
use pgmcp::graph::algorithms::{ParallelBetweennessError, betweenness_centrality_parallel};
use pgmcp::graph::libcpg_adapter::{NodeCentralityError, betweenness_centrality};
use pgmcp::graph::{EdgeType, EdgeWeight, FileNode};
use pgmcp::work_pool::pool::WorkPool;
use proptest::prelude::*;

/// Build a small directed graph of N nodes connected as a ring +
/// random "shortcut" edges, which gives Brandes a non-trivial set of
/// shortest paths to enumerate.
fn build_test_graph(n: usize, shortcut_seed: u64) -> DiGraph<FileNode, EdgeWeight> {
    let mut graph = DiGraph::<FileNode, EdgeWeight>::new();
    let nodes: Vec<_> = (0..n)
        .map(|i| {
            graph.add_node(FileNode {
                file_id: i as i64,
                relative_path: format!("f{i}.rs"),
                language: "rust".into(),
                module: "src".into(),
            })
        })
        .collect();

    // Ring of forward edges.
    for i in 0..n {
        let src = nodes[i];
        let dst = nodes[(i + 1) % n];
        graph.add_edge(
            src,
            dst,
            EdgeWeight {
                edge_type: EdgeType::Import,
                weight: 1.0,
            },
        );
    }

    // Deterministic "shortcut" edges via a linear-congruential RNG so
    // the test is reproducible without pulling in `rand`.
    let mut s = shortcut_seed.wrapping_add(1);
    let shortcut_count = n.saturating_mul(2);
    for _ in 0..shortcut_count {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let i = (s >> 33) as usize % n;
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = (s >> 33) as usize % n;
        if i != j {
            graph.add_edge(
                nodes[i],
                nodes[j],
                EdgeWeight {
                    edge_type: EdgeType::Import,
                    weight: 1.0,
                },
            );
        }
    }

    graph
}

fn sequential_scores(
    graph: &DiGraph<FileNode, EdgeWeight>,
) -> HashMap<petgraph::graph::NodeIndex, f64> {
    sequential_scores_with_options(graph, BetweennessOptions::default())
}

fn sequential_scores_with_options(
    graph: &DiGraph<FileNode, EdgeWeight>,
    options: BetweennessOptions,
) -> HashMap<petgraph::graph::NodeIndex, f64> {
    betweenness_centrality(graph, options)
        .expect("generated graph fits libcpg's default Brandes budget")
        .scores
        .into_iter()
        .collect()
}

fn parallel_scores(
    graph: &DiGraph<FileNode, EdgeWeight>,
    workers: usize,
) -> Result<HashMap<petgraph::graph::NodeIndex, f64>, ParallelBetweennessError> {
    parallel_scores_with_options(graph, workers, BetweennessOptions::default())
}

fn parallel_scores_with_options(
    graph: &DiGraph<FileNode, EdgeWeight>,
    workers: usize,
    options: BetweennessOptions,
) -> Result<HashMap<petgraph::graph::NodeIndex, f64>, ParallelBetweennessError> {
    let shutdown = Arc::new(AtomicBool::new(false));
    let pool = Arc::new(WorkPool::new(
        workers,
        workers,
        workers,
        Arc::clone(&shutdown),
    ));
    let result = betweenness_centrality_parallel(graph, &pool, options, None);
    pool.shutdown_and_join();
    result
}

#[test]
fn parallel_is_exact_across_worker_counts_and_sequential_oracle() {
    let graph = build_test_graph(40, 42);
    let sequential = sequential_scores(&graph);

    for workers in [1, 2, 3, 4] {
        let first = parallel_scores(&graph, workers)
            .expect("parallel Brandes fixture is within the default budget");
        let repeated = parallel_scores(&graph, workers)
            .expect("repeated parallel Brandes fixture is within the default budget");
        assert_eq!(first, sequential, "{workers}-worker result changed a bit");
        assert_eq!(repeated, first, "{workers}-worker repeat changed a bit");
    }
}

#[test]
fn parallel_handles_trivial_graphs_without_panic() {
    let shutdown = Arc::new(AtomicBool::new(false));
    let pool = Arc::new(WorkPool::new(1, 2, 2, Arc::clone(&shutdown)));

    // n == 0: empty graph -> empty map.
    let g0 = DiGraph::<FileNode, EdgeWeight>::new();
    let r0 = betweenness_centrality_parallel(&g0, &pool, BetweennessOptions::default(), None)
        .expect("empty parallel Brandes fixture is valid");
    assert!(r0.is_empty(), "empty graph yields empty centrality");

    // n == 2: degenerate (n-1)*(n-2) == 0; both methods short-circuit.
    let mut g2 = DiGraph::<FileNode, EdgeWeight>::new();
    let a = g2.add_node(FileNode {
        file_id: 1,
        relative_path: "a.rs".into(),
        language: "rust".into(),
        module: "src".into(),
    });
    let b = g2.add_node(FileNode {
        file_id: 2,
        relative_path: "b.rs".into(),
        language: "rust".into(),
        module: "src".into(),
    });
    g2.add_edge(
        a,
        b,
        EdgeWeight {
            edge_type: EdgeType::Import,
            weight: 1.0,
        },
    );
    let r2 = betweenness_centrality_parallel(&g2, &pool, BetweennessOptions::default(), None)
        .expect("two-node parallel Brandes fixture is within the default budget");
    assert_eq!(r2.len(), 2, "two-node graph yields entries for both nodes");
    for v in r2.values() {
        assert_eq!(*v, 0.0, "trivial graph centrality must be exactly 0.0");
    }

    shutdown.store(true, std::sync::atomic::Ordering::Release);
}

#[test]
fn cancellation_fails_closed_without_a_partial_ranking() {
    let graph = build_test_graph(16, 7);
    let shutdown = Arc::new(AtomicBool::new(false));
    let pool = Arc::new(WorkPool::new(1, 2, 2, Arc::clone(&shutdown)));
    let cancel = || true;
    let error = betweenness_centrality_parallel(
        &graph,
        &pool,
        BetweennessOptions::default(),
        Some(&cancel),
    )
    .expect_err("pre-cancelled Brandes must not return a partial ranking");
    assert!(matches!(error, ParallelBetweennessError::Cancelled));
    pool.shutdown_and_join();
}

#[test]
fn all_source_budget_is_rejected_before_any_worker_runs() {
    let graph = build_test_graph(12, 19);
    let shutdown = Arc::new(AtomicBool::new(false));
    let pool = Arc::new(WorkPool::new(2, 2, 2, Arc::clone(&shutdown)));
    let error = betweenness_centrality_parallel(
        &graph,
        &pool,
        BetweennessOptions {
            normalized: true,
            max_work: 0,
        },
        None,
    )
    .expect_err("a nonempty graph cannot fit a zero edge-visit budget");
    assert!(matches!(
        error,
        ParallelBetweennessError::NodeCentrality(NodeCentralityError::Analysis {
            source: AnalysisError::BudgetExceeded {
                analysis: "betweenness",
                unit: "edge visits",
                cap: 0,
                ..
            },
            ..
        })
    ));
    assert_eq!(
        pool.tasks_completed(),
        0,
        "budget rejection must occur before task submission"
    );
    pool.shutdown_and_join();
}

#[test]
fn coordinator_and_adapter_are_safe_on_a_64_kib_stack() {
    std::thread::Builder::new()
        .name("small-stack-ordered-brandes".into())
        .stack_size(64 * 1024)
        .spawn(|| {
            let graph = build_test_graph(96, 0x5eed);
            let sequential = sequential_scores(&graph);
            let parallel = parallel_scores(&graph, 4)
                .expect("small-stack graph fits the default Brandes budget");
            assert_eq!(parallel, sequential);
        })
        .expect("spawn small-stack ordered Brandes test thread")
        .join()
        .expect("ordered Brandes must not overflow a 64 KiB coordinator stack");
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    #[test]
    fn generated_graphs_are_exact_for_every_worker_count(
        node_count in 3usize..28,
        shortcut_seed in any::<u64>(),
        workers in 1usize..5,
        normalized in any::<bool>(),
    ) {
        let graph = build_test_graph(node_count, shortcut_seed);
        let options = BetweennessOptions {
            normalized,
            ..BetweennessOptions::default()
        };
        let sequential = sequential_scores_with_options(&graph, options);
        let parallel = parallel_scores_with_options(&graph, workers, options)
            .expect("generated parallel Brandes fixture is within the default budget");
        prop_assert_eq!(parallel, sequential);
    }
}
