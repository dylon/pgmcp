//! `tool_taint_analysis` — source→sink taint (graph-roadmap Phase 2.1; Newsome-Song
//! NDSS 2005; CPG reachability framing Yamaguchi et al. S&P 2014).
//!
//! For languages with a def-use backend (currently Rust) this runs a **real
//! intraprocedural data-flow analysis**: a finding requires that a value
//! *derived from* a taint source *reaches* a dangerous sink without passing a
//! sanitizer (`crate::code_analysis::taint_dataflow`). Languages without a
//! def-use backend fall back to the previous regex source/sink *co-occurrence*
//! heuristic — separated and labeled, so real flows aren't confused with
//! review candidates.

#![allow(unused_imports)]

use regex::Regex;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;
use sqlx::PgPool;
use std::sync::atomic::Ordering;

use futures::TryStreamExt;

use crate::code_analysis::taint_dataflow::{TaintFinding, analyze_function};
use crate::code_analysis::taint_interproc::{InterprocFinding, analyze_file, analyze_project};
use crate::code_analysis::taint_spec::TaintSpec;
use crate::context::SystemContext;
use crate::cpg::CpgService;
use crate::mcp::server::TaintAnalysisParams;
use crate::mcp::tools::sema_helpers::effects::symbols_with_any_effect_limited;
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err, project_id_or_err};
use crate::parsing::LanguageRegistry;
use crate::parsing::type_tags::vocabulary::{
    EFFECT_CRYPTO, EFFECT_DATABASE, EFFECT_FILESYSTEM, EFFECT_NETWORK,
};

/// Languages whose backend implements `extract_dataflow` (real flow). Others
/// use the regex co-occurrence fallback. Append as backends grow.
pub(crate) const DATAFLOW_LANGUAGES: &[&str] = &["rust"];

const DEFAULT_TAINT_FINDING_LIMIT: i32 = 30;
const MAX_TAINT_FINDING_LIMIT: i32 = 500;

/// One real source→sink flow, tagged with its file and language. Shared by
/// `taint_analysis` and `injection_candidates`.
pub(crate) struct DataflowHit {
    pub path: String,
    pub language: String,
    pub finding: TaintFinding,
}

/// An interprocedural taint finding tagged with its file (Phase 3.4).
pub(crate) struct InterprocHit {
    pub path: String,
    pub language: String,
    pub finding: InterprocFinding,
}

/// Run the real taint engine over every def-use-capable file in the project.
/// Fetches only `DATAFLOW_LANGUAGES` files (so the regex fallback owns the
/// rest). Each file yields both intraprocedural findings (per function) and
/// interprocedural findings (source-tainted arg → callee param → sink, via
/// within-file summaries, Phase 3.4) from one extraction pass. Pure CPU per
/// file; no transaction.
#[allow(clippy::type_complexity)]
pub(crate) async fn scan_project_dataflow(
    pool: &PgPool,
    project_id: i32,
    limit: usize,
    sink_kinds: Option<&[&str]>,
) -> Result<(Vec<DataflowHit>, Vec<InterprocHit>), sqlx::Error> {
    if limit == 0 {
        return Ok((Vec::new(), Vec::new()));
    }

    let mut out = Vec::new();
    let mut interproc = Vec::new();
    let mut rows = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT relative_path, language, content
         FROM indexed_files
         WHERE project_id = $1 AND content IS NOT NULL AND language = ANY($2)
         ORDER BY id",
    )
    .bind(project_id)
    .bind(DATAFLOW_LANGUAGES)
    .fetch(pool);

    while out.len() < limit || interproc.len() < limit {
        let Some((path, lang, content)) = rows.try_next().await? else {
            break;
        };
        let Some(c) = content else { continue };
        let Some(backend) = LanguageRegistry::for_language(&lang) else {
            continue;
        };
        let dfs = backend.extract_dataflow(&c);
        if out.len() < limit {
            for df in &dfs {
                for finding in analyze_function(df) {
                    if sink_kinds
                        .map(|allowed| !allowed.contains(&finding.sink_kind.as_str()))
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    out.push(DataflowHit {
                        path: path.clone(),
                        language: lang.clone(),
                        finding,
                    });
                    if out.len() >= limit {
                        break;
                    }
                }
                if out.len() >= limit {
                    break;
                }
            }
        }
        if interproc.len() < limit {
            for finding in analyze_file(&dfs) {
                if sink_kinds
                    .map(|allowed| !allowed.contains(&finding.sink_kind.as_str()))
                    .unwrap_or(false)
                {
                    continue;
                }
                interproc.push(InterprocHit {
                    path: path.clone(),
                    language: lang.clone(),
                    finding,
                });
                if interproc.len() >= limit {
                    break;
                }
            }
        }
    }
    drop(rows);
    Ok((out, interproc))
}

pub async fn tool_taint_analysis(
    ctx: &SystemContext,
    params: TaintAnalysisParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "taint_analysis", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project = params.project.trim();
    let project_id = project_id_or_err(ctx, project).await?;
    let pool = pool_or_err(ctx)?;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_TAINT_FINDING_LIMIT)
        .clamp(1, MAX_TAINT_FINDING_LIMIT) as usize;

    // Real source→sink flows (def-use backends): intraprocedural + (Phase 3.4)
    // interprocedural via within-file summaries.
    let (intra_hits, interproc_hits) =
        scan_project_dataflow(pool, project_id, limit, None)
            .await
            .map_err(|e| McpError::internal_error(format!("Dataflow scan failed: {}", e), None))?;
    let dataflow_findings: Vec<serde_json::Value> = intra_hits
        .into_iter()
        .map(|h| {
            json!({
                "file": h.path,
                "language": h.language,
                "function": h.finding.function,
                "source_kind": h.finding.source_kind,
                "source_line": h.finding.source_line,
                "sink_kind": h.finding.sink_kind,
                "sink_callee": h.finding.sink_callee,
                "sink_line": h.finding.sink_line,
                "flow_hops": h.finding.path.len(),
            })
        })
        .collect();

    let interprocedural_findings: Vec<serde_json::Value> = interproc_hits
        .into_iter()
        .map(|h| {
            json!({
                "file": h.path,
                "language": h.language,
                "caller": h.finding.caller,
                "source_kind": h.finding.source_kind,
                "source_line": h.finding.source_line,
                "callee": h.finding.callee,
                "param_index": h.finding.param_index,
                "call_line": h.finding.call_line,
                "sink_kind": h.finding.sink_kind,
            })
        })
        .collect();

    // Whole-project IFDS (scope="project"): additive `cross_file_findings` over
    // the CPG + resolved call graph. Default "file" preserves today's behavior
    // and cost. A project-scope failure degrades gracefully (ADR-021: error!),
    // preserving the file-scope findings above rather than failing the tool.
    let scope = params
        .scope
        .as_deref()
        .unwrap_or("file")
        .trim()
        .to_ascii_lowercase();
    let mut cross_file_findings: Vec<serde_json::Value> = Vec::new();
    let mut cross_file_note: Option<String> = None;
    if scope == "project" {
        let mut spec = TaintSpec::default();
        if let Some(mc) = params.min_confidence {
            spec.min_conf = mc;
        }
        match analyze_project(pool, &CpgService, project_id, &spec, limit).await {
            Ok(findings) => {
                cross_file_findings = findings
                    .iter()
                    .map(|f| {
                        json!({
                            "caller_symbol_id": f.caller_symbol_id,
                            "caller": f.caller,
                            "caller_file": f.caller_file,
                            "source_kind": f.source_kind,
                            "source_line": f.source_line,
                            "call_line": f.call_line,
                            "callee_symbol_id": f.callee_symbol_id,
                            "callee": f.callee,
                            "callee_file": f.callee_file,
                            "callee_project": f.callee_project,
                            "param_index": f.param_index,
                            "sink_kind": f.sink_kind,
                            "sink_line": f.sink_line,
                            "witness": f.witness.iter().map(|h| json!({
                                "symbol": h.symbol, "file": h.file, "line": h.line,
                            })).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                if cross_file_findings.is_empty() {
                    cross_file_note = Some(
                        "No cross-file taint flows found (or no Rust CPG-backed callers). \
                         Parsed-code def-use sharpens as the libcpg DFG enrichment lands."
                            .to_string(),
                    );
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "project-scope taint analysis failed; \
                    returning file-scope findings only");
                cross_file_note = Some(format!(
                    "project-scope analysis failed: {e}; file-scope results stand"
                ));
            }
        }
    }

    // Regex source/sink co-occurrence for languages without a def-use backend.
    let source_re = Regex::new(
        r"(?m)\b(req\.body|req\.params|req\.query|request\.json|request\.form|request\.args|argv|env::var|std::env::var|getenv|input\(\)|stdin)\b",
    )
    .expect("source regex");
    let sink_re = Regex::new(
        r"(?m)\b(Command::new|exec\(|eval\(|spawn_shell|subprocess\.run|os\.system|sql\.query\(|execute\(|Runtime\.exec|shell_exec|sqlx::query_unchecked)\b",
    )
    .expect("sink regex");
    let mut rows = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT relative_path, language, content
         FROM indexed_files
         WHERE project_id = $1 AND content IS NOT NULL AND NOT (language = ANY($2))
         ORDER BY id",
    )
    .bind(project_id)
    .bind(DATAFLOW_LANGUAGES)
    .fetch(pool);
    let mut heuristic_findings: Vec<serde_json::Value> = Vec::new();
    while heuristic_findings.len() < limit {
        let Some((path, lang, content)) = rows
            .try_next()
            .await
            .map_err(|e| McpError::internal_error(format!("Scan failed: {}", e), None))?
        else {
            break;
        };
        let Some(c) = content else { continue };
        let sources: Vec<u32> = source_re
            .find_iter(&c)
            .map(|m| c[..m.start()].bytes().filter(|b| *b == b'\n').count() as u32 + 1)
            .collect();
        let sinks: Vec<u32> = sink_re
            .find_iter(&c)
            .map(|m| c[..m.start()].bytes().filter(|b| *b == b'\n').count() as u32 + 1)
            .collect();
        if sources.is_empty() || sinks.is_empty() {
            continue;
        }
        heuristic_findings.push(json!({
            "file": path,
            "language": lang,
            "source_lines": sources,
            "sink_lines": sinks,
        }));
    }
    drop(rows);

    let io_effects = vec![
        EFFECT_NETWORK.to_string(),
        EFFECT_FILESYSTEM.to_string(),
        EFFECT_DATABASE.to_string(),
        EFFECT_CRYPTO.to_string(),
    ];
    let effect_symbol_limit = i64::from(MAX_TAINT_FINDING_LIMIT);
    let io_symbols =
        symbols_with_any_effect_limited(pool, project_id, &io_effects, effect_symbol_limit)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(symbol_id, file_id, name, scope_path)| {
                json!({
                    "symbol_id": symbol_id,
                    "file_id": file_id,
                    "name": name,
                    "scope_path": scope_path,
                })
            })
            .collect::<Vec<_>>();

    json_result(&json!({
        "project": project,
        "scope": scope,
        "limit": limit,
        "effect_symbol_limit": effect_symbol_limit,
        "dataflow_findings": dataflow_findings,
        "interprocedural_findings": interprocedural_findings,
        "cross_file_findings": cross_file_findings,
        "cross_file_note": cross_file_note,
        "heuristic_findings": heuristic_findings,
        "io_effect_symbols": io_symbols,
        "guidance": "`dataflow_findings` are REAL intraprocedural source→sink flows (Rust): a value from a \
            taint source (env/argv/stdin/request) provably reaches a dangerous sink (command/sql/eval/deserialize/\
            path) without passing a sanitizer — high confidence. `interprocedural_findings` (Phase 3.4) extend \
            this ACROSS function boundaries within a file: a source-tainted argument reaches a sink inside a \
            called helper (via the callee's param→sink summary, bounded IFDS) — `caller` passes the tainted arg \
            at `call_line` into `callee` param `param_index`, which routes it to a `sink_kind` sink. \
            `cross_file_findings` (P7c, only when `scope=\"project\"`) are WHOLE-PROJECT interprocedural flows: \
            IFDS over P7b's Code Property Graph (SSA-grade def-use) + P7a's resolved call graph, so a source in \
            one file reaches a sink in ANOTHER file through the call graph — each carries the caller/callee \
            `file:line`, `param_index`, `sink_kind`, and a `witness` chain; `callee_symbol_id = -1` marks an \
            opaque/external callee modeled by the configurable taint spec. `scope=\"file\"` (default) preserves \
            the within-file behavior and cost. `heuristic_findings` are the older regex source/sink \
            *co-occurrence* in one file (languages without a def-use backend yet): review candidates, not \
            confirmed flows. `io_effect_symbols` lists symbols carrying network/filesystem/database/crypto effects."
    }))
}
