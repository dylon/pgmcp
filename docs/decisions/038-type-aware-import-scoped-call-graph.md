# ADR-038 — Type-aware, import-scoped call graph (P7a)

- **Status:** Accepted (P7a, the IR-deepening chain of the log-review / agent-productivity program)
- **Date:** 2026-07-19
- **Relates:** ADR-003 (closed-vocabulary TEXT+CHECK idiom); ADR-024 (symbol occurrences);
  ADR-031 (file-level coupling-resolution overhaul — the *file/module* import graph, whose
  symbol-level counterpart P7a addresses); the full design
  `~/.claude/plans/pgmcp-ir-chain-p7-design.md` §6.

## Context

pgmcp's symbol resolver (`resolve_symbol_reference_targets`, `src/db/queries/symbols.rs`) is a
language-agnostic four-phase SQL pass that classifies each `symbol_references` row by **name
match only**: `exact_in_file` → `exact_via_import` → `bare_name_unique | bare_name_ambiguous` →
`unresolved`. Two consequences degrade every graph-shaped answer an agent uses to *avoid reading
whole files* (`change_impact_analysis`, `dead_code_reachability`, `centrality`):

1. **Arbitrary-pick edges.** A callee whose name has ≥2 project-wide candidates lands in
   `bare_name_ambiguous`, where the DB picks *one arbitrarily* at confidence 0.3 — a fabricated
   edge that distorts centrality/impact. Import aliases (`use foo::Bar as B`), which would
   disambiguate `B` exactly, were extracted but **dropped at persistence**.
2. **Dropped external calls.** A call into stdlib/third-party (`use tokio::spawn; spawn(...)`)
   falls to `unresolved` and is dropped from every graph — so external dependencies are invisible.
   `ResolutionKind::External` existed in the enum but was **never emitted**.

## Decision

Add a persistent, in-pgmcp import-scope layer to the SQL resolver — **durable** and independent
of the deeper CPG (P7b's Code Property Graph is ephemeral per-function and never writes
`symbol_references`, so these two layers do not overlap; the design's throwaway analysis confirms
P7a is not superseded by P7b).

**1 — `file_bindings` table (v77).** Per-file import-scope bindings, lowered from the
now-un-dropped import aliases: `(file_id, bound_name, target_raw, binding_kind, target_path,
scope_path, source_line, is_external, target_project_id, …)`. `binding_kind` is a new ADR-003
closed vocabulary (`BindingKind`: import / use_alias / glob_import / extern_crate). Written per
file by `replace_file_bindings` (delete-then-bulk-UNNEST, FK-drift-guarded, mirroring
`replace_file_occurrences`). `local_let` / `param` bindings are deferred by design — the table
shape already carries their `type_raw` / `type_tags` columns, so adding them later (P7b/CPG
territory, where receiver types live) needs no schema change.

**2 — `ResolutionKind::ExactViaBinding` (0.9) + phase 2.5 (v78 CHECK reissue).** A new tier
between `exact_via_import` (0.95) and `bare_name_unique` (0.7): a callee that is a bound name in
this file's import scope, resolving to a **unique** in-project symbol. Phase 2.5 runs **before**
phase 3's project-wide count, so a name that is ambiguous project-wide but unique in *this file's*
import scope is resolved *exactly* here and never reaches the arbitrary-pick tier. The new kind is
added to the closed `ResolutionKind` enum (golden-test-pinned) and the CHECK is re-issued by a new
migration (v78) mirroring v14 — **never editing v14**, per ADR-003.

**3 — `external` emission + phase 3.7.** A callee bound to a demonstrably-external target is
emitted as a retained `external` edge instead of being dropped as `unresolved`.

### The never-mislabel guarantee (§6.5)

`external` is emitted **only on positive evidence** — never inferred from a name's absence. The
`is_external` flag is a positive property of a *binding*, computed once at extraction by an
`ImportClassifier` built from the project's Cargo `CrateLayout`: an import root that is neither a
lexical-scope keyword (`crate`/`super`/`self`) nor one of the project's own crates (including
sibling workspace crates) is out-of-project → `is_external`. A genuine **intra-project resolver
gap** — a callee bound to an own-crate target the extractor simply missed — has an own-crate root,
stays internal, and correctly falls through phase 3.7 to `unresolved`. It is never mislabeled as
third-party. Classification is **Rust-only** (Cargo layout); other languages' bindings keep
`is_external = false`, so their unresolved calls stay `unresolved`, never falsely `external`.

The precise cross-project `target_project_id` linkage (distinguishing an in-workspace cross-project
crate from a true third-party one) needs the full `WorkspaceCrateMap` and is a documented
refinement; for now both surface as a retained `external` edge — strictly better than being dropped.

**4 — Consumers opt into the new kinds.** The reachability helpers
(`sema_helpers/edges.rs`), `change_impact_analysis`, and `call_graph_precision` now count
`exact_via_binding` alongside the exact tiers (it is exact, 0.9). `call_graph_precision`'s
`by_kind` breakdown surfaces `exact_via_binding` / `external` counts automatically.

## Consequences

- On the next verified daemon restart, v77/v78 apply and the symbol-extraction cron repopulates
  `file_bindings` + re-resolves references. Aliased/scoped callees resolve `exact_via_binding`
  (off the arbitrary-pick tier), and external dependency calls become visible `external` edges —
  de-noising impact / dead-code / centrality directly.
- **Bounded, correct, language-safe:** external emission is Rust-only and positive-evidence-only,
  so no language's call graph is degraded and no resolver gap is mislabeled.
- **Durable:** the persistent symbol graph is improved in place; P7b's CPG builds on top without
  discarding this work.

## Verification

- Unit (run on every host): `ResolutionKind` / `BindingKind` golden vocabularies (+ ordering
  `0.95 > 0.9 > 0.7`); `Import::to_binding` (alias / plain / glob); `last_path_segment`;
  `ImportClassifier::classify` (own-crate & keyword → internal; stdlib/third-party → external).
- Migration version-stability tests (v77/v78).
- Integration (`pgmcp-testing/tests/p7a_resolver.rs`, `require_test_db`): a project-wide-ambiguous
  name unique in import scope → `exact_via_binding`; a `tokio::spawn` binding → `external`; a
  callee with no positive external evidence → stays `unresolved` (the never-mislabel guarantee).
- Post-restart: `orient`'s `call_graph_precision` shows a higher `exact_pct` and non-zero
  `exact_via_binding` / `external` counts on a known-degenerate project.
