//! Exact Hitz–Montazeri LCOM4 over live libcpg method-field graphs.
//!
//! A nominal type's method graph joins two methods when typed CPG evidence
//! shows that they access a common owned field or a resolved internal call
//! connects them. LCOM4 is the number of connected components in that graph.
//! The tool reports only types with at least two methods and at least two
//! components: review candidates whose behavior remains split after both
//! field-access and method-call cohesion are considered.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::cpg::live::LiveProject;
use crate::mcp::server::Lcom4Params;
use crate::mcp::tools::sema_helpers::effects::effect_counts;
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err, project_id_or_err};

const DEFAULT_LCOM4_LIMIT: i32 = 30;
const MAX_LCOM4_LIMIT: i32 = 500;

pub async fn tool_lcom4(
    ctx: &SystemContext,
    params: Lcom4Params,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "lcom4", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project = params.project.trim();
    let project_id = project_id_or_err(ctx, project).await?;
    let pool = pool_or_err(ctx)?;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_LCOM4_LIMIT)
        .clamp(1, MAX_LCOM4_LIMIT) as usize;

    let live = LiveProject::load(pool, project_id).await?;
    let total_nodes = live.total_nodes;
    let total_edges = live.total_edges;
    let mut analysis = live.lcom4();
    let matching_containers = analysis.containers.len();
    analysis.containers.truncate(limit);

    let effect_breakdown = effect_counts(pool, project_id)
        .await
        .map_err(|error| {
            McpError::internal_error(format!("LCOM4 effect query failed: {error}"), None)
        })?
        .into_iter()
        .collect::<BTreeMap<_, _>>();

    json_result(&json!({
        "project": project,
        "analysis": "hitz_montazeri_lcom4",
        "evidence": "libcpg_typed_method_field_graph",
        "limit": limit,
        "analyzed_files": analysis.analyzed_files,
        "analyzed_cpg_nodes": total_nodes,
        "analyzed_cpg_edges": total_edges,
        "unsupported_by_language": analysis.unsupported_by_language,
        "matching_containers": matching_containers,
        "containers_truncated": matching_containers > analysis.containers.len(),
        "containers": analysis.containers,
        "effect_breakdown": effect_breakdown,
        "guidance": "LCOM4 is the exact connected-component count over owned methods. A typed field read/write joins methods that access the same field; a uniquely resolved internal call also joins its caller and callee. Values >=2 identify cohesion boundaries worth reviewing. This is live CPG evidence, not the former SQL shared-call-target approximation."
    }))
}
