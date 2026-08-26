# libcpg analysis-expansion integration ledger

**Campaign:** `libcpg-ax-epic` (pgmcp work item 5194)

**Recorded:** 2026-08-25

**libcpg revision:** `0a54d1e9307633b3a440b4154d088c4d08703d1b`

**pgmcp feature branch:** `feature/libcpg-ax-epic`

## 1. Purpose and terminal state

This ledger records pgmcp's integration of the libcpg analysis expansion. It
binds the implementation to an immutable libcpg revision, explains the
stack-safety and cache contracts that pgmcp consumes, and preserves the exact
commands and evidence used for terminal review. It complements libcpg's
[authoritative 91-leaf evidence ledger](https://github.com/vinary-tree/libcpg/blob/0a54d1e9307633b3a440b4154d088c4d08703d1b/docs/engineering/analysis-expansion-evidence-ledger.md).

The implementation and agent-run verification are complete. Trusted tracker
verification remains a separate human or CI trust-boundary action; a claimed
task is not represented as independently verified in this ledger.

## 2. Terms

- **CPG:** code property graph: a graph representation combining syntax,
  control-flow, data-flow, and semantic relationships.
- **SCC:** strongly connected component: a maximal set of vertices mutually
  reachable by directed paths.
- **PDA:** pushdown automaton. In this campaign, recursive control state is
  represented explicitly in heap-backed frames or worklists so host call-stack
  depth does not grow with input depth.
- **IFDS:** interprocedural finite distributive subset analysis, a tabulation
  framework for precise interprocedural data-flow problems.
- **Analysis cache:** pgmcp's versioned serialized envelope for normalized graph
  metadata and lazily materialized properties.
- **Terminal evidence:** reproducible build, test, lint, smoke, formal, and
  policy-gate results collected after the implementation stabilized.

## 3. Integration architecture

pgmcp owns ingestion, persistence, task orchestration, and user-facing results.
libcpg owns the graph-analysis algorithms. The integration boundary converts
pgmcp graph values to checked libcpg projections, invokes an analysis, and
converts the result back without exposing libcpg's internal storage.

![Graph ownership and dependency boundary](../quality/diagrams/libcpg-graph-ownership.svg)

The boundary obeys four rules:

1. pgmcp validates every projection and propagates conversion failures as
   typed errors; it does not silently substitute an approximate result.
2. libcpg algorithms operate on explicit heap-backed state for unbounded graph
   traversals and mutually recursive analysis phases.
3. Persisted cache data contains stable identities and normalized metadata, not
   process-local indices or borrowed graph storage.
4. The production dependency is pinned to the exact reviewed git commit, so a
   branch update cannot silently change pgmcp's analysis semantics.

## 4. Stack-safety contract

Input-controlled graph depth must not consume proportional native call-stack
space. Depth-first algorithms therefore encode continuation state as explicit
frames, arenas, or worklists. Mutually recursive functions are first grouped by
SCC analysis of the call graph, then flattened into one dispatcher whose state
variants represent the former functions and continuation points.

For a graph whose vertex set is $`V`$ and edge set is $`E`$, the SCC target is
$`O(|V| + |E|)`$ time. Explicit frames move traversal depth from the native
call stack to auditable heap state; they do not change that asymptotic time
bound.

The reusable derivation, invariants, and review method are documented in
[Stack-safe pushdown flattening](../design/stack-safe-pushdown-flattening.md).
The campaign-wide disposition of every reachable recursive site is documented
in the
[T5.3 stack-safety disposition ledger](../design/stack-safe-pushdown-disposition-ledger.md).

![Stack-safety verification ladder](../design/diagrams/pda-verification-ladder.svg)

The required evidence ladder is:

1. Small example tests establish expected behavior.
2. Property tests compare the iterative/PDA implementation with bounded,
   structurally independent reference oracles.
3. Adversarial depth-100,000 tests establish completion on deep inputs.
4. Small-stack-thread tests provide a positive stack-safety control.
5. Release and integration suites establish behavior through pgmcp's real
   adapter boundary.

Bounded recursive oracles are intentionally retained only in tests. Their
bounds prevent the test oracle itself from becoming a stack-overflow hazard.

## 5. Checked SCC usage

`find_cycles` returns a `Result`: the outer value is error handling, not an SCC
collection. Consumers must unwrap or propagate it before iterating.

```rust
let components = pgmcp::graph::algorithms::find_cycles(&graph)
    .expect("the graph has a valid libcpg projection");

for component in components {
    // Each value here is one strongly connected component.
    println!("{component:?}");
}
```

This distinction is covered by the composite-graph integration fixture. That
fixture also retains the Tarjan reference oracle, a depth-100,000 graph, and a
small-stack-thread control. The algorithmic foundation is Tarjan's linear-time
SCC method [Tarjan 1972](https://doi.org/10.1137/0201010).

## 6. Cache wire version 3

Wire version 3 is a deliberate schema boundary. It records normalized metadata
and optional/lazy node properties while rejecting older envelopes rather than
guessing at a migration.

Literate pseudocode for reads is:

```text
read_cache(bytes):
    envelope = decode_with_size_limit(bytes)
    require envelope.magic == PGMCP_ANALYSIS_CACHE
    require envelope.wire_version == 3
    require envelope.libcpg_revision == expected_revision
    require envelope.input_fingerprint == fingerprint(current_input)
    graph = rebuild_checked_graph(envelope.normalized_nodes,
                                  envelope.normalized_edges)
    attach properties only where envelope properties are present
    return graph and analysis payload
```

Writes normalize unstable ordering before encoding, reject non-finite floating
point metadata, and commit the completed envelope atomically. Reads remain
bounded by the configured binary-decoding limit. Version 2 entries are cache
misses and are recomputed; there is no ambiguous in-place reinterpretation.

## 7. Stable implementation commits

The integration was committed at reviewable stable points:

- `f84cf3b`: initial libcpg adapter boundary;
- `4030368`: live analysis integration;
- `52d0f83`: analysis cache integration;
- `676a37f`: documentation reconciliation;
- `60375eb7f09cd6d6fe65f6949f54c1e34211c922`: exact libcpg SHA pin,
  wire version 3, normalized metadata, lazy properties, and cache tests;
- `c544874b5a517d870e65b21d997b73c45f6010df`: removal of obsolete fallback
  APIs;
- `1eade2508406e6efcd42e6ab436b5df1d77b63c6`: deterministic slice-reason
  selection;
- `43f3d855c9a01c291ae540a5aded96df7216cd3a`: checked SCC projection and
  optional-property integration fixtures.

The final documentation and tracker-reconciliation commits are intentionally
recorded by the task tracker rather than self-referenced from their own content.

## 8. Terminal Rust and integration evidence

All commands ran with one Cargo/test worker and bounded process resources:
`MemoryMax=12G`, `MemorySwapMax=0`, `TasksMax=256`,
`CARGO_BUILD_JOBS=1`, `CARGO_INCREMENTAL=0`, `RUST_TEST_THREADS=1`, and one
thread for Rayon, OpenMP, OpenBLAS, BLIS, and MKL. Rust linking used
`mold -run`. This prevents verification from exhausting the workstation while
preserving the production code paths.

| Gate | Result | Evidence SHA-256 |
|---|---:|---|
| Exact dependency metadata | pinned libcpg revision resolved | `14af19495136f30e6a1b0eeaf2b18463869b98d783b30d63d9af571de2ae2186` |
| `cargo build --all-targets` | pass | retained in terminal transcript |
| `cargo clippy --all-targets -- -D warnings` | pass | retained in terminal transcript |
| Release build | pass | retained in terminal transcript |
| pgmcp binary tests | 2,640 passed | retained in Gate 8 transcript |
| pgmcp-testing library | 61 passed | `780bbdd6f8d293d2becf743b02b628ca455465a232b52a15e0e2f6b894b811b9` |
| pgmcp-testing integration | 1,251 passed, 2 ignored | `780bbdd6f8d293d2becf743b02b628ca455465a232b52a15e0e2f6b894b811b9` |
| Ignored GPU fallbacks | 2 passed | `ace6fa0bdb35e65d768d6fcd2fbe0e97e7ac9a630b4aacc72d3ee88bc4cc656f` |
| GPU smoke scenarios | 8 passed | `32e979feaf7470fe5a68c3ba81c23c4c2046f555097a3f48f03c75d575f8023c` |
| Release test targets | pass | `8a5ed3657bee5067766d1aa054451fef69400d28413d4de79ebc078a113d8230` |
| pgmcp bug gate | pass, no open bugs on changed files | `6e8a2e7fc390847a14c5b47763abdf74f2232c4e653ce15fba976e290539b6bd` |

The release suite also passed the FCM fixture, six Brandes fixtures, four
k-selector fixtures, three libcpg-delegation fixtures, the bounded-memory
1.2-million-node online fixture, and three topic-hierarchy fixtures. Brandes
centrality follows the standard dependency-accumulation formulation
[Brandes 2001](https://doi.org/10.1080/0022250X.2001.9990249).

The repository verification script was invoked exactly once, as required by
the task. Gate 1 passed; Gate 2 stopped during external sibling-dependency
resolution before compilation. Its log has SHA-256
`95fe6b6d99eb0a136e504ae878e9483d18d87574a74719b0ac6271bd6bf067ae`.
The script was not invoked a second time. Instead, its remaining gates were run
directly against the immutable validation closure listed below. This preserves
the one-invocation constraint without misrepresenting the initial result.

## 9. Formal evidence

All seven Rocq source files compiled with `coqc`. The compiler is silent on
success; the empty combined log therefore has SHA-256
`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`.

All 105 TLA+ specifications completed TLC model checking with `No error`. The
combined log has SHA-256
`16b94afe25b9ba384f10d1c863be6ee41849adccdf02fbf339f9024b560ea85b`.
TLC ran one specification at a time with a 1.5 GiB cgroup limit, a 512 MiB JVM
heap, one worker, the serial collector, headless mode, and disk-backed temporary
state. Per-specification scratch state was removed after each result.

## 10. Immutable validation closure

The direct gates used this exact source closure:

| Repository | Commit |
|---|---|
| libcpg | `0a54d1e9307633b3a440b4154d088c4d08703d1b` |
| libgrammstein | `48b4992f49996d2dd14188aa37ad71be921c290a` |
| duallity | `09555556d8069fd02cf5c1471d55bf5fc9450d0c` |
| PathMap | `f62b6f62580cd6bb6db9ce5385bb886fd7183397` |
| adaptive-msm | `a5cf3c9dce14398541db9b323fb9b87dc0ae6571` |
| context-tape | `03350e3239baade09831f053c1992cf0f3bae003` |
| llammer-pipeline | `df8bef5c778721aa17e51bec70e6b3795d94fe94` |
| llattice | `cd3ef5d73377f66fc9c1ed288fd2dd04e2827f71` |
| lling-llang | `4a78e6c34b47c057e07982e6568b43f466d497ab` |
| liblevenshtein-rust | `6f2a07cec1721f3ee92ffae0fa05311bf6603890` |
| libdictenstein | `0abeae499341914d12391a39e86196c3c7ccce0a` |
| rholang-rs | `5c4c9d213416efa4dca589bf5a21ae46ea4354fb` |

These sibling checkouts were validation inputs only. The committed pgmcp
manifest retains its normal sibling paths and the production libcpg dependency
uses the exact remote git revision above.

## 11. Scientific and engineering rationale

Explicit-state tabulation preserves the semantic decomposition of the original
recursive algorithms while making resource use observable and testable. The
IFDS family provides the relevant precedent for worklist-driven,
interprocedural tabulation [Reps, Horwitz, and Sagiv
1995](https://doi.org/10.1145/199448.199462). The documentation places
invariants next to transformations and evidence so the implementation and its
argument can be reviewed together, following the spirit of literate programming
[Knuth 1984](https://doi.org/10.1093/comjnl/27.2.97).

Property tests do not merely duplicate production code. They compare against
bounded reference formulations, exercise generated graph families, and retain
shrunk counterexamples when an invariant fails. Example tests preserve known
boundary cases and regression inputs. Deep/small-stack controls establish the
non-functional stack-safety property that ordinary output comparisons cannot.

## 12. Security, limitations, and maintenance

- Deserialization is size-bounded, version-checked, revision-checked, and
  fingerprint-checked before cached analysis is trusted.
- Checked graph projection rejects malformed references instead of inventing
  vertices or discarding edges.
- Non-finite floating-point metadata is rejected because it breaks canonical
  ordering and reproducible fingerprints.
- Exact git pinning favors reproducibility over automatic upstream updates. An
  upgrade requires a deliberate revision change and repetition of this evidence
  ladder.
- Small-stack tests demonstrate asymptotic call-stack independence; they do not
  impose a constant bound on heap use. Each algorithm separately documents and
  tests its heap-space behavior.
- E-graphs, Datalog extraction, metric automata, and categorical composition are
  follow-up optimization/design work. They are not hidden behind this
  integration and do not weaken its current correctness contract.

Generated build products, formal compiler products, validation copies, and
terminal logs are disposable evidence transports, not repository inputs. The
stable record is this ledger, the immutable commits, and the task tracker.
