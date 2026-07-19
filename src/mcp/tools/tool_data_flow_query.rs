//! `data_flow_query` — data-flow reachability over the DFG (P7b, design §7.4).
//!
//! Answers "does a value at `from` flow to `to`?" by searching libcpg's
//! intraprocedural Data Flow Graph for a witness path, returned anchored to
//! `file:line:col` with the edge kinds along the way. Read-only. The search
//! lives in [`crate::cpg::dataflow`].

use std::sync::atomic::Ordering;

use rmcp::model::CallToolResult;
use rmcp::ErrorData as McpError;

use crate::context::SystemContext;
use crate::mcp::server::DataFlowQueryParams;
use crate::mcp::tools::sota_helpers::json_result;

pub async fn tool_data_flow_query(
    ctx: &SystemContext,
    params: DataFlowQueryParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let value = crate::cpg::dataflow::run(ctx, &params).await?;
    json_result(&value)
}
