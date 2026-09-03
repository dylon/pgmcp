//! End-to-end PostgreSQL/MCP coverage for Fibonacci planning and scheduling.

use crate::common::text_of;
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
                json!({"public_id": first, "new_parent_public_id": other_epic}),
            )
            .await
            .is_err(),
        "agents cannot widen scope by cross-epic reparenting"
    );
    assert!(
        server
            .call_tool_cli(
                "work_item_link",
                json!({
                    "from_public_id": first,
                    "to_public_id": other_leaf,
                    "relation_type": "depends_on",
                    "created_by": "kanban-smoke",
                }),
            )
            .await
            .is_err(),
        "ordering dependencies cannot bypass the epic scope boundary"
    );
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

    // The helper has no configured user token: review must fail closed. Other
    // tracker smoke coverage exercises successful user-token operations.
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
            .is_err()
    );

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
