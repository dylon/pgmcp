//! Sibling Kanban scheduler, effort feedback, and scope-governance handlers.

use crate::mcp::server::McpServer;
use crate::mcp::server::*;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer};
use schemars::JsonSchema;
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Deserialize, JsonSchema)]
struct TransferDecisionForm {
    #[schemars(description = "Type exactly approve or reject")]
    decision: String,
    #[schemars(description = "Optional operator reason recorded with the decision")]
    reason: Option<String>,
}

rmcp::elicit_safe!(TransferDecisionForm);

fn trusted_approval_client(
    server: &McpServer,
    request: &RequestContext<RoleServer>,
) -> Result<String, McpError> {
    let caller = extract_caller(request);
    let peer = extract_peer_addr(request).ok_or_else(|| {
        McpError::invalid_params(
            "authoritative approval requires loopback HTTP client identity; this transport has no OS peer",
            None,
        )
    })?;
    if !peer.ip().is_loopback() {
        return Err(McpError::invalid_params(
            "authoritative approval is restricted to loopback clients",
            None,
        ));
    }
    let config = server.ctx().config().load();
    let pid =
        crate::proc_clients::resolve_pid_for_peer(peer, config.mcp.port).ok_or_else(|| {
            McpError::invalid_params(
                "could not bind the MCP connection to an OS process; approval failed closed",
                None,
            )
        })?;
    let start_ticks = crate::proc_clients::proc_start_ticks(pid).ok_or_else(|| {
        McpError::invalid_params(
            "could not identify the MCP client process incarnation; approval failed closed",
            None,
        )
    })?;
    let process_euid = crate::proc_clients::read_process_effective_uid(pid).ok_or_else(|| {
        McpError::invalid_params(
            "could not read the MCP client process effective UID; approval failed closed",
            None,
        )
    })?;
    // The live process identity matters here, not the owner of the executable
    // file (installed clients are commonly root-owned). This is a pure /proc
    // comparison and never grants or requests elevated privilege.
    if process_euid != unsafe { libc::geteuid() } {
        return Err(McpError::invalid_params(
            "approval client process does not run as the daemon user",
            None,
        ));
    }
    let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
        .and_then(std::fs::canonicalize)
        .map_err(|_| {
            McpError::invalid_params(
                "could not resolve the MCP client's canonical executable; approval failed closed",
                None,
            )
        })?;
    let bytes = std::fs::read(&executable).map_err(|_| {
        McpError::invalid_params("could not fingerprint approval client executable", None)
    })?;
    let digest = format!("{:x}", Sha256::digest(bytes));
    let trusted = config.tracker.trusted_approval_clients.iter().any(|entry| {
        entry
            .client_name
            .trim()
            .eq_ignore_ascii_case(&caller.client_name)
            && std::fs::canonicalize(&entry.executable).ok().as_ref() == Some(&executable)
            && entry.sha256.trim().eq_ignore_ascii_case(&digest)
    });
    if !trusted {
        return Err(McpError::invalid_params(
            "MCP client executable/fingerprint is not in [tracker].trusted_approval_clients; approval failed closed",
            None,
        ));
    }
    // Close the PID-reuse/socket-handoff TOCTOU window after hashing: the same
    // process incarnation must still own this exact connection and executable.
    let current_executable = std::fs::read_link(format!("/proc/{pid}/exe"))
        .and_then(std::fs::canonicalize)
        .ok();
    if crate::proc_clients::proc_start_ticks(pid) != Some(start_ticks)
        || crate::proc_clients::read_process_effective_uid(pid) != Some(process_euid)
        || crate::proc_clients::resolve_pid_for_peer(peer, config.mcp.port) != Some(pid)
        || current_executable.as_ref() != Some(&executable)
    {
        return Err(McpError::invalid_params(
            "MCP client process identity changed during verification; approval failed closed",
            None,
        ));
    }
    Ok(format!(
        "{}:sha256:{digest}:pid:{pid}:start:{start_ticks}",
        caller.client_name
    ))
}

async fn review_transfer_with_elicitation(
    server: &McpServer,
    params: WorkItemTransferReviewParams,
    request: &RequestContext<RoleServer>,
) -> Result<CallToolResult, McpError> {
    let fingerprint = trusted_approval_client(server, request)?;
    let pool = crate::mcp::tools::sota_helpers::pool_or_err(server.ctx())?;
    let proposal = crate::db::queries::get_transfer_proposal(pool, params.proposal_id)
        .await
        .map_err(crate::mcp::tools::work_items::map_db_err)?
        .ok_or_else(|| McpError::invalid_params("transfer proposal not found", None))?;
    if proposal.status != "proposed" {
        return Err(McpError::invalid_params(
            format!("transfer proposal is already {}", proposal.status),
            None,
        ));
    }
    let nonce = uuid::Uuid::new_v4();
    let session_id = extract_mcp_session_id(request).ok_or_else(|| {
        McpError::invalid_params(
            "authoritative approval requires an MCP session id; approval failed closed",
            None,
        )
    })?;
    let message = format!(
        "AUTHORITATIVE TRANSFER APPROVAL\nProposal: {}\nItem id: {}\nSource epic id: {}\nTarget epic id: {}\nNew parent id: {}\nRationale: {}\nImpact: {}\nImmutable snapshot SHA-256: {}\nRequest nonce: {}\n\nReview this immutable summary in the trusted client UI. Choose approve or reject. This response bypasses the model/tool arguments and is consumed once.",
        proposal.id,
        proposal.item_id,
        proposal.source_epic_id,
        proposal.target_epic_id,
        proposal.new_parent_id,
        proposal.rationale,
        proposal.impact,
        proposal.snapshot_sha256,
        nonce,
    );
    let response = request
        .peer
        .elicit_with_timeout::<TransferDecisionForm>(
            message,
            Some(std::time::Duration::from_secs(300)),
        )
        .await
        .map_err(|error| {
            McpError::invalid_params(
                format!(
                    "trusted client did not provide an authoritative form approval ({error}); use authenticated POST /api/work_item_transfers/{{id}}/approve as fallback"
                ),
                None,
            )
        })?
        .ok_or_else(|| McpError::invalid_params("approval form returned no content", None))?;
    let reason = response
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    let reviewed = match response.decision.trim().to_ascii_lowercase().as_str() {
        "approve" => crate::db::queries::approve_transfer_proposal(
            pool,
            proposal.id,
            crate::db::queries::TransferApproval {
                reviewed_by: "mcp-interactive-user",
                client_fingerprint: &fingerprint,
                session_id: Some(&session_id),
                request_nonce: nonce,
                reason,
            },
        )
        .await
        .map_err(crate::mcp::tools::work_items::map_op_err)?,
        "reject" => crate::db::queries::reject_transfer_proposal(
            pool,
            proposal.id,
            "mcp-interactive-user",
            &fingerprint,
            Some(&session_id),
            nonce,
            reason,
        )
        .await
        .map_err(crate::mcp::tools::work_items::map_op_err)?,
        _ => {
            return Err(McpError::invalid_params(
                "approval form decision must be exactly approve or reject",
                None,
            ));
        }
    };
    crate::mcp::tools::sota_helpers::json_result(&serde_json::json!({
        "proposal": reviewed,
        "authoritative_channel": "mcp_form_elicitation",
        "request_nonce": nonce,
    }))
}

#[rmcp::tool_router(router = router_scheduler, vis = "pub(crate)")]
impl McpServer {
    #[tool(
        description = "Compute and optionally persist a risk-aware executable order for one epic. Milestones and priority are hard partitions; dependencies override them only to prevent deadlock. Uses exact exhaustive optimization for bounded inputs and a named deterministic heuristic otherwise. Honors WIP=1, checkpoints, and preemption hysteresis."
    )]
    async fn scheduler_plan(
        &self,
        Parameters(params): Parameters<SchedulerPlanParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "scheduler_plan",
            30,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_scheduler_plan(self.ctx(), params),
        )
        .await
    }

    #[tool(
        description = "Return immutable scheduler revisions for an epic, newest first, including input revision, objective, explanations, executable task order, and structured unavailable work."
    )]
    async fn scheduler_revision_list(
        &self,
        Parameters(params): Parameters<SchedulerRevisionListParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "scheduler_revision_list",
            30,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_scheduler_revision_list(self.ctx(), params),
        )
        .await
    }

    #[tool(
        description = "Record active effort/sub-task spawning for a work item. Overruns automatically raise the estimate to the next Fibonacci value, flag decomposition when needed, and invalidate the prior schedule revision."
    )]
    async fn work_item_effort_record(
        &self,
        Parameters(params): Parameters<WorkItemEffortRecordParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "work_item_effort_record",
            30,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_work_item_effort_record(self.ctx(), params),
        )
        .await
    }

    #[tool(
        description = "Create a quarantined proposed-scope task under an epic. Agents use this for potentially useful tangents; proposed work is neither claimable nor schedulable until the user reviews it."
    )]
    async fn scope_change_propose(
        &self,
        Parameters(params): Parameters<ScopeChangeProposeParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "scope_change_propose",
            30,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_scope_change_propose(self.ctx(), params),
        )
        .await
    }

    #[tool(
        description = "Approve/reject a quarantined scope proposal. Requires user_authorized=true, affirming that the user authorized the decision; this is agent attestation, not authentication."
    )]
    async fn scope_change_review(
        &self,
        Parameters(params): Parameters<ScopeChangeReviewParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "scope_change_review",
            30,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_scope_change_review(self.ctx(), params),
        )
        .await
    }

    #[tool(
        description = "Render an epic/task tree as queryable JSON with stable ids, parent/child/path links, short descriptions, direct and rolled-up completion, milestone/epic association, and agent ownership/active-work fields. Filterable by agent, project, task, milestone, kind, status, depth, and lifecycle closure."
    )]
    async fn work_item_tree_render(
        &self,
        Parameters(params): Parameters<WorkItemTreeRenderParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "work_item_tree_render",
            30,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_work_item_tree_render(self.ctx(), params),
        )
        .await
    }

    #[tool(
        description = "Create an immutable, expiring proposal to transfer a non-epic subtree between epics in the same project. This does not move anything and carries no approval authority."
    )]
    async fn work_item_transfer_propose(
        &self,
        Parameters(params): Parameters<WorkItemTransferProposeParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "work_item_transfer_propose",
            30,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_work_item_transfer_propose(self.ctx(), params),
        )
        .await
    }

    #[tool(
        description = "Review a transfer through a direct trusted-client MCP form. Parameters contain only proposal_id: there is no agent-supplied approval, token, URL, or secret. Fails closed for CLI, unsupported clients, or executable/fingerprint mismatch."
    )]
    async fn work_item_transfer_review(
        &self,
        Parameters(params): Parameters<WorkItemTransferReviewParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "work_item_transfer_review",
            330,
            &_ctx,
            &summarize_debug(&params),
            review_transfer_with_elicitation(self, params, &_ctx),
        )
        .await
    }

    #[tool(
        description = "Read-only portfolio view: independent epic lanes, cross-epic edges, ready fronts, ETA/critical-chain projections, version vector, and capacity warnings. It never grants claim authority."
    )]
    async fn portfolio_plan(
        &self,
        Parameters(params): Parameters<PortfolioPlanParams>,
        _ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        instrumented_tool_wrap(
            self.stats(),
            "portfolio_plan",
            60,
            &_ctx,
            &summarize_debug(&params),
            crate::mcp::tools::scheduler::tool_portfolio_plan(self.ctx(), params),
        )
        .await
    }
}
