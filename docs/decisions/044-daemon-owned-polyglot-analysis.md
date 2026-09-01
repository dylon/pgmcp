# ADR-044 — Daemon-owned polyglot SCC, recursion, and complexity analysis

- **Status:** Accepted
- **Date:** 2026-08-06
- **Relates:** ADR-038 (persistent call resolution), ADR-039 (libcpg CPG substrate)

## Context

pgmcp had two conflicting execution models. The resident HTTP daemon owned an
index, but several CLI paths and `pgmcp serve` could construct another database
pool, run migrations, and instantiate a second core server. Ordinary commands
therefore raced startup migrations and could observe state different from MCP
or REST clients.

The old `recursive_clusters` analysis also treated every name-resolved call as
topological fact. A refresh could retain a deleted function when symbol
extraction skipped a content-hash mismatch below its timestamp watermark, and
unrelated methods named `new`, `get`, or `is_empty` could become false
self-edges or SCCs. Tests, scratch trees, build output, and vendored source were
mixed into the default report.

## Decision

### One core process

Only `pgmcp daemon` constructs the database pool, runs migrations, owns indexer
queues/caches, and serves the core MCP and REST implementations. Stateful CLI
commands call that daemon. `pgmcp serve` is a stdio-to-HTTP MCP proxy, preserving
command-transport compatibility without constructing a second service.

A source-invariant test rejects database creation, migrations, or core-server
construction in non-daemon CLI modules.

### Canonical analysis

`analyze_code` is the canonical file/project API, exposed through MCP, REST
`POST /api/analyze`, and `pgmcp analyze code`. It supports selecting any subset
of:

- control-flow and call-graph strongly-connected components;
- direct and mutually recursive functions;
- heuristic asymptotic time complexity;
- heuristic asymptotic space complexity, including recursive-stack guidance.

libcpg supplies language-independent CPG construction, iterative Kosaraju SCC
decomposition, and complexity estimation. pgmcp enables all libcpg Mode-A
frontends and adds indexed project/file resolution, source locations, lazy
content-addressed caching, production-path filtering, and coverage statistics.
`indexer.max_file_size_bytes` is a storage/chunk/embed threshold, not an
analysis admission rule. Oversized sources retain a streaming byte hash and
are recovered from disk with identity verification; pgmcp disables libcpg's
default source-byte ceiling so a large file either receives the requested
analysis or produces an explicit source/build failure. File-count, graph, and
solver caps remain declared resource boundaries.
Durable generic-language snapshots refresh the parser/resolver graph under the
same index-generation lock and publish only when every source's
`extracted_content_hash` matches its indexed identity. This prevents a failed
large-file extraction from being mistaken for a complete empty snapshot.
The legacy `recursive_clusters` name delegates to this implementation, so the
new report supersedes its behavior while the persistent call graph remains a
complementary cross-file source of exact edges.

### Evidence boundary

Per-file libcpg call targets are candidates, not automatically facts. A call is
accepted only when its receiver/qualifier is compatible with the target scope;
calls through unrelated receivers are rejected. Same-file persistent edges
must be corroborated by that source-level evidence. Cross-file edges must be
`exact_via_import` or `exact_via_binding` at the requested confidence. Bare-name
and ambiguous tiers never create SCC topology.

The SQL resolver now labels an in-file/import match exact only when there is one
candidate, and a versioned resolution signature re-grades existing rows once.
The general materialized call graph excludes confidence-0.3 ambiguous edges.

### Freshness and targeting

Symbol extraction always selects files whose `content_hash` differs from
`extracted_content_hash`, even if a checkout preserved or rewound mtime below
the project watermark. A manual `call-graph` trigger refreshes symbols before
rebuilding edges, so deleting a definition prunes its symbols and FK-linked
references first.

The daemon's `reindex` request can target one file, project, language, or the
whole index. All variants are serialized by the same daemon lock and enqueue
the resident watcher rather than scanning from the caller process. They rebuild
only their selected index-derived rows (never truncate the database), and their
tracked file work receives bounded, fair priority over startup/reconcile work.

## Consequences

- MCP, CLI, and REST observe one migration state, cache, index, and analysis
  implementation.
- Recursion findings carry definitions and call-site locations plus explicit
  coverage/noise statistics.
- Default results omit common non-production paths; callers can opt in.
- Complexity classes are useful prioritization estimates, not formal proofs.
- Conservative resolution can produce false negatives when receiver types are
  unavailable. That is preferred to fabricated refactoring candidates; future
  LSP/type-inference evidence can safely increase coverage.

## Recommended follow-up analyses

The same substrate supports principled additions: dominator/post-dominator and
loop-nest analysis; interprocedural effect and escape/allocation analysis;
bounded resource/potential analysis; change-risk ranking from SCC centrality,
churn, and defects; architecture conformance; clone/refactoring opportunity
classification; and learned runtime/memory regressors calibrated against
benchmark observations. Predictions should retain evidence, calibration, and
uncertainty rather than replace structural facts.
