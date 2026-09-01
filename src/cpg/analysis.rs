//! Canonical, on-demand structural analysis over libcpg plus pgmcp's
//! project-wide symbol graph.
//!
//! libcpg supplies language-independent CFG/call-graph SCC decomposition and
//! per-function complexity heuristics.  pgmcp adds persistent project scope,
//! source anchors, production-file filtering, and a deliberately conservative
//! evidence boundary for cross-file calls.  In particular, ambiguous
//! same-named methods are never allowed to manufacture a recursion cycle.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use libcpg::algorithms::detection::ComplexityAnalyzer;
use libcpg::algorithms::signatures::{ComplexityClass, ComplexityEstimate};
use libcpg::{CodePropertyGraph, CpgNodeKind, NodeId};
use petgraph::algo::tarjan_scc;
use petgraph::graphmap::DiGraphMap;
use rmcp::ErrorData as McpError;
use serde_json::{Value, json};

use crate::context::SystemContext;
use crate::db::queries::{self, FunctionNodeRangeRow, RawCallEdgeRow};
use crate::mcp::server::AnalyzeCodeParams;
use crate::mcp::tools::sota_helpers::{pool_or_err, project_id_or_err};

use super::{Cpg, CpgService, enclosing_function};

const DEFAULT_RESULT_LIMIT: usize = 500;
const MAX_RESULT_LIMIT: usize = 5_000;
const MAX_FILE_LIMIT: usize = 5_000;

type SymbolEdge = (i64, i64);
type CallSites = HashMap<SymbolEdge, Vec<Value>>;
type ProjectCallGraph = DiGraphMap<i64, ()>;

#[derive(Debug, Clone)]
struct FileRow {
    id: i64,
    relative_path: String,
    language: String,
    truncated: bool,
}

/// Cooperative control plane for a durable project-wide analysis task.
/// Checkpoints are deliberately placed at file boundaries so cancellation
/// cannot leave a half-built per-file CPG in externally visible state.
#[derive(Clone)]
pub struct AnalysisJobControl {
    pub run_id: uuid::Uuid,
    pub task_id: String,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
struct ValidatedCall {
    call: NodeId,
    source: NodeId,
    target: NodeId,
    line: u32,
    column: u32,
    snippet: String,
}

#[derive(Debug, Clone)]
struct ComplexityPair {
    time: ComplexityEstimate,
    space: ComplexityEstimate,
}

#[derive(Default)]
struct Coverage {
    selected_files: usize,
    analyzed_files: usize,
    unsupported_files: usize,
    storage_limited_files_selected: usize,
    storage_limited_files_analyzed: usize,
    storage_limited_files_failed: usize,
    failed_files: usize,
    excluded_nonproduction_files: usize,
    libcpg_call_scc_candidates: usize,
    libcpg_call_edges_accepted: usize,
    libcpg_call_edges_rejected: usize,
    persisted_call_edges: usize,
    trusted_persisted_edges: usize,
    low_confidence_edges: usize,
    ambiguous_edges: usize,
    unresolved_edges: usize,
    unsupported_by_language: BTreeMap<String, usize>,
    failures_by_kind: BTreeMap<String, usize>,
    failure_examples: Vec<Value>,
}

/// Run the canonical structural analysis.  This function owns the data shape
/// used by both MCP and REST, preventing the two interfaces from drifting.
pub async fn analyze_code(
    ctx: &SystemContext,
    params: AnalyzeCodeParams,
) -> Result<Value, McpError> {
    analyze_code_controlled(ctx, params, None).await
}

/// Controlled variant used by the durable background worker.
pub async fn analyze_code_controlled(
    ctx: &SystemContext,
    params: AnalyzeCodeParams,
    control: Option<AnalysisJobControl>,
) -> Result<Value, McpError> {
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let pool = pool_or_err(ctx)?;
    let analyses = normalize_analyses(params.analyses.as_deref())?;
    let wants_scc = analyses.contains("scc");
    let wants_recursion = analyses.contains("recursion");
    let wants_time = analyses.contains("time_complexity");
    let wants_space = analyses.contains("space_complexity");
    let semantic_analyses = analyses
        .iter()
        .filter(|analysis| {
            matches!(
                **analysis,
                "typed_interprocedural_scc"
                    | "recursive_ownership_drop_glue"
                    | "stack_risk"
                    | "generated_code_provenance"
                    | "traversal_complexity_memory_slope"
                    | "representation_escape"
                    | "consensus_impact"
            )
        })
        .map(|analysis| (*analysis).to_string())
        .collect::<Vec<_>>();
    let wants_call_graph = wants_scc || wants_recursion;
    let include_nonproduction = params.include_nonproduction.unwrap_or(false);
    let min_confidence = params.min_confidence.unwrap_or(0.9).clamp(0.0, 1.0);
    let result_limit = params
        .limit
        .unwrap_or(DEFAULT_RESULT_LIMIT)
        .clamp(1, MAX_RESULT_LIMIT);
    let max_files = match params.max_files {
        Some(0) => {
            return Err(McpError::invalid_params(
                "max_files must be greater than zero",
                None,
            ));
        }
        Some(value) if value > MAX_FILE_LIMIT => {
            return Err(McpError::invalid_params(
                format!("max_files cannot exceed {MAX_FILE_LIMIT}"),
                None,
            ));
        }
        value => value,
    };

    let target_file_id = if let Some(file_path) = params.file_path.as_deref() {
        Some(
            super::resolve_file(pool, project_id, file_path)
                .await?
                .ok_or_else(|| {
                    McpError::invalid_params(
                        format!(
                            "file '{file_path}' is not indexed in project '{}'",
                            params.project
                        ),
                        None,
                    )
                })?
                .0,
        )
    } else {
        None
    };

    // Semantic analyses query the atomically-published fact plane. They do not
    // need to rebuild every per-file CPG or wait behind a project reindex.
    // This is the normal low-latency path during startup and CUDA degradation.
    if !wants_scc && !wants_recursion && !wants_time && !wants_space {
        let selected_files: i64 = if target_file_id.is_some() {
            1
        } else {
            sqlx::query_scalar("SELECT COUNT(*) FROM indexed_files WHERE project_id=$1")
                .bind(project_id)
                .fetch_one(pool)
                .await
                .map_err(|e| {
                    McpError::internal_error(format!("indexed file count failed: {e}"), None)
                })?
        };
        let mut semantic_snapshot = crate::analysis::store::latest_findings(
            pool,
            project_id,
            &semantic_analyses,
            params.profile.as_deref(),
            result_limit,
            target_file_id,
        )
        .await
        .map_err(|e| {
            McpError::internal_error(format!("semantic finding query failed: {e}"), None)
        })?;
        semantic_snapshot["staleness_policy"] = json!(
            "only active whole-generation snapshots are queried; superseded symbols and edges are excluded"
        );
        let mut analysis_list = analyses.iter().copied().collect::<Vec<_>>();
        analysis_list.sort_unstable();
        return Ok(json!({
            "project": params.project,
            "scope": {
                "file_path": params.file_path,
                "include_nonproduction": include_nonproduction,
                "max_files": max_files,
                "files_truncated": false,
            },
            "analyses": analysis_list,
            "coverage": {
                "selected_files": selected_files,
                "classic_analysis_skipped": true,
                "fact_plane": "active_semantic_snapshots",
            },
            "function_total": 0,
            "functions": [],
            "control_flow_scc_total": 0,
            "control_flow_sccs": [],
            "recursion": {
                "direct_total": 0,
                "direct": [],
                "mutual_cluster_total": 0,
                "mutual_clusters": [],
            },
            "semantic_snapshot": semantic_snapshot,
            "methodology": {
                "fact_plane": "durable, atomically-published semantic snapshots",
                "classic_cpg_scan": "not requested",
            },
        }));
    }

    // Hold the same consistency boundary as explicit reindexing for classic
    // project analysis. Otherwise a queued reindex could delete/recreate file
    // parents between symbol refresh and CPG traversal.
    analysis_checkpoint(ctx, pool, control.as_ref(), 0, 0, "waiting_for_index_lock").await?;
    let _index_consistency_guard = if let Some(control) = &control {
        crate::analysis::acquire_cancellable_reindex_lock(
            Arc::clone(ctx.reindex_lock()),
            Arc::clone(&control.cancel),
        )
        .await
        .map_err(|error| McpError::internal_error(error, None))?
    } else {
        Arc::clone(ctx.reindex_lock()).lock_owned().await
    };
    analysis_checkpoint(ctx, pool, control.as_ref(), 0, 0, "preparing").await?;

    let mut files = sqlx::query_as::<_, (i64, String, String, bool)>(
        "SELECT id, relative_path, language, truncated FROM indexed_files \
         WHERE project_id = $1 ORDER BY relative_path",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("indexed file query failed: {e}"), None))?
    .into_iter()
    .map(|(id, relative_path, language, truncated)| FileRow {
        id,
        relative_path,
        language,
        truncated,
    })
    .filter(|file| target_file_id.is_none_or(|id| file.id == id))
    .collect::<Vec<_>>();

    let mut coverage = Coverage {
        selected_files: files.len(),
        ..Coverage::default()
    };
    if !include_nonproduction {
        files.retain(|file| {
            let keep = !is_nonproduction_path(&file.relative_path);
            if !keep {
                coverage.excluded_nonproduction_files += 1;
            }
            keep
        });
    }
    let total_after_production_filter = files.len();
    if let Some(max) = max_files {
        files.truncate(max);
    }
    let files_truncated = files.len() < total_after_production_filter;
    coverage.storage_limited_files_selected = files.iter().filter(|file| file.truncated).count();

    // A canonical on-demand recursion/SCC request must not depend on whether a
    // periodic symbol cron happened to run after the latest reindex. Refreshing
    // here is incremental in steady state, prunes deleted definitions, and
    // gives the libcpg nodes durable project-wide identities for exact edges.
    if wants_call_graph {
        analysis_checkpoint(
            ctx,
            pool,
            control.as_ref(),
            0,
            files.len(),
            "extracting_symbols",
        )
        .await?;
        crate::cron::symbol_extraction::run_symbol_extraction_for_project(
            ctx.db().as_ref(),
            ctx.stats(),
            &params.project,
        )
        .await;
    }

    let all_symbols = queries::list_function_nodes_with_ranges_for_project(pool, project_id)
        .await
        .map_err(|e| McpError::internal_error(format!("function node query failed: {e}"), None))?;
    let symbols_by_file = group_symbols_by_file(&all_symbols);
    let symbol_by_id: HashMap<i64, &FunctionNodeRangeRow> =
        all_symbols.iter().map(|row| (row.symbol_id, row)).collect();

    let mut functions = Vec::new();
    let mut cfg_components = Vec::new();
    let mut validated_symbol_edges = HashSet::<SymbolEdge>::new();
    let mut validated_sites = CallSites::new();
    let mut complexity_by_symbol = HashMap::<i64, ComplexityPair>::new();
    let mut analyzed_file_ids = HashSet::<i64>::new();

    let total_files = files.len();
    for (index, file) in files.iter().enumerate() {
        if index % 25 == 0 {
            analysis_checkpoint(
                ctx,
                pool,
                control.as_ref(),
                index,
                total_files,
                "analyzing_files",
            )
            .await?;
        }
        match CpgService::get(pool, file.id).await {
            Ok(Some(cpg)) => {
                coverage.analyzed_files += 1;
                if file.truncated {
                    coverage.storage_limited_files_analyzed += 1;
                }
                analyzed_file_ids.insert(file.id);
                analyze_file(
                    &cpg,
                    symbols_by_file
                        .get(&file.id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                    wants_scc,
                    wants_call_graph,
                    wants_time,
                    wants_space,
                    &mut coverage,
                    &mut functions,
                    &mut cfg_components,
                    &mut validated_symbol_edges,
                    &mut validated_sites,
                    &mut complexity_by_symbol,
                );
            }
            Ok(None) => {
                coverage.unsupported_files += 1;
                *coverage
                    .unsupported_by_language
                    .entry(file.language.clone())
                    .or_default() += 1;
            }
            Err(error) => {
                if target_file_id.is_some() {
                    return Err(error);
                }
                record_cpg_failure(&mut coverage, file, error.to_string());
            }
        }
    }
    analysis_checkpoint(
        ctx,
        pool,
        control.as_ref(),
        total_files,
        total_files,
        "assembling_result",
    )
    .await?;
    if coverage.failed_files > 0 {
        tracing::error!(
            project = %params.project,
            failed_files = coverage.failed_files,
            failures_by_kind = ?coverage.failures_by_kind,
            examples = ?coverage.failure_examples,
            "project CPG analysis failed for selected files"
        );
    }
    if coverage.unsupported_files > 0 {
        tracing::debug!(
            project = %params.project,
            unsupported_files = coverage.unsupported_files,
            unsupported_by_language = ?coverage.unsupported_by_language,
            "project CPG analysis omitted unsupported languages"
        );
    }

    let raw_edges = if wants_call_graph {
        queries::list_call_edges_for_project(pool, project_id)
            .await
            .map_err(|e| McpError::internal_error(format!("call edge query failed: {e}"), None))?
    } else {
        Vec::new()
    };
    coverage.persisted_call_edges = raw_edges.len();

    let eligible_symbols: HashSet<i64> = all_symbols
        .iter()
        .filter(|row| analyzed_file_ids.contains(&row.file_id))
        .filter(|row| include_nonproduction || !is_nonproduction_path(&row.relative_path))
        .filter(|row| include_nonproduction || !row.is_test_only)
        .map(|row| row.symbol_id)
        .collect();
    let (call_graph, project_sites) = build_conservative_project_graph(
        &raw_edges,
        &symbol_by_id,
        &eligible_symbols,
        &validated_symbol_edges,
        &validated_sites,
        min_confidence,
        &mut coverage,
    );

    let (mut direct_recursion, mut mutual_recursion) = if wants_call_graph {
        recursion_report(
            &call_graph,
            &symbol_by_id,
            &project_sites,
            &complexity_by_symbol,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let direct_total = direct_recursion.len();
    let mutual_total = mutual_recursion.len();
    let function_total = functions.len();
    let cfg_component_total = cfg_components.len();
    direct_recursion.truncate(result_limit);
    mutual_recursion.truncate(result_limit);
    functions.truncate(result_limit);
    cfg_components.truncate(result_limit);
    let mut analysis_list = analyses.iter().copied().collect::<Vec<_>>();
    analysis_list.sort_unstable();
    let complete =
        !files_truncated && coverage.failed_files == 0 && coverage.unsupported_files == 0;

    let mut report = json!({
        "project": params.project,
        "scope": {
            "file_path": params.file_path,
            "include_nonproduction": include_nonproduction,
            "min_cross_file_confidence": min_confidence,
            "max_files": max_files,
            "files_truncated": files_truncated,
        },
        "analyses": analysis_list,
        "coverage": {
            "selected_files": coverage.selected_files,
            "files_after_production_filter": total_after_production_filter,
            // Backward-compatible aliases. Source byte size no longer filters
            // analysis, so every production-selected file remains eligible and
            // the historical skip counter is always zero.
            "eligible_files_after_size_filter": total_after_production_filter,
            "analyzed_files": coverage.analyzed_files,
            "unsupported_language_files": coverage.unsupported_files,
            "oversized_files_skipped": 0,
            "storage_limited_files_selected": coverage.storage_limited_files_selected,
            "storage_limited_files_analyzed": coverage.storage_limited_files_analyzed,
            "storage_limited_files_failed": coverage.storage_limited_files_failed,
            "failed_files": coverage.failed_files,
            "complete": complete,
            "excluded_nonproduction_files": coverage.excluded_nonproduction_files,
            "libcpg_call_scc_candidates": coverage.libcpg_call_scc_candidates,
            "libcpg_call_edges_accepted": coverage.libcpg_call_edges_accepted,
            "libcpg_call_edges_rejected_as_scope_ambiguous": coverage.libcpg_call_edges_rejected,
            "persisted_call_edges": coverage.persisted_call_edges,
            "trusted_persisted_edges": coverage.trusted_persisted_edges,
            "low_confidence_edges_excluded": coverage.low_confidence_edges,
            "ambiguous_edges_excluded": coverage.ambiguous_edges,
            "unresolved_edges_excluded": coverage.unresolved_edges,
            "unsupported_by_language": coverage.unsupported_by_language,
            "failures_by_kind": coverage.failures_by_kind,
            "failed_file_examples": coverage.failure_examples,
        },
        "function_total": function_total,
        "functions": functions,
        "control_flow_scc_total": cfg_component_total,
        "control_flow_sccs": cfg_components,
        "recursion": {
            "direct_total": direct_total,
            "direct": direct_recursion,
            "mutual_cluster_total": mutual_total,
            "mutual_clusters": mutual_recursion,
        },
        "methodology": {
            "scc_engine": "libcpg iterative Kosaraju for per-file call/CFG candidates; conservative Tarjan recomposition after pgmcp evidence filtering for the project graph",
            "complexity": "libcpg heuristic estimates from loop nesting, recursion, and allocation patterns; estimates are not formal bounds",
            "edge_policy": "same-file calls require libcpg source-level scope corroboration; cross-file calls require exact_via_import or exact_via_binding at the requested confidence; ambiguous bare-name guesses are excluded",
            "locations": "line is 1-based; column is 0-based",
        },
    });
    if !semantic_analyses.is_empty() {
        report["semantic_snapshot"] = crate::analysis::store::latest_findings(
            pool,
            project_id,
            &semantic_analyses,
            params.profile.as_deref(),
            result_limit,
            target_file_id,
        )
        .await
        .map_err(|e| {
            McpError::internal_error(format!("semantic finding query failed: {e}"), None)
        })?;
        report["semantic_snapshot"]["staleness_policy"] = json!(
            "only active whole-generation snapshots are queried; superseded symbols and edges are excluded"
        );
    }
    Ok(report)
}

async fn analysis_checkpoint(
    ctx: &SystemContext,
    pool: &sqlx::PgPool,
    control: Option<&AnalysisJobControl>,
    processed_files: usize,
    total_files: usize,
    phase: &str,
) -> Result<(), McpError> {
    let Some(control) = control else {
        return Ok(());
    };
    if control.cancel.load(Ordering::Acquire) {
        return Err(McpError::internal_error("analysis cancelled", None));
    }
    let message = if total_files == 0 {
        phase.replace('_', " ")
    } else {
        format!(
            "{} ({processed_files}/{total_files} files)",
            phase.replace('_', " ")
        )
    };
    ctx.task_store().update_progress(&control.task_id, &message);
    let progress = json!({
        "phase": phase,
        "message": message,
        "processed_files": processed_files,
        "total_files": total_files,
    });
    if let Err(error) =
        crate::analysis::store::update_progress(pool, control.run_id, progress).await
    {
        tracing::error!(
            run_id = %control.run_id,
            error = %error,
            "failed to persist analysis progress checkpoint"
        );
    }
    Ok(())
}

fn classify_cpg_failure(error: &str) -> &'static str {
    let error = error.to_ascii_lowercase();
    if error.contains("changed on disk") || error.contains("stale") {
        "stale_source"
    } else if error.contains("not found") || error.contains("no such file") {
        "missing_source"
    } else if error.contains("unavailable") || error.contains("not recoverable") {
        "source_unavailable"
    } else if error.contains("parse") || error.contains("build") || error.contains("construction") {
        "cpg_build"
    } else {
        "other"
    }
}

fn record_cpg_failure(coverage: &mut Coverage, file: &FileRow, error_text: String) {
    coverage.failed_files += 1;
    if file.truncated {
        coverage.storage_limited_files_failed += 1;
    }
    let kind = classify_cpg_failure(&error_text);
    *coverage
        .failures_by_kind
        .entry(kind.to_string())
        .or_default() += 1;
    if coverage.failure_examples.len() < 10 {
        coverage.failure_examples.push(json!({
            "file": file.relative_path,
            "language": file.language,
            "kind": kind,
            "error": error_text,
        }));
    }
}

#[allow(clippy::too_many_arguments)]
fn analyze_file(
    cpg: &Cpg,
    symbols: &[&FunctionNodeRangeRow],
    wants_scc: bool,
    wants_call_graph: bool,
    wants_time: bool,
    wants_space: bool,
    coverage: &mut Coverage,
    functions_out: &mut Vec<Value>,
    cfg_out: &mut Vec<Value>,
    symbol_edges: &mut HashSet<SymbolEdge>,
    sites: &mut CallSites,
    complexity_by_symbol: &mut HashMap<i64, ComplexityPair>,
) {
    let analyzer = ComplexityAnalyzer::new();
    let function_nodes: Vec<_> = cpg.graph.functions().map(|node| node.id).collect();
    let name_counts = function_nodes
        .iter()
        .fold(HashMap::<String, usize>::new(), |mut out, id| {
            if let Some(name) = cpg.graph.node(*id).and_then(|node| node.name()) {
                *out.entry(name.to_string()).or_default() += 1;
            }
            out
        });
    let cpg_to_symbol = map_cpg_functions_to_symbols(cpg, symbols);
    let local_calls = if wants_call_graph || wants_time || wants_space {
        validated_calls(cpg, &name_counts)
    } else {
        Vec::new()
    };
    // Parsed libcpg Call nodes intentionally begin unresolved. Resolve only
    // scope-corroborated calls in a transient clone: this lets libcpg's native
    // SCC and complexity algorithms operate without teaching the cache or the
    // persistent symbol graph an uncertain target.
    let analysis_graph = resolved_analysis_graph(cpg, &local_calls);

    for function in &function_nodes {
        let Some(node) = cpg.graph.node(*function) else {
            continue;
        };
        let complexity = (wants_time || wants_space).then(|| ComplexityPair {
            time: analyzer.estimate_time_complexity(&analysis_graph, *function),
            space: analyzer.estimate_space_complexity(&analysis_graph, *function),
        });
        if let (Some(symbol_id), Some(complexity)) =
            (cpg_to_symbol.get(function), complexity.as_ref())
        {
            complexity_by_symbol.insert(*symbol_id, complexity.clone());
        }
        let mut record = json!({
            "symbol_id": cpg_to_symbol.get(function),
            "function": node.name().unwrap_or("<anonymous>"),
            "file": cpg.relative_path,
            "location": location(node.range.start_line + 1, node.range.start_col),
        });
        if wants_time && let Some(complexity) = complexity.as_ref() {
            record["time_complexity"] = complexity_json(&complexity.time);
        }
        if wants_space && let Some(complexity) = complexity.as_ref() {
            record["space_complexity"] = complexity_json(&complexity.space);
        }
        if wants_time || wants_space {
            functions_out.push(record);
        }

        if wants_scc && let Ok(decomposition) = libcpg::control_flow_sccs(&cpg.graph, *function) {
            for component in decomposition.cyclic_components() {
                cfg_out.push(json!({
                    "function": node.name().unwrap_or("<anonymous>"),
                    "file": cpg.relative_path,
                    "function_location": location(node.range.start_line + 1, node.range.start_col),
                    "component_id": component.id,
                    "size": component.nodes.len(),
                    "self_cycle": component.is_self_cycle(),
                    "members": component.nodes.iter().filter_map(|member| cpg.graph.node(*member)).map(|member| json!({
                        "node_id": member.id.as_u32(),
                        "kind": format!("{:?}", member.kind),
                        "location": location(member.range.start_line + 1, member.range.start_col),
                        "snippet": source_snippet(cpg, member.range.start, member.range.end),
                    })).collect::<Vec<_>>(),
                }));
            }
        }
    }

    if !wants_call_graph {
        return;
    }
    let raw_sccs = libcpg::call_graph_sccs(&analysis_graph);
    coverage.libcpg_call_scc_candidates += raw_sccs.cyclic_components().count();
    let accepted_before = coverage.libcpg_call_edges_accepted;
    for call in local_calls {
        let (Some(source_symbol), Some(target_symbol)) = (
            cpg_to_symbol.get(&call.source),
            cpg_to_symbol.get(&call.target),
        ) else {
            continue;
        };
        coverage.libcpg_call_edges_accepted += 1;
        symbol_edges.insert((*source_symbol, *target_symbol));
        sites
            .entry((*source_symbol, *target_symbol))
            .or_default()
            .push(json!({
                "file": cpg.relative_path,
                "line": call.line,
                "column": call.column,
                "snippet": call.snippet,
                "evidence": "libcpg_scope_corroborated",
            }));
    }

    let raw_resolved_calls = cpg.graph.calls().count();
    let accepted_in_file = coverage
        .libcpg_call_edges_accepted
        .saturating_sub(accepted_before);
    coverage.libcpg_call_edges_rejected += raw_resolved_calls.saturating_sub(accepted_in_file);
}

fn validated_calls(cpg: &Cpg, name_counts: &HashMap<String, usize>) -> Vec<ValidatedCall> {
    let mut out = Vec::new();
    let functions = cpg
        .graph
        .functions()
        .map(|node| node.id)
        .collect::<Vec<_>>();
    for call in cpg.graph.calls() {
        let CpgNodeKind::Call { target, is_method } = call.kind else {
            continue;
        };
        let Some(caller) = enclosing_function(&cpg.graph, call.id, call.range.start) else {
            continue;
        };
        let snippet = source_snippet(cpg, call.range.start, call.range.end);
        // libcpg can expose a Rust field/member expression as a Call-shaped
        // node. A call edge requires invocation syntax, not merely a same-named
        // field such as `self.trie_snapshot` inside `trie_snapshot`.
        if cpg.language == libcpg::Language::Rust && !snippet.contains('(') {
            continue;
        }
        let compact: String = snippet.chars().filter(|ch| !ch.is_whitespace()).collect();
        let call_head = compact.split('(').next().unwrap_or(&compact);
        let rust_bare_call = cpg.language == libcpg::Language::Rust
            && !call_head.contains('.')
            && !call_head.contains("::");
        let resolved = target.filter(|target| {
            cpg.graph.node(*target).is_some_and(|target_node| {
                target_node.name().is_some_and(|target_name| {
                    if rust_bare_call && function_owner(&cpg.graph, *target).is_some() {
                        return false;
                    }
                    call_is_scope_compatible(
                        &cpg.graph,
                        caller,
                        *target,
                        target_name,
                        is_method,
                        &snippet,
                        name_counts.get(target_name).copied().unwrap_or(0),
                    )
                })
            })
        });
        let resolved = resolved.or_else(|| resolve_call_target(cpg, caller, &snippet, &functions));
        if let Some(target) = resolved {
            out.push(ValidatedCall {
                call: call.id,
                source: caller,
                target,
                line: call.range.start_line + 1,
                column: call.range.start_col,
                snippet,
            });
        }
    }
    out
}

fn resolve_call_target(
    cpg: &Cpg,
    caller: NodeId,
    snippet: &str,
    functions: &[NodeId],
) -> Option<NodeId> {
    let compact: String = snippet.chars().filter(|ch| !ch.is_whitespace()).collect();
    let mut head = compact.split('(').next().unwrap_or(&compact);
    // Strip a Rust turbofish from `foo::<T>` before finding the final name.
    if let Some(index) = head.rfind("::<") {
        head = &head[..index];
    }
    let raw_name = head
        .rsplit(['.', ':'])
        .find(|segment| !segment.is_empty())?;
    let name = raw_name.trim_matches(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'));
    if name.is_empty() {
        return None;
    }
    let candidates = functions
        .iter()
        .copied()
        .filter(|function| cpg.graph.node(*function).and_then(|node| node.name()) == Some(name))
        .collect::<Vec<_>>();
    let caller_owner = function_owner(&cpg.graph, caller);

    if let Some((prefix, _)) = head.rsplit_once('.') {
        let receiver = prefix.rsplit(['.', ':']).next().unwrap_or(prefix);
        if !matches!(receiver, "self" | "this" | "cls") {
            return None;
        }
        return unique_candidate(
            candidates
                .into_iter()
                .filter(|target| function_owner(&cpg.graph, *target) == caller_owner),
        );
    }
    if let Some((prefix, _)) = head.rsplit_once("::") {
        let qualifier = prefix.rsplit("::").next().unwrap_or(prefix);
        if matches!(qualifier, "Self" | "self") {
            return unique_candidate(
                candidates
                    .into_iter()
                    .filter(|target| function_owner(&cpg.graph, *target) == caller_owner),
            );
        }
        if matches!(qualifier, "crate" | "super") {
            return unique_candidate(candidates.into_iter());
        }
        return unique_candidate(
            candidates
                .into_iter()
                .filter(|target| function_owner(&cpg.graph, *target).as_deref() == Some(qualifier)),
        );
    }

    // Rust never has an implicit `self` receiver: `read_uv()` inside
    // `impl Parser::read_uv` addresses a free/local function, while the method
    // must be written `self.read_uv()` or `Self::read_uv()`. Exclude methods
    // from the bare-name fallback so the shared name cannot invent recursion.
    if cpg.language == libcpg::Language::Rust {
        return unique_candidate(
            candidates
                .into_iter()
                .filter(|target| function_owner(&cpg.graph, *target).is_none()),
        );
    }

    // Prefer the caller's lexical owner in languages with implicit receivers;
    // otherwise a bare call is evidence only when it has one file-local target.
    if caller_owner.is_some() {
        let owned = candidates
            .iter()
            .copied()
            .filter(|target| function_owner(&cpg.graph, *target) == caller_owner)
            .collect::<Vec<_>>();
        if let Some(target) = unique_candidate(owned.into_iter()) {
            return Some(target);
        }
    }
    unique_candidate(candidates.into_iter())
}

fn unique_candidate(candidates: impl Iterator<Item = NodeId>) -> Option<NodeId> {
    let mut candidates = candidates;
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

fn resolved_analysis_graph(cpg: &Cpg, accepted: &[ValidatedCall]) -> CodePropertyGraph {
    let mut graph = cpg.graph.clone();
    let accepted_calls: HashSet<NodeId> = accepted.iter().map(|call| call.call).collect();
    for call in accepted {
        if let Some(node) = graph.node_mut(call.call)
            && let CpgNodeKind::Call { target, .. } = &mut node.kind
        {
            *target = Some(call.target);
        }
    }

    // libcpg's complexity detector intentionally recognizes recursion by the
    // callee text, including unresolved MemberAccess nodes. Neutralize only a
    // rejected call whose text equals its enclosing function; otherwise
    // `other.get()` inside `get` would inflate time/space complexity even
    // though it was correctly excluded from the SCC graph.
    let rejected_self_names = cpg
        .graph
        .calls()
        .filter(|call| !accepted_calls.contains(&call.id))
        .filter_map(|call| {
            let caller = enclosing_function(&cpg.graph, call.id, call.range.start)?;
            let caller_name = cpg.graph.node(caller)?.name()?;
            let snippet = source_snippet(cpg, call.range.start, call.range.end);
            let compact: String = snippet.chars().filter(|ch| !ch.is_whitespace()).collect();
            let head = compact.split('(').next().unwrap_or(&compact);
            (head.ends_with(caller_name)).then_some((call.id, caller_name.to_string()))
        })
        .collect::<Vec<_>>();
    for (call, caller_name) in rejected_self_names {
        for child in graph.ast_descendants(call) {
            if let Some(node) = graph.node_mut(child) {
                match &mut node.kind {
                    CpgNodeKind::Identifier { name, .. }
                    | CpgNodeKind::MemberAccess { member: name }
                        if name.as_ref() == caller_name =>
                    {
                        *name = "__pgmcp_scope_rejected_call__".into();
                    }
                    _ => {}
                }
            }
        }
    }
    graph
}

fn call_is_scope_compatible(
    graph: &CodePropertyGraph,
    caller: NodeId,
    target: NodeId,
    target_name: &str,
    is_method: bool,
    snippet: &str,
    same_name_count: usize,
) -> bool {
    let compact: String = snippet.chars().filter(|ch| !ch.is_whitespace()).collect();
    let head = compact.split('(').next().unwrap_or(&compact);
    let caller_owner = function_owner(graph, caller);
    let target_owner = function_owner(graph, target);

    if let Some(prefix) = head.strip_suffix(&format!(".{target_name}")) {
        let receiver = prefix
            .rsplit(|ch| ['.', ':'].contains(&ch))
            .next()
            .unwrap_or(prefix);
        return matches!(receiver, "self" | "this" | "cls") && caller_owner == target_owner;
    }
    if let Some(prefix) = head.strip_suffix(&format!("::{target_name}")) {
        let qualifier = prefix.rsplit("::").next().unwrap_or(prefix);
        if matches!(qualifier, "Self" | "self" | "super" | "crate") {
            return caller_owner == target_owner || qualifier == "crate" || qualifier == "super";
        }
        return target_owner.as_deref() == Some(qualifier);
    }
    if is_method {
        // A receiver-less method call can only be trusted when libcpg found one
        // possible target in this file, or when it is a literal self-call.
        return caller == target || same_name_count == 1;
    }
    caller == target || same_name_count == 1
}

fn function_owner(graph: &CodePropertyGraph, function: NodeId) -> Option<String> {
    graph
        .ast_ancestors(function)
        .into_iter()
        .find_map(|ancestor| {
            graph.node(ancestor).and_then(|node| match &node.kind {
                CpgNodeKind::Impl { for_type, .. } => for_type.as_deref().map(str::to_string),
                CpgNodeKind::Class { name, .. }
                | CpgNodeKind::Struct { name }
                | CpgNodeKind::Trait { name }
                | CpgNodeKind::Enum { name } => Some(name.to_string()),
                _ => None,
            })
        })
}

fn map_cpg_functions_to_symbols(
    cpg: &Cpg,
    symbols: &[&FunctionNodeRangeRow],
) -> HashMap<NodeId, i64> {
    cpg.graph
        .functions()
        .filter_map(|function| {
            let name = function.name()?;
            let line = function.range.start_line as i32 + 1;
            symbols
                .iter()
                .copied()
                .filter(|symbol| symbol.name == name)
                .min_by_key(|symbol| {
                    if symbol.start_line <= line && line <= symbol.end_line {
                        0
                    } else {
                        (symbol.start_line - line).abs()
                    }
                })
                .map(|symbol| (function.id, symbol.symbol_id))
        })
        .collect()
}

fn build_conservative_project_graph(
    raw_edges: &[RawCallEdgeRow],
    symbols: &HashMap<i64, &FunctionNodeRangeRow>,
    eligible_symbols: &HashSet<i64>,
    local_edges: &HashSet<SymbolEdge>,
    local_sites: &CallSites,
    min_confidence: f64,
    coverage: &mut Coverage,
) -> (ProjectCallGraph, CallSites) {
    let mut graph = DiGraphMap::new();
    let mut sites = local_sites.clone();
    for symbol in eligible_symbols {
        graph.add_node(*symbol);
    }
    for &(source, target) in local_edges {
        if eligible_symbols.contains(&source) && eligible_symbols.contains(&target) {
            graph.add_edge(source, target, ());
        }
    }

    for edge in raw_edges {
        let (Some(source), Some(target)) = (edge.source_symbol_id, edge.target_symbol_id) else {
            coverage.unresolved_edges += 1;
            continue;
        };
        if !eligible_symbols.contains(&source) || !eligible_symbols.contains(&target) {
            continue;
        }
        let confidence = edge.resolution_confidence.unwrap_or(0.0);
        if confidence < min_confidence {
            coverage.low_confidence_edges += 1;
            continue;
        }
        let kind = edge.resolution_kind.as_deref().unwrap_or("unresolved");
        if kind.contains("ambiguous") || kind.starts_with("bare_name") {
            coverage.ambiguous_edges += 1;
            continue;
        }
        let same_file = symbols.get(&source).zip(symbols.get(&target)).is_some_and(
            |(source_symbol, target_symbol)| source_symbol.file_id == target_symbol.file_id,
        );
        let trusted = if same_file {
            local_edges.contains(&(source, target))
        } else {
            matches!(kind, "exact_via_import" | "exact_via_binding")
        };
        if !trusted {
            coverage.ambiguous_edges += 1;
            continue;
        }
        graph.add_edge(source, target, ());
        coverage.trusted_persisted_edges += 1;
        if !same_file {
            let source_file = symbols
                .get(&source)
                .map(|symbol| symbol.relative_path.as_str())
                .unwrap_or("<unknown>");
            sites.entry((source, target)).or_default().push(json!({
                "file": source_file,
                "line": edge.source_line,
                "column": Value::Null,
                "target_raw": edge.target_raw,
                "resolution_kind": kind,
                "confidence": confidence,
                "evidence": "persisted_exact_cross_file",
            }));
        }
    }
    (graph, sites)
}

fn recursion_report(
    graph: &ProjectCallGraph,
    symbols: &HashMap<i64, &FunctionNodeRangeRow>,
    sites: &CallSites,
    complexities: &HashMap<i64, ComplexityPair>,
) -> (Vec<Value>, Vec<Value>) {
    let mut direct = graph
        .nodes()
        .filter(|symbol| graph.contains_edge(*symbol, *symbol))
        .filter_map(|symbol| {
            let row = symbols.get(&symbol)?;
            Some(json!({
                "symbol_id": symbol,
                "function": qualified_name(row),
                "file": row.relative_path,
                "location": location(row.start_line.max(1) as u32, 0),
                "call_sites": sites.get(&(symbol, symbol)).cloned().unwrap_or_default(),
                "complexity": complexities.get(&symbol).map(complexity_pair_json),
            }))
        })
        .collect::<Vec<_>>();
    direct.sort_by_key(value_key);

    let mut mutual = tarjan_scc(graph)
        .into_iter()
        .filter(|component| component.len() > 1)
        .map(|component| {
            let component_set: HashSet<i64> = component.iter().copied().collect();
            let members = component
                .iter()
                .filter_map(|symbol| {
                    let row = symbols.get(symbol)?;
                    Some(json!({
                        "symbol_id": symbol,
                        "function": qualified_name(row),
                        "file": row.relative_path,
                        "location": location(row.start_line.max(1) as u32, 0),
                        "complexity": complexities.get(symbol).map(complexity_pair_json),
                    }))
                })
                .collect::<Vec<_>>();
            let calls = graph
                .all_edges()
                .filter(|(source, target, _)| {
                    component_set.contains(source) && component_set.contains(target)
                })
                .map(|(source, target, _)| {
                    json!({
                        "source_symbol_id": source,
                        "target_symbol_id": target,
                        "call_sites": sites.get(&(source, target)).cloned().unwrap_or_default(),
                    })
                })
                .collect::<Vec<_>>();
            json!({
                "size": members.len(),
                "members": members,
                "calls": calls,
                "aggregate_complexity": aggregate_complexity(&component, complexities),
            })
        })
        .collect::<Vec<_>>();
    mutual.sort_by(|a, b| {
        b["size"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&a["size"].as_u64().unwrap_or(0))
            .then_with(|| value_key(a).cmp(&value_key(b)))
    });
    (direct, mutual)
}

fn aggregate_complexity(component: &[i64], complexities: &HashMap<i64, ComplexityPair>) -> Value {
    let worst_time = component
        .iter()
        .filter_map(|symbol| complexities.get(symbol).map(|pair| &pair.time))
        .reduce(worse_estimate);
    let worst_space = component
        .iter()
        .filter_map(|symbol| complexities.get(symbol).map(|pair| &pair.space))
        .reduce(worse_estimate);
    json!({
        "time": worst_time.map(complexity_json),
        "space": worst_space.map(|estimate| {
            let mut value = complexity_json(estimate);
            if estimate.class.is_better_than(&ComplexityClass::Linear) {
                value["recursive_stack_floor"] = json!("O(n)");
                value["recursive_stack_note"] = json!("Mutual recursion normally consumes linear stack without proven tail-call elimination or trampolining");
            }
            value
        }),
    })
}

fn worse_estimate<'a>(
    left: &'a ComplexityEstimate,
    right: &'a ComplexityEstimate,
) -> &'a ComplexityEstimate {
    if left.class.is_better_than(&right.class) {
        right
    } else {
        left
    }
}

fn complexity_pair_json(pair: &ComplexityPair) -> Value {
    json!({
        "time": complexity_json(&pair.time),
        "space": complexity_json(&pair.space),
    })
}

fn complexity_json(estimate: &ComplexityEstimate) -> Value {
    json!({
        "class": estimate.class.as_str(),
        "confidence": estimate.confidence,
        "justification": estimate.justification,
    })
}

fn group_symbols_by_file(
    symbols: &[FunctionNodeRangeRow],
) -> HashMap<i64, Vec<&FunctionNodeRangeRow>> {
    let mut out = HashMap::<i64, Vec<&FunctionNodeRangeRow>>::new();
    for symbol in symbols {
        out.entry(symbol.file_id).or_default().push(symbol);
    }
    out
}

fn normalize_analyses(values: Option<&[String]>) -> Result<HashSet<&'static str>, McpError> {
    let defaults = ["scc", "recursion", "time_complexity", "space_complexity"];
    let Some(values) = values.filter(|values| !values.is_empty()) else {
        return Ok(defaults.into_iter().collect());
    };
    let mut out = HashSet::new();
    for value in values {
        let canonical = match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "scc" | "sccs" | "strongly_connected_components" => "scc",
            "recursion" | "recursive" => "recursion",
            "time" | "time_complexity" => "time_complexity",
            "space" | "space_complexity" => "space_complexity",
            "typed_scc" | "typed_interprocedural_scc" => "typed_interprocedural_scc",
            "ownership" | "drop_glue" | "recursive_ownership" | "recursive_ownership_drop_glue" => {
                "recursive_ownership_drop_glue"
            }
            "stack" | "stack_risk" => "stack_risk",
            "generated" | "provenance" | "generated_code_provenance" => "generated_code_provenance",
            "traversal_complexity" | "memory_slope" | "traversal_complexity_memory_slope" => {
                "traversal_complexity_memory_slope"
            }
            "escape" | "representation_escape" => "representation_escape",
            "consensus" | "consensus_impact" => "consensus_impact",
            "equivalence"
            | "behavioral_equivalence"
            | "campaign"
            | "campaign_audit"
            | "campaign_stale_artifacts" => {
                return Err(McpError::invalid_params(
                    "behavioral equivalence and campaign audits use their dedicated tools",
                    None,
                ));
            }
            other => {
                return Err(McpError::invalid_params(
                    format!(
                        "unknown analysis '{other}'; expected classic SCC/complexity or a semantic snapshot analysis"
                    ),
                    None,
                ));
            }
        };
        out.insert(canonical);
    }
    Ok(out)
}

/// Canonical, stable ordering used by durable queued requests and their status
/// records. Validation is intentionally shared with the execution path.
pub fn normalized_analysis_names(values: Option<&[String]>) -> Result<Vec<String>, McpError> {
    let mut names = normalize_analyses(values)?
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
    names.sort_unstable();
    Ok(names)
}

fn source_snippet(cpg: &Cpg, start: u32, end: u32) -> String {
    cpg.source
        .get(start as usize..end as usize)
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(240)
        .collect()
}

fn qualified_name(row: &FunctionNodeRangeRow) -> String {
    row.scope_path.clone().unwrap_or_else(|| row.name.clone())
}

fn location(line: u32, column: u32) -> Value {
    json!({ "line": line, "column": column })
}

fn value_key(value: &Value) -> String {
    format!(
        "{}:{}:{}",
        value["file"].as_str().unwrap_or(""),
        value["location"]["line"].as_u64().unwrap_or(0),
        value["function"].as_str().unwrap_or("")
    )
}

/// Default production-only policy.  This is intentionally path based and
/// transparent in coverage stats; callers can opt in to every indexed file.
pub fn is_nonproduction_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let components = lower.split('/').collect::<Vec<_>>();
    const DIR_MARKERS: &[&str] = &[
        "test",
        "tests",
        "testing",
        "test_utils",
        "test-utils",
        "test_support",
        "test-support",
        "test_gen",
        "test-gen",
        "testkit",
        "test-kit",
        "testdata",
        "test_data",
        "spec",
        "specs",
        "fixture",
        "fixtures",
        "mock",
        "mocks",
        "bench",
        "benches",
        "benchmark",
        "benchmarks",
        "scratch",
        "tmp",
        "temp",
        "vendor",
        "vendored",
        "third_party",
        "node_modules",
        "target",
        "build",
        "dist",
        ".git",
        ".claude",
        ".codex",
        ".agents",
    ];
    if components
        .iter()
        .any(|component| DIR_MARKERS.contains(component))
    {
        return true;
    }
    let file = components.last().copied().unwrap_or("");
    file.contains("_test.")
        || file.contains("_tests.")
        || file.contains(".test.")
        || file.contains(".tests.")
        || file.contains("_spec.")
        || file.contains(".spec.")
        || file.starts_with("bench_")
        || file.contains("_bench.")
        || file.contains("_benches.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpg::anchor::LineIndex;

    #[test]
    fn production_filter_covers_reported_noise_sources() {
        assert!(is_nonproduction_path("vendor/foo/src/lib.rs"));
        assert!(is_nonproduction_path("scratch/experiment.rs"));
        assert!(is_nonproduction_path(
            ".claude/worktrees/stage-a/src/parser.rs"
        ));
        assert!(is_nonproduction_path("benches/parser.rs"));
        assert!(is_nonproduction_path("src/test_utils/generators.rs"));
        assert!(is_nonproduction_path("testkit/src/ctor.rs"));
        assert!(is_nonproduction_path("src/test_gen/simulation.rs"));
        assert!(is_nonproduction_path("src/testdata/parser/input.rs"));
        assert!(is_nonproduction_path("src/parser_test.rs"));
        assert!(is_nonproduction_path("src/parser_tests.rs"));
        assert!(is_nonproduction_path("src/bench_support.rs"));
        assert!(is_nonproduction_path("node_modules/pkg/index.js"));
        assert!(!is_nonproduction_path("src/parser.rs"));
        assert!(!is_nonproduction_path("src/contest.rs"));
    }

    #[test]
    fn analysis_names_are_normalized_and_rejected_conservatively() {
        let values = vec![
            "strongly-connected-components".to_string(),
            "time".to_string(),
        ];
        let normalized = normalize_analyses(Some(&values)).expect("valid names");
        assert!(normalized.contains("scc"));
        assert!(normalized.contains("time_complexity"));
        assert!(normalize_analyses(Some(&["guess".to_string()])).is_err());
    }

    #[test]
    fn project_scan_failures_are_grouped_into_actionable_categories() {
        assert_eq!(
            classify_cpg_failure("source changed on disk since indexing"),
            "stale_source"
        );
        assert_eq!(
            classify_cpg_failure("No such file or directory"),
            "missing_source"
        );
        assert_eq!(
            classify_cpg_failure("content is not recoverable"),
            "source_unavailable"
        );
        assert_eq!(classify_cpg_failure("parse build failed"), "cpg_build");
    }

    #[test]
    fn storage_limited_failure_is_counted_instead_of_omitted() {
        let file = FileRow {
            id: 1,
            relative_path: "src/large.rs".to_string(),
            language: "rust".to_string(),
            truncated: true,
        };
        let mut coverage = Coverage::default();

        record_cpg_failure(
            &mut coverage,
            &file,
            "source changed on disk since indexing".to_string(),
        );

        assert_eq!(coverage.failed_files, 1);
        assert_eq!(coverage.storage_limited_files_failed, 1);
        assert_eq!(coverage.failures_by_kind.get("stale_source"), Some(&1));
        assert_eq!(coverage.failure_examples.len(), 1);
        assert_eq!(coverage.failure_examples[0]["file"], "src/large.rs");
    }

    #[test]
    fn libcpg_locations_anchor_functions_to_durable_symbols() {
        let source = "\n  fn located() {\n      let value = 1;\n  }\n";
        let graph = crate::cpg::build::build(source, libcpg::Language::Rust).expect("Rust CPG");
        let cpg = Cpg {
            graph,
            source: source.to_string(),
            line_index: LineIndex::new(source),
            file_id: 7,
            relative_path: "src/lib.rs".into(),
            language: libcpg::Language::Rust,
        };
        let symbols = [FunctionNodeRangeRow {
            symbol_id: 42,
            file_id: 7,
            name: "located".into(),
            relative_path: "src/lib.rs".into(),
            language: "rust".into(),
            start_line: 2,
            end_line: 4,
            parent_id: None,
            scope_path: Some("located".into()),
            is_test_only: false,
        }];
        let symbol_refs = symbols.iter().collect::<Vec<_>>();
        let mapping = map_cpg_functions_to_symbols(&cpg, &symbol_refs);
        let function = cpg
            .graph
            .functions()
            .find(|node| node.name() == Some("located"))
            .expect("located function");

        assert_eq!(function.range.start_line + 1, 2);
        assert_eq!(function.range.start_col, 2);
        assert_eq!(mapping.get(&function.id), Some(&42));
    }

    #[test]
    fn unrelated_method_receivers_are_not_recursion_evidence() {
        let source = r#"
            struct A;
            impl A {
                fn get(&self) { self.get(); }
                fn inspect(&self, other: &A) { other.get(); }
            }
        "#;
        let graph = crate::cpg::build::build(source, libcpg::Language::Rust).expect("Rust CPG");
        let cpg = Cpg {
            graph,
            source: source.to_string(),
            line_index: LineIndex::new(source),
            file_id: 1,
            relative_path: "src/lib.rs".into(),
            language: libcpg::Language::Rust,
        };
        let counts = cpg
            .graph
            .functions()
            .fold(HashMap::new(), |mut out, function| {
                if let Some(name) = function.name() {
                    *out.entry(name.to_string()).or_insert(0) += 1;
                }
                out
            });
        let accepted = validated_calls(&cpg, &counts);
        assert!(
            accepted
                .iter()
                .any(|call| call.snippet.contains("self.get"))
        );
        assert!(
            !accepted
                .iter()
                .any(|call| call.snippet.contains("other.get"))
        );
    }

    #[test]
    fn rust_field_access_is_not_a_recursive_call() {
        let source = r#"
            struct Trie { trie_snapshot: usize }
            impl Trie {
                fn trie_snapshot(&self) -> usize { self.trie_snapshot }
            }
        "#;
        let graph = crate::cpg::build::build(source, libcpg::Language::Rust).expect("Rust CPG");
        let cpg = Cpg {
            graph,
            source: source.to_string(),
            line_index: LineIndex::new(source),
            file_id: 1,
            relative_path: "src/lib.rs".into(),
            language: libcpg::Language::Rust,
        };
        let counts = cpg
            .graph
            .functions()
            .fold(HashMap::new(), |mut out, function| {
                if let Some(name) = function.name() {
                    *out.entry(name.to_string()).or_insert(0) += 1;
                }
                out
            });
        assert!(validated_calls(&cpg, &counts).iter().all(|call| {
            !(call.source == call.target && call.snippet.contains("trie_snapshot"))
        }));
    }

    #[test]
    fn rust_bare_call_does_not_imply_self_method_dispatch() {
        let source = r#"
            fn read_uv() {}
            struct Parser;
            impl Parser {
                fn read_uv(&self) { read_uv(); }
            }
        "#;
        let graph = crate::cpg::build::build(source, libcpg::Language::Rust).expect("Rust CPG");
        let cpg = Cpg {
            graph,
            source: source.to_string(),
            line_index: LineIndex::new(source),
            file_id: 1,
            relative_path: "src/lib.rs".into(),
            language: libcpg::Language::Rust,
        };
        let counts = cpg
            .graph
            .functions()
            .fold(HashMap::new(), |mut out, function| {
                if let Some(name) = function.name() {
                    *out.entry(name.to_string()).or_insert(0) += 1;
                }
                out
            });
        let calls = validated_calls(&cpg, &counts);
        let bare = calls
            .iter()
            .find(|call| call.snippet.contains("read_uv()"))
            .expect("bare read_uv call");
        assert_ne!(bare.source, bare.target);
        assert!(function_owner(&cpg.graph, bare.target).is_none());
    }

    #[test]
    fn project_scc_graph_excludes_name_only_edges() {
        let source = FunctionNodeRangeRow {
            symbol_id: 1,
            file_id: 10,
            name: "get".into(),
            relative_path: "src/a.rs".into(),
            language: "rust".into(),
            start_line: 1,
            end_line: 3,
            parent_id: Some(100),
            scope_path: Some("A::get".into()),
            is_test_only: false,
        };
        let target = FunctionNodeRangeRow {
            symbol_id: 2,
            file_id: 20,
            name: "get".into(),
            relative_path: "src/b.rs".into(),
            language: "rust".into(),
            start_line: 1,
            end_line: 3,
            parent_id: Some(200),
            scope_path: Some("B::get".into()),
            is_test_only: false,
        };
        let rows = [source, target];
        let symbols = rows.iter().map(|row| (row.symbol_id, row)).collect();
        let eligible = HashSet::from([1, 2]);
        let raw = RawCallEdgeRow {
            source_file_id: 10,
            source_symbol_id: Some(1),
            target_file_id: Some(20),
            target_symbol_id: Some(2),
            target_raw: "get".into(),
            source_line: 2,
            resolution_kind: Some("bare_name_unique".into()),
            resolution_confidence: Some(0.7),
        };
        let mut coverage = Coverage::default();
        let (graph, _) = build_conservative_project_graph(
            &[raw],
            &symbols,
            &eligible,
            &HashSet::new(),
            &HashMap::new(),
            0.9,
            &mut coverage,
        );
        assert_eq!(graph.edge_count(), 0);
        assert_eq!(coverage.low_confidence_edges, 1);
    }
}
