# Community Detection Formal Verification Traceability

Status: focused graph-analysis slice for `community_detection`.

## Scope

The refreshed 31-day `mcp_tool_calls` ranking shows `community_detection` at 3
calls, the next uncovered tool after `api_stability`. The tool is read-only: it
loads a project-scoped graph, runs Louvain community detection, and returns
community membership and modularity diagnostics.

| Tool | Obligations | Evidence |
| --- | --- | --- |
| `community_detection` | Reject blank/missing/duplicate projects; validate `graph_type`; reject non-finite resolution and clamp finite values; exclude stale `code_graph_edges` whose source/target files belong to another project; use deterministic multi-level libcpg Louvain with canonical identifiers; emit byte-identical repeated output for an unchanged graph; reuse the resolved project id for effect enrichment; emit numeric modularity/community fields; keep command-line interface (CLI) dispatch bounded independently of catalog size; remain read-only with no persistent locks. | `tla/CommunityDetectionScope.tla`; `oracle_community_detection`; `libcpg_adapter` example, malformed-envelope, property, and small-stack tests. |

## Issues Found And Corrected

The tool resolved projects with a raw `SELECT id FROM projects WHERE name = $1`
and `fetch_optional`, rather than the shared duplicate-aware resolver.

Correction: project names are trimmed and resolved through `project_id_or_err`,
so blank, missing, and duplicate names fail closed.

Unknown `graph_type` values silently selected the combined graph. Resolution
was accepted without finite checks or bounds.

Correction: `graph_type` is closed to `import | co_change | combined`, blank
means the default `import`, and finite resolution values clamp to `0.05..=10.0`.

The edge query scoped `code_graph_edges.project_id`, but did not require joined
`indexed_files` rows to belong to that same project. A stale cross-project edge
could pull another project's file path into the graph.

Correction: source and target file joins now require `indexed_files.project_id =
code_graph_edges.project_id`; stale target rows are excluded.

The response used string `modularity_q` and `community_count`, while the oracle
expected numeric `modularity`, `num_communities`, and per-community `members`.

Correction: the response keeps the existing fields and adds numeric compatibility
fields so clients can validate the graph invariant directly.

The former pgmcp-local Louvain pass used hash-map iteration for equal-gain moves,
stopped before graph aggregation, and allowed its node identities to inherit
unspecified database row order. Repeated responses and persisted community
identifiers therefore lacked a byte-stability contract.

Correction: graph rows are ordered before petgraph node construction, the tool
delegates to libcpg's bounded multi-level Louvain kernel, the checked adapter
rejects malformed result envelopes, and ordered response assembly makes
unchanged repeated calls byte-identical. Community identifiers are contiguous
and ordered by each block's smallest stable graph node. This is an intentional
semantic re-baseline, so call-graph and topic-clustering materializations must be
rerun after upgrading; the detailed operational contract is in
`docs/quality/code-quality-metrics.md`.

The CLI dispatch path previously awaited every tool body inside one roughly
330-arm `async` match. Rust therefore represented the dispatcher as an
aggregate future sized for the largest arm. Constructing that future overflowed
an ordinary 2 MiB test thread before `community_detection` was first polled.

Correction: the name match now calls a non-inlined, per-tool constructor that
deserializes only the selected parameter type and returns a heap-boxed future.
The catalog-sized frame is eliminated, while invalid parameters still fail
before any tool body runs. A regression drives the real `call_tool_cli` path on
a 256 KiB thread stack with a deterministic mock database.

## Formal Model

`tla/CommunityDetectionScope.tla` models valid and invalid project resolution,
closed graph types, finite resolution clamping, stale source/target edges,
same-project effect enrichment, and numeric community envelope output.

Checked invariants:

| Invariant | Meaning |
| --- | --- |
| `InvalidRequestsReject` | Invalid projects, graph types, and non-finite resolution reject without rows. |
| `GraphTypeClosed` | Accepted graph type is one of the closed modes. |
| `ResolutionBounded` | Accepted resolution is finite and bounded. |
| `StaleEdgesExcluded` | Cross-project file edges cannot leak into output. |
| `EffectEnrichmentUsesResolvedProject` | Effect enrichment uses the same project id as graph rows. |
| `NumericCommunityEnvelope` | Accepted responses include numeric modularity/community fields. |
| `DeterministicCommunityEnvelope` | An unchanged graph produces byte-identical output with canonical contiguous community identifiers. |
| `ReadOnlyNoHeldLock` | The model has no write or held-lock path. |

## Verification Run 2026-06-06

```bash
cargo nextest run -p pgmcp-testing --test oracle_community_detection --build-jobs 1
```

Result: 3/3 passed for the focused community-detection oracle suite.

```bash
env PGMCP_TLC_JAVA_XMX=256m PGMCP_TLC_MEMORY_MAX=1536M PGMCP_TLC_METASPACE=64m \
  PGMCP_TLC_CLASS_SPACE=32m PGMCP_TLC_CODE_CACHE=128m \
  ../../../scripts/tlc-capped.sh CommunityDetectionScope.tla
```

Result: TLC exit 0; 7 distinct states, 14 states generated; no invariant
violations.

## Verification Run 2026-08-16

```bash
cargo test -p pgmcp --lib louvain
cargo test -p pgmcp --lib community_remapping_rejects_every_malformed_result_shape
cargo test -p pgmcp --lib cron::topic_graph::tests
cargo test -p pgmcp --lib topic_analysis::cooccurrence::tests
cargo test -p pgmcp-testing --test all louvain
```

Results: 7/7 adapter, partition, determinism, and small-stack tests; 1/1
malformed-envelope test; 3/3 graph-topic tests; 2/2 co-occurrence tests; and
3/3 hand-computed or published-graph oracles passed.

```bash
env PGMCP_TEST_DATABASE_URL=postgres://pgmcp_test@127.0.0.1:55440/postgres \
  cargo test -p pgmcp-testing --test all community_detection
env PGMCP_TEST_DATABASE_URL=postgres://pgmcp_test@127.0.0.1:55440/postgres \
  cargo test -p pgmcp-testing --test all \
  cron_jobs_e2e::call_graph_cron_persists_exact_libcpg_function_centralities_deterministically
env PGMCP_TEST_DATABASE_URL=postgres://pgmcp_test@127.0.0.1:55440/postgres \
  cargo test -p pgmcp-testing --test all \
  cron_jobs_e2e::topic_clustering_populates_code_topics
```

Results: 4/4 community-tool integration tests passed, including byte-identical
repeated output and the 256 KiB CLI-dispatch stack regression. The call-graph
and topic-clustering cron oracles each passed twice-materialized equality; the
topic oracle persisted two balanced planted communities, 24 exact assignments,
and canonical community identifiers.
