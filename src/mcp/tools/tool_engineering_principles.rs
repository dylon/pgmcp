//! `engineering_principles` — enumerate the engineering mandates pgmcp enforces
//! across ALL agents.
//!
//! A nullary, DB-free tool: it returns the canonical static list from
//! `crate::engprinciples` (the same source injected into every client's MCP
//! `instructions` and surfaced in `orient` / the `pgmcp://engineering-principles`
//! resource), so the structured form an agent enumerates here is byte-for-byte
//! the policy it is held to. The `_ctx` argument is unused — there is no project
//! scope and no database access.

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;

use crate::context::SystemContext;
use crate::mcp::tools::sota_helpers::json_result;

pub async fn tool_engineering_principles(_ctx: &SystemContext) -> Result<CallToolResult, McpError> {
    // O3: static, identical every call, and also in the MCP `instructions` banner
    // + `orient` + the `pgmcp://engineering-principles` resource. Short-circuit a
    // same-session repeat with a compact pointer (long TTL — never changes).
    let session = crate::mcp::server::current_mcp_session();
    if let Some(compact) = crate::mcp::session_dedup::global().check_or_record(
        session.as_deref(),
        "engineering_principles",
        "",
        "static",
        std::time::Duration::from_secs(1800),
        false,
    ) {
        return json_result(&compact);
    }
    json_result(&crate::engprinciples::principles_json())
}
