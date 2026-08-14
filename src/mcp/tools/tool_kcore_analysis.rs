//! `tool_kcore_analysis` — K-core decomposition (SOTA Phase 2.1, Seidman 1983).

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;
use std::sync::atomic::Ordering;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::to_projection;
use crate::mcp::server::KcoreAnalysisParams;
use crate::mcp::tools::fix_helpers::load_import_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};
use libcpg::analysis::k_core_decomposition;

pub async fn tool_kcore_analysis(
    ctx: &SystemContext,
    params: KcoreAnalysisParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "kcore_analysis", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let bundle = load_import_graph(ctx, project_id).await?;
    let (projection, back_map) = to_projection(&bundle.graph.graph, |_| 1.0);
    let result = k_core_decomposition(&projection).map_err(|error| {
        McpError::internal_error(format!("libcpg k-core analysis failed: {error}"), None)
    })?;
    let min_core = params.min_core.unwrap_or(0);
    let limit = params.limit.unwrap_or(50);

    let mut rows: Vec<(String, u32)> = back_map
        .iter()
        .zip(result.coreness.iter().copied())
        .filter_map(|(ni, c)| {
            if c < min_core {
                return None;
            }
            bundle
                .graph
                .graph
                .node_weight(*ni)
                .map(|n| (n.relative_path.clone(), c))
        })
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(limit.max(0) as usize);

    let files: Vec<_> = rows
        .iter()
        .map(|(p, c)| json!({"path": p, "coreness": c}))
        .collect();
    // Shadow-ASR channel (Phase D2b): per-effect symbol-count breakdown
    // for the project. Universal enrichment — every tool benefits from
    // surfacing the effect distribution alongside its primary output.
    // Gracefully degrades to empty when the project lookup or
    // shadow-ASR data isn't populated.
    let effect_breakdown: Vec<serde_json::Value> = (async {
        let Some(pool) = ctx.db().pool() else {
            return Vec::new();
        };
        let project_id_opt: Option<i32> =
            sqlx::query_scalar("SELECT id FROM projects WHERE name = $1")
                .bind(&params.project)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);
        match project_id_opt {
            Some(pid) => crate::mcp::tools::sema_helpers::effects::effect_counts(pool, pid)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(eff, count)| serde_json::json!({ "effect": eff, "count": count }))
                .collect(),
            None => Vec::new(),
        }
    })
    .await;

    json_result(&json!({
        "effect_breakdown": effect_breakdown,
        "project": params.project,
        "max_core": result.max_core,
        "min_core_filter": min_core,
        "files": files,
        "guidance": "Coreness = highest k such that the file belongs to a subgraph where every node has at least k undirected neighbours. High coreness = load-bearing structural backbone."
    }))
}
