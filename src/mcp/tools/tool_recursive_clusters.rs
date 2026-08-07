//! Compatibility adapter for the original recursion tool.
//!
//! The old implementation trusted every name-resolved stored edge and could
//! report deleted symbols or unrelated same-named methods as cycles.  It now
//! delegates to the canonical libcpg-backed report, so existing clients gain
//! the same freshness, source anchors, production filtering, and evidence
//! policy without changing tool names.

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;

use crate::context::SystemContext;
use crate::mcp::server::{AnalyzeCodeParams, RecursiveClustersParams};

pub async fn tool_recursive_clusters(
    ctx: &SystemContext,
    params: RecursiveClustersParams,
) -> Result<CallToolResult, McpError> {
    // Retained for wire compatibility. The canonical SCC decomposition is
    // iterative and complete, so it does not enumerate length-capped cycles.
    let _legacy_max_cycle_len = params.max_cycle_len;
    crate::mcp::tools::tool_analyze_code::tool_analyze_code(
        ctx,
        AnalyzeCodeParams {
            project: params.project,
            file_path: None,
            analyses: Some(vec!["scc".into(), "recursion".into()]),
            include_nonproduction: params.include_nonproduction,
            min_confidence: params.min_confidence,
            max_files: None,
            limit: params.limit.map(|value| value.max(1) as usize),
            profile: None,
        },
    )
    .await
}
