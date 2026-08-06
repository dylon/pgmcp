//! `tool_reindex` — MCP tool body, extracted from `super::super::server`.
//!
//! Every invocation registers a daemon task and returns its `taskId`
//! immediately. The worker serializes destructive phases, deletes parent rows
//! in bounded timeout-lifted batches, and uses tracked watcher acknowledgements
//! so `Completed` means every submitted file has finished indexing.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::context::SystemContext;
use crate::mcp::server::*;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, Content, LoggingLevel, Task};

/// Number of `file_chunks` rows deleted per inner batch. Each batch
/// commits independently so a daemon shutdown / cancellation mid-reindex
/// surfaces between batches rather than at the end of a multi-minute
/// `DELETE`. 10k keeps each batch under a second on commodity hardware
/// against the production schema (`(file_id, chunk_index)` index).
const REINDEX_DELETE_BATCH: i64 = 10_000;
/// Number of parent file rows deleted in one transaction. Parent deletion
/// cascades into chunks, symbols, references, metrics, and graph edges, so a
/// deliberately small batch keeps every transaction bounded even for projects
/// with hundreds of thousands of dependent rows.
const REINDEX_FILE_BATCH: i64 = 100;
const REINDEX_LANGUAGE_MAX_LEN: usize = 64;

#[derive(Debug)]
enum ReindexTarget {
    Full,
    Project(String),
    File(String),
    Language(String),
}

impl ReindexTarget {
    fn description(&self) -> String {
        match self {
            Self::Full => "all workspaces".to_string(),
            Self::Project(project) => format!("project `{project}`"),
            Self::File(file) => format!("file `{file}`"),
            Self::Language(language) => format!("language `{language}`"),
        }
    }
}

#[derive(Debug)]
enum FileDeleteFilter {
    All,
    Project(i32),
    File(i64),
    Language(String),
}

#[derive(Clone, Copy)]
enum CtidDeleteTable {
    GitCommitChunks,
    GitCommits,
}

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
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let task = enqueue_reindex(ctx, params)?;
    Ok(CallToolResult::success(vec![Content::text(
        serde_json::json!({
            "taskId": task.task_id,
            "status": "working",
            "pollIntervalMs": task.poll_interval,
        })
        .to_string(),
    )]))
}

/// Validate a request, register it in the daemon's MCP task store, and spawn
/// the daemon-owned worker. All transports call this same entry point.
pub fn enqueue_reindex(ctx: &SystemContext, params: ReindexParams) -> Result<Task, McpError> {
    let language = normalize_reindex_language(params.language)?;
    let project = params
        .project
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let file = params
        .file
        .map(|v| v.trim().to_string())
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
    let target = match (project, file, language) {
        (Some(project), None, None) => ReindexTarget::Project(project),
        (None, Some(file), None) => ReindexTarget::File(file),
        (None, None, Some(language)) => ReindexTarget::Language(language),
        (None, None, None) => ReindexTarget::Full,
        _ => unreachable!("selector cardinality was checked above"),
    };
    let description = target.description();
    let (task_id, cancel_flag) = ctx.task_store().create_task("reindex");
    let task = ctx
        .task_store()
        .get_task(&task_id)
        .expect("task was inserted immediately before lookup");
    let worker_ctx = ctx.clone();
    tokio::spawn(async move {
        let start = Instant::now();
        worker_ctx
            .task_store()
            .update_progress(&task_id, &format!("Queued: {description}"));
        worker_ctx.log_broadcaster().log(
            LoggingLevel::Info,
            "pgmcp::reindex",
            serde_json::json!({
                "message": "Reindex task queued",
                "taskId": task_id,
                "target": description,
            }),
        );
        match run_reindex_task(&worker_ctx, &task_id, &cancel_flag, target).await {
            Ok(mut result) => {
                result["taskId"] = serde_json::json!(task_id);
                result["durationMs"] = serde_json::json!(start.elapsed().as_millis() as u64);
                worker_ctx.task_store().complete_task(&task_id, result);
            }
            Err(error) => {
                tracing::error!(tool = "reindex", task_id, error, "Reindex task failed");
                worker_ctx.task_store().fail_task(&task_id, &error);
            }
        }
    });
    Ok(task)
}

async fn run_reindex_task(
    ctx: &SystemContext,
    task_id: &str,
    cancel_flag: &Arc<AtomicBool>,
    target: ReindexTarget,
) -> Result<serde_json::Value, String> {
    // Queue rather than reject concurrent requests. The task remains visible
    // and cancellable while it waits for the one daemon-owned mutation slot.
    let _guard = loop {
        check_reindex_cancel(ctx, cancel_flag)?;
        match ctx.reindex_lock().try_lock() {
            Ok(guard) => break guard,
            Err(_) => {
                ctx.task_store()
                    .update_progress(task_id, "Queued behind another reindex task");
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    };
    check_reindex_cancel(ctx, cancel_flag)?;
    let pool = ctx
        .db()
        .pool()
        .ok_or_else(|| "daemon database pool is unavailable".to_string())?;

    match target {
        ReindexTarget::Project(project) => {
            ctx.task_store()
                .update_progress(task_id, &format!("Resolving project `{project}`"));
            let rows = sqlx::query_as::<_, (i32, String)>(
                "SELECT id, path FROM projects WHERE name = $1 OR path = $1 ORDER BY id LIMIT 2",
            )
            .bind(&project)
            .fetch_all(pool)
            .await
            .map_err(|e| format!("project lookup failed: {e}"))?;
            let [(project_id, project_path)] = rows.as_slice() else {
                return Err(if rows.is_empty() {
                    format!("project not found: {project}")
                } else {
                    format!("project target is ambiguous: {project}; use an absolute path")
                });
            };
            let deleted = delete_files_batched(
                ctx,
                task_id,
                cancel_flag,
                FileDeleteFilter::Project(*project_id),
            )
            .await?;
            check_reindex_cancel(ctx, cancel_flag)?;
            let rescans =
                run_tracked_rescans(ctx, task_id, cancel_flag, vec![PathBuf::from(project_path)])
                    .await?;
            Ok(serde_json::json!({
                "target": {"kind": "project", "value": project},
                "deletedFiles": deleted,
                "rescans": rescans,
            }))
        }
        ReindexTarget::File(file) => {
            ctx.task_store()
                .update_progress(task_id, &format!("Resolving file `{file}`"));
            let suffix = format!("%/{}", file.trim_start_matches('/'));
            let rows = sqlx::query_as::<_, (i64, String)>(
                "SELECT id, path FROM indexed_files \
                 WHERE path = $1 OR relative_path = $1 OR path LIKE $2 \
                 ORDER BY CASE WHEN path = $1 THEN 0 WHEN relative_path = $1 THEN 1 ELSE 2 END, length(path) \
                 LIMIT 2",
            )
            .bind(&file)
            .bind(suffix)
            .fetch_all(pool)
            .await
            .map_err(|e| format!("file lookup failed: {e}"))?;
            let [(file_id, absolute_path)] = rows.as_slice() else {
                return Err(if rows.is_empty() {
                    format!("indexed file not found: {file}")
                } else {
                    format!("file target is ambiguous: {file}; use an absolute path")
                });
            };
            let deleted =
                delete_files_batched(ctx, task_id, cancel_flag, FileDeleteFilter::File(*file_id))
                    .await?;
            check_reindex_cancel(ctx, cancel_flag)?;
            let rescans = run_tracked_rescans(
                ctx,
                task_id,
                cancel_flag,
                vec![PathBuf::from(absolute_path)],
            )
            .await?;
            Ok(serde_json::json!({
                "target": {"kind": "file", "value": absolute_path},
                "deletedFiles": deleted,
                "rescans": rescans,
            }))
        }
        ReindexTarget::Language(language) => {
            let deleted = delete_files_batched(
                ctx,
                task_id,
                cancel_flag,
                FileDeleteFilter::Language(language.clone()),
            )
            .await?;
            check_reindex_cancel(ctx, cancel_flag)?;
            let rescans =
                run_tracked_rescans(ctx, task_id, cancel_flag, workspace_rescan_targets(ctx))
                    .await?;
            Ok(serde_json::json!({
                "target": {"kind": "language", "value": language},
                "deletedFiles": deleted,
                "rescans": rescans,
            }))
        }
        ReindexTarget::Full => {
            let deleted =
                delete_files_batched(ctx, task_id, cancel_flag, FileDeleteFilter::All).await?;
            ctx.task_store()
                .update_progress(task_id, "Clearing git-derived index state");
            let deleted_git_chunks = delete_ctid_batched(
                ctx,
                cancel_flag,
                CtidDeleteTable::GitCommitChunks,
                REINDEX_DELETE_BATCH,
            )
            .await?;
            let deleted_git_commits = delete_ctid_batched(
                ctx,
                cancel_flag,
                CtidDeleteTable::GitCommits,
                REINDEX_FILE_BATCH,
            )
            .await?;
            let mut tx = crate::db::pool::begin_heavy(pool, "5min", "reindex-watermarks")
                .await
                .map_err(|e| format!("git watermark transaction failed: {e}"))?;
            sqlx::query("DELETE FROM pgmcp_metadata WHERE key LIKE 'git_last_commit:%'")
                .execute(&mut *tx)
                .await
                .map_err(|e| format!("git watermark clear failed: {e}"))?;
            tx.commit()
                .await
                .map_err(|e| format!("git watermark commit failed: {e}"))?;
            check_reindex_cancel(ctx, cancel_flag)?;
            let rescans =
                run_tracked_rescans(ctx, task_id, cancel_flag, workspace_rescan_targets(ctx))
                    .await?;
            Ok(serde_json::json!({
                "target": {"kind": "full"},
                "deletedFiles": deleted,
                "deletedGitChunks": deleted_git_chunks,
                "deletedGitCommits": deleted_git_commits,
                "rescans": rescans,
            }))
        }
    }
}

fn check_reindex_cancel(ctx: &SystemContext, cancel_flag: &AtomicBool) -> Result<(), String> {
    if cancel_flag.load(Ordering::Acquire) {
        return Err("Reindex cancelled by client".to_string());
    }
    if ctx.lifecycle().is_stopping() {
        return Err("Reindex cancelled because the daemon is stopping".to_string());
    }
    Ok(())
}

async fn delete_files_batched(
    ctx: &SystemContext,
    task_id: &str,
    cancel_flag: &AtomicBool,
    filter: FileDeleteFilter,
) -> Result<u64, String> {
    let pool = ctx
        .db()
        .pool()
        .ok_or_else(|| "daemon database pool is unavailable".to_string())?;
    // Snapshot the high-water mark. Rows created by a concurrent scanner after
    // this task starts contain freshly extracted content and must survive; the
    // bound also guarantees termination under continuous indexing.
    let max_id = match &filter {
        FileDeleteFilter::All => {
            sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(id) FROM indexed_files")
                .fetch_one(pool)
                .await
        }
        FileDeleteFilter::Project(project_id) => {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT MAX(id) FROM indexed_files WHERE project_id = $1",
            )
            .bind(project_id)
            .fetch_one(pool)
            .await
        }
        FileDeleteFilter::File(file_id) => {
            sqlx::query_scalar::<_, Option<i64>>("SELECT MAX(id) FROM indexed_files WHERE id = $1")
                .bind(file_id)
                .fetch_one(pool)
                .await
        }
        FileDeleteFilter::Language(language) => {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT MAX(id) FROM indexed_files WHERE language = $1",
            )
            .bind(language)
            .fetch_one(pool)
            .await
        }
    }
    .map_err(|e| format!("reindex high-water lookup failed: {e}"))?
    .unwrap_or(0);

    let mut total = 0u64;
    loop {
        check_reindex_cancel(ctx, cancel_flag)?;
        let mut tx = crate::db::pool::begin_heavy(pool, "5min", "reindex-files")
            .await
            .map_err(|e| format!("reindex batch transaction failed: {e}"))?;
        let affected = match &filter {
            FileDeleteFilter::All => sqlx::query(
                "DELETE FROM indexed_files WHERE id IN \
                 (SELECT id FROM indexed_files WHERE id <= $1 ORDER BY id LIMIT $2)",
            )
            .bind(max_id)
            .bind(REINDEX_FILE_BATCH)
            .execute(&mut *tx)
            .await,
            FileDeleteFilter::Project(project_id) => sqlx::query(
                "DELETE FROM indexed_files WHERE id IN \
                 (SELECT id FROM indexed_files WHERE project_id = $1 AND id <= $2 ORDER BY id LIMIT $3)",
            )
            .bind(project_id)
            .bind(max_id)
            .bind(REINDEX_FILE_BATCH)
            .execute(&mut *tx)
            .await,
            FileDeleteFilter::File(file_id) => sqlx::query(
                "DELETE FROM indexed_files WHERE id = $1 AND id <= $2",
            )
            .bind(file_id)
            .bind(max_id)
            .execute(&mut *tx)
            .await,
            FileDeleteFilter::Language(language) => sqlx::query(
                "DELETE FROM indexed_files WHERE id IN \
                 (SELECT id FROM indexed_files WHERE language = $1 AND id <= $2 ORDER BY id LIMIT $3)",
            )
            .bind(language)
            .bind(max_id)
            .bind(REINDEX_FILE_BATCH)
            .execute(&mut *tx)
            .await,
        }
        .map_err(|e| format!("reindex file batch failed: {e}"))?
        .rows_affected();
        tx.commit()
            .await
            .map_err(|e| format!("reindex file batch commit failed: {e}"))?;
        total += affected;
        ctx.task_store()
            .update_progress(task_id, &format!("Cleared {total} indexed file(s)"));
        if affected == 0 {
            return Ok(total);
        }
    }
}

async fn delete_ctid_batched(
    ctx: &SystemContext,
    cancel_flag: &AtomicBool,
    table: CtidDeleteTable,
    batch_size: i64,
) -> Result<u64, String> {
    let pool = ctx
        .db()
        .pool()
        .ok_or_else(|| "daemon database pool is unavailable".to_string())?;
    let mut total = 0u64;
    loop {
        check_reindex_cancel(ctx, cancel_flag)?;
        let mut tx = crate::db::pool::begin_heavy(pool, "5min", "reindex-git")
            .await
            .map_err(|e| format!("git reindex transaction failed: {e}"))?;
        let query = match table {
            CtidDeleteTable::GitCommitChunks => {
                "DELETE FROM git_commit_chunks WHERE ctid IN \
                 (SELECT ctid FROM git_commit_chunks LIMIT $1)"
            }
            CtidDeleteTable::GitCommits => {
                "DELETE FROM git_commits WHERE ctid IN \
                 (SELECT ctid FROM git_commits LIMIT $1)"
            }
        };
        let affected = sqlx::query(query)
            .bind(batch_size)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("git reindex batch failed: {e}"))?
            .rows_affected();
        tx.commit()
            .await
            .map_err(|e| format!("git reindex batch commit failed: {e}"))?;
        total += affected;
        if affected == 0 {
            return Ok(total);
        }
    }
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

async fn run_tracked_rescans(
    ctx: &SystemContext,
    task_id: &str,
    cancel_flag: &AtomicBool,
    targets: Vec<PathBuf>,
) -> Result<Vec<serde_json::Value>, String> {
    let sender = ctx
        .watcher_commands()
        .ok_or_else(|| "daemon indexer command channel is unavailable".to_string())?;
    let target_count = targets.len();
    let mut results = Vec::with_capacity(target_count);
    for (index, path) in targets.into_iter().enumerate() {
        check_reindex_cancel(ctx, cancel_flag)?;
        ctx.task_store().update_progress(
            task_id,
            &format!(
                "Rescanning {} ({}/{target_count})",
                path.display(),
                index + 1
            ),
        );
        let (completion_tx, completion_rx) = crossbeam_channel::bounded(1);
        let mut command = crate::indexer::config_watcher::WatcherCommand::RescanTracked {
            path: path.clone(),
            completion: completion_tx,
        };
        loop {
            check_reindex_cancel(ctx, cancel_flag)?;
            match sender.try_send(command) {
                Ok(()) => break,
                Err(crossbeam_channel::TrySendError::Full(returned)) => {
                    command = returned;
                    ctx.task_store()
                        .update_progress(task_id, "Waiting for the daemon rescan queue");
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                    return Err("daemon indexer command channel disconnected".to_string());
                }
            }
        }

        // Once per-file work is in flight, cancellation is cooperative: drain
        // every acknowledgement before releasing the reindex lock so a
        // following task cannot delete parents underneath earlier GPU workers.
        let mut cancelled_while_running = false;
        let completion = loop {
            match completion_rx.try_recv() {
                Ok(completion) => break completion,
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    cancelled_while_running |= cancel_flag.load(Ordering::Acquire);
                    if ctx.lifecycle().is_stopping() {
                        return Err("daemon stopped before tracked rescan completed".to_string());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    return Err("tracked rescan completion channel disconnected".to_string());
                }
            }
        };
        if cancelled_while_running {
            return Err("Reindex cancelled by client after in-flight indexing drained".to_string());
        }
        if !completion.walk_ok {
            return Err(format!(
                "workspace walk failed for {}",
                completion.path.display()
            ));
        }
        if completion.completed != completion.submitted {
            return Err(format!(
                "tracked rescan acknowledgement mismatch for {}: submitted {}, completed {}",
                completion.path.display(),
                completion.submitted,
                completion.completed
            ));
        }
        if completion.failed > 0 || completion.bounded_skipped > 0 {
            let failed_paths: Vec<String> = completion
                .failed_paths
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            return Err(format!(
                "tracked rescan incomplete for {}: {} worker failure(s), {} bounded-failure skip(s); failed paths: {}",
                completion.path.display(),
                completion.failed,
                completion.bounded_skipped,
                failed_paths.join(", ")
            ));
        }
        results.push(serde_json::json!({
            "path": completion.path,
            "totalScanned": completion.total_scanned,
            "submitted": completion.submitted,
            "completed": completion.completed,
            "failed": completion.failed,
            "boundedSkipped": completion.bounded_skipped,
        }));
    }
    Ok(results)
}
