//! SOTA tail, A2A, CSM/MPST & experiment parameter types.
//!
//! Extracted verbatim from `server.rs` (B.2 god-file split). All structs
//! re-exported by `params/mod.rs` and, transitively, by `server.rs` so
//! `crate::mcp::server::<Name>Params` resolves for every tool body file.
#![allow(unused_imports)]

use super::*;
use rmcp::schemars;
use serde::Deserialize;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PiiSpreadParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "Scope: \"all\" (default), \"logs\", \"network\"")]
    pub scope: Option<String>,
    #[schemars(description = "Max findings (default: 50)")]
    pub limit: Option<i32>,
}

// SOTA Phase 10 — call-graph downstream
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DeadCodeReachabilityParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "Include test files as roots (default: false)")]
    pub include_tests: Option<bool>,
    #[schemars(description = "Max dead candidates (default: 50)")]
    pub limit: Option<i32>,
    #[schemars(
        description = "Include bare-name-resolved call edges (resolution_kind \
                       'bare_name_unique' / 'bare_name_ambiguous') in the reachability walk. \
                       Default false: only high-confidence (exact_in_file / exact_via_import) \
                       edges are used, which produces a more precise dead-code report. Set true \
                       to inflate the reachable set with bare-name matches (reduces dead \
                       candidates but accepts more noise)."
    )]
    pub include_bare_name: Option<bool>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FeatureEnvyParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "ATFD threshold (default: 0.6)")]
    pub threshold: Option<f64>,
    #[schemars(description = "Max functions (default: 30)")]
    pub limit: Option<i32>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ShotgunSurgeryParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "How many recent commits to scan (default: 50)")]
    pub since_commits: Option<u32>,
    #[schemars(description = "Minimum files touched to count as shotgun (default: 4)")]
    pub min_files: Option<u32>,
    #[schemars(description = "Max commits (default: 30)")]
    pub limit: Option<i32>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct Lcom4Params {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(
        description = "Max live-CPG nominal types with exact Hitz-Montazeri LCOM4 >= 2 (default: 30)"
    )]
    pub limit: Option<i32>,
}

// SOTA Phase 11 — evolution analytics
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RefactorPressureParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "Window length in days (default: 180)")]
    pub since_days: Option<u32>,
    #[schemars(description = "Max files (default: 30)")]
    pub limit: Option<i32>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CommitChangepointParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "Max changepoints (default: 20)")]
    pub limit: Option<i32>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CommitTopicDriftParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "Window size (default: 20)")]
    pub window_commits: Option<u32>,
    #[schemars(description = "Max files (default: 30)")]
    pub limit: Option<i32>,
}
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ReleaseApiStabilityParams {
    #[schemars(description = "Project name (required)")]
    pub project: String,
    #[schemars(description = "Max commits (default: 50)")]
    pub limit: Option<i32>,
}

// A2A inter-agent IPC bridge params
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aSendTaskParams {
    #[schemars(description = "Name of a registered peer agent (see a2a_list_agents)")]
    pub target_agent: String,
    #[schemars(description = "Message text to send")]
    pub message: String,
    #[schemars(description = "Optional skill_id to invoke on the peer")]
    pub skill_id: Option<String>,
    #[schemars(
        description = "Optional recursion rounds for iterative refinement (1..=10). \
                       Inspired by Yang et al. 2026 RecursiveMAS Section 5."
    )]
    pub recursion_rounds: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aGetTaskParams {
    #[schemars(description = "Name of a registered peer agent")]
    pub target_agent: String,
    #[schemars(description = "Task UUID returned by a2a_send_task")]
    pub task_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aSubscribeTaskParams {
    #[schemars(description = "Name of a registered peer agent")]
    pub target_agent: String,
    #[schemars(description = "Task UUID to stream events for")]
    pub task_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aCancelTaskParams {
    #[schemars(description = "Name of a registered peer agent")]
    pub target_agent: String,
    #[schemars(description = "Task UUID to cancel")]
    pub task_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aRegisterAgentParams {
    #[schemars(description = "Unique agent name (used as the directory key)")]
    pub name: String,
    #[schemars(description = "Agent's JSON-RPC base URL (e.g. http://localhost:3101/a2a/jsonrpc)")]
    pub url: String,
    #[schemars(description = "Optional version string")]
    pub version: Option<String>,
    #[schemars(description = "Optional description")]
    pub description: Option<String>,
    #[schemars(description = "Optional capabilities JSON object")]
    pub capabilities: Option<serde_json::Value>,
    #[schemars(description = "Optional skills JSON array")]
    pub skills: Option<serde_json::Value>,
    #[schemars(description = "Specialty tags (e.g. [\"search\",\"retrieval\"]). \
                       Used by a2a_find_agents_by_specialty for routing.")]
    pub specialty: Option<Vec<String>>,
    #[schemars(description = "Recommended collaboration role \
                       (e.g. \"Search Specialist\", \"Summarizer\", \"Critic\"). \
                       Used by orchestration patterns.")]
    pub recommended_role: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aListAgentsParams {
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aActiveAgentsParams {
    #[serde(default)]
    #[schemars(
        description = "Optional project-name filter (as shown by list_projects); omit to list active agents across all projects."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aSendMessageParams {
    #[serde(default)]
    #[schemars(
        description = "Target a specific live instance by its mcp_session_id (from a2a_active_agents)."
    )]
    pub to_session: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Target any agent working on this project (by name) — robustly hook-deliverable."
    )]
    pub to_project: Option<String>,
    #[serde(default)]
    #[schemars(description = "Target all instances of a client type, e.g. \"claude-code\".")]
    pub to_agent: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Message kind (default 'message'): message|request|fyi|request_worktree|accept|decline|moved."
    )]
    pub kind: Option<String>,
    #[serde(default)]
    #[schemars(description = "Optional short subject line.")]
    pub subject: Option<String>,
    #[schemars(description = "The message body.")]
    pub body: String,
    #[serde(default)]
    #[schemars(description = "Optional id of the message this replies to.")]
    pub reply_to: Option<i64>,
    #[serde(default)]
    #[schemars(
        description = "Optional TTL in minutes; after this the message stops being delivered."
    )]
    pub expires_minutes: Option<i64>,
    #[serde(default)]
    #[schemars(
        description = "Sender agent name; auto-filled with the caller's client_name over MCP."
    )]
    pub from_agent: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Sender mcp_session_id; auto-filled with the caller's session over MCP."
    )]
    pub from_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aInboxParams {
    #[serde(default)]
    #[schemars(
        description = "Recipient mcp_session_id; auto-filled with the caller's own session over MCP."
    )]
    pub session: Option<String>,
    #[serde(default)]
    #[schemars(description = "Also include messages addressed to this project (by name).")]
    pub project: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Also include client-type broadcasts to this agent name, e.g. \"claude-code\"."
    )]
    pub agent: Option<String>,
    #[serde(default)]
    #[schemars(description = "Only return messages not yet read (default false → full thread).")]
    pub unread_only: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aReplyMessageParams {
    #[schemars(
        description = "The id of the message being replied to (its sender becomes the recipient)."
    )]
    pub message_id: i64,
    #[schemars(description = "The reply body.")]
    pub body: String,
    #[serde(default)]
    #[schemars(
        description = "Replying agent name; auto-filled with the caller's client_name over MCP."
    )]
    pub from_agent: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Replying mcp_session_id; auto-filled with the caller's session over MCP."
    )]
    pub from_session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aAckMessageParams {
    #[schemars(description = "The id of the message to acknowledge.")]
    pub message_id: i64,
    #[serde(default)]
    #[schemars(
        description = "Acknowledging mcp_session_id; auto-filled with the caller's session over MCP."
    )]
    pub session: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aFindAgentsBySpecialtyParams {
    #[schemars(description = "Specialty tags to match (OR-logic: any match wins)")]
    pub specialty: Vec<String>,
    #[schemars(description = "Optional exact-match on recommended_role")]
    pub recommended_role: Option<String>,
    #[schemars(description = "Max results (default 10)")]
    pub limit: Option<usize>,
    #[schemars(
        description = "Optional typed-capability filter: agents must carry ALL of these type tags in their structured capabilities descriptor (AND-logic). Adds a ranked `typed_capability_matches` list to the result."
    )]
    pub required_type_tags: Option<Vec<String>>,
    #[schemars(
        description = "Optional typed-capability filter: agents must carry ALL of these effects (e.g. \"network\", \"database\") in their structured capabilities descriptor (AND-logic)."
    )]
    pub required_effects: Option<Vec<String>>,
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aPatternSequentialParams {
    #[schemars(description = "Registered peer name for the Planner role")]
    pub planner_agent: String,
    #[schemars(description = "Registered peer name for the Critic role")]
    pub critic_agent: String,
    #[schemars(description = "Registered peer name for the Solver role")]
    pub solver_agent: String,
    #[schemars(description = "User query")]
    pub message: String,
    #[schemars(description = "Optional outer-loop recursion over the trio (1..=5)")]
    pub recursion_rounds: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aPatternMixtureParams {
    #[schemars(description = "Registered peer names for domain specialists (2..=8)")]
    pub specialist_agents: Vec<String>,
    #[schemars(description = "Registered peer name for the Summarizer role")]
    pub summarizer_agent: String,
    #[schemars(description = "User query (sent to every specialist in parallel)")]
    pub message: String,
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aPatternDistillationParams {
    #[schemars(description = "Registered peer name for the Expert role")]
    pub expert_agent: String,
    #[schemars(description = "Registered peer name for the Learner role")]
    pub learner_agent: String,
    #[schemars(description = "User query")]
    pub message: String,
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aPatternDeliberationParams {
    #[schemars(description = "Registered peer name for the Reflector role")]
    pub reflector_agent: String,
    #[schemars(description = "Registered peer name for the Tool-Caller role")]
    pub tool_caller_agent: String,
    #[schemars(description = "User query")]
    pub message: String,
    #[schemars(description = "Max deliberation rounds (default 3, hard cap 10)")]
    pub max_rounds: Option<u32>,
    #[serde(default)]
    #[schemars(
        description = "Optional project name (list_projects) to scope the effect_breakdown channel; omit for an empty breakdown."
    )]
    pub project: Option<String>,
}

// ── CSM / MPST coordination observer tools (ADR-009) ──────────────────────────
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmListProtocolsParams {}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmProtocolOfPatternParams {
    #[schemars(
        description = "Pattern name or a2a skill_id (\"deliberation\" or \"a2a_pattern_deliberation\")"
    )]
    pub pattern: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmShowProjectionParams {
    #[schemars(description = "Pattern name or a2a skill_id")]
    pub protocol: String,
    #[schemars(
        description = "Optional role to show (e.g. \"O\", \"R\", \"T\"); omit for all roles"
    )]
    pub role: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmProtocolStringDiagramParams {
    #[serde(default)]
    #[schemars(
        description = "The csm_protocols.id (public id) of a stored protocol to decompose. \
                       Supply this OR protocol_name (one is required)."
    )]
    pub protocol_public_id: Option<i64>,
    #[serde(default)]
    #[schemars(
        description = "The csm_protocols.name of a stored protocol to decompose (e.g. a \
                       synthesized:PLAN-1 name or a pattern name). Supply this OR protocol_public_id."
    )]
    pub protocol_name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmProtocolToTlaParams {
    #[serde(default)]
    #[schemars(
        description = "The csm_protocols.id (public id) of a stored protocol to encode as TLA+. \
                       Supply this OR protocol_name (one is required)."
    )]
    pub protocol_public_id: Option<i64>,
    #[serde(default)]
    #[schemars(
        description = "The csm_protocols.name of a stored protocol to encode as TLA+ (e.g. a \
                       synthesized:PLAN-1 name or a pattern name). Supply this OR protocol_public_id."
    )]
    pub protocol_name: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional TLA+ module name for the output (sanitized to a valid identifier); \
                       defaults to the protocol name."
    )]
    pub module: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmValidateRunParams {
    #[serde(default)]
    #[schemars(
        description = "The a2a_tasks UUID of a completed a2a_pattern_* run (omit when using coordination_id)"
    )]
    pub task_id: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Alternatively, a coordination_requests id — validates a WorktreeNegotiation \
                       run by lifting its typed mailbox thread (request_worktree/accept/decline/moved)"
    )]
    pub coordination_id: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmProtocolPlanParams {
    #[schemars(description = "Pattern name or a2a skill_id")]
    pub pattern: String,
}

// ── Crucible E3 / E5 / E6 ──────────────────────────────────────────────────

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aFleetViewParams {
    #[serde(default)]
    #[schemars(description = "Max fleet members to return (default 200, clamped 1..=10000).")]
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OrchestratorRecommendNextParams {
    #[serde(default)]
    #[schemars(
        description = "Free-text task description (context for the recommendation; echoed back)."
    )]
    pub task: Option<String>,
    #[schemars(description = "Target specialty tags to match (OR-logic). Required, non-empty.")]
    pub specialty: Vec<String>,
    #[serde(default)]
    #[schemars(description = "Optional exact-match on a candidate's recommended_role.")]
    pub recommended_role: Option<String>,
    #[serde(default)]
    #[schemars(description = "Max ranked candidates to return (default 5, clamped 1..=100).")]
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmSynthesizeRoleBinding {
    #[schemars(description = "public_id of an actionable work item in the subtree.")]
    pub public_id: String,
    #[schemars(description = "Registered fleet peer name to bind to that item's protocol state.")]
    pub agent: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmSynthesizeProtocolParams {
    #[schemars(
        description = "public_id of the plan/epic whose work-item subtree to fold into a protocol."
    )]
    pub public_id: String,
    #[serde(default)]
    #[schemars(description = "Max subtree rows to fold (default 200, clamped 1..=100000).")]
    pub max_rows: Option<i64>,
    #[schemars(
        description = "Fleet peer bound to each actionable item lacking an explicit binding/assignee."
    )]
    pub default_solver_agent: String,
    #[serde(default)]
    #[schemars(
        description = "Per-item peer overrides: bind a work item (by public_id) to a specific peer."
    )]
    pub role_bindings: Option<Vec<CsmSynthesizeRoleBinding>>,
    #[serde(default)]
    #[schemars(
        description = "If set, wrap the chain in a Critic-gated loop (cyclic, pi-driven) bound to this peer."
    )]
    pub critic_agent: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Peer/name that plays the orchestrator role 'O' (default 'pi', the driver itself)."
    )]
    pub orchestrator: Option<String>,
}

// ── Crucible session PAUSE / RESUME (ADR-009) ───────────────────────────────
//
// These three tools persist/replay/validate orchestration checkpoints in pgmcp's
// OWN `orchestration_sessions` table. The agent (the orchestrator, pi) supplies
// every value; pgmcp stores it, replays the recorded trace to recover the
// protocol position, and returns JSON. pgmcp NEVER runs a shell or writes the
// user's files — this is pure coordination/MEMORY state.

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionCheckpointSaveParams {
    #[schemars(
        description = "Stable key identifying this orchestration session (UPSERT key — \
                              re-saving the same key overwrites the prior snapshot)."
    )]
    pub session_key: String,
    #[schemars(
        description = "Protocol label (the synthesized protocol name, e.g. \"synthesized:PLAN-1\"); \
                       a free string used only for display + the csm_run_traces row."
    )]
    pub protocol_name: String,
    #[schemars(
        description = "The serialized GlobalType (the MPST AST) this session drives, as emitted by \
                       csm_synthesize_protocol's `global_type`. Stored so resume can rebuild the \
                       projected network without re-synthesizing."
    )]
    pub global_type: serde_json::Value,
    #[serde(default)]
    #[schemars(description = "Role that plays the orchestrator (default \"O\").")]
    pub orchestrator_role: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional a2a_tasks UUID this run is recorded under; the pause guard checks \
                       its child tasks are terminal and the trace is flushed under this id."
    )]
    pub task_id: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Linear step cursor (how many PlannedSteps have completed). Default 0."
    )]
    pub cursor: Option<i32>,
    #[serde(default)]
    #[schemars(description = "Critic-loop iteration count (cyclic protocols). Default 0.")]
    pub critic_iteration: Option<i32>,
    #[serde(default)]
    #[schemars(description = "Optional critic phase marker (e.g. \"awaiting_verdict\").")]
    pub critic_phase: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "role → fleet-peer map (JSON object), as emitted by csm_synthesize_protocol. \
                       MUST include the orchestrator role's binding."
    )]
    pub role_peer: Option<serde_json::Value>,
    #[serde(default)]
    #[schemars(
        description = "public_id of the work item whose lease this session holds; dropped on pause, \
                       re-claimed on resume."
    )]
    pub work_item_root: Option<String>,
    #[serde(default)]
    #[schemars(description = "Experiment ids associated with this run (carried across resume).")]
    pub experiment_ids: Option<Vec<i64>>,
    #[serde(default)]
    #[schemars(description = "Opaque memory-scope token carried across resume.")]
    pub memory_scope: Option<String>,
    #[serde(default)]
    #[schemars(description = "pi's own session id (orchestrator-side correlation).")]
    pub pi_session_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "pi's parent session id (nested orchestration).")]
    pub pi_parent_session_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "Parent orchestration_sessions id (a forked sub-run).")]
    pub parent_session_id: Option<i64>,
    #[serde(default)]
    #[schemars(
        description = "The orchestrator-side trace executed so far: a JSON array of CSM Events \
                       (`{from,to,label}`). At pause this is flushed to csm_run_traces.events. \
                       Default []."
    )]
    pub transcript: Option<serde_json::Value>,
    #[serde(default)]
    #[schemars(
        description = "If true, PAUSE the session: GUARD that every child a2a_task of task_id is \
                       terminal (refuse otherwise), flush the transcript to csm_run_traces, cache \
                       the cursor/critic position, and drop the work-item lease."
    )]
    pub pause: bool,
    #[serde(default)]
    #[schemars(
        description = "Lease seconds to (re)set on the work_item_root while running (no-op on pause). \
                       Clamped 10..=86400; default 900."
    )]
    pub lease_secs: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionCheckpointResumeParams {
    #[schemars(description = "session_key of a paused (or running) session to resume.")]
    pub session_key: String,
    #[serde(default)]
    #[schemars(
        description = "If true, FORK: copy the checkpoint into a fresh child session (parent_session_id \
                       set) under `new_session_key`, and resume the fork instead of the original."
    )]
    pub fork: bool,
    #[serde(default)]
    #[schemars(description = "Required when fork=true: the new child session_key.")]
    pub new_session_key: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Lease seconds to re-claim on the work_item_root. Clamped 10..=86400; default 900."
    )]
    pub lease_secs: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SessionCheckpointListParams {
    #[serde(default)]
    #[schemars(description = "Max resumable sessions to return (default 50, clamped 1..=10000).")]
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CsmInferPeerFsmParams {
    #[schemars(description = "Pattern name or a2a skill_id whose recorded runs to infer from")]
    pub protocol: String,
    #[schemars(description = "Minimum observed runs required to infer (default 1)")]
    pub min_support: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct A2aReportOutcomeParams {
    #[schemars(
        description = "Kind of task this is about, e.g. \"rust-collections\" or \"a2a_pattern_sequential:Solver\""
    )]
    pub task_kind: String,
    #[schemars(description = "Short imperative approach, e.g. \"preallocate Vec with capacity\"")]
    pub approach: String,
    #[schemars(
        description = "Outcome: worked | failed | mixed | prefer | avoid | superseded_by_peer"
    )]
    pub outcome: String,
    #[schemars(description = "Confidence in [0,1] (default 0.6)")]
    pub confidence: Option<f32>,
    #[schemars(description = "Optional supporting snippet / rationale")]
    pub evidence: Option<String>,
    #[schemars(description = "Owning project id; omit for a workspace-general practice")]
    pub project_id: Option<i32>,
    #[schemars(description = "Reporting agent id; defaults to the MCP client name")]
    pub agent_id: Option<String>,
}

// ── Scientific-experiment subsystem ─────────────────────────────────────────

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentOpenParams {
    #[schemars(description = "Short experiment title (also the ledger filename stem)")]
    pub title: String,
    #[schemars(description = "The observation/question driving the experiment")]
    pub question: String,
    #[schemars(description = "Problem statement / reproduction / motivation")]
    pub context: Option<String>,
    #[schemars(
        description = "Kind: optimization | feature_refactor | feature_addition | bugfix | investigation | other (default other)"
    )]
    pub kind: Option<String>,
    #[schemars(description = "Owning project id; omit for a workspace-general experiment")]
    pub project_id: Option<i32>,
    #[schemars(
        description = "Owning project NAME (projects.name); resolved to an id when project_id is omitted. If neither is given, the project is inferred from the caller's cwd."
    )]
    pub project: Option<String>,
    #[schemars(description = "The first hypothesis statement (testable prediction)")]
    pub hypothesis: String,
    #[schemars(description = "Primary metric name, e.g. \"p99_latency_ms\", \"lcom4\"")]
    pub primary_metric: String,
    #[schemars(description = "Metric unit, e.g. \"ms\", \"MiB\", \"qps\"")]
    pub unit: Option<String>,
    #[schemars(description = "Predicted effect direction: increase | decrease | either | none")]
    pub predicted_direction: Option<String>,
    #[schemars(
        description = "For the default criterion's tail when none is supplied: true ⇒ lower metric is better (default true)"
    )]
    pub lower_is_better: Option<bool>,
    #[schemars(
        description = "Pre-registered acceptance criterion as JSON (e.g. {\"type\":\"welch_t\",\"alpha\":0.05,\"tail\":\"less\",\"min_effect\":{\"kind\":\"cohens_d\",\"threshold\":0.5}}). Omit for the kind default."
    )]
    pub acceptance_criterion: Option<serde_json::Value>,
    #[schemars(
        description = "Expected standardized effect (Cohen's d) for power-based sample sizing"
    )]
    pub expected_effect: Option<f64>,
    #[schemars(description = "Hardware descriptor JSON {host, gpu, cpu, ram_gb, os}")]
    pub hardware: Option<serde_json::Value>,
    #[schemars(description = "Git commit/branch at open time")]
    pub git_ref: Option<String>,
    #[schemars(description = "Plan / ADR reference path")]
    pub plan_ref: Option<String>,
    #[schemars(description = "Explicit slug; auto-derived from title when omitted")]
    pub slug: Option<String>,
    #[schemars(
        description = "Workspace/relative paths to anchor this experiment to (code it concerns)"
    )]
    pub anchor_paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentProtocolParams {
    #[schemars(description = "Experiment id (or use slug)")]
    pub experiment_id: Option<i64>,
    #[schemars(description = "Experiment slug (or use experiment_id)")]
    pub slug: Option<String>,
    #[schemars(description = "Hypothesis id; defaults to the experiment's first hypothesis")]
    pub hypothesis_id: Option<i64>,
    #[schemars(description = "Refined expected effect (Cohen's d) to re-size the sample")]
    pub expected_effect: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentRecordMeasurementParams {
    #[schemars(description = "Experiment id")]
    pub experiment_id: i64,
    #[schemars(description = "Hypothesis id this measurement is for (recommended)")]
    pub hypothesis_id: Option<i64>,
    #[schemars(description = "Arm label, e.g. \"control\" | \"treatment\" | a free label")]
    pub arm_label: String,
    #[schemars(description = "Arm kind: control | treatment | baseline")]
    pub arm_kind: String,
    #[schemars(
        description = "Metric name (matches the hypothesis's primary_metric or a secondary)"
    )]
    pub metric: String,
    #[schemars(description = "Metric unit")]
    pub unit: Option<String>,
    #[schemars(description = "Raw per-replicate (or per-unit) sample values")]
    pub samples: Vec<f64>,
    #[schemars(
        description = "Per-sample keys (e.g. file paths) for paired tests; must align 1:1 with samples"
    )]
    pub unit_keys: Option<Vec<String>>,
    #[schemars(
        description = "Optional per-sample dimensions aligned 1:1 with samples, e.g. {input_depth,input_nodes}; enables RSS/allocation slope comparisons."
    )]
    pub dimensions: Option<Vec<serde_json::Value>>,
    #[schemars(description = "Mark these as warm-up samples (excluded from the test)")]
    pub is_warmup: Option<bool>,
    #[schemars(
        description = "Metric source: external_benchmark | pgmcp_metric | agent_scalar | manual (default manual)"
    )]
    pub source: Option<String>,
    #[schemars(
        description = "Command spec JSON {cmd,args,env,cwd,warmup,runs} or {tool,args,ref}"
    )]
    pub command_spec: Option<serde_json::Value>,
    #[schemars(description = "Run plan JSON (replicates, warmup, pinning, …)")]
    pub run_plan: Option<serde_json::Value>,
    #[schemars(description = "Host metadata JSON (hardware, governor, pinned cores, env)")]
    pub host_meta: Option<serde_json::Value>,
    #[schemars(description = "Git ref this arm was measured at")]
    pub git_ref: Option<String>,
    #[schemars(description = "RNG seed used (for reproducibility)")]
    pub seed: Option<i64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentDecideParams {
    #[schemars(description = "Hypothesis id to decide")]
    pub hypothesis_id: i64,
    #[schemars(description = "Metric to test; defaults to the hypothesis's primary_metric")]
    pub metric: Option<String>,
    #[schemars(description = "Control arm label (default \"control\")")]
    pub control_arm: Option<String>,
    #[schemars(description = "Treatment arm label (default \"treatment\")")]
    pub treatment_arm: Option<String>,
    #[schemars(description = "Decider id (agent/operator)")]
    pub decided_by: Option<String>,
    #[schemars(description = "Operator prose appended to the auto-generated rationale")]
    pub rationale_note: Option<String>,
    #[schemars(
        description = "Emit a linked agent_outcomes row on accept/reject (consensus→mandate pipeline). Default true."
    )]
    pub link_outcome: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentSearchParams {
    #[schemars(description = "Natural-language query, e.g. \"arena allocation on the hot path\"")]
    pub query: String,
    #[schemars(description = "Restrict to a project id; omit for CROSS-PROJECT recall")]
    pub project_id: Option<i32>,
    #[schemars(description = "Filter by kind (optimization | feature_refactor | …)")]
    pub kind: Option<String>,
    #[schemars(
        description = "Filter by a hypothesis verdict (accepted | rejected | inconclusive)"
    )]
    pub verdict: Option<String>,
    #[schemars(description = "Max results (default 20, max 100)")]
    pub limit: Option<i32>,
}

/// Parameters for `experiment_preregister_context_tape` (Crucible P9). The tool
/// always returns the FROZEN pre-registration (arms, families, metrics, the
/// composite criterion, the dataset-gated note). When `open=true` it opens the
/// experiment through the standard `experiment_open` path (locking the frozen
/// criterion). When `cells` are supplied with a resolved experiment+hypothesis
/// it records them through the standard measurement path and decides against the
/// frozen criterion. Promotion of a verified positive decision into memory is
/// gated on `[experiments] allow_promotion` (default OFF) AND `promote_to_obs`.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentPreregisterContextTapeParams {
    #[schemars(
        description = "Open the pre-registered experiment (insert experiment + hypothesis with the \
                       frozen criterion locked). Default false: just echo the frozen definition."
    )]
    pub open: Option<bool>,
    #[schemars(description = "Owning project id; omit for a workspace-general experiment")]
    pub project_id: Option<i32>,
    #[schemars(
        description = "Existing experiment id to record cells against / decide (skip when open=true \
                       returns a fresh one)"
    )]
    pub experiment_id: Option<i64>,
    #[schemars(description = "Existing hypothesis id to record cells against / decide")]
    pub hypothesis_id: Option<i64>,
    #[schemars(
        description = "Real per-(arm,family,metric) measurements to record then decide. Each item: \
                       {arm: control|treatment|baseline, family: oolong_pairs|browsecomp_plus|\
                       longbench_codeqa, metric: accuracy|dollar_cost|p95_latency_ms|\
                       max_context_handled|pages_resident_vs_window, samples: [f64,…]}. NEVER \
                       fabricated — supply real benchmark output."
    )]
    pub cells: Option<Vec<serde_json::Value>>,
    #[schemars(
        description = "Run the frozen-criterion decision after recording (or over already-recorded \
                       samples). Default true when cells are supplied or ids resolve."
    )]
    pub decide: Option<bool>,
    #[schemars(
        description = "On a VERIFIED positive decision, supersede this memory_observations id with \
                       the decision summary. Gated additionally on [experiments] allow_promotion \
                       (default OFF). Omit to never promote."
    )]
    pub promote_to_obs: Option<i64>,
    #[schemars(description = "Decider id recorded on the decision (agent/operator label)")]
    pub decided_by: Option<String>,
}

// ============================================================================
// Thread 5b — experiment-API hardening (run finalize/status audit, paired-corpus
// 2×2 counts, artifact ingestion). EXPERIMENT subsystem only — these tools never
// touch the work-item tracker or post →verified evidence (the self-verification
// loophole was reverted 2026-06-20; see tool_experiments.rs).
// ============================================================================

/// Parameters for `experiment_record_paired_binary_counts` — store the
/// paired-corpus 2×2 (`{both_correct, control_only, treatment_only, both_wrong}`)
/// for a `(experiment, hypothesis, metric)` and return the SERVER-COMPUTED
/// McNemar verdict. The agent supplies the counts; the daemon computes the test.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentRecordPairedBinaryCountsParams {
    #[schemars(description = "Experiment slug (resolved to its id)")]
    pub experiment_slug: String,
    #[schemars(
        description = "Hypothesis id (REQUIRED: the 2×2 is per-hypothesis; the upsert dedupes on \
                       (experiment, hypothesis, metric))"
    )]
    pub hypothesis_id: i64,
    #[schemars(description = "Metric name the 2×2 scores (e.g. \"answer_correct\")")]
    pub metric: String,
    #[schemars(description = "Cases BOTH arms got correct (the a cell; ≥ 0)")]
    pub both_correct: i64,
    #[schemars(
        description = "Cases ONLY the control arm got correct (the b cell; ≥ 0). Discordant."
    )]
    pub control_only: i64,
    #[schemars(
        description = "Cases ONLY the treatment arm got correct (the c cell; ≥ 0). Discordant."
    )]
    pub treatment_only: i64,
    #[schemars(description = "Cases BOTH arms got wrong (the d cell; ≥ 0)")]
    pub both_wrong: i64,
    #[schemars(description = "Control arm label, resolved to a run id pointer (optional)")]
    pub control_arm: Option<String>,
    #[schemars(description = "Treatment arm label, resolved to a run id pointer (optional)")]
    pub treatment_arm: Option<String>,
    #[schemars(description = "Provenance of the counts (e.g. \"external_benchmark\"; optional)")]
    pub source: Option<String>,
}

/// Parameters for `experiment_finalize_run` — seal a measurement run for use in a
/// decision (compute + store its tamper-evident samples digest, set
/// `status='finalized'`, append to the immutable audit trail).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentFinalizeRunParams {
    #[schemars(description = "Experiment slug (resolved to its id)")]
    pub experiment_slug: String,
    #[schemars(description = "Hypothesis id the run belongs to (optional; matches a NULL run)")]
    pub hypothesis_id: Option<i64>,
    #[schemars(description = "Arm label of the run to finalize")]
    pub arm_label: String,
    #[schemars(description = "Reason recorded on the audit trail (default \"finalized via MCP\")")]
    pub reason: Option<String>,
    #[schemars(description = "Actor recorded on the audit trail (default \"mcp\")")]
    pub changed_by: Option<String>,
}

/// Parameters for `experiment_set_run_status` — audited EXCLUSION of a run from
/// decisions (`invalid` / `superseded` only). The anti-cherry-pick guardrail: any
/// decision that consumed the run is re-opened (its verdict reverts to pending).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentSetRunStatusParams {
    #[schemars(description = "Experiment slug (resolved to its id)")]
    pub experiment_slug: String,
    #[schemars(description = "Hypothesis id the run belongs to (optional; matches a NULL run)")]
    pub hypothesis_id: Option<i64>,
    #[schemars(description = "Arm label of the run whose status changes")]
    pub arm_label: String,
    #[schemars(
        description = "New status: \"invalid\" | \"superseded\" ONLY (use experiment_finalize_run \
                       for \"finalized\"; \"pending\"/\"complete\" are not settable here)"
    )]
    pub status: String,
    #[schemars(
        description = "REQUIRED non-empty reason for the exclusion (recorded on the audit trail)"
    )]
    pub reason: String,
    #[schemars(description = "Actor recorded on the audit trail (default \"mcp\")")]
    pub changed_by: Option<String>,
}

/// Parameters for `experiment_record_measurement_from_artifact` — parse a
/// benchmark artifact file SERVER-SIDE (CSV / JSONL) and ingest its numeric
/// column as samples, so the agent passes a path, not a giant inline payload.
/// The path is resolved against the daemon's working directory, CANONICALIZED,
/// and REJECTED if it escapes that root (path-traversal safety — no `/etc/*`).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExperimentRecordMeasurementFromArtifactParams {
    #[schemars(description = "Experiment slug (resolved to its id)")]
    pub experiment_slug: String,
    #[schemars(description = "Hypothesis id this measurement is for (recommended)")]
    pub hypothesis_id: Option<i64>,
    #[schemars(
        description = "Arm label for the ingested run (ignored when arm_column splits rows per-arm)"
    )]
    pub arm_label: String,
    #[schemars(description = "Arm kind: control | treatment | baseline (default treatment)")]
    pub arm_kind: Option<String>,
    #[schemars(description = "Metric name to record the samples under")]
    pub metric: String,
    #[schemars(
        description = "Working-directory-relative path to the artifact (canonicalized; must stay \
                       within the daemon's working directory — absolute or escaping paths reject)"
    )]
    pub artifact_path: String,
    #[schemars(description = "Artifact format: \"csv\" | \"jsonl\"")]
    pub format: String,
    #[schemars(description = "Column/field name holding the numeric metric value")]
    pub value_column: String,
    #[schemars(
        description = "Column/field names whose joined values form each sample's unit_key (paired \
                       tests). Optional."
    )]
    pub unit_key_columns: Option<Vec<String>>,
    #[schemars(
        description = "If present, split rows into per-arm runs by THIS column's value (overrides \
                       arm_label per row). Optional."
    )]
    pub arm_column: Option<String>,
    #[schemars(
        description = "Column whose truthy value marks a row as warm-up (excluded from the test). \
                       Optional."
    )]
    pub is_warmup_column: Option<String>,
    #[schemars(
        description = "Simple key=value row filters (string equality on the raw cell). Only rows \
                       matching ALL pairs are ingested. Optional."
    )]
    pub filters: Option<std::collections::BTreeMap<String, String>>,
    #[schemars(description = "Metric source label (default external_benchmark)")]
    pub source: Option<String>,
}
