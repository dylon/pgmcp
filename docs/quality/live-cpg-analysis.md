# Live Code Property Graph analysis

> **Status:** implemented on `feature/libcpg-ax-epic`
> **Scope:** exact cohesion, exact structural clone classes, embedding clone
> candidates, and advisory taint/injection flows over indexed projects
> **Architecture rule:** pgmcp owns loading, policy, evidence, and presentation;
> libcpg owns source-language lowering and analysis semantics.

This guide explains the live Code Property Graph (CPG) path used by `lcom4`,
`lsh_clone_detection`, `taint_analysis`, and `injection_candidates`. “Live”
means that each request obtains content-hash- and builder-signature-validated
graphs from `CpgService`; it does not reconstruct program semantics from SQL,
regular expressions, or a second parser.

The separation matters. A positive result must retain the graph evidence that
produced it. An empty security result must retain enough coverage and solver
evidence to distinguish “no modeled flow exists” from “analysis stopped early”
or “this language was unsupported.”

## Reading path

| Goal | Read first | Tool |
|---|---|---|
| Find a nominal type with separable responsibilities | [Exact LCOM4 cohesion](#exact-lcom4-cohesion) | `lcom4` |
| Find copied or structurally equivalent functions | [Two clone-evidence channels](#two-clone-evidence-channels) | `lsh_clone_detection` |
| Trace modeled data from a source to a sink | [Advisory taint semantics](#advisory-taint-semantics) | `taint_analysis` |
| Focus on SQL, command, or evaluation injection | [Injection projection](#injection-projection) | `injection_candidates` |
| Decide whether an empty result supports a negative claim | [Completeness and limits](#completeness-and-limits) | inspect the response evidence |

## Vocabulary and notation

Every acronym and symbol used later is defined here.

| Term or symbol | Definition |
|---|---|
| **Abstract Syntax Tree (AST)** | A tree describing the grammatical structure of source code. |
| **Control-Flow Graph (CFG)** | A directed graph whose edges describe possible execution order inside a function. |
| **Data-Flow Graph (DFG)** | A directed graph whose typed edges describe definitions, uses, values, and related transfers. |
| **Program-Dependence Graph (PDG)** | A graph combining data and control dependence; libcpg uses bounded PDGs when checking Type-4 clones. |
| **Code Property Graph (CPG)** | One typed property graph overlaying AST, CFG, DFG, call, import, and related program relations on a shared node set. |
| **Information Flow through Distributive Subsets (IFDS)** | A finite-distributive interprocedural data-flow framework. libcpg uses an SCC-scheduled, bounded summary formulation for taint. |
| **Interprocedural Distributive Environment (IDE)** | A related framework that associates values with IFDS facts. libcpg summaries retain witness and evidence values in a finite monotone lattice. |
| **Strongly Connected Component (SCC)** | A maximal directed subgraph in which every vertex reaches every other. Recursive call groups are solved to a bounded fixpoint by SCC. |
| **Lack of Cohesion in Methods 4 (LCOM4)** | The number of connected components in a nominal type's method graph after shared-field and internal-call edges are added. |
| **Locality-Sensitive Hashing (LSH)** | A candidate-generation technique that makes similar vectors likely to share a bucket. It is not an exact clone proof. |
| **SimHash** | The 64-bit random-hyperplane signature used by pgmcp's embedding candidate channel. |
| **Weisfeiler–Lehman (WL) refinement** | Iterative graph-label refinement used as a Type-4 PDG prefilter. |
| **VF2** | A backtracking graph-isomorphism algorithm used as the final bounded Type-4 structural verifier. |
| **Source, sink, sanitizer** | Respectively, an operation introducing modeled untrusted data, a security-sensitive consumer, and an operation whose catalog model kills the relevant flow. |
| **Witness** | A deterministic ordered sequence of typed CPG nodes supporting a reported source-to-sink flow. |
| **Modeled scope** | The files and language frontends represented in the CPGs actually submitted to an analysis. |
| **Cap** | A declared resource limit. A cap either fails the request before partial admission or is returned as explicit incompleteness evidence. |
| **Opaque external call** | A call not represented by an analyzed function body. The taint catalog supplies a conservative source, sink, sanitizer, passthrough, or havoc model. |
| $`C`$ | One nominal class, struct, enum, or trait. |
| $`M_C`$ | The set of methods owned by $`C`$. |
| $`F_C`$ | The set of fields owned by $`C`$. |
| $`A(m) \subseteq F_C`$ | Fields with typed read or write evidence from method $`m`$. |
| $`\kappa(G)`$ | Number of connected components in undirected graph $`G`$. |
| $`x,y \in \mathbb{R}^d`$ | Two embedding vectors of dimension $`d`$. |

## Ownership and end-to-end architecture

Yamaguchi et al. introduced the CPG as a unified graph representation for
syntax, control flow, and data flow, enabling vulnerability queries to cross
traditional representation boundaries
([DOI 10.1109/SP.2014.44](https://doi.org/10.1109/SP.2014.44)). pgmcp follows
that principle without making its database schema a second program-analysis
intermediate representation.

![Live CPG analysis pipeline](diagrams/live-cpg-analysis-pipeline.svg)

Diagram source:
[`live-cpg-analysis-pipeline.puml`](diagrams/live-cpg-analysis-pipeline.puml).

The ownership boundary is:

| Component | Owns | Does not own |
|---|---|---|
| `CpgService` | source lookup, cache validation, libcpg frontend selection | LCOM, clone, or taint semantics |
| `LiveProject` | complete supported-file admission, stable file order, aggregate caps, unsupported-language accounting | source parsing or a parallel graph |
| `LiveProgram` | collision-free merge evidence, file scopes, import and call-resolution evidence, source anchoring | alternate call or taint algorithms |
| libcpg | CPG construction, method-field projection, clone taxonomy, IFDS summaries, taint catalog and transfer semantics | database access or MCP response policy |
| MCP tool adapters | parameter validation, response limits, effect enrichment, stable JSON channels, user guidance | regex fallback, silent partial admission, synthetic witnesses |

### Literate algorithm: load one complete supported project

**Purpose.** Admit either the entire supported subset of an indexed project or
an explicit resource error. Unsupported languages remain counted evidence.

```text
LOAD-LIVE-PROJECT(project):
    resolve project to exactly one database identifier
    fetch at most 10,001 indexed file ids ordered by relative path then id
    if more than 10,000 files were observed:
        fail with a file-cap error before analysis

    supported := empty ordered sequence
    unsupported := empty ordered language counter
    nodes := 0
    edges := 0

    for each indexed file in order:
        ask CpgService for a validated libcpg graph
        if the language has no frontend:
            increment unsupported[normalized language]
            continue
        add graph node and edge counts using saturating accounting
        if nodes exceeds 2,000,000 or edges exceeds 8,000,000:
            fail before returning a partial supported-file sequence
        append the live graph

    return supported, unsupported, nodes, edges
```

`indexer.max_file_size_bytes` is not an admission step in this algorithm.
Files above that storage/chunk/embed threshold retain a streaming hash and are
read from disk with identity verification when `CpgService` needs them. Legacy
oversized rows are verified against their historical size/mtime identity.
Libcpg's source-byte default is disabled by pgmcp; declared file-count,
aggregate node/edge, solver, and presentation caps remain the resource boundary.

Project-wide analyses then merge the supported graphs with libcpg's
collision-free node remapping, build the import overlay, and resolve calls.
The composed graph is rejected if overlay construction raises the aggregate
edge count above 8,000,000.

## Exact LCOM4 cohesion

Hitz and Montazeri define structural cohesion through a method graph in which
shared instance-variable access and method calls connect methods. Their 1995
paper is available from the University of Klagenfurt publication archive
([primary paper](https://www.isys.uni-klu.ac.at/PDF/1995-0043-MHBM.pdf)); the
archive does not list a DOI for the proceedings item.

For a nominal type $`C`$, pgmcp asks libcpg for the typed method-field graph
$`G_C=(M_C,E_C)`$. Its undirected method relation is:

```math
E_C = \left\{\{m,n\} \mid m,n \in M_C,\;m\ne n,\;
\left(A(m)\cap A(n)\ne\varnothing\right)
\lor \operatorname{calls}(m,n)
\lor \operatorname{calls}(n,m)\right\}.
```

LCOM4 is therefore:

```math
\operatorname{LCOM4}(C)=\kappa(G_C).
```

A field edge requires typed CPG read/write evidence for a field owned by the
same nominal type. A call edge requires a uniquely resolved call between owned
methods. The component count uses an iterative disjoint-set forest, so native
call-stack consumption does not grow with method-graph depth.

The public tool is deliberately a review-candidate projection:

- types with fewer than two methods are omitted;
- cohesive types with LCOM4 below 2 are omitted;
- each returned row includes LCOM1 through LCOM5 plus method, field,
  field-access, and internal-call evidence counts;
- rows are ordered by descending LCOM4, then method count, path, line, name,
  and node identifier;
- `matching_containers` counts the complete supported result before response
  limiting, while `containers_truncated` reports presentation truncation.

An LCOM4 value of 2 or more is evidence of separable method groups, not an
automatic refactoring verdict. Domain boundaries, generated code, adapters,
and intentionally independent protocol implementations can be valid reasons
for multiple components.

## Two clone-evidence channels

The clone tool keeps structural program evidence separate from embedding
similarity. This prevents a probabilistic retrieval shortcut from being
presented as an exact code-clone classification.

![Exact and embedding clone channels](diagrams/clone-evidence-channels.svg)

Diagram source:
[`clone-evidence-channels.puml`](diagrams/clone-evidence-channels.puml).

Roy, Cordy, and Koschke survey the Type-1 through Type-4 taxonomy and its
editing scenarios
([DOI 10.1016/j.scico.2009.02.007](https://doi.org/10.1016/j.scico.2009.02.007)).
libcpg implements the following evidence hierarchy:

| Class | libcpg evidence |
|---|---|
| Type-1 | Identical retained ordered syntax after comments and source locations are excluded. |
| Type-2 | Identical ordered syntax after identifiers and literals are abstracted. |
| Type-3 | Kind-and-name multiset Jaccard similarity at or above `min_similarity`. |
| Type-4 | Equivalent bounded PDG structure after a WL-label cosine prefilter and VF2 verification. |

Pair search, PDG size, WL rounds, and VF2 invocations have libcpg caps. A cap
breach returns an error instead of silently omitting pairs. Pairwise relations
of the same strongest clone type are grouped into deterministic connected
classes; a class's similarity is the minimum connecting-relation similarity.

### Embedding candidate mathematics

The independent embedding channel follows Charikar's random-hyperplane
similarity hashing
([DOI 10.1145/509907.509965](https://doi.org/10.1145/509907.509965)). For a
seeded Gaussian hyperplane normal $`r_i`$, bit $`i`$ is:

```math
h_i(x)=
\begin{cases}
1,& r_i\cdot x\ge 0,\\
0,& r_i\cdot x<0.
\end{cases}
```

pgmcp forms a 64-bit signature, partitions it into four deterministic 16-bit
bands, and admits a pair when the chunks share any band. It then computes the
exact cosine for every admitted pair:

```math
\operatorname{cos}(x,y)=
\frac{x\cdot y}{\lVert x\rVert_2\lVert y\rVert_2}.
```

Zero-norm vectors receive exact cosine 0. The SimHash estimate derived from
Hamming distance $`H`$ is:

```math
\widehat{\operatorname{cos}}(x,y)=
\cos\!\left(\frac{\pi H}{64}\right).
```

The seed is fixed at 42, public ordering is exact-cosine descending with stable
source tie-breakers, and `min_similarity` is checked against exact cosine—not
the SimHash estimate. The embedding path admits at most 5,000 chunks and
100,000 distinct candidate pairs; either excess is an explicit error.

`exact_clone_classes` and `embedding_pairs` must be interpreted independently.
An embedding pair suggests semantic inspection. Only `exact_clone_classes`
carries libcpg's Type-1 through Type-4 evidence.

## Advisory taint semantics

The IFDS framework of Reps, Horwitz, and Sagiv provides the theoretical basis
for finite distributive interprocedural data-flow analysis
([DOI 10.1145/199448.199462](https://doi.org/10.1145/199448.199462)). IDE
extends this setting with value environments
([DOI 10.1016/0304-3975(96)00072-2](https://doi.org/10.1016/0304-3975(96)00072-2)).

libcpg's taint facts are finite:

```math
D=\{\operatorname{Param}(i)\}\cup
\{\operatorname{Ambient}(s)\},
```

where $`i`$ is a formal-parameter position and $`s`$ is an open catalog source
class. A function summary monotonically accumulates parameter-to-sink,
parameter-to-return, ambient-source-to-return, and concrete ambient-flow
evidence. Recursive call SCCs are iterated to a bounded fixpoint. Transfer uses
typed AST value composition, DFG edges, resolved call summaries, and catalogued
external models.

The witness confidence is the minimum classification or resolution evidence
along the retained path. It is an evidence-strength filter, not a probability
that a vulnerability is exploitable.

### File and project scope

| Scope | Graph submitted to libcpg | Meaning |
|---|---|---|
| `file` | One independently resolved live CPG per supported file | Can cross resolved function summaries inside one file; cannot report cross-file flow. |
| `project` | One merged, import-aware program CPG | Can cross resolved summaries and file boundaries; exposes import and call-resolution counts. |

Both scopes use the same libcpg catalog and solver. There is no regex or
co-occurrence fallback. Unsupported files are counted rather than silently
scanned with weaker semantics.

### Literate algorithm: produce evidence-preserving taint output

**Purpose.** Preserve the distinction between positive candidate evidence,
modeled completeness, project coverage, and response truncation.

```text
ANALYZE-TAINT(live project, scope, minimum confidence, limit):
    validate that confidence is finite and lies in the closed interval [0, 1]
    if scope is file:
        resolve calls and run one bounded libcpg analysis for each supported file
    else if scope is project:
        merge files, build imports, resolve calls, and run one bounded analysis
    else:
        reject the request

    keep flows whose end-to-end evidence meets the confidence threshold
    sort by stable source, sink, class, witness, and confidence keys
    modeled_scope_complete := every solver run has no cap and no issue
    complete := modeled_scope_complete and no indexed language was unsupported
    truncate only the serialized finding projection, never the solver
    return findings plus solver, resolution, coverage, and truncation evidence
```

Each finding includes source and sink classes, optional Common Weakness
Enumeration (CWE) identifier, source/sink/function anchors, sink parameter,
typed witness, confidence, cap flag, and interprocedural/cross-file flags.

## Injection projection

`injection_candidates` is not another detector. It always runs project-scope
libcpg taint and filters the resulting sink class:

| `kind` | Retained sink classes |
|---|---|
| `sql` | `sql` |
| `shell` | `command` |
| `all` | `command`, `sql`, `eval` |

The tool returns the same witness, completeness, cap, unsupported-language,
and resolution evidence as `taint_analysis`. Effect-index rows are enrichment
only; a database error in that enrichment is propagated instead of returning
a deceptively complete-looking result.

## Completeness and limits

![Taint completeness decision](diagrams/taint-completeness-decision.svg)

Diagram source:
[`taint-completeness-decision.puml`](diagrams/taint-completeness-decision.puml).

The three coverage indicators answer different questions:

| Field | True exactly when | Interpretation |
|---|---|---|
| `modeled_scope_complete` | Every solver run has no cap and no structural/lattice issue. | The represented CPG subset was solved completely under the model. |
| `complete` | `modeled_scope_complete` is true and `unsupported_by_language` is empty. | Every indexed file was represented by a supported frontend and solved completely. |
| `truncated` | More qualifying findings existed than the response `limit`. | Analysis completed first; only serialized findings were omitted. |

Source byte size does not clear any completeness indicator. A storage-limited
source that cannot be recovered or parsed is an explicit analysis failure; it
is never silently removed from the modeled scope.

The durable semantic pipeline applies the same rule to its language-neutral
parser/resolver snapshots: it refreshes symbol facts first and requires the
per-file extraction identity to match the indexed source identity before a
snapshot can replace the active generation.

The default IFDS caps are 64 fixpoint rounds per cyclic SCC, 4,096 distinct
facts per node, 1,000,000 worklist steps, call/name traversal depth 128, and
100,000 represented functions. A solver cap produces an ordered `cap_events`
entry. Malformed SCCs, stale call graphs, invalid seeds, or lattice-law failures
produce ordered `issues` entries. Either makes modeled scope incomplete.

Use this decision rule:

- a returned finding is advisory positive evidence even when the wider run is
  incomplete; its own `capped` flag says whether the witness is partial;
- an empty result supports a negative claim only when `complete` is true;
- exhaustive enumeration additionally requires `truncated` to be false;
- clone and LCOM absence is only about supported languages listed by the
  response; their admission-cap breaches fail the request rather than return a
  partial supported set.

## Tool syntax and examples

The CLI accepts MCP parameters as `KEY=VALUE` arguments. The following commands
are syntactically valid:

```bash
pgmcp tool lcom4 project=pgmcp limit=30
pgmcp tool lsh_clone_detection project=pgmcp min_similarity=0.85 limit=50
pgmcp tool taint_analysis project=pgmcp scope=project min_confidence=0.5 limit=30
pgmcp tool injection_candidates project=pgmcp kind=sql min_confidence=0.5 limit=50
```

Limits are clamped to the public response maximum: 500 for each tool. Similarity
and confidence thresholds must be finite and lie in the closed interval
$`[0,1]`$. `taint_analysis.scope` accepts only `file` or `project`;
`injection_candidates.kind` accepts only `sql`, `shell`, or `all`.

A reduced but valid LCOM response has this shape:

```json
{
  "project": "example",
  "analysis": "hitz_montazeri_lcom4",
  "evidence": "libcpg_typed_method_field_graph",
  "matching_containers": 1,
  "containers_truncated": false,
  "unsupported_by_language": {},
  "containers": [
    {
      "file": "src/model.rs",
      "container": "Split",
      "methods": 2,
      "fields": 2,
      "field_accesses": 2,
      "internal_method_calls": 0,
      "lcom": {"lcom1": 1, "lcom2": 1, "lcom3": 2, "lcom4": 2, "lcom5": 1.0}
    }
  ]
}
```

A reduced but valid empty taint response must still carry evidence:

```json
{
  "project": "example",
  "scope": "project",
  "total_findings": 0,
  "returned_findings": 0,
  "omitted_findings": 0,
  "truncated": false,
  "complete": true,
  "modeled_scope_complete": true,
  "unsupported_by_language": {},
  "solver_runs": [
    {
      "file": null,
      "complete": true,
      "capped": false,
      "processed_functions": 12,
      "worklist_steps": 48,
      "cap_events": [],
      "issues": []
    }
  ],
  "dataflow_findings": [],
  "interprocedural_findings": [],
  "cross_file_findings": []
}
```

## Determinism, stack safety, and failure behavior

Public sequences are sorted at their boundaries. File admission is ordered by
path and database identifier; clone members and classes, LCOM rows, taint
witnesses, cap events, issues, and resolution evidence all use stable keys or
ordered collections. SimHash hyperplanes use a fixed generator and seed.

The adapter itself uses loops, vectors, ordered maps/sets, binary search, and
libcpg's heap-backed graph worklists. It does not add input-shaped native
recursion or another source parser. The broader stack-safety design and audit
method is documented in
[Stack-safe flattening of recursive Rust programs](../design/stack-safe-pushdown-flattening.md).

The analysis-expansion campaign has completed the recursive lifecycle repairs
for general property values, expression-fact ownership, tree-sitter
construction, CFG/DFG extraction, effect and induction evaluators, and VF2
search. Validated flat arenas and typed continuation machines now keep native
stack use independent of represented value, syntax, graph, and search depth.
This is an implementation property, not permission to omit resource controls:
the documented heap/work/result caps still qualify large or hostile inputs. A
semantic depth limit, larger thread stack, recursive compatibility wrapper, or
leaked allocation remains forbidden.

The libcpg documentation's analysis-expansion matrix is the upstream
requirement-to-API-to-document audit. This pgmcp guide is the downstream
integration boundary: it documents only live tool surfaces and must be updated
whenever an adapter changes admission, identity mapping, completeness,
presentation limits, or security interpretation.

Failures follow these rules:

- invalid public parameters are rejected;
- live file/node/edge and embedding candidate caps are explicit errors;
- IFDS caps and structural issues remain in the response and clear completeness;
- missing source anchoring is an error, not a fabricated location;
- effect-enrichment database failures propagate;
- unsupported languages are counted and clear global taint completeness;
- no tool silently falls back to regex, co-occurrence, or cached SQL metrics.

## Security interpretation

These tools are defensive static-analysis aids. They do not prove exploitability,
absence of vulnerabilities, semantic equivalence, or that a class must be split.

For taint and injection review:

1. confirm `complete`, `modeled_scope_complete`, and `truncated`;
2. inspect `unsupported_by_language` and every solver run;
3. inspect ambiguous, unresolved, and external call counts;
4. follow the concrete witness and verify source, sanitizer, and sink models;
5. prefer parameterized SQL and argument-vector process APIs when remediating;
6. add a catalog regression for any project-specific framework model.

Conservative external passthrough can increase false positives. Missing catalog
coverage, ambiguous resolution, unsupported syntax, or caps can create false
negatives; that is why negative claims require complete evidence. Confidence
thresholds trade recall for evidence strength and must not be described as a
soundness control.

## Verification strategy

The implementation is protected by example, property, and public-boundary tests:

- hand-computed disjoint/shared-field LCOM examples;
- a 64-case generated LCOM connectivity oracle and repeatability check;
- deterministic cross-file Type-2 clone evidence and explicit pair-cap failure;
- 128 generated cosine/ranking cases plus deterministic seeded hyperplanes;
- direct source-to-sink, sanitizer kill, resolved helper summary, constant-return
  non-flow, capped-empty, and import-resolved cross-file taint cases;
- real tree-sitter Rust integration preserving scoped callee paths;
- confidence boundary and non-finite rejection tests;
- public injection sink-filter and response contract tests;
- strict clippy with warnings denied, format, diff hygiene, rustdoc, link, and
  reproducible-diagram checks at the stable documentation milestone.

The campaign-level `scripts/verify.sh` remains a single final gate after every
tracked descendant is complete. Focused tests are run at each stable milestone;
the final full run is not used as a substitute for local semantic oracles.

## References

1. Fabian Yamaguchi, Nico Golde, Daniel Arp, and Konrad Rieck, “Modeling and
   Discovering Vulnerabilities with Code Property Graphs,” IEEE Symposium on
   Security and Privacy, 2014.
   [DOI 10.1109/SP.2014.44](https://doi.org/10.1109/SP.2014.44).
2. Thomas Reps, Susan Horwitz, and Mooly Sagiv, “Precise Interprocedural
   Dataflow Analysis via Graph Reachability,” POPL, 1995.
   [DOI 10.1145/199448.199462](https://doi.org/10.1145/199448.199462).
3. Mooly Sagiv, Thomas Reps, and Susan Horwitz, “Precise Interprocedural
   Dataflow Analysis with Applications to Constant Propagation,” Theoretical
   Computer Science, 1996.
   [DOI 10.1016/0304-3975(96)00072-2](https://doi.org/10.1016/0304-3975(96)00072-2).
4. Martin Hitz and Behzad Montazeri, “Measuring Coupling and Cohesion in
   Object-Oriented Systems,” ISAAC, 1995.
   [Primary paper](https://www.isys.uni-klu.ac.at/PDF/1995-0043-MHBM.pdf).
5. Chanchal K. Roy, James R. Cordy, and Rainer Koschke, “Comparison and
   Evaluation of Code Clone Detection Techniques and Tools: A Qualitative
   Approach,” Science of Computer Programming, 2009.
   [DOI 10.1016/j.scico.2009.02.007](https://doi.org/10.1016/j.scico.2009.02.007).
6. Moses S. Charikar, “Similarity Estimation Techniques from Rounding
   Algorithms,” STOC, 2002.
   [DOI 10.1145/509907.509965](https://doi.org/10.1145/509907.509965).
