//! `tool_personalized_pagerank` — personalized PageRank with restart, following
//! [Tong, Faloutsos, and Pan](https://doi.org/10.1109/ICDM.2006.70), for the
//! state-of-the-art graph-analysis roadmap's Phase 2.3.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use petgraph::graph::NodeIndex;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::personalized_pagerank;
use crate::mcp::server::PersonalizedPagerankParams;
use crate::mcp::tools::fix_helpers::load_import_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};

pub async fn tool_personalized_pagerank(
    ctx: &SystemContext,
    params: PersonalizedPagerankParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "personalized_pagerank", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let damping = params.damping.unwrap_or(0.85);
    if !damping.is_finite() || !(0.0..=1.0).contains(&damping) {
        return Err(McpError::invalid_params(
            "damping must be finite and in [0, 1]",
            None,
        ));
    }
    let limit = params.limit.unwrap_or(50);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let bundle = load_import_graph(ctx, project_id).await?;

    // Resolve seed file paths to NodeIndex via the graph.
    let mut seeds: HashMap<NodeIndex, f64> = HashMap::new();
    for path in &params.seed_files {
        for ni in bundle.graph.graph.node_indices() {
            if let Some(node) = bundle.graph.graph.node_weight(ni)
                && node.relative_path == *path
            {
                seeds.insert(ni, 1.0);
            }
        }
    }
    if seeds.is_empty() {
        return json_result(&json!({
            "project": params.project,
            "error": "No seed files matched any indexed paths",
            "seed_files": params.seed_files,
        }));
    }

    let result = personalized_pagerank(
        &bundle.graph.graph,
        &seeds,
        libcpg::PageRankOptions {
            damping,
            max_iterations: 100,
            tolerance: 1.0e-6,
        },
    )
    .map_err(|error| McpError::internal_error(error.to_string(), None))?;

    let mut rows: Vec<(String, f64)> = result
        .scores
        .iter()
        .filter_map(|&(ni, s)| {
            bundle
                .graph
                .graph
                .node_weight(ni)
                .map(|n| (n.relative_path.clone(), s))
        })
        .collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(limit.max(0) as usize);
    let files: Vec<_> = rows
        .iter()
        .map(|(p, s)| json!({"path": p, "ppr_score": s}))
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
        "seeds": params.seed_files,
        "damping": damping,
        "converged": result.converged,
        "iterations": result.iterations,
        "files": files,
        "guidance": "Personalized PageRank rates every file by its proximity to the seed set under random-walk-with-restart. Use for blast-radius / impact analysis from a known change."
    }))
}
