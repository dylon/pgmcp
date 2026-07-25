# tree-sitter 0.26 migration — `links`-conflict resolution ledger (2026-07-24)

**Symptom that started it:** after `libcpg` v0.1.1 moved to
`tree-sitter = "0.26"` and pgmcp's pin followed, `cargo update` refused to
resolve:

```
error: failed to select a version for `tree-sitter`.
package `tree-sitter` links to the native library `tree-sitter`, but it conflicts
with a previous package which links to `tree-sitter` as well:
package `tree-sitter v0.25.6`
    ... which satisfies dependency `tree-sitter = "^0.25.6"` of package `tree-sitter-clojure v0.1.0`
```

This ledger records the audit, the hypotheses, the measurements that decided each
choice, the fixes, and the verification, so the work can be reconstructed from
scratch. The design rationale lives in ADR-043; this file is the evidence.

---

## 1. Method

The error names exactly one culprit, so the first discipline was to **refuse to
trust it as the whole story**: Cargo reports one `links` conflict per resolution
attempt. Every package in the locked graph was therefore audited for a *normal*
`tree-sitter` dependency before any edit, and each candidate fix was checked
against a measurable property (node-type parity, ABI window, C-symbol identity,
artifact size) rather than plausibility.

---

## 2. H1 — the reported conflict is the only one

**Prediction if true:** exactly one package besides pgmcp/libcpg names
`tree-sitter` as a normal dependency.

**Measurement** (scan every `[[package]]` block of `Cargo.lock` for a
`tree-sitter` entry in its `dependencies` list):

| Package | Source | Pin |
|---|---|---|
| `pgmcp` | this repo | `0.26` |
| `libcpg 0.1.1` | path | `0.26` |
| `libgrammstein 0.2.0` | path | `0.25` |
| `tree-sitter-clojure 0.1.0` | crates.io | `0.25.6` |
| `tree-sitter-lean4 0.3.0` | crates.io | `0.25` |
| `tree-sitter-metta 0.1.0` | path (MeTTa-Compiler) | `0.25` |

**H1 falsified.** Four 0.25 pins, not one. The reported error was the first of
four; fixing only Clojure would have produced the same failure three more times.

---

## 3. H2 — every 0.25 pin is load-bearing

**Prediction if true:** each pinning crate uses a `tree_sitter::` type in its
public surface, so none can be made version-agnostic without rewriting it.

**Measurement** — read each crate's binding:

| Crate | Binding | Verdict |
|---|---|---|
| `tree-sitter-clojure 0.1.0` | `pub const LANGUAGE: LanguageFn` (from `tree-sitter-language`); `tree_sitter` referenced only by its `#[cfg(test)]` module and doctest | **vestigial** — the pin should have been a dev-dependency |
| `tree-sitter-lean4 0.3.0` | `extern "C" fn tree_sitter_lean() -> tree_sitter::Language` | real (obsolete style) |
| `tree-sitter-metta` (canonical) | `pub fn language() -> tree_sitter::Language` + `pub mod node_types` | real (obsolete style) |
| `libgrammstein` | parses with `tree_sitter::Parser`; all grammar handles already `LANGUAGE.into()` | real, and simply follows the graph's pin |

**H2 partially falsified.** One pin was pure manifest debris; two were genuine
obsolete bindings; one was a legitimate consumer.

---

## 4. H3 — the runtime is at risk from a 0.26 core

**Prediction if true:** some linked grammar falls outside 0.26's language-ABI
window and `Parser::set_language` starts returning `LanguageError`.

**Measurement** — the window from each release's `include/tree_sitter/api.h`, and
`#define LANGUAGE_VERSION` from every generated `parser.c` in the graph:

```
0.25.10:  MIN_COMPATIBLE = 13   LANGUAGE_VERSION = 15
0.26.11:  MIN_COMPATIBLE = 13   LANGUAGE_VERSION = 15

ABI 14: clojure-orchard, typescript, java, cpp, scala, tlaplus, metta
ABI 15: python, javascript, c, lean, rholang
```

**H3 falsified.** The window is identical and every grammar sits inside it, so the
core bump cannot change loading behavior — and, by the same token, cannot change
parse trees. This is the evidence behind ADR-043 §4's decision *not* to bump the
extraction signature of any language except `lean`.

---

## 5. H4 — Clojure can be replaced without touching a query

**Prediction if true:** a maintained, `LanguageFn`-clean Clojure grammar exists
whose node-type set matches the current one exactly; then the swap is a manifest
edit and every query in `src/parsing/clojure.rs` keeps working.

**Measurement** — `tree-sitter-clojure-orchard` 0.2.8 (grammar-orchard, updated
2026-07-17, 58 462 downloads); dependencies from the crates.io API; node types
compared by extracting both `node-types.json` files:

```
orchard 0.2.8 deps:  normal  tree-sitter-language ^0.1
                     dev     tree-sitter ^0.26.11
                     build   cc ^1.2

node-type sets:      old-only []          new-only []
                     shared 58   old 58   new 58
children equal for:  source ✓   list_lit ✓   sym_lit ✓
C symbol:            tree_sitter_clojure_orchard   (no collision)
ABI:                 14
```

**H4 confirmed.** Adopted via a package alias
(`tree-sitter-clojure = { package = "tree-sitter-clojure-orchard", … }`), so
zero source changes. The 16 in-module `parsing::clojure` tests are the oracle.

---

## 6. H5 — Lean needs a vendored 45 MB parser

**Prediction if true:** the only way to link Lean's grammar against 0.26 is to
carry its generated C in-tree.

**Measurement:**

| Probe | Result |
|---|---|
| published `tree-sitter-lean4` 0.3.0 `src/parser.c` | 44 436 905 B (≈2.5 MB gzipped) |
| alternative Lean grammar crates on crates.io | none (`cargo search lean4` / `tree-sitter-lean`) |
| upstream repo `src/` contents | `lib.rs`, **`parser.c` 45 377 767 B**, `scanner.c` 12 027 B — *the generated parser is committed* |
| upstream `Cargo.toml` / `src/lib.rs` at `main` | byte-identical to the published 0.3.0 files |
| repo size | 64 MB |
| `tree-sitter` CLI on this host | 0.26.9 (`/usr/bin/tree-sitter`) — a regeneration path exists but is not needed |
| commit the 0.3.0 artifact was built from (`7ab42b3`, `.cargo_vcs_info.json`, `dirty: true`) | **HTTP 422 — no longer exists upstream** (history rewritten) |

**H5 falsified.** A four-line patch on a clone suffices; nothing large enters
pgmcp's git. The last row is the one that mattered for correctness: pinning the
clone to the published grammar is impossible, so the clone tracks `main`, whose
grammar has moved on. Node-name survival was then checked directly against
`main`'s `grammar.js`:

```
definition 1   inductive 1   structure 1   opaque 1
axiom 1        class_inductive 1   namespace 1   import 1
```

All eight node types queried by `src/parsing/lean.rs` still exist as rules; the
queries match them directly (no parent anchoring), so a new wrapper node
(`decorated_declaration`) does not break them — but the trees differ, which is
what motivated §8.

---

## 7. H6 — the MeTTa grammar can be fixed upstream

**Prediction if true:** few enough consumers call `tree_sitter_metta::language()`
that adopting `LanguageFn` upstream is cheaper than a shim.

**Measurement** — manifests in `~/Workspace/f1r3fly.io` depending on
`tree-sitter-metta`: **12** (MeTTa-Compiler + `-PR-63`, `-PR28`, `-PR-64`,
`-JIT`, `-exp15-bytecode-vm`, `.bak`; `rholang-language-server` +
`test_utils`; `libgeiststein`; `libgrammstein`; `libcpg`; `pgmcp`) — and
MeTTaTron itself pins `tree-sitter = "0.25"`.

**H6 falsified.** Reused libcpg's existing shim instead, extended with the
canonical `node_types` module, and pointed pgmcp + libgrammstein at that single
copy (one definition of the `tree_sitter_metta` C symbol).

Two constants in that module — `BRACE_LIST`, `BLOCK_COMMENT` — proved absent from
the canonical grammar (`brace_list`, `block_comment` are not node types; MeTTa's
only comment form is the `;` line comment). Retained for API parity and pinned
two-sidedly by `node_types_match_grammar`, which asserts the other 24 resolve in
the linked grammar *and* that these two still do not.

---

## 8. H7 — a grammar swap makes already-extracted symbols stale, silently

**Prediction if true:** nothing in the extraction path is keyed to the parser, so
`lean` symbols extracted with the old grammar survive the swap untouched.

**Evidence** (`src/cron/symbol_extraction.rs`, `src/db/queries/symbols.rs`):

- the only re-parse trigger is `content_hash != extracted_content_hash`;
- Phase A additionally filters `modified_at > symbol_extraction_last_run:<id>`;
- no signature, version, or parser identity is stored anywhere;
- `grep -rn "extraction_signature\|parser_signature\|grammar_version" src/` → no
  matches.

**H7 confirmed** — the same failure class as the topics-algo-signature incident
(ADR-017). Fixed generally rather than by hand: `src/parsing/extraction_signature.rs`
plus `db::queries::apply_extraction_signature_changes` invalidate exactly the
languages whose signature moved (`lean`: `v1` → `v2`), in one transaction, with
the map stamped alongside. Ten unit tests pin the diff logic — bootstrap
semantics, fixpoint after stamping, single-language isolation, unknown-language
tolerance, partial-map reading, and bijection with `BACKEND_LANGUAGES`.

---

## 8b. H8 — symbol extraction is the only parser-blind cache

**Prediction if true:** no other stored artifact is keyed on source content alone
while being derived by the parsing stack.

**Measurement** — audit every cache/derived store for its validity key:

| Store | Validity key | Parser-aware? |
|---|---|---|
| `file_symbols` / `symbol_references` | `extracted_content_hash` | no → fixed in §8 |
| `cpg_cache` (v79) | `content_sha` only (`src/cpg/mod.rs`) | **no** |
| `file_chunks` embeddings | content hash **+** `BGE_M3_SIGNATURE` | yes |
| pattern catalog | `pgmcp-pattern-embedding-v6` | yes |
| topics | `pgmcp-topics-v3` (ADR-017) | yes |

**H8 falsified.** `cpg_cache` has the same shape of bug, and this migration
tripped it: libcpg v0.1.1 bumped `tree-sitter-rust` 0.23 → 0.24, so every cached
blob is the output of a grammar pgmcp no longer links, and the source bytes are
unchanged — it would have been served indefinitely.

Fixed by migration **v82** (`cpg_cache.builder_sig`) plus
`cpg::cache::{CPG_BUILDER_SIGNATURE, is_cache_fresh}`: a hit now requires the
source hash **and** the builder identity. `NULL` (pre-v82 rows) is the "unknown
builder" marker and never matches, so the cache invalidates once and re-warms
lazily on tool use — v79's build-on-demand trade is preserved. Three unit tests
pin the predicate (source change, builder change, unknown builder).

The generalization, recorded because it is the reusable part: *a content-addressed
cache is sound only while the transforming function is fixed; key on the input and
on the identity of the code.*

## 9. Fixes applied

| Repo | Change |
|---|---|
| `tree-sitter-lean` (new clone, branch `tree-sitter-language`, commit `a5c2705`) | `LANGUAGE: LanguageFn`; `tree-sitter` → dev-dependency 0.26 |
| `libcpg` | shim promoted to shared; `node_types` module + two-sided drift guard; rationale rewritten |
| `libgrammstein` | `tree-sitter` 0.26; MeTTa → shared shim; grammar pins aligned to pgmcp (python 0.25, javascript 0.25, rust 0.24 + the dev-dep); `LANGUAGE.into()`; stale doc example fixed |
| `pgmcp` | Clojure → `tree-sitter-clojure-orchard` (aliased); Lean → patched clone; MeTTa → shared shim; `child((count as u32).saturating_sub(1))`; `LANGUAGE.into()` ×5; grammar-crate admission policy in `Cargo.toml`; extraction-signature gate; `cpg_cache.builder_sig` (migration v82); `SseStream::from_bytes_stream` rename + two SEP-2577 deprecation sites scoped (surfaced by the `rmcp` 1.7 → 1.8 and `sse-stream` bumps in the lock sweep, which the `-D warnings` clippy gate would have failed) |

---

## 10. Verification

| Gate | Result |
|---|---|
| `cargo test` in the patched Lean clone | **2 passed** (grammar loads; a `def` parses error-free) |
| `cargo test` in `libcpg/vendor/tree-sitter-metta` | **2 passed** (incl. the `node_types` drift guard) |
| `cargo test --features code,code-python,code-rust,code-javascript,code-rholang,code-metta` in libgrammstein | **315 passed / 0 failed** (76 in `code::`, no node-kind drift from the grammar alignment) |
| `cargo update` in pgmcp | **resolves**; one `tree-sitter` (0.26.11); one version of every grammar crate — the pre-existing duplicate `tree-sitter-python` (0.23.6 + 0.25.0) and `tree-sitter-javascript` (0.23.1 + 0.25.0) archives are gone |
| pgmcp `cargo build --all-targets` | see §11 |
| pgmcp parsing tests (`parsing::clojure` 16, `parsing::lean` 4, `parsing::metta` 14, `parsing::javascript`) + the new signature tests | see §11 |
| `./scripts/verify.sh` (9 gates) | see §11 |

Duplicate-archive check, before and after:

```
before:  tree-sitter-python 0.23.6 + 0.25.0     tree-sitter-javascript 0.23.1 + 0.25.0
after:   tree-sitter-python 0.25.0              tree-sitter-javascript 0.25.0
```

---

## 11. Invalidation footprint, measured on the live index before deploy

The two new gates were sized against the running database (read-only; the DDL and
DML were validated with `EXPLAIN`, which plans without executing):

```
                 files  extracted   ← state before the migration
 lean             3229       3226      re-extracted once (signature v1 → v2)
 clojurescript     316        292      untouched (signature unchanged)
 clojure             2          1      untouched
 metta            2739        452      untouched
 rholang          3399       1944      untouched

 lean symbols currently stored: 56 666   ← the rows the new grammar replaces
 cpg_cache rows:                     0   ← v82 invalidation is preventive; nothing to discard yet
```

`EXPLAIN` on the invalidation `UPDATE`, the watermark `DELETE`, and the signature
upsert all planned cleanly against the live schema (bitmap index scan on
`indexed_files.language`; conflict arbiter `pgmcp_metadata_pkey`), and
`pgmcp_metadata['symbol_extraction_signatures']` returned zero rows — confirming
the bootstrap path is the one that will fire on the first pass.

## 12. H9 — the newer Lean grammar changes what gets extracted

Because the clone tracks `main` rather than the (vanished) published commit (§6),
the one open risk was that the newer grammar extracts *fewer* Lean symbols.

**Measurement 1 — paired, per file.** 58 Lean files across three projects
(`MeTTa-Compiler` 36, `default` 11, `f1r3node-rust` 11) were snapshotted under the
old grammar, then re-extracted under the new one:

```
project           files  old_symbols  new_symbols  files_lost  files_gained
MeTTa-Compiler       36          243          243           0             0
default              11          125          125           0             0
f1r3node-rust        11          125          125           0             0
```

**Measurement 2 — paired, corpus level.** The 761-file `zariuq-ai-agents` corpus:
10 820 symbols (old) → 10 627 (new), −1.8 %, with the **zero-symbol file count
unchanged at 67** — no file lost its parse.

**Measurement 3 — the grammars themselves, A/B.** Both grammars were built as
shared objects (the published 0.3.0 sources from the registry cache; the clone's
`grammar.js` regenerated in a scratch copy so the clone stayed untouched) and
pgmcp's exact symbol query — `(definition) (inductive) (structure) (opaque)
(axiom) (class_inductive) (namespace)` — was run over the same 761 files with
`tree-sitter query`:

```
old grammar (tree-sitter-lean4 0.3.0):  8 865 captures
new grammar (wvhulle/tree-sitter-lean main): 8 865 captures
```

**H9 falsified — the swap is symbol-equivalent.** Identical capture counts mean
the −1.8 % in Measurement 2 is not attributable to the grammar; those older rows
were produced by earlier extractor revisions over the corpus's history, not by
one uniform run. Measurements 1 and 3 are the controlled comparisons, and both
show zero change.

## 12b. Outcome

**`verify.sh`: all gates passed** (single run, `CARGO_BUILD_JOBS=6`):

| Gate | Result |
|---|---|
| 1 `cargo fmt --check` | ✅ 4 s |
| 2 `cargo build --all-targets` | ✅ 172 s |
| 3 `cargo clippy --all-targets -- -D warnings` | ✅ 76 s |
| 4 release build + `test --release --bin pgmcp` | ✅ 1 089 s |
| 5 `cargo test --release -p pgmcp-testing` | ✅ 467 s (2 522 tests) |
| 6 `gpu_fallback_smoke --ignored` | ✅ 243 s |
| 7 `cargo smoke` | ✅ 2 s |
| 8 `cargo test --release --tests` | ✅ 448 s (1 206 tests) |
| 9 `pgmcp bug-gate` | ✅ 0 s |
| Formal | ✅ 110 gates — 7 Rocq proofs (`coqc`) + every TLC spec |

Totals: **8 846 tests passed, 0 failed, 7 ignored.**

**Deploy verification** (binary installed to `~/.local/bin/pgmcp` with the prior
one kept as `pgmcp.prev-2026-07-24`; `systemctl --user restart pgmcp`):

- migration **v82** applied on boot — `cpg_cache.builder_sig` present;
- the staleness gate fired on the first extraction pass and stamped
  `pgmcp_metadata['symbol_extraction_signatures']` =
  `{"c":"v1",…,"lean":"v2",…}`;
- **lean invalidated exactly as designed**: `extracted_content_hash` cleared for
  all 3 229 Lean files (3 226 → 0), while `clojurescript` (292) and `metta` (452)
  were left untouched — the invalidation is language-scoped, not global;
- existing symbols were *not* deleted by the invalidation (56 666 Lean symbols
  remained queryable throughout), so there is no coverage gap while re-extraction
  proceeds;
- re-extraction under the new grammar completed for `ai-agents` (2 396 files),
  `zariuq-ai-agents` (761), `MeTTa-Compiler`, `default`, and `f1r3node-rust`; the
  remainder re-extract on their next scheduled pass.

---

## 13. Closed by decision: libgeiststein stays on 0.25

`libgeiststein` cannot follow to 0.26 without `rholang-rs` moving too: its
`rholang` frontend depends on `rholang-parser`, which pins
`tree-sitter = "0.25.10"` through the `rholang-rs` workspace, and ≈25 manifests
across `~/Workspace/f1r3fly.io` pin tree-sitter 0.25.x (`f1r3node*` rholang
crates at 0.25.8, the `rholang-rs` family at 0.25.9/0.25.10,
`rholang-language-server` at 0.25). That is a separate migration requiring
explicit authorization (`CLAUDE.md`: do not modify `rholang-rs` unless
requested).

**Decision (2026-07-24, user):** *"if pgmcp does not depend on libgeiststein then
leave it alone for now."* It is not in pgmcp's dependency graph — confirmed by
scanning pgmcp's manifest and lock — so pgmcp is unaffected. The one thing
libgeiststein loses meanwhile is building its optional `libgrammstein`
integration feature together with any tree-sitter frontend (libgrammstein now
links 0.26, libgeiststein pins 0.25). The rest of its repair is mechanical and
listed in ADR-043's "Consequences"; the ordering constraint is that `rholang-rs`
moves first.
