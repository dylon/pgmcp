//! `motif_census` — complete directed triads and bounded four-node graphlets.

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;
use std::sync::atomic::Ordering;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::{
    MAX_GRAPHLET_NODES, MAX_TRIAD_NODES, MotifOptions, TRIAD_NAMES, motif_census,
};
use crate::mcp::server::MotifCensusParams;
use crate::mcp::tools::fix_helpers::load_import_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};

pub async fn tool_motif_census(
    ctx: &SystemContext,
    params: MotifCensusParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "motif_census", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let bundle = load_import_graph(ctx, project_id).await?;

    let options = MotifOptions::default();
    let result = motif_census(&bundle.graph.graph, &options)
        .map_err(|error| McpError::internal_error(error.to_string(), None))?;

    let triads: Vec<_> = TRIAD_NAMES
        .iter()
        .zip(result.triads.iter())
        .map(|(name, count)| json!({"motif": name, "count": count}))
        .collect();
    let effect_breakdown: Vec<serde_json::Value> = if let Some(pool) = ctx.db().pool() {
        crate::mcp::tools::sema_helpers::effects::effect_counts(pool, project_id)
            .await
            .map_err(|error| {
                McpError::internal_error(
                    format!("motif-census effect-breakdown query failed: {error}"),
                    None,
                )
            })?
            .into_iter()
            .map(|(effect, count)| json!({ "effect": effect, "count": count }))
            .collect()
    } else {
        Vec::new()
    };

    json_result(&json!({
        "effect_breakdown": effect_breakdown,
        "project": params.project,
        "n_nodes": bundle.graph.graph.node_count(),
        "n_edges": bundle.graph.graph.edge_count(),
        "triads": triads,
        "graphlets_4": {
            "cliques": result.graphlets_4[0],
            "directed_stars": result.graphlets_4[1],
        },
        "limits": {
            "max_nodes_triads": options.max_nodes_triads.min(MAX_TRIAD_NODES),
            "max_nodes_graphlets": options.max_nodes_graphlets.min(MAX_GRAPHLET_NODES),
        },
        "complete": true,
        "guidance": "The complete Davis–Leinhardt census classifies every unordered file triple exactly once. High 030T can indicate transitive layering; 030C is a directed three-cycle; dense 300 and four-clique counts can indicate tightly coupled clusters. Treat counts as topology evidence, not a diagnosis in isolation.",
        "rebaseline": "libcpg's complete 16-class taxonomy replaces pgmcp's former collapsed 111D/111U and 120D/120U/120C buckets. Both node budgets are checked before enumeration, so success is complete and oversized projects fail explicitly instead of silently omitting four-node graphlets."
    }))
}
