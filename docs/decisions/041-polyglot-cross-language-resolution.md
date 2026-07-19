# ADR-041 — Polyglot cross-language reference resolution (Rholang/MeTTa ↔ Rust) (P7f)

- **Status:** Accepted (P7f, the IR-deepening chain of the log-review / agent-productivity program)
- **Date:** 2026-07-19
- **Relates:** ADR-038 (P7a `file_bindings` — the substrate this rides), ADR-039 (P7b CPG — the
  libcpg node-mappers this needed); the design `~/.claude/plans/…/p7f-polyglot-design.md` (scratchpad).

## Context

The f1r3fly workspace is polyglot: Rholang contracts call Rust *host processes* by URI
(`new stdout(\`rho:io:stdout\`)` binds to a Rust `Definition{urn:"rho:io:stdout", handler}`), and
MeTTa rules map onto Rholang names (via the MeTTaTron bridge). None of these cross-language links
were resolvable — a Rholang URI reference and its Rust handler lived in separate, unconnected symbol
tables. The plan assumed libcpg had Rholang/MeTTa support to lean on; it did **not** (empty features),
so P7f had to *build* it.

## Decision

Build cross-language CPG support in libcpg **and** a durable polyglot link layer in pgmcp.

### libcpg (owned by pgmcp; v0.1.2)

`map_rholang` + `map_metta` node-mapper arms translate the Rholang (ρ-calculus) and MeTTa
tree-sitter node kinds → the normalized `CpgNodeKind`s (contract→`Function`, send `x!(…)`→`Call`,
`new`/receive binders→`Variable`/`Parameter` def-use anchors, `match`→`Match`, `(= (f $x) …)`→
`Function`, `$var`→binder-or-use classified via the parent pointer). Feature-gated
(`rholang`/`metta`) with **dev-dep grammar isolation** — the grammars are test-only, so **no grammar
crate propagates to pgmcp** (zero duplicate-C-symbol link risk). Under Mode B (`build_from_tree`),
`.rho` / `.metta` files now yield a real CPG (CFG + def-use). A `contract` and a `(= …)` each produce
a `Function` node with a non-empty CFG entry.

### pgmcp (migration v80 + a resolution cron + a tool)

- **`file_bindings.target_language`** (v80) — the language of a binding's target when it differs from
  the source file's language. P7a already lowers imports to `file_bindings` for *every* language, so
  Rholang URI bindings already existed with `target_language = NULL`; P7f fills them.
- **`polyglot_links`** (v80) — a first-class cross-language edge table (chosen over a
  `resolution_kind` variant because a cross-project, not-a-name-match link doesn't fit the
  project-scoped symbol resolver). Source side (binding/file/symbol/language/name/line) → target side
  (project/file/symbol/language/raw), a `link_kind` (new ADR-003 closed vocabulary `PolyglotLinkKind`,
  CHECK from `sql_in_list()`, golden-test-pinned), a `[0,1]` confidence, unique for idempotency.
  `PolyglotLinkKind`: `rholang_system_process` (0.95) · `metta_rule_to_rholang` (0.7) ·
  `rholang_contract_from_metta` (0.7) · `metta_space_import` (0.6) · `rholang_registry_lookup` (0.5).
- **`polyglot-resolution` cron** (`src/cron/polyglot_resolution.rs`, workspace-wide, mirroring the
  ADR-031 cross-project resolver; **gated off by default**, `[cron] polyglot_resolution_interval_secs
  = 0`). Phases: **(0)** a disk-free URI index — content-scan Rust `file_chunks` pre-filtered
  `LIKE '%rho:%'`, extract `rho:…` URI tokens, map each to its tightest enclosing `file_symbols` row
  (general to *any* Rust project — the f1r3node `Definition{urn}` handler is the ground truth, but the
  scan is not f1r3node-specific); **(1)** Rholang→Rust — each `.rho` binding whose `target_raw` is a
  `rho:` URI resolves via the index → a `rholang_system_process` link + `target_language='rust'` (an
  unregistered URI stays NULL — never mislabeled); **(2)** MeTTa→Rholang — MeTTa rule heads matched to
  same-name Rholang contracts (consulting `sync_ops`' channel `resource_key` bridge); **(3)** MeTTa
  `import!`→module. All writes are FK-drift-guarded + idempotent (`ON CONFLICT`).
- **`polyglot_references` tool** — answers "which Rholang contract calls this Rust host fn / which
  MeTTa rule maps to this Rholang name" by querying `polyglot_links` in either direction
  (`callers_of_target` / `targets_of_source`), anchored by URI / name / symbol / language / file;
  optional `include_send_sites` batch-joins `sync_ops`. Read-only.

## Consequences

- With the cron enabled + a restart, Rholang URI references resolve to their Rust host handlers and
  MeTTa rules to their Rholang contracts, queryable via `polyglot_references` — a cross-language
  capability unique to this workspace's Rholang/MeTTa/Rust stack.
- **Never-mislabel** holds: a link is written only on positive evidence (a URI in the index, a
  same-name contract); an unresolved reference leaves `target_language` NULL.
- Stock/default installs pay nothing (cron off by default); the `.rho`/`.metta` CPGs are available on
  demand via P7b's tools once Mode B is wired for those languages.

## Verification

- libcpg: 53 tests pass (`.rho contract`→`Function`+CFG+send-`Call`; `.metta (=)`→`Function`+CFG+
  param def-use); 45 base tests unchanged (no regression).
- pgmcp: build clean, clippy `-D warnings` clean, 17 new tests pass (10 cron pure-helpers — URI
  extraction / `is_rho_uri` / tightest-enclosing / `module_basename` / import-target pick / atom→name;
  2 v80 migration; 4 `PolyglotLinkKind` golden/roundtrip/sql/confidence; 1 tool), migrations 112/112 +
  config 33/33 regression.
- Post-restart (cron enabled): `polyglot_links` populates from a project with a Rholang URI matching a
  Rust `Definition{urn}`; `polyglot_references` returns the link.
