//! MCP adapter for the canonical libcpg-backed code analysis.

use std::sync::atomic::Ordering;

use futures::FutureExt;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;

use crate::context::SystemContext;
use crate::mcp::server::AnalyzeCodeParams;
use crate::mcp::tools::sota_helpers::json_result;

pub async fn tool_analyze_code(
    ctx: &SystemContext,
    params: AnalyzeCodeParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "analyze_code", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let (report, _) = execute_or_enqueue(ctx, params).await?;
    json_result(&report)
}

/// Execute bounded/snapshot-only requests inline and queue every project-wide
/// classic analysis. The boolean is true for the queued response so REST can
/// return HTTP 202 while MCP uses the same JSON envelope.
pub async fn execute_or_enqueue(
    ctx: &SystemContext,
    params: AnalyzeCodeParams,
) -> Result<(serde_json::Value, bool), McpError> {
    let analyses = crate::cpg::analysis::normalized_analysis_names(params.analyses.as_deref())?;
    let project_wide_classic = params.file_path.is_none()
        && analyses.iter().any(|analysis| {
            matches!(
                analysis.as_str(),
                "scc" | "recursion" | "time_complexity" | "space_complexity"
            )
        });
    if !project_wide_classic {
        return crate::cpg::analysis::analyze_code(ctx, params)
            .await
            .map(|report| (report, false));
    }

    let pool = crate::mcp::tools::sota_helpers::pool_or_err(ctx)?;
    let project_id =
        crate::mcp::tools::sota_helpers::project_id_or_err(ctx, &params.project).await?;
    let request = serde_json::to_value(&params).map_err(|e| {
        McpError::internal_error(format!("serialize analyze_code request: {e}"), None)
    })?;
    let (task_id, cancel) = ctx.task_store().create_task("analyze_code");
    let run_id = match crate::analysis::store::create_code_run(
        pool, project_id, &task_id, &analyses, request,
    )
    .await
    {
        Ok(run_id) => run_id,
        Err(error) => {
            ctx.task_store()
                .fail_task(&task_id, "failed to persist analysis task");
            return Err(McpError::internal_error(
                format!("create code analysis run: {error}"),
                None,
            ));
        }
    };

    spawn_code_analysis_worker(ctx.clone(), run_id, task_id.clone(), params, cancel);

    Ok((
        serde_json::json!({
            "run_id": run_id,
            "taskId": task_id,
            "status": "queued",
            "pollIntervalMs": 1000,
            "execution": "background",
            "resultVia": "tasks/get_result",
            "source_mutations": false
        }),
        true,
    ))
}

pub(crate) fn spawn_code_analysis_worker(
    worker_ctx: SystemContext,
    run_id: uuid::Uuid,
    worker_task_id: String,
    params: AnalyzeCodeParams,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    tokio::spawn(async move {
        let guarded = std::panic::AssertUnwindSafe(async {
            let Some(worker_pool) = worker_ctx.db().pool() else {
                worker_ctx
                    .task_store()
                    .fail_task(&worker_task_id, "analysis requires PostgreSQL");
                return;
            };
            match crate::analysis::store::start_run(worker_pool, run_id).await {
                Ok(true) => {}
                Ok(false) => {
                    // Cancellation or another dispatcher won the durable claim.
                    // Do not execute an unclaimed duplicate.
                    return;
                }
                Err(error) => {
                    // Preserve the queued row so the durable dispatcher can
                    // retry after a transient database outage.
                    worker_ctx.task_store().update_progress(
                        &worker_task_id,
                        "Waiting to retry durable analysis claim",
                    );
                    tracing::error!(
                        run_id = %run_id,
                        task_id = %worker_task_id,
                        error = %error,
                        "could not claim queued code analysis; dispatcher will retry"
                    );
                    return;
                }
            }
            worker_ctx
                .task_store()
                .update_progress(&worker_task_id, "Analyzing indexed project files");
            let analysis_project = params.project.clone();
            let requested_analyses = params.analyses.clone();
            let outcome = crate::cpg::analysis::analyze_code_controlled(
                &worker_ctx,
                params,
                Some(crate::cpg::analysis::AnalysisJobControl {
                    run_id,
                    task_id: worker_task_id.clone(),
                    cancel: cancel.clone(),
                }),
            )
            .await;
            match outcome {
                Ok(report) if !cancel.load(Ordering::Acquire) => {
                    match crate::analysis::store::finish_code_run(worker_pool, run_id, &report)
                        .await
                    {
                        Ok(true) => worker_ctx
                            .task_store()
                            .complete_task(&worker_task_id, report),
                        Ok(false) => {
                            // A concurrent cancellation won the durable state race.
                            worker_ctx.task_store().cancel_task(&worker_task_id);
                        }
                        Err(error) => {
                            let message = format!("persist code analysis result: {error}");
                            let _ = crate::analysis::store::finish_run(
                                worker_pool,
                                run_id,
                                "failed",
                                Some(&message),
                            )
                            .await;
                            worker_ctx.task_store().fail_task(&worker_task_id, &message);
                        }
                    }
                }
                Ok(_) => {
                    let _ = crate::analysis::store::cancel_run(worker_pool, run_id).await;
                }
                Err(_) if cancel.load(Ordering::Acquire) => {
                    let _ = crate::analysis::store::cancel_run(worker_pool, run_id).await;
                    worker_ctx.task_store().cancel_task(&worker_task_id);
                }
                Err(error) => {
                    let message = error.to_string();
                    let _ = crate::analysis::store::finish_run(
                        worker_pool,
                        run_id,
                        "failed",
                        Some(&message),
                    )
                    .await;
                    worker_ctx.task_store().fail_task(&worker_task_id, &message);
                    tracing::error!(
                        run_id = %run_id,
                        task_id = %worker_task_id,
                        project = %analysis_project,
                        analyses = ?requested_analyses,
                        error = %message,
                        "classic code analysis failed"
                    );
                }
            }
        })
        .catch_unwind()
        .await;
        if guarded.is_err() {
            let message = "code analysis worker panicked";
            if let Some(pool) = worker_ctx.db().pool() {
                let _ =
                    crate::analysis::store::finish_run(pool, run_id, "failed", Some(message)).await;
            }
            worker_ctx.task_store().fail_task(&worker_task_id, message);
            tracing::error!(
                run_id = %run_id,
                task_id = %worker_task_id,
                "code analysis worker panicked; durable run marked failed"
            );
        }
    });
}
