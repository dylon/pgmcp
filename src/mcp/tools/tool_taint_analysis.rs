//! Live Code Property Graph (CPG) taint analysis.
//!
//! The tool delegates all source, sink, sanitizer, data-flow, and
//! interprocedural semantics to libcpg. `file` scope runs one bounded
//! Information Flow through Distributive Subsets (IFDS) analysis per live
//! file; `project` scope composes those same graphs with import and call
//! resolution before solving. No source-text parser or regex fallback exists
//! in this adapter.

use std::sync::atomic::Ordering;

use libcpg::{IfdsCaps, TaintCatalog};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::cpg::live::{LiveProject, LiveTaintFinding};
use crate::mcp::server::TaintAnalysisParams;
use crate::mcp::tools::sema_helpers::effects::symbols_with_any_effect_limited;
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err, project_id_or_err};
use crate::parsing::type_tags::vocabulary::{
    EFFECT_CRYPTO, EFFECT_DATABASE, EFFECT_FILESYSTEM, EFFECT_NETWORK,
};

const DEFAULT_TAINT_FINDING_LIMIT: i32 = 30;
const MAX_TAINT_FINDING_LIMIT: i32 = 500;
const DEFAULT_MIN_CONFIDENCE: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FindingChannel {
    Intraprocedural,
    Interprocedural,
    CrossFile,
}

fn finding_channel(finding: &LiveTaintFinding) -> FindingChannel {
    if finding.cross_file {
        FindingChannel::CrossFile
    } else if finding.interprocedural {
        FindingChannel::Interprocedural
    } else {
        FindingChannel::Intraprocedural
    }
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
    let scope = params
        .scope
        .as_deref()
        .unwrap_or("file")
        .trim()
        .to_ascii_lowercase();
    if !matches!(scope.as_str(), "file" | "project") {
        return Err(McpError::invalid_params(
            format!("scope must be one of: file, project; got '{scope}'"),
            None,
        ));
    }
    let min_confidence = params.min_confidence.unwrap_or(DEFAULT_MIN_CONFIDENCE);
    validate_min_confidence(min_confidence)?;

    let live = LiveProject::load(pool, project_id).await?;
    let total_nodes = live.total_nodes;
    let total_edges = live.total_edges;
    let catalog = TaintCatalog::builtin_generic();
    let caps = IfdsCaps::default();
    let analysis = if scope == "project" {
        live.into_program()?
            .taint(&catalog, &caps, min_confidence)?
    } else {
        live.taint_files(&catalog, &caps, min_confidence)?
    };

    let total_findings = analysis.findings.len();
    let returned_findings = total_findings.min(limit);
    let mut dataflow_findings = Vec::new();
    let mut interprocedural_findings = Vec::new();
    let mut cross_file_findings = Vec::new();
    for finding in analysis.findings.iter().take(limit) {
        match finding_channel(finding) {
            FindingChannel::Intraprocedural => dataflow_findings.push(finding),
            FindingChannel::Interprocedural => interprocedural_findings.push(finding),
            FindingChannel::CrossFile => cross_file_findings.push(finding),
        }
    }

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
            .map_err(|error| {
                McpError::internal_error(
                    format!("taint effect-symbol enrichment failed: {error}"),
                    None,
                )
            })?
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

    let modeled_scope_complete = analysis.complete;
    let complete = modeled_scope_complete && analysis.unsupported_by_language.is_empty();
    json_result(&json!({
        "project": project,
        "scope": scope,
        "min_confidence": min_confidence,
        "limit": limit,
        "total_findings": total_findings,
        "returned_findings": returned_findings,
        "omitted_findings": total_findings.saturating_sub(returned_findings),
        "truncated": total_findings > returned_findings,
        "complete": complete,
        "modeled_scope_complete": modeled_scope_complete,
        "analyzed_files": analysis.analyzed_files,
        "unsupported_by_language": analysis.unsupported_by_language,
        "live_cpg_nodes": total_nodes,
        "live_cpg_edges_before_overlays": total_edges,
        "solver_runs": analysis.runs,
        "resolution": analysis.resolution,
        "dataflow_findings": dataflow_findings,
        "interprocedural_findings": interprocedural_findings,
        "cross_file_findings": cross_file_findings,
        "effect_symbol_limit": effect_symbol_limit,
        "io_effect_symbols": io_symbols,
        "guidance": "Findings are advisory libcpg source-to-sink flows over typed CPG relations. `dataflow_findings` stay within one function; `interprocedural_findings` cross a resolved summary boundary in one file; `cross_file_findings` cross an import-aware file boundary. A negative claim is justified only when `complete` is true. Inspect `solver_runs`, `resolution`, `unsupported_by_language`, and `truncated` before interpreting an empty or limited result."
    }))
}

fn validate_min_confidence(value: f32) -> Result<(), McpError> {
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Ok(())
    } else {
        Err(McpError::invalid_params(
            "min_confidence must be finite and in the inclusive range [0, 1]",
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confidence_validation_is_total_at_boundaries_and_non_finite_values() {
        assert!(validate_min_confidence(0.0).is_ok());
        assert!(validate_min_confidence(1.0).is_ok());
        assert!(validate_min_confidence(-0.01).is_err());
        assert!(validate_min_confidence(1.01).is_err());
        assert!(validate_min_confidence(f32::NAN).is_err());
        assert!(validate_min_confidence(f32::INFINITY).is_err());
    }
}
