//! Sibling Kanban scheduler, effort feedback, and scope-governance handlers.

use crate::mcp::server::McpServer;
use crate::mcp::server::*;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer};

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
        description = "Return immutable scheduler revisions for an epic, newest first, including input revision, objective, explanations, and full task order."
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
        description = "USER-only approval/rejection of a quarantined scope proposal. Requires [tracker] user_token; agents cannot approve their own tangents."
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
}
