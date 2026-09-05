//! End-to-end PostgreSQL/MCP coverage for Fibonacci planning and scheduling.

use crate::common::text_of;
use pgmcp::db::queries::{TransferApproval, approve_transfer_proposal, insert_relation_guarded};
use pgmcp_testing::pool_tool_helpers::server_with_pool;
use pgmcp_testing::require_test_db;
use serde_json::{Value, json};
use uuid::Uuid;

fn unique(stem: &str) -> String {
    format!("{stem}-{}", Uuid::new_v4().simple())
}

async fn create(
    server: &pgmcp::mcp::server::McpServer,
    kind: &str,
    title: &str,
    public_id: &str,
    parent: Option<&str>,
    priority: i32,
    weight: i32,
) -> Value {
    let result = server
        .call_tool_cli(
            "work_item_create",
            json!({
                "kind": kind,
                "title": title,
                "public_id": public_id,
                "parent_public_id": parent,
                "priority": priority,
                "weight": weight,
                "created_by": "kanban-smoke",
                "scope_classification": "planned",
                "scope_rationale": "approved integration-test epic plan",
            }),
        )
        .await
        .expect("create work item");
    serde_json::from_str(&text_of(&result)).expect("created item json")
}

#[tokio::test]
async fn scheduler_orders_milestones_and_enforces_governance() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let server = server_with_pool(pool.clone());
    let epic = unique("kanban-epic");
    let m0 = unique("kanban-m0");
    let m1 = unique("kanban-m1");
    let first = unique("kanban-first");
    let later = unique("kanban-later");
    let heavy = unique("kanban-heavy");
    let other_epic = unique("kanban-other-epic");
    let other_leaf = unique("kanban-other-leaf");

    let epic_row = create(&server, "epic", "Scheduler smoke epic", &epic, None, 100, 0).await;
    assert_eq!(epic_row["weight"].as_f64(), Some(0.0));
    let project_name = unique("kanban-project");
    let project_path = format!("/tmp/{project_name}");
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name) VALUES ($1, $1, $2) RETURNING id",
    )
    .bind(&project_path)
    .bind(&project_name)
    .fetch_one(&pool)
    .await
    .expect("create project for completion-boundary default");
    sqlx::query("UPDATE work_items SET project_id = $2 WHERE public_id = $1")
        .bind(&epic)
        .bind(project_id)
        .execute(&pool)
        .await
        .expect("scope epic to project");
    assert!(
        server
            .call_tool_cli(
                "work_item_create",
                json!({
                    "kind": "task",
                    "title": "Ambiguous unclassified scope",
                    "parent_public_id": epic,
                    "weight": 1,
                    "created_by": "kanban-smoke",
                }),
            )
            .await
            .is_err(),
        "work inside an epic must fail closed without scope classification"
    );
    let milestone_row = create(
        &server,
        "milestone",
        "Usable slice",
        &m0,
        Some(&epic),
        100,
        0,
    )
    .await;
    assert_eq!(
        milestone_row["project_id"].as_i64(),
        Some(i64::from(project_id))
    );
    create(
        &server,
        "milestone",
        "Polish slice",
        &m1,
        Some(&epic),
        50,
        0,
    )
    .await;
    let first_row = create(
        &server,
        "task",
        "First milestone leaf",
        &first,
        Some(&m0),
        10,
        1,
    )
    .await;
    assert_eq!(
        first_row["project_id"].as_i64(),
        Some(i64::from(project_id))
    );
    assert_eq!(
        first_row["completion_commit_required"].as_bool(),
        Some(true),
        "actionable children inherit the epic project and its completion-boundary default"
    );
    create(&server, "epic", "Other scope", &other_epic, None, 1, 0).await;
    create(
        &server,
        "task",
        "Other scope leaf",
        &other_leaf,
        Some(&other_epic),
        1,
        1,
    )
    .await;
    assert!(
        server
            .call_tool_cli(
                "work_item_reparent",
                json!({
                    "public_id": first,
                    "new_parent_public_id": other_epic,
                    "changed_by": "kanban-smoke",
                }),
            )
            .await
            .is_err(),
        "agents cannot widen scope by cross-epic reparenting"
    );
    let cross_epic_preview = server
        .call_tool_cli(
            "work_item_link",
            json!({
                "from_public_id": first,
                "to_public_id": other_leaf,
                "relation_type": "depends_on",
                "satisfaction_gate": "verified",
                "created_by": "kanban-smoke",
                "dry_run": true,
            }),
        )
        .await
        .expect("cross-epic dependency preview");
    let cross_epic_preview: Value =
        serde_json::from_str(&text_of(&cross_epic_preview)).expect("dependency preview json");
    assert_eq!(cross_epic_preview["cross_epic"].as_bool(), Some(true));
    create(
        &server,
        "task",
        "Later high priority leaf",
        &later,
        Some(&m1),
        100,
        1,
    )
    .await;
    create(
        &server,
        "task",
        "Needs decomposition",
        &heavy,
        Some(&m0),
        90,
        3,
    )
    .await;

    let plan = server
        .call_tool_cli(
            "scheduler_plan",
            json!({
                "epic_public_id": epic,
                "policy": "milestone_priority",
                "agent_id": "kanban-smoke",
                "persist": true,
                "reason": "integration smoke",
            }),
        )
        .await
        .expect("schedule epic");
    let plan: Value = serde_json::from_str(&text_of(&plan)).expect("schedule json");
    assert_eq!(
        plan["plan"]["order"][0]["public_id"].as_str(),
        Some(first.as_str())
    );
    assert!(
        plan["plan"]["issues"]
            .as_array()
            .expect("issues")
            .iter()
            .any(|issue| issue.as_str().is_some_and(|text| text.contains(&heavy))),
        "heavy leaf must be excluded with decomposition guidance"
    );
    assert!(plan["revision_id"].as_i64().is_some());
    let stale_revision = plan["revision_id"].as_i64().expect("revision id");

    // Any relevant epic mutation consumes the revision. A stale revision can
    // never authorize even the previously first task.
    server
        .call_tool_cli(
            "work_item_update",
            json!({"public_id": later, "priority": 99}),
        )
        .await
        .expect("mutate a schedule input");
    let stale_claim = server
        .call_tool_cli(
            "work_item_claim",
            json!({
                "public_id": first,
                "agent_id": "kanban-executor",
                "scheduler_revision_id": stale_revision,
            }),
        )
        .await
        .expect("stale claim returns structured refusal");
    let stale_claim: Value =
        serde_json::from_str(&text_of(&stale_claim)).expect("stale claim json");
    assert_eq!(stale_claim["claimed"].as_bool(), Some(false));
    let stale_claim_next = server
        .call_tool_cli(
            "work_item_claim_next",
            json!({
                "plan_public_id": epic,
                "agent_id": "kanban-next-executor",
                "scheduler_revision_id": stale_revision,
            }),
        )
        .await
        .expect("stale claim-next returns structured refusal");
    let stale_claim_next: Value =
        serde_json::from_str(&text_of(&stale_claim_next)).expect("stale claim-next json");
    assert_eq!(stale_claim_next["claimed"].as_bool(), Some(false));

    let fresh = server
        .call_tool_cli(
            "scheduler_plan",
            json!({
                "epic_public_id": epic,
                "agent_id": "kanban-executor",
                "persist": true,
                "reason": "replace stale revision",
            }),
        )
        .await
        .expect("fresh schedule");
    let fresh: Value = serde_json::from_str(&text_of(&fresh)).expect("fresh schedule json");
    let fresh_revision = fresh["revision_id"].as_i64().expect("fresh revision id");
    let fresh_claim = server
        .call_tool_cli(
            "work_item_claim_next",
            json!({
                "plan_public_id": epic,
                "agent_id": "kanban-executor",
                "scheduler_revision_id": fresh_revision,
            }),
        )
        .await
        .expect("fresh scheduler-authorized claim-next");
    let fresh_claim: Value =
        serde_json::from_str(&text_of(&fresh_claim)).expect("fresh claim-next json");
    assert_eq!(fresh_claim["claimed"].as_bool(), Some(true));
    assert_eq!(
        fresh_claim["item"]["public_id"].as_str(),
        Some(first.as_str()),
        "claim-next must consume the fresh revision's first scheduled task"
    );
    assert!(
        server
            .call_tool_cli(
                "scheduler_plan",
                json!({
                    "epic_public_id": epic,
                    "agent_id": "kanban-executor",
                    "current_task_public_id": later,
                }),
            )
            .await
            .is_err(),
        "an unclaimed leaf cannot be injected as a sticky incumbent"
    );
    assert!(
        server
            .call_tool_cli(
                "scheduler_plan",
                json!({
                    "epic_public_id": epic,
                    "agent_id": "different-agent",
                    "current_task_public_id": first,
                }),
            )
            .await
            .is_err(),
        "an agent cannot inject another agent's claim as its incumbent"
    );

    let revisions = server
        .call_tool_cli(
            "scheduler_revision_list",
            json!({"epic_public_id": epic, "limit": 5}),
        )
        .await
        .expect("list schedule revisions");
    let revisions: Value = serde_json::from_str(&text_of(&revisions)).expect("revision json");
    assert!(!revisions.as_array().expect("revision array").is_empty());
    assert!(
        server
            .call_tool_cli(
                "scheduler_revision_list",
                json!({"epic_public_id": first, "limit": 5}),
            )
            .await
            .is_err(),
        "schedule revisions are an epic-only API"
    );
    assert!(
        server
            .call_tool_cli(
                "scheduler_plan",
                json!({"epic_public_id": epic, "material_improvement": 1.01}),
            )
            .await
            .is_err(),
        "hysteresis fractions outside [0,1] fail closed"
    );
    assert!(
        server
            .call_tool_cli(
                "scheduler_plan",
                json!({
                    "epic_public_id": epic,
                    "agent_id": "kanban-executor",
                    "current_task_public_id": other_leaf,
                }),
            )
            .await
            .is_err(),
        "an explicit incumbent must be an executable leaf in the scheduled epic"
    );

    let tree = server
        .call_tool_cli(
            "work_item_tree_render",
            json!({"root_public_id": epic, "agent_id": "kanban-smoke"}),
        )
        .await
        .expect("render task tree");
    let tree: Value = serde_json::from_str(&text_of(&tree)).expect("tree json");
    assert!(
        tree["nodes"]
            .as_array()
            .is_some_and(|nodes| nodes.len() >= 6)
    );
    assert!(tree["nodes"][0]["short_description"].is_string());
    assert!(
        tree["nodes"]
            .as_array()
            .expect("tree nodes")
            .iter()
            .all(|node| node.get("body").is_none()),
        "tree responses omit long bodies"
    );

    let milestone_tree = server
        .call_tool_cli(
            "work_item_tree_render",
            json!({"root_public_id": epic, "milestone_public_id": m0}),
        )
        .await
        .expect("render inherited milestone tree");
    let milestone_tree: Value =
        serde_json::from_str(&text_of(&milestone_tree)).expect("milestone tree json");
    assert!(
        milestone_tree["nodes"]
            .as_array()
            .expect("milestone nodes")
            .iter()
            .any(|node| node["task_id"] == first),
        "milestone filtering includes descendant leaves that inherit the milestone"
    );

    let task_root_tree = server
        .call_tool_cli(
            "work_item_tree_render",
            json!({"root_public_id": epic, "task_public_id": first}),
        )
        .await
        .expect("render task-filtered subtree");
    let task_root_tree: Value =
        serde_json::from_str(&text_of(&task_root_tree)).expect("task-root tree json");
    assert_eq!(task_root_tree["count"].as_u64(), Some(1));
    assert_eq!(task_root_tree["nodes"][0]["epic_id"], epic);
    assert_eq!(
        task_root_tree["nodes"][0]["milestone"]["public_id"], m0,
        "task-root filtering preserves an inherited milestone even when its assigning ancestor is outside the visible subtree"
    );

    sqlx::query("UPDATE work_items SET status = 'claimed_done' WHERE public_id = $1")
        .bind(&m0)
        .execute(&pool)
        .await
        .expect("close ancestor milestone");
    let open_tree = server
        .call_tool_cli(
            "work_item_tree_render",
            json!({"root_public_id": epic, "include_completed": false}),
        )
        .await
        .expect("render open-only tree");
    let open_tree: Value = serde_json::from_str(&text_of(&open_tree)).expect("open tree json");
    assert!(
        open_tree["nodes"]
            .as_array()
            .expect("open tree nodes")
            .iter()
            .any(|node| node["task_id"] == m0),
        "completed ancestors remain as context for matching open descendants"
    );

    let heavy_claim = server
        .call_tool_cli(
            "work_item_claim",
            json!({"public_id": heavy, "agent_id": "kanban-smoke-heavy"}),
        )
        .await
        .expect("claim returns structured contention result");
    let heavy_claim: Value = serde_json::from_str(&text_of(&heavy_claim)).expect("claim json");
    assert_eq!(heavy_claim["claimed"].as_bool(), Some(false));
    assert!(
        server
            .call_tool_cli(
                "work_item_update",
                json!({
                    "public_id": heavy,
                    "indivisible_reason": "claimed by a different agent",
                    "changed_by": "different-agent",
                }),
            )
            .await
            .is_err(),
        "only the creator can declare its heavy leaf indivisible"
    );
    assert!(
        server
            .call_tool_cli(
                "work_item_create",
                json!({
                    "kind": "sub_task",
                    "title": "Misclassified decomposition",
                    "parent_public_id": heavy,
                    "weight": 1,
                    "created_by": "kanban-smoke",
                    "scope_classification": "planned",
                    "scope_rationale": "attempt to bypass decomposition attribution",
                }),
            )
            .await
            .is_err(),
        "children of a heavy item require decomposition classification"
    );
    assert!(
        server
            .call_tool_cli(
                "work_item_create",
                json!({
                    "kind": "sub_task",
                    "title": "Wrong-agent decomposition",
                    "parent_public_id": heavy,
                    "weight": 1,
                    "created_by": "different-agent",
                    "scope_classification": "decomposition",
                    "scope_rationale": "attempt by an agent other than the creator",
                }),
            )
            .await
            .is_err(),
        "the creating agent owns decomposition of its heavy item"
    );
    let decomposition_leaf = unique("kanban-decomposition-leaf");
    server
        .call_tool_cli(
            "work_item_create",
            json!({
                "kind": "sub_task",
                "title": "Creator-owned unit decomposition",
                "public_id": decomposition_leaf,
                "parent_public_id": heavy,
                "priority": 90,
                "weight": 1,
                "created_by": "kanban-smoke",
                "scope_classification": "decomposition",
                "scope_rationale": "creator breaks the heavy estimate into executable unit leaves",
            }),
        )
        .await
        .expect("creator-owned decomposition succeeds");

    let before_proposal = server
        .call_tool_cli("work_item_tree_render", json!({"root_public_id": epic}))
        .await
        .expect("render accepted scope before proposal");
    let before_proposal: Value =
        serde_json::from_str(&text_of(&before_proposal)).expect("pre-proposal tree json");
    let before_epic = before_proposal["nodes"]
        .as_array()
        .expect("pre-proposal nodes")
        .iter()
        .find(|node| node["task_id"] == epic)
        .expect("pre-proposal epic node");
    let before_completion = (
        before_epic["percent_complete"].as_u64(),
        before_epic["verified_percent_complete"].as_u64(),
    );

    let scope = server
        .call_tool_cli(
            "scope_change_propose",
            json!({
                "epic_public_id": epic,
                "title": "Potential tangent",
                "rationale": "Useful but not part of the accepted objective",
                "impact": "Adds one leaf and delays completion",
                "requested_by": "kanban-smoke",
                "weight": 1,
            }),
        )
        .await
        .expect("propose scope");
    let scope: Value = serde_json::from_str(&text_of(&scope)).expect("scope json");
    assert_eq!(scope["claimable"].as_bool(), Some(false));
    let proposal_task = scope["task_public_id"].as_str().expect("proposal task id");
    let proposal_controls: (bool, i64) = sqlx::query_as(
        "SELECT w.completion_commit_required,
                COUNT(h.id)::bigint
         FROM work_items w
         LEFT JOIN work_item_estimate_history h ON h.item_id = w.id
         WHERE w.public_id = $1
         GROUP BY w.completion_commit_required",
    )
    .bind(proposal_task)
    .fetch_one(&pool)
    .await
    .expect("load proposal controls");
    assert!(
        proposal_controls.0,
        "project-scoped proposed tasks require a completion commit"
    );
    assert_eq!(
        proposal_controls.1, 1,
        "a nonzero proposed estimate has an auditable initial history row"
    );
    let after_proposal = server
        .call_tool_cli("work_item_tree_render", json!({"root_public_id": epic}))
        .await
        .expect("render accepted scope after proposal");
    let after_proposal: Value =
        serde_json::from_str(&text_of(&after_proposal)).expect("post-proposal tree json");
    let after_epic = after_proposal["nodes"]
        .as_array()
        .expect("post-proposal nodes")
        .iter()
        .find(|node| node["task_id"] == epic)
        .expect("post-proposal epic node");
    assert_eq!(
        (
            after_epic["percent_complete"].as_u64(),
            after_epic["verified_percent_complete"].as_u64(),
        ),
        before_completion,
        "quarantined proposals must not alter accepted-scope completion rollups"
    );
    assert!(
        server
            .call_tool_cli(
                "work_item_set_status",
                json!({"public_id": proposal_task, "status": "claimed_done"}),
            )
            .await
            .is_err(),
        "quarantined proposals cannot manufacture completion evidence"
    );

    // A legacy token alone and an explicit false attestation cannot review the
    // proposal. An affirmed user authorization can approve it.
    assert!(
        server
            .call_tool_cli(
                "scope_change_review",
                json!({
                    "proposal_id": scope["proposal_id"],
                    "decision": "approve",
                    "reason": "test",
                    "user_token": "not-configured",
                }),
            )
            .await
            .is_err(),
        "a legacy token without user_authorized must be refused"
    );
    assert!(
        server
            .call_tool_cli(
                "scope_change_review",
                json!({
                    "proposal_id": scope["proposal_id"],
                    "decision": "approve",
                    "reason": "test",
                    "user_authorized": false,
                }),
            )
            .await
            .is_err(),
        "scope review with user_authorized=false must be refused"
    );
    let reviewed = server
        .call_tool_cli(
            "scope_change_review",
            json!({
                "proposal_id": scope["proposal_id"],
                "decision": "approve",
                "reason": "approved in the test conversation",
                "user_authorized": true,
            }),
        )
        .await
        .expect("scope review with user authorization attested succeeds");
    let reviewed: Value = serde_json::from_str(&text_of(&reviewed)).expect("review json");
    assert_eq!(reviewed["scope_state"].as_str(), Some("approved"));
    assert_eq!(reviewed["claimable"].as_bool(), Some(true));

    assert!(
        server
            .call_tool_cli(
                "work_item_effort_record",
                json!({
                    "public_id": first,
                    "agent_id": "   ",
                    "active_seconds": 1,
                }),
            )
            .await
            .is_err(),
        "effort observations require an attributable agent"
    );

    let effort = server
        .call_tool_cli(
            "work_item_effort_record",
            json!({
                "public_id": first,
                "agent_id": "kanban-smoke",
                "active_seconds": 4000,
                "spawned_items": 1,
            }),
        )
        .await
        .expect("record effort");
    let effort: Value = serde_json::from_str(&text_of(&effort)).expect("effort json");
    assert_eq!(effort["reestimated"].as_bool(), Some(true));
    assert_eq!(effort["decomposition_required"].as_bool(), Some(true));
    assert_eq!(effort["reschedule_required"].as_bool(), Some(true));

    let invalid = sqlx::query("UPDATE work_items SET weight = 4.0 WHERE public_id = $1")
        .bind(&epic)
        .execute(&pool)
        .await;
    assert!(
        invalid.is_err(),
        "database must reject non-Fibonacci weights"
    );
}

#[tokio::test]
async fn scheduler_claim_frontier_skips_unavailable_heads_atomically() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let server = std::sync::Arc::new(server_with_pool(pool.clone()));
    let epic = unique("claim-frontier-epic");
    let blocked = unique("claim-frontier-blocked");
    let triage = unique("claim-frontier-triage");
    let active_claim = unique("claim-frontier-active-claim");
    let dependency_blocked = unique("claim-frontier-dependency-blocked");
    let pending = unique("claim-frontier-pending");
    let confirmed = unique("claim-frontier-confirmed");
    let ready = unique("claim-frontier-ready");
    let resumable = unique("claim-frontier-resumable");
    let verifying = unique("claim-frontier-verifying");

    create(&server, "epic", "Claim frontier", &epic, None, 100, 0).await;
    for (kind, title, public_id, priority) in [
        ("task", "Explicitly blocked", blocked.as_str(), 100),
        ("bug", "Awaiting triage", triage.as_str(), 95),
        ("task", "Actively owned", active_claim.as_str(), 92),
        (
            "task",
            "Dependency blocked",
            dependency_blocked.as_str(),
            90,
        ),
        ("task", "Pending executable", pending.as_str(), 80),
        ("bug", "Confirmed executable", confirmed.as_str(), 70),
        ("task", "Ready executable", ready.as_str(), 60),
        ("task", "Resumable executable", resumable.as_str(), 55),
        ("task", "Verification underway", verifying.as_str(), 50),
    ] {
        create(&server, kind, title, public_id, Some(&epic), priority, 1).await;
    }
    for (public_id, status) in [
        (&blocked, "blocked"),
        (&triage, "triage"),
        (&confirmed, "confirmed"),
        (&ready, "ready"),
        (&resumable, "in_progress"),
        (&verifying, "verifying"),
    ] {
        sqlx::query("UPDATE work_items SET status = $2 WHERE public_id = $1")
            .bind(public_id)
            .bind(status)
            .execute(&pool)
            .await
            .expect("seed lifecycle state");
    }
    sqlx::query(
        "UPDATE work_items
         SET claimed_by = 'another-agent',
             claimed_at = NOW(),
             lease_expires_at = NOW() + INTERVAL '1 hour'
         WHERE public_id = $1",
    )
    .bind(&active_claim)
    .execute(&pool)
    .await
    .expect("seed active foreign lease");
    server
        .call_tool_cli(
            "work_item_link",
            json!({
                "from_public_id": dependency_blocked,
                "to_public_id": blocked,
                "relation_type": "depends_on",
                "satisfaction_gate": "verified",
                "created_by": "claim-frontier-test",
            }),
        )
        .await
        .expect("link unresolved dependency");

    let plan = server
        .call_tool_cli(
            "scheduler_plan",
            json!({
                "epic_public_id": epic,
                "agent_id": "claim-frontier-planner",
                "persist": true,
                "reason": "mixed frontier regression",
            }),
        )
        .await
        .expect("plan mixed frontier");
    let plan: Value = serde_json::from_str(&text_of(&plan)).expect("frontier plan json");
    let order = plan["plan"]["order"]
        .as_array()
        .expect("executable order")
        .iter()
        .map(|task| task["public_id"].as_str().expect("scheduled id"))
        .collect::<Vec<_>>();
    assert_eq!(
        order,
        vec![
            pending.as_str(),
            confirmed.as_str(),
            ready.as_str(),
            resumable.as_str(),
        ],
        "only executable statuses belong to the optimizer order"
    );
    let unavailable = plan["plan"]["blocked_tasks"]
        .as_array()
        .expect("structured unavailable work")
        .iter()
        .map(|task| task["public_id"].as_str().expect("blocked id"))
        .collect::<std::collections::HashSet<_>>();
    for expected in [&blocked, &triage, &active_claim, &dependency_blocked] {
        assert!(
            unavailable.contains(expected.as_str()),
            "{} remains visible outside the executable order",
            expected
        );
    }
    assert!(
        !order.contains(&verifying.as_str()),
        "verification-stage work is neither claimable nor scheduled"
    );

    let revision = plan["revision_id"].as_i64().expect("persisted revision");
    let claim = |server: std::sync::Arc<pgmcp::mcp::server::McpServer>, agent: &'static str| {
        let epic = epic.clone();
        async move {
            server
                .call_tool_cli(
                    "work_item_claim_next",
                    json!({
                        "plan_public_id": epic,
                        "agent_id": agent,
                        "scheduler_revision_id": revision,
                    }),
                )
                .await
        }
    };
    let (left, right) = tokio::join!(
        claim(server.clone(), "claim-frontier-a"),
        claim(server.clone(), "claim-frontier-b")
    );
    let decode = |result: Result<rmcp::model::CallToolResult, rmcp::ErrorData>| {
        let value: Value = serde_json::from_str(&text_of(&result.expect("claim call")))
            .expect("claim response json");
        (
            value["claimed"].as_bool().unwrap_or(false),
            value["item"]["public_id"].as_str().map(str::to_owned),
        )
    };
    let left = decode(left);
    let right = decode(right);
    assert!(left.0 ^ right.0, "one fresh-revision claimant must win");
    assert_eq!(
        if left.0 { left.1 } else { right.1 },
        Some(pending),
        "the atomic winner consumes the first executable task"
    );
}

#[tokio::test]
async fn all_blocked_frontier_is_empty_until_replanned_after_unblock() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let server = server_with_pool(pool.clone());
    let epic = unique("empty-frontier-epic");
    let leaf = unique("empty-frontier-leaf");
    create(&server, "epic", "Empty frontier", &epic, None, 100, 0).await;
    create(&server, "task", "Blocked leaf", &leaf, Some(&epic), 100, 1).await;
    sqlx::query("UPDATE work_items SET status = 'blocked' WHERE public_id = $1")
        .bind(&leaf)
        .execute(&pool)
        .await
        .expect("seed explicit blocked state");

    let blocked_plan = server
        .call_tool_cli(
            "scheduler_plan",
            json!({"epic_public_id": epic, "persist": true}),
        )
        .await
        .expect("plan all-blocked epic");
    let blocked_plan: Value =
        serde_json::from_str(&text_of(&blocked_plan)).expect("blocked plan json");
    assert_eq!(
        blocked_plan["plan"]["order"].as_array().map(Vec::len),
        Some(0)
    );
    assert_eq!(
        blocked_plan["plan"]["blocked_tasks"][0]["public_id"].as_str(),
        Some(leaf.as_str())
    );
    let blocked_claim = server
        .call_tool_cli(
            "work_item_claim_next",
            json!({
                "plan_public_id": epic,
                "agent_id": "empty-frontier-agent",
                "scheduler_revision_id": blocked_plan["revision_id"],
            }),
        )
        .await
        .expect("empty frontier returns structured refusal");
    let blocked_claim: Value =
        serde_json::from_str(&text_of(&blocked_claim)).expect("blocked claim json");
    assert_eq!(blocked_claim["claimed"].as_bool(), Some(false));

    server
        .call_tool_cli(
            "work_item_set_status",
            json!({
                "public_id": leaf,
                "status": "ready",
                "reason": "blocker cleared",
            }),
        )
        .await
        .expect("unblock leaf");
    let ready_plan = server
        .call_tool_cli(
            "scheduler_plan",
            json!({"epic_public_id": epic, "persist": true}),
        )
        .await
        .expect("replan after unblock");
    let ready_plan: Value = serde_json::from_str(&text_of(&ready_plan)).expect("ready plan json");
    assert_eq!(
        ready_plan["plan"]["order"][0]["public_id"].as_str(),
        Some(leaf.as_str())
    );
    let ready_claim = server
        .call_tool_cli(
            "work_item_claim_next",
            json!({
                "plan_public_id": epic,
                "agent_id": "empty-frontier-agent",
                "scheduler_revision_id": ready_plan["revision_id"],
            }),
        )
        .await
        .expect("fresh replanned claim");
    let ready_claim: Value =
        serde_json::from_str(&text_of(&ready_claim)).expect("ready claim json");
    assert_eq!(ready_claim["claimed"].as_bool(), Some(true));
    assert_eq!(
        ready_claim["item"]["public_id"].as_str(),
        Some(leaf.as_str())
    );
}

#[tokio::test]
async fn governed_reorder_dependencies_portfolio_and_transfer_proposal() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let server = server_with_pool(pool.clone());
    let project_name = unique("kanban-v2-project");
    let project_path = format!("/tmp/{project_name}");
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name)
         VALUES ($1, $1, $2) RETURNING id",
    )
    .bind(&project_path)
    .bind(&project_name)
    .fetch_one(&pool)
    .await
    .expect("create planner-v2 project");

    let plan = unique("kanban-v2-plan");
    let epic_a = unique("kanban-v2-epic-a");
    let epic_b = unique("kanban-v2-epic-b");
    create(&server, "plan", "Planner v2 portfolio", &plan, None, 90, 0).await;
    sqlx::query("UPDATE work_items SET project_id = $1 WHERE public_id = $2")
        .bind(project_id)
        .bind(&plan)
        .execute(&pool)
        .await
        .expect("scope portfolio to project");
    // Both epics deliberately share one plan root. Portfolio classification
    // must use the nearest epic, not the materialized root id.
    create(
        &server,
        "epic",
        "Planner v2 epic A",
        &epic_a,
        Some(&plan),
        80,
        0,
    )
    .await;
    create(
        &server,
        "epic",
        "Planner v2 epic B",
        &epic_b,
        Some(&plan),
        70,
        0,
    )
    .await;

    let first = unique("kanban-v2-first");
    let second = unique("kanban-v2-second");
    let prerequisite = unique("kanban-v2-prerequisite");
    create(&server, "task", "First card", &first, Some(&epic_a), 50, 1).await;
    create(
        &server,
        "task",
        "Second card",
        &second,
        Some(&epic_a),
        50,
        1,
    )
    .await;
    create(
        &server,
        "task",
        "External prerequisite",
        &prerequisite,
        Some(&epic_b),
        50,
        1,
    )
    .await;

    let reordered = server
        .call_tool_cli(
            "work_item_reorder",
            json!({
                "public_id": second,
                "before_public_id": first,
                "changed_by": "kanban-v2-smoke",
            }),
        )
        .await
        .expect("planning-phase reorder");
    let reordered: Value =
        serde_json::from_str(&text_of(&reordered)).expect("reorder response json");
    assert_eq!(reordered["impact"]["phase"].as_str(), Some("planning"));
    let positions: (i64, i64) = sqlx::query_as(
        "SELECT
           (SELECT board_position FROM work_items WHERE public_id = $1),
           (SELECT board_position FROM work_items WHERE public_id = $2)",
    )
    .bind(&second)
    .bind(&first)
    .fetch_one(&pool)
    .await
    .expect("read reordered positions");
    assert!(
        positions.0 < positions.1,
        "second card must move before first"
    );

    server
        .call_tool_cli(
            "work_item_link",
            json!({
                "from_public_id": first,
                "to_public_id": prerequisite,
                "relation_type": "depends_on",
                "satisfaction_gate": "verified",
                "created_by": "kanban-v2-smoke",
            }),
        )
        .await
        .expect("cross-epic verified dependency");
    let cycle = server
        .call_tool_cli(
            "work_item_link",
            json!({
                "from_public_id": prerequisite,
                "to_public_id": first,
                "relation_type": "depends_on",
                "satisfaction_gate": "claimed_done",
                "created_by": "kanban-v2-smoke",
            }),
        )
        .await;
    assert!(
        cycle.is_err(),
        "reverse edge must be rejected as a global cycle"
    );

    let (first_id, prerequisite_id, plan_id): (i64, i64, i64) = sqlx::query_as(
        "SELECT
           (SELECT id FROM work_items WHERE public_id = $1),
           (SELECT id FROM work_items WHERE public_id = $2),
           (SELECT id FROM work_items WHERE public_id = $3)",
    )
    .bind(&first)
    .bind(&prerequisite)
    .bind(&plan)
    .fetch_one(&pool)
    .await
    .expect("resolve direct-SQL guard fixtures");
    let direct_cycle = sqlx::query(
        "INSERT INTO item_relations
          (from_item_id, to_item_id, relation_type, satisfaction_gate, created_by)
         VALUES ($1, $2, 'depends_on', 'verified', 'direct-sql-cycle-test')",
    )
    .bind(prerequisite_id)
    .bind(first_id)
    .execute(&pool)
    .await;
    assert!(
        direct_cycle.is_err(),
        "database trigger must reject ordering cycles from direct SQL writers"
    );
    let direct_parent_cycle = sqlx::query("UPDATE work_items SET parent_id = $1 WHERE id = $2")
        .bind(first_id)
        .bind(plan_id)
        .execute(&pool)
        .await;
    assert!(
        direct_parent_cycle.is_err(),
        "database trigger must reject hierarchy cycles from direct SQL writers"
    );

    let concurrent_a = unique("kanban-v2-concurrent-a");
    let concurrent_b = unique("kanban-v2-concurrent-b");
    let concurrent_a_row = create(
        &server,
        "task",
        "Concurrent edge endpoint A",
        &concurrent_a,
        Some(&epic_a),
        45,
        1,
    )
    .await;
    let concurrent_b_row = create(
        &server,
        "task",
        "Concurrent edge endpoint B",
        &concurrent_b,
        Some(&epic_b),
        45,
        1,
    )
    .await;
    let concurrent_a_id = concurrent_a_row["id"].as_i64().expect("concurrent A id");
    let concurrent_b_id = concurrent_b_row["id"].as_i64().expect("concurrent B id");
    let (forward, reverse) = tokio::join!(
        insert_relation_guarded(
            &pool,
            concurrent_a_id,
            concurrent_b_id,
            "depends_on",
            Some("verified"),
            Some("concurrent-forward"),
            false,
        ),
        insert_relation_guarded(
            &pool,
            concurrent_b_id,
            concurrent_a_id,
            "depends_on",
            Some("verified"),
            Some("concurrent-reverse"),
            false,
        ),
    );
    let concurrent_results = [
        forward.expect("forward edge transaction"),
        reverse.expect("reverse edge transaction"),
    ];
    assert_eq!(
        concurrent_results
            .iter()
            .filter(|result| result.is_ok())
            .count(),
        1,
        "exactly one opposing concurrent edge may commit"
    );
    assert_eq!(
        concurrent_results
            .iter()
            .filter(|result| result.is_err())
            .count(),
        1,
        "the serialized loser must receive a concrete cycle witness"
    );

    // Seed a second project's cross-epic edge. A project-filtered portfolio
    // must never leak this unrelated coordination edge.
    let other_project_name = unique("kanban-v2-other-project");
    let other_project_path = format!("/tmp/{other_project_name}");
    let other_project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name)
         VALUES ($1, $1, $2) RETURNING id",
    )
    .bind(&other_project_path)
    .bind(&other_project_name)
    .fetch_one(&pool)
    .await
    .expect("create unrelated project");
    let other_epic_a = unique("kanban-v2-other-epic-a");
    let other_epic_b = unique("kanban-v2-other-epic-b");
    create(
        &server,
        "epic",
        "Unrelated epic A",
        &other_epic_a,
        None,
        10,
        0,
    )
    .await;
    create(
        &server,
        "epic",
        "Unrelated epic B",
        &other_epic_b,
        None,
        10,
        0,
    )
    .await;
    sqlx::query("UPDATE work_items SET project_id = $1 WHERE public_id = ANY($2)")
        .bind(other_project_id)
        .bind(vec![other_epic_a.as_str(), other_epic_b.as_str()])
        .execute(&pool)
        .await
        .expect("scope unrelated epics");
    let other_dependent = unique("kanban-v2-other-dependent");
    let other_prerequisite = unique("kanban-v2-other-prerequisite");
    create(
        &server,
        "task",
        "Unrelated dependent",
        &other_dependent,
        Some(&other_epic_a),
        10,
        1,
    )
    .await;
    create(
        &server,
        "task",
        "Unrelated prerequisite",
        &other_prerequisite,
        Some(&other_epic_b),
        10,
        1,
    )
    .await;
    server
        .call_tool_cli(
            "work_item_link",
            json!({
                "from_public_id": other_dependent,
                "to_public_id": other_prerequisite,
                "relation_type": "depends_on",
                "created_by": "kanban-v2-smoke",
            }),
        )
        .await
        .expect("unrelated cross-epic dependency");

    let portfolio = server
        .call_tool_cli(
            "portfolio_plan",
            json!({"project": project_name, "capacity": 1}),
        )
        .await
        .expect("portfolio projection");
    let portfolio: Value =
        serde_json::from_str(&text_of(&portfolio)).expect("portfolio response json");
    assert_eq!(portfolio["authority"].as_str(), Some("advisory_only"));
    assert!(
        portfolio["cross_epic_edges"]
            .as_array()
            .is_some_and(|edges| edges.iter().any(|edge| {
                edge["prerequisite"] == prerequisite && edge["dependent"] == first
            })),
        "portfolio must surface the cross-epic dependency"
    );
    assert!(
        portfolio["cross_epic_edges"]
            .as_array()
            .is_some_and(|edges| edges.iter().all(|edge| {
                edge["prerequisite"] != other_prerequisite && edge["dependent"] != other_dependent
            })),
        "project-filtered portfolio must exclude unrelated project edges"
    );

    let active = unique("kanban-v2-active");
    create(
        &server,
        "task",
        "Active transfer candidate",
        &active,
        Some(&epic_a),
        40,
        1,
    )
    .await;
    sqlx::query(
        "UPDATE work_items SET status = 'in_progress', started_at = NOW()
         WHERE public_id = $1",
    )
    .bind(&active)
    .execute(&pool)
    .await
    .expect("make transfer candidate active");
    let unjustified_execution_reorder = server
        .call_tool_cli(
            "work_item_reorder",
            json!({
                "public_id": first,
                "after_public_id": second,
                "changed_by": "kanban-v2-smoke",
            }),
        )
        .await;
    assert!(
        unjustified_execution_reorder.is_err(),
        "execution-phase ordering changes require rationale and impact"
    );
    let active_without_reorder_checkpoint = server
        .call_tool_cli(
            "work_item_reorder",
            json!({
                "public_id": active,
                "before_public_id": first,
                "changed_by": "kanban-v2-smoke",
                "rationale": "align the active card with the execution handoff",
                "impact": "changes the remaining manual order",
            }),
        )
        .await;
    assert!(
        active_without_reorder_checkpoint.is_err(),
        "moving a live card requires a durable checkpoint"
    );
    let execution_preview = server
        .call_tool_cli(
            "work_item_reorder",
            json!({
                "public_id": active,
                "before_public_id": first,
                "changed_by": "kanban-v2-smoke",
                "rationale": "align the active card with the execution handoff",
                "impact": "changes the remaining manual order",
                "checkpoint_note": "active work is saved at the handoff boundary",
                "dry_run": true,
            }),
        )
        .await
        .expect("fully justified execution reorder preview");
    let execution_preview: Value =
        serde_json::from_str(&text_of(&execution_preview)).expect("execution preview json");
    assert_eq!(
        execution_preview["impact"]["phase"].as_str(),
        Some("execution")
    );
    assert_eq!(
        execution_preview["impact"]["active_items"].as_i64(),
        Some(1)
    );
    assert_eq!(execution_preview["impact"]["dry_run"].as_bool(), Some(true));

    let active_without_checkpoint = server
        .call_tool_cli(
            "work_item_transfer_propose",
            json!({
                "public_id": active,
                "new_parent_public_id": epic_b,
                "requested_by": "kanban-v2-smoke",
                "rationale": "move active ownership",
                "impact": "changes the executing epic",
                "dry_run": true,
            }),
        )
        .await;
    assert!(
        active_without_checkpoint.is_err(),
        "dry-run must execute the live-work checkpoint validation"
    );

    let container = unique("kanban-v2-container");
    let nested_epic = unique("kanban-v2-nested-epic");
    create(
        &server,
        "task",
        "Container with nested epic",
        &container,
        Some(&epic_a),
        30,
        1,
    )
    .await;
    create(
        &server,
        "epic",
        "Nested ownership boundary",
        &nested_epic,
        Some(&container),
        30,
        0,
    )
    .await;
    let nested_transfer = server
        .call_tool_cli(
            "work_item_transfer_propose",
            json!({
                "public_id": container,
                "new_parent_public_id": epic_b,
                "requested_by": "kanban-v2-smoke",
                "rationale": "attempt to move nested ownership",
                "impact": "would blur epic ownership",
                "dry_run": true,
            }),
        )
        .await;
    assert!(
        nested_transfer.is_err(),
        "dry-run must reject a subtree containing a nested epic"
    );

    let proposal_count_before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM work_item_transfer_proposals")
            .fetch_one(&pool)
            .await
            .expect("count proposals before dry-run");
    let valid_preview = server
        .call_tool_cli(
            "work_item_transfer_propose",
            json!({
                "public_id": second,
                "new_parent_public_id": epic_b,
                "requested_by": "kanban-v2-smoke",
                "rationale": "preview an independent ownership move",
                "impact": "would invalidate both epic schedules",
                "dry_run": true,
            }),
        )
        .await
        .expect("fully validated transfer dry-run");
    let valid_preview: Value =
        serde_json::from_str(&text_of(&valid_preview)).expect("transfer preview json");
    assert_eq!(valid_preview["dry_run"].as_bool(), Some(true));
    assert_eq!(valid_preview["would_create_proposal"].as_bool(), Some(true));
    assert_eq!(
        valid_preview["snapshot_sha256"].as_str().map(str::len),
        Some(64)
    );
    let proposal_count_after: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM work_item_transfer_proposals")
            .fetch_one(&pool)
            .await
            .expect("count proposals after dry-run");
    assert_eq!(
        proposal_count_after, proposal_count_before,
        "dry-run must roll back without persisting a proposal"
    );

    let proposal = server
        .call_tool_cli(
            "work_item_transfer_propose",
            json!({
                "public_id": second,
                "new_parent_public_id": epic_b,
                "requested_by": "kanban-v2-smoke",
                "rationale": "move an independent card to the owning epic",
                "impact": "invalidates both epic schedules",
            }),
        )
        .await
        .expect("create immutable transfer proposal");
    let proposal: Value =
        serde_json::from_str(&text_of(&proposal)).expect("transfer proposal json");
    assert_eq!(proposal["proposal"]["status"].as_str(), Some("proposed"));
    let proposal_id = proposal["proposal"]["id"].as_i64().expect("proposal id");
    let parent_after_proposal: Option<String> = sqlx::query_scalar(
        "SELECT parent.public_id FROM work_items child
         LEFT JOIN work_items parent ON parent.id = child.parent_id
         WHERE child.public_id = $1",
    )
    .bind(&second)
    .fetch_one(&pool)
    .await
    .expect("read unchanged parent");
    assert_eq!(parent_after_proposal.as_deref(), Some(epic_a.as_str()));

    let spoofed_review = server
        .call_tool_cli(
            "work_item_transfer_review",
            json!({"proposal_id": proposal_id, "decision": "approve"}),
        )
        .await;
    assert!(
        spoofed_review.is_err(),
        "CLI/model arguments must never carry transfer approval authority"
    );
    let persisted_status: String =
        sqlx::query_scalar("SELECT status FROM work_item_transfer_proposals WHERE id = $1")
            .bind(proposal_id)
            .fetch_one(&pool)
            .await
            .expect("read proposal after refused CLI review");
    assert_eq!(persisted_status, "proposed");

    let immutable_mutation =
        sqlx::query("UPDATE work_item_transfer_proposals SET rationale = 'tampered' WHERE id = $1")
            .bind(proposal_id)
            .execute(&pool)
            .await;
    assert!(
        immutable_mutation.is_err(),
        "database trigger must seal proposal intent and snapshot fields"
    );

    let nonce = Uuid::new_v4();
    let approved = approve_transfer_proposal(
        &pool,
        proposal_id,
        TransferApproval {
            reviewed_by: "integration-test-user",
            client_fingerprint: "test-client:sha256:pid:start-ticks",
            session_id: Some("integration-test-session"),
            request_nonce: nonce,
            reason: Some("ownership boundary reviewed"),
        },
    )
    .await
    .expect("consume transfer proposal once");
    assert_eq!(approved.status, "approved");
    assert_eq!(
        approved.reviewed_by.as_deref(),
        Some("integration-test-user")
    );
    assert_eq!(
        approved.approval_client_fingerprint.as_deref(),
        Some("test-client:sha256:pid:start-ticks")
    );
    assert_eq!(
        approved.approval_session_id.as_deref(),
        Some("integration-test-session")
    );
    assert_eq!(approved.approval_request_nonce, Some(nonce));
    assert_eq!(
        approved.review_reason.as_deref(),
        Some("ownership boundary reviewed")
    );
    let parent_after_approval: Option<String> = sqlx::query_scalar(
        "SELECT parent.public_id FROM work_items child
         LEFT JOIN work_items parent ON parent.id = child.parent_id
         WHERE child.public_id = $1",
    )
    .bind(&second)
    .fetch_one(&pool)
    .await
    .expect("read transferred parent");
    assert_eq!(parent_after_approval.as_deref(), Some(epic_b.as_str()));
    let replay = approve_transfer_proposal(
        &pool,
        proposal_id,
        TransferApproval {
            reviewed_by: "integration-test-user",
            client_fingerprint: "test-client:sha256:pid:start-ticks",
            session_id: Some("integration-test-session"),
            request_nonce: Uuid::new_v4(),
            reason: None,
        },
    )
    .await;
    assert!(replay.is_err(), "terminal proposals must be single-use");
}
