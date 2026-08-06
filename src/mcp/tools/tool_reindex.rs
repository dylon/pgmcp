//! `tool_reindex` — MCP tool body, extracted from `super::super::server`.
//!
//! Phase D2b shadow-ASR contract (Pattern J): this is an admin tool that
//! returns a `format!`-built status string. It does not carry a JSON
//! envelope and is fire-and-forget at the API surface. The
//! `effect_breakdown` channel is intentionally NOT included here.
//! Clients can call `tool_index_stats` immediately after a reindex
//! completes to see the post-reindex effect distribution; that tool
//! returns the same statistics inside a JSON envelope with
//! `effect_breakdown` populated.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, Content, LoggingLevel};
use tracing::{debug, error, warn};

use crate::context::SystemContext;
use crate::mcp::server::*;

/// Number of `file_chunks` rows deleted per inner batch. Each batch
/// commits independently so a daemon shutdown / cancellation mid-reindex
/// surfaces between batches rather than at the end of a multi-minute
/// `DELETE`. 10k keeps each batch under a second on commodity hardware
/// against the production schema (`(file_id, chunk_index)` index).
const REINDEX_DELETE_BATCH: i64 = 10_000;
const REINDEX_LANGUAGE_MAX_LEN: usize = 64;

fn normalize_reindex_language(raw: Option<String>) -> Result<Option<String>, McpError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let language = raw.trim().to_ascii_lowercase();
    if language.is_empty() {
        return Err(McpError::invalid_params(
            "language must be non-empty when supplied",
            None,
        ));
    }
    if language.len() > REINDEX_LANGUAGE_MAX_LEN {
        return Err(McpError::invalid_params(
            format!("language must be at most {REINDEX_LANGUAGE_MAX_LEN} bytes"),
            None,
        ));
    }
    if !language
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '#' | '.'))
    {
        return Err(McpError::invalid_params(
            "language may contain only ASCII letters, digits, _, -, +, #, or .",
            None,
        ));
    }
    Ok(Some(language))
}

pub async fn tool_reindex(
    ctx: &SystemContext,
    params: ReindexParams,
) -> Result<CallToolResult, McpError> {
    let language = normalize_reindex_language(params.language.clone())?;
    let project = params
        .project
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let file = params
        .file
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let selectors = usize::from(language.is_some())
        + usize::from(project.is_some())
        + usize::from(file.is_some());
    if selectors > 1 {
        return Err(McpError::invalid_params(
            "language, project, and file are mutually exclusive reindex targets",
            None,
        ));
    }
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    debug!(tool = "reindex", language = ?language, "MCP tool invoked");

    // Refuse to run while another reindex is in flight. Two concurrent
    // reindexes race the embed pool's FK invariants and double the
    // wall-clock cost for no benefit.
    let _guard = ctx.reindex_lock().try_lock().map_err(|_| {
        warn!(
            tool = "reindex",
            "rejected — another reindex is in progress"
        );
        McpError::internal_error(
            "Another reindex is already in progress; retry after it completes.".to_string(),
            None,
        )
    })?;

    let pool = ctx
        .db()
        .pool()
        .expect("inline SQL needs a real PgPool — wrap a sqlx::PgPool as Arc<dyn DbClient>");

    // Targeted re-extraction of a single language (no global wipe): invalidate
    // only that language's index rows so the background scanner re-extracts them
    // while every other file's Level-1 size+mtime skip is preserved. The narrow
    // mechanism for re-applying an extractor change (e.g. the LaTeX
    // pandoc→in-process cutover) without a self-DoS full rescan.
    if let Some(lang) = language {
        if ctx.lifecycle().is_stopping() {
            return Err(McpError::internal_error(
                "Reindex cancelled (daemon stopping)",
                None,
            ));
        }
        let files = crate::db::queries::delete_files_by_language(pool, &lang)
            .await
            .map_err(|e| {
                error!(tool = "reindex", language = %lang, error = %e, "Failed to clear files by language");
                McpError::internal_error(format!("Failed to clear {lang} files: {e}"), None)
            })?;
        ctx.log_broadcaster().log(
            LoggingLevel::Info,
            "pgmcp::reindex",
            serde_json::json!({
                "message": "Language index cleared via reindex tool",
                "language": lang,
                "deleted_files": files,
            }),
        );
        debug!(
            tool = "reindex",
            language = %lang,
            deleted_files = files,
            duration_ms = start.elapsed().as_millis() as u64,
            "MCP tool completed",
        );
        let rescans = enqueue_rescans(ctx, workspace_rescan_targets(ctx))?;
        return Ok(CallToolResult::success(vec![Content::text(format!(
            "Cleared {files} `{lang}` files and enqueued {rescans} daemon rescan target(s)."
        ))]));
    }

    if let Some(project) = project {
        let rows = sqlx::query_as::<_, (i32, String)>(
            "SELECT id, path FROM projects WHERE name = $1 OR path = $1 ORDER BY id LIMIT 2",
        )
        .bind(project)
        .fetch_all(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("project lookup failed: {e}"), None))?;
        let [(project_id, project_path)] = rows.as_slice() else {
            return Err(if rows.is_empty() {
                McpError::invalid_params(format!("project not found: {project}"), None)
            } else {
                McpError::invalid_params(
                    format!("project target is ambiguous: {project}; use an absolute path"),
                    None,
                )
            });
        };
        let deleted = sqlx::query("DELETE FROM indexed_files WHERE project_id = $1")
            .bind(project_id)
            .execute(pool)
            .await
            .map_err(|e| {
                McpError::internal_error(format!("project reindex clear failed: {e}"), None)
            })?
            .rows_affected();
        let rescans = enqueue_rescans(ctx, vec![PathBuf::from(project_path)])?;
        return Ok(CallToolResult::success(vec![Content::text(format!(
            "Cleared {deleted} file(s) for project `{project}` and enqueued {rescans} daemon rescan target(s)."
        ))]));
    }

    if let Some(file) = file {
        let suffix = format!("%/{}", file.trim_start_matches('/'));
        let rows = sqlx::query_as::<_, (i64, String)>(
            "SELECT id, path FROM indexed_files \
             WHERE path = $1 OR relative_path = $1 OR path LIKE $2 \
             ORDER BY CASE WHEN path = $1 THEN 0 WHEN relative_path = $1 THEN 1 ELSE 2 END, length(path) \
             LIMIT 2",
        )
        .bind(file)
        .bind(suffix)
        .fetch_all(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("file lookup failed: {e}"), None))?;
        let [(_file_id, absolute_path)] = rows.as_slice() else {
            return Err(if rows.is_empty() {
                McpError::invalid_params(format!("indexed file not found: {file}"), None)
            } else {
                McpError::invalid_params(
                    format!("file target is ambiguous: {file}; use an absolute path"),
                    None,
                )
            });
        };
        let deleted = ctx
            .db()
            .delete_files_batch(std::slice::from_ref(absolute_path))
            .await
            .map_err(|e| {
                McpError::internal_error(format!("file reindex clear failed: {e}"), None)
            })?;
        let rescans = enqueue_rescans(ctx, vec![PathBuf::from(absolute_path)])?;
        return Ok(CallToolResult::success(vec![Content::text(format!(
            "Cleared {deleted} file and enqueued {rescans} daemon rescan target(s): {absolute_path}"
        ))]));
    }

    // Batched delete with a between-batch cancel check. PostgreSQL deletes
    // are atomic per statement, so we commit each batch's transaction
    // before checking shutdown. Using `ctid` instead of `id` lets the
    // planner pick a sequential scan even when the FK index would
    // otherwise force a row-at-a-time delete.
    let mut total_chunks: i64 = 0;
    loop {
        if ctx.lifecycle().is_stopping() {
            warn!(
                tool = "reindex",
                deleted_chunks = total_chunks,
                "reindex cancelled mid-DELETE: daemon shutting down"
            );
            return Err(McpError::internal_error(
                format!("Reindex cancelled after deleting {total_chunks} chunks (daemon stopping)"),
                None,
            ));
        }
        let res = sqlx::query(
            "DELETE FROM file_chunks WHERE ctid IN \
             (SELECT ctid FROM file_chunks LIMIT $1)",
        )
        .bind(REINDEX_DELETE_BATCH)
        .execute(pool)
        .await
        .map_err(|e| {
            error!(tool = "reindex", error = %e, "Failed to delete chunks batch");
            McpError::internal_error(format!("Failed to delete chunks: {}", e), None)
        })?;
        let affected = res.rows_affected() as i64;
        total_chunks += affected;
        if affected == 0 {
            break;
        }
    }

    if ctx.lifecycle().is_stopping() {
        return Err(McpError::internal_error(
            "Reindex cancelled before deleting files (daemon stopping)",
            None,
        ));
    }

    let files_res = sqlx::query("DELETE FROM indexed_files")
        .execute(pool)
        .await
        .map_err(|e| {
            error!(tool = "reindex", error = %e, "Failed to clear files");
            McpError::internal_error(format!("Failed to clear files: {}", e), None)
        })?;
    let total_files = files_res.rows_affected();

    // Full reindex also invalidates git-derived state, preserving the original
    // CLI contract while keeping the mutation daemon-owned.
    sqlx::query("DELETE FROM git_commit_chunks")
        .execute(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("git chunk clear failed: {e}"), None))?;
    sqlx::query("DELETE FROM git_commits")
        .execute(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("git commit clear failed: {e}"), None))?;
    sqlx::query("DELETE FROM pgmcp_metadata WHERE key LIKE 'git_last_commit:%'")
        .execute(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("git watermark clear failed: {e}"), None))?;
    let rescans = enqueue_rescans(ctx, workspace_rescan_targets(ctx))?;

    ctx.log_broadcaster().log(
        LoggingLevel::Info,
        "pgmcp::reindex",
        serde_json::json!({
            "message": "Index cleared via reindex tool",
            "deleted_chunks": total_chunks,
            "deleted_files": total_files,
        }),
    );

    debug!(
        tool = "reindex",
        deleted_chunks = total_chunks,
        deleted_files = total_files,
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );

    Ok(CallToolResult::success(vec![Content::text(format!(
        "Index cleared ({total_chunks} chunks, {total_files} files); enqueued {rescans} daemon rescan target(s)."
    ))]))
}

fn workspace_rescan_targets(ctx: &SystemContext) -> Vec<PathBuf> {
    crate::indexer::scanner::effective_workspace_paths(
        &ctx.config().load(),
        &crate::indexer::scanner::SyntheticRoots::from_home(),
    )
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

fn enqueue_rescans(ctx: &SystemContext, targets: Vec<PathBuf>) -> Result<usize, McpError> {
    let sender = ctx.watcher_commands().ok_or_else(|| {
        McpError::internal_error("daemon indexer command channel is unavailable", None)
    })?;
    let mut enqueued = 0;
    for path in targets {
        sender
            .try_send(crate::indexer::config_watcher::WatcherCommand::Rescan(path))
            .map_err(|e| {
                McpError::internal_error(format!("failed to enqueue rescan: {e}"), None)
            })?;
        enqueued += 1;
    }
    Ok(enqueued)
}
