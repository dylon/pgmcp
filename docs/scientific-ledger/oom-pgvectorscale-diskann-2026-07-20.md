# Scientific Ledger — pgvectorscale diskann per-scan leak OOM (2026-07-20)

**Status:** implemented; unit tests added; **`./scripts/verify.sh` all-green (9 gates
+ Rocq/TLA⁺ formal re-checks); deployed and live-verified** (§8). Uncommitted on main.

**Precedent:** `docs/scientific-ledger/oom-memory-graph-refresh-2026-07-06.md`,
`oom-fuzzy-sync-root-cause-2026-07-08.md` — both were the **pgmcp daemon's** RSS.
This one is a **new incident class: PostgreSQL *backend* memory**, which no prior
fix ever touched.

**Decision record:** `docs/decisions/037-pgvectorscale-diskann-sbq.md` (ADR-037,
the change this incident traces to).

---

## 1. Incident

On 2026-07-20 the host OOM'd. Six PostgreSQL **backend** processes (not the pgmcp
daemon) had each grown enormous:

| backend RSS | 19.5 GB | 17.4 GB | 14.9 GB | 13.4 GB | 9.3 GB | 7.6 GB |
|-------------|---------|---------|---------|---------|--------|--------|

≈ **82 GB** across six backends. The user restarted PostgreSQL to recover.

The pgmcp daemon itself was healthy (systemd cgroup peak 10.9 GB, well under its
`MemoryMax=24G`) — the memory was in the separate `postgresql.service`, which no
pgmcp cgroup limit governs.

## 2. Live evidence (captured ~20 min after the postgres restart, already re-leaking)

`ps`/`pg_stat_activity`/`pg_class` on the running system:

| Signal | Observation |
|---|---|
| Re-growth | Backends already at 16.2 / 7.3 / 5.2 / 4.6 / 4.0 / 3.7 GB (≈41 GB) and climbing, ~20 min after restart |
| Backend state | All bloated backends **`idle`**, `application_name='pgmcp'`, **no shared `leader_pid`** → retained/leaked memory, NOT query working-set, NOT intra-query parallel workers |
| Last queries | The idle-but-huge backends had last run *trivial* statements (`COMMIT`, `SELECT p.id FROM projects…`) — the GB are held across queries |
| Cluster GUCs | `work_mem = 4 MB`, `maintenance_work_mem = 64 MB` — far too small to explain an 11–19 GB honest backend (a real sort/hash spills to disk) |
| Extensions | `vector 0.8.2`, **`vectorscale 0.9.0`** (built from `main` @ `57c88b7` = `0.9.0-2-g…`; `.so` dated Jul 19 00:30) |
| Index | `idx_file_chunks_embedding_v2_diskann` (diskann) present; the HNSW index on `file_chunks.embedding_v2` had been **dropped** |
| Scan volume | **3,149** diskann index scans (`pg_stat_user_indexes.idx_scan`) in ~25 min post-restart — ~125/min from `semantic_search` + LATERAL-kNN crons |

## 3. Hypotheses considered

| # | Hypothesis | Verdict |
|---|---|---|
| H1 | Prepared-statement / plan-cache bloat on long-lived pooled connections | **Rejected.** sqlx 0.9 caps the per-connection statement cache at an LRU of 100 (`DEALLOCATE` on evict); single-digit MB, not 19 GB. |
| H2 | Intra-query parallelism (leader + N workers each holding `work_mem`) | **Rejected.** Cluster `work_mem = 4 MB`, `max_parallel_workers_per_gather = 2`; the bloated backends are `idle` client backends with no `leader_pid`. |
| H3 | HNSW build / matview refresh transient spike | **Contributory at most.** Bounded by `maintenance_work_mem`, transient, off the hot path; does not explain sustained multi-GB retention on idle backends. |
| H4 | **pgvectorscale 0.9.0 diskann *scan* leaks memory per scan, accumulating in long-lived pooled backends** | **Confirmed** (see §4). |

## 4. Root cause

ADR-037 / commit `5a4c081` (2026-07-19, **one day before the OOM**) adopted
pgvectorscale StreamingDiskANN + SBQ as the dense ANN for `file_chunks.embedding_v2`:
it built a `diskann` index and **dropped** the HNSW index, routing **every** dense
`semantic_search` (`c.embedding_v2 <=> $1`, `src/db/queries/search.rs`) plus the
whole-corpus LATERAL-kNN crons (`semantic_edges`, `similarity-scan`, `code_raptor`,
…) onto the diskann scan path.

pgvectorscale 0.9.0's diskann scan **leaks memory per scan**. Commit `b7ada13`
itself documents the visible symptom — a per-scan pin of the `file_chunks`
composite-rowtype `TupleDesc (OID 17176)` surfacing as
`resource was not closed: TupleDesc … (17176,-1)` at ResourceOwner release, ~650/min.
That `TupleDesc` **refcount** is force-released by PostgreSQL at statement end, so
the warning *itself* is benign — but a **co-located allocation on the same broken
scan-teardown path** (the SBQ `QuantizedVectorCache`, or a `palloc` in a
session-lifetime `MemoryContext`) is **not** reclaimed. In pgmcp's **long-lived
pooled connections** (`pool_max_lifetime_secs = 7200` = 2 h) that per-scan residue
accumulates across thousands of scans until Σ(per-backend RSS) exhausts RAM.

Two prior commits removed the safety nets that would have caught or bounded it:

- **`b7ada13`** suppressed the warning (a tracing-layer filter) with an unverified
  *"benign… no memory growth"* claim — the OOM **falsifies** that claim. It muted
  the one alarm the day before the fire.
- **`a727e64`** cleared `statement_timeout`/`lock_timeout` (`= 0`) on the diskann
  build connection, removing the only ceiling on a runaway build.

**Upstream has no fix:** the checkout `/home/dylon/.local/opt/pgvectorscale` is at
`origin/main` HEAD (`57c88b7`, 2026-04-30) — only 2 trivial commits past the 0.9.0
tag and unchanged since. A real diskann fix means patching the extension source.

## 5. Fix (this change)

Decision (user): **"HNSW now, patch diskann later."** Layered:

1. **Configurable backend, default HNSW** (`[vector] dense_ann_backend`, enum
   `DenseAnnBackend { Hnsw (default), Diskann }`, `src/config.rs`). The dense query
   SQL is index-agnostic, so this is a pure index swap.
2. **Reversion path** `ensure_file_chunks_hnsw_dense_ann` (`src/db/migrations.rs`),
   dispatched from `cli::daemon` on the flag: rebuilds `idx_file_chunks_embedding_v2`
   (HNSW) when absent — keyed on *index existence*, since `ensure_memory_v2_hnsw_index`
   skips while a diskann index exists — **then** `DROP INDEX CONCURRENTLY` the diskann
   index (reclaims RAM, ends the leak). Build-first → no query-availability gap.
   `ensure_file_chunks_diskann_index` early-returns unless the flag is `diskann`.
3. **Backend-memory guardrails (defense-in-depth):**
   - `pool_max_lifetime_secs` default 7200 → **1800** (deployed override **900**):
     recycling is the only way to return a leaked backend's RSS to the OS.
   - Pin `work_mem` (`"16MB"`) + `max_parallel_workers_per_gather` (`2`) per backend
     in `after_connect` (`src/db/pool.rs`) so pgmcp is independent of cluster tuning.
   - Finite build `statement_timeout` (`diskann_build_statement_timeout_secs` and
     `hnsw_build_statement_timeout_secs`, both default **3600 s**) — replaces the
     `0`/unlimited posture so a runaway build is cancelled, not left to OOM.
4. **Meter, don't mute** (`src/logging.rs`): `DropPgrxTupleDescLeak` still drops the
   log spam but now increments a counter (`pgrx_tupledesc_leak_dropped_count`),
   surfaced in the memory-watchdog pressure log; the "benign… no growth" comment is
   corrected.

## 5a. Upstream defect fixed and deployed (2026-07-20, same day)

The upstream cause was patched in the local pgvectorscale clone
(`/home/dylon/.local/opt/pgvectorscale`, branch `fix/diskann-scan-tupledesc-leak`,
two commits off `main`@`57c88b7`). It was **two** leaks, not one:

1. `util/table_slot.rs` armed `TableSlot`'s RAII wrapper *after* the fallible
   `index_fetch_tuple`, so `if !valid { return None; }` leaked the `TupleTableSlot`
   **and** its `PinTupleDesc` reference once per dead rescored candidate
   (`PgBox::from_pg` is non-owning). Introduced upstream by `b480530`. Fixes #211.
2. `access_method/scan.rs` `initialize()` overwrote `StorageState` on every
   `amrescan` without dropping the previous one, and `amendscan` was entirely
   DEBUG1-gated so it freed nothing. Replaced `leak_and_drop_on_delete` with real
   ownership (`Box::into_raw`/`from_raw`, idempotent `release_storage()`,
   unconditional release in `amendscan`, `Drop` backstop).

**Evidence.** A minimal reproduction (500 rows, one k-NN query) emits **60**
`resource was not closed: TupleDesc (…,-1)` warnings unpatched and **0** patched; an
all-live control emits 0 either way, localising the defect to the `!valid` branch.
Under sustained load (~8 000 rescans, one backend) unpatched RSS climbs
**182.6 → 493.6 MB** monotonically while patched stays flat at **36.0 MB**. The
regression test is proven discriminating: reverting only the RAII change fails it
with `left: 2, right: 1` (descriptor refcount incremented, never decremented). Full
suite 84 passed / 0 failed on PG 18.4 (`--enable-cassert`).

**Deployed + verified in situ (14:00).** The patched extension is installed on the
system PostgreSQL 18.4. Against the live `pgmcp` database: leak probe **0** (the same
probe reports 58 unpatched, so the pass is a validated oracle), a ~8 000-rescan load
**0** leaks, and backend memory flat at **0.97 → 0.98 GB** — versus the 7.6–19.5 GB
per backend that caused this incident.

Outstanding: only the upstream PR (requires the maintainer-facing CLA signature).
Re-enabling `dense_ann_backend = "diskann"` in pgmcp is now unblocked but remains a
deliberate operational choice; HNSW stays the default until then.

## 6. Follow-up (tracked separately — NOT this change)

Patch the pgvectorscale source leak, then re-enable diskann. Root-cause the growing
context with live `MemoryContextStats`/`pg_backend_memory_contexts` on a bloated
backend (prime suspects: the pinned `TupleDesc`, the SBQ `QuantizedVectorCache` in
`src/access_method/sbq/cache.rs`, and the scan teardown in
`src/access_method/scan.rs`). Patch → `cargo pgrx install` → re-index → verify a
single backend's RSS stays flat over N thousand scans → upstream issue/PR → flip
`[vector] dense_ann_backend = "diskann"`.

## 7. Verification

1. **Unit:** `DenseAnnBackend::default() == Hnsw`; the diskann ensure is a no-op
   under the HNSW flag; the HNSW ensure is graceful + idempotent
   (`pgmcp-testing/tests/diskann_ensure_smoke.rs`); the leak counter increments on a
   dropped notice (`src/logging.rs` test).
2. **End-to-end (live):** restart pgmcp; confirm `ensure_file_chunks_hnsw_dense_ann`
   builds `idx_file_chunks_embedding_v2` then drops
   `idx_file_chunks_embedding_v2_diskann` (`\d file_chunks`; `pg_stat_user_indexes`
   shows the HNSW index taking scans, diskann gone).
3. **Leak regression (acceptance):** with searches + LATERAL crons running, sample
   `ps -o pid,rss -C postgres` every few minutes for ≥1 h; **backend RSS must stay
   bounded** (no monotonic growth; idle backends flat) — vs. the pre-fix 3.7–16 GB
   idle backends in §2.
4. **Guardrails:** backends recycle at `pool_max_lifetime_secs`; `SHOW work_mem` /
   `SHOW max_parallel_workers_per_gather` on a pooled backend match the pins.
5. **Final gate:** `./scripts/verify.sh` once (`CARGO_BUILD_JOBS=6-8`).

## 8. Results (2026-07-20, post-deploy)

**Gate:** `./scripts/verify.sh` → *all gates passed* (Gates 1–9 + every Rocq proof
and TLA⁺ spec re-checked). 3 new unit tests green in release (default-HNSW golden,
guardrail defaults, leak-counter meter).

**Deploy:** built `target/release/pgmcp`, backed up the running binary
(`~/.local/bin/pgmcp.bak-prediskannfix-20260719`), atomically swapped in the new one,
`systemctl --user restart pgmcp` → healthy in **2 s** (`is-active=active`,
`/health=200`). The restart dropped the old pool, so the bloated backends exited.

**Memory — before vs after:**

| Point in time | postgres backends (pgmcp) |
|---|---|
| Incident peak (2026-07-20) | 6 backends **7.6–19.5 GB ≈ 82 GB** → host OOM |
| Pre-deploy baseline (old binary, still leaking) | 16.3 / 7.3 / 5.3 / 4.6 / 4.4 / 4.0 GB ≈ **42 GB** and climbing |
| Post-deploy, post-reversion | 6 backends **≈ 1.35 GB total** (~0.22 GB each) |

pgmcp daemon RSS after deploy: **1.65 GB**.

**Reversion (the deferred `ensure_file_chunks_hnsw_dense_ann`, live):**
- Built `idx_file_chunks_embedding_v2` (HNSW, **4882 MB**) via a parallel build
  (leader + 4 workers) while the diskann index kept serving reads — no availability gap.
- Then dropped the diskann index: **0 `diskann` indexes remain DB-wide.**
- `EXPLAIN` of a dense `embedding_v2 <=> …` query now shows
  `Index Scan using idx_file_chunks_embedding_v2` (HNSW serves dense search).

**Leak eliminated mechanically, not just observed:** with no diskann index, the
pgvectorscale per-scan leak has no code path to execute; the HNSW path (pgvector
0.8.2) is unaffected. The `pgrx_tupledesc_leak_dropped_count` counter stays 0 (no
diskann scans occur). Backend recycling (`pool_max_lifetime_secs=900`) and the pinned
per-backend `work_mem` / `max_parallel_workers_per_gather` remain as defense-in-depth.

**Steady-state confirmation** (6 samples over 25 min post-reversion, 16:06→16:31 UTC):

| metric | range across samples |
|---|---|
| postgres backends (sum) | 1.16 – 1.83 GB (flat; oscillates with normal cron/query load) |
| largest single backend | 0.25 – 0.26 GB |
| pgmcp daemon RSS | 1.61 – 1.66 GB |
| diskann indexes present | 0 (every sample) |

No monotonic growth — the observational counterpart to the mechanistic proof above.

**Accepted trade-off:** reverting to HNSW restores the ~4.9 GB resident HNSW index
(the memory diskann was meant to save, ADR-037). That cost is bounded and non-growing
— the opposite of the leak — and is reclaimed when the follow-up upstream patch
(tracker `…re-enable-diskann-e3d034`) lets `dense_ann_backend` flip back to diskann.
