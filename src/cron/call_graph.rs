//! Cron job: symbol-resolved call graph (SOTA Phase 1, G2).
//!
//! For each project, reads `symbol_references` rows with `ref_kind='call'`,
//! materializes them into `code_graph_edges` rows with `edge_type='call'`,
//! then builds an in-process `CallGraph` to compute fan-in, fan-out, PageRank,
//! directed vertex betweenness, communities, coreness, and harmonic centrality
//! per function. Every centrality result is checked for identity, convergence,
//! and work-budget failures before the centrality write; failures therefore do
//! not manufacture or persist zero-valued substitutes.
//!
//! Sequenced after `function-metrics` (which guarantees `function_metrics`
//! rows exist for the symbols whose fan-in/fan-out we update) and after
//! `symbol-extraction` (which produces the `symbol_references` rows).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::Utc;
use libcpg::PageRankOptions;
use sqlx::PgPool;
use thiserror::Error;
use tracing::{error, info, warn};

use crate::db::DbClient;
use crate::db::queries;
use crate::graph::call_graph::{CallGraph, CallGraphError, FunctionNode, RawCallEdge};
use crate::stats::tracker::StatsTracker;

/// Brandes betweenness is parallelized via the work pool, but harmonic
/// centrality (and the sequential betweenness fallback when no pool is
/// available) scales with the product of vertex and edge counts and has no
/// parallel variant. Skip those two on call
/// graphs larger than this to keep the Low-priority cron bounded; skipped
/// functions retain their prior persisted bounded-analysis values.
const DENSE_CENTRALITY_MAX_NODES: usize = 8000;

pub async fn run_call_graph(
    db: &dyn DbClient,
    stats: &Arc<StatsTracker>,
    work_pool: Option<Arc<crate::work_pool::pool::WorkPool>>,
) {
    let pool = db
        .pool()
        .expect("call_graph requires a real &PgPool — DbClient backend must be PgPool-backed");
    info!("Starting call-graph cron job");
    let start = std::time::Instant::now();

    // Promoted to top-of-body: pairs with `call_graph_noop_returns` to
    // distinguish "ran, no projects" from "never ran".
    stats.call_graph_runs.fetch_add(1, Ordering::Relaxed);

    let projects: Vec<(i32, String)> =
        match sqlx::query_as::<_, (i32, String)>("SELECT id, name FROM projects ORDER BY id")
            .fetch_all(pool)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                error!("Failed to list projects for call-graph: {}", e);
                return;
            }
        };

    if projects.is_empty() {
        stats
            .call_graph_noop_returns
            .fetch_add(1, Ordering::Relaxed);
        info!("Call-graph cron: no projects to analyze");
        return;
    }

    run_call_graph_over(pool, work_pool.as_ref(), &projects, start).await;
}

/// Run the call-graph analysis for a SINGLE project (by name or numeric id).
/// Operator-facing per-project trigger (F2) — keeps a manual `trigger_cron`
/// within the tool budget instead of scanning every project serially.
pub async fn run_call_graph_for_project(
    db: &dyn DbClient,
    stats: &Arc<StatsTracker>,
    work_pool: Option<Arc<crate::work_pool::pool::WorkPool>>,
    project_ref: &str,
) {
    let pool = db
        .pool()
        .expect("call_graph requires a real &PgPool — DbClient backend must be PgPool-backed");
    info!(project = %project_ref, "Starting single-project call-graph");
    let start = std::time::Instant::now();
    stats.call_graph_runs.fetch_add(1, Ordering::Relaxed);

    let projects: Vec<(i32, String)> = match sqlx::query_as::<_, (i32, String)>(
        "SELECT id, name FROM projects WHERE name = $1 OR id::text = $1 ORDER BY id",
    )
    .bind(project_ref)
    .fetch_all(pool)
    .await
    {
        Ok(p) => p,
        Err(e) => {
            error!(project = %project_ref, error = %e, "Failed to resolve project for call-graph");
            return;
        }
    };

    if projects.is_empty() {
        stats
            .call_graph_noop_returns
            .fetch_add(1, Ordering::Relaxed);
        warn!(project = %project_ref, "Call-graph: no project matched name or id");
        return;
    }

    run_call_graph_over(pool, work_pool.as_ref(), &projects, start).await;
}

/// Shared driver: analyze a resolved project set and emit the completion log.
async fn run_call_graph_over(
    pool: &PgPool,
    work_pool: Option<&Arc<crate::work_pool::pool::WorkPool>>,
    projects: &[(i32, String)],
    start: std::time::Instant,
) {
    let mut total_edges: u64 = 0;
    let mut total_functions: u64 = 0;

    for (project_id, project_name) in projects {
        match analyze_project(pool, *project_id, project_name, work_pool).await {
            Ok(per_project) => {
                total_edges += per_project.edges_inserted;
                total_functions += per_project.functions_updated;
            }
            Err(e) => {
                error!(
                    project = %project_name,
                    error = %e,
                    "Call-graph failed for project"
                );
            }
        }
    }

    // `call_graph_runs` was promoted to top-of-body above.
    info!(
        elapsed_ms = start.elapsed().as_millis() as u64,
        projects = projects.len(),
        edges_inserted = total_edges,
        functions_updated = total_functions,
        "Call-graph cron job complete"
    );
}

#[derive(Default)]
struct CallGraphStats {
    edges_inserted: u64,
    functions_updated: u64,
}

#[derive(Debug, Error)]
enum CallGraphCronError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Graph(#[from] CallGraphError),
    #[error(
        "call-edge query returned a row without a source symbol for target {target_symbol_id:?}"
    )]
    MissingSourceSymbol { target_symbol_id: Option<i64> },
}

async fn analyze_project(
    pool: &PgPool,
    project_id: i32,
    project_name: &str,
    work_pool: Option<&Arc<crate::work_pool::pool::WorkPool>>,
) -> Result<CallGraphStats, CallGraphCronError> {
    let start = std::time::Instant::now();

    // Step 1: delete prior call edges so re-runs are idempotent.
    let deleted = queries::delete_call_edges_for_project(pool, project_id).await?;

    // Step 2: read raw call edges from symbol_references.
    let raws = queries::list_call_edges_for_project(pool, project_id).await?;

    if raws.is_empty() {
        info!(
            project = %project_name,
            deleted = deleted,
            "Call-graph: no call references for project"
        );
        queries::set_call_graph_watermark(pool, project_id, Utc::now()).await?;
        return Ok(CallGraphStats::default());
    }

    // Step 3: bulk insert into code_graph_edges with edge_type='call'.
    let inserted = queries::bulk_insert_call_edges(pool, project_id, &raws).await?;

    // Step 4: fetch function nodes and build in-memory CallGraph.
    let node_rows = queries::list_function_nodes_for_project(pool, project_id).await?;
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
            let source_symbol_id =
                row.source_symbol_id
                    .ok_or(CallGraphCronError::MissingSourceSymbol {
                        target_symbol_id: row.target_symbol_id,
                    })?;
            Ok(RawCallEdge {
                source_symbol_id,
                target_symbol_id: row.target_symbol_id,
                target_raw: row.target_raw.clone(),
                // Missing confidence is not structural evidence; this matches
                // `bulk_insert_call_edges` rather than promoting legacy NULLs
                // to the inclusion threshold.
                weight: row.resolution_confidence.unwrap_or(0.0),
            })
        })
        .collect::<Result<_, CallGraphCronError>>()?;

    let graph = CallGraph::build(nodes, edges)?;

    // Step 5: compute fan_in/fan_out per symbol_id and persist into function_metrics.
    let fan_in = graph.fan_in_per_function();
    let fan_out = graph.fan_out_per_function();
    let mut triples: Vec<(i64, i32, i32)> = Vec::with_capacity(graph.node_count());
    for sym_id in graph.symbol_to_node.keys() {
        let fi = fan_in
            .get(sym_id)
            .copied()
            .ok_or(CallGraphError::MissingScore {
                analysis: "fan-in",
                symbol_id: *sym_id,
            })? as i32;
        let fo = fan_out
            .get(sym_id)
            .copied()
            .ok_or(CallGraphError::MissingScore {
                analysis: "fan-out",
                symbol_id: *sym_id,
            })? as i32;
        triples.push((*sym_id, fi, fo));
    }
    let updated = queries::update_function_fan_io(pool, &triples).await?;

    // Step 6: function-level centralities over the call graph (graph-roadmap
    // Phase 1.1). The genericized PageRank / Louvain / k-core algorithms are
    // ~O(E) and always run; Brandes betweenness is O(V·E) but parallelized via
    // the WorkPool; harmonic centrality (no parallel variant) and the
    // sequential betweenness fallback are gated by DENSE_CENTRALITY_MAX_NODES.
    let n_nodes = graph.node_count();
    let pagerank = graph.pagerank(PageRankOptions::default())?;
    let (communities, modularity) = graph.louvain(1.0)?;
    let coreness = graph.kcore()?;
    let betweenness = if work_pool.is_some() || n_nodes <= DENSE_CENTRALITY_MAX_NODES {
        Some(graph.betweenness(work_pool)?)
    } else {
        None
    };
    let harmonic = if n_nodes <= DENSE_CENTRALITY_MAX_NODES {
        Some(graph.harmonic()?)
    } else {
        None
    };
    if n_nodes > DENSE_CENTRALITY_MAX_NODES {
        info!(
            project = %project_name,
            nodes = n_nodes,
            cap = DENSE_CENTRALITY_MAX_NODES,
            parallel_betweenness = work_pool.is_some(),
            "Call-graph: graph exceeds dense-centrality cap; harmonic (and \
             sequential-fallback betweenness) skipped to bound the cron"
        );
    }

    let mut centrality_rows = Vec::with_capacity(n_nodes);
    for sym_id in graph.symbol_to_node.keys() {
        let required = |analysis: &'static str, scores: &std::collections::HashMap<i64, f64>| {
            scores
                .get(sym_id)
                .copied()
                .ok_or(CallGraphError::MissingScore {
                    analysis,
                    symbol_id: *sym_id,
                })
        };
        let pr = required("pagerank", &pagerank)?;
        let bt = betweenness
            .as_ref()
            .map(|scores| required("betweenness", scores))
            .transpose()?;
        let comm = communities
            .get(sym_id)
            .copied()
            .ok_or(CallGraphError::MissingScore {
                analysis: "louvain",
                symbol_id: *sym_id,
            })? as i32;
        let core = coreness
            .get(sym_id)
            .copied()
            .ok_or(CallGraphError::MissingScore {
                analysis: "k-core",
                symbol_id: *sym_id,
            })? as i32;
        let harm = harmonic
            .as_ref()
            .map(|scores| required("harmonic", scores))
            .transpose()?;
        centrality_rows.push(queries::FunctionCentralityUpdate {
            function_id: *sym_id,
            pagerank: pr,
            betweenness: bt,
            community_id: comm,
            coreness: core,
            harmonic: harm,
        });
    }
    let centralities_updated =
        queries::update_function_centralities(pool, &centrality_rows).await?;

    queries::set_call_graph_watermark(pool, project_id, Utc::now()).await?;

    info!(
        project = %project_name,
        nodes = n_nodes,
        edges_resolved = graph.edge_count(),
        edges_inserted = inserted,
        functions_updated = updated,
        centralities_updated = centralities_updated,
        modularity = modularity,
        elapsed_ms = start.elapsed().as_millis() as u64,
        "Call-graph complete for project"
    );

    Ok(CallGraphStats {
        edges_inserted: inserted,
        functions_updated: updated,
    })
}
