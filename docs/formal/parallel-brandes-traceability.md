# Ordered Parallel Brandes Traceability

Status: implemented and focused-test validated for `libcpg-ax-t4-4`.

## Purpose and terminology

This document specifies pgmcp's deterministic parallel computation of directed
vertex betweenness centrality. It is the traceability ledger joining the
mathematical definition, the libcpg ownership boundary, WorkPool scheduling,
resource and failure semantics, stack-safety argument, examples, tests, and the
finite-state model.

The important terms are:

- **Brandes' algorithm**: the shortest-path dependency-accumulation algorithm
  for betweenness centrality.
- **source**: the start vertex of one shortest-path traversal.
- **source contribution**: one source's score vector before contributions from
  other sources are added.
- **canonical source order**: libcpg's ascending dense `NodeId` order.
- **ordered reduction**: adding source vectors only in canonical source order,
  independently of worker completion order.
- **compressed sparse row (CSR)**: the immutable offsets-and-targets graph
  representation constructed by libcpg's `GraphProjection`.
- **WorkPool**: pgmcp's bounded set of worker threads and priority queues.

The end-to-end flow is illustrated in
[`ordered-parallel-brandes.svg`](../quality/diagrams/ordered-parallel-brandes.svg).

## Mathematical semantics

Let $`G=(V,E)`$ be a directed graph, let $`n=|V|`$, and let $`m=|E|`$ after
parallel-edge canonicalization. For distinct vertices $`s,t,v\in V`$, let
$`\sigma_{st}`$ be the number of shortest directed paths from $`s`$ to $`t`$
and let $`\sigma_{st}(v)`$ count those paths that contain $`v`$. Directed
vertex betweenness is

```math
C_B(v)=\sum_{s\ne v\ne t}\frac{\sigma_{st}(v)}{\sigma_{st}}.
```

For source $`s`$, define its vector contribution as $`b_s(v)`$. Libcpg's
sequential kernel computes the raw vector in ascending source order:

```math
R_0(v)=0,\qquad R_{i+1}(v)=\operatorname{fl}(R_i(v)+b_{s_i}(v)),
```

where $`\operatorname{fl}`$ denotes the IEEE 754 binary64 operation and
$`s_i`$ is source $`i`$ in canonical order. For normalized output and
$`n>2`$, both sequential and parallel paths apply exactly one final division:

```math
C_B^{\mathrm{norm}}(v)=\operatorname{fl}\!\left(
\frac{R_n(v)}{(n-1)(n-2)}\right).
```

### Why completion order is not enough

Binary floating-point addition is not associative. A positive-only example is
$`a=2^{-53}`$ in binary64 round-to-nearest-even arithmetic:

```math
\operatorname{fl}(\operatorname{fl}(1+a)+a)=1,
\qquad
\operatorname{fl}(1+\operatorname{fl}(a+a))=1+2^{-52}.
```

Therefore, sorting *multi-source partial vectors* by chunk index is
reproducible only for one fixed partition; it cannot guarantee bit-for-bit
equality with the sequential source fold. Pgmcp uses one source per indexed
work item, computes raw contributions, and reduces them in source order. That
choice reconstructs the sequential parenthesization, not merely the same
mathematical real-number sum.

## Ownership and architecture

Pgmcp does not implement Brandes graph traversal. The former local
`CompactGraph` and its duplicate dependency-accumulation kernel were deleted.
The responsibilities are now separated as follows:

| Layer | Responsibility |
| --- | --- |
| `graph::libcpg_adapter::to_projection` | Convert petgraph nodes and edges once into deterministic libcpg CSR and retain the `NodeIndex` back-map. |
| `libcpg::accumulate_for_sources` | Validate the projection and execute stack-safe Brandes traversal for the supplied source. |
| `graph::algorithms::betweenness_centrality_parallel` | Preflight total work, submit source-indexed tasks, bound in-flight results, reduce in canonical order, normalize once, and fail closed. |
| `remap_betweenness_centrality` | Reuse the checked sequential adapter's kind, alignment, identity, uniqueness, and finite-score boundary. |
| graph-analysis cron / call graph | Propagate structured failures and persist or expose only complete rankings. |

The worker closure captures only `Arc<GraphProjection>`, one `NodeId`, a copy
of `BetweennessOptions`, and a one-result channel sender. It never captures
petgraph node or edge payloads and requires no `Send` or `Sync` bound on them.

## Literate algorithm

The algorithm below emphasizes the correctness reason for every operation.

```text
ORDERED-PARALLEL-BRANDES(graph, pool, options, cancelled):
    if cancelled():
        reject Cancelled

    (projection, back_map) = TO-LIBCPG-CSR(graph)
    needed = SATURATING-MULTIPLY(projection.node_count,
                                 projection.edge_count)
    if needed > options.max_work:
        reject BudgetExceeded before submitting work

    total = zero vector aligned with projection.nodes
    window = min(node_count, 4 * max(1, pool.active_workers))
    pending = FIFO queue with capacity window
    worker_options = options with normalized = false

    for (chunk_index, source) in canonical projection order:
        if cancelled():
            reject Cancelled
        submit task:
            partial = libcpg::accumulate_for_sources(
                projection, [source], worker_options)
            publish partial on this task's one-result channel
        append (chunk_index, receiver) to pending

        if pending is full:
            receive and validate the oldest indexed partial
            add its aligned scores to total

    while pending is not empty:
        receive and reduce the oldest indexed partial

    if options.normalized and node_count > 2:
        divide every total score by (node_count - 1)(node_count - 2)

    validate and remap the complete vector through the checked adapter
    return the complete NodeIndex-to-score map
```

Each task owns a separate bounded channel. A fast later source may publish
before an earlier one, but only the oldest receiver is reduced. The number of
unreduced vectors cannot exceed `window`, so determinism does not require an
unbounded completion buffer.

## Resource and security contract

The all-source request is preflighted with the same modeled work as sequential
libcpg Brandes:

```math
W=n\,m.
```

Saturating multiplication prevents integer wraparound. If $`W`$ exceeds
`BetweennessOptions::max_work`, no worker is submitted and the structured
`AnalysisError::BudgetExceeded` crosses the adapter boundary. Evaluating each
source separately must not turn one rejected all-source request into many
individually accepted requests; the coordinator's full-work preflight preserves
that security property.

Successful computation requires every source result. Cancellation, WorkPool
shutdown, a disconnected worker channel, a libcpg error, invalid result
metadata, non-canonical nodes, misalignment, or a non-finite score returns an
error. No prefix ranking is labeled complete or persisted.

With $`p`$ active workers and $`w\le 4p`$ in-flight source results, the
coordinator holds $`O(wn)`$ result data. Each running libcpg traversal uses
$`O(n+m)`$ heap storage. The bounded working-space envelope is therefore
$`O(p(n+m)+wn)`$ rather than $`O(n^2)`$ queued results.

## Stack-safety argument

Stack use is independent of graph depth and path length:

1. projection uses heap-backed vectors and maps;
2. WorkPool orchestration is an iterative `for` loop plus a `VecDeque`;
3. libcpg breadth-first traversal uses a heap-backed `VecDeque`;
4. reverse dependency traversal uses a heap-backed explicit `Vec` stack;
5. predecessor, path-weight, distance, and dependency state are heap-backed;
6. ordered reduction iterates aligned slices without recursive calls.

No recursive graph walk remains in pgmcp, and deleting `CompactGraph` also
removes the risk of the two kernels drifting in numerical or resource
semantics.

## Examples

### Schedule permutation

For sources `0`, `1`, and `2`, workers may complete in order `2, 0, 1`.
Their one-result channels retain those results, but the coordinator reads
receivers `0`, `1`, and `2`. The final floating-point operation sequence is
identical to sequential libcpg.

### Trivial graph

An empty graph returns an empty map. A one- or two-node graph returns one exact
zero per node; directed normalization is not applied because its denominator
would be zero.

### Cancellation

A pre-cancelled request returns `ParallelBetweennessError::Cancelled` and no
ranking. Cancellation while waiting also returns the same failure after the
25-millisecond coordination poll; already-running tasks may finish, but their
receivers are dropped and their data is not exposed.

## Formal model

[`tla/OrderedParallelBrandes.tla`](tla/OrderedParallelBrandes.tla) models four
canonical sources, a two-result in-flight window, nondeterministic worker
completion, canonical reduction, preflight budget rejection, and cancellation.

| Invariant | Meaning |
| --- | --- |
| `TypeOK` | Every scheduler field remains within its finite domain. |
| `WindowBounded` | Submitted but unreduced results never exceed the configured window. |
| `ReductionIsCanonicalPrefix` | The reduced sequence is exactly a prefix of canonical source order. |
| `ReducedWorkCompleted` | A source cannot be reduced before its worker completed. |
| `SuccessEqualsSequentialOrder` | Success publishes the complete canonical source sequence. |
| `FailurePublishesNothing` | Cancellation and budget rejection expose no partial result. |
| `BudgetRejectsBeforeSubmission` | An over-budget request submits no work. |

## Verification ledger

| Evidence | Obligation |
| --- | --- |
| `src/graph/algorithms.rs` example/property tests | Exact sequential equality, complete node coverage, trivial graphs, and stack-independent iterative orchestration. |
| `tests/graph_brandes_parallel.rs` | Exact equality across one through four workers, repeated executions, 32 generated graph/worker cases, cancellation, and trivial inputs. |
| `src/graph/libcpg_adapter.rs` tests | Deterministic projection, identity remapping, alignment, finite scores, and libcpg differential oracles. |
| libcpg centrality tests | Naive shortest-path differential, source composition, deep path-count rescaling, malformed projections, budgets, relabeling, and small-stack traversal. |
| `OrderedParallelBrandes.tla` | Scheduler order, bounded buffering, completion-before-reduction, and fail-closed outcomes. |

## Focused verification run 2026-08-17

```bash
cargo test --lib graph::algorithms::tests::
```

Result: 19/19 passed. The partition includes the exact sequential Brandes
property alongside the remaining graph-algorithm examples and properties.

```bash
cargo test --test graph_brandes_parallel
```

Result: 6/6 passed. The suite covers exact equality across one through four
workers, exact repeatability, 32 generated dense graph/worker/normalization
cases, empty and two-node graphs, zero-budget rejection before submission,
fail-closed cancellation, and the 64 KiB coordinator stack.

```bash
(cd docs/formal/tla && ../../../scripts/tlc-capped.sh OrderedParallelBrandes.tla)
```

Result: 63 generated states, 51 distinct states, depth 13, no invariant
violations. Terminal `success`, `cancelled`, and `budget_exceeded` states are
intentional, so the model configuration disables TLC's separate deadlock
diagnostic while retaining every safety invariant.

```bash
plantuml -tsvg docs/quality/diagrams/ordered-parallel-brandes.puml
```

Result: SVG rendered successfully. SHA-256:
`b123f9ae2d4f794361907e761e23d451f98a8faf9c0a98463138120a05189519`.

The campaign-wide `scripts/verify.sh` remains the single epic-end gate and is
intentionally not run at this intermediate stable point.

## References

1. Brandes, U. (2001). *A Faster Algorithm for Betweenness Centrality*.
   *Journal of Mathematical Sociology*, 25(2), 163–177.
   DOI: [10.1080/0022250X.2001.9990249](https://doi.org/10.1080/0022250X.2001.9990249).
2. IEEE Computer Society. (2019). *IEEE Standard for Floating-Point
   Arithmetic (IEEE 754-2019)*.
   DOI: [10.1109/IEEESTD.2019.8766229](https://doi.org/10.1109/IEEESTD.2019.8766229).
3. Knuth, D. E. (1984). *Literate Programming*. *The Computer Journal*,
   27(2), 97–111.
   DOI: [10.1093/comjnl/27.2.97](https://doi.org/10.1093/comjnl/27.2.97).
