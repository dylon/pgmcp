# Circular Dependencies: Semantics, Architecture, and Verification

Status: implemented and model-checked high-use graph slice for
`circular_dependencies` and `fix_circular_dependency`.

## Purpose and vocabulary

An **import graph** is a directed graph `$`G=(V,E)`$` in which each vertex in
`$`V`$` is an indexed file and each edge `$`(u,v)\in E`$` means that file
`$`u`$` imports file `$`v`$`. A **simple cycle** is a non-empty sequence of
distinct vertices whose consecutive pairs, including the last-to-first pair,
are import edges. Consequently, a self-import is a valid length-one cycle.

A **strongly connected component** (SCC) is a maximal set of vertices that can
all reach one another. SCC filtering eliminates acyclic regions before cycle
enumeration. A **canonical cycle** is rotated so its smallest stable file
identity comes first. Canonical cycles are ordered first by length and then by
their stable identities; paths are presentation labels and do not determine
the order.

The two tools serve different questions:

| Tool | Question answered |
| --- | --- |
| `circular_dependencies` | Which bounded, canonical import cycles exist, and was the retained prefix truncated? |
| `fix_circular_dependency` | For each retained cycle, which dependency edge has the smallest global PageRank perturbation, and what typed remediation should break it? |

## End-to-end architecture

![Cycle-analysis data and verification flow](../quality/diagrams/cycle-analysis.svg)

The database boundary resolves exactly one project id before loading data.
Files are ordered by database id, import edges are scoped by that resolved id,
and cross-project targets are excluded. `CodeGraph` retains file payloads while
the checked adapter projects topology into libcpg's deterministic compressed
sparse row (CSR) representation.

Libcpg then performs iterative Tarjan SCC decomposition and bounded simple-cycle
enumeration. The pgmcp adapter validates the entire returned envelope—node
alignment, cycle simplicity, edge closure, canonical rotation and order, hard
limits, and truncation witness—before mapping stable identities back to files.

## Cycle semantics

For a cycle `$`c=\langle v_1,\ldots,v_k\rangle`$`, validity is:

```math
k \ge 1
\;\land\;
\forall i\ne j,\;v_i\ne v_j
\;\land\;
\forall i\in\{1,\ldots,k\},\;(v_i,v_{(i\bmod k)+1})\in E.
```

The implementation retains a canonical prefix rather than an arbitrary
sample. Let `$`C_L(G)`$` be all canonical cycles whose length is at most
`$`L`$`, ordered by `(length, stable identity sequence)`, and let `$`K`$` be
the effective count cap. The retained result is:

```math
R = \operatorname{prefix}_{\min(K,\lvert C_L(G)\rvert)}(C_L(G)).
```

If another cycle exists after `$`R`$`, the response sets `truncated=true`,
reports `dropped_cycles=1` as a proven lower bound, and returns that next cycle
as `first_dropped_cycle`. Enumeration stops there; it does not traverse an
unbounded suffix merely to claim an exact omitted count.

### Resource contract

| Parameter | Default | Effective domain | Meaning |
| --- | ---: | ---: | --- |
| `max_cycle_length` | 10 | `1..=32` | Maximum vertices in a retained or witness cycle. |
| `max_cycles` on `circular_dependencies` | 10,000 | `0..=100000` | Maximum retained cycles; zero still probes for one witness. |
| `limit` on `fix_circular_dependency` | 20 | `1..=100` | Maximum retained cycles and generated fixes. |

The length and count limits are independent. The server clamps signed JSON
integers before conversion to `usize`, preventing negative values from becoming
large unsigned budgets.

## Literate algorithm

The cycle pipeline is expressed below as executable-intent pseudocode. Every
graph-depth-dependent worklist is heap allocated.

```text
function canonical_cycles(project_name, requested_length, requested_count):
    project_id := resolve_exactly_one_project(project_name)
    if project_id does not exist or is ambiguous:
        reject the request

    files := load project files ordered by stable database id
    imports := load project-local import edges in stable endpoint order
    graph := build CodeGraph(files, imports)
    projection := checked_petgraph_to_libcpg_CSR(graph)

    L := clamp(requested_length, 1, 32)
    K := clamp(requested_count, 0, 100000)
    components := iterative_tarjan(projection)

    for length from 1 through min(L, number_of_vertices):
        for start in stable vertex order:
            if start's component cannot contain a cycle of this length:
                continue
            enumerate simple paths with explicit DFS frames
            canonicalize each closed path by rotation
            retain cycles until K are present
            on the next unique cycle:
                return retained cycles plus the first-dropped witness

    return the complete retained cycle sequence
```

SCC discovery is linear in vertices and edges, `$`O(|V|+|E|)`$`. Simple-cycle
enumeration is necessarily output-sensitive; classic elementary-circuit
algorithms have complexity parameterized by the number of cycles. The explicit
length and count caps bound pgmcp's retained work and output. Tarjan's SCC
algorithm and Johnson's elementary-circuit analysis provide the theoretical
context, while libcpg uses its own deterministic bounded, iterative search.

## Fix selection by structural perturbation

For every unique edge `$`(u,v)`$` in retained cycles, the fix tool removes all
parallel copies of that logical dependency, recomputes deterministic PageRank,
and measures the global L1 change:

```math
\Delta(u,v)=\sum_{x\in V}\left|\pi_G(x)-\pi_{G\setminus(u,v)}(x)\right|.
```

The selected edge minimizes `$`\Delta(u,v)`$`; canonical edge order breaks
exact ties. PageRank uses damping `0.85`, tolerance `$`10^{-12}`$`, and at most
1,000 iterations. Non-convergence, node misalignment, or a missing candidate
edge is a typed analysis failure rather than a guessed recommendation.

After edge selection, Stable Dependencies Principle (SDP) evidence chooses
`invert_dependency` or `extract_interface`. A self-import is redundant by
construction and therefore emits `remove_dependency` directly. The response
contains the numeric delta, rationale, affected paths, executable steps,
confidence, estimated effort, and the same truncation envelope as cycle
enumeration.

## Worked examples

For two planted cycles—`util/util.rs` ↔ `api/api.rs` and
`core/a.rs` → `core/b.rs` → `core/c.rs` → `core/a.rs`—the canonical response
prefix is:

```json
{
  "max_cycle_length": 10,
  "max_cycles": 10000,
  "cycle_count": 2,
  "cycles": [
    {"length": 2, "files": ["util/util.rs", "api/api.rs"]},
    {"length": 3, "files": ["core/a.rs", "core/b.rs", "core/c.rs"]}
  ],
  "truncated": false,
  "dropped_cycles": 0,
  "first_dropped_cycle": null
}
```

With `max_cycles=1`, the two-cycle is retained and the three-cycle becomes the
first-dropped witness. With `max_cycle_length=1`, only self-imports can be
reported. A self-import fix contains:

```json
{
  "edge_to_break": {"source": "core/a.rs", "target": "core/a.rs"},
  "recommended_fix": {
    "action": "remove_dependency",
    "estimated_effort": "small"
  }
}
```

## Stack-safety argument

Graph depth does not consume native call stack:

1. CSR construction uses iterative insertion and heap-backed total ordering.
2. Tarjan traversal stores `(vertex, next-successor)` frames in a `Vec`.
3. SCC member and condensation ordering uses a binary heap rather than an
   input-sized recursive slice sort.
4. Cycle search stores path, membership bits, and DFS frames on the heap.
5. Canonical cycle ordering and pgmcp remapping are iterative.

Both libcpg and the composed pgmcp lock-cycle path run 4,096-node deep-graph
regressions on a 64 KiB native stack. This tests the composed boundary where
individually iterative functions can otherwise expose hidden stack use in
sorting or canonicalization.

## Failure and security posture

- Duplicate display names fail closed instead of selecting an arbitrary
  workspace.
- Missing projects return `invalid_params`.
- Database, projection, PageRank, and serialization failures propagate as MCP
  errors; they do not fabricate empty healthy results.
- Only resolved project-local `import` edges enter the graph.
- Hard caps limit adversarial cycle-dense inputs.
- Every retained and witness cycle is checked for known nodes, unique members,
  canonical rotation, closing edges, and global canonical order.

## Formal model and traceability

`tla/CircularDependenciesScope.tla` models unique, duplicate, and missing
project names; negative, zero, normal, and oversized values for both limits;
self-loops; project-scoped edges; canonical prefix retention; and the exact
first-dropped envelope.

| Invariant | Meaning |
| --- | --- |
| `NonUniqueProjectRejected` | Missing or duplicate project display names never produce cycles. |
| `EffectiveLimitsClamped` | Both response limits equal their signed-input clamp functions. |
| `ReportedCyclesProjectScoped` | Every reported vertex belongs to the resolved project. |
| `ReportedCyclesWithinMax` | No retained cycle exceeds the effective length limit. |
| `ReportedCyclesAreClosedImportCycles` | Every retained cycle is simple and backed by closing import edges. |
| `EnumerationEnvelopeExact` | Cycles are precisely the canonical count-bounded prefix and truncation exposes precisely its next element. |
| `NoCyclesOnRejected` | Rejected requests have an empty, non-truncated envelope. |

Authoritative implementation and evidence:

| Concern | Source |
| --- | --- |
| Database scoping and ambiguity | `src/mcp/tools/fix_helpers.rs` |
| Checked libcpg boundary | `src/graph/libcpg_adapter.rs` |
| User-facing cycle tool | `src/mcp/tools/tool_circular_dependencies.rs` |
| PageRank-delta remediation | `src/mcp/tools/tool_fix_circular_dependency.rs` |
| Lock-cycle consumers | `src/graph/lock_order.rs`, `src/concurrency/mod.rs` |
| Formal model | `docs/formal/tla/CircularDependenciesScope.tla` |
| PostgreSQL oracle | `pgmcp-testing/tests/oracle_circular_dependencies.rs` |

## Verification record — 2026-08-16

```bash
env PGMCP_TLC_MEMORY_MAX=768M PGMCP_TLC_JAVA_XMX=512m \
  PGMCP_TLC_WORKERS=1 timeout 60 scripts/tlc-capped.sh \
  -config docs/formal/tla/CircularDependenciesScope.cfg \
  docs/formal/tla/CircularDependenciesScope.tla
```

TLC result: 20 generated states, 10 distinct states, no invariant violations.

```bash
PGMCP_TEST_DATABASE_URL=postgres://pgmcp_test@127.0.0.1:55441/postgres \
  PGMCP_TEST_DB_CONCURRENCY=1 \
  cargo test -p pgmcp-testing --test all oracle_circular_dependencies
```

Integration result: 9/9 passed. The tests assert byte-stable canonical output,
both limits, exact truncation witnesses, ambiguous-name rejection, self-loop
semantics, direct self-import removal, and the exact database-backed PageRank
edge choice and interface target. They also prove the complete typed empty
envelope for an acyclic graph, signed-limit clamping, and fail-closed strategy
validation. The focused pgmcp cycle unit suite passes 25/25 tests, including
example, property, malformed-envelope, and 64 KiB stack-safety cases.

## References

1. R. E. Tarjan, “Depth-First Search and Linear Graph Algorithms,” *SIAM
   Journal on Computing* 1(2), 1972.
   [doi:10.1137/0201010](https://doi.org/10.1137/0201010).
2. D. B. Johnson, “Finding All the Elementary Circuits of a Directed Graph,”
   *SIAM Journal on Computing* 4(1), 1975.
   [doi:10.1137/0204007](https://doi.org/10.1137/0204007).
