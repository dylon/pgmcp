//! `structural_pattern_search` — VF2 subgraph isomorphism over the CPG (P7b,
//! design §7.4).
//!
//! Finds occurrences of a caller-supplied structural pattern (nodes + typed
//! edges) within a file, a symbol's span, or a bounded whole-project scan, each
//! match anchored to `file:line:col`. Read-only. The matcher wiring lives in
//! [`crate::cpg::pattern`].

use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;

use crate::context::SystemContext;
use crate::mcp::server::StructuralPatternSearchParams;
use crate::mcp::tools::sota_helpers::json_result;

pub async fn tool_structural_pattern_search(
    ctx: &SystemContext,
    params: StructuralPatternSearchParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let value = crate::cpg::pattern::run(ctx, &params).await?;
    json_result(&value)
}
