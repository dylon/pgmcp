//! Import-aware command, SQL, and evaluation injection candidates.
//!
//! This is a filtered projection of libcpg's bounded project-wide taint
//! analysis. A candidate therefore carries the same typed source, sink,
//! witness, resolution, and completeness evidence as `taint_analysis`; no
//! source-text regex fallback is mixed into the result.

use std::sync::atomic::Ordering;

use libcpg::{IfdsCaps, TaintCatalog};
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::cpg::live::LiveProject;
use crate::mcp::server::InjectionCandidatesParams;
use crate::mcp::tools::sema_helpers::effects::symbols_with_effect_limited;
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err, project_id_or_err};
use crate::parsing::type_tags::vocabulary::EFFECT_DATABASE;

const DEFAULT_INJECTION_FINDING_LIMIT: i32 = 50;
const MAX_INJECTION_FINDING_LIMIT: i32 = 500;
const DEFAULT_MIN_CONFIDENCE: f32 = 0.5;

pub async fn tool_injection_candidates(
    ctx: &SystemContext,
    params: InjectionCandidatesParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "injection_candidates", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project = params.project.trim();
    let project_id = project_id_or_err(ctx, project).await?;
    let pool = pool_or_err(ctx)?;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_INJECTION_FINDING_LIMIT)
        .clamp(1, MAX_INJECTION_FINDING_LIMIT) as usize;
    let kind = params
        .kind
        .as_deref()
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    if !matches!(kind.as_str(), "all" | "sql" | "shell") {
        return Err(McpError::invalid_params(
            format!("kind must be one of: all, sql, shell; got '{kind}'"),
            None,
        ));
    }
    let min_confidence = params.min_confidence.unwrap_or(DEFAULT_MIN_CONFIDENCE);
    validate_min_confidence(min_confidence)?;

    let live = LiveProject::load(pool, project_id).await?;
    let total_nodes = live.total_nodes;
    let total_edges = live.total_edges;
    let analysis = live.into_program()?.taint(
        &TaintCatalog::builtin_generic(),
        &IfdsCaps::default(),
        min_confidence,
    )?;
    let matching = analysis
        .findings
        .iter()
        .filter(|finding| sink_allowed(&kind, &finding.sink_class))
        .collect::<Vec<_>>();
    let total_findings = matching.len();
    let returned_findings = total_findings.min(limit);
    let injection_findings = matching.into_iter().take(limit).collect::<Vec<_>>();

    let effect_symbol_limit = i64::from(MAX_INJECTION_FINDING_LIMIT);
    let database_effect_symbols =
        symbols_with_effect_limited(pool, project_id, EFFECT_DATABASE, effect_symbol_limit)
            .await
            .map_err(|error| {
                McpError::internal_error(
                    format!("injection effect-symbol enrichment failed: {error}"),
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
        "kind": kind,
        "scope": "project",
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
        "injection_findings": injection_findings,
        "effect_symbol_limit": effect_symbol_limit,
        "database_effect_symbols": database_effect_symbols,
        "guidance": "Each candidate is an advisory, import-aware libcpg flow from attacker-controlled input to a command, SQL, or evaluation sink. Prefer argv APIs without a shell and parameterized SQL. A negative claim is justified only when `complete` is true; inspect solver, resolution, unsupported-language, and truncation evidence first."
    }))
}

fn sink_allowed(kind: &str, sink_class: &str) -> bool {
    match kind {
        "sql" => sink_class == "sql",
        "shell" => sink_class == "command",
        "all" => matches!(sink_class, "command" | "sql" | "eval"),
        _ => false,
    }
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
    fn sink_filter_matches_the_public_kind_contract() {
        assert!(sink_allowed("all", "command"));
        assert!(sink_allowed("all", "sql"));
        assert!(sink_allowed("all", "eval"));
        assert!(!sink_allowed("all", "path"));
        assert!(sink_allowed("sql", "sql"));
        assert!(!sink_allowed("sql", "command"));
        assert!(sink_allowed("shell", "command"));
        assert!(!sink_allowed("shell", "sql"));
        assert!(!sink_allowed("unknown", "sql"));
    }

    #[test]
    fn confidence_validation_rejects_non_finite_and_out_of_range_values() {
        assert!(validate_min_confidence(0.0).is_ok());
        assert!(validate_min_confidence(1.0).is_ok());
        assert!(validate_min_confidence(-1.0).is_err());
        assert!(validate_min_confidence(2.0).is_err());
        assert!(validate_min_confidence(f32::NAN).is_err());
        assert!(validate_min_confidence(f32::NEG_INFINITY).is_err());
    }
}
