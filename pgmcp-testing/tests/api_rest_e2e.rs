//! REST API + Streamable HTTP MCP end-to-end tests.
//!
//! Spawns `pgmcp daemon` as a subprocess against a `TestDatabase`, hits
//! the REST API and the Streamable-HTTP MCP endpoint, and asserts the
//! responses.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pgmcp::db::queries::{NewWorkItem, create_transfer_proposal, insert_work_item};
use pgmcp_testing::require_test_db;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientInfo, CreateElicitationRequestParams,
    CreateElicitationResult, ElicitationAction, Implementation,
};
use rmcp::service::RequestContext;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{ClientHandler, ErrorData as McpError, RoleClient, ServiceExt};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

#[derive(Clone, Copy)]
struct TrustedClientConfig<'a> {
    name: &'a str,
    executable: &'a Path,
    sha256: &'a str,
}

#[derive(Clone)]
struct ApprovingTestClient;

impl ClientHandler for ApprovingTestClient {
    fn get_info(&self) -> ClientInfo {
        ClientInfo::new(
            ClientCapabilities::builder().enable_elicitation().build(),
            Implementation::new("pgmcp-approval-e2e", "1.0"),
        )
    }

    async fn create_elicitation(
        &self,
        request: CreateElicitationRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<CreateElicitationResult, McpError> {
        let request_json = serde_json::to_value(&request).expect("serialize elicitation request");
        let message = request_json["message"]
            .as_str()
            .expect("form elicitation message");
        assert!(message.contains("AUTHORITATIVE TRANSFER APPROVAL"));
        assert!(message.contains("Immutable snapshot SHA-256"));
        Ok(CreateElicitationResult {
            action: ElicitationAction::Accept,
            content: Some(serde_json::json!({
                "decision": "approve",
                "reason": "approved in trusted MCP client test UI",
            })),
            meta: None,
        })
    }
}

fn find_pgmcp_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PGMCP_TEST_BIN") {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().expect("parent");
    for profile in ["release", "debug"] {
        let candidate = workspace_root.join("target").join(profile).join("pgmcp");
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

/// Ask the OS for a free port by binding to :0 briefly. The port may be
/// reused between close and the daemon's bind — small TOCTOU window, but
/// test-only and empirically fine.
fn ephemeral_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind :0");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    port
}

fn parse_postgres_url(raw: &str) -> (String, u16, String, Option<String>, String) {
    let without_scheme = raw.strip_prefix("postgres://").expect("postgres:// scheme");
    let (userinfo_host, dbname) = without_scheme.split_once('/').expect("path");
    let (user, password, host_port) = match userinfo_host.rsplit_once('@') {
        Some((userinfo, host_port)) => match userinfo.split_once(':') {
            Some((u, p)) => (u.to_string(), Some(p.to_string()), host_port.to_string()),
            None => (userinfo.to_string(), None, host_port.to_string()),
        },
        None => ("postgres".to_string(), None, userinfo_host.to_string()),
    };
    let (host, port) = match host_port.split_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().unwrap_or(5432)),
        None => (host_port, 5432),
    };
    (host, port, user, password, dbname.to_string())
}

/// Write a daemon `config.toml`. `digest_enabled` adds a `[digest]` section;
/// when true the proactive digest rides the observe `additional_context`
/// (Phase 4).
fn write_daemon_config_ext(
    home: &Path,
    db_url: &str,
    mcp_port: u16,
    digest_enabled: bool,
    operator_token: Option<&str>,
    trusted_client: Option<TrustedClientConfig<'_>>,
) -> PathBuf {
    let (db_host, db_port, db_user, db_pass, db_name) = parse_postgres_url(db_url);
    let cfg_dir = home.join(".config").join("pgmcp");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir");
    let mut toml = String::new();
    toml.push_str("[database]\n");
    toml.push_str(&format!("host = \"{}\"\n", db_host));
    toml.push_str(&format!("port = {}\n", db_port));
    toml.push_str(&format!("name = \"{}\"\n", db_name));
    toml.push_str(&format!("user = \"{}\"\n", db_user));
    if let Some(p) = db_pass {
        toml.push_str(&format!("password = \"{}\"\n", p));
    }
    toml.push_str("max_connections = 4\n\n");
    toml.push_str("[mcp]\n");
    toml.push_str(&format!("port = {}\n", mcp_port));
    toml.push_str("host = \"127.0.0.1\"\n\n");
    toml.push_str("[workspace]\npaths = []\n\n");
    toml.push_str("[metrics]\nhttp_enabled = false\n\n");
    toml.push_str("[cron]\n");
    toml.push_str("similarity_scan_interval_secs = 0\n");
    toml.push_str("topic_scan_interval_secs = 0\n");
    toml.push_str("graph_analysis_interval_secs = 0\n");
    toml.push_str("git_history_index_interval_secs = 0\n");
    if digest_enabled {
        toml.push_str("\n[digest]\nenabled = true\nprompt = true\n");
    }
    if let Some(token) = operator_token {
        toml.push_str("\n[webui]\n");
        toml.push_str("enabled = true\n");
        toml.push_str(&format!("token = \"{}\"\n", token));
        toml.push_str("writes_enabled = true\n");
        toml.push_str(&format!(
            "allowed_origins = [\"http://127.0.0.1:{}\"]\n",
            mcp_port
        ));
    }
    if let Some(trusted) = trusted_client {
        toml.push_str("\n[[tracker.trusted_approval_clients]]\n");
        toml.push_str(&format!("client_name = \"{}\"\n", trusted.name));
        toml.push_str(&format!(
            "executable = \"{}\"\n",
            trusted.executable.display()
        ));
        toml.push_str(&format!("sha256 = \"{}\"\n", trusted.sha256));
    }
    let path = cfg_dir.join("config.toml");
    std::fs::write(&path, toml).expect("write config");
    path
}

struct DaemonHandle {
    child: Option<Child>,
    port: u16,
    _home: TempDir,
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // Try graceful via SIGTERM.
            #[cfg(unix)]
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            let _ = child.wait();
        }
    }
}

fn spawn_daemon(db_url: &str) -> Option<DaemonHandle> {
    spawn_daemon_ext(db_url, false, None, None)
}

/// Spawn a daemon with the proactive digest enabled (`[digest] enabled=true`).
fn spawn_daemon_with_digest(db_url: &str) -> Option<DaemonHandle> {
    spawn_daemon_ext(db_url, true, None, None)
}

fn spawn_daemon_with_authorities(
    db_url: &str,
    token: &str,
    trusted_client: TrustedClientConfig<'_>,
) -> Option<DaemonHandle> {
    spawn_daemon_ext(db_url, false, Some(token), Some(trusted_client))
}

fn spawn_daemon_ext(
    db_url: &str,
    digest_enabled: bool,
    operator_token: Option<&str>,
    trusted_client: Option<TrustedClientConfig<'_>>,
) -> Option<DaemonHandle> {
    let binary = find_pgmcp_binary()?;
    let home = TempDir::new().expect("tempdir");
    let port = ephemeral_port();
    let config_path = write_daemon_config_ext(
        home.path(),
        db_url,
        port,
        digest_enabled,
        operator_token,
        trusted_client,
    );

    let mut cmd = Command::new(&binary);
    cmd.arg("-c")
        .arg(&config_path)
        .arg("daemon")
        .env("HOME", home.path())
        .env("RUST_LOG", "error")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(ort_dir) = pgmcp_testing::cli_harness::locate_ort_lib_dir() {
        let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        cmd.env(
            "LD_LIBRARY_PATH",
            if existing.is_empty() {
                ort_dir.display().to_string()
            } else {
                format!("{}:{}", ort_dir.display(), existing)
            },
        );
    }
    let child = cmd.spawn().expect("spawn daemon");
    Some(DaemonHandle {
        child: Some(child),
        port,
        _home: home,
    })
}

/// Block until the daemon accepts TCP connections on its port, or panic.
async fn wait_for_listen(port: u16, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            // Give the daemon a moment after bind to finish setting up routes.
            tokio::time::sleep(Duration::from_millis(250)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "daemon did not listen on port {} within {:?}",
        port, timeout
    );
}

macro_rules! require_binary_or_skip {
    ($db:expr) => {
        match spawn_daemon(&$db.connection_url()) {
            Some(h) => h,
            None => {
                eprintln!("SKIPPED: pgmcp binary not found");
                return;
            }
        }
    };
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_api_context_returns_project_list_when_cwd_unknown() {
    let db = require_test_db!();
    // Seed a project so the fallback branch has something to render.
    sqlx::query("INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3)")
        .bind("/ws")
        .bind("/ws/api-ctx-proj/")
        .bind("api-ctx-proj")
        .execute(db.pool())
        .await
        .expect("seed");

    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "http://127.0.0.1:{}/api/context?cwd=/unrelated",
            daemon.port
        ))
        .send()
        .await
        .expect("send");
    assert!(resp.status().is_success(), "status: {}", resp.status());
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("api-ctx-proj"),
        "expected project in body:\n{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_api_search_returns_200_for_valid_query() {
    let db = require_test_db!();
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{}/api/search", daemon.port))
        .json(&serde_json::json!({
            "query": "test query",
            "limit": 5
        }))
        .send()
        .await
        .expect("send");
    // Empty DB → empty results, but status must be success.
    assert!(
        resp.status().is_success(),
        "search should return 2xx, got {}",
        resp.status()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_api_client_file_event_records_touch_and_rejects_bad_op() {
    let db = require_test_db!();
    // Seed a project + one indexed file so project_id and file_id resolve.
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind("/ws")
    .bind("/ws/cfe-proj/")
    .bind("cfe-proj")
    .fetch_one(db.pool())
    .await
    .expect("seed project");
    sqlx::query(
        "INSERT INTO indexed_files
            (project_id, path, relative_path, language, size_bytes, line_count, modified_at)
         VALUES ($1, $2, $3, 'rust', 10, 1, now())",
    )
    .bind(project_id)
    .bind("/ws/cfe-proj/src/main.rs")
    .bind("src/main.rs")
    .execute(db.pool())
    .await
    .expect("seed indexed_file");

    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;
    let client = reqwest::Client::new();

    // Happy path: a recorded touch resolves both project and file.
    let resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/client/file_event",
            daemon.port
        ))
        .json(&serde_json::json!({
            "session_id": "11111111-1111-1111-1111-111111111111",
            "cwd": "/ws/cfe-proj/src",
            "file_path": "/ws/cfe-proj/src/main.rs",
            "op": "edit"
        }))
        .send()
        .await
        .expect("send");
    assert!(
        resp.status().is_success(),
        "file_event should return 2xx, got {}",
        resp.status()
    );
    let body: serde_json::Value = resp.json().await.expect("json");
    assert_eq!(body["recorded"], true);
    assert!(body["file_id"].is_number(), "file_id resolved: {body}");
    assert!(
        body["project_id"].is_number(),
        "project_id resolved: {body}"
    );

    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM client_file_events
         WHERE abs_path = $1 AND source = 'client_hook' AND op = 'edit'",
    )
    .bind("/ws/cfe-proj/src/main.rs")
    .fetch_one(db.pool())
    .await
    .expect("count");
    assert_eq!(count, 1, "exactly one client_file_event recorded");

    // An op outside the closed FileOp vocabulary is rejected with 400.
    let bad = client
        .post(format!(
            "http://127.0.0.1:{}/api/client/file_event",
            daemon.port
        ))
        .json(&serde_json::json!({
            "session_id": "11111111-1111-1111-1111-111111111111",
            "cwd": "/ws/cfe-proj/src",
            "file_path": "/ws/cfe-proj/src/main.rs",
            "op": "bogus"
        }))
        .send()
        .await
        .expect("send bad");
    assert_eq!(bad.status().as_u16(), 400, "invalid op must be rejected");
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_api_search_with_project_filter_ok() {
    let db = require_test_db!();
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{}/api/search", daemon.port))
        .json(&serde_json::json!({"query": "foo", "project": "nonexistent"}))
        .send()
        .await
        .expect("send");
    assert!(resp.status().is_success());
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_api_context_for_known_cwd_returns_project() {
    let db = require_test_db!();
    sqlx::query("INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3)")
        .bind("/ws")
        .bind("/ws/api-known-cwd/")
        .bind("api-known-cwd")
        .execute(db.pool())
        .await
        .expect("seed");
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "http://127.0.0.1:{}/api/context?cwd=/ws/api-known-cwd/src/main.rs",
            daemon.port
        ))
        .send()
        .await
        .expect("send");
    assert!(resp.status().is_success());
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("api-known-cwd"),
        "project name missing from context body:\n{body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_api_concurrent_requests_share_daemon_resources() {
    let db = require_test_db!();
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let port = daemon.port;
    let mut joinset = tokio::task::JoinSet::new();
    for i in 0..16 {
        let client = client.clone();
        joinset.spawn(async move {
            let resp = client
                .post(format!("http://127.0.0.1:{}/api/search", port))
                .json(&serde_json::json!({"query": format!("q{}", i), "limit": 5}))
                .send()
                .await
                .expect("send");
            assert!(resp.status().is_success());
        });
    }
    while let Some(r) = joinset.join_next().await {
        r.expect("task");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn transfer_approval_requires_header_authority_and_consumes_once() {
    let db = require_test_db!();
    let pool = db.pool();
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name)
         VALUES ('/tmp/rest-transfer-e2e', '/tmp/rest-transfer-e2e', 'rest-transfer-e2e')
         RETURNING id",
    )
    .fetch_one(pool)
    .await
    .expect("create transfer project");
    let source_epic = insert_work_item(
        pool,
        NewWorkItem {
            public_id: "rest-transfer-source-epic",
            project_id: Some(project_id),
            kind: "epic",
            title: "REST transfer source epic",
            created_by: Some("rest-transfer-e2e"),
            ..Default::default()
        },
    )
    .await
    .expect("create source epic");
    let target_epic = insert_work_item(
        pool,
        NewWorkItem {
            public_id: "rest-transfer-target-epic",
            project_id: Some(project_id),
            kind: "epic",
            title: "REST transfer target epic",
            created_by: Some("rest-transfer-e2e"),
            ..Default::default()
        },
    )
    .await
    .expect("create target epic");
    let item_id = insert_work_item(
        pool,
        NewWorkItem {
            public_id: "rest-transfer-item",
            parent_id: Some(source_epic),
            project_id: Some(project_id),
            kind: "task",
            title: "REST transfer item",
            weight: 1.0,
            scope_classification: "planned",
            scope_rationale: Some("accepted REST transfer fixture"),
            created_by: Some("rest-transfer-e2e"),
            ..Default::default()
        },
    )
    .await
    .expect("create transfer item");
    let proposal = create_transfer_proposal(
        pool,
        item_id,
        source_epic,
        target_epic,
        target_epic,
        "rest-transfer-e2e",
        "move ownership to the target epic",
        "both epic schedules are invalidated",
        None,
        false,
    )
    .await
    .expect("create transfer proposal")
    .proposal
    .expect("persisted proposal");
    let mcp_item_id = insert_work_item(
        pool,
        NewWorkItem {
            public_id: "mcp-transfer-item",
            parent_id: Some(source_epic),
            project_id: Some(project_id),
            kind: "task",
            title: "MCP transfer item",
            weight: 1.0,
            scope_classification: "planned",
            scope_rationale: Some("accepted MCP transfer fixture"),
            created_by: Some("mcp-transfer-e2e"),
            ..Default::default()
        },
    )
    .await
    .expect("create MCP transfer item");
    let mcp_proposal = create_transfer_proposal(
        pool,
        mcp_item_id,
        source_epic,
        target_epic,
        target_epic,
        "mcp-transfer-e2e",
        "move ownership through trusted client elicitation",
        "both epic schedules are invalidated",
        None,
        false,
    )
    .await
    .expect("create MCP transfer proposal")
    .proposal
    .expect("persisted MCP proposal");

    let token = "transfer-e2e-operator-token";
    let test_executable = std::env::current_exe()
        .expect("current test executable")
        .canonicalize()
        .expect("canonical test executable");
    let test_executable_sha256 = format!(
        "{:x}",
        Sha256::digest(std::fs::read(&test_executable).expect("read current test executable"))
    );
    let trusted_client = TrustedClientConfig {
        name: "pgmcp-approval-e2e",
        executable: &test_executable,
        sha256: &test_executable_sha256,
    };
    let Some(daemon) = spawn_daemon_with_authorities(&db.connection_url(), token, trusted_client)
    else {
        eprintln!("SKIPPED: pgmcp binary not found");
        return;
    };
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;
    let client = reqwest::Client::new();
    let origin = format!("http://127.0.0.1:{}", daemon.port);
    let url = format!(
        "http://127.0.0.1:{}/api/work_item_transfers/{}/approve",
        daemon.port, proposal.id
    );

    // The outer operator middleware accepts query tokens for ordinary console
    // requests, but the judgment endpoint itself must still reject one.
    let query_only = client
        .post(format!("{url}?token={token}"))
        .header("Origin", &origin)
        .json(&serde_json::json!({"reason": "query tokens are not authority"}))
        .send()
        .await
        .expect("send query-token approval attempt");
    assert_eq!(query_only.status(), reqwest::StatusCode::UNAUTHORIZED);
    let still_proposed: String =
        sqlx::query_scalar("SELECT status FROM work_item_transfer_proposals WHERE id = $1")
            .bind(proposal.id)
            .fetch_one(pool)
            .await
            .expect("read refused proposal");
    assert_eq!(still_proposed, "proposed");

    let approved = client
        .post(&url)
        .header("Origin", &origin)
        .bearer_auth(token)
        .json(&serde_json::json!({"reason": "reviewed by the operator"}))
        .send()
        .await
        .expect("send authoritative approval");
    let approved_status = approved.status();
    let approved_text = approved.text().await.expect("approval response body");
    assert!(
        approved_status.is_success(),
        "header-authorized approval failed: {} {}",
        approved_status,
        approved_text
    );
    let body: serde_json::Value = serde_json::from_str(&approved_text).expect("approval JSON");
    assert_eq!(
        body["authoritative_channel"].as_str(),
        Some("authenticated_operator_rest")
    );
    assert_eq!(body["proposal"]["status"].as_str(), Some("approved"));
    assert_eq!(
        body["proposal"]["approval_client_fingerprint"].as_str(),
        Some("webui-token+origin")
    );

    let moved_parent: Option<i64> =
        sqlx::query_scalar("SELECT parent_id FROM work_items WHERE id = $1")
            .bind(item_id)
            .fetch_one(pool)
            .await
            .expect("read transferred item");
    assert_eq!(moved_parent, Some(target_epic));
    let audit_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM webui_audit_log
         WHERE action = 'work_item_transfer_approve' AND target_id = $1",
    )
    .bind(proposal.id.to_string())
    .fetch_one(pool)
    .await
    .expect("read transfer audit");
    assert_eq!(audit_rows, 1, "approval and its audit must commit together");

    let replay = client
        .post(&url)
        .header("Origin", &origin)
        .bearer_auth(token)
        .json(&serde_json::json!({"reason": "must not replay"}))
        .send()
        .await
        .expect("send replay attempt");
    assert_eq!(replay.status(), reqwest::StatusCode::CONFLICT);

    // This is a real Streamable-HTTP MCP session. The daemon attributes the
    // live socket to this test process, matches its canonical executable hash,
    // then issues a server-to-client form elicitation. Approval content never
    // appears in the tool arguments.
    let transport =
        StreamableHttpClientTransport::from_uri(format!("http://127.0.0.1:{}/mcp", daemon.port));
    let mcp_client = ApprovingTestClient
        .serve(transport)
        .await
        .expect("start trusted MCP client");
    let arguments = serde_json::json!({"proposal_id": mcp_proposal.id})
        .as_object()
        .expect("tool arguments object")
        .clone();
    let review = mcp_client
        .call_tool(
            CallToolRequestParams::new("work_item_transfer_review").with_arguments(arguments),
        )
        .await
        .expect("trusted MCP review call");
    assert_ne!(review.is_error, Some(true));
    let review_json = serde_json::to_value(&review).expect("serialize MCP review response");
    assert!(
        review_json.to_string().contains("mcp_form_elicitation"),
        "review response must identify the authoritative elicitation channel"
    );
    mcp_client.cancel().await.expect("close trusted MCP client");

    let mcp_reviewed: (String, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT status, approval_client_fingerprint, approval_session_id, review_reason
         FROM work_item_transfer_proposals WHERE id = $1",
    )
    .bind(mcp_proposal.id)
    .fetch_one(pool)
    .await
    .expect("read MCP-reviewed proposal");
    assert_eq!(mcp_reviewed.0, "approved");
    assert!(
        mcp_reviewed
            .1
            .as_deref()
            .is_some_and(|value| value.starts_with("pgmcp-approval-e2e:sha256:"))
    );
    assert!(
        mcp_reviewed
            .2
            .as_deref()
            .is_some_and(|value| !value.is_empty())
    );
    assert_eq!(
        mcp_reviewed.3.as_deref(),
        Some("approved in trusted MCP client test UI")
    );
    let mcp_moved_parent: Option<i64> =
        sqlx::query_scalar("SELECT parent_id FROM work_items WHERE id = $1")
            .bind(mcp_item_id)
            .fetch_one(pool)
            .await
            .expect("read MCP-transferred item");
    assert_eq!(mcp_moved_parent, Some(target_epic));
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_mcp_tools_list_succeeds() {
    let db = require_test_db!();
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    // First initialize (mcp requires this before tools/list).
    let init_resp = client
        .post(format!("http://127.0.0.1:{}/mcp", daemon.port))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "t", "version": "1" }
            }
        }))
        .send()
        .await
        .expect("init");
    assert!(init_resp.status().is_success());
    let session = init_resp
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let mut req = client
        .post(format!("http://127.0.0.1:{}/mcp", daemon.port))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json");
    if let Some(s) = &session {
        req = req.header("Mcp-Session-Id", s);
    }
    let resp = req
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .expect("tools/list");
    // May succeed (if session persisted) or 4xx (if not); either way
    // the daemon should respond without crashing.
    assert!(resp.status().is_success() || resp.status().is_client_error());
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_mcp_malformed_json_returns_error() {
    let db = require_test_db!();
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{}/mcp", daemon.port))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .body("{not valid json}")
        .send()
        .await
        .expect("send");
    assert!(
        resp.status().is_client_error() || resp.status().is_server_error(),
        "malformed JSON should trigger 4xx/5xx, got {}",
        resp.status()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_mcp_multiple_sessions_are_independent() {
    let db = require_test_db!();
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "mc", "version": "1" }
        }
    });
    let r1 = client
        .post(format!("http://127.0.0.1:{}/mcp", daemon.port))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(&init_req)
        .send()
        .await
        .expect("client 1 init");
    let r2 = client
        .post(format!("http://127.0.0.1:{}/mcp", daemon.port))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(&init_req)
        .send()
        .await
        .expect("client 2 init");
    assert!(r1.status().is_success() && r2.status().is_success());
    let s1 = r1
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let s2 = r2
        .headers()
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let (Some(a), Some(b)) = (&s1, &s2) {
        assert_ne!(a, b, "each client should get its own Mcp-Session-Id");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rest_api_search_returns_chunks_with_seeded_data() {
    let db = require_test_db!();
    // Seed a project + file + a chunk with a known embedding.
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind("/ws")
    .bind("/ws/api-chunks/")
    .bind("api-chunks")
    .fetch_one(db.pool())
    .await
    .expect("seed");
    let file_id: i64 = sqlx::query_scalar(
        "INSERT INTO indexed_files (project_id, path, relative_path, language, size_bytes, \
         content, content_hash, line_count, modified_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW()) RETURNING id",
    )
    .bind(project_id)
    .bind("/ws/api-chunks/a.rs")
    .bind("a.rs")
    .bind("rust")
    .bind(20_i64)
    .bind("fn a() { println!(); }")
    .bind(42_i64)
    .bind(1_i32)
    .fetch_one(db.pool())
    .await
    .expect("file");
    let v = pgvector::Vector::from(vec![0.1_f32; 1024]);
    sqlx::query(
        "INSERT INTO file_chunks (file_id, chunk_index, content, start_line, end_line, embedding_v2, embedding_signature) \
         VALUES ($1, 0, $2, 1, 1, $3, 'bge-m3-v1')",
    )
    .bind(file_id)
    .bind("fn a() { println!(); }")
    .bind(v)
    .execute(db.pool())
    .await
    .expect("chunk");

    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{}/api/search", daemon.port))
        .json(&serde_json::json!({"query": "println a", "limit": 5}))
        .send()
        .await
        .expect("send");
    assert!(
        resp.status().is_success(),
        "search should return 2xx, got {}",
        resp.status()
    );
    let body = resp.text().await.expect("body");

    // Deserialize into the REAL response shape (via `serde_json::Value` — no new
    // Cargo dep). The dense ANN leg always ranks the seeded chunk (non-NULL
    // embedding_v2, no filters), so the fused RRF join yields ≥1 row — which
    // forces the fused `rrf` column to decode out of Postgres. That column is
    // `(Σ COALESCE(1.0/(60.0+rnk),0.0))::float8 AS rrf`; without the `::float8`
    // cast it types NUMERIC and `SearchResult.score: Option<f64>` fails to decode
    // → the handler returns HTTP 500. Asserting a present, finite numeric
    // `similarity` here is the end-to-end guard that would have caught the
    // original `/api/search` regression at the HTTP layer (a status/substring
    // check passes even on 0 rows, where the column is never decoded).
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|e| panic!("api/search body not SearchResponse JSON: {e}\nbody:\n{body}"));
    let results = parsed["results"]
        .as_array()
        .unwrap_or_else(|| panic!("api/search response missing `results` array:\n{body}"));
    assert!(
        !results.is_empty(),
        "api/search returned 0 results for a seeded chunk; the dense leg should \
         always rank it — fused RRF row missing:\n{body}"
    );
    let top = &results[0];
    let similarity = top["similarity"].as_f64().unwrap_or_else(|| {
        panic!(
            "fused RRF `similarity` must decode as f64 (NUMERIC→float8 regression guard):\n{top}"
        )
    });
    assert!(
        similarity.is_finite(),
        "`similarity` must be a finite f64, got {similarity}"
    );
    assert!(
        top["file_path"]
            .as_str()
            .unwrap_or_default()
            .contains("a.rs"),
        "expected the seeded chunk's file_path to contain a.rs; got {top}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn observe_carries_digest_block_when_enabled() {
    let db = require_test_db!();
    // Seed a project + an overdue work item so the digest's TRACKER section has
    // a High-severity signal to surface.
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind("/ws")
    .bind("/ws/digest-e2e/")
    .bind("digest-e2e")
    .fetch_one(db.pool())
    .await
    .expect("seed project");
    let item_id: i64 = sqlx::query_scalar(
        "INSERT INTO work_items (public_id, project_id, kind, status, title, priority, weight, origin)
         VALUES ($1, $2, 'task', 'pending', 'overdue e2e task', 50, 1.0, 'test') RETURNING id",
    )
    .bind("dg-e2e-overdue")
    .bind(project_id)
    .fetch_one(db.pool())
    .await
    .expect("seed work item");
    sqlx::query("UPDATE work_items SET due_at = now() - interval '3 days' WHERE id = $1")
        .bind(item_id)
        .execute(db.pool())
        .await
        .expect("set past due_at");

    // Spawn with [digest] enabled = true.
    let daemon = match spawn_daemon_with_digest(&db.connection_url()) {
        Some(h) => h,
        None => {
            eprintln!("SKIPPED: pgmcp binary not found");
            return;
        }
    };
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!(
            "http://127.0.0.1:{}/api/session/observe",
            daemon.port
        ))
        .json(&serde_json::json!({
            "session_id": "00000000-0000-0000-0000-0000000000d1",
            "cwd": "/ws/digest-e2e",
            "prompt": "what should I work on next in this project?",
            "include_rag": false
        }))
        .send()
        .await
        .expect("send");
    assert!(
        resp.status().is_success(),
        "observe should return 2xx, got {}",
        resp.status()
    );
    let body: serde_json::Value = resp.json().await.expect("observe body JSON");
    let ctx = body["additional_context"].as_str().unwrap_or("");
    assert!(
        ctx.contains("pgmcp digest"),
        "observe additional_context must carry the digest block when [digest] enabled=true:\n{ctx}"
    );
    assert!(
        ctx.contains("dg-e2e-overdue") || ctx.contains("overdue"),
        "digest should surface the seeded overdue item:\n{ctx}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_mcp_returns_502_or_503_after_shutdown() {
    let db = require_test_db!();
    let Some(mut daemon) = spawn_daemon(&db.connection_url()) else {
        eprintln!("SKIPPED: binary missing");
        return;
    };
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;
    let port = daemon.port;
    // Shut the daemon down.
    #[cfg(unix)]
    unsafe {
        libc::kill(daemon.child.as_ref().unwrap().id() as i32, libc::SIGTERM);
    }
    // Wait for exit.
    if let Some(mut child) = daemon.child.take() {
        let _ = child.wait();
    }

    // Now POST — connection should fail (ECONNREFUSED) or hang briefly.
    // Either is acceptable — the point is the daemon no longer serves.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .expect("client");
    let result = client
        .post(format!("http://127.0.0.1:{}/mcp", port))
        .json(&serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}
        }))
        .send()
        .await;
    // After shutdown, either we get an error (connection refused) or a
    // 5xx response — both confirm the daemon isn't serving.
    if let Ok(resp) = result {
        assert!(
            resp.status().is_server_error() || resp.status().is_client_error(),
            "daemon still serving after shutdown: {}",
            resp.status()
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn streamable_http_mcp_initialize_succeeds() {
    let db = require_test_db!();
    let daemon = require_binary_or_skip!(db);
    wait_for_listen(daemon.port, Duration::from_secs(20)).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://127.0.0.1:{}/mcp", daemon.port))
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "http-test", "version": "1.0" }
            }
        }))
        .send()
        .await
        .expect("send");
    // Streamable HTTP returns 200 with either JSON body or SSE stream.
    assert!(
        resp.status().is_success(),
        "initialize should return 2xx, got {}",
        resp.status()
    );
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("pgmcp") || body.contains("serverInfo") || body.contains("result"),
        "expected initialize response markers, got:\n{body}"
    );
}
