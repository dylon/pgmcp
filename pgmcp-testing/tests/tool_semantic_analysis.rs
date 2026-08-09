//! Real-Postgres dispatch coverage for the semantic-analysis fact plane.

use std::time::Duration;

use crate::common::{server_with_pool, text_of};
use pgmcp::analysis::model::{
    AnalysisFinding, AnalysisRequest, Coverage, SemanticEdge, SemanticSymbol, SnapshotBundle,
    SourceSpan,
};
use pgmcp_testing::fixtures::synthetic_corpus::SyntheticCorpus;
use pgmcp_testing::require_test_db;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn semantic_analysis_tools_dispatch_against_real_db() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let handles = SyntheticCorpus::seed_chunks_only(&pool).await;
    let server = server_with_pool(pool.clone());

    let refresh = server
        .call_tool_cli(
            "analysis_refresh",
            json!({
                "project": "proj-auth",
                "profiles": ["default"],
                "analyses": ["typed_interprocedural_scc"],
                "execution_mode": "safe"
            }),
        )
        .await
        .expect("analysis_refresh must enqueue against a migrated database");
    let refresh: serde_json::Value =
        serde_json::from_str(&text_of(&refresh)).expect("refresh response JSON");
    let run_id = refresh["run_id"]
        .as_str()
        .expect("refresh response includes run_id");

    let status = server
        .call_tool_cli("analysis_status", json!({"run_id": run_id}))
        .await
        .expect("analysis_status must query the durable run");
    let status: serde_json::Value =
        serde_json::from_str(&text_of(&status)).expect("status response JSON");
    assert_eq!(status["runs"].as_array().map(Vec::len), Some(1));

    let recent = server
        .call_tool_cli("analysis_status", json!({}))
        .await
        .expect("parameter-free analysis_status must query shared recent runs");
    let recent: serde_json::Value =
        serde_json::from_str(&text_of(&recent)).expect("recent status response JSON");
    assert!(recent["runs"].as_array().is_some_and(|runs| {
        runs.iter()
            .any(|run| run["run_id"].as_str() == Some(run_id))
    }));

    let mismatch = server
        .call_tool_cli(
            "analysis_status",
            json!({"project": "proj-database", "run_id": run_id}),
        )
        .await;
    assert!(mismatch.is_err(), "run/project mismatch must be rejected");

    let cancel = server
        .call_tool_cli("analysis_cancel", json!({"run_id": run_id}))
        .await
        .expect("analysis_cancel must be idempotent across queued/terminal races");
    let cancel: serde_json::Value =
        serde_json::from_str(&text_of(&cancel)).expect("cancel response JSON");
    assert_eq!(cancel["run_id"].as_str(), Some(run_id));

    // Give the spawned safe-mode worker time to observe the cancellation before
    // the per-test database is torn down.
    tokio::time::sleep(Duration::from_millis(100)).await;

    seed_harness_snapshot(&pool, handles.auth_project_id).await;
    let snapshot_query = server
        .call_tool_cli(
            "analyze_code",
            json!({
                "project": "proj-auth",
                "analyses": ["typed_interprocedural_scc"]
            }),
        )
        .await
        .expect("snapshot-only analyze_code must remain synchronous");
    let snapshot_query: serde_json::Value =
        serde_json::from_str(&text_of(&snapshot_query)).expect("snapshot query response JSON");
    assert_eq!(
        snapshot_query["coverage"]["classic_analysis_skipped"].as_bool(),
        Some(true)
    );

    let classic = server
        .call_tool_cli(
            "analyze_code",
            json!({"project": "proj-auth", "analyses": ["scc"]}),
        )
        .await
        .expect("project-wide classic analysis must enqueue");
    let classic: serde_json::Value =
        serde_json::from_str(&text_of(&classic)).expect("classic queue response JSON");
    assert_eq!(classic["status"].as_str(), Some("queued"));
    let classic_run = classic["run_id"].as_str().expect("classic run id");
    let run_kind: String =
        sqlx::query_scalar("SELECT run_kind FROM analysis_runs WHERE id=$1::uuid")
            .bind(classic_run)
            .fetch_one(&pool)
            .await
            .expect("durable classic run");
    assert_eq!(run_kind, "classic_code_analysis");
    server
        .call_tool_cli("analysis_cancel", json!({"run_id": classic_run}))
        .await
        .expect("queued classic run can be cancelled by run id alone");

    let harness = server
        .call_tool_cli(
            "behavioral_equivalence_harness",
            json!({
                "project": "proj-auth",
                "oracle": "fixture::recursive_oracle",
                "replacement": "fixture::iterative_replacement",
                "shallow_depth": 4
            }),
        )
        .await
        .expect("behavioral_equivalence_harness must read an active snapshot");
    let harness: serde_json::Value =
        serde_json::from_str(&text_of(&harness)).expect("harness response JSON");
    assert_eq!(harness["language"].as_str(), Some("rust"));
    assert_eq!(harness["writes_source"].as_bool(), Some(false));
    assert_eq!(harness["scaffold_complete"].as_bool(), Some(true));
    let scaffold = harness["scaffold"].as_str().expect("generated scaffold");
    assert!(scaffold.contains("shallow_exhaustive_equivalence"));
    assert!(scaffold.contains("randomized_differential_equivalence"));
    assert!(scaffold.contains("replacement_survives_deep_small_stack"));
    assert!(!scaffold.contains("generate_exhaustive_inputs"));
    assert!(!scaffold.contains("arbitrary_input"));

    seed_campaign_fixture(&pool, handles.auth_project_id, &handles.auth_chunk_ids).await;
    let audit = server
        .call_tool_cli(
            "campaign_audit",
            json!({"project": "proj-auth", "campaign": "4131"}),
        )
        .await
        .expect("campaign_audit must run against an empty campaign");
    let audit: serde_json::Value =
        serde_json::from_str(&text_of(&audit)).expect("campaign response JSON");
    assert_eq!(audit["campaign"].as_str(), Some("4131"));
    assert!(audit["mapping"]["work_items"].as_array().unwrap().len() >= 2);
    assert_eq!(
        audit["findings"]["unreachable_tasks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        !audit["findings"]["completed_but_contradicted"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !audit["findings"]["obsolete_tests_for_retired_models"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !audit["findings"]["documentation_naming_deleted_apis"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !audit["mapping"]["reports"]["progress"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !audit["mapping"]["reports"]["verification"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !audit["mapping"]["reports"]["experiments"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !audit["mapping"]["semantic_findings"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(!audit["mapping"]["commits"].as_array().unwrap().is_empty());
}

async fn seed_campaign_fixture(pool: &sqlx::PgPool, project_id: i32, chunks: &[i64]) {
    let document_file: i64 = sqlx::query_scalar("SELECT file_id FROM file_chunks WHERE id=$1")
        .bind(chunks[0])
        .fetch_one(pool)
        .await
        .expect("document fixture file");
    let test_file: i64 = sqlx::query_scalar(
        "SELECT DISTINCT file_id FROM file_chunks WHERE id=ANY($1::bigint[]) AND file_id<>$2 LIMIT 1",
    )
    .bind(chunks)
    .bind(document_file)
    .fetch_one(pool)
    .await
    .expect("test fixture file query");
    let test_chunk: i64 =
        sqlx::query_scalar("SELECT id FROM file_chunks WHERE file_id=$1 ORDER BY id LIMIT 1")
            .bind(test_file)
            .fetch_one(pool)
            .await
            .expect("test fixture chunk");
    sqlx::query("UPDATE indexed_files SET relative_path='docs/campaign-4131.md' WHERE id=$1")
        .bind(document_file)
        .execute(pool)
        .await
        .expect("mark campaign document");
    sqlx::query("UPDATE indexed_files SET relative_path='tests/legacy_action_test.rs' WHERE id=$1")
        .bind(test_file)
        .execute(pool)
        .await
        .expect("mark campaign test");
    sqlx::query(
        "UPDATE file_chunks SET content='LegacyAction was removed and retired.' WHERE id=$1",
    )
    .bind(chunks[0])
    .execute(pool)
    .await
    .expect("seed retirement declaration");
    sqlx::query("UPDATE file_chunks SET content='Epic 4131 TODO pending: the guide still names LegacyAction.' WHERE id=$1")
        .bind(chunks[1])
        .execute(pool)
        .await
        .expect("seed stale living documentation");
    sqlx::query("UPDATE file_chunks SET content='4131 test constructs LegacyAction from the retired model.' WHERE id=$1")
        .bind(test_chunk)
        .execute(pool)
        .await
        .expect("seed obsolete test");

    let root: i64 = sqlx::query_scalar(
        "INSERT INTO work_items (public_id,project_id,kind,status,title,body) \
         VALUES ('4131',$1,'epic','verified','Stack-safety campaign','complete') RETURNING id",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
    .expect("seed campaign root");
    sqlx::query("UPDATE work_items SET root_id=id WHERE id=$1")
        .bind(root)
        .execute(pool)
        .await
        .expect("set campaign root");
    let child: i64 = sqlx::query_scalar(
        "INSERT INTO work_items (public_id,parent_id,root_id,project_id,kind,status,title) \
         VALUES ('4131-1',$1,$1,$2,'task','ready','Replace recursive action traversal') RETURNING id",
    )
    .bind(root)
    .bind(project_id)
    .fetch_one(pool)
    .await
    .expect("seed campaign child");
    sqlx::query(
        "INSERT INTO work_items (public_id,project_id,kind,status,title,body) \
         VALUES ('UNLINKED-4131',$1,'task','pending','Unreachable 4131 follow-up','mentions campaign 4131 but has no relation')",
    )
    .bind(project_id)
    .execute(pool)
    .await
    .expect("seed unreachable campaign mention");
    sqlx::query(
        "INSERT INTO item_relations (from_item_id,to_item_id,relation_type,created_by) \
         VALUES ($1,$2,'derived_from','integration-test')",
    )
    .bind(child)
    .bind(root)
    .execute(pool)
    .await
    .expect("seed campaign relation");
    let commit_id: i64 = sqlx::query_scalar(
        "INSERT INTO git_commits (project_id,commit_hash,author,author_date,subject,body) \
         VALUES ($1,'4131abcdef','integration',now(),'Implement campaign 4131 traversal','complete') RETURNING id",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
    .expect("seed campaign commit");
    sqlx::query(
        "INSERT INTO work_item_git_links \
         (item_id,project_id,link_type,ref_value,commit_id,detected_by,created_by) \
         VALUES ($1,$2,'commit','4131abcdef',$3,'auto_scan','integration-test')",
    )
    .bind(child)
    .bind(project_id)
    .bind(commit_id)
    .execute(pool)
    .await
    .expect("seed campaign commit link");
    sqlx::query(
        "INSERT INTO work_item_progress (item_id,note,percent,provenance) \
         VALUES ($1,'recursive oracle paired with iterative replacement',50,'agent_write')",
    )
    .bind(child)
    .execute(pool)
    .await
    .expect("seed campaign progress");
    sqlx::query(
        "INSERT INTO work_item_code_anchor (item_id,file_id,anchor_type) VALUES ($1,$2,'file')",
    )
    .bind(child)
    .bind(document_file)
    .execute(pool)
    .await
    .expect("seed campaign code anchor");
    let criterion: i64 = sqlx::query_scalar(
        "INSERT INTO acceptance_criteria (item_id,criterion_kind,description) \
         VALUES ($1,'test','deep small-stack test passes') RETURNING id",
    )
    .bind(child)
    .fetch_one(pool)
    .await
    .expect("seed acceptance criterion");
    sqlx::query(
        "INSERT INTO verification_evidence (criterion_id,item_id,verdict,source,detail_json) \
         VALUES ($1,$2,'pass','ci','{\"depth\":4096}'::jsonb)",
    )
    .bind(criterion)
    .bind(child)
    .execute(pool)
    .await
    .expect("seed verification evidence");
    pgmcp::db::queries::insert_experiment(
        pool,
        &format!("campaign-4131-{}", Uuid::now_v7()),
        "Campaign 4131 RSS slope",
        "Does the iterative replacement flatten RSS growth?",
        Some("campaign 4131"),
        "optimization",
        Some(project_id),
        "{}",
        None,
        Some("4131"),
        "none",
        None,
    )
    .await
    .expect("seed campaign experiment");
    sqlx::query("UPDATE semantic_symbols SET file_id=$1 WHERE qualified_name LIKE 'fixture::%' AND snapshot_id IN (SELECT id FROM semantic_snapshots WHERE project_id=$2)")
        .bind(document_file)
        .bind(project_id)
        .execute(pool)
        .await
        .expect("anchor semantic fixture findings to campaign file");
}

async fn seed_harness_snapshot(pool: &sqlx::PgPool, project_id: i32) {
    let run_id = Uuid::now_v7();
    let snapshot_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO analysis_runs
         (id,project_id,task_id,execution_mode,status,started_at,completed_at)
         VALUES ($1,$2,$3,'safe','completed',now(),now())",
    )
    .bind(run_id)
    .bind(project_id)
    .bind(format!("semantic-harness-{run_id}"))
    .execute(pool)
    .await
    .expect("seed analysis run");
    sqlx::query(
        "INSERT INTO semantic_snapshots
         (id,run_id,project_id,language,profile_name,source_fingerprint,
          analyzer_signature,execution_mode,status,activated_at)
         VALUES ($1,$2,$3,'rust','harness-smoke','fixture','fixture','safe','active',now())",
    )
    .bind(snapshot_id)
    .bind(run_id)
    .bind(project_id)
    .execute(pool)
    .await
    .expect("seed active semantic snapshot");
    for (symbol_id, name, qualified_name) in [
        (
            "fixture-oracle",
            "recursive_oracle",
            "fixture::recursive_oracle",
        ),
        (
            "fixture-replacement",
            "iterative_replacement",
            "fixture::iterative_replacement",
        ),
    ] {
        sqlx::query(
            "INSERT INTO semantic_symbols
             (snapshot_id,symbol_id,language,name,qualified_name,kind,relative_path,signature,evidence)
             VALUES ($1,$2,'rust',$3,$4,'function','src/fixture.rs',
                     'fn value(input: u32) -> u32',
                     '{\"parameters\":[{\"pattern\":\"input\",\"type\":\"u32\",\"receiver\":false}],\"return_type\":\"u32\",\"async\":false,\"unsafe\":false}'::jsonb)",
        )
        .bind(snapshot_id)
        .bind(symbol_id)
        .bind(name)
        .bind(qualified_name)
        .execute(pool)
        .await
        .expect("seed semantic symbol");
    }
    sqlx::query(
        "INSERT INTO analysis_findings
         (id,snapshot_id,fingerprint,analysis_kind,symbol_id,severity,confidence,title,rationale,witness_path,details)
         VALUES ($1,$2,'fixture-campaign-finding','consensus_impact','fixture-oracle','info',1.0,
                 'Fixture campaign finding','integration campaign mapping','[]'::jsonb,
                 '{\"impact_surface\":\"state_hashing\"}'::jsonb)",
    )
    .bind(Uuid::now_v7())
    .bind(snapshot_id)
    .execute(pool)
    .await
    .expect("seed semantic campaign finding");
}

#[tokio::test]
async fn semantic_snapshots_publish_atomically_and_retire_stale_artifacts() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let handles = SyntheticCorpus::seed_chunks_only(&pool).await;
    let project_id = handles.auth_project_id;
    let request = AnalysisRequest {
        project: "proj-auth".to_string(),
        profiles: vec!["default".to_string(), "all-features".to_string()],
        analyses: vec!["typed_interprocedural_scc".to_string()],
        execution_mode: "safe".to_string(),
    };

    let first_task_id = format!("atomic-first-{}", Uuid::now_v7());
    let first_run = pgmcp::analysis::store::create_run(&pool, project_id, &first_task_id, &request)
        .await
        .expect("create first run");
    assert!(
        pgmcp::analysis::store::start_run(&pool, first_run)
            .await
            .expect("start first run")
    );
    let default_snapshot = pgmcp::analysis::store::persist_snapshot(
        &pool,
        first_run,
        project_id,
        &snapshot_bundle("default", "old_recursive", true),
    )
    .await
    .expect("persist default building snapshot");
    let feature_snapshot = pgmcp::analysis::store::persist_snapshot(
        &pool,
        first_run,
        project_id,
        &snapshot_bundle("all-features", "feature_recursive", true),
    )
    .await
    .expect("persist feature building snapshot");
    let active_before: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM semantic_snapshots WHERE run_id=$1 AND status='active'",
    )
    .bind(first_run)
    .fetch_one(&pool)
    .await
    .expect("count pre-publication snapshots");
    let visible_links_before: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM analysis_artifact_links WHERE snapshot_id IN ($1,$2) AND active",
    )
    .bind(default_snapshot)
    .bind(feature_snapshot)
    .fetch_one(&pool)
    .await
    .expect("count pre-publication links");
    assert_eq!(active_before, 0);
    assert_eq!(visible_links_before, 0);

    pgmcp::analysis::store::activate_run_snapshots(&pool, first_run, project_id, 2)
        .await
        .expect("publish complete generation");
    let durable = pgmcp::analysis::store::durable_task(&pool, &first_task_id)
        .await
        .expect("load atomically completed task")
        .expect("durable task exists");
    assert_eq!(durable.status, "completed");
    let expected_first_run = first_run.to_string();
    assert_eq!(
        durable
            .result
            .as_ref()
            .and_then(|value| value["run_id"].as_str()),
        Some(expected_first_run.as_str())
    );
    assert_eq!(
        durable
            .result
            .as_ref()
            .and_then(|value| value["snapshot_ids"].as_array())
            .map(Vec::len),
        Some(2)
    );
    let status = pgmcp::analysis::store::run_status_by_id(&pool, first_run)
        .await
        .expect("load completed run status");
    assert_eq!(status["runs"][0]["result"]["run_id"], first_run.to_string());
    assert!(
        status["runs"][0]["snapshots"]
            .as_array()
            .is_some_and(|snapshots| snapshots
                .iter()
                .all(|snapshot| snapshot["availability"] == "complete"))
    );
    assert!(
        pgmcp::analysis::store::list_durable_tasks(&pool)
            .await
            .expect("list durable tasks after publication")
            .iter()
            .any(|task| task.task_id == first_task_id)
    );
    let active_profiles: Vec<String> = sqlx::query_scalar(
        "SELECT profile_name FROM semantic_snapshots WHERE run_id=$1 AND status='active' ORDER BY profile_name",
    )
    .bind(first_run)
    .fetch_all(&pool)
    .await
    .expect("load active profiles");
    assert_eq!(active_profiles, vec!["all-features", "default"]);

    let cancelled_run = pgmcp::analysis::store::create_run(
        &pool,
        project_id,
        &format!("atomic-cancelled-{}", Uuid::now_v7()),
        &request,
    )
    .await
    .expect("create cancelled run");
    assert!(
        pgmcp::analysis::store::start_run(&pool, cancelled_run)
            .await
            .expect("start cancelled run")
    );
    let cancelled_snapshot = pgmcp::analysis::store::persist_snapshot(
        &pool,
        cancelled_run,
        project_id,
        &snapshot_bundle("default", "never_visible", true),
    )
    .await
    .expect("persist cancelled building snapshot");
    assert!(
        pgmcp::analysis::store::cancel_run(&pool, cancelled_run)
            .await
            .expect("cancel run")
    );
    let cancelled_status: String =
        sqlx::query_scalar("SELECT status FROM semantic_snapshots WHERE id=$1")
            .bind(cancelled_snapshot)
            .fetch_one(&pool)
            .await
            .expect("cancelled snapshot status");
    assert_eq!(cancelled_status, "failed");
    let still_active: Uuid = sqlx::query_scalar(
        "SELECT id FROM semantic_snapshots WHERE project_id=$1 AND language='rust' AND profile_name='default' AND status='active'",
    )
    .bind(project_id)
    .fetch_one(&pool)
    .await
    .expect("old generation remains active");
    assert_eq!(still_active, default_snapshot);

    let replacement_run = pgmcp::analysis::store::create_run(
        &pool,
        project_id,
        &format!("atomic-replacement-{}", Uuid::now_v7()),
        &AnalysisRequest {
            profiles: vec!["default".to_string()],
            ..request.clone()
        },
    )
    .await
    .expect("create replacement run");
    assert!(
        pgmcp::analysis::store::start_run(&pool, replacement_run)
            .await
            .expect("start replacement run")
    );
    let replacement_snapshot = pgmcp::analysis::store::persist_snapshot(
        &pool,
        replacement_run,
        project_id,
        &snapshot_bundle("default", "new_non_recursive", false),
    )
    .await
    .expect("persist replacement snapshot");
    pgmcp::analysis::store::activate_run_snapshots(&pool, replacement_run, project_id, 2)
        .await
        .expect("activate replacement");
    let states: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id,status FROM semantic_snapshots WHERE id IN ($1,$2) ORDER BY id")
            .bind(default_snapshot)
            .bind(replacement_snapshot)
            .fetch_all(&pool)
            .await
            .expect("load replacement states");
    assert!(states.contains(&(default_snapshot, "superseded".to_string())));
    assert!(states.contains(&(replacement_snapshot, "active".to_string())));
    let old_links_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM analysis_artifact_links WHERE snapshot_id=$1 AND active)",
    )
    .bind(default_snapshot)
    .fetch_one(&pool)
    .await
    .expect("old artifact visibility");
    let replacement_links_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM analysis_artifact_links WHERE snapshot_id=$1 AND active)",
    )
    .bind(replacement_snapshot)
    .fetch_one(&pool)
    .await
    .expect("replacement artifact visibility");
    assert!(!old_links_active);
    assert!(replacement_links_active);

    let latest = pgmcp::analysis::store::latest_findings(
        &pool,
        project_id,
        &["typed_interprocedural_scc".to_string()],
        Some("default"),
        20,
        None,
    )
    .await
    .expect("query latest generation");
    assert_eq!(latest["finding_total"], 1);
    assert_eq!(
        latest["findings"][0]["fully_qualified_name"],
        "fixture::new_non_recursive"
    );
    assert_eq!(latest["findings"][0]["stale_edge_status"], false);
    assert_eq!(latest["unresolved_edges"].as_array().map(Vec::len), Some(0));

    sqlx::query("UPDATE projects SET last_scanned_at=now() WHERE id=$1")
        .bind(project_id)
        .execute(&pool)
        .await
        .expect("advance project index generation");
    let stale =
        pgmcp::analysis::store::latest_findings(&pool, project_id, &[], Some("default"), 20, None)
            .await
            .expect("query stale generation");
    assert_eq!(stale["finding_total"], 0);
    assert_eq!(stale["refresh_required"], true);
    assert_eq!(stale["stale_profiles"].as_array().map(Vec::len), Some(1));

    // A successful run with no incoming snapshots is an empty generation,
    // not an error. It retires requested Rust profiles and vanished generic
    // languages while leaving unrequested Rust profiles intact.
    let generic_run = Uuid::now_v7();
    let generic_snapshot = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO analysis_runs
         (id,project_id,task_id,execution_mode,status,started_at,completed_at)
         VALUES ($1,$2,$3,'safe','completed',now(),now())",
    )
    .bind(generic_run)
    .bind(project_id)
    .bind(format!("atomic-generic-{}", Uuid::now_v7()))
    .execute(&pool)
    .await
    .expect("seed prior generic run");
    sqlx::query(
        "INSERT INTO semantic_snapshots
         (id,run_id,project_id,language,profile_name,source_fingerprint,
          analyzer_signature,execution_mode,status,activated_at)
         VALUES ($1,$2,$3,'python','indexed','old-python','fixture','safe','active',now())",
    )
    .bind(generic_snapshot)
    .bind(generic_run)
    .bind(project_id)
    .execute(&pool)
    .await
    .expect("seed prior generic snapshot");
    let empty_filtered_run = pgmcp::analysis::store::create_run(
        &pool,
        project_id,
        &format!("atomic-empty-filtered-{}", Uuid::now_v7()),
        &AnalysisRequest {
            profiles: vec!["default".to_string()],
            ..request.clone()
        },
    )
    .await
    .expect("create empty filtered run");
    assert!(
        pgmcp::analysis::store::start_run(&pool, empty_filtered_run)
            .await
            .expect("start empty filtered run")
    );
    pgmcp::analysis::store::activate_run_snapshots(&pool, empty_filtered_run, project_id, 2)
        .await
        .expect("publish empty filtered generation");
    let active_after_filtered: Vec<(String, String)> = sqlx::query_as(
        "SELECT language,profile_name FROM semantic_snapshots
         WHERE project_id=$1 AND status='active' ORDER BY language,profile_name",
    )
    .bind(project_id)
    .fetch_all(&pool)
    .await
    .expect("load profiles after empty filtered generation");
    assert_eq!(
        active_after_filtered,
        vec![("rust".to_string(), "all-features".to_string())]
    );
    let generic_status: String =
        sqlx::query_scalar("SELECT status FROM semantic_snapshots WHERE id=$1")
            .bind(generic_snapshot)
            .fetch_one(&pool)
            .await
            .expect("generic retirement status");
    assert_eq!(generic_status, "superseded");

    let empty_complete_run = pgmcp::analysis::store::create_run(
        &pool,
        project_id,
        &format!("atomic-empty-complete-{}", Uuid::now_v7()),
        &AnalysisRequest {
            profiles: Vec::new(),
            ..request
        },
    )
    .await
    .expect("create complete empty run");
    assert!(
        pgmcp::analysis::store::start_run(&pool, empty_complete_run)
            .await
            .expect("start complete empty run")
    );
    pgmcp::analysis::store::activate_run_snapshots(&pool, empty_complete_run, project_id, 2)
        .await
        .expect("publish complete empty generation");
    let active_total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM semantic_snapshots WHERE project_id=$1 AND status='active'",
    )
    .bind(project_id)
    .fetch_one(&pool)
    .await
    .expect("count active snapshots after full empty generation");
    assert_eq!(active_total, 0);

    let interrupted_run = pgmcp::analysis::store::create_run(
        &pool,
        project_id,
        &format!("atomic-interrupted-{}", Uuid::now_v7()),
        &AnalysisRequest {
            project: "proj-auth".to_string(),
            profiles: vec!["default".to_string()],
            analyses: Vec::new(),
            execution_mode: "safe".to_string(),
        },
    )
    .await
    .expect("create interrupted run");
    assert!(
        pgmcp::analysis::store::start_run(&pool, interrupted_run)
            .await
            .expect("start interrupted run")
    );
    let interrupted_snapshot = pgmcp::analysis::store::persist_snapshot(
        &pool,
        interrupted_run,
        project_id,
        &snapshot_bundle("default", "interrupted", true),
    )
    .await
    .expect("persist interrupted snapshot");
    assert_eq!(
        pgmcp::analysis::store::requeue_interrupted_runs(&pool)
            .await
            .expect("requeue interrupted runs"),
        1
    );
    let interrupted_state: String =
        sqlx::query_scalar("SELECT status FROM analysis_runs WHERE id=$1")
            .bind(interrupted_run)
            .fetch_one(&pool)
            .await
            .expect("load recovered analysis state");
    assert_eq!(interrupted_state, "queued");
    let partial_snapshot_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM semantic_snapshots WHERE id=$1)")
            .bind(interrupted_snapshot)
            .fetch_one(&pool)
            .await
            .expect("check interrupted partial snapshot cleanup");
    assert!(!partial_snapshot_exists);
    let pending = pgmcp::analysis::store::pending_runs(&pool)
        .await
        .expect("read durable queue");
    assert!(pending.iter().any(|run| run.id == interrupted_run));
    assert!(
        pgmcp::analysis::store::start_run(&pool, interrupted_run)
            .await
            .expect("claim recovered run")
    );
    assert!(
        !pgmcp::analysis::store::start_run(&pool, interrupted_run)
            .await
            .expect("duplicate claim is rejected")
    );
}

#[tokio::test]
async fn equivalent_active_semantic_runs_are_coalesced_atomically() {
    let db = require_test_db!();
    let pool = db.pool().clone();
    let handles = SyntheticCorpus::seed_chunks_only(&pool).await;
    let nonce = Uuid::now_v7().to_string();
    let request = AnalysisRequest {
        project: "proj-auth".to_string(),
        profiles: vec![format!("coalesce-{nonce}")],
        analyses: vec!["typed_interprocedural_scc".to_string()],
        execution_mode: "safe".to_string(),
    };
    let first = pgmcp::analysis::store::create_or_reuse_run(
        &pool,
        handles.auth_project_id,
        &format!("first-{nonce}"),
        &request,
    )
    .await
    .expect("enqueue first run");
    let second = pgmcp::analysis::store::create_or_reuse_run(
        &pool,
        handles.auth_project_id,
        &format!("second-{nonce}"),
        &request,
    )
    .await
    .expect("coalesce second run");
    assert!(first.created);
    assert!(!second.created);
    assert_eq!(first.id, second.id);
    assert_eq!(first.task_id, second.task_id);
    sqlx::query("DELETE FROM analysis_runs WHERE id=$1")
        .bind(first.id)
        .execute(&pool)
        .await
        .expect("clean coalescing fixture");
}

fn snapshot_bundle(profile: &str, name: &str, include_edge: bool) -> SnapshotBundle {
    let symbol_id = format!("fixture-{profile}-{name}");
    let span = SourceSpan {
        file: "src/fixture.rs".to_string(),
        start_line: 1,
        start_column: 0,
        end_line: 3,
        end_column: 1,
    };
    SnapshotBundle {
        language: "rust".to_string(),
        profile_name: profile.to_string(),
        source_fingerprint: format!("fingerprint-{profile}-{name}"),
        analyzer_signature: "integration-fixture".to_string(),
        execution_mode: "safe".to_string(),
        capabilities: vec!["typed_interprocedural_scc".to_string()],
        coverage: Coverage {
            indexed_files: 1,
            parsed_files: 1,
            symbols: 1,
            resolved_edges: usize::from(include_edge),
            compiler_sidecar: "fixture".to_string(),
            ..Coverage::default()
        },
        symbols: vec![SemanticSymbol {
            symbol_id: symbol_id.clone(),
            parser_symbol_id: None,
            file_id: None,
            language: "rust".to_string(),
            name: name.to_string(),
            qualified_name: format!("fixture::{name}"),
            kind: "function".to_string(),
            relative_path: Some("src/fixture.rs".to_string()),
            definition_span: Some(span.clone()),
            cfg_context: json!({"profile":profile}),
            generated_origin: None,
            signature: Some(format!("fn {name}()")),
            evidence: json!({"engine":"integration-fixture"}),
        }],
        edges: include_edge
            .then(|| SemanticEdge {
                fingerprint: format!("edge-{profile}-{name}"),
                source_symbol_id: symbol_id.clone(),
                target_symbol_id: Some(symbol_id.clone()),
                target_display: Some(name.to_string()),
                edge_kind: "call".to_string(),
                call_site_span: Some(span.clone()),
                dispatch_kind: Some("direct".to_string()),
                resolution_status: "lexically_unique".to_string(),
                confidence: 0.9,
                cfg_context: json!({"profile":profile}),
                generated_origin: None,
                evidence: json!({"stale_edge":false}),
            })
            .into_iter()
            .collect(),
        findings: vec![AnalysisFinding {
            id: Uuid::now_v7(),
            fingerprint: format!("finding-{profile}-{name}"),
            analysis_kind: "typed_interprocedural_scc".to_string(),
            symbol_id: Some(symbol_id),
            severity: "high".to_string(),
            confidence: 0.9,
            title: format!("fixture finding {name}"),
            rationale: "integration lifecycle evidence".to_string(),
            witness_path: vec![json!({"call_site":span})],
            repair_location: Some(span),
            details: json!({"stale_edge_status":false}),
        }],
    }
}
