# ADR-037 — Dense ANN on pgvectorscale StreamingDiskANN + SBQ

- **Status:** Accepted 2026-07-19; **disabled by default 2026-07-20** after a
  pgvectorscale 0.9.0 per-scan memory leak OOM-killed the host — see the
  **2026-07-20 status update** at the end of this ADR. The decision (SBQ coarse →
  exact rerank) stands; only its *default activation* is reverted pending an
  upstream fix.
- **Date:** 2026-07-19
- **Supersedes:** the HNSW dense-ANN index on `file_chunks.embedding_v2`
  (`idx_file_chunks_embedding_v2`), when pgvectorscale is available.
- **Relates:** ADR-005 (BGE-M3/1024 pinning); the `ensure_memory_v2_hnsw_index`
  every-boot index maintainer (`src/db/migrations.rs`).

## Context

`file_chunks.embedding_v2` (~752k × `vector(1024)`, 4 bytes/dim) is served by a
pgvector **HNSW** index. HNSW keeps the full fp32 proximity graph **resident in
RAM**, which dominates the daemon's memory and drives the `semantic_search` p95
latency (measured 15.9 s / 30 s p95 in the telemetry that motivated this program).

The plan proposed two ways to cut this: a **Matryoshka 256-d prefix** coarse index,
or **pgvectorscale SBQ**. Investigation invalidated the first and, initially, the
second:

- **BGE-M3's dense head is not Matryoshka-trained.** MRL (Kusupati et al., NeurIPS
  2022) applies the loss at nested prefix dimensions so a truncated prefix is itself
  a valid embedding. BGE-M3's 1024-d dense vector is monolithic (its three modes are
  dense / sparse / ColBERT, not nested dims), so truncating to 256-d discards ~¾ of
  the signal with no ranking guarantee. The 256-d-prefix path is unsound *for this
  model*.
- **pgvectorscale was not installed** at first. The user then installed
  `vectorscale 0.9.0` and enabled it in the `pgmcp` database, making the SBQ path
  viable.

## Decision

**Adopt pgvectorscale StreamingDiskANN with SBQ as the dense ANN for
`file_chunks.embedding_v2`.** SBQ (Statistical Binary Quantization) compresses each
vector to a compact **binary code** for a fast, memory-light coarse scan, then
**reranks the top candidates against the full-precision vectors**. This is exactly
the plan's "cheap coarse → exact rerank" goal — achieved by *data-driven
quantization*, not dimension truncation, so it needs **no MRL**. StreamingDiskANN is
also disk-friendly (streams the graph rather than holding it fully resident),
directly attacking the RAM + p95 problem.

### Graceful, extension-gated migration (`v76`)

`CREATE EXTENSION vectorscale` is `superuser = true` and **per-database**; the
`pgmcp` role cannot self-create it, and creating it in the default `postgres`
database does **not** enable it for the `pgmcp` database. So `v76` is **graceful**:

- It builds the diskann index **only when the `diskann` access method exists in the
  current database** (i.e. a superuser has run `CREATE EXTENSION vectorscale CASCADE`
  in the `pgmcp` DB). Otherwise it logs a one-line notice (ADR-021 `warn!` — an
  optional-feature no-op) and keeps HNSW. It converges on the next boot once the
  extension is enabled. No config flag: the operator controls activation by
  creating (or not) the extension.
- The index is built `CONCURRENTLY` (no write-lock on the live 752k-row table),
  under `apply_step`'s no-transaction body — same discipline as v72/v75. It is
  idempotent + INVALID-index-safe (DROP-IF-EXISTS a prior aborted remnant first).

### Replace, don't duplicate

Keeping both an HNSW and a diskann index would **defeat the memory goal** (HNSW stays
resident). So once the diskann index is built and **valid**, `v76` **drops the HNSW
index** to reclaim its RAM. The drop is guarded on the diskann index's `indisvalid`,
so a failed/aborted build leaves the HNSW fallback intact.

### Making the every-boot HNSW maintainer diskann-aware

`ensure_memory_v2_hnsw_index` rebuilds the `file_chunks` HNSW index whenever the
`[vector]` params (`hnsw_m` / `hnsw_ef_construction`) change. Left alone, a future
param change would **resurrect** the HNSW index `v76` dropped. So its `file_chunks`
block now **skips the HNSW build when a diskann index owns `file_chunks.embedding_v2`**.
(The `session_prompts` / `durable_mandates` HNSW indexes are untouched — those tables
are small and `v76` does not migrate them.)

**Ordering note:** `ensure_memory_v2_hnsw_index` runs *before* the `apply_step(76)`
diskann build in the startup sequence. On the single first-enable boot, if the
`[vector]` params *also* changed that same boot, `ensure` may rebuild HNSW just
before `v76` drops it — wasteful but correct, and a rare edge. On every subsequent
boot, the diskann index is present, so `ensure` skips the HNSW build and `apply_step`
skips (version 76 already recorded). Guarding `ensure` on the *diskann index* (not
merely the AM) keeps an HNSW fallback until diskann definitely exists.

### No query-path change

The search SQL is unchanged: the planner serves the same `<=>` cosine operator from
whichever index exists, so `ORDER BY embedding_v2 <=> $1` transparently uses the
diskann index once built. The existing `SET LOCAL hnsw.ef_search` is a harmless
no-op under diskann (a pgvector GUC, always valid). StreamingDiskANN's default query
parameters (rescore + search-list-size) give good recall out of the box; tuning them
via config is left as a follow-up if recall measurement shows a need.

## Consequences

- With `vectorscale` enabled in the `pgmcp` DB, the next verified daemon restart
  builds the diskann+SBQ index (a few minutes on 752k rows, CONCURRENTLY), then drops
  the HNSW index — halving the ANN's resident memory and cutting the semantic_search
  p95, with recall preserved by the built-in full-precision rerank.
- A stock install without the extension is unaffected: `v76` is a logged no-op and
  HNSW continues to serve. The feature is purely opt-in via the extension.
- **Deployment prerequisite (one-time, superuser):**
  `sudo -u postgres psql -d pgmcp -c "CREATE EXTENSION IF NOT EXISTS vectorscale CASCADE;"`
  — note the `-d pgmcp`; enabling it in the `postgres` database does nothing for pgmcp.
- **Operational risk:** after the HNSW drop, if pgvectorscale is later removed/broken,
  the diskann index becomes unusable and there is no HNSW fallback → seq-scan until an
  index is rebuilt. This is the accepted cost of adopting the better index; the
  guarded drop (only after diskann is valid) bounds it to a deliberate migration.

## Verification

1. `v76` version-stability unit test.
2. Post-restart (extension enabled): the daemon log shows `v76 diskann_ann: building
   StreamingDiskANN + SBQ index …` then `dropped the HNSW index … to reclaim RAM`;
   `\d file_chunks` shows `idx_file_chunks_embedding_v2_diskann` (USING diskann) and
   no `idx_file_chunks_embedding_v2`. `EXPLAIN` of a semantic query shows an
   Index Scan using the diskann index.
3. Re-run the retrieval eval: recall@10 holds (the SBQ rerank preserves it) while the
   ANN's resident memory and p95 latency fall.
4. A `[vector]` param change with diskann present does NOT rebuild the file_chunks
   HNSW (the diskann-aware guard in `ensure_memory_v2_hnsw_index`).

---

## Status update (2026-07-20): diskann disabled by default — per-scan memory leak

**One day after this ADR shipped, six PostgreSQL backends grew to 7.6–19.5 GB
(≈82 GB) and the host OOM'd.** Root cause: pgvectorscale 0.9.0's diskann **scan**
leaks memory per scan (the visible `resource was not closed: TupleDesc (17176,-1)`
warning plus a co-located, unreclaimed allocation on the scan-teardown path), which
accumulated in pgmcp's long-lived pooled backends once every dense `semantic_search`
and the LATERAL-kNN crons were routed onto the diskann index. The "benign… no memory
growth" claim in commit `b7ada13` was wrong. Full analysis:
`docs/scientific-ledger/oom-pgvectorscale-diskann-2026-07-20.md`.

**What changed** (decision "HNSW now, patch diskann later"):

- Dense-ANN backend is now a config choice — **`[vector] dense_ann_backend`**
  (`hnsw` default, `diskann` opt-in). `ensure_file_chunks_hnsw_dense_ann` is the
  reversion path (rebuild HNSW on index-absence, then `DROP INDEX CONCURRENTLY` the
  diskann index); `ensure_file_chunks_diskann_index` early-returns unless the flag is
  `diskann`. The two `ensure_*` functions are dispatched from `cli::daemon` on the flag.
- Backend-memory guardrails (defense-in-depth): shorter `pool_max_lifetime_secs`
  (recycle to reclaim leaked backend RSS), pinned per-backend `work_mem` /
  `max_parallel_workers_per_gather`, and **finite** build `statement_timeout`s
  (the `diskann_build_statement_timeout_secs` / `hnsw_build_statement_timeout_secs`
  knobs replace the former `0`/unlimited).
- The `DropPgrxTupleDescLeak` log filter now **counts** suppressed notices
  (`pgrx_tupledesc_leak_dropped_count`, surfaced in the memory-watchdog pressure log)
  instead of silently muting.

**Re-enable criteria for `dense_ann_backend = "diskann"`:** patch the pgvectorscale
source leak (upstream `main` has no fix), rebuild + re-index, and **verify a single
backend's RSS stays flat over ≥N thousand diskann scans under sustained load**. Until
then the "Consequences" HNSW-drop above is intentionally reversed: HNSW is the
resident dense-ANN and the operational-risk trade-off is re-evaluated with the leak
fixed.
