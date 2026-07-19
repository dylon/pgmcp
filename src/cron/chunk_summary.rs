//! P6c — per-chunk extractive-summary batch generation.
//!
//! Drains `file_chunks.chunk_summary`: for every chunk that has none (or whose
//! `chunk_summary_sig` predates the current prompt/model), ask a remote
//! OpenAI-compatible LLM (the `sparky` DGX — deliberately OFF the contended 8 GiB
//! local GPU, which the BGE-M3 embedder pool occupies) for a 1–2 line "what this
//! chunk is" extractive summary, and store it. `semantic_search` / `hybrid_search`
//! can then serve the summary in place of the full body when a caller passes
//! `body="summary"` (the P5-family token-efficiency lever: 10–40× fewer tokens per
//! hit), falling back to the body when a chunk has no summary.
//!
//! # Batch-only; the live path is 100% local
//!
//! Generation is entirely this background batch. The live query path only ever
//! READS the precomputed `chunk_summary` column — it never calls the LLM. This is
//! the decided split (ADR-035 for the sibling sparse backfill): work that has no
//! query-time fidelity coupling (a query-independent summary) is safe to offload
//! to `sparky`, whereas the sparse-vector backfill had to stay local.
//!
//! # Termination + retry model (cursor, not lock)
//!
//! A drain advances a monotonic `id > cursor` cursor, one `LIMIT batch_size`
//! window at a time, so it TERMINATES even if some chunks fail: a chunk whose LLM
//! call errors after all retries is simply left `NULL` and re-attempted on the
//! NEXT drain (a later daemon start or the optional interval cron) — the cursor
//! guarantees this run does not spin on it. Deliberately no `FOR UPDATE SKIP
//! LOCKED`: a batch's LLM calls can take tens of seconds each, and holding a row
//! lock (an idle-in-transaction) across them would be pathological. Each write is
//! a guarded `UPDATE … WHERE id=$ AND chunk_summary_sig IS DISTINCT FROM $sig`, so
//! a concurrent drain at worst wastes a duplicate LLM call (rare: the startup
//! drain is one-shot and the interval cron defaults off).
//!
//! # Concurrency
//!
//! `ureq` is synchronous, so each LLM call runs on a `spawn_blocking` task; a
//! `Semaphore` of `concurrency` permits bounds simultaneous in-flight requests to
//! the remote box. Per-chunk retry with capped exponential backoff absorbs
//! transient 5xx / timeout / transport errors.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

use crate::config::SummaryConfig;
use crate::llm::remote::RemoteOpenAiExtractor;
use crate::stats::tracker::StatsTracker;

/// Extractive-summary prompt version. Bump when [`build_summary_prompt`] changes
/// so existing summaries re-generate (they carry the old signature and the drain
/// re-selects them). The signature is `<model>/<this>`.
const SUMMARY_PROMPT_VERSION: &str = "extractive-v1";

/// The provenance signature a summary is stamped with: `<model>/<prompt_version>`.
/// A summary whose stored `chunk_summary_sig` differs from the current signature
/// is stale (model changed or prompt bumped) and is re-generated.
pub fn summary_signature(model: &str) -> String {
    format!("{model}/{SUMMARY_PROMPT_VERSION}")
}

/// Build the single-turn extractive-summary prompt for one chunk. Content is
/// truncated to `max_input_chars` (on a char boundary) with a marker so a
/// pathologically large chunk cannot blow the prompt budget.
fn build_summary_prompt(content: &str, max_input_chars: usize) -> String {
    let body = if content.chars().count() > max_input_chars {
        let truncated: String = content.chars().take(max_input_chars).collect();
        format!("{truncated}\n…[truncated]")
    } else {
        content.to_string()
    };
    format!(
        "Summarize what this code/text chunk IS in ONE or TWO short lines (max ~30 words). \
         State its purpose/role concretely (e.g. \"defines the RRF fusion for hybrid_search\", \
         \"SQL migration adding the sparse_v2 column\"). Do NOT restate the code line by line, \
         do NOT add commentary, preamble, or markdown — output ONLY the summary text.\n\n\
         CHUNK:\n{body}"
    )
}

/// Post-process a raw model completion into a stored summary: trim, collapse
/// internal newlines to single spaces (a summary is 1–2 lines), and bound the
/// length. Returns `None` when the model produced nothing usable (so the caller
/// leaves the row NULL for a later retry rather than storing an empty summary).
fn clean_summary(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Bound stored length defensively (a well-behaved model already keeps it to
    // 1–2 lines; this guards a runaway completion).
    const MAX_SUMMARY_CHARS: usize = 400;
    let bounded: String = trimmed.chars().take(MAX_SUMMARY_CHARS).collect();
    Some(bounded)
}

/// Count chunks that still need a summary under the current signature: no summary
/// yet, or one produced by an older prompt/model. `content IS NOT NULL` because a
/// content-recoverable-from-disk row with NULL content has nothing to summarize
/// inline (it is served from disk; summarizing it would need a disk read the batch
/// deliberately avoids).
async fn backlog_count(pool: &PgPool, signature: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM file_chunks
         WHERE content IS NOT NULL
           AND (chunk_summary IS NULL OR chunk_summary_sig IS DISTINCT FROM $1)",
    )
    .bind(signature)
    .fetch_one(pool)
    .await
}

/// One cursor-advancing window of summary-less chunks with `id > cursor`.
async fn next_batch(
    pool: &PgPool,
    signature: &str,
    cursor: i64,
    batch_size: usize,
) -> Result<Vec<(i64, String)>, sqlx::Error> {
    sqlx::query_as::<_, (i64, String)>(
        "SELECT id, content FROM file_chunks
         WHERE id > $1
           AND content IS NOT NULL
           AND (chunk_summary IS NULL OR chunk_summary_sig IS DISTINCT FROM $2)
         ORDER BY id
         LIMIT $3",
    )
    .bind(cursor)
    .bind(signature)
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await
}

/// Summarize one chunk with bounded retry. `None` on final give-up (transient
/// remote failure that outlasted the retries) — the row stays NULL and is retried
/// on a later drain. `extractor` is shared across the fan-out via `Arc`.
async fn summarize_with_retry(
    extractor: &Arc<RemoteOpenAiExtractor>,
    content: String,
    max_input_chars: usize,
    max_output_tokens: usize,
    max_retries: u32,
) -> Option<String> {
    let prompt = build_summary_prompt(&content, max_input_chars);
    let mut last_err: Option<String> = None;
    for attempt in 0..=max_retries {
        let ex = Arc::clone(extractor);
        let p = prompt.clone();
        let result = tokio::task::spawn_blocking(move || ex.complete(p, max_output_tokens)).await;
        match result {
            Ok(Ok(raw)) => {
                if let Some(summary) = clean_summary(&raw) {
                    return Some(summary);
                }
                // Empty completion is not retryable (a deterministic model at
                // temperature 0 will repeat it); give up so the row retries on a
                // future drain rather than burning the retry budget now.
                debug!("chunk-summary: model returned an empty summary; leaving NULL");
                return None;
            }
            Ok(Err(e)) => {
                // A single failed attempt is a TRANSIENT condition that is retried,
                // not yet a swallowed error — the genuine degraded-after-failure
                // outcome is the post-loop exhaustion below (ADR-021: transient
                // retry → debug!, degraded fallback → error!).
                debug!(attempt, error = %e, "chunk-summary: LLM call failed; retrying");
                last_err = Some(e.to_string());
            }
            Err(join_err) => {
                error!(attempt, error = %join_err, "chunk-summary: summarize task panicked/aborted");
                last_err = Some(join_err.to_string());
            }
        }
        if attempt < max_retries {
            // Capped exponential backoff: 250ms, 500ms, 1s, …
            let backoff_ms = 250u64.saturating_mul(1 << attempt).min(4_000);
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }
    }
    // All retries exhausted — a degraded fallback taken *because* the LLM call
    // failed (the chunk stays NULL for a later drain). ADR-021 → error!.
    error!(
        max_retries,
        last_error = %last_err.as_deref().unwrap_or("<none>"),
        "chunk-summary: LLM call failed after all retries; leaving chunk NULL for a later drain"
    );
    None
}

/// Drain the ENTIRE per-chunk summary backlog once, using the configured remote
/// LLM. Returns the number of summaries written. Self-skips (returns 0) when the
/// subsystem is disabled/unconfigured or the backlog is already drained, so it is
/// a cheap no-op to call on every daemon start.
pub async fn drain_chunk_summary_backlog(
    pool: &PgPool,
    stats: &StatsTracker,
    cfg: &SummaryConfig,
) -> Result<u64> {
    if !cfg.enabled {
        // Benign, by-design no-op (ADR-021 warn! for "not configured").
        warn!("chunk-summary: [summary] enabled = false; skipping backfill");
        return Ok(0);
    }
    if cfg.base_url.trim().is_empty() || cfg.model.trim().is_empty() {
        warn!(
            "chunk-summary: [summary] enabled but base_url/model unset; nothing to do \
             (set them to the sparky endpoint + model)"
        );
        return Ok(0);
    }

    let signature = summary_signature(&cfg.model);
    let initial = backlog_count(pool, &signature).await?;
    if initial == 0 {
        return Ok(0);
    }
    info!(
        backlog = initial,
        model = %cfg.model,
        concurrency = cfg.concurrency,
        "chunk-summary: draining per-chunk summary backlog (remote LLM)"
    );

    let extractor = Arc::new(RemoteOpenAiExtractor::with_timeout(
        cfg.base_url.trim(),
        cfg.model.trim(),
        cfg.api_key.clone(),
        cfg.timeout_secs,
    ));
    let concurrency = cfg.concurrency.max(1);
    let semaphore = Arc::new(Semaphore::new(concurrency));

    let mut cursor: i64 = 0;
    let mut total: u64 = 0;
    loop {
        let batch = next_batch(pool, &signature, cursor, cfg.batch_size).await?;
        if batch.is_empty() {
            break;
        }
        // Advance the cursor past this window BEFORE the (fallible) work, so a
        // chunk that fails every retry is not re-selected within this run.
        cursor = batch.iter().map(|(id, _)| *id).max().unwrap_or(cursor);

        // Fan out the batch's LLM calls, bounded by the semaphore.
        let mut handles = Vec::with_capacity(batch.len());
        for (id, content) in batch {
            let permit = Arc::clone(&semaphore)
                .acquire_owned()
                .await
                .expect("summary semaphore never closed");
            let ex = Arc::clone(&extractor);
            let max_input = cfg.max_input_chars;
            let max_out = cfg.max_output_tokens;
            let retries = cfg.max_retries;
            handles.push(tokio::spawn(async move {
                let _permit = permit; // released on task completion
                let summary = summarize_with_retry(&ex, content, max_input, max_out, retries).await;
                (id, summary)
            }));
        }

        // Collect and persist. A guarded UPDATE makes a concurrent write a no-op.
        for handle in handles {
            let (id, summary) = match handle.await {
                Ok(pair) => pair,
                Err(e) => {
                    error!(error = %e, "chunk-summary: batch task join failed");
                    stats.chunk_summary_errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            };
            let Some(summary) = summary else {
                // All retries failed → leave NULL for a later drain.
                stats.chunk_summary_errors.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            match sqlx::query(
                "UPDATE file_chunks SET chunk_summary = $1, chunk_summary_sig = $2
                 WHERE id = $3 AND chunk_summary_sig IS DISTINCT FROM $2",
            )
            .bind(&summary)
            .bind(&signature)
            .bind(id)
            .execute(pool)
            .await
            {
                Ok(_) => {
                    total += 1;
                    stats
                        .chunk_summaries_generated
                        .fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    error!(chunk_id = id, error = %e, "chunk-summary: UPDATE failed");
                    stats.chunk_summary_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let remaining = backlog_count(pool, &signature).await.unwrap_or(-1);
        info!(written = total, remaining, "chunk-summary: progress");
    }

    info!(total, "chunk-summary: backfill drained");
    Ok(total)
}

/// Cron/`run_or_log` entry point: drain once, logging any error at `error!`
/// (ADR-021 — a failed remote batch is a genuine runtime failure, not benign).
pub async fn run_or_log(pool: Arc<PgPool>, stats: Arc<StatsTracker>, cfg: SummaryConfig) {
    if let Err(e) = drain_chunk_summary_backlog(&pool, &stats, &cfg).await {
        error!(error = %e, "chunk-summary: drain failed");
        stats.chunk_summary_errors.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_pins_model_and_prompt_version() {
        assert_eq!(
            summary_signature("deepseek-v4-flash"),
            "deepseek-v4-flash/extractive-v1"
        );
    }

    #[test]
    fn prompt_truncates_oversized_content() {
        let big = "x".repeat(20_000);
        let p = build_summary_prompt(&big, 8_000);
        assert!(p.contains("…[truncated]"));
        // The prompt carries at most max_input_chars of body plus the fixed
        // instruction + marker — far below the raw 20k.
        assert!(p.chars().count() < 9_000);
    }

    #[test]
    fn prompt_keeps_small_content_verbatim() {
        let p = build_summary_prompt("fn add(a: i32, b: i32) -> i32 { a + b }", 8_000);
        assert!(p.contains("fn add(a: i32, b: i32)"));
        assert!(!p.contains("…[truncated]"));
    }

    #[test]
    fn clean_summary_collapses_whitespace_and_bounds() {
        assert_eq!(
            clean_summary("  defines   the\n RRF   fusion \n"),
            Some("defines the RRF fusion".to_string())
        );
        assert_eq!(clean_summary("   \n  \t "), None);
        assert_eq!(clean_summary(""), None);
        let long = "word ".repeat(200);
        let cleaned = clean_summary(&long).expect("non-empty");
        assert!(cleaned.chars().count() <= 400);
    }
}
