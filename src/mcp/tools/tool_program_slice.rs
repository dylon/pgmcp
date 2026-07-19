//! `program_slice` — a Weiser program slice over the Program Dependence Graph
//! (P7b, design §7.4).
//!
//! Given a criterion `(file, line[, col][, variable])`, returns the set of
//! statements that may affect it (backward), be affected by it (forward), or
//! both — each anchored to `file:line:col` with the PDG edge kind
//! (`control_dependence` / `data_dependence`) that pulled it into the slice.
//! Read-only. The heavy lifting lives in [`crate::cpg::slice`].

use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;

use crate::context::SystemContext;
use crate::mcp::server::ProgramSliceParams;
use crate::mcp::tools::sota_helpers::json_result;

pub async fn tool_program_slice(
    ctx: &SystemContext,
    params: ProgramSliceParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let value = crate::cpg::slice::run(ctx, &params).await?;
    json_result(&value)
}
