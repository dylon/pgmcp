//! MCP adapters for durable semantic-analysis snapshots.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, Content};

use crate::analysis::model::AnalysisRequest;
use crate::config::{ProjectAnalysisOverride, ProjectOverride};
use crate::context::SystemContext;
use crate::mcp::server::{
    AnalysisCancelParams, AnalysisRefreshParams, AnalysisStatusParams,
    BehavioralEquivalenceHarnessParams, CampaignAuditParams,
};
use crate::mcp::tools::sota_helpers::{pool_or_err, project_id_or_err};

fn result(value: serde_json::Value) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![Content::text(
        value.to_string(),
    )]))
}

pub async fn tool_analysis_refresh(
    ctx: &SystemContext,
    params: AnalysisRefreshParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    result(enqueue_analysis_refresh(ctx, params).await?)
}

pub async fn enqueue_analysis_refresh(
    ctx: &SystemContext,
    params: AnalysisRefreshParams,
) -> Result<serde_json::Value, McpError> {
    let pool = pool_or_err(ctx)?;
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let project_root: String = sqlx::query_scalar("SELECT path FROM projects WHERE id=$1")
        .bind(project_id)
        .fetch_one(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("project path query failed: {e}"), None))?;
    let loaded_project = ProjectOverride::load(std::path::Path::new(&project_root));
    let project_config = loaded_project
        .as_ref()
        .and_then(|config| config.analysis.clone())
        .unwrap_or_default();
    let loaded_global = ctx.config().load();
    let global = loaded_global.analysis.clone();
    let mut source_exclude_patterns = loaded_global.indexer.exclude_patterns.clone();
    if let Some(patterns) = loaded_project
        .as_ref()
        .and_then(|config| config.indexer.as_ref())
        .and_then(|indexer| indexer.exclude_patterns.as_ref())
    {
        source_exclude_patterns.extend(patterns.iter().cloned());
    }
    if !global.enabled {
        return Err(McpError::invalid_params(
            "semantic analysis is disabled by [analysis].enabled",
            None,
        ));
    }
    let configured_mode = project_config.execution_mode.as_str();
    let requested_mode = params.execution_mode.as_deref().unwrap_or(configured_mode);
    validate_mode(requested_mode)?;
    if let Some(analyses) = &params.analyses {
        for analysis in analyses {
            let canonical = crate::analysis::engine::canonical_analysis(analysis);
            if !matches!(
                canonical,
                "typed_interprocedural_scc"
                    | "recursive_ownership_drop_glue"
                    | "stack_risk"
                    | "generated_code_provenance"
                    | "traversal_complexity_memory_slope"
                    | "representation_escape"
                    | "consensus_impact"
            ) {
                if matches!(
                    canonical,
                    "behavioral_equivalence" | "campaign_stale_artifacts"
                ) {
                    return Err(McpError::invalid_params(
                        format!(
                            "'{analysis}' is on-demand; use behavioral_equivalence_harness or campaign_audit"
                        ),
                        None,
                    ));
                }
                return Err(McpError::invalid_params(
                    format!("unknown semantic analysis '{analysis}'"),
                    None,
                ));
            }
        }
    }
    if mode_rank(requested_mode) > mode_rank(configured_mode) {
        return Err(McpError::invalid_params(
            format!(
                "execution mode '{requested_mode}' exceeds project-configured '{configured_mode}'; opt in under [analysis] in .pgmcp.toml"
            ),
            None,
        ));
    }
    let mut request = AnalysisRequest {
        project: params.project.clone(),
        profiles: params.profiles.unwrap_or_default(),
        analyses: params.analyses.unwrap_or_default(),
        execution_mode: requested_mode.to_string(),
    };
    request.profiles.sort();
    request.profiles.dedup();
    request.analyses = request
        .analyses
        .iter()
        .map(|analysis| crate::analysis::engine::canonical_analysis(analysis).to_string())
        .collect();
    request.analyses.sort();
    request.analyses.dedup();
    let (candidate_task_id, cancel) = ctx.task_store().create_task("analysis_refresh");
    let enqueued =
        crate::analysis::store::create_or_reuse_run(pool, project_id, &candidate_task_id, &request)
            .await
            .map_err(|e| McpError::internal_error(format!("create analysis run: {e}"), None))?;
    let run_id = enqueued.id;
    let task_id = enqueued.task_id.clone();
    let response_mode = request.execution_mode.clone();
    if enqueued.created {
        spawn_analysis_refresh_worker(
            ctx.clone(),
            run_id,
            project_id,
            std::path::PathBuf::from(project_root),
            request,
            global,
            project_config,
            source_exclude_patterns,
            task_id.clone(),
            cancel,
        );
    } else {
        ctx.task_store().cancel_task(&candidate_task_id);
    }
    Ok(serde_json::json!({
        "run_id": run_id,
        "taskId": task_id,
        "status": enqueued.status,
        "coalesced": !enqueued.created,
        "pollIntervalMs": 1000,
        "execution_mode": response_mode,
        "source_mutations": false
    }))
}

fn spawn_analysis_refresh_worker(
    worker_ctx: SystemContext,
    run_id: uuid::Uuid,
    project_id: i32,
    project_root: std::path::PathBuf,
    request: AnalysisRequest,
    global: crate::config::AnalysisConfig,
    project_config: ProjectAnalysisOverride,
    source_exclude_patterns: Vec<String>,
    worker_task_id: String,
    cancel: Arc<std::sync::atomic::AtomicBool>,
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
                    // Cancellation or another dispatcher won the durable
                    // claim. Never execute a duplicate request.
                    return;
                }
                Err(error) => {
                    // The row remains queued. The durable dispatcher will
                    // retry it after the database recovers.
                    worker_ctx.task_store().update_progress(
                        &worker_task_id,
                        "Waiting to retry durable analysis claim",
                    );
                    tracing::error!(
                        run_id = %run_id,
                        task_id = %worker_task_id,
                        error = %error,
                        "could not claim queued semantic analysis; dispatcher will retry"
                    );
                    return;
                }
            }
            worker_ctx
                .task_store()
                .update_progress(&worker_task_id, "Queued for a consistent index generation");
            let _ = crate::analysis::store::update_progress(
                worker_pool,
                run_id,
                serde_json::json!({"phase":"waiting_for_index_lock"}),
            )
            .await;
            let outcome = match crate::analysis::acquire_cancellable_reindex_lock(
                Arc::clone(worker_ctx.reindex_lock()),
                Arc::clone(&cancel),
            )
            .await
            {
                Ok(_guard) => {
                    worker_ctx
                        .task_store()
                        .update_progress(&worker_task_id, "Refreshing parser facts");
                    let _ = crate::analysis::store::update_progress(
                        worker_pool,
                        run_id,
                        serde_json::json!({"phase":"extracting_symbols"}),
                    )
                    .await;
                    // Generic-language semantic snapshots are derived from the
                    // durable parser/resolver graph. Refresh it inside the same
                    // index-generation lock, then let `analysis::refresh`
                    // verify each file's extraction hash before publication.
                    crate::cron::symbol_extraction::run_symbol_extraction_for_project(
                        worker_ctx.db().as_ref(),
                        worker_ctx.stats(),
                        &request.project,
                    )
                    .await;
                    worker_ctx
                        .task_store()
                        .update_progress(&worker_task_id, "Extracting semantic facts");
                    let _ = crate::analysis::store::update_progress(
                        worker_pool,
                        run_id,
                        serde_json::json!({"phase":"extracting"}),
                    )
                    .await;
                    crate::analysis::refresh(
                        worker_pool,
                        run_id,
                        project_id,
                        &project_root,
                        &request,
                        &global,
                        &project_config,
                        &source_exclude_patterns,
                        Arc::clone(&cancel),
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            match outcome {
                Ok(snapshot_ids) => {
                    let value = serde_json::json!({"run_id":run_id,"snapshot_ids":snapshot_ids});
                    worker_ctx
                        .task_store()
                        .complete_task(&worker_task_id, value);
                }
                Err(error) if cancel.load(Ordering::Acquire) => {
                    let _ = crate::analysis::store::finish_run(
                        worker_pool,
                        run_id,
                        "cancelled",
                        Some(&error),
                    )
                    .await;
                    worker_ctx.task_store().cancel_task(&worker_task_id);
                }
                Err(error) => {
                    let _ = crate::analysis::store::finish_run(
                        worker_pool,
                        run_id,
                        "failed",
                        Some(&error),
                    )
                    .await;
                    worker_ctx.task_store().fail_task(&worker_task_id, &error);
                    tracing::error!(
                        run_id = %run_id,
                        task_id = %worker_task_id,
                        project = %request.project,
                        profiles = ?request.profiles,
                        analyses = ?request.analyses,
                        execution_mode = %request.execution_mode,
                        error = %error,
                        "semantic analysis refresh failed"
                    );
                }
            }
        })
        .catch_unwind()
        .await;
        if guarded.is_err() {
            let message = "semantic analysis worker panicked";
            if let Some(pool) = worker_ctx.db().pool() {
                let _ =
                    crate::analysis::store::finish_run(pool, run_id, "failed", Some(message)).await;
            }
            worker_ctx.task_store().fail_task(&worker_task_id, message);
            tracing::error!(
                run_id = %run_id,
                task_id = %worker_task_id,
                "semantic analysis worker panicked; durable run marked failed"
            );
        }
    });
}

/// Continuously dispatch PostgreSQL-backed analysis requests. The first poll is
/// immediate, while subsequent polls recover from transient database errors or
/// claim failures without delaying listener startup or requiring a restart.
pub fn spawn_analysis_queue_dispatcher(
    ctx: SystemContext,
    shutdown: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {
                    match resume_pending_analysis_runs(&ctx).await {
                        Ok(resumed) if resumed > 0 => {
                            tracing::info!(resumed, "dispatched durable analysis requests");
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::error!(
                                %error,
                                "durable analysis queue dispatch failed; retrying automatically"
                            );
                        }
                    }
                }
            }
        }
    })
}

/// Rehydrate and dispatch PostgreSQL-backed analysis requests left queued by a
/// previous daemon process. The queue dispatcher calls this repeatedly, and
/// each worker atomically claims its row before performing any analysis.
pub async fn resume_pending_analysis_runs(ctx: &SystemContext) -> Result<usize, String> {
    let pool = ctx
        .db()
        .pool()
        .ok_or_else(|| "analysis recovery requires PostgreSQL".to_string())?;
    let runs = crate::analysis::store::pending_runs(pool)
        .await
        .map_err(|error| format!("read durable analysis queue: {error}"))?;
    let mut dispatched = 0usize;
    for run in runs {
        let tool_name = match run.run_kind.as_str() {
            "semantic_refresh" => "analysis_refresh",
            "classic_code_analysis" => "analyze_code",
            other => {
                fail_recovered_run(
                    ctx,
                    pool,
                    &run,
                    &format!("unknown analysis run kind '{other}'"),
                )
                .await;
                continue;
            }
        };
        let cancel = ctx
            .task_store()
            .restore_working_task(&run.task_id, tool_name, run.created_at);
        match run.run_kind.as_str() {
            "semantic_refresh" => {
                let mut request =
                    match serde_json::from_value::<AnalysisRequest>(run.request.clone()) {
                        Ok(request) => request,
                        Err(error) => {
                            fail_recovered_run(
                                ctx,
                                pool,
                                &run,
                                &format!("invalid durable semantic request: {error}"),
                            )
                            .await;
                            continue;
                        }
                    };
                request.project = run.project.clone();
                let loaded_project = ProjectOverride::load(std::path::Path::new(&run.project_root));
                let project_config = loaded_project
                    .as_ref()
                    .and_then(|config| config.analysis.clone())
                    .unwrap_or_default();
                let loaded_global = ctx.config().load();
                let global = loaded_global.analysis.clone();
                let mut source_exclude_patterns = loaded_global.indexer.exclude_patterns.clone();
                if let Some(patterns) = loaded_project
                    .as_ref()
                    .and_then(|config| config.indexer.as_ref())
                    .and_then(|indexer| indexer.exclude_patterns.as_ref())
                {
                    source_exclude_patterns.extend(patterns.iter().cloned());
                }
                let mode_is_allowed = matches!(request.execution_mode.as_str(), "safe" | "trusted")
                    && mode_rank(&request.execution_mode)
                        <= mode_rank(project_config.execution_mode.as_str());
                if !global.enabled || !mode_is_allowed {
                    let reason = if !global.enabled {
                        "semantic analysis was disabled before the request could resume".to_string()
                    } else {
                        format!(
                            "durable execution mode '{}' exceeds the current project mode '{}'",
                            request.execution_mode, project_config.execution_mode
                        )
                    };
                    fail_recovered_run(ctx, pool, &run, &reason).await;
                    continue;
                }
                spawn_analysis_refresh_worker(
                    ctx.clone(),
                    run.id,
                    run.project_id,
                    std::path::PathBuf::from(&run.project_root),
                    request,
                    global,
                    project_config,
                    source_exclude_patterns,
                    run.task_id.clone(),
                    cancel,
                );
            }
            "classic_code_analysis" => {
                let mut params = match serde_json::from_value::<crate::mcp::server::AnalyzeCodeParams>(
                    run.request.clone(),
                ) {
                    Ok(params) => params,
                    Err(error) => {
                        fail_recovered_run(
                            ctx,
                            pool,
                            &run,
                            &format!("invalid durable classic-analysis request: {error}"),
                        )
                        .await;
                        continue;
                    }
                };
                params.project = run.project.clone();
                super::tool_analyze_code::spawn_code_analysis_worker(
                    ctx.clone(),
                    run.id,
                    run.task_id.clone(),
                    params,
                    cancel,
                );
            }
            _ => unreachable!("run kind validated above"),
        }
        dispatched += 1;
    }
    Ok(dispatched)
}

async fn fail_recovered_run(
    ctx: &SystemContext,
    pool: &sqlx::PgPool,
    run: &crate::analysis::store::PendingAnalysisRun,
    error: &str,
) {
    let _ = crate::analysis::store::finish_run(pool, run.id, "failed", Some(error)).await;
    ctx.task_store().fail_task(&run.task_id, error);
    tracing::error!(run_id = %run.id, task_id = %run.task_id, error, "durable analysis request could not be resumed");
}

pub async fn tool_analysis_status(
    ctx: &SystemContext,
    params: AnalysisStatusParams,
) -> Result<CallToolResult, McpError> {
    let pool = pool_or_err(ctx)?;
    let run_id = params
        .run_id
        .as_deref()
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|e| McpError::invalid_params(format!("invalid run_id: {e}"), None))?;
    let value = match run_id {
        Some(run_id) => {
            validate_run_project(ctx, run_id, params.project.as_deref()).await?;
            crate::analysis::store::run_status_by_id(pool, run_id).await
        }
        None if params.project.is_some() => {
            let project = params.project.as_deref().expect("guarded project");
            let project_id = project_id_or_err(ctx, project).await?;
            crate::analysis::store::run_status(pool, project_id, None).await
        }
        None => crate::analysis::store::recent_run_status(pool).await,
    }
    .map_err(|e| McpError::internal_error(format!("analysis status query failed: {e}"), None))?;
    result(value)
}

pub async fn tool_analysis_cancel(
    ctx: &SystemContext,
    params: AnalysisCancelParams,
) -> Result<CallToolResult, McpError> {
    let pool = pool_or_err(ctx)?;
    let run_id = uuid::Uuid::parse_str(&params.run_id)
        .map_err(|e| McpError::invalid_params(format!("invalid run_id: {e}"), None))?;
    let identity = validate_run_project(ctx, run_id, params.project.as_deref()).await?;
    let task_id = identity.task_id;
    let cancellation_requested = crate::analysis::store::cancel_run(pool, run_id)
        .await
        .map_err(|e| McpError::internal_error(format!("cancel analysis run: {e}"), None))?;
    let task = if cancellation_requested {
        ctx.task_store().cancel_task(&task_id)
    } else {
        ctx.task_store().get_task(&task_id)
    };
    result(serde_json::json!({
        "run_id":run_id,"taskId":task_id,
        "status":if cancellation_requested { "cancelled" } else { "unchanged_terminal" },
        "task_resident":task.is_some(),
        "cancellation_requested":cancellation_requested
    }))
}

async fn validate_run_project(
    ctx: &SystemContext,
    run_id: uuid::Uuid,
    project: Option<&str>,
) -> Result<crate::analysis::store::AnalysisRunIdentity, McpError> {
    let pool = pool_or_err(ctx)?;
    let identity = crate::analysis::store::run_identity(pool, run_id)
        .await
        .map_err(|e| McpError::internal_error(format!("analysis run query failed: {e}"), None))?
        .ok_or_else(|| McpError::invalid_params("analysis run not found", None))?;
    if let Some(project) = project {
        let project_id = project_id_or_err(ctx, project).await?;
        if project_id != identity.project_id {
            return Err(McpError::invalid_params(
                format!(
                    "analysis run {run_id} belongs to project '{}', not '{project}'",
                    identity.project
                ),
                None,
            ));
        }
    }
    Ok(identity)
}

pub async fn tool_behavioral_equivalence_harness(
    ctx: &SystemContext,
    params: BehavioralEquivalenceHarnessParams,
) -> Result<CallToolResult, McpError> {
    let pool = pool_or_err(ctx)?;
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let depth = params.shallow_depth.unwrap_or(6).clamp(1, 12);
    let value = crate::analysis::generate_equivalence_harness(
        pool,
        project_id,
        &params.oracle,
        &params.replacement,
        depth,
        params.profile.as_deref(),
        params.shallow_cases.as_deref(),
        params.random_strategy.as_deref(),
        params.deep_case.as_deref(),
    )
    .await
    .map_err(|e| McpError::invalid_params(e, None))?;
    result(value)
}

pub async fn tool_campaign_audit(
    ctx: &SystemContext,
    params: CampaignAuditParams,
) -> Result<CallToolResult, McpError> {
    let pool = pool_or_err(ctx)?;
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let value = crate::analysis::campaign_audit(pool, project_id, &params.campaign)
        .await
        .map_err(|e| McpError::internal_error(e, None))?;
    result(value)
}

fn validate_mode(mode: &str) -> Result<(), McpError> {
    matches!(mode, "safe" | "trusted")
        .then_some(())
        .ok_or_else(|| McpError::invalid_params("execution_mode must be safe or trusted", None))
}
fn mode_rank(mode: &str) -> u8 {
    match mode {
        "safe" => 0,
        "trusted" => 1,
        _ => u8::MAX,
    }
}
