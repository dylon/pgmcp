//! `tool_fix_circular_dependency` — propose a specific edge to break per cycle.
//!
//! Libcpg enumerates a canonical, explicitly bounded cycle prefix. For each
//! unique cycle edge, the tool removes that dependency from a graph clone and
//! recomputes deterministic PageRank. The edge with the smallest global
//! PageRank L1 delta is the least-disruptive break candidate. Stable
//! Dependencies Principle (SDP) metrics then select dependency inversion or
//! interface extraction as the remediation strategy. A self-import receives
//! the direct `remove_dependency` action.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::Ordering;
use std::time::Instant;

use petgraph::graph::NodeIndex;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, Content};
use serde_json::json;
use thiserror::Error;
use tracing::debug;

use crate::context::SystemContext;
use crate::graph::CodeGraph;
use crate::graph::libcpg_adapter::{self, CycleOptions, PageRankOptions};
use crate::graph::metrics::{ModuleMetrics, compute_module_metrics, update_abstractness};
use crate::mcp::server::*;
use crate::mcp::tools::fix_actions::{
    EstimatedEffort, FixAction, PathRange, RecommendedFix, TargetPath,
};
use crate::mcp::tools::fix_helpers::{load_import_graph, lookup_project_id};

const CYCLE_REBASELINE: &str = "libcpg now supplies canonical bounded cycles, including self-loops. The result limit is also the explicit enumeration cap, and truncation includes the first omitted cycle.";

pub async fn tool_fix_circular_dependency(
    ctx: &SystemContext,
    params: FixCircularDependencyParams,
) -> Result<CallToolResult, McpError> {
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    ctx.stats().cycle_fix_scans.fetch_add(1, Ordering::Relaxed);

    let max_cycle_length = params
        .max_cycle_length
        .unwrap_or(10)
        .clamp(1, libcpg::MAX_CYCLE_LENGTH as i32) as usize;
    let limit = params.limit.unwrap_or(20).clamp(1, 100) as usize;
    let prefer_strategy = params.prefer_strategy.as_deref().unwrap_or("auto");
    if !matches!(prefer_strategy, "auto" | "interface" | "inversion") {
        return Err(McpError::invalid_params(
            "prefer_strategy must be one of: auto, interface, inversion",
            None,
        ));
    }

    debug!(
        tool = "fix_circular_dependency",
        project = %params.project,
        max_cycle_length,
        limit,
        prefer_strategy,
        "MCP tool invoked",
    );

    let project_id = lookup_project_id(ctx, &params.project)
        .await?
        .ok_or_else(|| {
            McpError::invalid_params(format!("Project not found: {}", params.project), None)
        })?;
    let bundle = load_import_graph(ctx, project_id).await?;
    let pool = crate::mcp::tools::sota_helpers::pool_or_err(ctx)?;
    let effect_breakdown: BTreeMap<_, _> =
        crate::mcp::tools::sema_helpers::effects::effect_counts(pool, project_id)
            .await
            .map_err(|error| {
                McpError::internal_error(format!("Effect-breakdown query failed: {error}"), None)
            })?
            .into_iter()
            .collect();

    let scc_count = libcpg_adapter::cyclic_component_count(&bundle.graph.graph);
    let cycle_set = libcpg_adapter::simple_cycles(
        &bundle.graph.graph,
        &CycleOptions {
            max_length: max_cycle_length,
            max_cycles: limit,
        },
    )
    .map_err(|error| {
        McpError::internal_error(format!("Cycle enumeration failed: {error}"), None)
    })?;
    // Compute module metrics once; needed for SDP-based strategy selection.
    let module_metrics = compute_module_metrics(&bundle.graph, 2).map_err(|error| {
        McpError::internal_error(format!("libcpg Martin metrics failed: {error}"), None)
    })?;
    // Abstractness from the persisted, symbol-derived per-file metric (single
    // source of truth) rather than a file-name heuristic.
    let file_abstractions: HashMap<String, bool> =
        crate::db::queries::file_abstractions(pool, project_id)
            .await
            .map_err(|error| {
                McpError::internal_error(format!("File-abstractness query failed: {error}"), None)
            })?
            .into_iter()
            .collect();
    let mut mm = module_metrics;
    update_abstractness(&mut mm, &file_abstractions);
    let metric_by_module: HashMap<&str, &ModuleMetrics> =
        mm.iter().map(|m| (m.module_path.as_str(), m)).collect();

    let edge_deltas = pagerank_edge_deltas(&bundle.graph, &cycle_set.cycles).map_err(|error| {
        McpError::internal_error(format!("Cycle edge scoring failed: {error}"), None)
    })?;

    let mut fixes: Vec<serde_json::Value> = Vec::new();
    for cycle in &cycle_set.cycles {
        let edges: Vec<(NodeIndex, NodeIndex)> = (0..cycle.len())
            .map(|position| (cycle[position], cycle[(position + 1) % cycle.len()]))
            .collect();
        let scored: Vec<EdgeScore> = edges
            .iter()
            .map(|&(source, target)| {
                let pagerank_delta = edge_deltas[&(source, target)];
                classify_edge(
                    &bundle.graph,
                    source,
                    target,
                    pagerank_delta,
                    &metric_by_module,
                    prefer_strategy,
                )
            })
            .collect();
        let mut best_index = 0;
        for candidate in 1..scored.len() {
            if scored[candidate]
                .pagerank_delta
                .total_cmp(&scored[best_index].pagerank_delta)
                .is_lt()
            {
                best_index = candidate;
            }
        }
        let best = &scored[best_index];

        let cycle_paths: Vec<String> = cycle
            .iter()
            .map(|node| {
                bundle
                    .graph
                    .graph
                    .node_weight(*node)
                    .expect("checked libcpg cycle node belongs to the import graph")
                    .relative_path
                    .clone()
            })
            .collect();

        let source_path = bundle.graph.graph[best.source].relative_path.clone();
        let target_path = bundle.graph.graph[best.target].relative_path.clone();

        let action = best.action;
        let mut fix = RecommendedFix::new(action, params.project.clone())
            .with_confidence(best.confidence)
            .with_effort(if action == FixAction::RemoveDependency {
                EstimatedEffort::Small
            } else if cycle.len() >= 5 {
                EstimatedEffort::Large
            } else {
                EstimatedEffort::Medium
            });
        for path in &cycle_paths {
            fix = fix.add_location(PathRange {
                path: path.clone(),
                start_line: 1,
                end_line: 1,
            });
        }
        match action {
            FixAction::InvertDependency => {
                fix = fix
                    .add_step(format!(
                        "Invert the import: {} currently depends on {}; the more-stable side \
                             should expose a trait/interface that the less-stable side depends on.",
                        source_path, target_path,
                    ))
                    .add_step(format!(
                        "Define the trait in {}; move the existing implementation to a new \
                             impl block.",
                        target_path,
                    ))
                    .add_step(format!(
                        "Replace {}'s direct import of {} with the trait import.",
                        source_path, target_path,
                    ));
            }
            FixAction::ExtractInterface => {
                let proposed_path = derive_port_filename(&target_path);
                fix = fix
                    .add_target(TargetPath {
                        suggested_new_path: Some(proposed_path.clone()),
                        ..Default::default()
                    })
                    .add_step(format!(
                        "Extract a trait/interface from {}'s public surface into {}.",
                        target_path, proposed_path,
                    ))
                    .add_step(format!(
                        "Update {}'s import: depend on the trait, not the concrete type.",
                        source_path,
                    ))
                    .add_step(
                        "Verify the cycle is broken via `circular_dependencies` and \
                             `architecture_violations`."
                            .to_string(),
                    );
            }
            FixAction::RemoveDependency => {
                fix = fix
                        .add_target(TargetPath {
                            path: Some(source_path.clone()),
                            ..Default::default()
                        })
                        .add_step(format!(
                            "Remove the self-import from {source_path}; a file already has direct access to its own declarations."
                        ))
                        .add_step(
                            "Re-run `circular_dependencies` and the project's import tests to verify that the redundant edge is gone."
                                .to_string(),
                        );
            }
            _ => {}
        }
        let fix_json = serde_json::to_value(&fix).map_err(|error| {
            McpError::internal_error(format!("Fix serialization failed: {error}"), None)
        })?;

        fixes.push(json!({
            "cycle_files": cycle_paths,
            "cycle_length": cycle.len(),
            "edge_to_break": {
                "source": source_path,
                "target": target_path,
            },
            "pagerank_l1_delta": best.pagerank_delta,
            "severity": "critical",
            "rationale": best.rationale.clone(),
            "why_it_matters": "Cycles inflate build time, prevent isolated testing, and cascade refactor blast-radius.",
            "recommended_fix": fix_json,
        }));
    }

    let first_dropped_cycle = cycle_set.first_dropped_cycle.as_ref().map(|cycle| {
        cycle
            .iter()
            .map(|node| bundle.graph.graph[*node].relative_path.clone())
            .collect::<Vec<_>>()
    });

    let total = fixes.len();
    let guidance = if scc_count == 0 {
        "No cycles detected — project's import graph is acyclic.".to_string()
    } else {
        format!(
            "{} cyclic SCCs found. For each canonical cycle, the edge whose removal minimizes the deterministic PageRank L1 delta is selected; SDP evidence chooses invert_dependency or extract_interface, while a self-import uses remove_dependency. Confidence drops to 0.45 when SDP metrics are unavailable.",
            scc_count
        )
    };
    let result = json!({
        "effect_breakdown": effect_breakdown,
        "scc_count": scc_count,
        "cycle_count": cycle_set.cycles.len(),
        "fix_count": total,
        "fixes": fixes,
        "truncated": cycle_set.truncated,
        "dropped_cycles": cycle_set.dropped_cycles,
        "first_dropped_cycle": first_dropped_cycle,
        "parameters": parameters_echo(&params, max_cycle_length, limit, prefer_strategy),
        "guidance": guidance,
        "rebaseline": CYCLE_REBASELINE,
        "health": health_envelope(true, !mm.is_empty()),
    });
    let json_str = serde_json::to_string_pretty(&result)
        .map_err(|e| McpError::internal_error(format!("Serialization failed: {}", e), None))?;

    debug!(
        tool = "fix_circular_dependency",
        scc_count,
        fixes = total,
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );

    Ok(CallToolResult::success(vec![Content::text(json_str)]))
}

// ============================================================================
// Edge scoring
// ============================================================================

#[derive(Debug, Clone)]
struct EdgeScore {
    source: NodeIndex,
    target: NodeIndex,
    pagerank_delta: f64,
    action: FixAction,
    confidence: f64,
    rationale: String,
}

#[derive(Debug, Error)]
enum CycleFixAnalysisError {
    #[error(transparent)]
    PageRank(#[from] libcpg_adapter::NodeCentralityError),
    #[error("PageRank did not converge within {iterations} iterations while {context}")]
    PageRankDidNotConverge { iterations: usize, context: String },
    #[error("canonical cycle edge {edge_source}->{edge_target} is absent from the import graph")]
    MissingCycleEdge {
        edge_source: usize,
        edge_target: usize,
    },
    #[error(
        "PageRank node alignment changed while scoring edge {edge_source}->{edge_target}: baseline={baseline:?}, perturbed={perturbed:?}"
    )]
    PageRankNodeMisalignment {
        edge_source: usize,
        edge_target: usize,
        baseline: Option<usize>,
        perturbed: Option<usize>,
    },
}

const EDGE_DELTA_PAGERANK_OPTIONS: PageRankOptions = PageRankOptions {
    damping: 0.85,
    max_iterations: 1_000,
    tolerance: 1.0e-12,
};

/// Computes the global PageRank L1 perturbation caused by removing each unique
/// candidate dependency edge. Parallel edges between the same files are one
/// logical dependency and are removed together. Candidate order is canonical,
/// PageRank iterations are hard-bounded, and all traversal state is heap based.
fn pagerank_edge_deltas(
    code_graph: &CodeGraph,
    cycles: &[Vec<NodeIndex>],
) -> Result<BTreeMap<(NodeIndex, NodeIndex), f64>, CycleFixAnalysisError> {
    let candidates: BTreeSet<_> = cycles
        .iter()
        .flat_map(|cycle| {
            (0..cycle.len()).map(|position| (cycle[position], cycle[(position + 1) % cycle.len()]))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(BTreeMap::new());
    }

    let baseline = libcpg_adapter::pagerank(&code_graph.graph, EDGE_DELTA_PAGERANK_OPTIONS)?;
    if !baseline.converged {
        return Err(CycleFixAnalysisError::PageRankDidNotConverge {
            iterations: baseline.iterations,
            context: "computing the baseline import graph".to_string(),
        });
    }

    let mut deltas = BTreeMap::new();
    for (source, target) in candidates {
        let mut reduced = code_graph.graph.clone();
        let mut removed = false;
        while let Some(edge) = reduced.find_edge(source, target) {
            reduced
                .remove_edge(edge)
                .expect("edge returned by find_edge belongs to the graph clone");
            removed = true;
        }
        if !removed {
            return Err(CycleFixAnalysisError::MissingCycleEdge {
                edge_source: source.index(),
                edge_target: target.index(),
            });
        }

        let perturbed = libcpg_adapter::pagerank(&reduced, EDGE_DELTA_PAGERANK_OPTIONS)?;
        if !perturbed.converged {
            return Err(CycleFixAnalysisError::PageRankDidNotConverge {
                iterations: perturbed.iterations,
                context: format!(
                    "scoring removal of dense import edge {}->{}",
                    source.index(),
                    target.index()
                ),
            });
        }
        let mut delta = 0.0;
        let aligned_length = baseline.scores.len().max(perturbed.scores.len());
        for position in 0..aligned_length {
            let baseline_entry = baseline.scores.get(position).copied();
            let perturbed_entry = perturbed.scores.get(position).copied();
            match (baseline_entry, perturbed_entry) {
                (
                    Some((baseline_node, baseline_score)),
                    Some((perturbed_node, perturbed_score)),
                ) if baseline_node == perturbed_node => {
                    delta += (baseline_score - perturbed_score).abs();
                }
                _ => {
                    return Err(CycleFixAnalysisError::PageRankNodeMisalignment {
                        edge_source: source.index(),
                        edge_target: target.index(),
                        baseline: baseline_entry.map(|(node, _)| node.index()),
                        perturbed: perturbed_entry.map(|(node, _)| node.index()),
                    });
                }
            }
        }
        deltas.insert((source, target), delta);
    }
    Ok(deltas)
}

/// Classifies the remediation for a PageRank-ranked candidate edge.
///
/// - When both endpoints have module metrics: pick the action by SDP
///   (invert when target is more abstract / stable).
/// - When metrics are absent: recommend `extract_interface` at lower
///   confidence while retaining the PageRank evidence.
/// - A self-import is redundant by construction and is removed directly.
fn classify_edge(
    code_graph: &CodeGraph,
    u: NodeIndex,
    v: NodeIndex,
    pagerank_delta: f64,
    metric_by_module: &HashMap<&str, &ModuleMetrics>,
    prefer_strategy: &str,
) -> EdgeScore {
    let u_path = code_graph.graph[u].relative_path.as_str();
    let v_path = code_graph.graph[v].relative_path.as_str();
    if u == v {
        return EdgeScore {
            source: u,
            target: v,
            pagerank_delta,
            action: FixAction::RemoveDependency,
            confidence: 0.98,
            rationale: format!(
                "Removing the redundant self-import in {u_path} changes PageRank by L1={pagerank_delta:.12}; no abstraction is required because the file already owns its declarations."
            ),
        };
    }
    let u_module = u_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let v_module = v_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");

    let u_metric = metric_by_module.get(u_module).copied();
    let v_metric = metric_by_module.get(v_module).copied();
    // Decide action. SDP: invert if target is more abstract / less unstable.
    let (action, confidence, rationale): (FixAction, f64, String) = match (u_metric, v_metric) {
        (Some(um), Some(vm)) => {
            let v_more_abstract = vm.abstractness > um.abstractness;
            let v_more_stable = vm.instability < um.instability;
            if matches!(prefer_strategy, "inversion")
                || (matches!(prefer_strategy, "auto") && v_more_abstract && v_more_stable)
            {
                (
                    FixAction::InvertDependency,
                    0.65,
                    format!(
                        "Removing this edge has the cycle's minimum PageRank L1 delta ({pagerank_delta:.12}). Target {} (A={:.2}, I={:.2}) is more abstract and more stable than \
                         source {} (A={:.2}, I={:.2}); flipping the dependency moves the \
                         abstraction barrier where it belongs.",
                        v_module,
                        vm.abstractness,
                        vm.instability,
                        u_module,
                        um.abstractness,
                        um.instability
                    ),
                )
            } else {
                (
                    FixAction::ExtractInterface,
                    0.65,
                    format!(
                        "Removing this edge has the cycle's minimum PageRank L1 delta ({pagerank_delta:.12}). Extract a trait/interface from {}'s surface so {} depends on the \
                         abstraction, not the concrete type. (Target A={:.2} I={:.2}; \
                         source A={:.2} I={:.2}.)",
                        v_module,
                        u_module,
                        vm.abstractness,
                        vm.instability,
                        um.abstractness,
                        um.instability
                    ),
                )
            }
        }
        _ => (
            FixAction::ExtractInterface,
            0.45,
            format!(
                "Removing this edge has the cycle's minimum PageRank L1 delta ({pagerank_delta:.12}). Module metrics are unavailable; extract a trait/interface from {}'s \
                 public surface so {} depends on the abstraction.",
                v_module, u_module
            ),
        ),
    };

    EdgeScore {
        source: u,
        target: v,
        pagerank_delta,
        action,
        confidence,
        rationale,
    }
}

/// Derive a `_port` filename for an extract_interface target.
/// `src/foo/bar.rs` → `src/foo/bar_port.rs`.
fn derive_port_filename(path: &str) -> String {
    let basename = path.rsplit('/').next().unwrap_or(path);
    let (stem, ext) = match basename.rsplit_once('.') {
        Some((s, e)) => (s, e),
        None => (basename, ""),
    };
    let dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let new_basename = if ext.is_empty() {
        format!("{}_port", stem)
    } else {
        format!("{}_port.{}", stem, ext)
    };
    if dir.is_empty() {
        new_basename
    } else {
        format!("{}/{}", dir, new_basename)
    }
}

fn parameters_echo(
    params: &FixCircularDependencyParams,
    max_cycle_length: usize,
    limit: usize,
    prefer_strategy: &str,
) -> serde_json::Value {
    json!({
        "project": params.project,
        "max_cycle_length": max_cycle_length,
        "limit": limit,
        "prefer_strategy": prefer_strategy,
        "pagerank": {
            "damping": EDGE_DELTA_PAGERANK_OPTIONS.damping,
            "max_iterations": EDGE_DELTA_PAGERANK_OPTIONS.max_iterations,
            "tolerance": EDGE_DELTA_PAGERANK_OPTIONS.tolerance,
            "delta_norm": "l1",
        },
    })
}

fn health_envelope(graph_present: bool, metrics_present: bool) -> serde_json::Value {
    json!({
        "graph_stale": !graph_present,
        "metrics_present": metrics_present,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeType, EdgeWeight, FileNode};

    fn file_graph(paths: &[&str], edges: &[(usize, usize)]) -> (CodeGraph, Vec<NodeIndex>) {
        let mut graph = CodeGraph::new();
        let nodes: Vec<_> = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                graph.ensure_node(FileNode {
                    file_id: index as i64 + 1,
                    relative_path: (*path).to_string(),
                    language: "rust".to_string(),
                    module: path
                        .rsplit_once('/')
                        .map_or("", |(module, _)| module)
                        .to_string(),
                })
            })
            .collect();
        for &(source, target) in edges {
            graph.add_edge(
                nodes[source],
                nodes[target],
                EdgeWeight {
                    edge_type: EdgeType::Import,
                    weight: 1.0,
                },
            );
        }
        (graph, nodes)
    }

    #[test]
    fn derive_port_filename_appends_port_before_extension() {
        assert_eq!(
            derive_port_filename("src/foo/bar.rs"),
            "src/foo/bar_port.rs"
        );
        assert_eq!(derive_port_filename("a.py"), "a_port.py");
    }

    #[test]
    fn derive_port_filename_no_extension() {
        assert_eq!(derive_port_filename("Makefile"), "Makefile_port");
        assert_eq!(derive_port_filename("scripts/run"), "scripts/run_port");
    }

    #[test]
    fn pagerank_delta_removes_every_parallel_instance_of_a_dependency() {
        let (graph, nodes) = file_graph(
            &["src/a.rs", "src/b.rs", "src/c.rs"],
            &[(0, 1), (0, 1), (1, 0), (1, 2)],
        );
        let cycle = vec![nodes[0], nodes[1]];
        let actual = pagerank_edge_deltas(&graph, &[cycle])
            .expect("small finite graph reaches the PageRank fixed point");

        let baseline = libcpg_adapter::pagerank(&graph.graph, EDGE_DELTA_PAGERANK_OPTIONS)
            .expect("baseline PageRank");
        let mut reduced = graph.graph.clone();
        while let Some(edge) = reduced.find_edge(nodes[0], nodes[1]) {
            reduced.remove_edge(edge).expect("found parallel edge");
        }
        let perturbed = libcpg_adapter::pagerank(&reduced, EDGE_DELTA_PAGERANK_OPTIONS)
            .expect("perturbed PageRank");
        let expected: f64 = baseline
            .scores
            .iter()
            .zip(&perturbed.scores)
            .map(|((_, left), (_, right))| (left - right).abs())
            .sum();

        assert!((actual[&(nodes[0], nodes[1])] - expected).abs() <= f64::EPSILON);
        assert!(actual[&(nodes[0], nodes[1])].is_finite());
        assert!(actual.contains_key(&(nodes[1], nodes[0])));
    }

    #[test]
    fn self_import_has_direct_remove_dependency_action() {
        let (graph, nodes) = file_graph(&["src/self.rs"], &[(0, 0)]);
        let score = classify_edge(&graph, nodes[0], nodes[0], 0.0, &HashMap::new(), "auto");

        assert_eq!(score.action, FixAction::RemoveDependency);
        assert_eq!(score.confidence, 0.98);
        assert!(score.rationale.contains("redundant self-import"));
    }
}
