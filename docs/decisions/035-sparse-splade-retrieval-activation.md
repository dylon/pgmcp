# ADR-035 — Activating BGE-M3 learned-sparse (SPLADE) retrieval

- **Status:** Accepted (P6b, Part II Phase C of the log-review / agent-productivity program)
- **Date:** 2026-07-18
- **Supersedes/relates:** ADR-005 (BGE-M3/1024 pinning), the `hybrid_search` RRF
  design in `src/mcp/tools/tool_hybrid_search.rs`, and the dense/contextual
  embedding-migration cron (`src/cron/embedding_migration.rs`).

## Context

pgmcp indexes every chunk's **dense** BGE-M3 vector (`file_chunks.embedding_v2`,
1024-d) and, since the BGE-M3 checkpoint gained a learned-sparse head
(`sparse_linear.pt`), *has all the code* to also store a **learned-sparse**
(SPLADE-style) vector per chunk (`file_chunks.sparse_v2 sparsevec(250002)`) and to
fuse a sparse leg into retrieval. Yet:

- `sparse_v2` was **100 % NULL** (0 of 752,303 chunks). The only writer is the
  daemon `embedding-migration` cron, which is **off by default**
  (`embedding_migration_interval_secs = 0`) and — until this change — the short-
  circuit guard skipped the sparse leg once the dense/contextual backlog drained.
  There was **no one-shot backfill trigger** and no CLI subcommand.
- The coded sparse RRF leg existed **only on `/api/search`**
  (`db::queries::hybrid_search_chunks`, keyed on a `query_sparse` argument). The
  MCP `hybrid_search` tool — the surface agents actually call — re-implements RRF
  inline over just **three** legs (BM25 text, dense semantic, WFST-rescored) and
  never computed or fused a sparse leg.

**Why sparse matters.** Dense embeddings blur exact tokens: a query for a specific
identifier (`ChunkerInput`), a rare API name, or an error string often ranks the
*conceptually* similar chunk above the *lexically exact* one, forcing the agent to
fall back to `grep` and re-read. A learned-sparse vector is a bag of vocabulary
weights that rewards exact and morphologically-near term matches while still being
*learned* (unlike raw BM25, it captures term importance and light expansion). Fused
with the dense leg it recovers those exact-token hits — the plan's payoff, "kills
the *semantic missed → grep* retries."

## The fidelity constraint (the crux)

A sparse retrieval leg fuses a **query** sparse vector against **document** sparse
vectors. Both must be produced by the **same encoder**, or they live in different
spaces and the inner product is meaningless. Concretely, pgmcp's SPLADE head is

```math
w_t \;=\; \max_{i \,:\, \mathrm{tok}(i) = t} \; \operatorname{ReLU}\!\big(W\,h_i\big),
\qquad
\mathrm{score}(q, d) \;=\; \sum_{t} w^{q}_t \, w^{d}_t
```

where `$h_i$` is BGE-M3's last hidden state for input token `$i$`, `$W$` is the
`sparse_linear` projection to a scalar, and the sparse vector max-pools those
weights per vocabulary id `$t$` (`src/embed/model.rs::embed_sparse`). At query time
pgmcp encodes the query with **its own local candle head** (`embed_query_hybrid`).
Therefore the document side *must* be encoded by the **bit-identical** head.

This is what forced the deployment decision below. The program had provisionally
chosen "**batch-only sparky offload**" — run heavy batch jobs on the DGX Spark
(`sparky`) to spare the contended local 8 GB GPU. For **P6c** (per-chunk *summaries*,
query-independent LLM text generation) that is correct: there is no fidelity coupling
to a local encoder. For **P6b** it is not: the only faithful document encoder is
pgmcp's own candle head, which runs where pgmcp runs — **locally**. A re-encode on
sparky via FlagEmbedding (whose BGE-M3 lexical output is *not* guaranteed identical
to pgmcp's head) or a native GB10 pgmcp build were the alternatives; both were
rejected (unverified fidelity / heavy infra) after the constraint was surfaced to
the user, who chose **local, admission-gated** for sparse specifically.

## Decision

**1 — Backfill locally, in the daemon, admission-gated (no separate process).**
A one-shot task (`embedding_migration::drain_sparse_backlog`) drains the *entire*
`sparse_v2` backlog using pgmcp's own resident embedder. It is spawned once on
daemon start (`schedule_maintenance_jobs`, gated by
`[cron] sparse_backfill_on_start`, default `true`), self-skips when the backbone
ships no sparse head or the backlog is already drained, and runs **detached** so it
never delays serving-readiness.

Admission is **cycled, not held**: each cycle takes one resident-embedder permit
(`embed::admission`), builds the embedder, drains `SPARSE_DRAIN_BATCHES_PER_CYCLE`
(128) batches, then releases the permit so the always-on query pool can reclaim the
GPU slot between cycles. A single multi-hour hold would cap the pool at *budget − 1*
for the whole drain; cycling yields the slot roughly every ~8k chunks. A separate
CLI process was rejected because a second resident BGE-M3 copy would OOM the 8 GB
card against the running daemon.

**2 — Build the HNSW index *after* the backfill.** Once the column is populated,
`ensure_sparse_hnsw_index` creates
`hnsw (sparse_v2 sparsevec_ip_ops)` — the inner-product opclass matching the `<#>`
operator the leg ranks by (pgvector 0.8.2). Build-after-load is far cheaper than
maintaining an HNSW index through 752k individual backfill `UPDATE`s. It is built
`CONCURRENTLY` (never blocks writes) via autocommit — `CREATE INDEX CONCURRENTLY`
forbids a wrapping transaction, the same discipline as the v72 FK-index migration —
and is idempotent + INVALID-index-safe (a valid index short-circuits; an aborted
leftover is dropped and rebuilt). Index-build failure is **non-fatal**: the leg
still works via seq-scan, just slower (relevant if a pathological chunk exceeds
pgvector's sparsevec-index non-zero-element limit).

**3 — Add the sparse leg to the MCP `hybrid_search` fusion.** `hybrid_search` now
computes the query's dense **and** sparse vectors in one `embed_query_hybrid` pass
and runs a fourth RRF leg (`db::queries::sparse_search`, `sparse_v2 <#> $1`,
`WHERE sparse_v2 IS NOT NULL`) concurrently with the others. It is weighted by a new
`sparse_weight` param (default 0.5), reported in `leg_status.sparse` /
`sparse_results`, and **wall-time-bounded** so a pre-index seq-scan degrades to
"contributes nothing" instead of stalling the tool. A backbone with no sparse head
yields `query_sparse = None`, so the leg reports `skipped` — never an error, and
never marks the response `degraded`.

## RRF fusion

Each leg contributes reciprocal-rank score `$\frac{w_\ell}{k + r + 1}$` (`$k = 60$`,
`$r$` the 0-indexed rank, `$w_\ell$` the leg weight); a chunk surfaced by multiple
legs accumulates all their contributions (the sparse leg is keyed by
`(relative_path, start_line)` like the dense leg, so dense+sparse agreement
compounds). This is deliberately rank-based, not score-based: SPLADE inner products
and cosine similarities are not commensurable, but their *rankings* fuse cleanly
(Cormack et al., SIGIR 2009).

## Consequences

- `sparse_v2` populates on the next verified daemon restart (the drain runs
  post-restart, admission-gated); the sparse leg then contributes on identifier /
  rare-keyword queries on **both** `/api/search` and MCP `hybrid_search`.
- The one-time drain is ~752k forward passes — hours of *background*, admission-gated
  GPU, invisible to interactive latency. Steady-state freshness for newly-indexed
  chunks still relies on the interval cron (`embedding_migration_interval_secs > 0`)
  or a subsequent restart's drain pass.
- **Fidelity is guaranteed by construction**: document and query sparse vectors come
  from the same in-process head. This is the reason sparse did *not* go to sparky,
  and the distinction from P6c (which does).
- **Head changes invalidate the column.** There is no per-row sparse signature
  (unlike `embedding_signature` for dense); a future change to the sparse head would
  require `UPDATE file_chunks SET sparse_v2 = NULL` to force a full re-drain. Adding a
  `sparse_signature` column is deferred future work, noted here so it is not lost.
- **Known limit:** pgvector caps sparsevec-index non-zero elements; a chunk whose
  sparse vector exceeds it fails *that row's* index insert. Chunk-size limits keep
  unique-token counts well under the cap in practice; the seq-scan fallback bounds
  the blast radius if it is ever hit.

## Verification

1. After restart, `SELECT count(*) FILTER (WHERE sparse_v2 IS NOT NULL) FROM
   file_chunks` climbs from 0 toward 752,303; the drain logs `sparse-backfill:
   progress` with a falling `remaining`, then `HNSW index ensured`.
2. `\d file_chunks` shows `ix_file_chunks_sparse_v2_hnsw` (valid).
3. MCP `hybrid_search` on an exact identifier returns `leg_status.sparse = "ok"` with
   `sparse_results > 0`, and the exact-match chunk ranks at/near the top.
4. Regression coverage: `embed_query_hybrid_backend.rs` (headless backend ⇒
   `sparse=None`, runs on every host) and the `tool_hybrid_search_legs_fallback.rs`
   assertions (sparse leg present, `skipped` without a head, never `degraded`).
