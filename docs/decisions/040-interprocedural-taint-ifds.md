# ADR-040 — Whole-project interprocedural taint analysis (IFDS) (P7c)

- **Status:** Accepted (P7c, the IR-deepening chain of the log-review / agent-productivity program)
- **Date:** 2026-07-19
- **Relates:** ADR-038 (P7a call graph — the interprocedural spine), ADR-039 (P7b CPG — the
  intraprocedural substrate); the design `~/.claude/plans/…/p7c-taint-design.md` (scratchpad).

## Context

pgmcp's taint analysis (`src/code_analysis/taint_interproc.rs`) was framed as bounded IFDS
(Reps–Horwitz–Sagiv 1995) but was **within-file only** and drove its intraprocedural facts from a
**heuristic regex `flow_edges`** set (`src/parsing/dataflow.rs`) — imprecise and unable to say
"a source in file A flows through a parameter of file B into a sink in file C." The two things
needed to make it whole-project and precise had just landed: **P7a** sharpened the call graph
(`exact_via_binding` reduces arbitrary edges; `external` makes third-party callees opaque-but-
visible), and **P7b** gave a per-function CPG with a real CFG + intraprocedural DFG.

A prerequisite surfaced during P7b: libcpg's DFG was **empty on parsed code** (reaching-defs keyed
only by CFG nodes, and `CpgNode.parent` was never set on parsed nodes). P7c's whole thesis —
SSA-grade taint via real def-use — depends on this working, so it was fixed first (libcpg v0.1.1:
an AST-ordered flow-sensitive reaching-defs sweep; parsed-code def-use now forms).

## Decision

**Extend the existing IFDS engine in place to whole-project, driving intraprocedural precision from
the CPG's def-use and interprocedural reachability from P7a's resolved call graph.** Never fall
back to `flow_edges`.

- **Fact domain + IDE lattice.** `D = {0} ∪ {Param(i)} ∪ {Ambient(source)}`; a value lattice over
  reachable `SinkKind`s + a param→return bit. A per-function `TaintSummary` materializes the
  function's jump function: which parameter taints reach which sink, and which params flow to the
  return.
- **The CPG summarizer** (`summarize(&Cpg, function, &SummaryCtx)`): transfer functions at
  `Parameter` / `Assignment` / `Call` / `Return` / `Identifier` nodes propagate taint through
  `reaching_definitions(use)` (SSA-grade), consulting already-computed callee summaries. The legacy
  `summarize(&FunctionDataflow)` is **renamed `summarize_local`** and **kept** as the `scope="file"`
  fast path and the no-CPG-language fallback (never deleted — CLAUDE.md).
- **The interprocedural worklist** (`analyze_project`): SCC-condensed reverse-topological order over
  the resolved call graph (`resolved_call_edges` + `petgraph::tarjan_scc`), a per-SCC summary
  fixpoint for recursion, summary-edge application at call sites. `external` callees (P7a) get a
  configurable **`ExternalTaintModel`** in `taint_spec.rs` (default `Passthrough` — sound, drops no
  flow; curated `Sink` upgrades; per-project override).
- **DB-free testable core.** The IFDS/summary logic is factored into `analyze_units` over
  `FunctionUnit`s, so it is unit-tested against hand-built CPGs (12 tests: intra source→sink,
  cross-file chain, sanitizer kill, external passthrough / sink-override / sanitizer-override,
  mutual + self recursion termination, no-mislabel, param→return, source-returning). `analyze_project`
  is a thin DB adapter (builds CPGs via `CpgService::get`, joins the ranged function query, anchors
  via `anchor::function_node`).
- **Tool surface.** `taint_analysis` gains `scope: "file" (default) | "project"` + `min_confidence`.
  Project scope adds an **additive** `cross_file_findings` array (caller/callee file:line, source /
  sink kinds, param index, `callee_project` for cross-project, a 2-hop witness; `callee_symbol_id =
  -1` marks an opaque external callee); all existing keys are preserved. Project-scope failure
  degrades gracefully (logs `error!` per ADR-021, keeps file-scope results).
- **Storage (Occam):** the tool returns JSON from the in-memory findings — **no migration**. A
  persistent `taint_findings` table (to feed the findings-promotion cron) is a documented future
  option, not part of P7c's contract.

## Consequences

- On the next verified restart, `taint_analysis {scope:"project"}` reports source→…→sink flows that
  cross files, with witnesses — precise because it rides P7a's sharpened call graph and P7b's real
  def-use. `scope:"file"` is unchanged (zero cost/behavior change by default).
- **Precision is bounded by the call graph** (IFDS's known property): P7a's `exact_via_binding` +
  `external` edges make the propagation both sounder (opaque externals modeled, not dropped) and
  less noisy (fewer arbitrary same-name edges). This is the chain paying off: P7a → P7c.
- The parsed-code path is fully live now that libcpg v0.1.1's DFG enrichment landed; the DB-free
  core is verified regardless of the daemon's binary.

## Verification

- 29/29 taint tests pass (12 P7c IFDS + 4 `taint_spec` golden/semantics + 13 legacy), build clean,
  clippy `--all-targets` clean.
- Complexity/termination: separable IFDS is `$O((V+E)\cdot D)$` per procedure; the whole-project
  worklist is `$O(N\cdot\bar D + E_{cg}\cdot\bar D)$` with a finite-height lattice (Kleene
  termination), SCC fixpoint for recursion. References: IFDS (Reps–Horwitz–Sagiv 1995,
  [10.1145/199448.199462](https://doi.org/10.1145/199448.199462)); IDE (Sagiv–Reps–Horwitz 1996,
  [10.1016/0304-3975(96)00072-2](https://doi.org/10.1016/0304-3975(96)00072-2)).
- Post-restart: `taint_analysis {scope:"project"}` on a project with a known cross-file source→sink
  returns a `cross_file_findings` entry with the correct witness.
