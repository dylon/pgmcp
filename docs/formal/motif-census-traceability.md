# Motif Census: Semantics, Re-baseline, and Verification

Status: implemented and model-checked high-use graph slice for
`motif_census`.

## Purpose and vocabulary

An **import graph** is a directed graph `$`G=(V,E)`$` whose vertices are
indexed files and whose arc `$`(u,v)\in E`$` means that file `$`u`$` imports
file `$`v`$`. A **motif** is a small induced topology considered independently
of vertex names. A **dyad** is the pair of possible arcs between two vertices:
mutual when both arcs exist, asymmetric when exactly one exists, and null when
neither exists.

`motif_census` answers one bounded question: how many unordered file triples
belong to each of the sixteen Davis–Leinhardt directed-triad classes, and how
many selected four-file graphlets are complete bidirected cliques or directed
out-stars? Counts are structural evidence. They do not, alone, prove that an
architecture is clean or defective.

## End-to-end architecture

![Motif-census data, budget, and verification flow](../quality/diagrams/motif-census.svg)

The database boundary resolves exactly one project id. It loads project-local
files and `import` edges in stable database-id order, retaining file payloads in
pgmcp's `CodeGraph`. The checked adapter then builds libcpg's deterministic
compressed sparse row (CSR) projection. Directions are preserved; self-loops,
parallel-edge multiplicity, and numeric weights are inert for motif identity.

Both vertex budgets are checked before adjacency construction or combinatorial
enumeration. Libcpg returns a complete fixed-array census or a typed error.
The pgmcp adapter independently checks the triad conservation law and upper
bounds for both graphlets before the response crosses the tool boundary.

## The complete sixteen-class taxonomy

The name `MANx` gives the number of **mutual**, **asymmetric**, and **null**
dyads, followed by an orientation suffix where one is needed. Every triple has
three dyads.

| Index | Name | Characteristic topology |
| ---: | --- | --- |
| 0 | `003` | Three null dyads: no arcs. |
| 1 | `012` | One asymmetric arc. |
| 2 | `102` | One mutual pair. |
| 3 | `021D` | One vertex points to the other two. |
| 4 | `021U` | Two vertices point to one vertex. |
| 5 | `021C` | A directed two-edge chain. |
| 6 | `111D` | The third vertex points into a mutual pair. |
| 7 | `111U` | A mutual pair points toward the third vertex. |
| 8 | `030T` | A transitive directed triangle. |
| 9 | `030C` | A directed three-cycle. |
| 10 | `201` | Two mutual pairs sharing one vertex. |
| 11 | `120D` | The third vertex points to both ends of a mutual pair. |
| 12 | `120U` | Both ends of a mutual pair point to the third vertex. |
| 13 | `120C` | A directed cycle containing one mutual pair. |
| 14 | `210` | Two mutual pairs and one asymmetric pair. |
| 15 | `300` | Three mutual pairs: a complete bidirected triple. |

Every unordered triple is classified exactly once. For `$`n=|V|`$` and class
counts `$`c_0,\ldots,c_{15}`$`, successful output obeys:

```math
\sum_{i=0}^{15} c_i = {n \choose 3}.
```

This is a response invariant, not merely a test oracle. The adapter rejects a
libcpg result whose sixteen slots do not conserve the projected triples.

## Selected four-node graphlets

`graphlets_4.cliques` counts an induced complete bidirected four-clique: every
unordered vertex pair has both arc directions. `graphlets_4.directed_stars`
counts an out-star embedding: one center reaches three leaves, and no arc in
either direction connects any two leaves. Reverse leaf-to-center arcs are
inert for the source-compatible out-star predicate.

For `$`q={n\choose4}`$`, the checked envelope requires:

```math
0 \le \mathtt{cliques} \le q,
\qquad
0 \le \mathtt{directed\_stars} \le q.
```

Although each vertex is considered as a possible center, leaf independence
makes two qualifying centers on the same quadruple contradictory.

## Literate algorithm

The implementation uses a complete 64-entry Batagelj–Mrvar tricode lookup.
Six bits encode the possible directed arcs among an ordered triple
`a < b < c`. The lookup keeps `111D` separate from `111U` and keeps
`120D`, `120U`, and `120C` separate.

```text
function complete_motif_census(project_name):
    project_id := resolve_exactly_one_project(project_name)
    if project_id does not exist or is ambiguous:
        reject the request

    files := load project files ordered by stable database id
    imports := load project-local import edges in stable endpoint order
    projection := checked_petgraph_to_libcpg_CSR(files, imports)

    if number_of_vertices > 512:
        return a typed triad-budget error
    if number_of_vertices > 50:
        return a typed graphlet-budget error

    adjacency := heap_backed_dense_bit_rows(projection_without_self_loops)
    for every a < b < c:
        code := pack(a_to_b, b_to_a, a_to_c, c_to_a, b_to_c, c_to_b)
        triads[class_by_code[code]] += 1

    for every a < b < c < d:
        cliques += is_complete_bidirected(a, b, c, d)
        for each possible center in {a, b, c, d}:
            directed_stars += center_reaches_three_independent_leaves

    verify triple conservation and graphlet bounds
    return the complete named census
```

The time bound is `$`O(n^3+n^4)`$`; dense adjacency bits occupy
`$`O(n\lceil n/64\rceil)`$` machine words. The hard limits make this
exhaustive definition operationally explicit rather than silently sampling.

## Resource and output contract

| Result family | Default and hard ceiling | Failure semantics |
| --- | ---: | --- |
| Directed triads | 512 vertices | `BudgetExceeded` before enumeration. |
| Four-node graphlets | 50 vertices | `BudgetExceeded` before enumeration. |

One tool call requests both families, so the 50-vertex graphlet ceiling is the
binding default for a successful complete response. A 51-file project does not
receive triads paired with silently empty graphlets; it receives an explicit
error.

A successful response includes `complete=true`, the effective limits, every
named class including zero counts, and both graphlets. The five-file planted
corpus has ten triples:

```json
{
  "n_nodes": 5,
  "n_edges": 6,
  "complete": true,
  "triads": [
    {"motif": "012", "count": 4},
    {"motif": "102", "count": 2},
    {"motif": "021U", "count": 1},
    {"motif": "021C", "count": 1},
    {"motif": "111U", "count": 1},
    {"motif": "030C", "count": 1}
  ],
  "graphlets_4": {"cliques": 0, "directed_stars": 0}
}
```

The real response contains all sixteen rows in canonical order; the example
shows only its nonzero rows.

## Semantic re-baseline

The former pgmcp-local implementation did not implement the taxonomy it
advertised. It collapsed `111D` and `111U`, collapsed the `120` family, and
published labels whose positions did not align with the returned count slots.
It also returned triads but silently omitted all four-node graphlets above 50
vertices.

The libcpg migration deliberately changes those outputs:

1. `111D` and `111U` have independent slots.
2. `120D`, `120U`, and `120C` have independent slots.
3. all sixteen public labels are imported from libcpg's authoritative order;
4. insertion order cannot affect fixed-array results;
5. oversized requests fail before work instead of returning a partial census.

The duplicated pgmcp classifier and its misleading labels have been deleted.

### Persistence and cron boundary

`motif_census` is a live, read-only analysis over the materialized
`code_graph_edges` import relation. There is no motif-result table or cron job
that persists census values, so no stored motif rows require migration. The
re-baseline is pinned by the real-PostgreSQL tool oracle against freshly seeded
materialized graph rows. Effect enrichment reuses the already resolved project
id; query failures propagate and cannot become an empty healthy result.

## Stack-safety argument

Graph depth does not consume native call stack:

1. petgraph-to-CSR projection is iterative and heap backed;
2. adjacency is a heap-allocated `Vec<u64>` rather than recursive topology;
3. triple and quadruple enumeration use bounded loops;
4. response validation folds fixed arrays iteratively;
5. serialization traverses fixed-size census arrays.

The composed adapter is exercised at the complete 50-vertex census ceiling on
a 64 KiB native stack. Generated-graph property tests separately cover graphs
with self-loops, parallel edges, arbitrary directions, and insertion-order
permutations.

## Failure and security posture

- Blank, missing, or duplicate project names fail closed.
- Only files and import edges belonging to the resolved project enter the
  graph; stale cross-project edges are excluded by the shared graph loader.
- Both combinatorial limits are checked before expensive work.
- No output is labeled complete unless the conservation and graphlet checks
  pass.
- Database and effect-enrichment failures propagate as MCP errors.
- Edge weights, loops, and multiplicity cannot smuggle extra motif counts.
- The tool is read-only and holds no lock across analysis.

## Formal model and traceability

`tla/MotifCensusScope.tla` models unique, missing, and duplicate project names;
the independent hard ceilings; the exact planted five-node census; census
conservation; failure-without-partial-output; and distinct `120D`, `120U`, and
`120C` results.

| Invariant | Meaning |
| --- | --- |
| `NonUniqueProjectRejected` | Missing and duplicate names never produce a census. |
| `BudgetsGateCompleteness` | `complete` is true exactly when both vertex ceilings hold for a resolved project. |
| `SuccessfulCensusConservesTriples` | The sixteen slots sum to `$`{n\choose3}`$`. |
| `FailureReturnsNoPartialCensus` | Rejected and over-budget requests expose no partial counts. |
| `PlantedGraphExact` | The mixed five-node oracle has its exact six nonzero class counts and zero graphlets. |
| `Former120ClassesDistinct` | The three formerly collapsed `120` classes remain independent. |

Authoritative implementation and evidence:

| Concern | Source |
| --- | --- |
| Exact project scoping | `src/mcp/tools/sota_helpers.rs`, `src/mcp/tools/fix_helpers.rs` |
| Checked libcpg boundary | `src/graph/libcpg_adapter.rs` |
| User-facing response | `src/mcp/tools/tool_motif_census.rs` |
| Tool registration and usage description | `src/mcp/server/handlers/graph_advanced.rs` |
| Formal model | `docs/formal/tla/MotifCensusScope.tla` |
| Real-PostgreSQL oracle | `pgmcp-testing/tests/oracle_motif_census.rs` |

## Verification record — 2026-08-16

```bash
tlc -config docs/formal/tla/MotifCensusScope.cfg \
  docs/formal/tla/MotifCensusScope.tla
```

TLC result: 14 generated states, 7 distinct states, no invariant violations.

```bash
PGMCP_TEST_DATABASE_URL=postgres://dylon@127.0.0.1:55435/postgres \
  PGMCP_TEST_DB_CONCURRENCY=1 \
  cargo test -p pgmcp-testing --test all oracle_motif_census -- \
  --test-threads=1
```

Integration result: 4/4 passed without skips. The oracles assert the exact
mixed-corpus response and repeated bytes, distinct formerly collapsed `120`
classes, explicit 51-node budget failure, and effect-query failure propagation.

The focused pgmcp unit suite passes 5/5 tests. It covers all sixteen hand-built
triad representatives, exact clique/out-star semantics, loops and parallel
edges, typed budget and malformed-envelope failures, 128 generated cases with
direct libcpg equality and byte-stable insertion permutations, and the 64 KiB
stack-safety ceiling case.

## References

1. P. W. Holland and S. Leinhardt, “A Method for Detecting Structure in
   Sociometric Data,” *American Journal of Sociology* 76(3), 1970.
   [doi:10.1086/224954](https://doi.org/10.1086/224954).
2. V. Batagelj and A. Mrvar, “A subquadratic triad census algorithm for large
   sparse networks with small maximum degree,” *Social Networks* 23(3), 2001.
   [doi:10.1016/S0378-8733(01)00035-1](https://doi.org/10.1016/S0378-8733(01)00035-1).
3. R. Milo et al., “Network Motifs: Simple Building Blocks of Complex
   Networks,” *Science* 298(5594), 2002.
   [doi:10.1126/science.298.5594.824](https://doi.org/10.1126/science.298.5594.824).
4. N. Pržulj, “Biological network comparison using graphlet degree
   distribution,” *Bioinformatics* 23(2), 2007.
   [doi:10.1093/bioinformatics/btl301](https://doi.org/10.1093/bioinformatics/btl301).
