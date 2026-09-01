# pgmcp Configuration Reference

All settings exposed via `config.toml` (global) and per-project
`.pgmcp.toml` overrides. See [the README](../README.md) for installation
and [operations.md](operations.md) for daemon lifecycle.


Generate the default configuration:

```bash
pgmcp init
```

This writes `~/.config/pgmcp/config.toml`. You can also specify a custom path:

```bash
pgmcp --config /path/to/config.toml serve
```

Or set the `PGMCP_CONFIG` environment variable.

### Example Configuration

```toml
[workspace]
paths = [
    "/home/user/projects",
    "/home/user/work",
]

[indexer]
debounce_ms = 300
max_file_size_bytes = 1048576
exclude_patterns = ["node_modules", "target", ".git", "__pycache__", "*.lock"]

[[indexer.file_types]]
extension = "rs"
language = "rust"

[[indexer.file_types]]
extension = "py"
language = "python"

# ... 50+ file types configured by default (rust, python, typescript, javascript,
# java, scala, c, cpp, clojure, clojurescript, rholang, metta, coq, tlaplus, lean,
# sage, prolog, shell, jsonl, markdown, toml, json, yaml, and document/formal
# verification languages — see src/config.rs default_file_types())

[database]
host = "localhost"
port = 5432
name = "pgmcp"
user = "pgmcp"
# password via PGMCP_DB_PASSWORD env var or:
# password = "secret"
max_connections = 40
# Per-backend memory/parallelism guardrails, pinned on every pooled connection in
# `after_connect`, so pgmcp's footprint is independent of the cluster's tuning. A
# high cluster `work_mem` would otherwise let one heavy sort/hash query — times
# leader + parallel workers — balloon a backend (2026-07-20 pgvectorscale OOM
# defense-in-depth). Heavy crons still raise `maintenance_work_mem` via `SET LOCAL`.
work_mem = "16MB"                       # per-node sort/hash memory ceiling
max_parallel_workers_per_gather = 2     # cap intra-query parallel fan-out
# Recycle pooled backends on a bounded lifetime. A PostgreSQL backend's RSS never
# shrinks in place, so recycling is the only way to return memory it accumulates
# (including any per-scan leak in a vector-index extension) to the OS. Default
# 1800 (30 min); the deployed host uses 900 (15 min) after the 2026-07-20 OOM.
pool_max_lifetime_secs = 1800
# Per-session server-side timeouts (milliseconds), applied to every pooled
# connection. Long-running cron queries raise their own ceiling via
# `SET LOCAL` inside a transaction.
statement_timeout_ms = 30000            # cancel any single query after this
idle_in_transaction_timeout_ms = 60000  # cancel a transaction idle this long
lock_timeout_ms = 5000                  # cap any single lock-acquisition wait
# PostgreSQL >= 14 only (silently ignored on older servers). While a backend is
# running a long query it otherwise never notices that its client has gone, so a
# daemon that is killed / crashes mid-query leaves an *orphaned backend* holding
# its locks until `statement_timeout` fires (minutes). With this set, the backend
# polls the client socket every interval and self-terminates once the client is
# gone — releasing its locks so a restarted daemon's startup migrations don't
# collide with the dead instance and abort at `lock_timeout`. 0 disables it.
client_connection_check_interval_ms = 10000

[embeddings]
model = "all-MiniLM-L6-v2"
dimensions = 384
chunk_size_lines = 50
chunk_overlap_lines = 10
batch_size = 32
pool_size = 2
use_gpu = false

[vector]
hnsw_m = 24
hnsw_ef_construction = 200
ef_search = 100
# Finite build timeouts (seconds) for the dense-ANN index builds — a runaway or
# leaking build is cancelled rather than left to OOM the host (replaces the former
# 0/unlimited). Default 3600 (1 h) each.
hnsw_build_statement_timeout_secs = 3600
diskann_build_statement_timeout_secs = 3600

# Dense-ANN index backend for file_chunks.embedding_v2 (ADR-037, P6g).
#
#   "hnsw"    (DEFAULT) — pgvector HNSW (idx_file_chunks_embedding_v2). Leak-free.
#   "diskann"           — pgvectorscale StreamingDiskANN + SBQ. OFF BY DEFAULT.
#
# The dense query SQL (embedding_v2 <=> $1) is identical for both, so this is a
# pure index swap. On "hnsw" the daemon rebuilds the HNSW index if missing and
# drops any leftover diskann index (CONCURRENTLY); on "diskann" it builds the
# diskann index (when the `vectorscale` extension is enabled in the pgmcp DB) and
# drops HNSW once the diskann index is valid.
#
# ⚠ Do NOT set "diskann" yet. pgvectorscale 0.9.0 leaks memory on every diskann
# index scan (OID-17176 TupleDesc pin + a co-located unreclaimed allocation), which
# accumulated in long-lived pooled backends and OOM-killed the host on 2026-07-20
# (six backends at 7.6–19.5 GB). Upstream `main` has no fix. Re-enable only after
# the extension is patched and verified RSS-stable under sustained scan load — see
# docs/decisions/037-pgvectorscale-diskann-sbq.md (2026-07-20 status update) and
# docs/scientific-ledger/oom-pgvectorscale-diskann-2026-07-20.md.
dense_ann_backend = "hnsw"
#
# diskann prerequisite (one-time, superuser; per-database — note the -d pgmcp):
#   sudo -u postgres psql -d pgmcp -c "CREATE EXTENSION IF NOT EXISTS vectorscale CASCADE;"

[mcp]
transport = "stdio"
host = "127.0.0.1"
port = 3100

[work_pool]
min_threads = 2
max_threads = 0    # 0 = num_cpus
initial_threads = 0  # 0 = min_threads

[metrics]
http_enabled = true
http_port = 9464
http_bind = "127.0.0.1"

[logging]
file = "~/.local/share/pgmcp/pgmcp.log"
level = "info"
rotation = "daily"
max_log_files = 7
# Output format for the daemon log file: "json" (default), "compact", or "pretty".
# Stderr always uses the compact human-readable form regardless.
format = "json"
# Optional separate file capturing only MCP-tool-call events (`invoked` /
# `completed` / `failed` from `instrumented_tool_run`). Filtered to the
# `pgmcp::mcp::tool` tracing target. Uses the same rotation policy as `file`.
# access_log = "~/.local/share/pgmcp/mcp-access.log"
# Per-target log-level overrides composed with the global `level`. RUST_LOG
# (when set) still wins. Example:
#   [logging.targets]
#   "pgmcp::mcp::tool"  = "debug"   # MCP tool entry/exit events
#   "pgmcp::mcp::tools" = "debug"   # per-tool body-start events
#   "sqlx::query"       = "warn"    # quiet sqlx query logs

[cron]
stale_cleanup_interval_secs = 3600
integrity_check_interval_secs = 86400
stats_aggregation_interval_secs = 60
db_maintenance_interval_secs = 604800
git_history_index_interval_secs = 3600
similarity_scan_interval_secs = 21600
similarity_threshold = 0.85
similarity_top_k = 10
topic_scan_interval_secs = 43200
topic_min_cluster_size = 5
# topic_num_clusters = auto  # omit for auto K estimation
topic_fuzziness = 2.0
graph_analysis_interval_secs = 7200
quality_history_interval_secs = 21600    # snapshot quality GPAs (trend/forecast); 0 disables
tool_policy_interval_secs = 21600        # recompute per-client learned tool surface from usage; 0 disables
findings_promotion_interval_secs = 21600 # auto-promote findings → items (opted-in projects); 0 disables
memory_graph_refresh_interval_secs = 21600       # STRUCTURAL nodes+edges refresh (cheap; set 300 for a 5-min-fresh traversal graph); 0 disables
memory_vectors_refresh_interval_secs = 21600     # vectors matview + HNSW (semantic search; the expensive HNSW re-maintenance — slower cadence); 0 disables
memory_graph_refresh_max_staleness_secs = 86400  # force either refresh at least this often even when the corpus fingerprint is unchanged
matview_refresh_maintenance_work_mem_mib = 1024  # session-local maintenance_work_mem for the CONCURRENT matview refresh (0 = cluster default)

# Proactive digest — OFF by default (local-first). Rides the SessionStart
# `pgmcp context` CLI and the UserPromptSubmit observe `additional_context`.
[digest]
enabled = false              # master switch; nothing is composed/appended unless true
session_start = true         # append to the SessionStart `pgmcp context` output
prompt = true                # append to the UserPromptSubmit observe additional_context
ttl_secs = 1800              # dedup window: suppress an identical digest to a session within this
max_per_session = 10         # lifetime cap on emissions per session (across channels)
max_bytes = 1024             # byte budget for the rendered block (most-severe items survive truncation)
include_trends = true        # include the TREND (GPA slope/forecast) section
webhook_url = ""             # empty = no outbound POST (opt-in)
webhook_min_severity = "high" # min max_severity to POST: info|notice|high|critical
pg_notify = false            # emit pg_notify('pgmcp_digest', …); reserved seam, no consumer built

# MCP-client tracking — which clients (by OS PID + cwd → project) are connected,
# their liveness, and which files they touch. The PID is recovered from the TCP
# peer via /proc; everything else (cwd, liveness, open files) follows from it.
[clients]
enabled = true               # capture connected clients into mcp_clients (PID/cwd/project/liveness)
file_events = true           # accept POST /api/client/file_event (Claude Code PostToolUse hook)
ebpf_enabled = false         # Phase-2B client-agnostic capture via a bpftrace openat/open probe
                             #   filtered to the live client PIDs (source='ebpf'). Needs bpftrace on
                             #   PATH + CAP_BPF+CAP_PERFMON (or root) at runtime; never affects the
                             #   stable build. Off by default.
ebpf_refresh_secs = 15       # how often the eBPF consumer re-reads the live PID set & respawns
ebpf_dedup_secs = 5          # collapse identical (pid, op, path) eBPF events within this window
proc_fd_supplement = false   # also sample /proc/<pid>/fd on each liveness tick (source='proc_fd');
                             #   near-blind to open-close editors, so low-signal — off by default
subprocess_capture = false   # Phase-2C (ADR-022): capture files touched by the agent's SUBPROCESSES
                             #   (cargo/rustc/test runners) via cgroup-v2 + eBPF subtree tracing
                             #   (source='ebpf_cgroup'). Needs cgroup_scope="ebpf" + CAP_BPF+CAP_PERFMON.
cgroup_scope = "off"         # "off" | "ebpf"; "ebpf" filters the probe by bpf_get_current_cgroup_id() so
                             #   a client's whole process subtree is traced (cgroup is inherited across
                             #   fork/exec). Clients without a private cgroup fall back to per-PID.
capture_reads = true         # false injects an in-kernel write-only guard, dropping read-only opens
                             #   (turns a build's tens of thousands of header reads into ~hundreds of writes)
ebpf_batch_ms = 200          # reactive-ingestion batch-flush window (or ingest_batch_max events, whichever first)
ingest_capacity = 8192       # ingestion Subject buffer; full ⇒ producers drop-newest (telemetry loss is ok)
ingest_batch_max = 256       # max events per coalesced multi-row INSERT
file_event_stream = false    # live fan-out: writer pg_notify()s each batch + a
                             #   GET /api/client/file_events/stream SSE endpoint. Off ⇒ no fan-out.
pg_notify_channel = "pgmcp_client_file_events"  # LISTEN/NOTIFY channel for the fan-out
preload_capture = false      # Phase-2D UNPRIVILEGED subprocess capture via an LD_PRELOAD shim (no
                             #   caps/root/cgroup; source='preload'). The launch wrapper exports
                             #   LD_PRELOAD + PGMCP_FSTRACE_SOCK + PGMCP_AGENT_ID. Complements eBPF.
preload_socket = ""          # datagram socket the shim sends to; "" ⇒ $XDG_RUNTIME_DIR/pgmcp/fstrace.sock
preload_file_capture = false # Phase-2E: capture Codex's subprocess edits via the shim's FILE transport
                             #   (its sandbox blocks the socket but allows file write()); the daemon tails
                             #   per-launch <agent>-<pid>.log files + reaps each on agent exit. source='preload'.
preload_file_dir = ""        # trace dir the shim appends to / daemon tails; "" ⇒ $XDG_RUNTIME_DIR/pgmcp/fstrace
                             #   (must match a Codex [sandbox_workspace_write] writable_roots entry)
preload_file_rotate_bytes = 8388608  # in-place truncate a trace file once fully drained past this size
cwd_project_cache_ttl_secs = 30      # TTL for the process-wide cwd→project-id cache (lean find_project_id_by_cwd); 0 disables

# Memory watchdog (src/health) — the RAM analogue of [disk_guard]. Pauses heavy
# crons + indexing (and reclaims retained heap via malloc_trim) under low free RAM
# or high process RSS, so a transient balloon defers-and-retries instead of
# OOM-killing the daemon (fixes the 2026-07-06 memory-graph-refresh OOM). Setting
# BOTH pause_avail_mib = 0 and pause_rss_mib = 0 disables it.
[mem_guard]
poll_interval_secs = 5           # poll cadence (RAM balloons faster than disk fills)
warn_avail_mib = 12288           # log a warning below 12 GiB free
pause_avail_mib = 8192           # ENTER pressure below 8 GiB free (0 disables this axis)
resume_avail_mib = 16384         # EXIT pressure above 16 GiB free (clamped > pause)
pause_rss_mib = 40960            # ENTER pressure when this process's RSS ≥ 40 GiB (0 disables this axis)
resume_rss_mib = 28672           # EXIT pressure when RSS back under 28 GiB (clamped < pause)
trim_after_heavy_cron = true     # malloc_trim(0) after each heavy cron to return retained glibc-arena heap
trim_above_rss_mib = 4096        # poll-cadence malloc_trim whenever RSS ≥ this (MiB), from ANY source — the
                                 #   non-heavy recorded crons (project-deps-index/target-cleanup/…) that the
                                 #   per-heavy-cron trim misses would otherwise accumulate a tens-of-GB balloon
                                 #   (2026-07-08). Keeps RSS bounded near this floor. 0 disables.
```

### Configuration Reference

| Section      | Key                               | Default                             | Description                                    |
|--------------|-----------------------------------|-------------------------------------|------------------------------------------------|
| `workspace`  | `paths`                           | `[]`                                | Directories to watch and index                 |
| `indexer`    | `debounce_ms`                     | `300`                               | Debounce window for file events                |
| `indexer`    | `max_file_size_bytes`             | `1048576`                           | Storage/chunk/embed threshold; static analysis still reads larger sources from disk |
| `indexer`    | `exclude_patterns`                | `[node_modules, target, .git, ...]` | Glob/substring patterns to skip                |
| `database`   | `host`                            | `localhost`                         | PostgreSQL host                                |
| `database`   | `port`                            | `5432`                              | PostgreSQL port                                |
| `database`   | `name`                            | `pgmcp`                             | Database name                                  |
| `database`   | `user`                            | `pgmcp`                             | Database user                                  |
| `database`   | `password`                        | `None`                              | Database password (prefer `PGMCP_DB_PASSWORD`) |
| `database`   | `max_connections`                 | `40`                                | Connection pool size                           |
| `database`   | `work_mem`                        | `"16MB"`                            | Per-backend sort/hash memory ceiling (pinned)  |
| `database`   | `max_parallel_workers_per_gather` | `2`                                 | Per-backend intra-query parallel-worker cap    |
| `database`   | `pool_max_lifetime_secs`          | `1800`                              | Recycle pooled backends after this (RSS reclaim)|
| `embeddings` | `model`                           | `all-MiniLM-L6-v2`                  | Sentence-transformer model name                |
| `embeddings` | `dimensions`                      | `384`                               | Embedding vector dimensions                    |
| `embeddings` | `chunk_size_lines`                | `50`                                | Lines per chunk                                |
| `embeddings` | `chunk_overlap_lines`             | `10`                                | Overlapping lines between chunks               |
| `embeddings` | `batch_size`                      | `32`                                | Embedding batch size                           |
| `embeddings` | `pool_size`                       | `2`                                 | Dedicated embedding threads                    |
| `embeddings` | `use_gpu`                         | `false`                             | Enable CUDA execution provider for ort         |
| `vector`     | `hnsw_m`                          | `24`                                | HNSW max bi-directional links per node         |
| `vector`     | `hnsw_ef_construction`            | `200`                               | HNSW candidate list size during construction   |
| `vector`     | `ef_search`                       | `100`                               | HNSW candidate list size during search         |
| `vector`     | `dense_ann_backend`               | `"hnsw"`                            | Dense-ANN index: `hnsw` (default) / `diskann` (off — leak) |
| `vector`     | `hnsw_build_statement_timeout_secs` | `3600`                            | Finite cap on the HNSW build (was 0/unlimited) |
| `vector`     | `diskann_build_statement_timeout_secs` | `3600`                         | Finite cap on the diskann build (was 0/unlimited) |
| `mcp`        | `transport`                       | `stdio`                             | Transport mode                                 |
| `mcp`        | `host`                            | `127.0.0.1`                         | Daemon bind address                            |
| `mcp`        | `port`                            | `3100`                              | Daemon port                                    |
| `work_pool`  | `min_threads`                     | `2`                                 | Minimum active workers                         |
| `work_pool`  | `max_threads`                     | `0` (num_cpus)                      | Maximum workers                                |
| `work_pool`  | `initial_threads`                 | `0` (min_threads)                   | Workers at startup                             |
| `metrics`    | `http_enabled`                    | `true`                              | Enable Prometheus endpoint                     |
| `metrics`    | `http_port`                       | `9464`                              | Metrics port                                   |
| `logging`    | `file`                            | `~/.local/share/pgmcp/pgmcp.log`    | Daemon log file path                           |
| `logging`    | `level`                           | `info`                              | Log level (composes with `RUST_LOG`)           |
| `logging`    | `rotation`                        | `daily`                             | Log rotation period (`daily`/`hourly`/`never`) |
| `logging`    | `max_log_files`                   | `7`                                 | Rotated-file retention                         |
| `logging`    | `format`                          | `json`                              | File output: `json` / `compact` / `pretty`     |
| `logging`    | `access_log`                      | `None`                              | Optional separate MCP-tool-call access log     |
| `logging.targets` | `<target> = <level>`         | `{}`                                | Per-target level overrides (e.g. `pgmcp::mcp::tool = debug`) |
| `cron`       | `stale_cleanup_interval_secs`     | `3600`                              | Stale file cleanup interval                    |
| `cron`       | `integrity_check_interval_secs`   | `86400`                             | Integrity check interval                       |
| `cron`       | `stats_aggregation_interval_secs` | `60`                                | Stats refresh interval                         |
| `cron`       | `db_maintenance_interval_secs`    | `604800`                            | VACUUM ANALYZE interval                        |
| `cron`       | `git_history_index_interval_secs` | `3600`                              | Git history indexing interval                  |
| `cron`       | `similarity_scan_interval_secs`   | `21600`                             | Cross-project similarity scan interval         |
| `cron`       | `similarity_threshold`            | `0.85`                              | Minimum cosine similarity for pair storage     |
| `cron`       | `similarity_top_k`                | `10`                                | Neighbors per chunk in similarity scan         |
| `cron`       | `topic_scan_interval_secs`        | `43200`                             | Topic clustering interval                      |
| `cron`       | `topic_min_cluster_size`          | `5`                                 | Minimum chunks per topic                       |
| `cron`       | `topic_fuzziness`                 | `2.0`                               | FCM fuzziness exponent                         |
| `cron`       | `graph_analysis_interval_secs`    | `7200`                              | Graph analysis interval                        |
| `cron`       | `quality_history_interval_secs`   | `21600`                             | Quality-GPA snapshot interval (trend/forecast); 0 disables |
| `cron`       | `tool_policy_interval_secs`       | `21600`                             | Adaptive tool-surface refresh interval (recompute per-client defaults via recency-decayed usage frequency); 0 disables |
| `cron`       | `findings_promotion_interval_secs`| `21600`                             | Findings→work-item promotion interval (opted-in projects only); 0 disables globally |
| `digest`     | `enabled`                         | `false`                             | Master switch for the proactive digest         |
| `digest`     | `session_start`                   | `true`                              | Append digest to the SessionStart `pgmcp context` output |
| `digest`     | `prompt`                          | `true`                              | Append digest to the UserPromptSubmit observe `additional_context` |
| `digest`     | `ttl_secs`                        | `1800`                              | Dedup window for an identical digest per session |
| `digest`     | `max_per_session`                 | `10`                                | Lifetime cap on digest emissions per session   |
| `digest`     | `max_bytes`                       | `1024`                              | Byte budget for the rendered digest block      |
| `digest`     | `include_trends`                  | `true`                              | Include the TREND (GPA slope/forecast) section |
| `digest`     | `webhook_url`                     | `""`                                | Optional outbound webhook (empty = off)        |
| `digest`     | `webhook_min_severity`            | `high`                              | Min `max_severity` to POST (`info`/`notice`/`high`/`critical`) |
| `digest`     | `pg_notify`                       | `false`                             | Emit `pg_notify('pgmcp_digest', …)` (reserved seam; no consumer) |
| `clients`    | `enabled`                         | `true`                              | Capture connected MCP clients (PID/cwd→project/liveness) into `mcp_clients` |
| `clients`    | `file_events`                     | `true`                              | Accept `POST /api/client/file_event` (Claude Code PostToolUse hook → `client_file_events`) |
| `clients`    | `ebpf_enabled`                    | `false`                             | Phase-2B client-agnostic capture via a `bpftrace` openat/open probe (needs `CAP_BPF`+`CAP_PERFMON`; off by default) |
| `clients`    | `ebpf_refresh_secs`               | `15`                                | eBPF consumer: live-PID-set re-read & probe-respawn interval |
| `clients`    | `ebpf_dedup_secs`                 | `5`                                 | eBPF consumer: collapse identical `(pid, op, path)` within this window |
| `clients`    | `proc_fd_supplement`              | `false`                             | Sample `/proc/<pid>/fd` on each liveness tick (`proc_fd` source; low-signal) |
| `clients`    | `subprocess_capture`              | `false`                             | Phase-2C (ADR-022): capture the agent's subprocess (`cargo`/`rustc`/…) file touches via cgroup-v2 + eBPF subtree tracing (`source='ebpf_cgroup'`); needs `cgroup_scope="ebpf"` + `CAP_BPF`/`CAP_PERFMON` |
| `clients`    | `cgroup_scope`                    | `"off"`                             | `"off"`/`"ebpf"`; `"ebpf"` filters the probe by `bpf_get_current_cgroup_id()` (whole subtree), falling back to per-PID for clients without a private cgroup |
| `clients`    | `capture_reads`                   | `true`                              | `false` injects an in-kernel write-only guard (drops read-only opens) |
| `clients`    | `ebpf_batch_ms`                   | `200`                               | Reactive-ingestion batch-flush window (ms); also flushes at `ingest_batch_max` events |
| `clients`    | `ingest_capacity`                 | `8192`                              | Ingestion `Subject` buffer capacity; full ⇒ producers drop-newest |
| `clients`    | `ingest_batch_max`                | `256`                               | Max events per coalesced multi-row INSERT |
| `clients`    | `file_event_stream`               | `false`                             | Live fan-out: writer `pg_notify`s each batch + a `GET /api/client/file_events/stream` SSE endpoint |
| `clients`    | `pg_notify_channel`               | `"pgmcp_client_file_events"`        | `LISTEN`/`NOTIFY` channel for the fan-out |
| `clients`    | `preload_capture`                 | `false`                             | Phase-2D **unprivileged** subprocess capture via an `LD_PRELOAD` shim (no caps/root/cgroup; `source='preload'`) |
| `clients`    | `preload_socket`                  | `""`                                | Shim datagram socket; `""` ⇒ `$XDG_RUNTIME_DIR/pgmcp/fstrace.sock` |
| `clients`    | `preload_file_capture`            | `false`                             | Phase-2E: capture Codex subprocess edits via the shim's FILE transport (sandbox-safe; tails `<agent>-<pid>.log`, reaps each on agent exit) |
| `clients`    | `preload_file_dir`                | `""`                                | FILE-transport trace dir; `""` ⇒ `$XDG_RUNTIME_DIR/pgmcp/fstrace` (must match a Codex `writable_roots`) |
| `clients`    | `preload_file_rotate_bytes`       | `8388608`                           | In-place truncate a trace file once drained past this size (bounds tmpfs growth) |

### Per-Project Configuration (`.pgmcp.toml`)

Each project can have a `.pgmcp.toml` file in its root directory to override
global settings and enable project-specific features.

**Supported sections:**

- **`[indexer]`** -- override `exclude_patterns`, `file_types`, and
  `max_file_size_bytes` for this project only. The size setting limits inline
  storage, chunking, and embedding; it does not exclude source from static
  analysis.
- **`[git]`** -- enable git history indexing (`index_history`) and commit→work-item
  auto-linkage (`auto_link_items`) for this project
- **`[tracker]`** -- opt this project into the `findings-promotion` cron
  (`auto_promote_findings`, default **OFF**) and tune its bug-score threshold

**Example `.pgmcp.toml`:**

```toml
[indexer]
exclude_patterns = ["vendor", "dist"]
max_file_size_bytes = 2097152

[git]
index_history = true
# Auto-link commits whose message references a work item (`#<public_id>` or
# `fixes|closes|resolves|implements|refs <public_id>`) and run the agent-grade
# auto-transition (at most → a verify *candidate*, NEVER → verified). Omit for
# the default: ON when `index_history` is on. Set `false` to index history
# without touching the tracker.
auto_link_items = true

[tracker]
# Opt this project into the `findings-promotion` cron: idempotently materialize
# high-confidence `bug_prediction` files (→ `pending` `bug`) and high-severity
# `documented_tech_debt` markers (→ `pending` `fixme`) into the tracker. Default
# OFF — promotion is a write-side action a project opts into explicitly. Promoted
# items land in `pending`, never pre-`confirmed` (confirmation is user-only).
auto_promote_findings = false
# Minimum `bug_prediction` score for a file to be promoted (only consulted when
# `auto_promote_findings` is on).
findings_bug_score_threshold = 0.6
```

**Per-project keys:**

| Section     | Key                            | Default                  | Description                                                                 |
|·············|································|··························|·····························································................|
| `git`       | `index_history`                | `false`                  | Index commit messages + diffs for this project                              |
| `git`       | `auto_link_items`              | (= `index_history`)      | Auto-link + agent-grade auto-transition referenced work items; explicit value wins |
| `tracker`   | `auto_promote_findings`        | `false`                  | Opt into the `findings-promotion` cron for this project                     |
| `tracker`   | `findings_bug_score_threshold` | `0.6`                    | Min `bug_prediction` score to promote a file (when promotion is on)         |

**Managing `.pgmcp.toml`:**

```bash
pgmcp init-project              # Create .pgmcp.toml in $PWD
pgmcp init-project --cwd DIR    # Create .pgmcp.toml in DIR
pgmcp upgrade-project           # Merge new defaults into existing .pgmcp.toml
pgmcp upgrade-project --cwd DIR # Merge new defaults in DIR
```

### Proactive digest (`[digest]`)

The digest turns pgmcp's *pull* surface into *push*: it composes a compact,
severity-sorted block from live **TRACKER** (overdue / blocked / needs-triage /
next-actionable), **HEALTH** (index staleness, embedding backlog, recently-panicked
crons), and **TREND** (Phase-1 GPA slope + forecast) signals, and appends it to
the two channels agents already read — the **SessionStart** `pgmcp context` CLI
output (`session_start`) and the **UserPromptSubmit** `/api/session/observe`
`additional_context` (`prompt`). It is **structurally read-only**: only `SELECT`s
plus one INSERT into its own `digest_emissions` rate-limit ledger (which stores a
content fingerprint + item count, never the digest body or prompt text).

**Local-first defaults:** the whole section is `enabled = false`, so a stock
install never composes or appends a digest. `webhook_url` is empty (no outbound
POST), and `pg_notify` is `false` (the `pg_notify('pgmcp_digest', …)` seam is
wired but has no consumer in the single-user setup). To turn it on:

```toml
[digest]
enabled = true     # the only switch needed for the in-session channels
# session_start / prompt default true; max_per_session=10, ttl_secs=1800 dedup.
# Opt into the outbound webhook by setting a URL (gated by webhook_min_severity):
# webhook_url = "https://hooks.example.com/pgmcp"
```

The TREND section additionally depends on the **`quality-history`** cron having
populated `quality_report_history` (so set `[cron] quality_history_interval_secs`
> 0, the default); with no history the digest simply carries TRACKER + HEALTH.

### Environment Variables

| Variable            | Description                                                                                                                                  |
|---------------------|----------------------------------------------------------------------------------------------------------------------------------------------|
| `PGMCP_DB_PASSWORD` | Database password (takes precedence over config file)                                                                                        |
| `PGMCP_CONFIG`      | Path to configuration file                                                                                                                   |
| `RUST_LOG`          | Tracing filter (default `info`). Applies to all CLI subcommands and `serve`/`daemon`. Output goes to stderr; stdout stays clean for piping.  |

#### Diagnosing CLI failures

Every CLI subcommand (`analyze`, `reindex`, `tool`, `context`, `statistics`,
`status`, `results`) installs a tracing subscriber that writes to stderr,
respecting `RUST_LOG`, and connects to the resident daemon rather than opening
the database. If a CLI run finishes with surprising output, inspect the daemon
log as well; long-running analysis/reindex work is owned and logged there.

```bash
RUST_LOG=info pgmcp analyze topics 2>&1 | tee /tmp/topics.log
```

---
