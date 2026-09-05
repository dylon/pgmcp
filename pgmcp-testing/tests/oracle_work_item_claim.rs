//! Focused oracle coverage for `work_item_claim`.

use crate::common::text_of;
use pgmcp_testing::pool_tool_helpers::server_with_pool;
use pgmcp_testing::require_test_db;
use serde_json::{Value, json};
use uuid::Uuid;

async fn create_claimable_item(
    server: &pgmcp::mcp::server::McpServer,
    public_id: &str,
    title: &str,
) {
    server
        .call_tool_cli(
            "work_item_create",
            json!({ "kind": "task", "title": title, "public_id": public_id }),
        )
        .await
        .expect("create work item");
}

async fn claim_state(pool: &sqlx::PgPool, public_id: &str) -> (Option<String>, i32) {
    sqlx::query_as("SELECT claimed_by, claim_count FROM work_items WHERE public_id = $1")
        .bind(public_id)
        .fetch_one(pool)
        .await
        .expect("claim state")
}

async fn claim_ledger_count(pool: &sqlx::PgPool, public_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*)
           FROM work_item_claims c
           JOIN work_items w ON w.id = c.work_item_id
          WHERE w.public_id = $1",
    )
    .bind(public_id)
    .fetch_one(pool)
    .await
    .expect("claim ledger count")
}

#[tokio::test]
async fn work_item_claim_rejects_blank_agent_without_side_effects() {
    let db = require_test_db!();
    let pool = db.pool();
    let server = server_with_pool(pool.clone());
    let public_id = format!("claim-blank-{}", Uuid::new_v4().simple());
    create_claimable_item(&server, &public_id, "blank agent claim").await;

    assert!(
        server
            .call_tool_cli(
                "work_item_claim",
                json!({ "public_id": public_id, "agent_id": "   " }),
            )
            .await
            .is_err(),
        "blank explicit agent_id must fail closed"
    );

    let (owner, claim_count) = claim_state(pool, &public_id).await;
    assert_eq!(owner, None);
    assert_eq!(claim_count, 0);
    assert_eq!(claim_ledger_count(pool, &public_id).await, 0);
}

#[tokio::test]
async fn work_item_claim_trims_agent_before_claim_and_presence() {
    let db = require_test_db!();
    let pool = db.pool();
    let server = server_with_pool(pool.clone());
    let public_id = format!("claim-trim-{}", Uuid::new_v4().simple());
    create_claimable_item(&server, &public_id, "trimmed agent claim").await;

    let result = server
        .call_tool_cli(
            "work_item_claim",
            json!({ "public_id": public_id, "agent_id": "  agent-trim  " }),
        )
        .await
        .expect("claim with trimmed agent");
    let body: Value = serde_json::from_str(&text_of(&result)).expect("claim json");
    assert_eq!(body["claimed"].as_bool(), Some(true));
    assert_eq!(body["by"].as_str(), Some("agent-trim"));

    let (owner, claim_count) = claim_state(pool, &public_id).await;
    assert_eq!(owner.as_deref(), Some("agent-trim"));
    assert_eq!(claim_count, 1);

    let ledger_agent: String = sqlx::query_scalar(
        "SELECT c.agent_id
           FROM work_item_claims c
           JOIN work_items w ON w.id = c.work_item_id
          WHERE w.public_id = $1
          ORDER BY c.created_at DESC
          LIMIT 1",
    )
    .bind(&public_id)
    .fetch_one(pool)
    .await
    .expect("claim ledger agent");
    assert_eq!(ledger_agent, "agent-trim");

    let presence_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM agent_presence WHERE agent_id = $1)")
            .bind("agent-trim")
            .fetch_one(pool)
            .await
            .expect("agent presence");
    assert!(presence_exists);
}

#[tokio::test]
async fn work_item_claim_rejects_every_nonexecutable_status_without_side_effects() {
    let db = require_test_db!();
    let pool = db.pool();
    let server = server_with_pool(pool.clone());

    for status in [
        "triage",
        "blocked",
        "claimed_done",
        "verifying",
        "verified",
        "rejected",
        "deferred",
        "cancelled",
    ] {
        let public_id = format!("claim-unavailable-{status}-{}", Uuid::new_v4().simple());
        create_claimable_item(&server, &public_id, "unavailable status claim").await;
        sqlx::query("UPDATE work_items SET status = $2 WHERE public_id = $1")
            .bind(&public_id)
            .bind(status)
            .execute(pool)
            .await
            .expect("seed unavailable lifecycle state");

        let result = server
            .call_tool_cli(
                "work_item_claim",
                json!({
                    "public_id": public_id,
                    "agent_id": "unavailable-status-agent",
                }),
            )
            .await
            .expect("unavailable claim returns structured refusal");
        let body: Value = serde_json::from_str(&text_of(&result)).expect("claim response json");
        assert_eq!(
            body["claimed"].as_bool(),
            Some(false),
            "status {status} must not be executable"
        );
        let (owner, claim_count) = claim_state(pool, &public_id).await;
        assert_eq!(owner, None, "status {status} owner must remain empty");
        assert_eq!(claim_count, 0, "status {status} claim count must not move");
        assert_eq!(
            claim_ledger_count(pool, &public_id).await,
            0,
            "status {status} must not write the claim ledger"
        );
    }
}

#[tokio::test]
async fn work_item_claim_next_resumes_unclaimed_in_progress_work() {
    let db = require_test_db!();
    let pool = db.pool();
    let server = server_with_pool(pool.clone());
    let public_id = format!("claim-resume-{}", Uuid::new_v4().simple());
    create_claimable_item(&server, &public_id, "resumable in-progress work").await;
    sqlx::query("UPDATE work_items SET status = 'in_progress' WHERE public_id = $1")
        .bind(&public_id)
        .execute(pool)
        .await
        .expect("seed released in-progress state");

    let result = server
        .call_tool_cli("work_item_claim_next", json!({"agent_id": "resume-agent"}))
        .await
        .expect("claim-next resumes in-progress work");
    let body: Value = serde_json::from_str(&text_of(&result)).expect("claim-next response json");
    assert_eq!(body["claimed"].as_bool(), Some(true));
    assert_eq!(body["item"]["public_id"].as_str(), Some(public_id.as_str()));
    assert_eq!(body["item"]["status"].as_str(), Some("in_progress"));
}
