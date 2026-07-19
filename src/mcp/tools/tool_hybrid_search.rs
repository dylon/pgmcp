//! `tool_hybrid_search` — MCP tool body, extracted from `super::super::server`.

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
use crate::fuzzy::limits::{bounded_limit, bounded_max_distance};
use crate::mcp::server::*;

/// Reciprocal Rank Fusion constant. Standard literature value (Cormack
/// et al., "Reciprocal Rank Fusion outperforms Condorcet and individual
/// Rank Learning Methods", SIGIR 2009). Higher k flattens the score
/// curve so lower-ranked results contribute relatively more; lower k
/// emphasizes the top of each list.
pub const RRF_K: f64 = 60.0;
const DEFAULT_BM25_WEIGHT: f64 = 0.5;
const DEFAULT_SEMANTIC_WEIGHT: f64 = 0.5;
const DEFAULT_SPARSE_WEIGHT: f64 = 0.5;
const DEFAULT_WFST_LM_WEIGHT: f64 = 1.0;

/// Per-result RRF contribution from a ranked list.
///
///   `score = weight / (k + rank + 1)`
///
/// `rank` is 0-indexed (top result has rank 0). `weight` lets callers
/// blend two sources with different importance (e.g. BM25 vs vector).
///
/// Extracted as a pub helper so oracle tests can pin the formula
/// without spinning up the full hybrid_search tool.
#[inline]
pub fn rrf_score(weight: f64, k: f64, rank: usize) -> f64 {
    weight / (k + rank as f64 + 1.0)
}

fn bounded_hybrid_limit(raw: Option<i32>) -> i32 {
    match raw {
        Some(n) if n <= 0 => 1,
        Some(n) => bounded_limit(Some(n as u32)) as i32,
        None => bounded_limit(None) as i32,
    }
}

fn bounded_hybrid_edit_distance(raw: Option<usize>) -> usize {
    let raw = raw.map(|n| u32::try_from(n).unwrap_or(u32::MAX));
    bounded_max_distance(raw)
}

fn finite_nonnegative_weight(
    raw: Option<f64>,
    default: f64,
    name: &'static str,
) -> Result<f64, McpError> {
    let weight = raw.unwrap_or(default);
    if !weight.is_finite() {
        return Err(McpError::invalid_params(
            format!("{name} must be finite"),
            None,
        ));
    }
    Ok(weight.max(0.0))
}

/// Per-leg outcome, reported in the `leg_status` response field so a caller
/// can see when `hybrid_search` degraded. A single leg's `Error`/`Timeout`
/// no longer fails the whole tool — it contributes nothing and the surviving
/// legs' results are still fused and returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LegStatus {
    /// The leg ran and contributed its ranked list.
    Ok,
    /// The leg was not run — its weight was 0, or an optional precondition
    /// (e.g. a per-project HybridLM model) was absent.
    Skipped,
    /// The leg returned an error (e.g. a database error) and contributed nothing.
    Error,
    /// The leg exceeded its time budget and contributed nothing.
    Timeout,
}

impl LegStatus {
    fn label(self) -> &'static str {
        match self {
            LegStatus::Ok => "ok",
            LegStatus::Skipped => "skipped",
            LegStatus::Error => "error",
            LegStatus::Timeout => "timeout",
        }
    }
}

pub async fn tool_hybrid_search(
    ctx: &SystemContext,
    params: HybridSearchParams,
) -> Result<CallToolResult, McpError> {
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    ctx.stats().hybrid_searches.fetch_add(1, Ordering::Relaxed);

    // Cold-start fast-fail: surface a clear, retryable signal rather than
    // parking the request in the bounded query channel until a worker finishes
    // loading its model. Only fires during the brief warmup window.
    if !ctx.embed().is_ready() {
        return Err(McpError::internal_error(
            "embedder is still warming up (loading model); retry shortly",
            None,
        ));
    }

    let project = params
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let language = params
        .language
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let limit = bounded_hybrid_limit(params.limit);
    let bm25_weight =
        finite_nonnegative_weight(params.bm25_weight, DEFAULT_BM25_WEIGHT, "bm25_weight")?;
    let semantic_weight = finite_nonnegative_weight(
        params.semantic_weight,
        DEFAULT_SEMANTIC_WEIGHT,
        "semantic_weight",
    )?;
    let sparse_weight =
        finite_nonnegative_weight(params.sparse_weight, DEFAULT_SPARSE_WEIGHT, "sparse_weight")?;
    let wfst_lm_weight = finite_nonnegative_weight(
        params.wfst_lm_weight,
        DEFAULT_WFST_LM_WEIGHT,
        "wfst_lm_weight",
    )?;
    let max_query_edit_distance = bounded_hybrid_edit_distance(params.max_query_edit_distance);

    debug!(
        tool = "hybrid_search",
        query = %truncate(&params.query, 200),
        project = project.as_deref().unwrap_or("*"),
        language = language.as_deref().unwrap_or("*"),
        limit,
        bm25_weight,
        semantic_weight,
        sparse_weight,
        wfst_lm_weight,
        max_query_edit_distance,
        "MCP tool invoked",
    );

    let dedupe_worktrees = params.dedupe_worktrees.unwrap_or(false);
    let ef_search = ctx.config().load().vector.ef_search;
    let text_leg_timeout_ms = ctx.config().load().database.hybrid_text_leg_timeout_ms;

    // A leg runs only when its weight is > 0 (a zero-weight leg contributes
    // nothing to the RRF). The text and semantic legs run CONCURRENTLY via
    // `tokio::join!` — deliberately NOT `try_join!`, which would short-circuit
    // on the first error. Each leg owns its failure handling: on error or
    // timeout it logs and yields an empty ranked list plus a `LegStatus`, so
    // the tool degrades to whatever succeeded instead of failing wholesale.
    // (The previous fail-fast `?` on either leg aborted the entire tool when a
    // single leg hit a Postgres `statement_timeout` — the bug being fixed.)
    let run_text = bm25_weight > 0.0;
    let run_semantic = semantic_weight > 0.0;
    let run_sparse = sparse_weight > 0.0;

    let text_fut = async {
        if !run_text {
            return (Vec::new(), LegStatus::Skipped);
        }
        // The bounded variant scopes a tight `SET LOCAL statement_timeout` to
        // its own transaction so a cold / write-contended GIN index can't burn
        // the daemon-wide 30s ceiling. The outer `tokio::time::timeout` (SQL
        // budget + 1s margin) also bounds connection-acquire / network stalls.
        let wall = std::time::Duration::from_millis(u64::from(text_leg_timeout_ms) + 1_000);
        match tokio::time::timeout(
            wall,
            ctx.db().text_search_bounded(
                &params.query,
                limit * 2, // fetch more for fusion
                language.as_deref(),
                project.as_deref(),
                dedupe_worktrees,
                text_leg_timeout_ms,
            ),
        )
        .await
        {
            Ok(Ok(r)) => (r, LegStatus::Ok),
            Ok(Err(e)) => {
                error!(leg = "text", error = %e, "hybrid_search text leg failed; degrading");
                (Vec::new(), LegStatus::Error)
            }
            Err(_) => {
                error!(
                    leg = "text",
                    timeout_ms = text_leg_timeout_ms,
                    "hybrid_search text leg timed out; degrading"
                );
                (Vec::new(), LegStatus::Timeout)
            }
        }
    };

    // Semantic + sparse share ONE forward pass: `embed_query_hybrid` returns the
    // dense vector and — when the backbone carries a BGE-M3 learned-sparse head —
    // the query's SPLADE sparse vector, encoded by the IDENTICAL head that
    // produced the indexed `sparse_v2` (a hard fidelity requirement). The two DB
    // legs then run CONCURRENTLY (inner join), and this whole block runs
    // concurrently with the text leg (outer join), so the single embed overlaps
    // the text search. A backbone with no sparse head yields `query_sparse=None`,
    // and the sparse leg reports `Skipped` — never an error.
    let semantic_sparse_fut = async {
        if !run_semantic && !run_sparse {
            return (
                (Vec::new(), LegStatus::Skipped),
                (Vec::new(), LegStatus::Skipped),
            );
        }
        let (dense, query_sparse) = match ctx.embed().embed_query_hybrid(&params.query).await {
            Ok(v) => v,
            Err(e) => {
                error!(leg = "semantic+sparse", error = %e, "hybrid_search embedding failed; degrading");
                let sem = if run_semantic {
                    LegStatus::Error
                } else {
                    LegStatus::Skipped
                };
                let sp = if run_sparse {
                    LegStatus::Error
                } else {
                    LegStatus::Skipped
                };
                return ((Vec::new(), sem), (Vec::new(), sp));
            }
        };

        let sem_fut = async {
            if !run_semantic {
                return (Vec::new(), LegStatus::Skipped);
            }
            match ctx
                .db()
                .semantic_search(
                    &dense,
                    limit * 2,
                    language.as_deref(),
                    project.as_deref(),
                    ef_search,
                    dedupe_worktrees,
                )
                .await
            {
                Ok(r) => (r, LegStatus::Ok),
                Err(e) => {
                    error!(leg = "semantic", error = %e, "hybrid_search semantic leg failed; degrading");
                    (Vec::new(), LegStatus::Error)
                }
            }
        };

        let sparse_fut = async {
            // Skipped when the caller opted out (weight 0) or the backbone has no
            // sparse head (`query_sparse` is None).
            let Some(sparse) = query_sparse.as_ref().filter(|_| run_sparse) else {
                return (Vec::new(), LegStatus::Skipped);
            };
            // Wall-bound the leg: until the one-time backfill populates `sparse_v2`
            // and its HNSW index is built, this is a seq-scan that could stall; a
            // time cap degrades it to "contributes nothing" instead of hanging the
            // tool. Reuses the text leg's budget as the generic auxiliary-leg cap.
            let wall = std::time::Duration::from_millis(u64::from(text_leg_timeout_ms) + 1_000);
            match tokio::time::timeout(
                wall,
                ctx.db().sparse_search(
                    sparse,
                    limit * 2,
                    language.as_deref(),
                    project.as_deref(),
                    ef_search,
                    dedupe_worktrees,
                ),
            )
            .await
            {
                Ok(Ok(r)) => (r, LegStatus::Ok),
                Ok(Err(e)) => {
                    error!(leg = "sparse", error = %e, "hybrid_search sparse leg failed; degrading");
                    (Vec::new(), LegStatus::Error)
                }
                Err(_) => {
                    error!(
                        leg = "sparse",
                        timeout_ms = text_leg_timeout_ms,
                        "hybrid_search sparse leg timed out; degrading"
                    );
                    (Vec::new(), LegStatus::Timeout)
                }
            }
        };

        tokio::join!(sem_fut, sparse_fut)
    };

    let (
        (text_results, text_status),
        ((mut semantic_results, semantic_status), (mut sparse_results, sparse_status)),
    ) = tokio::join!(text_fut, semantic_sparse_fut);

    // Third RRF leg — WFST lattice + per-project HybridLM rescoring.
    //
    // Activates iff: (a) the user did not opt out via wfst_lm_weight=0;
    // (b) a project name is supplied; (c) the per-project HybridLM model
    // file exists on disk (populated by the `ngram-lm-train` cron).
    // It is best-effort: any miss falls through to legacy 2-leg fusion and is
    // reported as `skipped` (never an error — this preserves the "no
    // per-project model" baseline). It runs after the join because it depends
    // on neither leg's results.
    let (mut wfst_rewritten_results, wfst_rewritten_query, legs_fused, wfst_status) =
        if let Some(project_name) = project.as_deref().filter(|_| wfst_lm_weight > 0.0) {
            match try_third_leg(
                ctx,
                &params,
                project_name,
                language.as_deref(),
                limit,
                ef_search,
                dedupe_worktrees,
                wfst_lm_weight,
                max_query_edit_distance,
            )
            .await
            {
                Some((results, rewritten_query)) if !results.is_empty() => {
                    (results, Some(rewritten_query), 3u8, LegStatus::Ok)
                }
                _ => (Vec::new(), None, 2u8, LegStatus::Skipped),
            }
        } else {
            (Vec::new(), None, 2u8, LegStatus::Skipped)
        };

    // A text/semantic leg error or timeout degrades the result (the tool still
    // returns the surviving legs' hits) rather than failing. The optional WFST
    // leg never counts as degraded.
    let degraded = matches!(text_status, LegStatus::Error | LegStatus::Timeout)
        || matches!(semantic_status, LegStatus::Error | LegStatus::Timeout)
        || matches!(sparse_status, LegStatus::Error | LegStatus::Timeout);

    let semantic_rewritten_weight = if legs_fused == 3 {
        semantic_weight
    } else {
        0.0
    };

    // P6c: opt-in `body="summary"` swaps each SearchResult-bearing leg's body for
    // its precomputed extractive summary BEFORE the snippet is built below, so the
    // fused hits carry summaries (transparent fallback to the body per chunk). The
    // BM25 text leg is file-level (TextSearchResult, no chunk summary) and is left
    // as-is.
    {
        let body = params.body.as_deref();
        crate::mcp::tools::result_shaping::apply_summary_body(&mut semantic_results, body);
        crate::mcp::tools::result_shaping::apply_summary_body(&mut sparse_results, body);
        crate::mcp::tools::result_shaping::apply_summary_body(&mut wfst_rewritten_results, body);
    }

    // Reciprocal Rank Fusion. See `RRF_K` and `rrf_score` above.
    let mut rrf_scores: std::collections::HashMap<String, (f64, serde_json::Value)> =
        std::collections::HashMap::new();

    // Score text search results
    for (rank, result) in text_results.iter().enumerate() {
        let key = format!("text:{}:{}", result.relative_path, rank);
        let rrf = rrf_score(bm25_weight, RRF_K, rank);
        let snippet = result.content.as_deref().unwrap_or("");
        let entry = rrf_scores.entry(key).or_insert((
            0.0,
            serde_json::json!({
                "path": result.path,
                "relative_path": result.relative_path,
                "snippet": truncate(snippet, 300),
                "language": result.language,
                "source": "text",
            }),
        ));
        entry.0 += rrf;
    }

    // Score semantic search results
    for (rank, result) in semantic_results.iter().enumerate() {
        let key = format!("semantic:{}:{}", result.relative_path, result.start_line);
        let rrf = rrf_score(semantic_weight, RRF_K, rank);
        let entry = rrf_scores.entry(key).or_insert((
            0.0,
            serde_json::json!({
                "path": result.path,
                "relative_path": result.relative_path,
                "project_name": result.project_name,
                "start_line": result.start_line,
                "end_line": result.end_line,
                "snippet": truncate(&result.chunk_content, 300),
                "language": result.language,
                "source": "semantic",
            }),
        ));
        entry.0 += rrf;
    }

    // Sparse (BGE-M3 SPLADE) leg — keyed by (path, start_line) like the semantic
    // leg so a chunk surfaced by both dense and sparse retrieval accumulates both
    // RRF contributions (the entry is shared on an identical key).
    for (rank, result) in sparse_results.iter().enumerate() {
        let key = format!("sparse:{}:{}", result.relative_path, result.start_line);
        let rrf = rrf_score(sparse_weight, RRF_K, rank);
        let entry = rrf_scores.entry(key).or_insert((
            0.0,
            serde_json::json!({
                "path": result.path,
                "relative_path": result.relative_path,
                "project_name": result.project_name,
                "start_line": result.start_line,
                "end_line": result.end_line,
                "snippet": truncate(&result.chunk_content, 300),
                "language": result.language,
                "source": "sparse",
            }),
        ));
        entry.0 += rrf;
    }

    // Third RRF leg — semantic search on the WFST-rewritten query.
    for (rank, result) in wfst_rewritten_results.iter().enumerate() {
        let key = format!(
            "wfst_rewritten:{}:{}",
            result.relative_path, result.start_line
        );
        let rrf = rrf_score(semantic_rewritten_weight, RRF_K, rank);
        let entry = rrf_scores.entry(key).or_insert((
            0.0,
            serde_json::json!({
                "path": result.path,
                "relative_path": result.relative_path,
                "project_name": result.project_name,
                "start_line": result.start_line,
                "end_line": result.end_line,
                "snippet": truncate(&result.chunk_content, 300),
                "language": result.language,
                "source": "wfst_rewritten",
            }),
        ));
        entry.0 += rrf;
    }

    // Sort by RRF score and take top results
    let mut fused: Vec<serde_json::Value> = rrf_scores
        .into_iter()
        .map(|(_, (score, mut val))| {
            if let Some(o) = val.as_object_mut() {
                o.insert(
                    "rrf_score".to_string(),
                    serde_json::json!(format!("{:.6}", score)),
                );
            }
            val
        })
        .collect();

    fused.sort_by(|a, b| {
        let sa: f64 = a["rrf_score"]
            .as_str()
            .unwrap_or("0")
            .parse()
            .unwrap_or(0.0);
        let sb: f64 = b["rrf_score"]
            .as_str()
            .unwrap_or("0")
            .parse()
            .unwrap_or(0.0);
        sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
    });
    // Shadow-ASR Pattern D facet filter (same helper as semantic_search /
    // text_search / grep): drop fused hits whose enclosing symbol doesn't match
    // the requested return_type_tags / effects / scope_kind. Applied BEFORE
    // truncation so `limit` bounds the filtered set. No-op when no facet is set.
    // Semantic + WFST-rewritten legs carry start_line + project_name, so they are
    // symbol-resolved and filtered; BM25-only (text-leg) hits carry no line anchor
    // and are retained as-is (they can't be mapped to an enclosing symbol — the
    // helper keeps any row it can't evaluate rather than drop it).
    let mut fused = crate::mcp::tools::sema_helpers::filters::enclosing_symbol_filter_pass(
        ctx.db().pool(),
        fused,
        params.return_type_tags.as_deref(),
        params.effects.as_deref(),
        params.scope_kind.as_deref(),
    )
    .await;
    // ColBERT late-interaction rerank of the RRF-fused candidates BEFORE trimming
    // to `limit` — reorders the fused pool by query↔document token similarity
    // (reusing the resident embedder; degrades to the RRF order when there is no
    // ColBERT head). Every leg emits a `snippet`, so the doc texts are uniform.
    // Uses the ORIGINAL query, not the WFST-rewritten one. `docs` is scoped so the
    // reorder below can move out of `fused`.
    let colbert_order = {
        let docs: Vec<&str> = fused
            .iter()
            .map(|v| v["snippet"].as_str().unwrap_or(""))
            .collect();
        let n = (limit as usize).saturating_mul(3).clamp(limit as usize, 40);
        crate::embed::colbert_rerank_order(ctx.embed(), &params.query, &docs, n).await
    };
    if let Some(order) = colbert_order {
        fused = order.into_iter().map(|i| fused[i].clone()).collect();
    }
    fused.truncate(limit as usize);

    // Shadow-ASR channel (Phase D2b): project-scoped effect distribution.
    let effect_breakdown = match ctx.db().pool() {
        Some(pool) => {
            let pid =
                crate::mcp::tools::sema_helpers::effects::project_id_opt(pool, project.as_deref())
                    .await;
            crate::mcp::tools::sema_helpers::effects::effect_breakdown_json(pool, pid).await
        }
        None => serde_json::json!({}),
    };

    let result = serde_json::json!({
        "effect_breakdown": effect_breakdown,
        "query": params.query,
        "project": project,
        "language": language,
        "limit": limit,
        "fetch_window": limit * 2,
        "bm25_weight": bm25_weight,
        "semantic_weight": semantic_weight,
        "sparse_weight": sparse_weight,
        "wfst_lm_weight": wfst_lm_weight,
        "max_query_edit_distance": max_query_edit_distance,
        "text_results": text_results.len(),
        "semantic_results": semantic_results.len(),
        "sparse_results": sparse_results.len(),
        "wfst_rewritten_results": wfst_rewritten_results.len(),
        "wfst_rewritten_query": wfst_rewritten_query,
        "legs_fused": legs_fused,
        "degraded": degraded,
        "leg_status": {
            "text": text_status.label(),
            "semantic": semantic_status.label(),
            "sparse": sparse_status.label(),
            "wfst": wfst_status.label(),
        },
        "fused_count": fused.len(),
        "results": fused,
        "guidance": "RRF combines keyword precision with semantic recall. \
                     Increase bm25_weight for exact-match queries (error messages, function names). \
                     Increase semantic_weight for conceptual queries (design patterns, workflows). \
                     The sparse leg (BGE-M3 learned-sparse / SPLADE, sparse_weight) recovers \
                     exact-identifier / rare-keyword hits that dense embeddings blur — raise it \
                     when a symbol name matters; it self-skips until chunks are sparse-backfilled. \
                     A WFST leg (lattice + HybridLM-rescored query) activates when wfst_lm_weight \
                     > 0 and the per-project HybridLM model file is present. \
                     Legs run independently: when `degraded` is true a leg errored or timed out \
                     (see `leg_status`) and the results are partial — retry shortly.",
    });

    let json = serde_json::to_string_pretty(&result)
        .map_err(|e| McpError::internal_error(format!("Serialization failed: {}", e), None))?;

    debug!(
        tool = "hybrid_search",
        results = fused.len(),
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );

    Ok(CallToolResult::success(vec![Content::text(json)]))
}

/// Third RRF leg. Rewrites the query via the per-project WFST lattice
/// (HybridLM rescoring on top), then re-runs semantic search on the
/// rewritten query. Returns the rewritten semantic results and the
/// rewritten query string. Returns `None` on any failure (HybridLM
/// not trained, no fuzzy vocabulary, re-embed failure) so the caller
/// falls back to legacy 2-leg fusion silently.
#[allow(clippy::too_many_arguments)]
async fn try_third_leg(
    ctx: &SystemContext,
    params: &crate::mcp::server::HybridSearchParams,
    project_name: &str,
    language: Option<&str>,
    limit: i32,
    ef_search: i32,
    dedupe_worktrees: bool,
    wfst_lm_weight: f64,
    max_query_edit_distance: usize,
) -> Option<(Vec<crate::db::queries::SearchResult>, String)> {
    let cfg_guard = ctx.config().load();
    let data_dir = cfg_guard.fuzzy.data_dir.clone();
    let project_id =
        match crate::mcp::tools::sota_helpers::project_id_or_err(ctx, project_name).await {
            Ok(project_id) => project_id,
            Err(e) => {
                error!(
                    project = %project_name,
                    error = ?e,
                    "third leg skipped: project id resolution failed"
                );
                return None;
            }
        };

    let model_path =
        crate::cron::ngram_lm_train::model_path_for_project(&data_dir, project_id, project_name);
    if !model_path.exists() {
        debug!(
            tool = "hybrid_search",
            model_path = %model_path.display(),
            "third leg skipped: per-project HybridLM model not present"
        );
        return None;
    }

    let lm = match crate::wfst::hybrid_lm::PgmcpHybridLm::open(&model_path) {
        Ok(lm) => lm,
        Err(e) => {
            error!(error = %e, "third leg skipped: HybridLM load failed");
            return None;
        }
    };

    // P14.5 — pull candidates from the persistent symbol trie
    // (PersistentARTrieChar-backed) instead of rebuilding a
    // DynamicDawgChar per call from a PG SELECT. Lazy-warmed via
    // `open_symbol_trie`'s `rebuild_symbols` call when the trie
    // doesn't yet exist.
    let fuzzy_idx = match crate::fuzzy::sync::open_symbol_trie(ctx, project_name).await {
        Ok(idx) => idx,
        Err(e) => {
            error!(
                project = %project_name,
                error = ?e,
                "third leg skipped: symbol trie open failed"
            );
            return None;
        }
    };
    if fuzzy_idx.is_empty() {
        debug!(
            tool = "hybrid_search",
            project = %project_name,
            "third leg skipped: project has no symbol vocabulary"
        );
        return None;
    }

    let rewritten = crate::wfst::query_rescore::rewrite_query(
        &params.query,
        max_query_edit_distance,
        1.0,
        wfst_lm_weight,
        cfg_guard.fuzzy.phonetic_cost_weight,
        cfg_guard.fuzzy.phonetic_max_total_cost,
        &fuzzy_idx,
        Some(&lm),
    );
    if !rewritten.changed {
        debug!(
            tool = "hybrid_search",
            "third leg skipped: rewrite unchanged"
        );
        return None;
    }

    let rewritten_embedding = ctx.embed().embed_query(&rewritten.rewritten).await.ok()?;
    let results = ctx
        .db()
        .semantic_search(
            &rewritten_embedding,
            limit * 2,
            language,
            Some(project_name),
            ef_search,
            dedupe_worktrees,
        )
        .await
        .ok()?;

    Some((results, rewritten.rewritten))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzzy::limits::{DEFAULT_FUZZY_LIMIT, MAX_FUZZY_DISTANCE, MAX_FUZZY_LIMIT};

    #[test]
    fn hybrid_limit_is_nonempty_and_bounded() {
        assert_eq!(bounded_hybrid_limit(None), DEFAULT_FUZZY_LIMIT as i32);
        assert_eq!(bounded_hybrid_limit(Some(-10)), 1);
        assert_eq!(bounded_hybrid_limit(Some(0)), 1);
        assert_eq!(bounded_hybrid_limit(Some(i32::MAX)), MAX_FUZZY_LIMIT as i32);
    }

    #[test]
    fn hybrid_edit_distance_is_bounded() {
        assert_eq!(bounded_hybrid_edit_distance(Some(0)), 0);
        assert_eq!(
            bounded_hybrid_edit_distance(Some(usize::MAX)),
            MAX_FUZZY_DISTANCE as usize
        );
    }

    #[test]
    fn hybrid_weights_reject_nonfinite_and_clamp_negative() {
        assert!(finite_nonnegative_weight(Some(f64::NAN), 0.5, "w").is_err());
        assert!(finite_nonnegative_weight(Some(f64::INFINITY), 0.5, "w").is_err());
        assert_eq!(
            finite_nonnegative_weight(Some(-1.0), 0.5, "w").expect("finite"),
            0.0
        );
    }
}
