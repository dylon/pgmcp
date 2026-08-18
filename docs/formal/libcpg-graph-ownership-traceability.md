# Libcpg Graph Ownership Traceability

Status: implemented and focused-test validated for `libcpg-ax-t4-5`.

## Purpose and terminology

This document records the graph-analysis ownership boundary between pgmcp and
libcpg. It joins the mathematical semantics, projection and validation rules,
tool behavior, resource limits, stack-safety argument, examples, and test
evidence for the removal of pgmcp's duplicate graph kernels.

The important terms are:

- **stable identifier**: the caller-visible identity associated with a graph
  vertex; pgmcp maps `NodeIndex` values to dense libcpg `NodeId` values and
  checks the complete inverse map on return;
- **compressed sparse row (CSR)**: libcpg's immutable, heap-backed adjacency
  representation;
- **strongly connected component (SCC)**: a maximal set of vertices in which
  every vertex can reach every other vertex;
- **condensation DAG**: the directed acyclic graph formed by contracting every
  SCC to one component;
- **DIT**: depth of inheritance tree, measured after cyclic parent relations
  are condensed;
- **NOC**: number of distinct immediate children in the original hierarchy;
- **Martin metrics**: afferent coupling (`Ca`), efferent coupling (`Ce`),
  instability (`I`), abstractness (`A`), and main-sequence distance (`D`);
- **reflexion model**: classification of observed dependencies as agreement,
  divergence, absence, or unlayered evidence relative to declared layers;
- **global minimum cut**: the least total-weight undirected edge boundary that
  separates a graph;
- **Burt constraint**: a weighted structural-holes measure combining direct
  and redundant two-hop relationships;
- **checked adapter**: a trust boundary that validates libcpg metadata,
  completeness, canonical ordering, identity, and finite numeric values before
  reconstructing pgmcp values.

The end-to-end flow is illustrated in
[`libcpg-graph-ownership.svg`](../quality/diagrams/libcpg-graph-ownership.svg).

## Mathematical semantics

### Projection and identity

For a pgmcp graph $`G=(V,E)`$, the adapter constructs a deterministic libcpg
projection $`P(G)`$ and a bijection $`f`$ between live petgraph nodes and the
dense domain $`\{0,\ldots,|V|-1\}`$. The boundary accepts a result only when
every expected identifier appears exactly once, no unknown identifier appears,
and every numeric result required for ranking or JSON serialization is finite.

Parallel edges are canonicalized by libcpg's projection rules. Algorithms that
are topological ignore weights; weighted algorithms receive the caller's edge
strengths and reject invalid values according to the libcpg API.

### Hierarchy depth and children

Inheritance input is a set of child-to-parent pairs. Let $`Q`$ be the SCC
condensation of that relation and orient each condensation edge from parent
component to child component. The depth of component $`C`$ is

```math
d(C)=
\begin{cases}
0, & \operatorname{pred}(C)=\varnothing,\\
1+\max_{P\in\operatorname{pred}(C)}d(P), & \text{otherwise}.
\end{cases}
```

Every member of one cyclic SCC receives the same finite depth. For node $`v`$,
NOC remains the number of distinct non-self children in the original relation:

```math
\operatorname{NOC}(v)=
\left|\{u\ne v\mid (u,v)\text{ is a child-to-parent relation}\}\right|.
```

This distinction preserves useful immediate-child information without allowing
malformed cyclic inheritance to recurse forever.

### Martin package metrics

Pgmcp owns module bucketing because directory depth and Cargo workspace layout
are application policies. Libcpg owns structural counting. For module $`M`$,
`Ca` is the number of distinct external vertices that depend on $`M`$, while
`Ce` is the number of distinct external vertices on which $`M`$ depends.

```math
I(M)=
\begin{cases}
0, & Ca(M)+Ce(M)=0,\\
\dfrac{Ce(M)}{Ca(M)+Ce(M)}, & \text{otherwise},
\end{cases}
\qquad
D(M)=\left|A(M)+I(M)-1\right|.
```

Pgmcp retains topic-cohesion presentation and persisted abstractness data. It
must not recompute structural `Ca`, `Ce`, `I`, or `D` locally.

### Minimum cut, attack robustness, and structural holes

For the undirected weighted view induced by a projection, the global cut is

```math
\lambda(G)=\min_{\varnothing\ne S\subsetneq V}
\sum_{u\in S,\,v\notin S}w(u,v).
```

Libcpg deterministically combines reciprocal and parallel weights, ignores
self-loops, and returns a canonical side of the minimum cut. Pgmcp validates
that the returned partition is a non-empty proper subset.

Attack simulation removes caller-ranked vertices iteratively and records the
largest remaining connected component after each step. Its normalized area
under the robustness curve must be finite and lie in $`[0,1]`$; a finite value
outside that interval is an invalid-result error, not a non-finite-number error.

For normalized incident strength $`p_{ij}`$, Burt's constraint is

```math
C_i=\sum_j\left(p_{ij}+\sum_{q\ne i,j}p_{iq}p_{qj}\right)^2.
```

The computation and work budget live in libcpg. Pgmcp only chooses graph scope,
weight extraction, sorting, and response limits.

### Reflexion and exact layering

Every observed import edge is classified exactly once by libcpg reflexion:
same-layer and declared cross-layer edges converge; forbidden covered edges
diverge; and an edge with an uncovered endpoint is unlayered. Missing declared
relations are derived from the difference between allowed and realized layer
pairs.

Layer inference first contracts SCCs and computes longest-path levels on the
condensation DAG. Libcpg reverses source-first levels so layer zero is the
lowest architectural layer. A healthy dependency descends exactly one layer;
a longer descent skips layers, a non-descent is upward, and every cyclic SCC is
reported explicitly.

If an operator asks pgmcp to display $`k`$ layers while the exact hierarchy has
height $`h`$, adjacent exact levels are coarsened by

```math
\operatorname{display}(\ell)=
\min\!\left(k-1,\left\lfloor\frac{\ell k}{h}\right\rfloor\right).
```

This presentation mapping never moves a vertex between SCCs and never changes
the exact libcpg violation classification. Pgmcp maps each component witness to
the lexicographically smallest real import edge; absence of such an edge is a
typed invariant failure, never a synthetic witness.

## Ownership and architecture

| Layer | Owned responsibility |
| --- | --- |
| pgmcp graph loaders | Resolve one project and scope; materialize file, call, inheritance, or module-policy input. |
| `graph::libcpg_adapter` | Deterministic projection, input conversion, result-envelope validation, and identity remapping. |
| libcpg | SCC, condensation, DIT/NOC, degree, k-core, Burt constraint, minimum cut, attack simulation, connected-community refinement, Martin metrics, reflexion, and layering kernels. |
| `graph::algorithms` / `graph::call_graph` | Thin compatibility delegates; WorkPool orchestration remains only where pgmcp owns parallel scheduling. |
| MCP tools and cron | Application policy, limits, labels, persistence, JSON presentation, and propagation of complete results or typed failures. |

The duplicate pgmcp modules `graph::algorithms_ext`, `graph::connectivity`,
`code_analysis::ck_metrics`, and `code_analysis::reflexion` were deleted. The
database queries, import extraction, Cargo-aware module layout, topic cohesion,
SQL aggregation, parser complexity metrics, and WorkPool remain pgmcp concerns.

## Literate boundary algorithm

```text
CHECKED-LIBCPG-ANALYSIS(petgraph, policy, libcpg_analysis):
    resolve policy-owned node domain, weights, buckets, or layer rules
    (projection, back_map) = BUILD-DETERMINISTIC-LIBCPG-CSR(petgraph)

    raw = libcpg_analysis(projection, converted policy)
    if libcpg rejects input or work budget:
        return typed analysis failure

    validate result kind, complete/capped flags, lengths, and counters
    validate canonical identifiers, uniqueness, and full expected coverage
    validate all serialized or ranked numbers are finite and in domain

    mapped = replace every dense NodeId through back_map
    if any identity or witness cannot be mapped exactly:
        return typed invariant failure

    apply only pgmcp-owned labels, limits, persistence, and presentation
    return complete mapped result
```

There is no empty-result fallback for an analysis failure. A tool either emits
a complete result envelope or propagates an error.

## Resource, security, and stack-safety contract

- libcpg enforces algorithm-specific budgets, including the global-min-cut
  node cap, attack-step cap, and Burt neighbor-comparison budget;
- pgmcp bounds user-visible rows independently of analysis correctness;
- projections reject malformed/non-finite weighted input before a ranking or
  partition is exposed;
- result remapping rejects partial, duplicate, unknown, non-canonical, or
  internally inconsistent output;
- graph depth and cycle size do not consume native call-stack depth;
- libcpg's SCC traversal, condensation dynamic programming, component search,
  attack simulation, and hierarchy analysis use heap-backed vectors, queues,
  and explicit stacks;
- pgmcp's adapters and witnesses are iterative loops over bounded collections.

Thus a deep path or one large SCC increases heap work according to the explicit
complexity and budget contracts, but it does not create proportional native
call-stack growth.

## Examples

### Cyclic inheritance

For relations `A -> B`, `B -> A`, and `C -> B` (child to parent), `A` and `B`
form one root SCC at depth zero. `C` is at depth one. NOC remains local: `A`
counts child `B`, `B` counts children `A` and `C`, and `C` counts none.

### Exact layering and coarsening

For a five-level dependency chain and a request for three displayed layers,
exact bottom-first levels `0, 1, 2, 3, 4` map to `0, 0, 1, 1, 2`. SCC
membership and exact skip/upward/cyclic witnesses are unchanged.

### Fail-closed identity

If a libcpg result repeats dense node `2`, omits dense node `4`, reports an
unknown node, or produces an infinite score, the adapter returns a structured
error. It does not silently drop the row or return a partial analysis.

## Verification ledger

| Evidence | Obligation |
| --- | --- |
| `src/graph/libcpg_adapter.rs` example tests | Exact values and checked remapping for Burt constraint, connected refinement, hierarchy, Martin metrics, and layering. |
| `src/graph/libcpg_adapter.rs` property tests | Stable identifier/order invariance, complete coverage, and libcpg differential agreement. |
| adapter small-stack tests | 20,000-node hierarchy and layering chains on a 64 KiB native stack. |
| `tests/libcpg_graph_delegation.rs` | Public min-cut, attack, refinement, hierarchy, Martin, and layering delegation; 48 generated edge-order permutations. |
| `tool_recommend_layering` tests | Exact bottom-first layer output, concrete witnesses, and adjacent-level coarsening properties. |
| `tool_architecture_violations` test | Exact pgmcp configuration conversion and libcpg reflexion classification. |
| graph metrics, algorithms, and call-graph suites | Martin presentation, compatibility delegates, SCC, degree, k-core, and complete error propagation. |
| libcpg unit/property suites | Kernel semantics, canonicalization, malformed inputs, resource caps, and iterative deep-graph behavior. |

## Focused verification run 2026-08-16

The adapter unit partition passed 52/52 tests. Graph metrics passed 11/11,
layering passed 3/3, reflexion conversion passed 1/1, call graph passed 12/12,
and graph algorithms passed 19/19. The public `libcpg_graph_delegation`
integration suite passed 3/3 tests, including its 48 generated edge-order
cases. After replacing the last SCC assertion and cycle-count fallbacks with
typed failures, the complete `graph::` unit/property partition passed 179/179,
architecture/reflexion passed 1/1, and layering passed 3/3. Strict library/test
Clippy passed with `-D warnings`. Library
documentation built successfully; its 128 warnings are the unchanged
repository baseline and none points to this tranche's files.

The PlantUML SVG was byte-reproducible across two renders and passed XML
validation. SHA-256:
`145a3a3902d9a18b7ef6ad256a81c9df8547d6fa15dd7af82d442b10fa1607df`.

The campaign-wide `scripts/verify.sh` remains the single epic-end gate and is
intentionally not run at this intermediate stable point.

## References

1. Chidamber, S. R., and Kemerer, C. F. (1994). *A Metrics Suite for Object
   Oriented Design*. *IEEE Transactions on Software Engineering*, 20(6),
   476–493. DOI:
   [10.1109/32.295895](https://doi.org/10.1109/32.295895).
2. Tarjan, R. E. (1972). *Depth-First Search and Linear Graph Algorithms*.
   *SIAM Journal on Computing*, 1(2), 146–160. DOI:
   [10.1137/0201010](https://doi.org/10.1137/0201010).
3. Stoer, M., and Wagner, F. (1997). *A Simple Min-Cut Algorithm*.
   *Journal of the ACM*, 44(4), 585–591. DOI:
   [10.1145/263867.263872](https://doi.org/10.1145/263867.263872).
4. Murphy, G. C., Notkin, D., and Sullivan, K. J. (2001). *Software Reflexion
   Models: Bridging the Gap between Design and Implementation*.
   *IEEE Transactions on Software Engineering*, 27(4), 364–380. DOI:
   [10.1109/32.917525](https://doi.org/10.1109/32.917525).
5. Blondel, V. D., Guillaume, J.-L., Lambiotte, R., and Lefebvre, E. (2008).
   *Fast Unfolding of Communities in Large Networks*. *Journal of Statistical
   Mechanics: Theory and Experiment*, 2008(10), P10008. DOI:
   [10.1088/1742-5468/2008/10/P10008](https://doi.org/10.1088/1742-5468/2008/10/P10008).
6. Traag, V. A., Waltman, L., and van Eck, N. J. (2019). *From Louvain to
   Leiden: Guaranteeing Well-Connected Communities*. *Scientific Reports*, 9,
   5233. DOI:
   [10.1038/s41598-019-41695-z](https://doi.org/10.1038/s41598-019-41695-z).
7. Knuth, D. E. (1984). *Literate Programming*. *The Computer Journal*, 27(2),
   97–111. DOI:
   [10.1093/comjnl/27.2.97](https://doi.org/10.1093/comjnl/27.2.97).
