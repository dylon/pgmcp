//! `tool_orient` — composite "first-step" snapshot of a project.
//!
//! Bundles into a single MCP call what the model would otherwise spread
//! across `list_projects` + `project_tree` + `centrality_analysis` +
//! recently-changed-files queries. Designed to be the answer to
//! "I'm new to this codebase, where do I start?" and the recommended
//! first call when entering an unfamiliar workspace.
//!
//! Returns a JSON document with: project metadata, language breakdown,
//! depth-2 directory tree, top files by PageRank (key entry points),
//! recently-changed files (mtime), and a `health` envelope flagging
//! whether the index is mid-scan or whether graph metrics are stale.

#![allow(unused_imports)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Content, LoggingLevel};
use serde_json::json;
use tracing::debug;

use crate::context::SystemContext;
use crate::db::queries::LanguageCount;
use crate::mcp::server::*;

pub async fn tool_orient(
    ctx: &SystemContext,
    params: OrientParams,
) -> Result<CallToolResult, McpError> {
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    debug!(tool = "orient", project = %params.project, "MCP tool invoked");

    let pool = ctx
        .db()
        .pool()
        .ok_or_else(|| McpError::internal_error("orient requires a real PgPool", None))?;

    let project_name = params.project.as_str();

    // Social-tool availability envelope (workspace-global). Rendered for both
    // the found and not-found paths so the nudge to use the A2A / CSM / memory /
    // work-item families reaches an agent even from an unindexed cwd. All counts
    // are best-effort — a missing table or query error yields 0, never fails.
    let social = social_envelope(pool).await;

    #[derive(sqlx::FromRow)]
    struct ProjectMeta {
        id: i32,
        workspace_path: String,
        path: String,
        name: String,
        git_common_dir: Option<String>,
        git_root_commits: Option<String>,
        discovered_at: Option<chrono::DateTime<chrono::Utc>>,
        last_scanned_at: Option<chrono::DateTime<chrono::Utc>>,
        file_count: Option<i64>,
        match_count: i64,
    }

    // Project metadata. The window count makes duplicate display names fail
    // from the same statement snapshot instead of arbitrarily picking one row.
    let project_matches: Vec<ProjectMeta> = sqlx::query_as(
        "SELECT p.id, p.workspace_path, p.path, p.name,
                p.git_common_dir, p.git_root_commits,
                p.discovered_at, p.last_scanned_at,
                (SELECT COUNT(*) FROM indexed_files f WHERE f.project_id = p.id) AS file_count,
                COUNT(*) OVER ()::int8 AS match_count
         FROM projects p
         WHERE p.name = $1
         ORDER BY p.path",
    )
    .bind(project_name)
    .fetch_all(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("Project lookup failed: {}", e), None))?;

    let Some(project_meta) = project_matches.into_iter().next() else {
        let body = json!({
            "found": false,
            "project_name": project_name,
            "hint": "Project not found in pgmcp index. Use list_projects to see indexed projects.",
            "social": social.clone(),
        });
        return Ok(CallToolResult::success(vec![Content::text(
            body.to_string(),
        )]));
    };
    if project_meta.match_count > 1 {
        return Err(McpError::invalid_params(
            format!(
                "Ambiguous project name '{}' matched {} indexed projects; use a unique project name from list_projects",
                project_name, project_meta.match_count
            ),
            None,
        ));
    }
    let project = crate::db::queries::ProjectInfo {
        id: project_meta.id,
        workspace_path: project_meta.workspace_path,
        path: project_meta.path,
        name: project_meta.name,
        git_common_dir: project_meta.git_common_dir,
        git_root_commits: project_meta.git_root_commits,
        discovered_at: project_meta.discovered_at,
        last_scanned_at: project_meta.last_scanned_at,
        file_count: project_meta.file_count,
    };

    // Languages
    let languages: Vec<LanguageCount> = sqlx::query_as(
        "SELECT language, COUNT(*) AS count
         FROM indexed_files
         WHERE project_id = $1
         GROUP BY language
         ORDER BY count DESC",
    )
    .bind(project.id)
    .fetch_all(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("language_summary failed: {}", e), None))?;

    // Depth-2 tree (capped to 200 entries to bound output)
    let tree: Vec<String> = ctx
        .db()
        .project_tree(project_name, 2)
        .await
        .map_err(|e| McpError::internal_error(format!("project_tree failed: {}", e), None))?
        .into_iter()
        .take(200)
        .collect();

    // Top 10 files by PageRank (key entry points). May be empty if the
    // graph-analysis cron hasn't run yet — callers see top_files=[] and
    // the `health.graph_stale` flag.
    #[derive(sqlx::FromRow)]
    struct EntryPoint {
        relative_path: String,
        language: String,
        pagerank: Option<f64>,
        in_degree: Option<i32>,
        out_degree: Option<i32>,
    }
    let entry_points: Vec<EntryPoint> = sqlx::query_as(
        "SELECT f.relative_path, f.language, fm.pagerank, fm.in_degree, fm.out_degree
         FROM file_metrics fm
         JOIN indexed_files f ON fm.file_id = f.id
         WHERE fm.project_id = $1 AND fm.pagerank IS NOT NULL
         ORDER BY fm.pagerank DESC NULLS LAST
         LIMIT 10",
    )
    .bind(project.id)
    .fetch_all(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("entry_points failed: {}", e), None))?;

    // Recently-changed files (top 10 by indexed_at). This is a proxy
    // for "what's been touched recently" — the indexer updates
    // indexed_at when re-ingesting on file change.
    #[derive(sqlx::FromRow)]
    struct RecentFile {
        relative_path: String,
        language: String,
        indexed_at: Option<chrono::DateTime<chrono::Utc>>,
    }
    let recent: Vec<RecentFile> = sqlx::query_as(
        "SELECT f.relative_path, f.language, f.indexed_at
         FROM indexed_files f
         WHERE f.project_id = $1
         ORDER BY f.indexed_at DESC NULLS LAST
         LIMIT 10",
    )
    .bind(project.id)
    .fetch_all(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("recent_files failed: {}", e), None))?;

    // Top topics (if discover_topics has been run for this project or
    // globally). Pulls top 8 by member count from code_topics, scoped
    // to project: prefix or global.
    #[derive(sqlx::FromRow)]
    struct TopicSummary {
        topic_id: i32,
        scope: String,
        keywords: Option<Vec<String>>,
        member_count: Option<i32>,
    }
    let topics: Vec<TopicSummary> = sqlx::query_as(
        "SELECT id AS topic_id, scope, keywords, chunk_count AS member_count
         FROM code_topics
         WHERE scope = $1 OR scope = 'global'
         ORDER BY chunk_count DESC NULLS LAST
         LIMIT 8",
    )
    .bind(format!("project:{}", project_name))
    .fetch_all(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("topics failed: {}", e), None))?;

    // Health envelope — flags that callers should respect. Lifecycle
    // phase tells the caller "index may be incomplete." Empty
    // entry_points + non-zero file_count suggests graph-analysis has
    // not yet run.
    let phase_label = ctx.lifecycle().current().label();
    // Real staleness: signature + corpus-freshness comparison, not a mere
    // "is the result set empty?" check. The old emptiness test reported ancient,
    // degenerate topics (computed by pre-stopword code) as "current"; the
    // signature leg of `topics_global_stale` now flags exactly that case.
    let graph_stale = crate::db::queries::graph_stale(pool, project.id).await;
    // Degenerate coupling: a multi-file project whose import edges never resolved
    // (all Ca=Ce=0), so coupling_cohesion_report / architecture_quality
    // loose_coupling are unreliable until symbol-extraction + graph-analysis run.
    let coupling_degenerate = crate::db::queries::coupling_degenerate(pool, project.id).await;
    // P7e: call-graph precision (resolution_kind distribution) so an agent can
    // gauge how far to trust graph-shaped answers before relying on them.
    let call_graph_precision = crate::db::queries::call_graph_precision(pool, project.id).await;
    // Effective signature folds the active engine so a graph-vs-FCM mismatch or an
    // engine switch is detected, not only a label-pipeline version bump. Compute
    // the owned string before the await so no config guard is held across it.
    let topics_sig =
        crate::cron::topic_clustering::topics_effective_signature(&ctx.config().load().cron);
    let topics_stale = crate::db::queries::topics_global_stale(pool, &topics_sig).await;
    // Phase 1: topic-quality snapshot (coherence + collapse signals). Surfaced
    // so a degenerate/stale topic model is visible in the first-step `orient`
    // rather than discovered only by querying `discover_topics` and getting junk.
    let topic_quality = crate::db::queries::get_topic_quality(pool).await;
    let topics_degenerate = topic_quality
        .as_ref()
        .and_then(|q| q.get("global"))
        .and_then(|g| g.get("distinct_label_ratio"))
        .and_then(|v| v.as_f64())
        .map(|r| r < 0.3)
        .unwrap_or(false);
    let config = ctx.config().load();
    let mandates = crate::mandates::resolve_effective_mandates(&config, Some(&project));

    // Shadow-ASR channel (Phase D2b): project-scoped effect distribution.
    let effect_breakdown = match ctx.db().pool() {
        Some(pool) => {
            let pid =
                crate::mcp::tools::sema_helpers::effects::project_id_opt(pool, Some(project_name))
                    .await;
            crate::mcp::tools::sema_helpers::effects::effect_breakdown_json(pool, pid).await
        }
        None => serde_json::json!({}),
    };

    // Corpus freshness: the newest `last_verified_at` across the project, and
    // whether the reconcile backstop has fallen behind (older than 2× its
    // interval). This is the false-staleness-proof signal — `last_verified_at`
    // advances on git-touched-but-unchanged files, unlike `indexed_at`. Read the
    // interval as a Copy u64 first so no config guard is held across the await.
    let reconcile_interval = ctx.config().load().cron.index_reconcile_interval_secs;
    let max_verified = crate::db::queries::project_max_last_verified(pool, project.id)
        .await
        .ok()
        .flatten();
    let index_reconcile_stale = reconcile_interval > 0
        && max_verified
            .map(|v| (chrono::Utc::now() - v).num_seconds() > 2 * reconcile_interval as i64)
            .unwrap_or(false);

    let body = json!({
        "effect_breakdown": effect_breakdown,
        "found": true,
        "project_name": project.name,
        "project_root": project.path,
        "workspace_path": project.workspace_path,
        "file_count": project.file_count.unwrap_or(0),
        "discovered_at": project.discovered_at,
        "last_scanned_at": project.last_scanned_at,
        "languages": languages,
        "tree_depth_2": tree,
        "key_entry_points": entry_points.iter().map(|e| json!({
            "path": e.relative_path,
            "language": e.language,
            "pagerank": e.pagerank,
            "in_degree": e.in_degree,
            "out_degree": e.out_degree,
        })).collect::<Vec<_>>(),
        "recently_changed": recent.iter().map(|r| json!({
            "path": r.relative_path,
            "language": r.language,
            "indexed_at": r.indexed_at,
        })).collect::<Vec<_>>(),
        "top_topics": topics.iter().map(|t| json!({
            "topic_id": t.topic_id,
            "scope": t.scope,
            "keywords": t.keywords.as_ref(),
            "member_count": t.member_count,
        })).collect::<Vec<_>>(),
        "mandates": crate::mandates::compact_sources(&mandates),
        "documentation_guidelines": crate::docguidelines::compact_for_orient(),
        "engineering_principles": crate::engprinciples::compact_for_orient(),
        "social": social,
        "health": {
            "phase": phase_label,
            "graph_stale": graph_stale,
            "topics_stale": topics_stale,
            "topics_degenerate": topics_degenerate,
            "coupling_degenerate": coupling_degenerate,
            "call_graph_precision": call_graph_precision,
            // Corpus freshness: compare THIS to disk mtimes (not `indexed_at`)
            // to gauge index staleness without the git-touch false positive.
            "last_verified_at": max_verified,
            "index_reconcile_stale": index_reconcile_stale,
            "topic_quality_global": topic_quality
                .as_ref()
                .and_then(|q| q.get("global"))
                .cloned(),
            "guidance": if topics_degenerate {
                "The global topic model is DEGENERATE (labels collapsed / clusters \
                not separated); discover_topics/topic_hierarchy results are unreliable \
                until the topic engine is re-run and passes the quality gate."
            } else if coupling_degenerate {
                "Coupling/architecture metrics are DEGENERATE (every module reports \
                zero coupling): graph-analysis has not rebuilt import edges from \
                symbol references, so coupling_cohesion_report and \
                architecture_quality.loose_coupling are unreliable until \
                symbol-extraction + graph-analysis have run."
            } else if index_reconcile_stale {
                "The reconcile backstop has not verified this project's files recently \
                (last_verified_at is older than 2× the reconcile interval); live \
                indexing may have missed events — a daemon restart or index-reconcile \
                run will re-verify the corpus."
            } else if graph_stale || topics_stale {
                "Some derived data (graph metrics, topics) is missing or stale; \
                results from centrality_analysis/discover_topics will be limited \
                until the corresponding cron jobs have run."
            } else {
                "All derived data current."
            },
        },
        // Under-used high-value capabilities, surfaced here because agents rarely
        // discover them on their own (telemetry: the context-tape offload sat
        // unused for weeks). Kept terse to respect the orient token budget.
        "tips": [
            "Large intermediate result (big command output, a file body, an analysis table)? \
             `tape_put` it for a small handle instead of pasting it into context, then page back \
             only what you need via `tape_excerpt` / `tape_peek` / `tape_slice`.",
            "Need an exact symbol or path? `fuzzy_symbol_search` / `fuzzy_path_search` resolve a \
             misspelled or partial name directly (pass `prefix: true` for O(|query|) exact \
             autocomplete, e.g. `Chunk` → `ChunkerInput`), avoiding a grep-then-reread loop; \
             `correct_query` and `hybrid_search` already auto-repair query typos.",
            "`semantic_search` / `hybrid_search` now ColBERT-rerank a wider candidate pool and \
             return the requested top-`limit`, so a smaller `limit` (e.g. 5) is usually enough."
        ],
    });

    debug!(
        tool = "orient",
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );

    let rendered = body.to_string();
    // O4: skip re-sending a byte-identical orientation to the same session within
    // a short window. The rendered body IS the freshness key (hashed by the
    // cache), so any change to the project's state re-orients in full; only an
    // identical repeat is compacted. Short TTL so a later re-orientation (e.g.
    // after a context compaction) still returns the full body.
    let session = crate::mcp::server::current_mcp_session();
    if let Some(compact) = crate::mcp::session_dedup::global().check_or_record(
        session.as_deref(),
        "orient",
        project_name,
        &rendered,
        std::time::Duration::from_secs(180),
        false,
    ) {
        return crate::mcp::tools::sota_helpers::json_result(&compact);
    }
    Ok(CallToolResult::success(vec![Content::text(rendered)]))
}

/// Workspace-global availability of the under-adopted tool families, with a
/// short `suggested_next` that adapts to whether peers/memory/work-items exist.
/// Surfaced in `orient` (which both Claude Code and Codex call first) so these
/// families get discovered through the one tool agents already reach for. Every
/// count is best-effort: a query error yields 0 so `orient` never fails on it.
async fn social_envelope(pool: &sqlx::PgPool) -> serde_json::Value {
    async fn count(pool: &sqlx::PgPool, sql: &str) -> i64 {
        let n: Result<i64, _> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await;
        n.unwrap_or(0)
    }

    let a2a_peers = count(pool, "SELECT COUNT(*)::int8 FROM a2a_agents").await;
    let memory_entities = count(pool, "SELECT COUNT(*)::int8 FROM memory_entities").await;
    let memory_observations = count(pool, "SELECT COUNT(*)::int8 FROM memory_observations").await;
    let open_work_items = count(
        pool,
        "SELECT COUNT(*)::int8 FROM work_items \
         WHERE status NOT IN ('verified', 'cancelled', 'deferred')",
    )
    .await;

    let mut suggested_next: Vec<&str> = Vec::with_capacity(3);
    if a2a_peers == 0 {
        suggested_next.push(
            "No A2A peers registered — run `pgmcp a2a-adapter --kind claude --register-with \
             http://localhost:3100` (or enable [a2a] autostart_adapters) to unlock a2a_pattern_* \
             multi-agent collaboration.",
        );
    } else {
        suggested_next.push(
            "A2A peers available — a2a_find_agents_by_specialty + a2a_pattern_* for second \
             opinions / parallel specialists; csm_validate_run(task_id) after a pattern run.",
        );
    }
    if memory_observations == 0 {
        suggested_next.push(
            "Memory empty — memory_create_entities / memory_add_observations to persist durable \
             facts as you learn them.",
        );
    } else {
        suggested_next.push(
            "Memory populated — memory_unified_search to recall prior decisions before \
             re-deriving them.",
        );
    }
    if open_work_items > 0 {
        suggested_next.push(
            "Open work items exist — work_item_list / work_item_tree to review; \
             work_item_claim_next to pick one up.",
        );
    } else {
        suggested_next.push(
            "No open work items — work_item_create / work_item_ingest_plan to track multi-step \
             work spanning more than one session.",
        );
    }

    json!({
        "a2a_peers_registered": a2a_peers,
        "memory_entities": memory_entities,
        "memory_observations": memory_observations,
        "open_work_items": open_work_items,
        "suggested_next": suggested_next,
    })
}
