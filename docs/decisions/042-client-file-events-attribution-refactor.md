# ADR-042 — `client_file_events` attribution refactor: filter noise at the source, derive durable agent↔file↔project history

**Status:** Accepted
**Date:** 2026-07-20
**Relates:** ADR-022 (mandate/attribution capture; the `client_file_events` schema and the eBPF/preload capture sources), ADR-008 (TimescaleDB declined — see its 2026-07-20 addendum), ADR-018 (`cron_run_history`), ADR-034 (webui admin console), ADR-021 (logging-level convention).

## Context

`client_file_events` (ADR-022) exists to answer one question: **which agent is
working on which files, correlated with which project.** It is fed by several
capture sources funnelled through one reactive ingest stream
(`src/proc_clients/ingest.rs`): the `client_hook` HTTP path (an agent's deliberate
`Read`/`Edit`/`Write` tool call), the eBPF cgroup/pid subtree probe, the
`/proc/<pid>/fd` liveness sampler, and — dominant in volume — the unprivileged
`LD_PRELOAD` shim that intercepts a launched agent subtree's libc file writes.

A revisit of ADR-008 (should pgmcp adopt TimescaleDB?) profiled the live table on
2026-07-20 and found it had become a liability rather than an asset:

| Probe | Result |
|---|---|
| Rows / on-disk size | **17 M rows / 7.5 GB** (16 % of the 47 GB database) |
| Build-artifact / vendored-dir churn | **98.2 %** (`target/`, `node_modules/`, `.git/`, `*.rlib`, …) |
| Capture source of that churn | **100 % the `preload` shim**, all `edit`/`write`, under the workspace |
| Distinct `agent_id` | **1** — the "which agent" dimension was degenerate |
| Attribution-relevant rows (source edits) | **~1.8 % (~270 K)** |
| Prior incident | disk-pressure at **31 M rows / 9.7 GB** (2026-07-08) |

The 17 M rows were **instrumentation exhaust**: a `cargo build` / `npm install`
writes hundreds of thousands of object files, and the preload shim recorded every
one. This noise (a) *was* the disk-pressure driver, (b) carried zero attribution
value — the compiler wrote it, not the agent — and (c) actively defeated the
table's purpose, drowning the ~1.8 % of rows that represent real agent work.

## Decision

**Fix the data at its source, and do not adopt TimescaleDB** (ADR-008 stands —
compressing 98 % noise is the wrong lever, and compression cannot repair the
degenerate `agent_id`). Three changes, migration `v81`:

1. **Ingest-boundary filter.** A fast, allocation-free predicate
   (`src/proc_clients/path_filter.rs::is_attribution_relevant`) rejects
   build-artifact / vendored-directory paths and compiled-artifact extensions at
   the single fan-in point (`StatsTracker::emit_file_event`), *before* an event
   enters the bounded ingest channel. The `client_hook` source is **exempt**
   (a deliberate tool call is attribution-relevant by construction). Gated by
   `[clients] attribution_filter` (default `true`).

2. **Agent-attribution resolution.** The durable rollup keys on a stable identity
   resolved with the same COALESCE priority the `client_project_matrix` query uses
   at read time — including recovering a subprocess event's owning session by
   joining its `cgroup_id` to `mcp_clients` — so the "which agent" dimension is no
   longer degenerate.

3. **Durable `agent_file_activity` rollup.** `client_file_events` keeps a short raw
   window (7 days); this pre-aggregated table (`(attribution_key, abs_path, day)` →
   edit/read counts, first/last timestamps, retained `[clients]
   agent_activity_retention_days`, default 180) is the durable product the webui
   "Agent Activity" pane explores.

Migration `v81` additionally lands the Boy-Scout fixes the revisit surfaced: the
two missing telemetry-time indexes the webui Metrics dashboard needs
(`cron_run_history(started_at)`, `quality_report_history(computed_at)`), and
retention sweeps for the two previously-unbounded tables
(`quality_report_history`, `pgmcp_realtime_events`).

## Data flow

```
                 preload shim · eBPF · proc_fd            client_hook (HTTP)
                          │  FileTouchEvent                       │
                          ▼                                       │ (exempt)
          StatsTracker::emit_file_event ── attribution_filter? ───┤
                          │  is_attribution_relevant(path)?       │
              relevant ◀──┴──▶ artifact noise → DROP              │
                          │            (never enters the channel) │
                          ▼                                       ▼
              bounded ingest Subject ─dedup─ batch ─▶ write_batch
                                                          │
                     ┌────────────────────────────────────┼───────────────────┐
                     ▼ (raw, 7-day retention)              ▼ (durable, 180-day)
              client_file_events                    agent_file_activity
              (high-signal source edits)   ┌──────  (agent × file × project × day,
                     │                      │ upsert  edit/read counts, resolved
                     │ target_cleanup       │         attribution_key)
                     ▼ (mtime-based; hooks) ▼
              tmp provenance         webui "Agent Activity" pane
```

## Rationale

1. **The disk driver was noise, not scale (decisive).** A ~55× reduction
   (7.5 GB → ~150 MB) at the source is strictly better than compressing the noise:
   it also restores the table's *fitness for purpose* and returns it to ADR-008's
   "plain PostgreSQL is correct" zone (~270 K rows). No storage engine change buys
   both.
2. **Filter at the producer boundary, not the writer.** The ingest channel is
   bounded and drop-on-full; a build flood could otherwise evict real source-edit
   events before they are written. Rejecting noise in `emit_file_event` (before
   `try_send`) protects signal.
3. **Fast static predicate, not per-event `.gitignore`.** The path check runs on a
   hot path (thousands of events/second during a build). A component/extension
   match is allocation-free; the indexer's `WalkParallel` retains full
   `.gitignore` semantics for the separate *search-indexing* concern
   (`src/indexer/scanner.rs`). They agree on the common artifact conventions.
4. **`client_hook` exemption.** The hook fires on an agent's explicit tool call, so
   its target is attribution-relevant regardless of path, and it is low-volume
   (≈9 K rows vs. 15 M from `preload`). Filtering it would lose real signal for no
   disk benefit.
5. **Derive, don't just retain.** A 7-day raw window cannot answer "what has this
   agent worked on this month." The pre-aggregated rollup outlives the raw window,
   stays small (agents × files-actually-edited × days), and reuses the existing
   query-time attribution resolution, so the webui and MCP tools agree on identity.
6. **`target_cleanup` is unaffected.** Its `target/` reclamation is mtime-based
   (`newest_mtime`), not event-sourced; its optional tmp sweep reads provenance but
   already falls back to age-only, and its meaningful signals (hook touches, source
   edits) survive the filter. Only artifact noise is dropped. (Verified against
   `src/cron/target_cleanup.rs`; no provenance sidecar table was needed.)

## Consequences

- `client_file_events` write volume drops ~50×; steady-state size ~150 MB. Its
  read patterns (recency lookups via the `(dim, ts DESC)` indexes; the
  `client_project_matrix` / `recent_edited_files` aggregations) are unchanged and
  now scan a high-signal table.
- The full firehose is recoverable for filesystem-forensics use cases by setting
  `[clients] attribution_filter = false`; the derived rollup still filters, so it
  stays high-signal either way.
- No new extension, no `shared_preload_libraries` edit, no cluster restart — and
  no exposure to the class of failure that disabled pgvectorscale/diskann by
  default the same week (ADR-037).

## When to reconsider

- If a *high-signal* time-series table (not instrumentation exhaust) crosses the
  ADR-008 crossover, re-open ADR-008 with its pre-registered benchmark.
- If the artifact-pattern set drifts from real build tooling (new languages /
  build systems), extend `is_attribution_relevant`'s directory/extension sets and
  its unit tests; the predicate is deliberately conservative (it never drops names
  that commonly hold authored source, e.g. `bin`, `obj`, `src`).
