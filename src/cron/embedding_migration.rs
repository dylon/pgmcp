//! Memory-server Phase 1: BGE-M3 `embedding_v2` NULL-backfill cron.
//!
//! Drains `file_chunks` and `session_prompts` rows whose `embedding_v2`
//! column is NULL, embeds the source text with the BGE-M3 backbone, and
//! writes back `embedding_v2` + `embedding_signature = 'bge-m3-v1'`.
//!
//! See `docs/memory-server/02-phases.md` Phase 1 for the broader design.
//! pgmcp is BGE-M3/1024-only (ADR-005): the schema is pinned to
//! `bge-m3-v1` at migration time, so there is no cutover step — this cron
//! simply fills any 1024-d `embedding_v2` columns that are still NULL
//! (e.g. rows written before a backbone was warm). The read side is
//! handled in `src/db/queries.rs`.
//!
//! The cron is **off by default** in the daemon's cron registry; the
//! operator enables it once they're ready to backfill. While enabled, it
//! polls on a configurable interval (default 10 minutes per
//! `EmbeddingMigrationConfig`).
//!
//! Each pass embeds at most `batch_size × max_batches` rows so a single
//! tick can't hold the GPU for hours; the next tick picks up where the
//! prior left off (no per-row state — `WHERE embedding_v2 IS NULL` is the
//! cursor).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use pgvector::Vector;
use sqlx::PgPool;
use tracing::{debug, error, info, warn};

use crate::config::EmbeddingsConfig;
use crate::db::queries;
use crate::embed::admission;
use crate::embed::model::{BGE_M3_SIGNATURE, Embedder};
use crate::indexer::contextualize::{ChunkContext, build_context_prefix};
use crate::stats::tracker::StatsTracker;

/// Configuration for the embedding-migration cron pass. Built from the
/// `[memory.embedder]` and `[cron]` config sections by the daemon.
#[derive(Debug, Clone)]
pub struct EmbeddingMigrationConfig {
    /// Embeddings config used to construct the BGE-M3 backbone. Must have
    /// `model = "bge-m3"`.
    pub embeddings: EmbeddingsConfig,
    /// Rows embedded in one forward pass through the model. Default 64;
    /// XLM-RoBERTa-Large self-attention is O(batch · seq²) and 64×512
    /// fits well under the 1.5 GB-ish activation budget on an RTX 4060 Ti.
    pub batch_size: usize,
    /// Cap on the number of batches processed per cron tick across both
    /// tables. Prevents one tick from monopolizing the GPU when the
    /// backlog is large. Default 32 (= 32 × 64 = 2048 rows / tick).
    pub max_batches: usize,
}

impl EmbeddingMigrationConfig {
    pub fn new(mut embeddings: EmbeddingsConfig, batch_size: usize, max_batches: usize) -> Self {
        // The migration cron is BGE-M3-specific. Force the model field so
        // a stale `[memory.embedder] backend = "minilm"` config doesn't
        // accidentally generate 384d vectors here.
        embeddings.model = "bge-m3".into();
        embeddings.dimensions = 1024;
        Self {
            embeddings,
            batch_size: if batch_size == 0 { 64 } else { batch_size },
            max_batches: if max_batches == 0 { 32 } else { max_batches },
        }
    }
}

/// Outcome of one cron pass. Phase 5 C5: extended with four new
/// counters covering the additional tables that the full BGE-M3
/// migration drains beyond Phase 1's file_chunks + session_prompts.
/// Experiment-subsystem Boy-Scout fix: `memory_observations` — the
/// shipped memory subsystem authored this column 1024d-direct but never
/// wrote it, so `memory_semantic_search` returned nothing for agent/LLM
/// observations until this batch began draining the backlog.
#[derive(Debug, Default)]
pub struct MigrationPassReport {
    pub file_chunks_migrated: u64,
    pub session_prompts_migrated: u64,
    pub git_commit_chunks_migrated: u64,
    pub software_pattern_chunks_migrated: u64,
    pub durable_mandates_migrated: u64,
    pub session_mandates_migrated: u64,
    pub memory_observations_migrated: u64,
    /// Experiment subsystem: NULL-embedding backfill for the 1024d-direct
    /// experiment tables (synchronous embed-on-write is the primary path; this
    /// is the robustness net for embed failures / `embed_on_write=false`).
    pub experiments_migrated: u64,
    pub experiment_hypotheses_migrated: u64,
    pub experiment_results_migrated: u64,
    pub experiment_artifacts_migrated: u64,
    pub work_items_migrated: u64,
    /// JSON data tables (name+description vector). Embed-on-write at
    /// data_table_create/_alter is the primary path; this is the net.
    pub data_tables_migrated: u64,
    /// v31 graph-RAG sources: social-mailbox messages, A2A task transcripts,
    /// memory-entity hubs (active rows), and worktree-coordination negotiations.
    /// Cron-backfill is the only embed path for these (no synchronous write-path
    /// embed); they become embedding-bearing arms in `memory_unified_nodes`.
    pub agent_messages_migrated: u64,
    pub a2a_messages_migrated: u64,
    pub memory_entities_migrated: u64,
    pub coordination_requests_migrated: u64,
    pub tool_cards_migrated: u64,
    /// v38 `mcp_tool_catalog`: the server's own tools, embedded for the
    /// `tool_catalog` meta-tool's semantic discovery. Cron-backfill only.
    pub mcp_tool_catalog_migrated: u64,
    /// Phase 2.3: file_chunks whose BGE-M3 learned-sparse vector was backfilled.
    pub file_chunks_sparse_backfilled: u64,
    /// Phase 2.4: file_chunks re-embedded with a contextual-retrieval prefix.
    pub file_chunks_contextualized: u64,
    pub batches_completed: u64,
    /// Number of batches that errored (and are retried on the next tick
    /// because the WHERE clause picks them back up).
    pub errors: u64,
}

/// Run one migration pass. Returns the per-pass report; the caller
/// (`run_or_log`) is responsible for translating into telemetry.
///
/// The function builds an `Embedder` per call. Subsequent calls hit the
/// HF cache and the mmap is essentially free; the actual model upload
/// to GPU happens once per tick.
pub async fn run_embedding_migration_pass(
    pool: &PgPool,
    stats: &StatsTracker,
    config: &EmbeddingMigrationConfig,
) -> Result<MigrationPassReport, sqlx::Error> {
    stats
        .embeddings_migration_runs
        .fetch_add(1, Ordering::Relaxed);

    // Skip the whole pass — including the GPU model upload — only when every
    // backfill this pass performs has drained: the dense backlog
    // (embedding_v2/embedding NULL) AND the contextual re-embed backlog
    // (file_chunks.contextual_text NULL with a dense vector present). Counting
    // the dense backlog alone stranded the contextual leg the instant cutover
    // completed — it runs later in the pass (below), so once dense hit 0 this
    // guard returned every tick and contextual_text froze partway. Sparse is
    // intentionally excluded here: it is gated on `embedder.has_sparse()`
    // (false unless `sparse_linear.pt` is wired into the checkpoint load), so
    // including it would block the short-circuit forever on a dense-only
    // checkpoint and rebuild the embedder for a no-op every tick.
    let dense_backlog = full_backlog_counts(pool).await?.total();
    let contextual_backlog = contextual_backlog_count(pool).await?;
    // Include the sparse backlog in the short-circuit ONLY when the backbone
    // actually ships a learned-sparse head (`sparse_linear.pt`), probed cheaply
    // (once, cached) WITHOUT constructing the embedder. Gate rationale: on a
    // dense-only checkpoint the head is absent and the sparse backlog can never
    // drain, so counting it would keep the pass alive forever and rebuild the
    // embedder for a no-op every tick. When the head IS present, the OLD guard
    // was the bug — once the dense + contextual backlog drained (which it has),
    // this returned on every tick and the sparse-backfill leg below was never
    // reached, leaving `sparse_v2` 100% NULL and the SPLADE RRF leg dead.
    let sparse_backlog = if sparse_head_available() {
        sparse_backlog_count(pool).await?
    } else {
        0
    };
    if dense_backlog == 0 && contextual_backlog == 0 && sparse_backlog == 0 {
        debug!("embedding-migration: dense + contextual + sparse backlog empty; skipping pass");
        return Ok(MigrationPassReport::default());
    }

    // GPU admission: take a resident-copy permit before constructing the
    // embedder so the migration's copy plus the always-on pool workers can't
    // exceed `embeddings.gpu_max_resident_embedders`. Non-blocking — if no slot
    // is free (the pool is using the whole budget) defer to the next tick
    // rather than piling a third BGE-M3 onto a full GPU. Held for the entire
    // pass; released when the embedder is dropped at function exit.
    let _gpu_permit = match admission::try_acquire_owned() {
        admission::Admission::Disabled => None, // CPU mode → proceed unguarded
        admission::Admission::Granted(permit) => Some(permit),
        admission::Admission::Deferred => {
            info!("embedding-migration: GPU embedder budget exhausted; deferring to next tick");
            return Ok(MigrationPassReport::default());
        }
    };

    // Construct the embedder. If model load fails we surface the error so
    // the caller can log; failing here doesn't loop forever because the
    // cron scheduler retries on the next tick.
    let embedder = match Embedder::new(&config.embeddings) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            error!(error = %e, "embedding-migration: failed to construct BGE-M3 embedder");
            stats
                .embeddings_migration_errors
                .fetch_add(1, Ordering::Relaxed);
            // Bubble up as a generic Postgres error type so the caller's
            // signature stays uniform — wrap into a `Database` error.
            return Err(sqlx::Error::Configuration(e.to_string().into()));
        }
    };

    let mut report = MigrationPassReport::default();

    for _ in 0..config.max_batches {
        let drained = migrate_file_chunks_batch(pool, &embedder, config.batch_size).await;
        match drained {
            Ok(n) if n > 0 => {
                report.file_chunks_migrated += n;
                report.batches_completed += 1;
                stats
                    .embeddings_migrated_file_chunks
                    .fetch_add(n, Ordering::Relaxed);
            }
            Ok(_) => break, // backlog drained for file_chunks; move on
            Err(e) => {
                error!(error = %e, "file_chunks migration batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    // Phase 2.3: backfill BGE-M3 learned-sparse vectors for already-dense
    // file_chunks. Only when the embedder exposes a sparse head; purely
    // additive — never touches `embedding_v2`, and downstream search is
    // NULL-tolerant, so dense + BM25 retrieval is unaffected if this lags.
    if embedder.has_sparse() {
        for _ in 0..config.max_batches {
            match backfill_file_chunks_sparse_batch(pool, &embedder, config.batch_size).await {
                Ok(n) if n > 0 => {
                    report.file_chunks_sparse_backfilled += n;
                    report.batches_completed += 1;
                }
                Ok(_) => break,
                Err(e) => {
                    error!(error = %e, "file_chunks sparse backfill batch failed");
                    report.errors += 1;
                    stats
                        .embeddings_migration_errors
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
    }

    // Phase 2.4: contextual re-embed — prepend a deterministic situating prefix
    // (file/symbol/importers) and re-embed `embedding_v2` from prefix||content.
    // Dense leg only (primary semantic signal); NULL-tolerant — un-processed
    // chunks keep their non-contextual embedding, comparable since same
    // model/dim. Runs after symbol-extraction/graph-analysis ideally, but
    // degrades gracefully (thinner prefix) if those lag.
    for _ in 0..config.max_batches {
        match contextualize_file_chunks_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.file_chunks_contextualized += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "file_chunks contextual re-embed batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    for _ in 0..config.max_batches {
        let drained = migrate_session_prompts_batch(pool, &embedder, config.batch_size).await;
        match drained {
            Ok(n) if n > 0 => {
                report.session_prompts_migrated += n;
                report.batches_completed += 1;
                stats
                    .embeddings_migrated_session_prompts
                    .fetch_add(n, Ordering::Relaxed);
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "session_prompts migration batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    // Phase 5 C5: drain the four additional tables that the Phase 1
    // milestone didn't cover. Each follows the same SKIP LOCKED batch
    // pattern as file_chunks / session_prompts so multiple daemon
    // instances or a manual `pgmcp` CLI invocation can run concurrently
    // without double-embedding.
    for _ in 0..config.max_batches {
        match migrate_git_commit_chunks_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.git_commit_chunks_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "git_commit_chunks migration batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }
    for _ in 0..config.max_batches {
        match migrate_software_pattern_chunks_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.software_pattern_chunks_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "software_pattern_chunks migration batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }
    for _ in 0..config.max_batches {
        match migrate_durable_mandates_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.durable_mandates_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "durable_mandates migration batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }
    for _ in 0..config.max_batches {
        match migrate_session_mandates_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.session_mandates_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "session_mandates migration batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    // Boy-Scout fix (experiment subsystem): drain `memory_observations`.
    // The shipped memory server authored `embedding vector(1024)` directly
    // but no writer ever populated it, so every dense memory-retrieval leg
    // (memory_semantic_search / memory_hybrid_search / PPR-vector) filtered
    // `WHERE embedding IS NOT NULL` and returned nothing. Same SKIP LOCKED
    // batch shape as the mandate tables; only active rows (valid_to IS NULL)
    // are embedded, kept consistent with `full_backlog_counts`.
    for _ in 0..config.max_batches {
        match migrate_memory_observations_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.memory_observations_migrated += n;
                report.batches_completed += 1;
                stats
                    .embeddings_migrated_memory_observations
                    .fetch_add(n, Ordering::Relaxed);
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "memory_observations migration batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    // Experiment-subsystem embedding backfill (robustness net for the
    // 1024d-direct experiment tables; synchronous embed-on-write at
    // experiment_open/_decide/_log_artifact is the primary path). The text per
    // table mirrors what those tools embed. `experiments_migrated` etc. are
    // report-only counters (no dedicated StatsTracker field, matching
    // git_commit_chunks / software_pattern_chunks).
    for (table, text_select) in [
        (
            "experiments",
            "coalesce(title,'') || ' ' || coalesce(question,'') || ' ' || coalesce(context,'')",
        ),
        ("experiment_hypotheses", "statement"),
        ("experiment_results", "coalesce(rationale, metric_name)"),
        (
            "experiment_artifacts",
            "coalesce(label,'') || ' ' || left(coalesce(content,''), 280)",
        ),
    ] {
        for _ in 0..config.max_batches {
            match migrate_embedding_table_batch(
                pool,
                &embedder,
                config.batch_size,
                table,
                text_select,
            )
            .await
            {
                Ok(n) if n > 0 => {
                    match table {
                        "experiments" => report.experiments_migrated += n,
                        "experiment_hypotheses" => report.experiment_hypotheses_migrated += n,
                        "experiment_results" => report.experiment_results_migrated += n,
                        _ => report.experiment_artifacts_migrated += n,
                    }
                    report.batches_completed += 1;
                }
                Ok(_) => break,
                Err(e) => {
                    error!(error = %e, table, "experiment embedding backfill batch failed");
                    report.errors += 1;
                    stats
                        .embeddings_migration_errors
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
    }

    // Boy-Scout fix (tracker): drain work_items. Embed-on-write at
    // work_item_create is the primary path, but a transient embed failure left
    // the vector NULL with no backfill — and every tracker semantic-search leg
    // filters `WHERE embedding IS NOT NULL`, so a failed write silently dropped
    // the item from search forever. The text folds the bug-detail sidecar
    // (reproduction / expected-vs-actual / root cause) so re-embedded bugs match
    // the bug-aware embed-on-write recipe.
    for _ in 0..config.max_batches {
        match migrate_embedding_table_batch(
            pool,
            &embedder,
            config.batch_size,
            "work_items",
            "concat_ws(' ', title, body, (SELECT concat_ws(' ', b.reproduction_steps, \
             b.expected_behavior, b.actual_behavior, b.root_cause) \
             FROM work_item_bug_details b WHERE b.item_id = work_items.id))",
        )
        .await
        {
            Ok(n) if n > 0 => {
                report.work_items_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "work_items embedding backfill batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    // JSON data tables: NULL-embedding backfill for the name+description vector
    // (embed-on-write at data_table_create/_alter is the primary path; this is
    // the robustness net for embed failures).
    for _ in 0..config.max_batches {
        match migrate_data_tables_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.data_tables_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "data_tables embedding backfill batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    // v31 graph-RAG sources. `memory_entities` needs valid_to scoping (a
    // dedicated helper, mirroring memory_observations); the message/coordination
    // tables are plain 1024d-direct embed-column tables, so they reuse the generic
    // helper with a per-table text fragment (a2a_messages extracts text from its
    // `parts` JSONB — the SAME expression the node arm labels with, so the vector
    // and label never skew).
    for _ in 0..config.max_batches {
        match migrate_memory_entities_batch(pool, &embedder, config.batch_size).await {
            Ok(n) if n > 0 => {
                report.memory_entities_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "memory_entities embedding backfill batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }
    for (table, text_select) in [
        (
            "agent_messages",
            "concat_ws(' — ', NULLIF(subject,''), body)",
        ),
        (
            "a2a_messages",
            "COALESCE((SELECT string_agg(p->>'text', ' ' ORDER BY ord) \
                       FROM jsonb_array_elements(parts) WITH ORDINALITY AS e(p, ord) \
                       WHERE p->>'type' = 'text'), role)",
        ),
        (
            "coordination_requests",
            "concat_ws(' ', reason, error_excerpt)",
        ),
    ] {
        for _ in 0..config.max_batches {
            match migrate_embedding_table_batch(
                pool,
                &embedder,
                config.batch_size,
                table,
                text_select,
            )
            .await
            {
                Ok(n) if n > 0 => {
                    match table {
                        "agent_messages" => report.agent_messages_migrated += n,
                        "a2a_messages" => report.a2a_messages_migrated += n,
                        "coordination_requests" => report.coordination_requests_migrated += n,
                        _ => {}
                    }
                    report.batches_completed += 1;
                }
                Ok(_) => break,
                Err(e) => {
                    error!(error = %e, table, "v31 graph-RAG embedding backfill batch failed");
                    report.errors += 1;
                    stats
                        .embeddings_migration_errors
                        .fetch_add(1, Ordering::Relaxed);
                    break;
                }
            }
        }
    }

    // Developer-tool catalog (v32 `tool_cards`): same 1024d-direct backfill. The
    // text_select mirrors `tools_catalog::card_content`'s embedded field set so
    // the cron embeds exactly the prose a seed-time edit re-hashed against.
    for _ in 0..config.max_batches {
        match migrate_embedding_table_batch(
            pool,
            &embedder,
            config.batch_size,
            "tool_cards",
            "concat_ws(' ', name, summary, what_it_does, when_to_use, inputs_outputs, \
             invocation, strengths, limitations, availability)",
        )
        .await
        {
            Ok(n) if n > 0 => {
                report.tool_cards_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "tool_cards embedding backfill batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    // The server's own MCP-tool catalog (v38 `mcp_tool_catalog`): same 1024d-direct
    // backfill. The text_select mirrors `db::mcp_tool_catalog`'s embedded prose
    // (name + description) so the cron embeds exactly what a seed-time edit hashed.
    for _ in 0..config.max_batches {
        match migrate_embedding_table_batch(
            pool,
            &embedder,
            config.batch_size,
            "mcp_tool_catalog",
            "concat_ws(' ', name, description)",
        )
        .await
        {
            Ok(n) if n > 0 => {
                report.mcp_tool_catalog_migrated += n;
                report.batches_completed += 1;
            }
            Ok(_) => break,
            Err(e) => {
                error!(error = %e, "mcp_tool_catalog embedding backfill batch failed");
                report.errors += 1;
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }

    if report.file_chunks_migrated > 0
        || report.session_prompts_migrated > 0
        || report.git_commit_chunks_migrated > 0
        || report.software_pattern_chunks_migrated > 0
        || report.durable_mandates_migrated > 0
        || report.session_mandates_migrated > 0
        || report.memory_observations_migrated > 0
        || report.experiments_migrated > 0
        || report.experiment_hypotheses_migrated > 0
        || report.experiment_results_migrated > 0
        || report.experiment_artifacts_migrated > 0
        || report.work_items_migrated > 0
        || report.data_tables_migrated > 0
        || report.agent_messages_migrated > 0
        || report.a2a_messages_migrated > 0
        || report.memory_entities_migrated > 0
        || report.coordination_requests_migrated > 0
        || report.tool_cards_migrated > 0
        || report.mcp_tool_catalog_migrated > 0
    {
        info!(
            file_chunks = report.file_chunks_migrated,
            session_prompts = report.session_prompts_migrated,
            git_commit_chunks = report.git_commit_chunks_migrated,
            software_pattern_chunks = report.software_pattern_chunks_migrated,
            durable_mandates = report.durable_mandates_migrated,
            session_mandates = report.session_mandates_migrated,
            memory_observations = report.memory_observations_migrated,
            experiments = report.experiments_migrated,
            experiment_hypotheses = report.experiment_hypotheses_migrated,
            experiment_results = report.experiment_results_migrated,
            experiment_artifacts = report.experiment_artifacts_migrated,
            work_items = report.work_items_migrated,
            data_tables = report.data_tables_migrated,
            agent_messages = report.agent_messages_migrated,
            a2a_messages = report.a2a_messages_migrated,
            memory_entities = report.memory_entities_migrated,
            coordination_requests = report.coordination_requests_migrated,
            tool_cards = report.tool_cards_migrated,
            mcp_tool_catalog = report.mcp_tool_catalog_migrated,
            batches = report.batches_completed,
            errors = report.errors,
            "embedding-migration pass complete",
        );
    } else {
        debug!(
            errors = report.errors,
            "embedding-migration: no backlog remaining"
        );
    }

    Ok(report)
}

/// Drain up to `batch_size` `file_chunks` rows. Returns the number of
/// rows whose `embedding_v2` was populated by this call (0 = backlog
/// empty).
async fn migrate_file_chunks_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, content FROM file_chunks
         WHERE embedding_v2 IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }

    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };
    if vectors.len() != rows.len() {
        return Err(sqlx::Error::Protocol(format!(
            "embedder returned {} vectors for {} inputs",
            vectors.len(),
            rows.len()
        )));
    }

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE file_chunks
             SET embedding_v2 = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Drain up to `batch_size` `file_chunks` rows that have a dense `embedding_v2`
/// but no `sparse_v2`, computing the BGE-M3 learned-sparse vector for each
/// (graph-roadmap Phase 2.3). Returns the number backfilled (0 = drained).
/// Every BGE-M3 chunk gets a vector (empty when no salient tokens) so it is not
/// re-scanned. `FOR UPDATE SKIP LOCKED` makes concurrent passes safe.
/// Cheaply probe (once, cached) whether the BGE-M3 checkpoint ships a
/// learned-sparse head (`sparse_linear.pt`), so the short-circuit guard can tell
/// whether the sparse backlog is drainable at all — without constructing the
/// GPU-resident embedder. `bge_m3_model_dir()` touches the HF-hub cache, so the
/// result is memoized for the process lifetime.
fn sparse_head_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        crate::embed::model::bge_m3_model_dir()
            .map(|dir| dir.join("sparse_linear.pt").exists())
            .unwrap_or(false)
    })
}

/// Count of `file_chunks` that are dense-embedded but still lack a learned-sparse
/// vector — the sparse-backfill backlog. Mirrors `backfill_file_chunks_sparse_batch`'s
/// `WHERE sparse_v2 IS NULL AND embedding_v2 IS NOT NULL` so the guard's
/// drained-check and the leg's work-selection agree.
async fn sparse_backlog_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM file_chunks WHERE sparse_v2 IS NULL AND embedding_v2 IS NOT NULL",
    )
    .fetch_one(pool)
    .await
}

async fn backfill_file_chunks_sparse_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, content FROM file_chunks
         WHERE sparse_v2 IS NULL AND embedding_v2 IS NOT NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let sparses = match embedder.embed_sparse(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };
    if sparses.len() != rows.len() {
        return Err(sqlx::Error::Protocol(format!(
            "embed_sparse returned {} vectors for {} inputs",
            sparses.len(),
            rows.len()
        )));
    }
    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), sparse) in rows.into_iter().zip(sparses) {
        let Some(sv) = sparse else { continue };
        sqlx::query("UPDATE file_chunks SET sparse_v2 = $1 WHERE id = $2")
            .bind(&sv)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Batches drained per admission cycle in [`drain_sparse_backlog`]. Each cycle
/// holds ONE resident-embedder permit; a larger value amortises the per-cycle
/// model load over more work, a smaller value releases the GPU slot back to the
/// always-on query pool more often. 128 × `batch_size` (≈8k chunks) balances the
/// two: ~90 cycles to drain the initial ~752k backlog, each a few seconds of GPU.
const SPARSE_DRAIN_BATCHES_PER_CYCLE: usize = 128;

/// One-shot: drain the ENTIRE learned-sparse backlog — every dense-embedded
/// `file_chunks` row that still lacks `sparse_v2` — then build the HNSW index so
/// the sparse RRF leg is fast. This is the "local daemon, admission-gated"
/// backfill (P6b): it MUST run in-process because the query side encodes with
/// pgmcp's own candle SPLADE head, and the document side has to match that head
/// bit-for-bit or the sparse leg fuses vectors from two different spaces.
///
/// Admission is cycled, not held: each cycle takes one resident-embedder permit,
/// builds the embedder, drains up to [`SPARSE_DRAIN_BATCHES_PER_CYCLE`] batches,
/// then drops the permit so the query pool can reclaim the GPU slot between
/// cycles (a single multi-hour hold would cap the pool at budget−1 for the whole
/// drain). `FOR UPDATE SKIP LOCKED` in the batch query makes this safe to run
/// alongside the interval cron. Returns the total rows backfilled.
pub async fn drain_sparse_backlog(
    pool: &PgPool,
    stats: &StatsTracker,
    config: &EmbeddingMigrationConfig,
) -> Result<u64, sqlx::Error> {
    if !sparse_head_available() {
        // Benign, by-design: a dense-only checkpoint ships no `sparse_linear.pt`,
        // so there is nothing to backfill (ADR-021 warn! for a "not configured"
        // no-op, not an error).
        warn!(
            "sparse-backfill: backbone has no learned-sparse head (sparse_linear.pt absent); \
             nothing to drain"
        );
        return Ok(0);
    }
    let initial = sparse_backlog_count(pool).await?;
    if initial == 0 {
        // Column already fully populated; still make sure the index exists (a
        // prior drain may have been interrupted before it built one).
        if let Err(e) = ensure_sparse_hnsw_index(pool).await {
            error!(error = %e, "sparse-backfill: HNSW index ensure failed; sparse leg will seq-scan");
        }
        return Ok(0);
    }
    info!(
        backlog = initial,
        "sparse-backfill: draining learned-sparse backlog (admission-gated)"
    );

    let mut total: u64 = 0;
    // Cycle cap: a generous backstop so a pathological non-draining loop can't
    // spin forever (each cycle drains ≥1 batch or breaks on a drained/deferred
    // condition). 100k cycles ≫ the ~90 a full corpus needs.
    for _cycle in 0..100_000usize {
        if sparse_backlog_count(pool).await? == 0 {
            break;
        }
        // One resident-embedder permit for this cycle. If the pool is saturated,
        // back off and retry rather than pile a third BGE-M3 onto a full GPU.
        let _permit = match admission::try_acquire_owned() {
            admission::Admission::Disabled => None, // CPU mode → unguarded
            admission::Admission::Granted(p) => Some(p),
            admission::Admission::Deferred => {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
        };
        let embedder = match Embedder::new(&config.embeddings) {
            Ok(e) => Arc::new(e),
            Err(e) => {
                error!(error = %e, "sparse-backfill: failed to construct BGE-M3 embedder");
                stats
                    .embeddings_migration_errors
                    .fetch_add(1, Ordering::Relaxed);
                return Err(sqlx::Error::Configuration(e.to_string().into()));
            }
        };
        let mut cycle_drained: u64 = 0;
        for _ in 0..SPARSE_DRAIN_BATCHES_PER_CYCLE {
            match backfill_file_chunks_sparse_batch(pool, &embedder, config.batch_size).await {
                Ok(n) if n > 0 => {
                    cycle_drained += n;
                    total += n;
                }
                Ok(_) => break, // this cycle's slice is drained
                Err(e) => {
                    error!(error = %e, "sparse-backfill batch failed");
                    stats
                        .embeddings_migration_errors
                        .fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
            }
        }
        if cycle_drained > 0 {
            let remaining = sparse_backlog_count(pool).await.unwrap_or(-1);
            info!(drained = total, remaining, "sparse-backfill: progress");
        }
        // `_permit` + `embedder` drop here → GPU slot released between cycles.
    }

    // Build the HNSW index now the column is populated — build-after-load is far
    // cheaper than maintaining the index through every backfill UPDATE. Non-fatal:
    // the sparse leg still works via seq-scan if the build fails (e.g. a chunk
    // exceeding pgvector's sparsevec index nnz limit), just slower.
    if let Err(e) = ensure_sparse_hnsw_index(pool).await {
        error!(error = %e, "sparse-backfill: HNSW index build failed; sparse leg will seq-scan");
    }
    info!(total, "sparse-backfill: drained; HNSW index ensured");
    Ok(total)
}

/// Ensure the HNSW index over `file_chunks.sparse_v2` exists, using the
/// inner-product opclass (`sparsevec_ip_ops`) that matches the `<#>` operator the
/// sparse leg ranks by. Built `CONCURRENTLY` (never blocks writes on the live
/// table) via autocommit — `CREATE INDEX CONCURRENTLY` forbids a wrapping
/// transaction, the same discipline as the v72 FK-index migration. Idempotent
/// and INVALID-index-safe: a VALID index short-circuits; an INVALID leftover from
/// an aborted prior build is dropped and rebuilt; an absent one is created. This
/// deliberately does NOT unconditionally `DROP` (that would rebuild the good
/// index on every daemon start).
async fn ensure_sparse_hnsw_index(pool: &PgPool) -> Result<(), sqlx::Error> {
    let existing_valid: Option<bool> = sqlx::query_scalar(
        "SELECT i.indisvalid
           FROM pg_class c
           JOIN pg_index i ON i.indexrelid = c.oid
          WHERE c.relname = 'ix_file_chunks_sparse_v2_hnsw'",
    )
    .fetch_optional(pool)
    .await?;
    match existing_valid {
        Some(true) => return Ok(()), // already built and valid — nothing to do
        Some(false) => {
            // Aborted prior CONCURRENTLY build left an INVALID index; clear it so
            // the rebuild converges.
            sqlx::query("DROP INDEX IF EXISTS ix_file_chunks_sparse_v2_hnsw")
                .execute(pool)
                .await?;
        }
        None => {} // absent → create below
    }
    sqlx::query(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS ix_file_chunks_sparse_v2_hnsw \
         ON file_chunks USING hnsw (sparse_v2 sparsevec_ip_ops)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Drain up to `batch_size` `file_chunks` with a dense `embedding_v2` but no
/// `contextual_text`, prepend the deterministic contextual prefix, and
/// re-embed `embedding_v2` from `prefix || content` (graph-roadmap Phase 2.4).
/// Stamps `contextual_text` (empty string when no context) so the row is not
/// re-processed. Returns the number contextualized (0 = drained).
async fn contextualize_file_chunks_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows = queries::get_chunks_needing_context(pool, batch_size as i32).await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut prefixes: Vec<String> = Vec::with_capacity(rows.len());
    let mut prefixed: Vec<String> = Vec::with_capacity(rows.len());
    for r in &rows {
        let ctx = ChunkContext {
            relative_path: r.relative_path.clone(),
            language: r.language.clone(),
            symbol_kind: r.symbol_kind.clone(),
            symbol_name: r.symbol_name.clone(),
            symbol_signature: r.symbol_signature.clone(),
            topics: Vec::new(),
            importer_count: r.importer_count,
        };
        let prefix = build_context_prefix(&ctx);
        prefixed.push(format!("{prefix}{}", r.content));
        prefixes.push(prefix);
    }
    let texts: Vec<&str> = prefixed.iter().map(|s| s.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };
    if vectors.len() != rows.len() {
        return Err(sqlx::Error::Protocol(format!(
            "embed returned {} vectors for {} inputs",
            vectors.len(),
            rows.len()
        )));
    }
    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((r, prefix), vec) in rows.iter().zip(prefixes).zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE file_chunks
             SET embedding_v2 = $1, contextual_text = $2, embedding_signature = $3
             WHERE id = $4",
        )
        .bind(&v)
        .bind(prefix.as_str())
        .bind(BGE_M3_SIGNATURE)
        .bind(r.id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Drain up to `batch_size` `session_prompts` rows. Returns the number of
/// rows migrated.
async fn migrate_session_prompts_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, prompt_text FROM session_prompts
         WHERE embedding_v2 IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }

    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE session_prompts
             SET embedding_v2 = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Phase 5 C5: drain `git_commit_chunks`. Writes 1024d BGE-M3
/// embeddings into the new `embedding_v2` column with
/// `embedding_signature = 'bge-m3-v1'`.
async fn migrate_git_commit_chunks_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, content FROM git_commit_chunks
         WHERE embedding_v2 IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };
    if vectors.len() != rows.len() {
        return Err(sqlx::Error::Protocol(format!(
            "embedder returned {} vectors for {} inputs",
            vectors.len(),
            rows.len()
        )));
    }

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE git_commit_chunks
             SET embedding_v2 = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Phase 5 C5: drain `software_pattern_chunks` (~600 rows; usually
/// finishes in a single tick).
async fn migrate_software_pattern_chunks_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, content FROM software_pattern_chunks
         WHERE embedding_v2 IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE software_pattern_chunks
             SET embedding_v2 = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Phase 5 C5: populate `durable_mandates.embedding` (already 1024d-
/// shaped per the Phase 1 schema; no `_v2` column needed). The mandate
/// tables were created with the target shape directly but never had a
/// writer; this batch helper closes that gap.
async fn migrate_durable_mandates_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, imperative FROM durable_mandates
         WHERE embedding IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE durable_mandates
             SET embedding = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Phase 5 C5: populate `session_mandates.embedding`. Same shape as
/// `migrate_durable_mandates_batch`. The session mandate dedupe in
/// `sessions::mark_near_duplicate_superseded` does NOT consume this
/// embedding (it runs the in-process DynamicDawgChar dedup from
/// Phase 3), but the memory-server reranker and PPR helpers do once the
/// column is backfilled.
async fn migrate_session_mandates_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, imperative FROM session_mandates
         WHERE embedding IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE session_mandates
             SET embedding = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Boy-Scout fix (experiment subsystem): populate `memory_observations.embedding`.
/// The memory server (`ensure_memory_phase2_tables`) authored this column
/// 1024d-direct but shipped without a writer — `extractor_worker`/`reflect`
/// only ever set provenance, never the vector — so every dense memory
/// retrieval path silently returned nothing. Same SKIP LOCKED batch shape as
/// `migrate_durable_mandates_batch`, scoped to active rows (`valid_to IS NULL`)
/// so it stays consistent with `full_backlog_counts` and never embeds a
/// soft-deleted/superseded observation.
async fn migrate_memory_observations_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, content FROM memory_observations
         WHERE embedding IS NULL AND valid_to IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE memory_observations
             SET embedding = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// NULL-`embedding` backfill for `memory_entities` (the v31 KB-entity hub
/// vector: name + entity_type). Scoped to active rows (`valid_to IS NULL`) so it
/// stays consistent with `full_backlog_counts` and never embeds a superseded
/// entity. Same SKIP LOCKED batch shape as `migrate_memory_observations_batch`.
async fn migrate_memory_entities_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, concat_ws(' ', name, entity_type) AS t FROM memory_entities
         WHERE embedding IS NULL AND valid_to IS NULL
         ORDER BY id
         LIMIT $1
         FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };

    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE memory_entities
             SET embedding = $1, embedding_signature = $2
             WHERE id = $3",
        )
        .bind(&v)
        .bind(BGE_M3_SIGNATURE)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Generic NULL-`embedding` backfill for a 1024d-direct table. `table` and
/// `text_select` are TRUSTED, hardcoded-per-call-site SQL fragments (no user
/// input → no injection); `text_select` must `coalesce` to non-NULL text.
/// Same SKIP LOCKED batch shape as the mandate/observation backfills. Used for
/// the experiment subsystem's `experiments`/`experiment_hypotheses`/
/// `experiment_results`/`experiment_artifacts` embedding columns.
async fn migrate_embedding_table_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
    table: &str,
    text_select: &str,
) -> Result<u64, sqlx::Error> {
    let select_sql = format!(
        "SELECT id, {text_select} AS t FROM {table}
         WHERE embedding IS NULL
         ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED"
    );
    let rows: Vec<(i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(select_sql.as_str()))
        .bind(batch_size as i64)
        .fetch_all(pool)
        .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };
    let update_sql =
        format!("UPDATE {table} SET embedding = $1, embedding_signature = $2 WHERE id = $3");
    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(sqlx::AssertSqlSafe(update_sql.as_str()))
            .bind(&v)
            .bind(BGE_M3_SIGNATURE)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// NULL-`embedding` backfill for `data_tables` (the name+description vector
/// powering `data_table_search`). Synchronous embed-on-write at
/// `data_table_create`/`_alter` is the primary path; this is the robustness net
/// for embed failures. Stamps the `data-table-v1` signature to match
/// embed-on-write — a feature tag distinct from `bge-m3-v1` only in name; the
/// model and dimensionality are identical. Same SKIP LOCKED batch shape as the
/// mandate/observation backfills.
async fn migrate_data_tables_batch(
    pool: &PgPool,
    embedder: &Arc<Embedder>,
    batch_size: usize,
) -> Result<u64, sqlx::Error> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, coalesce(name,'') || ' ' || coalesce(description,'') AS t
         FROM data_tables
         WHERE embedding IS NULL
         ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(batch_size as i64)
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<&str> = rows.iter().map(|(_, c)| c.as_str()).collect();
    let vectors = match embedder.embed(&texts) {
        Ok(v) => v,
        Err(e) => return Err(sqlx::Error::Configuration(e.to_string().into())),
    };
    let mut tx = pool.begin().await?;
    let mut count = 0_u64;
    for ((id, _), vec) in rows.into_iter().zip(vectors) {
        let v = Vector::from(vec);
        sqlx::query(
            "UPDATE data_tables SET embedding = $1, embedding_signature = $2 WHERE id = $3",
        )
        .bind(&v)
        .bind("data-table-v1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Daemon-facing entry point. Logs and swallows errors so a single bad
/// tick doesn't kill the cron thread.
pub async fn run_or_log(
    pool: Arc<PgPool>,
    stats: Arc<StatsTracker>,
    config: EmbeddingMigrationConfig,
) {
    if let Err(e) = run_embedding_migration_pass(&pool, &stats, &config).await {
        error!(error = %e, "embedding-migration pass failed");
    }
}

// ============================================================================
// Operator helpers
// ============================================================================

/// Returns true once every BGE-M3-migration-bearing table is fully
/// drained (zero rows with `embedding_v2 IS NULL`, or for the
/// 1024d-direct tables — mandates, `memory_observations`, and the
/// experiment tables — zero un-embedded rows).
///
/// Phase 5 C5 extended the Phase 1 check from 2 tables to 6; the
/// experiment subsystem brought it to 11, then work_items + data_tables to 13,
/// and the v31 graph-RAG sources (agent_messages, a2a_messages, memory_entities
/// — active rows only, coordination_requests) to 17, and the v32 tool_cards
/// catalog to 18: file_chunks, session_prompts,
/// git_commit_chunks, software_pattern_chunks, durable_mandates,
/// session_mandates, memory_observations (active rows only), experiments,
/// experiment_hypotheses, experiment_results, experiment_artifacts, work_items,
/// data_tables, agent_messages, a2a_messages, memory_entities (active rows only),
/// coordination_requests, tool_cards.
/// Reports whether the 1024-d `embedding_v2` backfill has fully drained
/// across every bearing table — true means no rows are left with a NULL
/// (or otherwise un-embedded) 1024-d column.
///
/// Cheap to call: counts NULLs over partial indices.
pub async fn migration_complete(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let counts = full_backlog_counts(pool).await?;
    Ok(counts.total() == 0)
}

/// Per-table backlog counts. Gives a row-level picture of how many
/// `embedding_v2` columns the cron still has to fill; `migration_complete`
/// is the cheap boolean wrapper around `total() == 0`.
#[derive(Debug, Default, Clone, Copy, sqlx::FromRow)]
pub struct BacklogCounts {
    pub file_chunks: i64,
    pub session_prompts: i64,
    pub git_commit_chunks: i64,
    pub software_pattern_chunks: i64,
    pub durable_mandates: i64,
    pub session_mandates: i64,
    pub memory_observations: i64,
    pub experiments: i64,
    pub experiment_hypotheses: i64,
    pub experiment_results: i64,
    pub experiment_artifacts: i64,
    pub work_items: i64,
    pub data_tables: i64,
    pub agent_messages: i64,
    pub a2a_messages: i64,
    pub memory_entities: i64,
    pub coordination_requests: i64,
    pub tool_cards: i64,
    pub mcp_tool_catalog: i64,
}

impl BacklogCounts {
    pub fn total(&self) -> i64 {
        self.file_chunks
            + self.session_prompts
            + self.git_commit_chunks
            + self.software_pattern_chunks
            + self.durable_mandates
            + self.session_mandates
            + self.memory_observations
            + self.experiments
            + self.experiment_hypotheses
            + self.experiment_results
            + self.experiment_artifacts
            + self.work_items
            + self.data_tables
            + self.agent_messages
            + self.a2a_messages
            + self.memory_entities
            + self.coordination_requests
            + self.tool_cards
            + self.mcp_tool_catalog
    }
}

/// Read the per-table backlog. One round trip via eighteen COUNT(*) probes.
pub async fn full_backlog_counts(pool: &PgPool) -> Result<BacklogCounts, sqlx::Error> {
    // Corpus-scale: eighteen COUNT(*) probes (file_chunks alone is millions of
    // rows) can exceed the pool's 30 s default; lift the timeout for this read.
    let mut tx = crate::db::pool::begin_heavy(pool, "600s", "embedding-migration").await?;
    let counts = sqlx::query_as::<_, BacklogCounts>(
        "SELECT
            (SELECT COUNT(*) FROM file_chunks            WHERE embedding_v2 IS NULL) AS file_chunks,
            (SELECT COUNT(*) FROM session_prompts        WHERE embedding_v2 IS NULL) AS session_prompts,
            (SELECT COUNT(*) FROM git_commit_chunks      WHERE embedding_v2 IS NULL) AS git_commit_chunks,
            (SELECT COUNT(*) FROM software_pattern_chunks WHERE embedding_v2 IS NULL) AS software_pattern_chunks,
            (SELECT COUNT(*) FROM durable_mandates       WHERE embedding    IS NULL) AS durable_mandates,
            (SELECT COUNT(*) FROM session_mandates       WHERE embedding    IS NULL) AS session_mandates,
            (SELECT COUNT(*) FROM memory_observations    WHERE embedding    IS NULL AND valid_to IS NULL) AS memory_observations,
            (SELECT COUNT(*) FROM experiments            WHERE embedding    IS NULL) AS experiments,
            (SELECT COUNT(*) FROM experiment_hypotheses  WHERE embedding    IS NULL) AS experiment_hypotheses,
            (SELECT COUNT(*) FROM experiment_results     WHERE embedding    IS NULL) AS experiment_results,
            (SELECT COUNT(*) FROM experiment_artifacts   WHERE embedding    IS NULL) AS experiment_artifacts,
            (SELECT COUNT(*) FROM work_items             WHERE embedding    IS NULL) AS work_items,
            (SELECT COUNT(*) FROM data_tables            WHERE embedding    IS NULL) AS data_tables,
            (SELECT COUNT(*) FROM agent_messages         WHERE embedding    IS NULL) AS agent_messages,
            (SELECT COUNT(*) FROM a2a_messages           WHERE embedding    IS NULL) AS a2a_messages,
            (SELECT COUNT(*) FROM memory_entities        WHERE embedding    IS NULL AND valid_to IS NULL) AS memory_entities,
            (SELECT COUNT(*) FROM coordination_requests  WHERE embedding    IS NULL) AS coordination_requests,
            (SELECT COUNT(*) FROM tool_cards             WHERE embedding    IS NULL) AS tool_cards,
            (SELECT COUNT(*) FROM mcp_tool_catalog       WHERE embedding    IS NULL) AS mcp_tool_catalog",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(counts)
}

/// Count `file_chunks` still needing a contextual re-embed (graph-roadmap
/// Phase 2.4). This MUST mirror the exact selectable set of
/// `queries::get_chunks_needing_context` — the INNER `JOIN indexed_files`,
/// `contextual_text IS NULL`, and `embedding_v2 IS NOT NULL` — so the
/// short-circuit in `run_embedding_migration_pass` never diverges from what the
/// drain can actually process. If this counted rows the drain can't reach (e.g.
/// chunks orphaned from `indexed_files`), the pass would spin forever rebuilding
/// the embedder; if it counted fewer, contextual would be stranded again.
///
/// Distinct from `full_backlog_counts` (dense embeddings): contextual is an
/// additive re-embed of already-dense rows, so it is tracked separately and the
/// guard ORs the two backlogs.
async fn contextual_backlog_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
    // Corpus-scale: the full-corpus COUNT(*) join can exceed the pool's 30 s
    // default; lift the timeout for this read.
    let mut tx = crate::db::pool::begin_heavy(pool, "600s", "embedding-migration").await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM file_chunks c
         JOIN indexed_files f ON f.id = c.file_id
         WHERE c.contextual_text IS NULL AND c.embedding_v2 IS NOT NULL",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(count)
}
