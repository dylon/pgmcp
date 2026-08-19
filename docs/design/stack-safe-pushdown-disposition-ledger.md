# T5.3 stack-safety disposition ledger

> **Status:** campaign evidence ledger at libcpg
> `6d55d4a05b1583ac75ba6c5af84c902d06b060a7` and pgmcp
> `52d0f83`
> **Scope:** every input-shaped recursive function strongly connected
> component (SCC) and recursive owned type introduced, modified, or depended
> upon by the libcpg analysis-expansion campaign
> **Companion:** [Stack-safe flattening of recursive Rust programs](stack-safe-pushdown-flattening.md)

This ledger closes the classification obligation in T5.3. It does not infer
stack safety from a configured depth limit. Production rows are either
**flattened** into heap-backed control or already use an iterative positive
control. Native recursion remains only in compile-time test support whose
inputs are structurally bounded; those rows are **fixed-bound with proof**.
The two read-only MeTTa repositories are evidence sources, not campaign-owned
code, and are classified separately.

## 1. Reading the ledger

A **logical depth driver** is the input relation that could repeat one cycle:
an abstract-syntax-tree (AST) child, a data-flow definition, an expression
operand, a graph candidate, or an owned list child. **Observable order** means
the order in which nodes, bytes, edges, errors, bindings, or results become
visible. An **active-path set** contains only nodes on the current logical
descent; unlike a global visited set, it permits a shared directed-acyclic-graph
(DAG) node to be evaluated from each disjoint path.

Every disposition row records:

1. repository revision, source path, and recursive SCC or ownership cycle;
2. logical depth driver, observable order, active-path, and cache semantics;
3. error, cancellation, and cap behavior plus the former native-stack risk;
4. selected iterative machine, final disposition, and commit; and
5. shallow oracle, property laws, and deep or wide small-stack evidence.

![Every recursive site flows through ownership and production classification to a proved flattened, fixed-bound, or external disposition.](diagrams/pda-disposition-ledger.svg)

The corresponding PlantUML source is
[`pda-disposition-ledger.puml`](diagrams/src/pda-disposition-ledger.puml).

## 2. Stable reference inventory and pattern mapping

The reference checkouts were inspected with `git ls-tree` and `git show` at
stable commits. Their live working trees were not modified.

| Reference pattern | `f1r3node-rust-mettail` at `dcc4600d4560a32671302841c79e2a1637091f83` | `mettail-rust` at `1d2d8ce8c902399cbeb567294f0b9acc93d4c07c` | Campaign mapping |
|---|---|---|---|
| One typed driver per recursive SCC | `models/src/rust/rholang/drive.rs`; evaluator work/value types in `rho-pure-eval/src/eval.rs` and `rholang/src/rust/interpreter/reduce.rs` | generated cross-category evaluator machines; `languages/tests/evaluator_cross_category_stack_safety.rs` proves that native-category cycles become typed visits | effect dependency/constant machines, interval evaluation, induction affine/integer machines, and the complete CFG handler SCC |
| Generated lifecycle traversal | generated schema programs in `models/codegen/schema.rs`; canonical borrowed/owned term traversal in `par_children.rs` | `macros/src/gen/term_ops/` plus the many `*_lifecycle.rs` modules generate clone, comparison, hash, debug, substitution, normalization, and destruction machines | flat `PropertyValue` and `ExprKey` arenas make clone/equality/order/hash/debug/Serde/drop nonrecursive by representation |
| Ordered preorder and postorder visitors | `substitute_drive.rs`, `normalize_drive.rs`, and `pretty_printer.rs` retain source order with reverse pushes and typed punctuation/output tasks | AST/language lifecycle machines and `runtime/src/formula_pda.rs` use explicit visit/build phases and memoized postorder combination | tree-sitter construction, DFG reaching order, induction candidate-use summaries, and CFG edge-emission continuations |
| Parser, matcher, and retry state | `spatial_matcher_pda.rs` owns retry snapshots, collection cursors, and binding restoration | `macros/src/gen/runtime/wpda_codegen/` generates parser states, recovery, semantic actions, binders, forks, and lifecycle support | VF2 owns candidate cursors and exact mapping rollback; malformed AST graph traversals own active-path enter/exit state |
| Schema-driven codecs | `bincode_encoder.rs` and `bincode_decoder.rs` interleave scalar I/O with resumable schema operations, counted repeats, typed value stacks, and `dismantle_all` failure teardown | generated traversal/runtime schemas demonstrate the same suspension discipline beyond one wire format | canonical CPV1 and CEK1 node/edge tapes validate topology and limits before exposure; pgmcp cache v2 persists CPV1 directly |
| Error, cap, cancellation, and teardown policy | first-error order, allocation checks, counted hostile lengths, explicit partial-value dismantling, early exit, and pooled-stack re-entry contracts | generated lifecycle/drop machines and parser recovery keep pending state heap-backed and prove exactly-once teardown | typed property/expression limit errors; conservative effect/interval exhaustion; exact VF2/IFDS caps; no hidden recursive fallback. The covered libcpg APIs have no cancellation surface, so rows state that explicitly. |
| Formal and resource evidence | `formal/rocq/stack_safe_pda/theories/StackSafePDA.v` and `rholang/tests/stack_depth_gate.rs` | `WorklistFoldEquivalence.v`, `LifecyclePdaEquivalence.v`, and cross-category depth-20,000 evaluator gates | bounded recursive differential oracles, algebraic/permutation laws, and public depth-100,000 tests on 256 KiB native stacks |

This mapping is intentionally broader than bincode. Codecs are one instance of
the same continuation transformation used by evaluators, normalizers,
visitors, renderers, matchers, graph traversals, and owned destruction.

## 3. Production and ownership dispositions

All rows refer to the `libcpg-ax-epic` feature branch unless the repository
column says pgmcp. “No cancellation surface” means the synchronous public API
does not accept a cancellation token; it is not a claim that cancellation was
silently ignored.

| ID | Repository, path, and recursive unit | Depth, order, active path, and cache semantics | Error, cancellation, cap, and former risk | Machine, disposition, and final commit | Oracle, laws, and small-stack evidence |
|---|---|---|---|---|---|
| P1 | libcpg `src/builder/tree_sitter.rs`; former `build_ast → convert_node → build_ast` concrete-syntax-tree SCC | parser child depth; exact source preorder; skipped nodes forward the nearest included parent; no memo | parser/build errors preserve their original order; checked node-id conversion; no cancellation or semantic depth cap; valid deep source formerly consumed one Rust frame per child | fallible preorder `AstWork` stack with reversed child pushes; **flattened** at `f984f55` | frozen recursive shape oracle; source/tree API equality and comment-mode determinism; depth 100,000, width 50,000, and public depth 100,000 on 256 KiB after `6d55d4a` extended the integrated gate |
| P2 | libcpg `src/graph/property_value.rs`; former `PropertyValue::List(Vec<PropertyValue>)` ownership plus derived clone/equality/debug/Serde/drop | ordered list children and exact floating bits; no graph cycles are admitted; borrowed logical views reconstruct list order | typed node/edge/string/encoded/work limits; canonical validation before exposure; no cancellation; failure values and destruction remain flat; every lifecycle formerly inherited owned depth | canonical postorder node tape plus ordered edge tape, explicit builders/views, CPV1, and iterative logical operations; **flattened** at `1132111` | bounded recursive `OracleValue`; 256-case exact debug/equality/round-trip/limit laws; malformed tags/topology/trailing bytes; depth 100,000 lifecycle and persistence on 256 KiB |
| P3 | libcpg `src/analysis/dataflow/{expr_key,facts,expressions}.rs`; former `ExprOperand::Expression(Box<ExprKey>)` ownership and recursive construction/consumers | ordered operands; exact structural-class interning; active CPG paths cut cycles to conservative opaque identities; shared subexpressions use stable arena identifiers and memoized metrics | typed node/operand/string/encoded/work limits fail the whole derivation; canonical CEK1 rejects malformed topology and bytes; no cancellation; clone/hash/order/debug/Serde/drop formerly followed expression depth | shared postorder node/operand arena with typed construction/comparison/hash/debug/codec machines; **flattened** at `bd4bd34` | generated construction and logical-view laws, exact float/byte and cap cases, permutation/determinism checks; public lifecycle and analysis depth 100,000 on 256 KiB |
| P4 | libcpg `src/analysis/effects.rs::parameter_dependencies`; former AST/reaching-definition/call-argument self recursion | AST children, reaching definitions, and selected call arguments in deterministic order; active path is restored per logical return; terminal summaries are read from the SCC cache | original logical-depth and work caps conservatively return an all-parameter mask and mark incompleteness; fallible machine growth fails closed; no cancellation; native depth formerly followed def-use chains | `DependencyFrame::{Enter,Visit,Combine,Exit}` plus value stack and active set; **flattened** at `3bf6d56` | exact recursive budget/result oracle over at most 31 generated steps; cap monotonicity, cache, cycle, permutation, transitive-call, and missing-node laws; depth 100,000 and width 10,000 on 256 KiB |
| P5 | libcpg `src/analysis/effects.rs::evaluate_constant`; former identifier/definition/unary/binary/assignment/return self recursion | left operand before right; sorted/deduplicated definitions; active cycles become `Overdefined`; completed terminal values use the existing summary cache | original logical-depth/work caps and allocation failure conservatively produce `Overdefined`; no cancellation; native depth formerly followed expression and definition chains | typed `ConstantFrame` continuation/value machine; **flattened** at `3bf6d56` | same 256-case shallow recursive campaign plus lattice, cap, cache, permutation, malformed/cycle, and exact error-state examples; depth 100,000 on 256 KiB |
| P6 | libcpg `src/analysis/dataflow/intervals.rs::eval_expr`; former unary/binary expression self recursion | left-before-right interval shifts; identifier state lookup; active cycles and unsupported forms yield top; no memo | required stack/value reservation failure yields conservative top; semantic widening/narrowing caps are unchanged; no cancellation; native depth formerly followed expression operands | `IntervalExprFrame::{Enter,Unary,BinaryLeft,BinaryRight,Exit}` and value stack; **flattened** at `1083eb3` | 96-case former-equation differential (at most 31 operators), interval algebra and permutation laws, overflow/operator/cycle examples; public depth 100,000 on 256 KiB |
| P7 | libcpg `src/pattern/vf2.rs`; former recursive depth-first `vf2_search` | canonical ascending `NodeId` pattern/root/candidate order; each search frame owns its candidate cursor and mapping lifetime, while `Vf2Frame` records the exact terminal-set delta; failed candidates restore state before the next candidate | public positive match cap stops at the exact enumeration prefix; fallible frame growth unwinds state and marks capped; no cancellation; native depth formerly equaled mapped pattern depth | typed `Vf2SearchFrame` search stack plus `Vf2Frame` mapping undo records; **flattened** at `e3c0b98` | bounded recursive search over pattern size at most three; exact embedding-sequence equality, cap-prefix and insertion-permutation laws; public 100,000-node path match on 256 KiB |
| P8 | libcpg `src/builder/dfg.rs::visit_reaching`; former block/conditional/loop/nested-function handler SCC | AST/source child order; binding occurs after child evaluation; loops replay the body twice; nested functions cut scope; active-path cycles return without global suppression | existing graph mutation is infallible and has no cancellation or semantic depth cap; malformed cycles terminate; native depth formerly followed AST depth | `ReachingFrame::{Enter,Bind,Exit}` with explicit environment and active set; **flattened** at `6bde0bd` | 256 generated raw graphs (one to eight nodes) against exact recursive pair/environment/path state; field/index and idempotency/permutation cases; public definition-to-use depth 100,000 on 256 KiB |
| P9 | libcpg `src/analysis/induction.rs` candidate-use discovery; former repeated descendant walk per candidate | AST child order is normalized into parent-order-independent postorder summaries; malformed cycles use an exact iterative fallback; cache keys are candidate roots | allocation and invalid topology conservatively omit evidence; no cancellation or semantic depth cap; former repeated walks risked depth and quadratic rescans | `CandidateUseFrame` plus memoized postorder summaries and iterative cycle fallback; **flattened** at `56dbb44` | exact iterative reachability oracle on generated graphs of at most eight nodes; cache/order/permutation laws; parent-before-child 100,000-operator public loop gate on 256 KiB |
| P10 | libcpg `src/analysis/induction.rs::{affine_in_basic,integer_constant}`; former mutually recursive affine/binary and self-recursive signed-integer evaluators | precise depth-three affine language is semantic, not stack protection; left/right order, checked arithmetic, and active-path restoration are observable; invariance/basic maps are read-only caches | arithmetic overflow and unsupported/cyclic forms return no evidence; allocation failure is conservative; no cancellation; native recursion was unnecessary even inside the fixed semantic language and the integer helper had input-shaped depth | heterogeneous `AffineFrame` machine plus the local `SignFrame` continuation stack; **flattened** at `56dbb44` | two 192-case former-equation campaigns, four-level/32-node affine generator and at most 12 unary operators, exact seen-set restoration, overflow/cycle examples; integrated depth 100,000 on 256 KiB |
| P11 | libcpg `src/builder/cfg.rs`; former dispatcher plus block/branch/loop/match/terminator/try/throw/call/sequential handler SCC | exact `connect_unique` emission and exit-set order; lexical loop/try stacks; active-path cut with shared-DAG replay; no memo; entries/exits remain ordered and idempotent | malformed cycles terminate; no cancellation or source-depth cap; allocation follows the surrounding infallible builder contract; every valid nested construct formerly added native frames | complete `CfgFrame` plus `CfgExits` machine with balanced `Enter`/continuation/`Leave`; **flattened** at `6d55d4a` | handler-complete fixture across all eight configs; five 192-case equivalence/malformed/permutation/idempotency/loop-exit campaigns; parser-built depth 100,000 with CFG enabled on 256 KiB |
| P12 | pgmcp `src/cpg/cache.rs`; former duplicate cache-side recursive-property adapter and the live libcpg property boundary | graph/node/edge/property order and exact CPV1 bytes; cache signature includes envelope and property versions; no active-path traversal remains in pgmcp | cache blob, graph, property, and wire limits reject before reconstruction; errors do not retry a recursive legacy form; synchronous cache API has no cancellation token; duplicate ownership risked divergent validators | cache-v2 JSON envelope persists libcpg's validated flat `PropertyValue` directly; obsolete cache arena deleted; **flattened** at `52d0f83` (library root at `1132111`) | cache wire and graph round trips, corrupt prefix/version/reference/topology/limit cases, stale-v1 rebuild behavior; public depth-100,000 cache persistence on 256 KiB in `pgmcp-testing/tests/cpg_cache_wire.rs` |

## 4. Fixed-bound test specifications and recursive oracles

These functions are deliberately recursive because they are independent,
readable specifications. Each is unreachable from a non-test build and every
caller supplies a finite generator or frozen fixture. The bound protects the
test oracle; it is never cited as production stack safety.

| ID | Repository, path, and recursive unit | Structural proof of the fixed bound | Order, path, error, cap, and cache behavior | Disposition and commit |
|---|---|---|---|---|
| T1 | libcpg `src/testutil.rs`; owned `StmtSpec`, mutual `build_stmt ↔ build_control`, and `render_stmt` self recursion | `src/lib.rs` compiles the entire module only under `cfg(test)`; `arb_stmt` uses `prop_recursive(3, 24, 3, ...)`, so generated nesting is at most three | source order; no cycle/cache/error/cancellation surface; proptest size bound is the only caller-controlled depth | **fixed-bound with proof**; campaign base/test support, re-audited at `6d55d4a` |
| T2 | libcpg `src/builder/tree_sitter.rs::recursive_expected_ast` | nested under `cfg(test)` and called only for one frozen shallow Rust source | exact preorder, skipped-parent forwarding, no cap/cache/cancellation; the production machine is P1 | **fixed-bound with proof** at `f984f55` |
| T3 | libcpg `src/graph/property_value.rs::OracleValue` and its derived recursive lifecycles | nested under `cfg(test)`; `prop_recursive(6, 128, 6, ...)` fixes depth six and 128 nodes | exact list order/float bits/debug/round trip; no malformed partial state escapes; production ownership is P2 | **fixed-bound with proof** at `1132111` |
| T4 | libcpg `src/analysis/effects/tests.rs::{recursive_parameter_dependencies,recursive_evaluate_constant}` | parent module declares `#[cfg(test)] mod tests`; every differential caller uses a generated chain of at most 31 steps | exact child/definition/operand order, active-path restore, budget counters, cap flags, and lattice results; production machines are P4/P5 | **fixed-bound with proof** at `3bf6d56` |
| T5 | libcpg `src/analysis/dataflow/intervals.rs::recursive_eval_expr` | nested under `cfg(test)`; differential generator supplies at most 31 unary/binary steps | exact left-before-right order, active-path top, and no cache/cancellation; production machine is P6 | **fixed-bound with proof** at `1083eb3` |
| T6 | libcpg `src/pattern/vf2.rs::{recursive_search,recursive_matches}` | nested under `cfg(test)`; differential patterns contain one to three nodes and cap at eight matches | exact canonical DFS order and rollback; production caps and state are compared to P7 | **fixed-bound with proof** at `e3c0b98` |
| T7 | libcpg `src/builder/dfg.rs::recursive_visit_reaching_oracle` | nested under `cfg(test)`; `arb_cpg_raw` contains one to eight nodes and at most 16 edges; active-path membership cuts generated cycles | exact pair order, environment, loop replay, and path restoration; no error/cancellation/cache; production machine is P8 | **fixed-bound with proof** at `6bde0bd` |
| T8 | libcpg `src/analysis/induction/tests.rs::materialize_affine_expr`, `recursive_integer_constant_oracle`, and mutual `recursive_affine_oracle ↔ recursive_affine_binary_oracle`; owned `AffineExprSpec` | parent module is `cfg(test)`; `AffineExprSpec` is generated with depth four/32 nodes; affine calls receive depth at most four; integer vectors contain at most 12 unary operators | exact child order, checked arithmetic, active seen-set restoration, and no cancellation/cache mutation; production machines are P9/P10 | **fixed-bound with proof** at `56dbb44` |
| T9 | libcpg `src/builder/cfg.rs` former recursive dispatcher/handler equations and owned `CfgSpec` | all methods and types are `cfg(test)`; `CfgSpec` uses `prop_recursive(3, 64, 3, ...)` and at most five roots; malformed added edges remain within the 64-node generator | exact whole edge vector, entry/exit order, active path, loop/try context, config and error behavior; production machine is P11 | **fixed-bound with proof** at `6d55d4a` |
| T10 | libcpg `src/pattern/ged.rs` nested `brute_assignment::visit` and `ExactSearch::visit` | nested under `cfg(test)`; brute assignment size is at most seven and exact edit-distance graphs contain at most six nodes per side | ascending row/column and unmatched-before-matched search order; no active path/cache/cancellation; production `hungarian` and concrete script evaluation are iterative and `MAX_GED_NODES=512` is an algorithmic cubic-work budget, not stack protection | **fixed-bound with proof**; production introduced at `9f6a611`, re-audited at `6d55d4a` |

## 5. Positive controls

The audit must distinguish explicit heap control from native recursion. These
campaign components are positive controls:

| Component | Iterative mechanism | Depth evidence |
|---|---|---|
| `src/analysis/scc.rs` | deterministic iterative Kosaraju passes and explicit condensation construction | 25,000-node deep path and generated SCC/condensation laws |
| `src/analysis/cycles.rs` | explicit `DfsFrame` edge cursor, active-path bitmap, canonical cycle output | bounded public cycle count/length with generated brute oracle; traversal depth is heap-backed independently of the semantic output bounds |
| `src/analysis/dataflow/mod.rs` | configurable FIFO/LIFO/priority worklist and monotone lattice fixed point | generated solver laws and cap monotonicity |
| `src/analysis/cohesion.rs` | explicit low-link traversal and peeling queues | 25,000-vertex path articulation/bridge/2-edge-connected gate |
| `src/analysis/spectral.rs` | sparse matrix-vector iteration | 25,000-vertex path iteration with no graph-depth recursion |

## 6. Parser-backed closure census

The final libcpg census used the freshly reindexed `libcpg-ax-epic` project,
`include_nonproduction=false`, a cross-file confidence threshold of `0.9`, a
cluster limit of 200, and a maximum reported cycle length of 32. Coverage was:

| Measure | Result |
|---|---:|
| indexed files selected | 381 |
| files after the production classifier | 318 |
| files analyzed successfully | 313 |
| failed or oversized files | 0 |
| accepted libcpg call edges | 7,026 |
| raw cyclic call candidates before evidence filtering | 18 |
| production recursive SCCs after disposition | **0** |

The tool reported six direct recursive functions and two mutual clusters.
Every residual is T1, T4, or T8 above. The file-path classifier retained
`effects/tests.rs`, `induction/tests.rs`, and `src/testutil.rs`, so the audit
checked their Rust module gates directly: their parents use `#[cfg(test)]`, and
`src/lib.rs` gates `testutil` the same way. This manual corroboration is
stronger than relabeling the files based on their names.

Same-file `cfg(test)` helpers are normally removed earlier by extraction. T2,
T3, T5, T6, T7, T9, and T10 are therefore included from the explicit
source-policy inventory even though they do not appear in the residual call
report. No production symbol from P1–P12 appears in a recursive cluster.

The pgmcp closure census used a fresh full reindex of
`pgmcp-libcpg-ax-epic`, the same production and confidence settings, a cluster
limit of 300, and a maximum reported cycle length of 32. Its wider repository
scope intentionally included pre-existing parsers, indexers, and daemon
subsystems so campaign ownership could be established by intersection rather
than by an allowlist.

| Measure | Result |
|---|---:|
| indexed files selected | 1,790 |
| files after the production classifier | 1,518 |
| files eligible after the size filter | 1,517 |
| files analyzed successfully | 1,349 |
| failed files | 0 |
| oversized files | 1 |
| accepted libcpg call edges | 9,236 |
| raw cyclic call candidates before evidence filtering | 104 |
| direct recursive functions reported repository-wide | 95 |
| mutual recursive clusters reported repository-wide | 10 |
| files changed by the campaign through `52d0f83` | 162 |
| reported recursive functions in changed files | 3 |
| campaign-owned recursive SCCs after disposition | **0** |

The one size-filtered file is the 7,012,039-byte generated web bundle
`webui/resources/app.js`. Indexed metadata marks it as truncated with no
extractable chunks, and comparison with the campaign base proves that it is
unchanged. It is therefore an accounted, **not owned** generated artifact
rather than an unexamined campaign implementation. No indexed source file
failed analysis.

The three changed-file residuals are
`count_body_unsafe_blocks`, `walk_use_tree`, and `classify_tokens` in
`src/parsing/rust.rs`. Comparison with campaign base
`291ded49b85022d72614e69ea2487a3cc62df382` proves that all three function
bodies are unchanged. The campaign's only diff in that file removes the old
local data-flow module declaration and `extract_dataflow` trait hook after the
live boundary moved to libcpg. These residuals are therefore **not owned** by
T5.3; recording their names and base comparison prevents a changed-file match
from being mistaken for an unaudited campaign change.

The cache-side recursive ownership boundary is P12. Live structural and
data-flow analysis delegates to the flattened libcpg implementations rather
than retaining a second recursive implementation. No direct or mutual census
finding belongs to code introduced or modified by the campaign.

## 7. Completion rules for later work

This ledger is a closed snapshot, not permission for later epic leaves to add
native recursion. Every new input-shaped operation must either reuse an
iterative substrate or add a new disposition row with the same evidence fields.
A semantic resource cap may bound result completeness, but it cannot substitute
for heap-backed control. A recursive reference equation may remain only under a
compile-time test gate with an enforced structural bound and a production deep
small-stack anti-vacuity test.

No external generic PDA crate was extracted in this campaign. The two mature
reference repositories demonstrate genuine reuse potential, but the libcpg
machines do not yet share a second domain-neutral production consumer with the
same typed frame, error, cap, and wire contracts. The correct boundary remains
the layered extraction threshold in the companion guide; extracting a common
`while let` loop alone would weaken type and policy ownership rather than
generalize it.
