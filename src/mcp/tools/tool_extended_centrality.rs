//! Real-time centrality over file-import or function-call graphs.
//!
//! The tool exposes [Bonacich eigenvector centrality](https://doi.org/10.1086/228631),
//! [Katz centrality](https://doi.org/10.1007/BF02289026), harmonic and closeness
//! distance centrality, and reverse
//! [PageRank](https://doi.org/10.1016/S0169-7552(98)00110-X). Libcpg owns every
//! numerical kernel; this module validates the closed metric vocabulary,
//! projects pgmcp graph identities, rejects non-converged iterative results,
//! and applies deterministic presentation ordering.
//!
//! All kernels are stack-safe with respect to graph depth: fixed-point methods
//! use bounded array iteration, while distance methods use explicit
//! heap-allocated queues subject to a modeled-work budget.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use petgraph::graph::{DiGraph, NodeIndex};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::db::queries;
use crate::graph::call_graph::{CallGraph, FunctionNode, RawCallEdge};
use crate::graph::libcpg_adapter::{
    DistanceCentrality, ProjectedNodeCentrality, distance_centrality, eigenvector_centrality,
    katz_centrality, reverse_pagerank,
};
use crate::graph::types::EdgeCost;
use crate::mcp::server::ExtendedCentralityParams;
use crate::mcp::tools::fix_helpers::load_import_graph;
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err, project_id_or_err};

const ITERATION_OPTIONS: libcpg::IterationOptions = libcpg::IterationOptions {
    max_iterations: 100,
    tolerance: 1.0e-6,
};

const PAGERANK_OPTIONS: libcpg::PageRankOptions = libcpg::PageRankOptions {
    damping: 0.85,
    max_iterations: 100,
    tolerance: 1.0e-6,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Metric {
    Eigenvector,
    Katz,
    Harmonic,
    Closeness,
    ReversePageRank,
}

impl Metric {
    fn parse(value: &str) -> Result<Self, McpError> {
        match value {
            "eigenvector" => Ok(Self::Eigenvector),
            "katz" => Ok(Self::Katz),
            "harmonic" => Ok(Self::Harmonic),
            "closeness" => Ok(Self::Closeness),
            "reverse_pagerank" => Ok(Self::ReversePageRank),
            _ => Err(McpError::invalid_params(
                "metric must be one of: eigenvector, katz, harmonic, closeness, reverse_pagerank",
                None,
            )),
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Eigenvector => "eigenvector",
            Self::Katz => "katz",
            Self::Harmonic => "harmonic",
            Self::Closeness => "closeness",
            Self::ReversePageRank => "reverse_pagerank",
        }
    }

    const fn guidance(self) -> &'static str {
        match self {
            Self::Eigenvector => {
                "Eigenvector centrality (Bonacich): importance proportional to the importance of neighbours — finds nodes embedded among other important nodes, not just high-degree ones."
            }
            Self::Katz => {
                "Katz centrality: eigenvector-style influence with an attenuated walk sum plus a base term, robust on directed/acyclic graphs where plain eigenvector degenerates. Tune `alpha` below the reciprocal of the largest eigenvalue."
            }
            Self::Harmonic => {
                "Harmonic centrality (Marchiori-Latora): mean inverse distance — a reach measure well-defined even on disconnected graphs."
            }
            Self::Closeness => {
                "Closeness centrality (Wasserman-Faust normalized): nodes that reach the rest of the system in the fewest hops — best vantage points / smallest blast radius."
            }
            Self::ReversePageRank => {
                "Reverse PageRank / SinkRank: foundational sinks that much of the system ultimately depends on — the dual of PageRank's depends-on-everything hubs."
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    File,
    Function,
}

impl Scope {
    fn parse(value: &str) -> Result<Self, McpError> {
        match value {
            "file" => Ok(Self::File),
            "function" => Ok(Self::Function),
            _ => Err(McpError::invalid_params(
                "scope must be one of: file, function",
                None,
            )),
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Function => "function",
        }
    }
}

fn converged_scores(
    metric: Metric,
    centrality: ProjectedNodeCentrality,
) -> Result<HashMap<NodeIndex, f64>, McpError> {
    if !centrality.converged {
        let message = format!(
            "{} centrality did not converge within {} iterations",
            metric.label(),
            centrality.iterations
        );
        return if metric == Metric::Katz {
            Err(McpError::invalid_params(
                format!("{message}; reduce alpha"),
                None,
            ))
        } else {
            Err(McpError::internal_error(message, None))
        };
    }
    Ok(centrality.scores.into_iter().collect())
}

/// Dispatch to the requested centrality over any `DiGraph<N, E: EdgeCost>`.
fn compute_metric<N, E: EdgeCost>(
    graph: &DiGraph<N, E>,
    metric: Metric,
    alpha: f64,
    beta: f64,
) -> Result<HashMap<NodeIndex, f64>, McpError> {
    let distance = |metric| {
        distance_centrality(graph, metric, libcpg::CentralityBudget::default())
            .map_err(|error| McpError::internal_error(error.to_string(), None))
    };
    let centrality = match metric {
        Metric::Eigenvector => eigenvector_centrality(graph, |edge| edge.cost(), ITERATION_OPTIONS),
        Metric::Katz => katz_centrality(
            graph,
            |edge| edge.cost(),
            libcpg::KatzOptions {
                alpha,
                beta,
                max_iterations: ITERATION_OPTIONS.max_iterations,
                tolerance: ITERATION_OPTIONS.tolerance,
            },
        ),
        Metric::Harmonic => return distance(DistanceCentrality::Harmonic),
        Metric::Closeness => return distance(DistanceCentrality::Closeness),
        Metric::ReversePageRank => reverse_pagerank(graph, PAGERANK_OPTIONS),
    }
    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
    converged_scores(metric, centrality)
}

pub async fn tool_extended_centrality(
    ctx: &SystemContext,
    params: ExtendedCentralityParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "extended_centrality", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let metric = Metric::parse(params.metric.as_deref().unwrap_or("eigenvector"))?;
    let scope = Scope::parse(params.scope.as_deref().unwrap_or("file"))?;
    let alpha = params.alpha.unwrap_or(0.1);
    let beta = params.beta.unwrap_or(1.0);
    if !alpha.is_finite() || alpha < 0.0 {
        return Err(McpError::invalid_params(
            "alpha must be finite and nonnegative",
            None,
        ));
    }
    if !beta.is_finite() {
        return Err(McpError::invalid_params("beta must be finite", None));
    }
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let limit = params.limit.unwrap_or(50).clamp(1, 1000) as usize;

    // (label, optional file path, score) — for file scope, label IS the path
    // and the file field is None; for function scope, label is the function.
    let mut entries: Vec<(String, Option<String>, f64)> = match scope {
        Scope::Function => {
            let pool = pool_or_err(ctx)?;
            let node_rows = queries::list_function_nodes_for_project(pool, project_id)
                .await
                .map_err(|e| {
                    McpError::internal_error(format!("function nodes query failed: {}", e), None)
                })?;
            let raws = queries::list_call_edges_for_project(pool, project_id)
                .await
                .map_err(|e| {
                    McpError::internal_error(format!("call edges query failed: {}", e), None)
                })?;
            let nodes: Vec<FunctionNode> = node_rows
                .into_iter()
                .map(|n| FunctionNode {
                    symbol_id: n.symbol_id,
                    file_id: n.file_id,
                    name: n.name,
                    relative_path: n.relative_path,
                    language: n.language,
                    is_method: n.parent_id.is_some(),
                })
                .collect();
            let edges: Vec<RawCallEdge> = raws
                .iter()
                .map(|row| {
                    row.source_symbol_id
                        .map(|source_symbol_id| RawCallEdge {
                            source_symbol_id,
                            target_symbol_id: row.target_symbol_id,
                            target_raw: row.target_raw.clone(),
                            weight: row.resolution_confidence.unwrap_or(0.0),
                        })
                        .ok_or_else(|| {
                            McpError::internal_error(
                                format!(
                                    "extended centrality call edge for target {:?} lacks a source symbol",
                                    row.target_symbol_id
                                ),
                                None,
                            )
                        })
                })
                .collect::<Result<_, _>>()?;
            let cg = CallGraph::build(nodes, edges)
                .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            let scores = compute_metric(&cg.graph, metric, alpha, beta)?;
            scores
                .into_iter()
                .map(|(node, score)| {
                    cg.graph
                        .node_weight(node)
                        .map(|function| {
                            (
                                function.name.clone(),
                                Some(function.relative_path.clone()),
                                score,
                            )
                        })
                        .ok_or_else(|| {
                            McpError::internal_error(
                                format!(
                                    "extended centrality references absent function node {}",
                                    node.index()
                                ),
                                None,
                            )
                        })
                })
                .collect::<Result<_, _>>()?
        }
        Scope::File => {
            let bundle = load_import_graph(ctx, project_id).await?;
            let scores = compute_metric(&bundle.graph.graph, metric, alpha, beta)?;
            scores
                .into_iter()
                .map(|(node, score)| {
                    bundle
                        .graph
                        .graph
                        .node_weight(node)
                        .map(|file| (file.relative_path.clone(), None, score))
                        .ok_or_else(|| {
                            McpError::internal_error(
                                format!(
                                    "extended centrality references absent file node {}",
                                    node.index()
                                ),
                                None,
                            )
                        })
                })
                .collect::<Result<_, _>>()?
        }
    };

    entries.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    entries.truncate(limit);

    let results: Vec<_> = entries
        .into_iter()
        .map(|(label, file, score)| match file {
            Some(path) => json!({ "function": label, "file": path, "score": score }),
            None => json!({ "file": label, "score": score }),
        })
        .collect();

    json_result(&json!({
        "project": params.project,
        "metric": metric.label(),
        "scope": scope.label(),
        "results": results,
        "guidance": metric.guidance()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_metrics_route_through_libcpg_on_a_disconnected_path() {
        let mut graph = DiGraph::<(), ()>::new();
        let nodes: Vec<_> = (0..4).map(|_| graph.add_node(())).collect();
        graph.add_edge(nodes[0], nodes[1], ());
        graph.add_edge(nodes[1], nodes[2], ());

        let harmonic =
            compute_metric(&graph, Metric::Harmonic, 0.1, 1.0).expect("small harmonic traversal");
        assert_eq!(harmonic[&nodes[0]], 0.5);
        assert_eq!(harmonic[&nodes[1]], 2.0 / 3.0);
        assert_eq!(harmonic[&nodes[2]], 0.5);
        assert_eq!(harmonic[&nodes[3]], 0.0);

        let closeness =
            compute_metric(&graph, Metric::Closeness, 0.1, 1.0).expect("small closeness traversal");
        assert_eq!(closeness[&nodes[0]], 4.0 / 9.0);
        assert_eq!(closeness[&nodes[1]], 2.0 / 3.0);
        assert_eq!(closeness[&nodes[2]], 4.0 / 9.0);
        assert_eq!(closeness[&nodes[3]], 0.0);
    }

    #[test]
    fn metric_and_scope_parsers_accept_only_the_documented_vocabularies() {
        assert_eq!(
            Metric::parse("eigenvector").expect("metric"),
            Metric::Eigenvector
        );
        assert_eq!(Metric::parse("katz").expect("metric"), Metric::Katz);
        assert_eq!(
            Metric::parse("reverse_pagerank").expect("metric"),
            Metric::ReversePageRank
        );
        assert!(Metric::parse("pagerank").is_err());
        assert_eq!(Scope::parse("file").expect("scope"), Scope::File);
        assert_eq!(Scope::parse("function").expect("scope"), Scope::Function);
        assert!(Scope::parse("module").is_err());
    }

    #[test]
    fn iterative_metrics_are_finite_repeatable_and_reject_nonconvergent_katz() {
        let mut graph = DiGraph::<(), ()>::new();
        let nodes: Vec<_> = (0..5).map(|_| graph.add_node(())).collect();
        for (source, target) in [(0, 1), (1, 2), (2, 0), (3, 0), (4, 3), (3, 4)] {
            graph.add_edge(nodes[source], nodes[target], ());
        }

        for metric in [Metric::Eigenvector, Metric::Katz, Metric::ReversePageRank] {
            let first = compute_metric(&graph, metric, 0.1, 1.0).expect("convergent metric");
            let repeated =
                compute_metric(&graph, metric, 0.1, 1.0).expect("repeated convergent metric");
            assert_eq!(first, repeated);
            assert_eq!(first.len(), nodes.len());
            assert!(first.values().all(|score| score.is_finite()));
        }

        let error = compute_metric(&graph, Metric::Katz, 1.0, 1.0)
            .expect_err("unsafe Katz attenuation must fail closed");
        assert!(error.to_string().contains("did not converge"));
    }

    #[test]
    fn iterative_metric_paths_are_stack_safe_on_a_deep_graph() {
        std::thread::Builder::new()
            .name("deep-extended-centrality".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: usize = 20_000;
                let mut graph = DiGraph::<(), ()>::new();
                let first = graph.add_node(());
                let mut previous = first;
                for _ in 1..NODE_COUNT {
                    let next = graph.add_node(());
                    graph.add_edge(previous, next, ());
                    previous = next;
                }
                graph.add_edge(previous, first, ());

                for metric in [Metric::Eigenvector, Metric::Katz, Metric::ReversePageRank] {
                    let scores = compute_metric(&graph, metric, 0.1, 1.0)
                        .expect("deep iterative centrality");
                    assert_eq!(scores.len(), NODE_COUNT);
                }
            })
            .expect("small-stack test thread")
            .join()
            .expect("iterative centralities remain stack safe");
    }
}
