# ADR-045: Replaceable semantic-analysis fact plane

Status: accepted

## Context

pgmcp already has Graph RAG, ontology catalogs, parser symbols, conservative
references, and libcpg structural analysis. Those facilities answer discovery
and retrieval questions well, but they do not represent a compiler-specific
identity, a build/cfg profile, an exact call site, an ownership operation, or a
complete replaceable analysis generation. Treating compiler facts as ordinary
ontology assertions would let deleted edges survive and would conflate two
unrelated same-named methods.

## Decision

Add a language-neutral fact model (`semantic_symbols`, `semantic_edges`, and
`analysis_findings`) inside whole-generation `semantic_snapshots`. A refresh
builds new snapshots, persists every fact, and publishes every language/profile
produced by the run in one transaction. Readers therefore see either the prior
complete generation or the new complete generation, never a partial profile
mixture. The prior snapshots are superseded rather than patched, and their
artifact links are deactivated in the same transaction. This is the
stale-symbol/stale-edge deletion contract. An empty successful generation is
also publishable: it retires vanished languages and the Rust profiles owned by
that request. A filtered Rust refresh does not retire unrequested profiles.
Project `last_scanned_at` participates in freshness checks, so a scan containing
only deletions invalidates the prior facts even when no surviving file has a
newer `indexed_at`. PostgreSQL is also the durable request queue: runs
interrupted by a daemon restart are returned to `queued`, their unpublished
partial snapshots are deleted transactionally, and their original run/task IDs
are rehydrated by a background dispatcher after `SystemContext` is available.
The dispatcher polls immediately and then every five seconds, so transient
database/claim failures recover without blocking the listener or requiring a
restart. Workers claim rows atomically before waiting on the generation lock;
duplicate dispatch is inert, and a caught worker panic durably fails the run
instead of leaving it stuck in `running`.

Rust has the richest backend. Safe mode uses `syn` source facts and deliberately
leaves dynamic dispatch unresolved. A project may opt into `trusted` mode in
`.pgmcp.toml`; pgmcp then invokes rust-analyzer's SCIP exporter with a bounded
timeout and bounded compiler/SCIP output, joins stable SCIP monikers and exact
callee occurrences back to `syn` ranges, and removes definitions disabled in
that compiler profile. Because SCIP identifies generated types but does not
carry their expanded field types, trusted mode also runs bounded `cargo-expand`
over every workspace target. Expanded fields are joined back to the SCIP owner
and source macro/attribute invocation; expanded text remains ephemeral evidence.
Both sidecars run offline with a locked dependency graph, and trusted refresh
fails closed if either extraction fails. It never silently publishes lexical
facts as compiler-resolved. Profiles are explicit; the defaults are `default`
and `all-features`. Safe-mode profile snapshots are conservative source unions
and say so in coverage because safe mode does not execute Cargo's cfg evaluator.
Other languages derive stable semantic identities from pgmcp parser symbols
and use the conservative resolver, with limitations recorded in coverage.

The fact plane supports:

1. typed interprocedural SCCs;
2. recursive ownership and generated drop/derive paths;
3. stack-risk classification and witness paths;
4. derive/macro generator provenance;
5. traversal complexity, live-frontier, and measured RSS/allocation slopes;
6. PathMap/EPathMap representation escapes;
7. behavioral-equivalence harness generation;
8. consensus-sensitive reachability; and
9. read-only campaign/stale-artifact audits.

Every finding carries confidence, rationale, source repair location, witness,
profile, and evidence. Analyses never edit source and never transition tracker
items.

Behavioral harness generation validates that both Rust signatures are the same
monomorphic callable shape. Primitive inputs receive complete generated
domains; structured inputs require explicit shallow cases, a proptest strategy,
and a deep case. The tool rejects an incomplete domain instead of emitting
undefined generators. Campaign audit closes the tracker hierarchy/relation
graph and joins it to commits, anchors, progress, verification evidence,
experiments, active findings, indexed tests, and a retired-API catalog.

## Graph RAG and ontology relationship

This is new functionality beneath the existing graph/ontology facilities, not
a replacement for them. Dense compiler facts remain in the snapshot tables.
Only active, non-informational findings with confidence at least 0.8 are
projected into `memory_unified_nodes`, with `found_in` project edges and
`concerns` edges to canonical parser symbols. This makes actionable results
retrievable without duplicating every compiler edge in the shared Graph RAG
materialization. Ontologies may classify projected findings, but do not own the
facts' lifecycle. As with the rest of the unified Graph RAG materialization,
projection becomes visible on `memory-graph-refresh`; direct semantic queries
read the active fact generation immediately.

## Trust and provenance

External build/compiler execution requires per-project opt-in. A tool request
may downgrade but cannot upgrade the configured execution mode. Trusted mode
requires `cargo`, `cargo-expand`, rust-analyzer, a `Cargo.lock`, and locally
available dependencies; it uses offline/locked commands and an ephemeral target
directory. Generated output is evidence, never the source of truth: findings
cite the derive, attribute, or macro invocation as the smallest repair location.
Campaign and equivalence tools are read-only/scaffold-only.

## Operational API

`analysis_refresh` creates a durable run and returns immediately; status and
cancellation are available through MCP and REST. `analyze_code` accepts the new
analysis names and reads only active snapshot findings. Experiment samples may
carry per-sample JSON dimensions such as `input_depth` and `input_nodes`, which
allows the analysis to compare RSS/allocation slopes between benchmark arms.
