use super::*;
use serde::Deserialize;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SchedulerPlanParams {
    #[schemars(description = "Epic public_id whose executable leaves should be ordered")]
    pub epic_public_id: String,
    #[schemars(
        description = "milestone_priority (default) | shortest_remaining | critical_path | risk_adjusted_shortest | manual"
    )]
    pub policy: Option<String>,
    #[schemars(description = "Agent whose WIP=1 incumbent should remain sticky")]
    pub agent_id: Option<String>,
    #[schemars(
        description = "Explicit incumbent public_id; otherwise inferred from agent_id's active claim"
    )]
    pub current_task_public_id: Option<String>,
    #[schemars(
        description = "Whether the incumbent has reached a safe handoff checkpoint (default false)"
    )]
    pub checkpointed: Option<bool>,
    #[schemars(description = "Relative objective improvement required to preempt (default 0.15)")]
    pub material_improvement: Option<f64>,
    #[schemars(description = "Persist an immutable scheduler revision (default true)")]
    pub persist: Option<bool>,
    #[schemars(description = "Why scheduling/replanning was requested")]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SchedulerRevisionListParams {
    pub epic_public_id: String,
    #[schemars(description = "Maximum revisions, newest first (default 20, max 200)")]
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkItemEffortRecordParams {
    pub public_id: String,
    pub agent_id: String,
    #[schemars(description = "Observed active execution seconds since the prior observation")]
    pub active_seconds: i64,
    #[schemars(description = "New child tasks spawned by the observed work (default 0)")]
    pub spawned_items: Option<i32>,
    #[schemars(description = "Optional structured observation details")]
    pub detail: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScopeChangeProposeParams {
    pub epic_public_id: String,
    pub title: String,
    #[schemars(description = "Why this is useful but outside the approved epic boundary")]
    pub rationale: String,
    #[schemars(description = "Expected schedule/token/risk impact if approved")]
    pub impact: String,
    pub requested_by: String,
    #[schemars(description = "Optional long description for the quarantined task")]
    pub body: Option<String>,
    #[schemars(description = "Fibonacci weight; default 0")]
    pub weight: Option<f32>,
    pub priority: Option<i32>,
    pub milestone_public_id: Option<String>,
    pub public_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScopeChangeReviewParams {
    pub proposal_id: i64,
    #[schemars(description = "approve | reject")]
    pub decision: String,
    pub reviewed_by: Option<String>,
    pub reason: String,
    #[schemars(
        description = "Affirm that the user authorized this decision. Must be true; this is an agent attestation, not authentication."
    )]
    pub user_authorized: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkItemTreeRenderParams {
    #[schemars(description = "Epic/task public_id at the root of the rendered subtree")]
    pub root_public_id: String,
    #[schemars(
        description = "Keep nodes created by, assigned to, or actively claimed by this agent"
    )]
    pub agent_id: Option<String>,
    #[schemars(description = "Filter by project name")]
    pub project: Option<String>,
    #[schemars(description = "Render only this descendant task as the subtree root")]
    pub task_public_id: Option<String>,
    #[schemars(description = "Filter nodes to this milestone public_id")]
    pub milestone_public_id: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    #[schemars(description = "Include closed nodes (default true)")]
    pub include_completed: Option<bool>,
    #[schemars(description = "Maximum relative depth (default unlimited)")]
    pub max_depth: Option<u32>,
    #[schemars(description = "Maximum nodes (default 10000, max 100000)")]
    pub max_rows: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkItemTransferProposeParams {
    pub public_id: String,
    pub new_parent_public_id: String,
    pub requested_by: String,
    pub rationale: String,
    pub impact: String,
    #[schemars(description = "Required if the moved subtree contains active or claimed work")]
    pub checkpoint_note: Option<String>,
    #[schemars(description = "Validate and report the transfer without creating a proposal")]
    pub dry_run: Option<bool>,
}

/// Deliberately contains no approval/decision/token field. The MCP handler
/// obtains the decision from a direct server-to-client elicitation channel.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WorkItemTransferReviewParams {
    pub proposal_id: i64,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PortfolioPlanParams {
    #[schemars(description = "Optional project name; omit for all projects")]
    pub project: Option<String>,
    #[schemars(description = "Parallel capacity warning threshold (default 4)")]
    pub capacity: Option<usize>,
}
