# ADR-036 — Per-chunk extractive summaries (batch on `sparky`, served locally)

- **Status:** Accepted (P6c, Part II Phase C of the log-review / agent-productivity program)
- **Date:** 2026-07-18
- **Relates:** ADR-035 (sibling sparse-retrieval activation — the "what runs local vs.
  on sparky" split originates there); the P5 token-efficiency family
  (`result_shaping.rs`); `src/llm/remote.rs` (the remote OpenAI-compatible client).

## Context

Every `semantic_search` / `hybrid_search` hit ships the chunk's **full body**. For a
wide surveying pass ("what are the pieces of the auth flow?") an agent pays for
kilobytes of code per hit just to learn *what each hit is* before drilling into the
one that matters. The plan's P6c lever: precompute a **1–2 line extractive summary**
per chunk ("defines the RRF fusion for hybrid_search", "SQL migration adding the
sparse_v2 column") and let a caller ask for the summary instead of the body — a
10–40× token reduction per hit on survey passes.

Generation is expensive at corpus scale (~752k chunks × one LLM call) and must not
touch the contended local 8 GiB GPU (the BGE-M3 embedder pool owns it). pgmcp already
has a remote OpenAI-compatible client (`RemoteOpenAiExtractor`, `src/llm/remote.rs`)
that can reach the `sparky` DGX — but it had **no batching, retry, or concurrency**,
`invoke()` was private + prompt-hardwired, and nothing wired config → its
`PGMCP_LLM_*` env. And there was **no `chunk_summary` column** and **no batch job**.

## Decision

**1 — A `chunk_summary` column, filled by a background BATCH; the live path only
READS it.** Migration `v75` adds `file_chunks.chunk_summary TEXT` +
`chunk_summary_sig TEXT` (both nullable). A summary is generated once, offline, and
stored; `semantic_search` / `hybrid_search` serve it locally with a plain column
read. This is the ADR-035 split applied cleanly: a per-chunk summary is
**query-independent**, so unlike the sparse-vector backfill (which had a hard
query-time fidelity coupling to the local head and thus stayed local) it is safe to
offload to `sparky`. The live query path never calls an LLM.

**2 — Off by default; the operator supplies the endpoint.** `[summary] enabled =
false` by default. The batch also refuses (with a clear `warn!`) when `base_url` /
`model` are unset. So a stock install is fully inert — the column stays NULL, and the
serving path transparently falls back to the body. The user points `[summary]` at
sparky (`base_url = http://localhost:8001/v1`, `model = deepseek-v4-flash` / `qwen3`)
at deploy time; this is deployment config, not a code decision.

**3 — Signature-gated regeneration.** `chunk_summary_sig = <model>/<prompt_version>`.
The drain re-selects any row whose stored sig differs from the current one, so a
prompt bump (`SUMMARY_PROMPT_VERSION`) or a model change re-arms the backlog by
signature mismatch — the exact idiom `embedding_signature` uses for dense vectors.

**4 — Content-change invalidation.** The three `file_chunks` content-upsert paths
(`src/db/queries/chunks.rs`) now `SET chunk_summary = CASE WHEN content IS DISTINCT
FROM EXCLUDED.content THEN NULL ELSE chunk_summary END` (and likewise the sig). A
re-index that changes a chunk's content drops its stale summary so the batch
regenerates it; re-indexing identical content preserves the summary (no wasted LLM
call). The DELETE+INSERT `replace_file_chunks` path is already safe (new rows are
NULL).

**5 — Cursor-based drain, not row locks.** `drain_chunk_summary_backlog`
(`src/cron/chunk_summary.rs`) advances a monotonic `id > cursor` window rather than
`FOR UPDATE SKIP LOCKED`: a batch's LLM calls take tens of seconds each, and holding a
row lock (idle-in-transaction) across them would be pathological. Each write is a
guarded `UPDATE … WHERE id = $ AND chunk_summary_sig IS DISTINCT FROM $sig`, so a
concurrent drain at worst wastes a duplicate call. The cursor also guarantees
**termination**: a chunk whose LLM call fails every retry is left NULL and retried on
the *next* drain (a later daemon start or the interval cron), never spun on within a
run.

**6 — Bounded concurrency + retry.** `ureq` is synchronous, so each call runs on a
`spawn_blocking` task; a `Semaphore(concurrency)` bounds simultaneous in-flight
requests to sparky, and per-chunk capped-exponential-backoff retry
(`max_retries`, default 3) absorbs transient 5xx / timeout / transport errors. No GPU
admission gating — the work is entirely remote.

**7 — Two triggers, both `[summary] enabled`-gated.** A one-shot startup drain
(`backfill_on_start`, default true), detached so it never delays serving-readiness
(mirrors the sparse backfill); and an optional recurring `chunk-summary` cron
(`interval_secs > 0`) that keeps new / content-changed chunks fresh without a restart.

**8 — Opt-in serving (`body="summary"`), full body by default.** The `body` param on
`semantic_search` / `hybrid_search` defaults to `"full"` (today's behavior — zero
surprise when the batch finishes). `"summary"` swaps each hit's `chunk_content` for
its summary via `result_shaping::apply_summary_body`, with a transparent per-chunk
fallback to the body for not-yet-summarized chunks. `chunk_summary` is
`#[serde(skip_serializing)]` — it is the *source* the swap reads, never a separate
emitted field, so the response shape is identical in both modes and full-body hits
pay no extra tokens.

### Why opt-in (not summary-by-default)

The user chose opt-in explicitly. Defaulting to summaries would silently change what
*every* agent sees from *every* search the moment the batch completed — some agents
rely on seeing code in results. Opt-in keeps the default non-surprising while making
the token win fully available on demand; the default can be flipped later with a
one-line change if desired.

## Consequences

- With `[summary]` configured and `enabled`, the startup drain populates
  `chunk_summary` in the background (bounded, retried, cursor-terminating). Agents opt
  into 10–40× smaller survey results via `body="summary"`.
- Stock installs are unaffected: column NULL, serving falls back to the body, no LLM
  contacted.
- A prompt/model change re-summarizes cleanly (signature mismatch); a content change
  invalidates precisely (only changed chunks).
- **Known trade-off:** a chunk whose LLM call fails all retries stays NULL and serves
  its body until a later drain succeeds — availability degrades gracefully rather than
  blocking. Persistent-failure chunks are simply re-attempted each drain (cheap
  relative to the corpus).
- **Cost:** the one-time backfill is ~752k remote completions — hours of background,
  concurrency-bounded remote LLM, invisible to interactive latency. Steady-state cost
  is proportional to churn (only re-indexed/changed chunks).
- Observability: `stats.chunk_summaries_generated` / `chunk_summary_errors` counters;
  `chunk-summary: progress` logs with a falling `remaining`.

## Verification

1. Unit: `apply_summary_body` swaps only under `body="summary"` + present, else falls
   back (`result_shaping.rs` tests, run on every host); `chunk_summary` never
   serializes directly; the summary prompt truncates oversized content; the signature
   pins model + prompt version; `clean_summary` collapses whitespace + bounds length
   (`chunk_summary.rs` tests).
2. Migration `v75` adds both columns idempotently.
3. Post-deploy (with `[summary]` pointed at sparky + `enabled`): `SELECT count(*)
   FILTER (WHERE chunk_summary IS NOT NULL) FROM file_chunks` climbs from 0; the drain
   logs `chunk-summary: progress`; `semantic_search {body:"summary"}` returns compact
   summaries in place of bodies, and unchanged for `body:"full"`.
4. Invalidation: re-index a file with changed content → its chunks' `chunk_summary`
   goes NULL and re-generates; re-index identical content → summary preserved.
