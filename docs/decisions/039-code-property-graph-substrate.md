# ADR-039 — Code Property Graph substrate via libcpg (P7b)

- **Status:** Accepted (P7b, the IR-deepening chain of the log-review / agent-productivity program)
- **Date:** 2026-07-19
- **Relates:** ADR-038 (P7a call graph — the persistent symbol layer this complements);
  the full design `~/.claude/plans/pgmcp-ir-chain-p7-design.md` §7; libcpg v0.1.0.

## Context

pgmcp's IR was a symbol + name-resolved-edge model (sharpened by P7a) with a shadow-ASR effect
layer — **no CFG, no DFG, no program slicing**. So impact / dead-code / dependency answers were
graph-shaped but *coarse*, and there was no way to ask "what does this value flow into," "what is
the minimal slice that computes this," or "find this structural code pattern." pgmcp already had a
**coarse** CPG library in a sibling repo (`../libcpg`, ~14.6 KLOC: AST→CPG builder, structural CFG,
intraprocedural reaching-defs DFG, VF2 subgraph isomorphism, GoF detection, complexity) — but it
had **zero git commits**, an old `tree-sitter` pin, a VF2 backtracking bug, and no PDG/slicer, and
was not a pgmcp dependency.

## Decision

**Adopt libcpg as pgmcp's deep-IR substrate** (Yamaguchi et al. 2014, Code Property Graphs), owning
and patching it, and add a pgmcp-side service + three read-only MCP tools.

### libcpg (now owned by pgmcp; git-tagged v0.1.0)

- `git init` + initial commit + tag `v0.1.0` (it had no history). pgmcp carries its patches going
  forward (D8).
- **tree-sitter 0.24 → 0.25** (Cargo.toml only — libcpg uses no `tree_sitter::Query`, only
  `TreeCursor`, so zero source edits; grammar pins aligned to pgmcp's to avoid duplicate C symbols).
  **Superseded 2026-07-24:** libcpg v0.1.1 (`b264d94`) moved to **tree-sitter 0.26.11** and added
  `vendor/tree-sitter-metta`; because `tree-sitter` carries `links = "tree-sitter"`, that pin is
  graph-global, so pgmcp, libgrammstein, and every grammar crate had to follow. See **ADR-043** for
  the migration, the grammar-crate admission policy it establishes, and the parsing-stack staleness
  gate it added.
- **VF2 backtracking fix** (Boy-Scout, prerequisite for `structural_pattern_search`): `pop_mapping`
  popped an arbitrary map entry instead of the last-pushed pair. Replaced with an explicit
  push-order stack; also fixed a second latent bug (terminal-set restoration was a no-op on
  backtrack). A discriminating diamond-target regression test proves the fix (the bug found 1 of 2
  embeddings; the fix finds both).
- **`build_from_tree`** — build a CPG from a caller-supplied tree-sitter parse tree (Mode B), so a
  future non-Rust language can be fed pgmcp's own parsed tree without libcpg re-parsing.
- **The PDG builder** (`builder/pdg.rs`, the substance): control-dependence via the reverse
  dominance frontier (Ferrante–Ottenstein–Warren 1987) computed with `petgraph::simple_fast` on a
  reversed CFG rooted at a virtual EXIT; data-dependence re-projects the DFG def-use edges;
  `backward_slice` / `forward_slice(cpg, criterion, max_nodes)` are Weiser (1981) graph reachability
  over `{ControlDependence ∪ DataDependence}`. Boy-Scout fix along the way: `ast_children` returned
  reverse source order, breaking the CFG/DFG builders' ordering assumptions.
- Gate: builds + 41 tests pass with `lang-rust,design-patterns,algorithm-detection,serde`.

### pgmcp side

- **`libcpg` path dep.** The initial bring-up enabled `lang-rust` only. **Superseded
  2026-08-06 by ADR-044:** pgmcp now enables libcpg `lang-all`; its generic language mapper routes
  every Mode-A frontend through the same CPG/SCC/complexity service.
- **`src/cpg/` service** (`mod.rs` `CpgService`, `build.rs`, `anchor.rs`, `cache.rs`, `slice.rs`,
  `dataflow.rs`, `pattern.rs`). `CpgService::get(pool, file_id)` builds a CPG on demand and caches a
  bincode blob keyed by the source content hash (`cpg_cache`, migration **v79**); a hit whose
  `content_sha` still matches the file's current hash is reused, else it rebuilds and upserts. The
  two layers join **only by source range** — the CPG never writes `symbol_references`; it reads
  pgmcp source (content column or hash-verified disk read) and writes only `cpg_cache`.
  **Superseded 2026-08-18:** the current cache-v2 envelope is canonical JSON;
  logically recursive properties embed libcpg's bounded, flat CPV1 bytes. The
  v82 builder signature includes both wire identities, so old rows miss and
  rebuild lazily rather than crossing an implicit compatibility path.
- **Storage decision (Occam, D4):** on-demand build + content-hashed blob cache, NOT full
  materialization (~10 GB for ~21k files). The cache warms lazily on tool use; no cron.
- **Anchoring:** libcpg emits byte-offset `SourceRange`s (line/col 0); `anchor::LineIndex` converts
  byte→(1-based line, 0-based char col) + extracts snippets, so every tool output cites real
  `file:line:col` and can name the enclosing `file_symbols` definition.
- **Three read-only MCP tools** (in `router_graph_func`, delegating via `instrumented_tool_wrap`):
  `program_slice` (Weiser slice over the PDG), `data_flow_query` (DFG reachability, source→sink),
  `structural_pattern_search` (VF2 subgraph isomorphism over a JSON pattern template).

## Consequences

- Agents can request a program slice, a data-flow path, a structural pattern match, or the
  ADR-044 SCC/recursion/complexity report — shipping *derived facts* instead of whole source.
- Cheap re-derivation + a content-hashed cache keeps the cost bounded; a stock install pays nothing
  until a tool is called on a Rust file.

### Known limitation (documented, degrades gracefully) — the P7c bridge

libcpg's DFG is **empty on *parsed* code**: its reaching-def sets are keyed only by CFG nodes, so a
nested-expression identifier (e.g. `buf` in `decode(buf)`) gets no def-use edge. So today
`structural_pattern_search` and `program_slice` **control-dependence** work fully on parsed Rust,
while `data_flow_query` and slice **data-dependence** are as rich as the sparse DFG. The pgmcp side
is correct against whatever libcpg emits (**fewer edges, never wrong**), and the tools + unit tests
verify the pgmcp logic against a hand-built CPG that carries a genuine def-use edge. Enriching the
DFG to key reaching-defs by AST-expression uses is exactly **P7c's "swap the intraprocedural
engine"** — a libcpg change with its own design (ADR-040). This is recorded here so it is not
re-discovered.

## Verification

- libcpg: 41 tests pass (PDG if-diamond / while / straight-line / def-use slice; the discriminating
  VF2 diamond; `build_from_tree` parity).
- pgmcp: full release build clean (proving the libcpg link has no grammar conflict), clippy clean,
  and 18 `cpg::` unit tests pass (anchor line/col math, language mapping, cache round-trip, slice
  reason derivation, dataflow reachability, pattern JSON→libcpg mapping).
- Post-restart: `program_slice` on a Rust criterion returns a minimal PDG slice with `file:line:col`
  anchors; `structural_pattern_search` finds a seeded pattern; the `cpg_cache` warms on first use.
