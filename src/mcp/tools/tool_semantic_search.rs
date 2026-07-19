//! `tool_semantic_search` — MCP tool body, extracted from `super::super::server`.

#![allow(unused_imports)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Content, LoggingLevel};
use serde_json::json;
use tracing::{debug, error};

use crate::context::SystemContext;
use crate::mcp::server::*;

pub async fn tool_semantic_search(
    ctx: &SystemContext,
    params: SemanticSearchParams,
) -> Result<CallToolResult, McpError> {
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    ctx.stats()
        .semantic_searches
        .fetch_add(1, Ordering::Relaxed);

    let limit = params.limit.unwrap_or(10);
    debug!(
        tool = "semantic_search",
        query = %truncate(&params.query, 200),
        limit,
        language = params.language.as_deref().unwrap_or("*"),
        project = params.project.as_deref().unwrap_or("*"),
        "MCP tool invoked",
    );

    // Cold-start fast-fail: surface a clear, retryable signal rather than
    // parking the request in the bounded query channel until a worker finishes
    // loading its model. Only fires during the brief warmup window.
    if !ctx.embed().is_ready() {
        return Err(McpError::internal_error(
            "embedder is still warming up (loading model); retry shortly",
            None,
        ));
    }

    // Embed the query
    let embedding = ctx.embed().embed_query(&params.query).await.map_err(|e| {
        error!(tool = "semantic_search", error = %e, "MCP tool failed");
        McpError::internal_error(format!("Embedding failed: {}", e), None)
    })?;

    // Fetch a wider candidate pool than requested so the ColBERT late-interaction
    // reranker below has something to reorder: reranking a wider ANN pool and
    // returning the requested top-`limit` lifts precision (MRR) without changing
    // the count the caller asked for.
    let ef_search = ctx.config().load().vector.ef_search;
    let rerank_pool = limit.max(1).saturating_mul(3).clamp(limit, 40);
    let results = ctx
        .db()
        .semantic_search(
            &embedding,
            rerank_pool,
            params.language.as_deref(),
            params.project.as_deref(),
            ef_search,
            params.dedupe_worktrees.unwrap_or(false),
        )
        .await
        .map_err(|e| {
            error!(tool = "semantic_search", error = %e, "MCP tool failed");
            McpError::internal_error(format!("Search failed: {}", e), None)
        })?;

    // Shadow-ASR Pattern D filter: post-filter the result set against
    // the enclosing-symbol's return_type_tags / effects / scope_kind.
    let mut results = crate::mcp::tools::sema_helpers::filters::enclosing_symbol_filter_pass(
        ctx.db().pool(),
        results,
        params.return_type_tags.as_deref(),
        params.effects.as_deref(),
        params.scope_kind.as_deref(),
    )
    .await;

    // ColBERT late-interaction rerank of the candidate pool, then trim to the
    // requested `limit`. Reuses the resident embedder (no extra VRAM) and
    // degrades to the ANN order when the backbone has no ColBERT head. The `docs`
    // borrow is scoped so the subsequent reorder can move out of `results`.
    let order = {
        let docs: Vec<&str> = results.iter().map(|r| r.chunk_content.as_str()).collect();
        crate::embed::colbert_rerank_order(ctx.embed(), &params.query, &docs, docs.len()).await
    };
    if let Some(order) = order {
        results = order.into_iter().map(|i| results[i].clone()).collect();
    }
    results.truncate(limit.max(0) as usize);
    // P6c: opt-in `body="summary"` swaps each hit's body for its precomputed
    // extractive summary (transparent fallback to the body when a chunk has none).
    crate::mcp::tools::result_shaping::apply_summary_body(&mut results, params.body.as_deref());
    let count = results.len();
    // Shadow-ASR channel (Phase D2b): project-scoped effect distribution.
    let effect_breakdown = match ctx.db().pool() {
        Some(pool) => {
            let pid = crate::mcp::tools::sema_helpers::effects::project_id_opt(
                pool,
                params.project.as_deref(),
            )
            .await;
            crate::mcp::tools::sema_helpers::effects::effect_breakdown_json(pool, pid).await
        }
        None => serde_json::json!({}),
    };

    let mut envelope = serde_json::json!({
        "results": results,
        "effect_breakdown": effect_breakdown,
    });
    crate::mcp::tools::result_shaping::shape_search_results(
        &mut envelope,
        params.snippet_length.map(|n| n.max(0) as usize),
        params.fields.as_deref(),
        crate::mcp::client_profile::current_render_ctx(),
    );

    let json = serde_json::to_string_pretty(&envelope)
        .map_err(|e| McpError::internal_error(format!("Serialization failed: {}", e), None))?;

    debug!(
        tool = "semantic_search",
        results = count,
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );

    Ok(CallToolResult::success(vec![Content::text(json)]))
}
