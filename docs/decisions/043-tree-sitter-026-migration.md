# ADR-043 — tree-sitter 0.26 across the graph: the `links` singleton, grammar-crate admission, and a staleness gate for the parser itself

**Status:** Accepted
**Date:** 2026-07-24
**Relates:** ADR-039 (libcpg CPG substrate — the dependency that forced this), ADR-041 (polyglot cross-language resolution), ADR-017 (`TOPICS_ALGO_SIGNATURE` — the staleness idiom reused here), ADR-021 (logging-level convention), ADR-003 (closed-vocabulary + golden-test idiom).

## Context

`libcpg` v0.1.1 (`b264d94`, "upgrade to tree-sitter 0.26.11; fix TOML grammar; add
MeTTa shim") moved to `tree-sitter = "0.26"`. pgmcp consumes libcpg as a path
dependency, so pgmcp's pin had to follow — and `cargo update` then refused to
resolve at all:

```
error: failed to select a version for `tree-sitter`.
package `tree-sitter` links to the native library `tree-sitter`, but it conflicts
with a previous package which links to `tree-sitter` as well:
package `tree-sitter v0.25.6`
    ... which satisfies dependency `tree-sitter = "^0.25.6"` of package `tree-sitter-clojure v0.1.0`
```

### The invariant behind the error

The `tree-sitter` crate declares `links = "tree-sitter"` in its manifest. Cargo
enforces that **at most one package in a dependency graph may claim a given
`links` key** — the rule exists so a native library is linked exactly once, which
is precisely what a C parser runtime with global symbols requires
([Cargo Reference — the `links` manifest key](https://doc.rust-lang.org/cargo/reference/build-scripts.html#the-links-manifest-key),
[resolver behavior](https://doc.rust-lang.org/cargo/reference/resolver.html#links)).
Writing $`G`$ for pgmcp's dependency graph, the constraint is:

```math
\bigl|\;\{\, v \;:\; \mathtt{tree\text{-}sitter}\;v \in G \,\}\;\bigr| \le 1
```

Two consequences follow, and both drove every decision below:

1. A `tree-sitter` version is **not** a private implementation detail of any
   crate in the graph. It is a *global* property of the graph, so the pin is
   shared by pgmcp, libcpg, libgrammstein, and every grammar crate that names it.
2. Cargo reports only the **first** conflict it finds. The single error above hid
   four independent 0.25 pins.

### Every package in pgmcp's graph that pinned `tree-sitter`

A grammar crate that publishes `pub const LANGUAGE: LanguageFn` from
`tree-sitter-language` — a tiny crate with **no** `links` key, holding only the
`unsafe fn() -> *const ()` ABI shim — is *version-agnostic*: the consumer writes
`LANGUAGE.into()` and receives the `tree_sitter::Language` of whatever release it
links. Only a crate with `tree-sitter` in its **normal** dependencies constrains
the graph:

| Package | Source | Pin | Nature of the pin |
|---|---|---|---|
| `pgmcp` | this repo | `0.26` | intended |
| `libcpg 0.1.1` | path | `0.26` | intended (the trigger) |
| `libgrammstein 0.2.0` | path `../libgrammstein` | `0.25` | real — its `code` feature parses with tree-sitter |
| `tree-sitter-clojure 0.1.0` | crates.io | `0.25.6` | **vestigial** — its own code is already `LanguageFn`-based; only its `#[cfg(test)]` module and doctest touch `tree_sitter`, so the pin buys nothing and costs the whole graph |
| `tree-sitter-lean4 0.3.0` | crates.io | `0.25` | real — `extern "C" fn tree_sitter_lean() -> tree_sitter::Language`, the obsolete binding style |
| `tree-sitter-metta 0.1.0` | path `MeTTa-Compiler/tree-sitter-metta` | `0.25` | real — `pub fn language() -> tree_sitter::Language` |

Everything else already published a `LanguageFn`: `python 0.25`,
`javascript 0.25`, `typescript 0.23`, `java 0.23`, `scala 0.24`, `c 0.24`,
`cpp 0.23`, `tlaplus 1.5`, and the local `rholang-tree-sitter`.

![The links singleton constraint, before and after](diagrams/adr-043-links-constraint.svg)

### Was the runtime at risk? No — the ABI window is unchanged

A grammar's generated `parser.c` targets a language-ABI version, and
`Parser::set_language` rejects anything outside the runtime's window. Both
releases publish the same window, so no grammar could start failing at runtime:

| Constant (`include/tree_sitter/api.h`) | 0.25.10 | 0.26.11 |
|---|---|---|
| `TREE_SITTER_MIN_COMPATIBLE_LANGUAGE_VERSION` | 13 | 13 |
| `TREE_SITTER_LANGUAGE_VERSION` | 15 | 15 |

Measured ABI of every grammar pgmcp links: 14 (`clojure-orchard`, `typescript`,
`java`, `cpp`, `scala`, `tlaplus`, `metta`) or 15 (`python`, `javascript`, `c`,
`lean`, `rholang`) — all inside $`[13, 15]`$.

### The 0.25 → 0.26 Rust API delta that touches this codebase

From a full diff of the two crates' `binding_rust/lib.rs` public signatures:

| Change | Sites in pgmcp / libgrammstein / libgeiststein |
|---|---|
| `Node::child(i)` and `Node::named_child(i)`: `usize` → `u32` (while `child_count()` / `named_child_count()` still return `usize`) | one — `src/parsing/javascript.rs`, `node.child(node.child_count().saturating_sub(1))`. Every other call passes an integer literal, which infers as `u32`. |
| removed: `Parser::set_timeout_micros`, `QueryCursor::set_timeout_micros`, `timeout_micros` (superseded by `ParseOptions` + a progress callback) | none |
| removed: `Language::version()` (→ `abi_version()`) | none |
| added: `Query::new_raw`, `ParseOptions`/`QueryCursorOptions` (`reborrow`), `InputEdit::edit_point`/`edit_range`, `QueryCursor::set_containing_{byte,point}_range` | not adopted |
| unchanged: `Query`, `QueryCursor::matches`, the `StreamingIterator` re-export, `InputEdit`'s fields, `utf8_text`, `child_by_field_name`, `Parser::parse` | — |

## Decision

### 1. Prefer a maintained, `LanguageFn`-clean grammar crate (Clojure)

`tree-sitter-clojure` 0.1.0 is unmaintained — it has exactly one release — and its
`tree-sitter` pin is vestigial. `tree-sitter-clojure-orchard` is the maintained
continuation of the same sogaiu-lineage grammar
(<https://codeberg.org/grammar-orchard/tree-sitter-clojure-orchard>), built
against tree-sitter 0.26.11, with `tree-sitter-language` as its only normal
dependency. It is a **drop-in**: its node-type set is identical to the old
grammar's — 58 of 58 types, with identical `children` sets for `source`,
`list_lit`, and `sym_lit` — so every query and `kind` match in
`src/parsing/clojure.rs` and `src/code_analysis/ast_rules.rs` is unaffected, and
its distinct C symbol (`tree_sitter_clojure_orchard`) cannot collide with
anything. Aliased in `Cargo.toml` so no call site moves:

```toml
tree-sitter-clojure = { package = "tree-sitter-clojure-orchard", version = "0.2" }
```

### 2. Patch upstream where the fix belongs (Lean 4)

`tree-sitter-lean4` 0.3.0 is the only published Lean grammar, and its binding
style is the problem, not its version. Upstream (`wvhulle/tree-sitter-lean`)
**commits its generated `src/parser.c`**, so the fix is a four-line patch rather
than a vendored 45 MB blob. `/home/dylon/Workspace/f1r3fly.io/tree-sitter-lean`
carries branch `tree-sitter-language`:

```diff
-[dependencies]
-tree-sitter = "0.25"
+[dependencies]
+tree-sitter-language = "0.1"
+[dev-dependencies]
+tree-sitter = "0.26"

-extern "C" { fn tree_sitter_lean() -> Language; }
-pub fn language() -> Language { unsafe { tree_sitter_lean() } }
+extern "C" { fn tree_sitter_lean() -> *const (); }
+pub const LANGUAGE: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_lean) };
```

pgmcp depends on that directory by absolute path, exactly as it already does for
`rholang-tree-sitter`. The patch is upstreamable as-is; the dependency reverts to
the registry crate once it lands.

**One deliberate consequence, since measured to be benign.** The commit the
crates.io 0.3.0 artifact was built from (`7ab42b3`) no longer exists upstream —
the history was rewritten — so the clone necessarily tracks `main`, whose grammar
has moved on (a
`decorated_declaration` wrapper, dotted `structure`/`inductive` names, doc
comments on constructors, a `BRACE_FIELD_SEP` external token). All eight node
types the Lean backend queries — `definition`, `inductive`, `structure`,
`opaque`, `axiom`, `class_inductive`, `namespace`, `import` — still exist as
rules, and the queries match them directly rather than through a parent pattern,
so a new wrapper node cannot break them.

That reasoning was then *measured* rather than trusted (ledger §12): both
grammars were built as shared objects and pgmcp's exact symbol query was run over
the same 761-file Lean corpus with `tree-sitter query` —
**8 865 captures under each**. A paired per-file re-extraction of 58 further Lean
files likewise changed nothing (0 files lost, 0 gained). The trees do differ, and
§4 exists to make that difference *reach* the index rather than sit behind a
content hash; the extracted symbol set is unchanged.

### 3. One shared shim where upstream cannot move (MeTTa)

The canonical `MeTTa-Compiler/tree-sitter-metta` cannot be changed cheaply:
**twelve** workspace manifests depend on it (MeTTa-Compiler and five
worktree/PR clones, `rholang-language-server` and its `test_utils`,
`libgeiststein`, `libgrammstein`, `libcpg`, `pgmcp`), and each calls
`language()`. libcpg already carries a shim that recompiles the *canonical* C
sources by absolute path — no duplication of the grammar — and republishes them
as a `LanguageFn`. That shim is now **shared**: pgmcp and libgrammstein both
depend on `libcpg/vendor/tree-sitter-metta`, and it grew the canonical
`node_types` module (pure `&str` constants) so `libgeiststein` can adopt it with
a one-line change.

Sharing one shim is not incidental. `tree_sitter_metta` is a C symbol; two shim
crates would each contribute an archive defining it, and the linker would satisfy
every reference from whichever archive it pulled first — a silent, hard-to-see
coupling. One crate removes the class of hazard.

For the same reason, **libgrammstein's grammar pins are now aligned with pgmcp's**
(`python 0.25`, `javascript 0.25`, `rust 0.24`, matching libcpg). Before this ADR
the graph carried `tree-sitter-python` 0.23.6 *and* 0.25.0, plus
`tree-sitter-javascript` 0.23.1 *and* 0.25.0 — two archives each defining
`tree_sitter_python` / `tree_sitter_javascript`, with the linker silently picking
one. That pre-existing hazard is now gone: exactly one version of every grammar
crate resolves.

### 4. A staleness gate for the parser itself (`src/parsing/extraction_signature.rs`)

The symbol-extraction cron re-parses a file only when
`indexed_files.extracted_content_hash != content_hash`. That gate is
content-addressed and therefore **blind to changes in the parser**: swap a
grammar (§2!), fix a query, teach a backend a new `SymbolKind`, and every
already-extracted file keeps its stale symbols forever, because its *content*
never changed. This is the same blindness that hid the topic-model regression for
three weeks until `TOPICS_ALGO_SIGNATURE` closed it for topics (ADR-017).

Each backend language now carries a signature naming the parsing stack that
produced its symbols, persisted as JSON in
`pgmcp_metadata['symbol_extraction_signatures']` — **no migration**, the table is
a `(key text, value text)` store. Every cron pass diffs the stored map against
the code's:

```math
S \;=\; \{\,\ell \in L \;:\; \sigma_{\text{stored}}(\ell) \neq \sigma_{\text{code}}(\ell)\,\}
```

where $`L`$ is the backend-language set and an absent stored entry reads as
`BOOTSTRAP_SIGNATURE` (`"v1"`) — every row that predates the mechanism *was*
produced by the pre-signature stack, and that state is defined to be `v1`. For
$`S \neq \emptyset`$ the cron invalidates, in one transaction:

1. `extracted_content_hash = NULL` for those languages' files — defeats the
   incremental skip, which would otherwise skip all of them (the grammar changed,
   the files did not);
2. the `symbol_extraction_last_run:<project_id>` watermark of every project
   holding such a file — Phase A filters on `modified_at > watermark`, so without
   this an unchanged file below the watermark is never even listed (its
   self-healing arm covers only `content_recoverable_from_disk` rows);
3. the new signature map, stamped in the *same* transaction so a crash retries
   the whole thing. A pass that stamped without invalidating would strand stale
   symbols permanently.

![The staleness gate in one extraction pass](diagrams/adr-043-extraction-signature-flow.svg)

Only `lean` moves (`v1` → `v2`) in this ADR. Clojure does **not**: the node-type
set is provably identical, so re-parsing the 318 indexed `.cljs`/`.clj` files would buy
nothing. Neither does anything else: a core upgrade inside one ABI window parses
identically. The cost of an invalidation is exactly the re-parse it needs — for
`lean`, the 3 229 indexed `.lean` files (56 666 stored symbols).

#### The same gate for the CPG cache (migration `v82`)

`cpg_cache` (v79, ADR-039) has the identical shape of bug, and this migration
tripped it: cache validity was keyed on `content_sha` alone, while libcpg v0.1.1
bumped `tree-sitter-rust` 0.23 → 0.24. Every cached blob was therefore the output
of a grammar pgmcp no longer links, and — the source bytes being unchanged —
would have been served indefinitely.

`v82` adds `cpg_cache.builder_sig`, and `CpgService::get` now requires both the
hash *and* `cpg::cache::CPG_BUILDER_SIGNATURE`
to match. The current descriptive value includes libcpg, petgraph, the cache-v2
and CPV1 wire identities, tree-sitter, enabled language frontends, and resolved
call/DFG semantics. The column is deliberately
nullable: `NULL` is the honest "unknown builder" marker for pre-v82 rows, and it
can never equal the current signature, so the cache invalidates exactly once and
re-warms lazily on tool use — v79's build-on-demand trade is untouched. Bump the
constant whenever libcpg, its grammar, or `src/cpg/build.rs` changes.

The general lesson, stated once: **a content-addressed cache is only sound while
the function is fixed.** Both gates encode the same rule — key on the input *and*
the identity of the code that transformed it.

### 5. Grammar-crate admission policy (the rule that keeps this from recurring)

Recorded in `Cargo.toml` beside the `tree-sitter` pin, because that is where the
next person adds a grammar:

> Only add a grammar crate that publishes `pub const LANGUAGE: LanguageFn` from
> `tree-sitter-language` and keeps `tree-sitter` out of its **normal**
> dependencies (a dev-dependency is fine). A crate with a normal `tree-sitter`
> dependency pins the whole graph to its version and must be shimmed. Verify with
> `cargo tree -i tree-sitter` before adding one.

Corollaries, both now enforced by comments at the point of change: grammar
versions shared with libcpg/libgrammstein move together, and a new backend
language must declare an extraction signature (a test fails otherwise).

## Alternatives considered

| Alternative | Why rejected |
|---|---|
| Hold pgmcp at tree-sitter 0.25 | The `links` rule is graph-global, so this just relocates the conflict to libcpg and forfeits the CPG substrate (ADR-039). |
| Patch the canonical MeTTa grammar crate to `LanguageFn` | Twelve consumers call `language()`, including MeTTaTron, which pins tree-sitter 0.25 itself. The blast radius dwarfs the fix. |
| Vendor Lean's 45 MB `parser.c` into pgmcp | ≈2.5 MB compressed in git history, forever, per regeneration — for a file upstream already commits. |
| Regenerate Lean's parser at build time from `grammar.js` (40 KB) with the `tree-sitter` CLI | Adds a host-tool requirement to every pgmcp build (and to `verify.sh`) to avoid a blob that need not exist at all in the chosen approach. |
| Drop the Lean grammar for a regex backend, as Coq uses | A capability regression across 3 229 indexed `.lean` files. |
| Vendor a patched copy of `tree-sitter-clojure` 0.1.0 | Keeps an unmaintained grammar and adds a vendored `parser.c`, when a maintained node-type-identical crate exists. |
| One MeTTa shim per repo (libcpg's pattern, copied) | Two archives defining `tree_sitter_metta`; the linker silently picks one. |
| A one-off `UPDATE … SET extracted_content_hash = NULL WHERE language = 'lean'` instead of §4 | Fixes this instance and leaves the whole class open: the *next* grammar change is silently stale again. |
| Folding the builder signature into `cpg_cache.content_sha` (`"<sha>:<sig>"`, no migration) | Saves a column by overloading one whose name then lies; an explicit nullable `builder_sig` is self-documenting and gives the "unknown builder" state a truthful representation. |
| `TRUNCATE cpg_cache` once instead of `v82` | Same instance-vs-class objection: the next libcpg bump silently serves stale graphs again. |

## Consequences

- `cargo update` resolves; the lock carries exactly one `tree-sitter` (0.26.11)
  and exactly one version of every grammar crate.
- One migration, `v82` (`cpg_cache.builder_sig`), applied at daemon boot. The
  symbol-extraction gate needs none — `pgmcp_metadata` is a key/value store.
- Two one-time re-derivations on the next run, both bounded and lazy: `lean`
  symbol extraction (3 226 already-extracted files, on the next cron pass) and the CPG cache (on
  next tool use per file).
- Three repositories move in lockstep and must stay that way: `pgmcp`,
  `libgrammstein`, `libcpg` (the shim). Their `tree-sitter` pins and shared
  grammar versions are now documented as a single decision in each manifest.
- **`libgeiststein` is deliberately left on tree-sitter 0.25** — decided
  2026-07-24: *"if pgmcp does not depend on libgeiststein then leave it alone for
  now."* It is not in pgmcp's dependency graph, so pgmcp is unaffected; what it
  loses is the ability to build its optional `libgrammstein` integration feature
  together with any tree-sitter frontend, because libgrammstein now links 0.26
  while libgeiststein pins 0.25.

  The reason this is *upstream-blocked* rather than merely deferred: most of its
  repair is mechanical (0.26, the shared MeTTa shim,
  `codebook-tree-sitter-latex` ≥ 0.6.1 — 0.6.0 pinned `tree-sitter 0.25.10`
  while 0.6.1 moved to `tree-sitter-language` — and one `LANGUAGE.into()`), but
  its `rholang` frontend depends on `rholang-parser`, which pins
  `tree-sitter = "0.25.10"` through the `rholang-rs` workspace. Roughly 25
  manifests across `~/Workspace/f1r3fly.io` pin tree-sitter 0.25.x (the
  `f1r3node*` rholang crates at 0.25.8, the `rholang-rs` family at
  0.25.9/0.25.10, `rholang-language-server` at 0.25), so moving `rholang-rs` is
  its own deliberate migration — and `CLAUDE.md` puts `rholang-rs` off-limits
  without an explicit request. **Whoever revisits this starts there**, not in
  libgeiststein.
- MCP logging (`enable_logging`, `notify_logging_message`) is deprecated upstream
  by SEP-2577 and now carries a scoped `#[allow(deprecated)]` at both sites with
  the removal trigger recorded, rather than silently dropping a working feature.
  This surfaced only because the lock sweep bumped `rmcp`.

## Verification

Bottom-up, then the contract:

```bash
# 1. each patched crate on its own
cd ~/Workspace/f1r3fly.io/tree-sitter-lean          && cargo test      # 2 passed
cd ~/Workspace/f1r3fly.io/libcpg/vendor/tree-sitter-metta && cargo test # 2 passed (incl. node_types drift guard)
cd ~/Workspace/f1r3fly.io/libgrammstein && \
  cargo test --features "code,code-python,code-rust,code-javascript,code-rholang,code-metta"  # 315 passed

# 2. pgmcp — resolution, then the parsing backends the swaps touch
cd ~/Workspace/f1r3fly.io/pgmcp
cargo update
python3 - <<'PY'   # exactly one tree-sitter, one version per grammar
import re; txt=open('Cargo.lock').read()
print([ (m.group(1), m.group(2)) for b in txt.split('[[package]]')
        for m in [re.search(r'name = "(tree-sitter[a-z0-9-]*)"\nversion = "(.*?)"', b)] if m ])
PY
cargo nextest run --release --bin pgmcp \
    parsing::clojure parsing::lean parsing::metta parsing::javascript \
    extraction_signature symbol_extraction cpg::cache

# 3. the contract, once
CARGO_BUILD_JOBS=6 ./scripts/verify.sh
```

Post-deploy (`systemctl --user restart pgmcp`), both gates are observable: the
first symbol-extraction pass logs `languages = ["lean: v1 → v2"]` with
`files_invalidated` / `watermarks_cleared`; `cron_history` plus `file_info` on a
known `.lean` / `.cljs` / `.metta` file confirm symbol counts do not regress; and
`SELECT builder_sig, count(*) FROM cpg_cache GROUP BY 1` shows rows migrating from
`NULL` to the current signature as `program_slice` / `data_flow_query` /
`structural_pattern_search` re-warm them.

## References

- Cargo Reference — [the `links` manifest key](https://doc.rust-lang.org/cargo/reference/build-scripts.html#the-links-manifest-key) and [resolver `links` handling](https://doc.rust-lang.org/cargo/reference/resolver.html#links).
- `tree-sitter-language` — the version-decoupling ABI shim: <https://docs.rs/tree-sitter-language>.
- tree-sitter language-ABI window: `include/tree_sitter/api.h`, `TREE_SITTER_{MIN_COMPATIBLE_,}LANGUAGE_VERSION`.
- `tree-sitter-clojure-orchard`: <https://codeberg.org/grammar-orchard/tree-sitter-clojure-orchard>.
- `wvhulle/tree-sitter-lean`: <https://github.com/wvhulle/tree-sitter-lean>.
- MCP SEP-2577 (logging deprecation): <https://github.com/modelcontextprotocol/modelcontextprotocol/pull/2577>.
- libcpg `b264d94` — the upstream migration this ADR follows, including the
  `named_child((count - 1) as u32)` fix mirrored here.
- Ledger: `docs/scientific-ledger/tree-sitter-026-links-resolution-2026-07-24.md`.
