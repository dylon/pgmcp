# ADR-040 — libcpg-owned interprocedural taint analysis

- **Status:** Accepted; amended after the libcpg analysis expansion
- **Original date:** 2026-07-19
- **Amended:** 2026-08-18
- **Relates:** ADR-038 (call resolution), ADR-039 (Code Property Graph), and
  [Live Code Property Graph analysis](../quality/live-cpg-analysis.md)

## Vocabulary

| Term | Meaning |
|---|---|
| **Code Property Graph (CPG)** | One typed graph combining Abstract Syntax Tree (AST), Control-Flow Graph (CFG), Data-Flow Graph (DFG), call, and import relations. |
| **Information Flow through Distributive Subsets (IFDS)** | A finite-distributive interprocedural data-flow framework. |
| **Interprocedural Distributive Environment (IDE)** | A related framework that associates finite-lattice values with IFDS facts. |
| **Strongly Connected Component (SCC)** | A maximal mutually reachable call-graph region; recursive functions occupy one SCC. |
| **Witness** | The ordered typed-CPG predecessor chain supporting one source-to-sink candidate. |
| **Catalog** | libcpg's open, typed models for sources, sinks, sanitizers, passthroughs, and external effects. |
| **Modeled completeness** | Whether every bounded solver run finished without a cap or structural/lattice issue. |

## Context

The original decision moved taint from within-file heuristic edges toward CPG
def-use and whole-project call reachability. Its implementation details later
became stale: it named pgmcp-local engines that no longer exist, retained a
local/no-CPG fallback, and permitted project failure to degrade to weaker
file-local output. Those choices created two competing semantic paths and made
an empty result impossible to interpret rigorously.

The libcpg expansion now provides source-language frontends, import-aware
program composition, evidence-bounded call resolution, SCC-scheduled IFDS
summaries, a typed catalog, witnesses, cap events, issues, and explicit
completeness. pgmcp can therefore be an adapter around one analysis authority
instead of maintaining a second parser or taint engine.

## Decision

libcpg is the sole owner of taint parsing, graph construction, call semantics,
catalog transfer, summaries, fixpoints, and source-to-sink witnesses. pgmcp
owns indexed-source admission, project/file policy, source anchoring, response
limits, effect enrichment, and the MCP contract.

The live path is:

1. `LiveProject::load` obtains content-hash- and builder-signature-validated
   CPGs from `CpgService` in stable path/id order.
2. Unsupported languages are counted. Supported files are never partially
   admitted: project file/node/edge caps fail before returning an analysis.
3. File scope resolves and analyzes each supported CPG independently. Project
   scope creates `LiveProgram`, adds import overlays, resolves calls, then runs
   the same libcpg solver once over the composed program.
4. libcpg solves recursive call SCCs to a bounded monotone fixpoint. The finite
   fact domain contains formal-parameter and ambient-source facts:

   ```math
   D=\{\operatorname{Param}(i)\}\cup\{\operatorname{Ambient}(s)\}.
   ```

5. pgmcp anchors every finding and partitions it into intraprocedural,
   same-file interprocedural, or cross-file channels without changing the
   underlying evidence.
6. Response limiting happens after complete analysis; omitted finding counts
   and truncation remain explicit.

There is no regex, SQL co-occurrence, cached-metric, or pgmcp-local taint
fallback. Unsupported syntax remains coverage evidence. Invalid parameters,
project admission caps, missing anchors, and enrichment failures are returned
as errors. IFDS caps and structural issues remain ordered result evidence and
clear modeled completeness.

### Catalog and external calls

An opaque call is not treated as an analyzed body. libcpg classifies it through
receiver, path, member, arity, sink-argument, and compound substring evidence.
Catalog rules can introduce ambient sources, select sinks, kill a taint class,
pass taint through a return, or conservatively preserve unknown external flow.
The end-to-end confidence is the minimum classification and resolution evidence
retained along the witness; it is an evidence threshold, not an exploitability
probability.

### Completeness contract

`modeled_scope_complete` is true only when every solver run has no cap and no
issue. `complete` additionally requires that every indexed file use a supported
frontend. `truncated` only describes response projection.

Therefore:

- a returned finding is advisory positive evidence even when the wider run is
  incomplete, subject to its own `capped` marker;
- an empty result supports a modeled negative claim only when `complete` is
  true;
- exhaustive enumeration additionally requires `truncated` to be false.

## Stack-safety and termination

Recursive call groups are data in an SCC condensation graph, not recursive Rust
control flow. libcpg uses heap-backed worklists, ordered maps/sets, and bounded
fixpoint rounds. Typed AST value traversal prunes nested call and function
boundaries and uses explicit worklists. pgmcp adds loops and flat evidence
vectors only; it does not add input-depth native recursion or a larger-stack
escape hatch.

The finite-height summary lattice and declared caps make termination explicit.
A cap does not silently turn a partial run into a negative result.

## Consequences

- File and project scopes now differ only in composition and reachable call
  boundaries; they share frontend, catalog, and solver semantics.
- Cross-file witnesses use import-aware resolved calls rather than name-only
  edges.
- Unsupported languages and unresolved, ambiguous, or external calls remain
  visible in the response.
- The tools are advisory static analyses. They do not prove exploitability or
  absence of vulnerabilities.
- Findings remain in-memory response data; this decision adds no persistence
  migration.
- Removing the duplicate pgmcp engines reduces semantic drift and makes libcpg
  unit and integration tests authoritative for transfer behavior.

## Rejected alternatives

| Alternative | Reason rejected |
|---|---|
| Keep a pgmcp-local file engine | Creates a second semantic implementation and makes scope changes alter meaning. |
| Fall back to regex or SQL co-occurrence | Cannot preserve typed def-use, call boundaries, sanitizer kills, or defensible completeness. |
| Return file findings when project analysis fails | Presents weaker partial evidence as if it answered the requested scope. |
| Raise thread stack size or impose syntax-depth limits | Hides native recursion instead of making traversal stack-safe. |
| Drop cap and issue evidence | Makes empty results indistinguishable from incomplete analysis. |

## Verification

Verification combines hand-constructed semantic examples, generated property
oracles, public tool-contract tests, and real tree-sitter integration:

- direct source-to-sink, sanitizer kill, parameter-to-return, resolved helper,
  cross-file import, constant-return non-flow, external model, and capped-empty
  examples;
- recursive SCC termination and deterministic repeated-run checks;
- generated connectivity, ranking, confidence-boundary, and finite-input
  properties where the domain admits a compact oracle;
- source anchors, unsupported-language accounting, resolution evidence,
  presentation truncation, and sink-filter contract tests;
- strict clippy, format, rustdoc, documentation links, and the campaign's final
  one-time `scripts/verify.sh` gate.

## References

1. Thomas Reps, Susan Horwitz, and Mooly Sagiv, “Precise Interprocedural
   Dataflow Analysis via Graph Reachability,” POPL, 1995.
   [DOI 10.1145/199448.199462](https://doi.org/10.1145/199448.199462).
2. Mooly Sagiv, Thomas Reps, and Susan Horwitz, “Precise Interprocedural
   Dataflow Analysis with Applications to Constant Propagation,” Theoretical
   Computer Science, 1996.
   [DOI 10.1016/0304-3975(96)00072-2](https://doi.org/10.1016/0304-3975(96)00072-2).
