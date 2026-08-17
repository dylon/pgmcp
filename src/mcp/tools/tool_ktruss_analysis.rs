//! `tool_ktruss_analysis` — deterministic k-truss decomposition (SOTA Phase
//! 2.2; [Wang and Cheng 2012](https://doi.org/10.14778/2311906.2311909)).

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;
use std::sync::atomic::Ordering;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::k_truss_decomposition;
use crate::mcp::server::KtrussAnalysisParams;
use crate::mcp::tools::fix_helpers::load_import_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};

pub async fn tool_ktruss_analysis(
    ctx: &SystemContext,
    params: KtrussAnalysisParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "ktruss_analysis", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let bundle = load_import_graph(ctx, project_id).await?;
    let result = k_truss_decomposition(&bundle.graph.graph).map_err(|error| {
        McpError::internal_error(format!("libcpg k-truss analysis failed: {error}"), None)
    })?;

    let limit = params.limit.unwrap_or(50);
    let min_truss = params.min_truss.unwrap_or(3);

    let mut rows: Vec<(String, String, u32)> = result
        .edge_trussness
        .iter()
        .filter_map(|(&(a, b), &t)| {
            if t < min_truss {
                return None;
            }
            let an = bundle.graph.graph.node_weight(a)?;
            let bn = bundle.graph.graph.node_weight(b)?;
            Some((an.relative_path.clone(), bn.relative_path.clone(), t))
        })
        .collect();
    rows.sort_by(|x, y| {
        y.2.cmp(&x.2)
            .then_with(|| x.0.cmp(&y.0))
            .then_with(|| x.1.cmp(&y.1))
    });
    rows.truncate(limit.max(0) as usize);

    let edges: Vec<_> = rows
        .iter()
        .map(|(s, t, k)| json!({"source": s, "target": t, "trussness": k}))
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
        "max_truss": result.max_truss,
        "min_truss_filter": min_truss,
        "edges": edges,
        "guidance": "Trussness k is the highest k for which every retained edge sits in at least k−2 retained triangles. Results use libcpg's canonical ordered peel over a simple undirected view: direction is forgotten, reciprocal/parallel edges are deduplicated, loops are ignored, and an edgeless graph has max_truss 0. This is the deterministic semantic re-baseline. High trussness suggests a dense cohesive module; low trussness on a critical edge suggests a fragile link."
    }))
}
