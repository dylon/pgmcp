//! MCP adapter for the canonical libcpg-backed code analysis.

use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;

use crate::context::SystemContext;
use crate::mcp::server::AnalyzeCodeParams;
use crate::mcp::tools::sota_helpers::json_result;

pub async fn tool_analyze_code(
    ctx: &SystemContext,
    params: AnalyzeCodeParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "analyze_code", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let report = crate::cpg::analysis::analyze_code(ctx, params).await?;
    json_result(&report)
}
