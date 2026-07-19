//! Interprocedural taint via function summaries (graph-roadmap Phase 3.4).
//!
//! Bounded IFDS-style (Reps, Horwitz & Sagiv, "Precise Interprocedural Dataflow
//! Analysis via Graph Reachability", POPL 1995): each user function gets a
//! param→sink **summary** computed by intraprocedural reachability. A caller
//! then consults a callee's summary at each call site — if a tainted argument
//! lands on a parameter the callee routes to a sink, the
//! `source → … → arg → callee-sink` flow is reported even though it crosses the
//! function boundary, which the intraprocedural engine (Phase 2.1) cannot see.
//!
//! Scope: **within-file** — the function set returned by one
//! `extract_dataflow` call (helpers in the same module, the dominant taint-
//! laundering pattern). Reverse-topological ordering isn't needed for
//! param→sink (a callee's summary is purely intra to the callee), so this is a
//! single pass: summarize every function, then scan each caller's tainted
//! arguments against callee summaries. Cross-file propagation over the
//! materialized call graph is the natural extension.
//!
//! # P7c — whole-project interprocedural taint (this module's extension)
//!
//! [`summarize`] (CPG-based, SSA-grade) and [`analyze_project`] realize that
//! cross-file extension over P7b's `CpgService` and P7a's resolved call graph.
//! `summarize` reads taint through libcpg's `reaching_definitions` /
//! `uses_of_definition` def-use edges — *not* the heuristic `flow_edges` — and
//! materializes each function's IDE *jump function* as a [`TaintSummary`]
//! (param→sink, param→return, source→return). [`analyze_project`] runs a
//! reverse-topological, SCC-condensed worklist over the call graph, applying
//! callee summaries at call sites (the IFDS *summary edges*); external/opaque
//! callees get the configurable [`crate::code_analysis::taint_spec::TaintSpec`]
//! model. References: Reps–Horwitz–Sagiv (IFDS, POPL'95,
//! <https://doi.org/10.1145/199448.199462>), Sagiv–Reps–Horwitz (IDE, TCS'96,
//! <https://doi.org/10.1016/0304-3975(96)00072-2>).
//!
//! **Parsed-code caveat.** libcpg's `DfgExtractor` currently emits def-use edges
//! only for uses that are themselves CFG nodes, so a *parsed* Rust function's
//! nested-expression uses carry no edge yet (see `crate::cpg` `test_support`).
//! The interprocedural logic is therefore exercised in tests against **hand-built
//! CPGs** carrying genuine def-use edges, and sharpens automatically once the
//! libcpg DFG enrichment lands. The legacy `flow_edges` summarizer is retained as
//! [`summarize_local`], backing the within-file `scope="file"` fast path.

use std::collections::{HashMap, HashSet, VecDeque};

use libcpg::{CpgNodeKind, NodeId};
use petgraph::graph::{DiGraph, NodeIndex};
use rmcp::ErrorData as McpError;
use sqlx::PgPool;

use crate::code_analysis::taint_spec::{self, ExternalTaintModel, TaintSpec};
use crate::cpg::{Cpg, CpgService, anchor};
use crate::db::queries::list_function_nodes_with_ranges_for_project;
use crate::mcp::tools::sema_helpers::edges::resolved_call_edges;
use crate::parsing::dataflow::{FlowNode, FunctionDataflow};

/// Per-function summary: for each parameter (by positional index), the sink kind
/// its value can reach inside the function, if any.
#[derive(Debug, Clone, Default)]
pub struct FunctionSummary {
    pub param_sink: Vec<Option<String>>,
}

/// An interprocedural taint finding: a source in `caller` flows to an argument
/// that `callee` routes to a sink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterprocFinding {
    pub caller: String,
    pub source_kind: String,
    pub source_line: u32,
    pub call_line: u32,
    pub callee: String,
    pub param_index: usize,
    pub sink_kind: String,
}

/// Forward adjacency over a function's def-use flow edges.
fn adjacency(df: &FunctionDataflow) -> HashMap<FlowNode, Vec<FlowNode>> {
    let mut adj: HashMap<FlowNode, Vec<FlowNode>> = HashMap::with_capacity(df.flow_edges.len());
    for &(a, b) in &df.flow_edges {
        adj.entry(a).or_default().push(b);
    }
    adj
}

/// Nodes reachable from `start` over the flow edges, not propagating *through* a
/// sanitized node. `start` itself is included unless it is sanitized.
fn reachable(
    start: FlowNode,
    adj: &HashMap<FlowNode, Vec<FlowNode>>,
    sanitized: &HashSet<FlowNode>,
) -> HashSet<FlowNode> {
    let mut seen: HashSet<FlowNode> = HashSet::new();
    if sanitized.contains(&start) {
        return seen;
    }
    seen.insert(start);
    let mut q: VecDeque<FlowNode> = VecDeque::new();
    q.push_back(start);
    while let Some(u) = q.pop_front() {
        for &w in adj.get(&u).map(|v| v.as_slice()).unwrap_or(&[]) {
            if sanitized.contains(&w) || !seen.insert(w) {
                continue;
            }
            q.push_back(w);
        }
    }
    seen
}

/// Compute a function's param→sink summary: for each parameter, does its value
/// reach any sink argument (without crossing a sanitizer)?
///
/// **Legacy within-file summarizer** (renamed from `summarize` for P7c). Operates
/// on the heuristic `flow_edges` IR (`crate::parsing::dataflow`). The CPG-based
/// [`summarize`] (SSA-grade def-use) supersedes it for whole-project scope; this
/// one still backs [`analyze_file`] (the `scope="file"` fast path). Not deleted —
/// disable-by-deletion is forbidden (CLAUDE.md).
pub fn summarize_local(df: &FunctionDataflow) -> FunctionSummary {
    let mut param_sink = vec![None; df.params.len()];
    if df.params.is_empty() || df.sinks.is_empty() {
        return FunctionSummary { param_sink };
    }
    let sanitized: HashSet<FlowNode> = df.sanitized.iter().copied().collect();
    let adj = adjacency(df);
    // (sink-arg node, sink kind) pairs.
    let sink_args: Vec<(FlowNode, &str)> = df
        .sinks
        .iter()
        .flat_map(|s| s.args.iter().map(move |a| (*a, s.kind.as_str())))
        .collect();

    for (i, &p) in df.params.iter().enumerate() {
        let reach = reachable(p, &adj, &sanitized);
        if reach.is_empty() {
            continue;
        }
        for (arg, kind) in &sink_args {
            if reach.contains(arg) {
                param_sink[i] = Some((*kind).to_string());
                break;
            }
        }
    }
    FunctionSummary { param_sink }
}

/// Analyze a file's functions interprocedurally. Returns findings where a
/// source-tainted argument in some caller reaches a sink inside a called
/// (same-file) function via that callee's summary.
pub fn analyze_file(functions: &[FunctionDataflow]) -> Vec<InterprocFinding> {
    if functions.len() < 2 {
        // A single function has no intra-file callee to summarize against.
        // (Self-recursion is rare and the intra pass already covers in-body sinks.)
        return Vec::new();
    }
    // 1. Summarize every function by name. On duplicate names (overloads in
    //    different impls), keep the one with the most informative summary.
    let mut summaries: HashMap<&str, FunctionSummary> = HashMap::with_capacity(functions.len());
    for f in functions {
        let s = summarize_local(f);
        let informative = s.param_sink.iter().filter(|x| x.is_some()).count();
        match summaries.get(f.function.as_str()) {
            Some(prev) if prev.param_sink.iter().filter(|x| x.is_some()).count() >= informative => {
            }
            _ => {
                summaries.insert(f.function.as_str(), s);
            }
        }
    }

    let mut findings: Vec<InterprocFinding> = Vec::new();
    let mut seen: HashSet<(String, u32, usize)> = HashSet::new();

    // 2. For each caller, taint from its sources, then test call-site args
    //    against callee summaries.
    for caller in functions {
        if caller.sources.is_empty() || caller.calls.is_empty() {
            continue;
        }
        let sanitized: HashSet<FlowNode> = caller.sanitized.iter().copied().collect();
        let adj = adjacency(caller);

        // Union of nodes reachable from each source; remember the originating
        // source (kind, line) of each tainted node for the witness.
        let mut tainted: HashSet<FlowNode> = HashSet::new();
        let mut origin: HashMap<FlowNode, (String, u32)> = HashMap::new();
        for s in &caller.sources {
            for n in reachable(s.node, &adj, &sanitized) {
                if tainted.insert(n) {
                    origin.insert(n, (s.kind.clone(), s.line));
                }
            }
        }
        if tainted.is_empty() {
            continue;
        }

        for call in &caller.calls {
            let Some(summary) = summaries.get(call.callee.as_str()) else {
                continue;
            };
            for (i, &arg) in call.arg_nodes.iter().enumerate() {
                if !tainted.contains(&arg) {
                    continue;
                }
                let Some(Some(sink_kind)) = summary.param_sink.get(i) else {
                    continue;
                };
                let key = (caller.function.clone(), call.line, i);
                if !seen.insert(key) {
                    continue;
                }
                let (source_kind, source_line) = origin.get(&arg).cloned().unwrap_or_default();
                findings.push(InterprocFinding {
                    caller: caller.function.clone(),
                    source_kind,
                    source_line,
                    call_line: call.line,
                    callee: call.callee.clone(),
                    param_index: i,
                    sink_kind: sink_kind.clone(),
                });
            }
        }
    }
    findings
}

// ============================================================================
// P7c — whole-project interprocedural taint (IFDS/IDE) over the CPG
// ============================================================================
//
// The fact domain, lattice, transfer functions and worklist are documented in
// the P7c design (`§3`-`§5`); the code below is that design's literate body.

/// Closed source vocabulary (mirrors `taint_spec::source_kind`'s `&str`
/// categories; a `Copy` enum keeps taint facts hashable & summaries compact).
/// The `&str` ⇄ enum table is golden-tested in `taint_spec` (ADR-003 idiom).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SourceKind {
    Env,
    Argv,
    Stdin,
    Request,
}

impl SourceKind {
    /// The closed set, for golden tests and iteration.
    pub const ALL: [SourceKind; 4] = [
        SourceKind::Env,
        SourceKind::Argv,
        SourceKind::Stdin,
        SourceKind::Request,
    ];

    /// The `taint_spec::source_kind` category string for this kind.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Env => "env",
            SourceKind::Argv => "argv",
            SourceKind::Stdin => "stdin",
            SourceKind::Request => "request",
        }
    }

    /// Parse a `taint_spec::source_kind` category string back into a kind.
    pub fn from_category(cat: &str) -> Option<Self> {
        match cat {
            "env" => Some(SourceKind::Env),
            "argv" => Some(SourceKind::Argv),
            "stdin" => Some(SourceKind::Stdin),
            "request" => Some(SourceKind::Request),
            _ => None,
        }
    }
}

/// Closed sink vocabulary (mirrors `taint_spec::sink_kind`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SinkKind {
    Command,
    Sql,
    Eval,
    Deserialize,
    Path,
}

impl SinkKind {
    /// The closed set, for golden tests and iteration.
    pub const ALL: [SinkKind; 5] = [
        SinkKind::Command,
        SinkKind::Sql,
        SinkKind::Eval,
        SinkKind::Deserialize,
        SinkKind::Path,
    ];

    /// The `taint_spec::sink_kind` category string for this kind.
    pub fn as_str(self) -> &'static str {
        match self {
            SinkKind::Command => "command",
            SinkKind::Sql => "sql",
            SinkKind::Eval => "eval",
            SinkKind::Deserialize => "deserialize",
            SinkKind::Path => "path",
        }
    }

    /// Parse a `taint_spec::sink_kind` category string back into a kind.
    pub fn from_category(cat: &str) -> Option<Self> {
        match cat {
            "command" => Some(SinkKind::Command),
            "sql" => Some(SinkKind::Sql),
            "eval" => Some(SinkKind::Eval),
            "deserialize" => Some(SinkKind::Deserialize),
            "path" => Some(SinkKind::Path),
            _ => None,
        }
    }
}

/// A taint token flowing through one procedure (a fact `d ∈ D_f`, design §3.2).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TaintToken {
    /// Positional parameter `i` (self skipped, matching the backend).
    Param(u16),
    /// A value produced by an in-body source of kind `s`.
    Ambient(SourceKind),
}

/// An intraprocedural source→sink flow found while summarizing (an `Ambient`
/// token reached a sink inside the same function).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AmbientFinding {
    pub source: SourceKind,
    pub source_line: u32,
    pub sink: SinkKind,
    pub sink_line: u32,
}

/// Where (callee-locally) a parameter's taint reaches a sink kind — witness
/// metadata carried alongside `param_sinks` so a cross-file finding can render a
/// real `sink_line`. `via_callee` marks a forwarded (transitive) reach, whose
/// line is the forwarding call site rather than a direct sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParamSinkSite {
    pub param: u16,
    pub sink: SinkKind,
    pub sink_line: u32,
    pub via_callee: bool,
}

/// The IDE *jump function* of a procedure, materialized as compact relations
/// (design §3.4) — the whole-project generalization of [`FunctionSummary`].
#[derive(Clone, Debug, Default)]
pub struct TaintSummary {
    pub param_count: u16,
    /// `param_sinks[i]` = sink kinds a tainted value on parameter `i` reaches
    /// inside `f` (flow-sensitive, sanitizer-killed).
    pub param_sinks: Vec<HashSet<SinkKind>>,
    /// Bit `i` set ⟺ parameter `i`'s taint reaches `f`'s return value.
    pub param_to_return: u64,
    /// Source kinds that reach `f`'s return value ⟺ `f` behaves as a source.
    pub return_sources: HashSet<SourceKind>,
    /// Intraprocedural source→sink flows found while summarizing.
    pub ambient_findings: Vec<AmbientFinding>,
    /// Witness sites for `param_sinks` (callee-local sink lines).
    pub param_sink_sites: Vec<ParamSinkSite>,
}

impl TaintSummary {
    /// Records that parameter `i` reaches sink kind `k` at callee-local `line`.
    fn add_param_sink(&mut self, i: u16, k: SinkKind, line: u32, via_callee: bool) {
        let idx = i as usize;
        if idx >= self.param_sinks.len() {
            self.param_sinks.resize(idx + 1, HashSet::new());
        }
        self.param_sinks[idx].insert(k);
        if self.param_count <= i {
            self.param_count = i + 1;
        }
        if !self
            .param_sink_sites
            .iter()
            .any(|s| s.param == i && s.sink == k)
        {
            self.param_sink_sites.push(ParamSinkSite {
                param: i,
                sink: k,
                sink_line: line,
                via_callee,
            });
        }
    }

    /// The recorded callee-local line at which parameter `j` reaches sink `k`.
    fn param_sink_line(&self, j: usize, k: SinkKind) -> Option<u32> {
        self.param_sink_sites
            .iter()
            .find(|s| s.param as usize == j && s.sink == k)
            .map(|s| s.sink_line)
    }

    /// `true` when `self ⊒ other` on the lattice-relevant fields (design §3.3) —
    /// the "no new information" test that drives the SCC fixpoint's termination.
    fn subsumes(&self, other: &TaintSummary) -> bool {
        if (self.param_to_return & other.param_to_return) != other.param_to_return {
            return false;
        }
        if !other
            .return_sources
            .iter()
            .all(|s| self.return_sources.contains(s))
        {
            return false;
        }
        for (i, os) in other.param_sinks.iter().enumerate() {
            match self.param_sinks.get(i) {
                Some(ss) => {
                    if !os.iter().all(|k| ss.contains(k)) {
                        return false;
                    }
                }
                None => {
                    if !os.is_empty() {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Lattice join `⊔` = union over every field (a may-analysis, design §3.3).
    fn join(&mut self, other: &TaintSummary) {
        self.param_count = self.param_count.max(other.param_count);
        if self.param_sinks.len() < other.param_sinks.len() {
            self.param_sinks
                .resize(other.param_sinks.len(), HashSet::new());
        }
        for (i, os) in other.param_sinks.iter().enumerate() {
            self.param_sinks[i].extend(os.iter().copied());
        }
        self.param_to_return |= other.param_to_return;
        self.return_sources
            .extend(other.return_sources.iter().copied());
        for site in &other.param_sink_sites {
            if !self
                .param_sink_sites
                .iter()
                .any(|s| s.param == site.param && s.sink == site.sink)
            {
                self.param_sink_sites.push(site.clone());
            }
        }
        for af in &other.ambient_findings {
            if !self.ambient_findings.contains(af) {
                self.ambient_findings.push(af.clone());
            }
        }
    }
}

/// Resolution of a CPG `Call` node to its callee (design §5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalleeResolution {
    /// A resolved in-project function symbol (its summary is consulted).
    Resolved(i64),
    /// A known external/opaque callee (modeled by [`TaintSpec::external_model`]).
    External(String),
    /// No matching call edge — opaque; also modeled by name.
    Unresolved(String),
}

/// The context a [`summarize`] pass consults: already-computed callee summaries
/// (reverse-topo filled), the CPG-call-node→callee resolver, and the taint spec.
pub struct SummaryCtx<'a> {
    pub summaries: &'a HashMap<i64, TaintSummary>,
    pub resolve: &'a dyn Fn(NodeId) -> CalleeResolution,
    pub spec: &'a TaintSpec,
}

/// One function ready to be summarized: its CPG, entry node, identity, and the
/// per-call-site callee resolution. The DB-free unit of [`analyze_units`] — the
/// core of [`analyze_project`] that unit tests drive against hand-built CPGs.
pub struct FunctionUnit<'a> {
    pub symbol_id: i64,
    pub name: String,
    pub file: String,
    pub project: Option<i32>,
    pub cpg: &'a Cpg,
    pub function: NodeId,
    /// CPG `Call` node → resolved callee (built from the resolved call edges).
    pub resolution: HashMap<NodeId, CalleeResolution>,
}

/// A single interprocedural taint finding — a concrete source in `caller` flows
/// through a call to `callee`'s parameter that routes to a sink (design §5.5).
#[derive(Clone, Debug)]
pub struct InterprocTaintFinding {
    pub caller_symbol_id: i64,
    pub caller: String,
    pub caller_file: String,
    pub source_kind: String,
    pub source_line: u32,
    pub call_line: u32,
    /// `-1` when the callee is external/opaque (no in-project symbol).
    pub callee_symbol_id: i64,
    pub callee: String,
    pub callee_file: String,
    /// `Some(pid)` iff the callee is in another indexed project (ADR-031).
    pub callee_project: Option<i32>,
    pub param_index: usize,
    pub sink_kind: String,
    pub sink_line: u32,
    /// `caller → callee` witness (one hop per finding; a multi-hop chain surfaces
    /// as a sequence of single-hop findings, one per resolved call edge).
    pub witness: Vec<CallHop>,
}

/// One hop of an interprocedural taint witness.
#[derive(Clone, Debug)]
pub struct CallHop {
    pub symbol: String,
    pub file: String,
    pub line: u32,
}

/// An interproc finding as emitted *inside* a summarization pass, keyed by
/// symbol ids; `analyze_units` resolves the callee's file/project.
struct RawInterprocHit {
    source: SourceKind,
    source_line: u32,
    call_line: u32,
    callee_sym: Option<i64>,
    callee_name: String,
    param_index: usize,
    sink_kind: SinkKind,
    sink_line: u32,
}

/// Node → live taint fact set — the exploded-supergraph column, materialized.
type TokenEnv = HashMap<NodeId, HashSet<TaintToken>>;

// ---- small CPG accessors (best-effort on parsed code; exact on hand-built) --

#[inline]
fn is_kind(cpg: &Cpg, n: NodeId, pred: impl Fn(&CpgNodeKind) -> bool) -> bool {
    cpg.graph.node(n).map(|x| pred(&x.kind)).unwrap_or(false)
}

fn node_line(cpg: &Cpg, n: NodeId) -> u32 {
    anchor::node_line_col(cpg, n).map(|(l, _)| l).unwrap_or(0)
}

/// The argument nodes of a `Call` — its AST children minus the callee `target`.
fn ast_arguments(cpg: &Cpg, call: NodeId) -> Vec<NodeId> {
    let target = match cpg.graph.node(call).map(|n| &n.kind) {
        Some(CpgNodeKind::Call { target, .. }) => *target,
        _ => None,
    };
    cpg.graph
        .ast_children(call)
        .into_iter()
        .filter(|&c| Some(c) != target)
        .collect()
}

/// Best-effort callee path string for classification (`taint_spec`). Exact on
/// hand-built CPGs (target is a single `Identifier` carrying the full path);
/// reconstructs `recv::member` from a `MemberAccess` chain on parsed code.
fn callee_name(cpg: &Cpg, call: NodeId) -> Option<String> {
    if let Some(CpgNodeKind::Call {
        target: Some(t), ..
    }) = cpg.graph.node(call).map(|n| &n.kind)
        && cpg.graph.node(*t).is_some()
    {
        return Some(reconstruct_path(cpg, *t));
    }
    for ch in cpg.graph.ast_children(call) {
        if is_kind(cpg, ch, |k| {
            matches!(
                k,
                CpgNodeKind::Identifier { .. } | CpgNodeKind::MemberAccess { .. }
            )
        }) {
            return cpg
                .graph
                .node(ch)
                .and_then(|n| n.name())
                .map(str::to_string);
        }
    }
    None
}

fn reconstruct_path(cpg: &Cpg, t: NodeId) -> String {
    match cpg.graph.node(t).map(|n| &n.kind) {
        Some(CpgNodeKind::Identifier { name, .. }) => name.to_string(),
        Some(CpgNodeKind::MemberAccess { member }) => match cpg.graph.ast_children(t).first() {
            Some(&recv) => format!("{}::{}", reconstruct_path(cpg, recv), member),
            None => member.to_string(),
        },
        _ => cpg
            .graph
            .node(t)
            .and_then(|n| n.name())
            .unwrap_or("")
            .to_string(),
    }
}

/// Nodes contributing to `f`'s return value: explicit `Return` operands + the
/// body block's tail expression (design rule (R)).
fn return_value_nodes(cpg: &Cpg, f: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let value_like = |cpg: &Cpg, n: NodeId| {
        is_kind(cpg, n, |k| {
            matches!(k, CpgNodeKind::Identifier { .. } | CpgNodeKind::Call { .. })
        })
    };
    for d in cpg.graph.ast_descendants(f) {
        if is_kind(cpg, d, |k| matches!(k, CpgNodeKind::Return)) {
            for x in cpg.graph.ast_descendants(d) {
                if value_like(cpg, x) {
                    out.push(x);
                }
            }
        }
    }
    if let Some(block) = cpg
        .graph
        .ast_children(f)
        .into_iter()
        .find(|&c| is_kind(cpg, c, |k| matches!(k, CpgNodeKind::Block { .. })))
        && let Some(&tail) = cpg.graph.ast_children(block).last()
        && value_like(cpg, tail)
    {
        out.push(tail);
    }
    out
}

/// Classification of a call by its callee name (design §4, `CALL_OUT`). Order —
/// sanitizer, source, sink, then resolve — matches the transfer function.
enum CallClass {
    Sanitizer,
    Source(SourceKind),
    Sink(SinkKind),
    Other,
}

fn classify(name: &str) -> CallClass {
    if taint_spec::is_sanitizer(name) {
        return CallClass::Sanitizer;
    }
    if let Some(sk) = taint_spec::source_kind(name).and_then(SourceKind::from_category) {
        return CallClass::Source(sk);
    }
    if let Some(sk) = taint_spec::sink_kind(name).and_then(SinkKind::from_category) {
        return CallClass::Sink(sk);
    }
    CallClass::Other
}

fn union_tokens<'b>(
    tok: &TokenEnv,
    nodes: impl IntoIterator<Item = &'b NodeId>,
) -> HashSet<TaintToken> {
    let mut out = HashSet::new();
    for n in nodes {
        if let Some(ts) = tok.get(n) {
            out.extend(ts.iter().copied());
        }
    }
    out
}

/// The token set a call's **result** carries (design `CALL_OUT`, pure; the
/// finding/summary side effects live in [`summarize_core`]).
fn call_result_tokens(
    cpg: &Cpg,
    c: NodeId,
    tok: &TokenEnv,
    ctx: &SummaryCtx<'_>,
) -> HashSet<TaintToken> {
    let args = ast_arguments(cpg, c);
    let Some(name) = callee_name(cpg, c) else {
        return union_tokens(tok, args.iter());
    };
    match classify(&name) {
        CallClass::Sanitizer => HashSet::new(),
        CallClass::Source(s) => {
            let mut o = HashSet::with_capacity(1);
            o.insert(TaintToken::Ambient(s));
            o
        }
        CallClass::Sink(_) => union_tokens(tok, args.iter()), // passthrough of args
        CallClass::Other => match (ctx.resolve)(c) {
            CalleeResolution::Resolved(sym) if ctx.summaries.contains_key(&sym) => {
                let sg = &ctx.summaries[&sym];
                let mut out = HashSet::new();
                for i in 0..64usize {
                    if sg.param_to_return & (1u64 << i) != 0
                        && let Some(a) = args.get(i)
                        && let Some(ts) = tok.get(a)
                    {
                        out.extend(ts.iter().copied());
                    }
                }
                for s in &sg.return_sources {
                    out.insert(TaintToken::Ambient(*s));
                }
                out
            }
            _ => ctx
                .spec
                .external_model(&name)
                .apply(&union_tokens(tok, args.iter())),
        },
    }
}

/// Tokens carried into a definition from its RHS: a `Call`/`Identifier` node
/// contributes its own token (a call's *result*, not its arguments — so a
/// sanitizer's zeroed result is respected); other nodes recurse. Design rule (D).
fn subtree_tokens(cpg: &Cpg, node: NodeId, tok: &TokenEnv) -> HashSet<TaintToken> {
    if is_kind(cpg, node, |k| {
        matches!(k, CpgNodeKind::Call { .. } | CpgNodeKind::Identifier { .. })
    }) {
        return tok.get(&node).cloned().unwrap_or_default();
    }
    let mut acc = HashSet::new();
    for ch in cpg.graph.ast_children(node) {
        acc.extend(subtree_tokens(cpg, ch, tok));
    }
    acc
}

fn grow_into(env: &mut TokenEnv, node: NodeId, src: &HashSet<TaintToken>) -> bool {
    if src.is_empty() {
        return false;
    }
    let e = env.entry(node).or_default();
    let before = e.len();
    e.extend(src.iter().copied());
    e.len() != before
}

/// Least-fixpoint token propagation over `f`'s def-use graph (design §4, rules
/// (P)/(U)/(D)/(DU) + `CALL_OUT` results). Monotone (union-only), so it
/// converges; the iteration cap is defense-in-depth.
fn compute_tokens(cpg: &Cpg, f: NodeId, ctx: &SummaryCtx<'_>) -> TokenEnv {
    let descendants = cpg.graph.ast_descendants(f);
    let calls: Vec<NodeId> = descendants
        .iter()
        .copied()
        .filter(|&n| is_kind(cpg, n, |k| matches!(k, CpgNodeKind::Call { .. })))
        .collect();
    let uses: Vec<NodeId> = descendants
        .iter()
        .copied()
        .filter(|&n| is_kind(cpg, n, |k| matches!(k, CpgNodeKind::Identifier { .. })))
        .collect();
    let defs: Vec<NodeId> = descendants
        .iter()
        .copied()
        .filter(|&n| {
            is_kind(cpg, n, |k| {
                matches!(
                    k,
                    CpgNodeKind::Variable { .. } | CpgNodeKind::Assignment { .. }
                )
            })
        })
        .collect();
    let params: Vec<NodeId> = cpg
        .graph
        .ast_children(f)
        .into_iter()
        .filter(|&n| is_kind(cpg, n, |k| matches!(k, CpgNodeKind::Parameter { .. })))
        .collect();

    let mut tok: TokenEnv = HashMap::new();
    for (i, &p) in params.iter().enumerate() {
        tok.entry(p)
            .or_default()
            .insert(TaintToken::Param(i as u16));
    }

    let cap = descendants.len() * 2 + 8;
    for _ in 0..cap {
        let mut changed = false;
        for &c in &calls {
            let r = call_result_tokens(cpg, c, &tok, ctx);
            changed |= grow_into(&mut tok, c, &r);
        }
        for &u in &uses {
            let acc = union_tokens(&tok, cpg.graph.reaching_definitions(u).iter());
            changed |= grow_into(&mut tok, u, &acc);
        }
        for &d in &defs {
            let acc = subtree_tokens(cpg, d, &tok);
            changed |= grow_into(&mut tok, d, &acc);
        }
        for &d in &defs {
            let dt = tok.get(&d).cloned().unwrap_or_default();
            for u in cpg.graph.uses_of_definition(d) {
                changed |= grow_into(&mut tok, u, &dt);
            }
        }
        if !changed {
            break;
        }
    }
    tok
}

/// Build `f`'s [`TaintSummary`] from its CPG (SSA-grade def-use), consulting
/// already-computed callee summaries via `ctx`. Design §4 is its literate body.
///
/// The `ctx` parameter carries the minimum interprocedural context that makes a
/// param→sink summary sound (a callee's summary must be known to record
/// transitive param→sink, design §5.4); the pure-intraprocedural core is a
/// `SummaryCtx` with an empty `summaries` map.
pub fn summarize(cpg: &Cpg, function: NodeId, ctx: &SummaryCtx<'_>) -> TaintSummary {
    summarize_core(cpg, function, ctx).0
}

/// [`summarize`] plus the cross-file findings emitted at resolved/external call
/// sites (design §5.4). The findings are keyed by symbol id; [`analyze_units`]
/// renders them into [`InterprocTaintFinding`]s once summaries are final.
fn summarize_core(
    cpg: &Cpg,
    f: NodeId,
    ctx: &SummaryCtx<'_>,
) -> (TaintSummary, Vec<RawInterprocHit>) {
    let tok = compute_tokens(cpg, f, ctx);
    let params: Vec<NodeId> = cpg
        .graph
        .ast_children(f)
        .into_iter()
        .filter(|&n| is_kind(cpg, n, |k| matches!(k, CpgNodeKind::Parameter { .. })))
        .collect();

    let mut summary = TaintSummary {
        param_count: params.len() as u16,
        param_sinks: vec![HashSet::new(); params.len()],
        ..Default::default()
    };
    let mut hits: Vec<RawInterprocHit> = Vec::new();

    let calls = cpg.graph.call_sites(f);

    // First: the line of each in-body source (for finding/witness source_line).
    let mut source_lines: HashMap<SourceKind, u32> = HashMap::new();
    for &c in &calls {
        if let Some(name) = callee_name(cpg, c)
            && let Some(s) = taint_spec::source_kind(&name).and_then(SourceKind::from_category)
        {
            source_lines.entry(s).or_insert_with(|| node_line(cpg, c));
        }
    }
    let src_line = |s: &SourceKind| source_lines.get(s).copied().unwrap_or(0);

    // Sinks (K), and resolved/external call effects (summary edges, §5.4).
    for &c in &calls {
        let Some(name) = callee_name(cpg, c) else {
            continue;
        };
        let cl = node_line(cpg, c);
        let args = ast_arguments(cpg, c);
        match classify(&name) {
            CallClass::Sanitizer | CallClass::Source(_) => {}
            CallClass::Sink(k) => {
                for a in &args {
                    if let Some(ts) = tok.get(a) {
                        for t in ts {
                            match t {
                                TaintToken::Param(i) => summary.add_param_sink(*i, k, cl, false),
                                TaintToken::Ambient(s) => {
                                    summary.ambient_findings.push(AmbientFinding {
                                        source: *s,
                                        source_line: src_line(s),
                                        sink: k,
                                        sink_line: cl,
                                    })
                                }
                            }
                        }
                    }
                }
            }
            CallClass::Other => match (ctx.resolve)(c) {
                CalleeResolution::Resolved(sym) if ctx.summaries.contains_key(&sym) => {
                    let sg = &ctx.summaries[&sym];
                    for (j, a) in args.iter().enumerate() {
                        let Some(ts) = tok.get(a) else { continue };
                        let Some(sinks) = sg.param_sinks.get(j) else {
                            continue;
                        };
                        for t in ts {
                            for k in sinks {
                                match t {
                                    // Concrete source → callee sink: a real finding.
                                    TaintToken::Ambient(s) => hits.push(RawInterprocHit {
                                        source: *s,
                                        source_line: src_line(s),
                                        call_line: cl,
                                        callee_sym: Some(sym),
                                        callee_name: name.clone(),
                                        param_index: j,
                                        sink_kind: *k,
                                        sink_line: sg.param_sink_line(j, *k).unwrap_or(cl),
                                    }),
                                    // Caller's own param forwards to a callee sink:
                                    // grow the caller's summary (transitivity, §5.4).
                                    TaintToken::Param(i) => {
                                        summary.add_param_sink(*i, *k, cl, true)
                                    }
                                }
                            }
                        }
                    }
                }
                // External / unresolved: apply the configurable model. Only a
                // `Sink` model has a finding/summary effect here.
                _ => {
                    if let ExternalTaintModel::Sink(k) = ctx.spec.external_model(&name) {
                        for (j, a) in args.iter().enumerate() {
                            if let Some(ts) = tok.get(a) {
                                for t in ts {
                                    match t {
                                        TaintToken::Ambient(s) => hits.push(RawInterprocHit {
                                            source: *s,
                                            source_line: src_line(s),
                                            call_line: cl,
                                            callee_sym: None,
                                            callee_name: name.clone(),
                                            param_index: j,
                                            sink_kind: k,
                                            sink_line: cl,
                                        }),
                                        TaintToken::Param(i) => {
                                            summary.add_param_sink(*i, k, cl, true)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            },
        }
    }

    // Returns (R): param→return laundering + source-returning behavior.
    for rn in return_value_nodes(cpg, f) {
        if let Some(ts) = tok.get(&rn) {
            for t in ts {
                match t {
                    TaintToken::Param(i) => {
                        if *i < 64 {
                            summary.param_to_return |= 1u64 << i;
                        }
                    }
                    TaintToken::Ambient(s) => {
                        summary.return_sources.insert(*s);
                    }
                }
            }
        }
    }

    (summary, hits)
}

fn resolve_from_map(map: &HashMap<NodeId, CalleeResolution>, call: NodeId) -> CalleeResolution {
    map.get(&call)
        .cloned()
        .unwrap_or_else(|| CalleeResolution::Unresolved(String::new()))
}

/// Summarize one unit under the current (possibly partial) summaries.
fn summarize_one(
    sym: i64,
    by_sym: &HashMap<i64, &FunctionUnit<'_>>,
    spec: &TaintSpec,
    summaries: &HashMap<i64, TaintSummary>,
) -> TaintSummary {
    let Some(u) = by_sym.get(&sym) else {
        return TaintSummary::default();
    };
    let resolve = |c: NodeId| resolve_from_map(&u.resolution, c);
    let ctx = SummaryCtx {
        summaries,
        resolve: &resolve,
        spec,
    };
    summarize(u.cpg, u.function, &ctx)
}

/// Per-SCC Kleene fixpoint (design §5.3): acyclic singletons summarize once;
/// cyclic/self-recursive SCCs iterate from `⊥` (empty) with monotone joins to a
/// fixpoint, bounded by `spec.max_scc_iters`.
fn fixpoint_scc(
    members: &[i64],
    by_sym: &HashMap<i64, &FunctionUnit<'_>>,
    spec: &TaintSpec,
    summaries: &mut HashMap<i64, TaintSummary>,
) {
    if members.len() == 1 {
        let sym = members[0];
        let self_loop = by_sym
            .get(&sym)
            .map(|u| {
                u.resolution
                    .values()
                    .any(|r| matches!(r, CalleeResolution::Resolved(t) if *t == sym))
            })
            .unwrap_or(false);
        if !self_loop {
            let s = summarize_one(sym, by_sym, spec, summaries);
            summaries.insert(sym, s);
            return;
        }
    }
    for &m in members {
        summaries.entry(m).or_default();
    }
    let mut iters = 0u32;
    loop {
        iters += 1;
        let mut changed = false;
        for &m in members {
            let sigma = summarize_one(m, by_sym, spec, summaries);
            let need = summaries
                .get(&m)
                .map(|c| !c.subsumes(&sigma))
                .unwrap_or(true);
            if need {
                summaries.entry(m).or_default().join(&sigma);
                changed = true;
            }
        }
        if !changed {
            break;
        }
        if iters >= spec.max_scc_iters {
            tracing::warn!(
                members = ?members,
                cap = spec.max_scc_iters,
                "taint SCC fixpoint hit MAX_SCC_ITERS; returning partial summaries"
            );
            break;
        }
    }
}

/// Compute every unit's [`TaintSummary`] to a fixpoint, in reverse-topological
/// (callees-first) SCC order — `petgraph::tarjan_scc` already yields SCCs in
/// reverse topological order, so its output order is processed directly.
fn fixpoint_summaries(units: &[FunctionUnit<'_>], spec: &TaintSpec) -> HashMap<i64, TaintSummary> {
    let by_sym: HashMap<i64, &FunctionUnit> = units.iter().map(|u| (u.symbol_id, u)).collect();

    let mut g: DiGraph<i64, ()> = DiGraph::new();
    let mut idx: HashMap<i64, NodeIndex> = HashMap::with_capacity(units.len());
    for u in units {
        idx.entry(u.symbol_id)
            .or_insert_with(|| g.add_node(u.symbol_id));
    }
    for u in units {
        let Some(&su) = idx.get(&u.symbol_id) else {
            continue;
        };
        let mut added: HashSet<i64> = HashSet::new();
        for r in u.resolution.values() {
            if let CalleeResolution::Resolved(t) = r
                && by_sym.contains_key(t)
                && added.insert(*t)
                && let Some(&st) = idx.get(t)
            {
                g.add_edge(su, st, ());
            }
        }
    }

    let sccs = petgraph::algo::tarjan_scc(&g);
    let mut summaries: HashMap<i64, TaintSummary> = HashMap::with_capacity(units.len());
    for comp in sccs {
        let members: Vec<i64> = comp.iter().map(|&ni| g[ni]).collect();
        fixpoint_scc(&members, &by_sym, spec, &mut summaries);
    }
    summaries
}

/// The DB-free interprocedural core: fixpoint the summaries, then emit the
/// cross-file findings from a final pass over each unit (design §5.1). Unit
/// tests drive this directly with hand-built CPGs.
pub fn analyze_units(
    units: Vec<FunctionUnit<'_>>,
    spec: &TaintSpec,
    limit: usize,
) -> Vec<InterprocTaintFinding> {
    let summaries = fixpoint_summaries(&units, spec);
    let by_sym: HashMap<i64, &FunctionUnit> = units.iter().map(|u| (u.symbol_id, u)).collect();

    let mut out: Vec<InterprocTaintFinding> = Vec::new();
    let mut seen: HashSet<(i64, u32, usize, i64, u32, &'static str)> = HashSet::new();

    for u in &units {
        let resolve = |c: NodeId| resolve_from_map(&u.resolution, c);
        let ctx = SummaryCtx {
            summaries: &summaries,
            resolve: &resolve,
            spec,
        };
        let (_summary, hits) = summarize_core(u.cpg, u.function, &ctx);
        for h in hits {
            let callee_sym = h.callee_sym.unwrap_or(-1);
            let key = (
                u.symbol_id,
                h.call_line,
                h.param_index,
                callee_sym,
                h.source_line,
                h.sink_kind.as_str(),
            );
            if !seen.insert(key) {
                continue;
            }
            let (callee_file, callee_project) = match h.callee_sym.and_then(|s| by_sym.get(&s)) {
                Some(cu) => (cu.file.clone(), cu.project),
                None => (String::new(), None),
            };
            out.push(InterprocTaintFinding {
                caller_symbol_id: u.symbol_id,
                caller: u.name.clone(),
                caller_file: u.file.clone(),
                source_kind: h.source.as_str().to_string(),
                source_line: h.source_line,
                call_line: h.call_line,
                callee_symbol_id: callee_sym,
                callee: h.callee_name.clone(),
                callee_file: callee_file.clone(),
                callee_project,
                param_index: h.param_index,
                sink_kind: h.sink_kind.as_str().to_string(),
                sink_line: h.sink_line,
                witness: vec![
                    CallHop {
                        symbol: u.name.clone(),
                        file: u.file.clone(),
                        line: h.call_line,
                    },
                    CallHop {
                        symbol: h.callee_name.clone(),
                        file: callee_file,
                        line: h.sink_line,
                    },
                ],
            });
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}

/// Builds the CPG-call-node → callee resolution map for one function, joining
/// each CPG `Call` to a resolved out-edge by callee name (design §5.4 / D5).
fn build_resolution(
    cpg: &Cpg,
    fnode: NodeId,
    caller_sym: i64,
    out_edges: &HashMap<i64, Vec<(i64, String)>>,
) -> HashMap<NodeId, CalleeResolution> {
    let outs = out_edges.get(&caller_sym);
    let mut res = HashMap::new();
    for c in cpg.graph.call_sites(fnode) {
        let nm = callee_name(cpg, c).unwrap_or_default();
        let bare = nm.rsplit([':', '.']).next().unwrap_or(nm.as_str());
        let resolved = outs.and_then(|v| {
            v.iter()
                .find(|(_, tn)| tn.as_str() == bare || nm.ends_with(tn.as_str()))
        });
        match resolved {
            Some((sym, _)) => {
                res.insert(c, CalleeResolution::Resolved(*sym));
            }
            None => {
                res.insert(c, CalleeResolution::Unresolved(nm));
            }
        }
    }
    res
}

/// Whole-project interprocedural taint (design §5.1). Reverse-topological,
/// SCC-condensed worklist over P7a's resolved call graph, applying P7b CPG
/// summaries at call sites. `cpg_service` is P7b's stateless accessor (a ZST);
/// its build-or-load `get(pool, file_id)` is called directly.
pub async fn analyze_project(
    pool: &PgPool,
    _cpg_service: &CpgService,
    project_id: i32,
    spec: &TaintSpec,
    limit: usize,
) -> Result<Vec<InterprocTaintFinding>, McpError> {
    let mut funcs = list_function_nodes_with_ranges_for_project(pool, project_id)
        .await
        .map_err(|e| McpError::internal_error(format!("function node query failed: {e}"), None))?;
    if funcs.len() > spec.max_project_functions {
        tracing::warn!(
            count = funcs.len(),
            cap = spec.max_project_functions,
            "taint analyze_project: project exceeds MAX_PROJECT_FUNCTIONS; truncating (partial)"
        );
        funcs.truncate(spec.max_project_functions);
    }
    let edges = resolved_call_edges(pool, project_id, spec.min_conf)
        .await
        .map_err(|e| McpError::internal_error(format!("resolved_call_edges failed: {e}"), None))?;

    let name_by_sym: HashMap<i64, String> = funcs
        .iter()
        .map(|f| (f.symbol_id, f.name.clone()))
        .collect();
    let mut out_edges: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
    for e in &edges {
        if let Some(tn) = name_by_sym.get(&e.target_symbol_id) {
            out_edges
                .entry(e.source_symbol_id)
                .or_default()
                .push((e.target_symbol_id, tn.clone()));
        }
    }

    // Build (or cache) each file's CPG once per run. Awaits complete BEFORE any
    // borrow of `cpgs`, so units can borrow it without crossing an await.
    let mut cpgs: HashMap<i64, Cpg> = HashMap::new();
    let mut no_cpg: HashSet<i64> = HashSet::new();
    for f in &funcs {
        if cpgs.contains_key(&f.file_id) || no_cpg.contains(&f.file_id) {
            continue;
        }
        match CpgService::get(pool, f.file_id).await {
            Ok(Some(cpg)) => {
                cpgs.insert(f.file_id, cpg);
            }
            Ok(None) => {
                no_cpg.insert(f.file_id);
            }
            Err(e) => {
                tracing::error!(
                    file_id = f.file_id,
                    error = %e,
                    "taint analyze_project: CPG build failed; skipping file"
                );
                no_cpg.insert(f.file_id);
            }
        }
    }

    let mut units: Vec<FunctionUnit<'_>> = Vec::new();
    for f in &funcs {
        let Some(cpg) = cpgs.get(&f.file_id) else {
            continue;
        };
        let Some(fnode) = anchor::function_node(
            cpg,
            &f.name,
            f.start_line.max(0) as u32,
            f.end_line.max(0) as u32,
        ) else {
            tracing::warn!(
                symbol_id = f.symbol_id,
                name = %f.name,
                "taint analyze_project: no CPG function node matched; skipping"
            );
            continue;
        };
        let resolution = build_resolution(cpg, fnode, f.symbol_id, &out_edges);
        units.push(FunctionUnit {
            symbol_id: f.symbol_id,
            name: f.name.clone(),
            file: f.relative_path.clone(),
            project: Some(project_id),
            cpg,
            function: fnode,
            resolution,
        });
    }

    Ok(analyze_units(units, spec, limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::rust::rust_dataflow::extract;

    fn interproc(src: &str) -> Vec<InterprocFinding> {
        analyze_file(&extract(src))
    }

    #[test]
    fn taint_laundered_through_helper_is_caught() {
        // `outer` reads env (source) and passes it to `helper`, which sinks it
        // into a Command — a flow the intraprocedural engine can't see.
        let src = r#"
            fn outer() {
                let u = std::env::var("CMD").unwrap();
                helper(u);
            }
            fn helper(c: String) {
                std::process::Command::new("sh").arg("-c").arg(c).output().unwrap();
            }
        "#;
        let f = interproc(src);
        assert_eq!(
            f.len(),
            1,
            "expected one interprocedural finding, got {f:?}"
        );
        assert_eq!(f[0].callee, "helper");
        assert_eq!(f[0].param_index, 0);
        assert_eq!(f[0].sink_kind, "command");
        assert_eq!(f[0].source_kind, "env");
    }

    #[test]
    fn untainted_argument_to_sink_helper_is_not_flagged() {
        // helper sinks its param, but `outer` passes a constant — no flow.
        let src = r#"
            fn outer() {
                helper("ls".to_string());
            }
            fn helper(c: String) {
                std::process::Command::new("sh").arg("-c").arg(c).output().unwrap();
            }
        "#;
        assert!(
            interproc(src).is_empty(),
            "constant argument must not flag interprocedurally"
        );
    }

    #[test]
    fn helper_that_does_not_sink_param_is_safe() {
        // helper takes the tainted value but never routes it to a sink.
        let src = r#"
            fn outer() {
                let u = std::env::var("CMD").unwrap();
                helper(u);
            }
            fn helper(c: String) {
                println!("{}", c.len());
            }
        "#;
        assert!(
            interproc(src).is_empty(),
            "a helper that doesn't sink its param yields no finding"
        );
    }

    #[test]
    fn summarize_marks_param_that_reaches_sink() {
        let src = r#"
            fn helper(c: String) {
                std::process::Command::new("sh").arg("-c").arg(c).output().unwrap();
            }
        "#;
        let fns = extract(src);
        let helper = fns
            .iter()
            .find(|f| f.function == "helper")
            .expect("helper kept");
        let s = summarize_local(helper);
        assert_eq!(s.param_sink.first(), Some(&Some("command".to_string())));
    }
}

/// P7c interprocedural-taint tests. These drive `summarize` / `analyze_units` /
/// `fixpoint_summaries` against **hand-built CPGs** carrying genuine def-use
/// edges (libcpg's parsed-Rust DFG is empty today; see the module header), so
/// they exercise the SUMMARIZE/IFDS logic independent of the concurrent libcpg
/// DFG enrichment.
#[cfg(test)]
mod p7c_tests {
    use super::*;
    use crate::cpg::anchor::LineIndex;
    use libcpg::{
        CodePropertyGraph, CpgEdgeKind, CpgNode, DfgEdgeKind, Language, MethodSignature, ScopeId,
        SourceRange, Visibility,
    };

    const SINK_CMD: &str = "std::process::Command::new";
    const SRC_ENV: &str = "std::env::var";

    /// Minimal CPG builder — AST-child + def-use edges, exactly what the engine
    /// reads. Mirrors `crate::cpg::mod::test_support` but richer (params, calls,
    /// returns) so the interprocedural rules can be exercised.
    struct Cb {
        g: CodePropertyGraph,
    }

    impl Cb {
        fn new() -> Self {
            Cb {
                g: CodePropertyGraph::new(Language::Rust),
            }
        }

        fn node(&mut self, kind: CpgNodeKind) -> NodeId {
            self.g
                .add_node(CpgNode::new(NodeId::new(0), kind, SourceRange::default()))
        }

        fn child(&mut self, parent: NodeId, kind: CpgNodeKind) -> NodeId {
            let id = self.node(kind);
            self.g.connect(parent, id, CpgEdgeKind::AstChild);
            if let Some(n) = self.g.node_mut(id) {
                n.parent = Some(parent);
            }
            if let Some(p) = self.g.node_mut(parent) {
                p.children.push(id);
            }
            id
        }

        fn func(&mut self, name: &str) -> NodeId {
            self.node(CpgNodeKind::Function {
                signature: MethodSignature {
                    name: name.into(),
                    params: Default::default(),
                    return_type: None,
                    is_static: false,
                    is_async: false,
                    visibility: Visibility::Public,
                },
            })
        }

        fn param(&mut self, f: NodeId, name: &str) -> NodeId {
            self.child(
                f,
                CpgNodeKind::Parameter {
                    name: name.into(),
                    param_type: None,
                    is_variadic: false,
                },
            )
        }

        fn block(&mut self, f: NodeId) -> NodeId {
            self.child(
                f,
                CpgNodeKind::Block {
                    scope: ScopeId::GLOBAL,
                },
            )
        }

        fn var(&mut self, parent: NodeId, name: &str) -> NodeId {
            self.child(
                parent,
                CpgNodeKind::Variable {
                    name: name.into(),
                    var_type: None,
                    scope: ScopeId::GLOBAL,
                    is_mutable: false,
                },
            )
        }

        /// A call node whose callee `target` is a standalone `Identifier` carrying
        /// the full path (so `callee_name` returns it verbatim). Args are added as
        /// children afterward.
        fn call(&mut self, parent: NodeId, callee: &str) -> NodeId {
            let target = self.node(CpgNodeKind::Identifier {
                name: callee.into(),
                definition: None,
            });
            self.child(
                parent,
                CpgNodeKind::Call {
                    target: Some(target),
                    is_method: false,
                },
            )
        }

        /// A use of `def` (an `Identifier`) added as a child of `parent`, wired to
        /// `def` by a genuine DefUse edge (so `reaching_definitions` sees it).
        fn use_of(&mut self, parent: NodeId, def: NodeId, name: &str) -> NodeId {
            let u = self.child(
                parent,
                CpgNodeKind::Identifier {
                    name: name.into(),
                    definition: Some(def),
                },
            );
            self.g
                .connect(def, u, CpgEdgeKind::DataFlow(DfgEdgeKind::DefUse));
            u
        }

        fn finish(self, rel: &str) -> Cpg {
            let source = "fn f() {\n    // hand-built\n    body();\n}\n".to_string();
            Cpg {
                line_index: LineIndex::new(&source),
                source,
                graph: self.g,
                file_id: 0,
                relative_path: rel.to_string(),
                language: Language::Rust,
            }
        }
    }

    fn empty_ctx<'a>(
        summaries: &'a HashMap<i64, TaintSummary>,
        resolve: &'a dyn Fn(NodeId) -> CalleeResolution,
        spec: &'a TaintSpec,
    ) -> SummaryCtx<'a> {
        SummaryCtx {
            summaries,
            resolve,
            spec,
        }
    }

    /// `fn helper(c) { Command::new(c); }` — a callee that sinks its parameter.
    fn build_helper(sink: &str) -> (Cpg, NodeId) {
        let mut cb = Cb::new();
        let f = cb.func("helper");
        let p0 = cb.param(f, "c");
        let block = cb.block(f);
        let sink_call = cb.call(block, sink);
        cb.use_of(sink_call, p0, "c");
        (cb.finish("b.rs"), f)
    }

    // ---- 1. Intraprocedural source → sink (one function) -------------------

    #[test]
    fn intraprocedural_source_to_sink() {
        // fn run() { let u = env::var("CMD"); Command::new(u); }
        let mut cb = Cb::new();
        let f = cb.func("run");
        let block = cb.block(f);
        let u = cb.var(block, "u");
        cb.call(u, SRC_ENV); // source call is the RHS (child) of `u`
        let sink = cb.call(block, SINK_CMD);
        cb.use_of(sink, u, "u");
        let cpg = cb.finish("intra.rs");

        let summaries = HashMap::new();
        let resolve = |_c: NodeId| CalleeResolution::Unresolved(String::new());
        let spec = TaintSpec::default();
        let s = summarize(&cpg, f, &empty_ctx(&summaries, &resolve, &spec));

        assert_eq!(s.ambient_findings.len(), 1, "one intra flow, got {s:?}");
        assert_eq!(s.ambient_findings[0].source, SourceKind::Env);
        assert_eq!(s.ambient_findings[0].sink, SinkKind::Command);
    }

    #[test]
    fn summarize_marks_param_reaching_sink_via_cpg() {
        let (cpg, f) = build_helper(SINK_CMD);
        let summaries = HashMap::new();
        let resolve = |_c: NodeId| CalleeResolution::Unresolved(String::new());
        let spec = TaintSpec::default();
        let s = summarize(&cpg, f, &empty_ctx(&summaries, &resolve, &spec));
        assert!(
            s.param_sinks[0].contains(&SinkKind::Command),
            "param 0 must reach a command sink, got {:?}",
            s.param_sinks
        );
    }

    // ---- 2. Cross-file source → param → sink chain -------------------------

    #[test]
    fn cross_file_source_param_sink_chain() {
        // File B: fn helper(c) { Command::new(c); }
        let (helper_cpg, helper_f) = build_helper(SINK_CMD);
        // File A: fn outer() { let u = env::var("CMD"); helper(u); }
        let mut cb = Cb::new();
        let outer_f = cb.func("outer");
        let block = cb.block(outer_f);
        let u = cb.var(block, "u");
        cb.call(u, SRC_ENV);
        let hcall = cb.call(block, "helper");
        cb.use_of(hcall, u, "u");
        let outer_cpg = cb.finish("a.rs");

        let mut outer_res = HashMap::new();
        outer_res.insert(hcall, CalleeResolution::Resolved(2));

        let units = vec![
            FunctionUnit {
                symbol_id: 1,
                name: "outer".into(),
                file: "a.rs".into(),
                project: Some(7),
                cpg: &outer_cpg,
                function: outer_f,
                resolution: outer_res,
            },
            FunctionUnit {
                symbol_id: 2,
                name: "helper".into(),
                file: "b.rs".into(),
                project: Some(7),
                cpg: &helper_cpg,
                function: helper_f,
                resolution: HashMap::new(),
            },
        ];

        let findings = analyze_units(units, &TaintSpec::default(), 50);
        assert_eq!(
            findings.len(),
            1,
            "exactly one cross-file finding: {findings:?}"
        );
        let fnd = &findings[0];
        assert_eq!(fnd.source_kind, "env");
        assert_eq!(fnd.callee, "helper");
        assert_eq!(fnd.param_index, 0);
        assert_eq!(fnd.sink_kind, "command");
        assert_ne!(fnd.caller_file, fnd.callee_file, "flow crosses files");
        assert_eq!(fnd.caller_file, "a.rs");
        assert_eq!(fnd.callee_file, "b.rs");
        assert_eq!(fnd.witness.len(), 2, "two-hop witness");
    }

    // ---- 3. Sanitizer kill -------------------------------------------------

    #[test]
    fn sanitizer_kills_cross_file_flow() {
        // File A: fn outer() { let u = env::var(); let clean = shell_escape(u); helper(clean); }
        let (helper_cpg, helper_f) = build_helper(SINK_CMD);
        let mut cb = Cb::new();
        let outer_f = cb.func("outer");
        let block = cb.block(outer_f);
        let u = cb.var(block, "u");
        cb.call(u, SRC_ENV);
        let clean = cb.var(block, "clean");
        let san = cb.call(clean, "shell_escape"); // RHS of `clean`
        cb.use_of(san, u, "u"); // shell_escape(u)
        let hcall = cb.call(block, "helper");
        cb.use_of(hcall, clean, "clean");
        let outer_cpg = cb.finish("a.rs");

        let mut outer_res = HashMap::new();
        outer_res.insert(hcall, CalleeResolution::Resolved(2));

        let units = vec![
            FunctionUnit {
                symbol_id: 1,
                name: "outer".into(),
                file: "a.rs".into(),
                project: None,
                cpg: &outer_cpg,
                function: outer_f,
                resolution: outer_res,
            },
            FunctionUnit {
                symbol_id: 2,
                name: "helper".into(),
                file: "b.rs".into(),
                project: None,
                cpg: &helper_cpg,
                function: helper_f,
                resolution: HashMap::new(),
            },
        ];
        let findings = analyze_units(units, &TaintSpec::default(), 50);
        assert!(
            findings.is_empty(),
            "sanitizer must kill the flow: {findings:?}"
        );
    }

    // ---- 4. External-callee havoc / passthrough / sink override ------------

    fn build_outer_through_external(external: &str, sink_after: bool) -> (Cpg, NodeId, NodeId) {
        // fn outer() { let u = env::var(); let r = <external>(u); [Command::new(r);] }
        let mut cb = Cb::new();
        let f = cb.func("outer");
        let block = cb.block(f);
        let u = cb.var(block, "u");
        cb.call(u, SRC_ENV);
        let r = cb.var(block, "r");
        let ext = cb.call(r, external);
        cb.use_of(ext, u, "u");
        if sink_after {
            let sink = cb.call(block, SINK_CMD);
            cb.use_of(sink, r, "r");
        }
        (cb.finish("a.rs"), f, ext)
    }

    #[test]
    fn external_passthrough_keeps_taint() {
        // Default Passthrough: taint survives the opaque call and hits the sink.
        let (cpg, f, ext) = build_outer_through_external("third_party::log", true);
        let summaries = HashMap::new();
        let mut rmap = HashMap::new();
        rmap.insert(ext, CalleeResolution::Unresolved("third_party::log".into()));
        let resolve = |c: NodeId| resolve_from_map(&rmap, c);
        let spec = TaintSpec::default();
        let s = summarize(&cpg, f, &empty_ctx(&summaries, &resolve, &spec));
        assert_eq!(
            s.ambient_findings.len(),
            1,
            "passthrough must not launder taint away: {s:?}"
        );
        assert_eq!(s.ambient_findings[0].sink, SinkKind::Command);
    }

    #[test]
    fn external_sanitizer_override_kills_taint() {
        let (cpg, f, _ext) = build_outer_through_external("third_party::log", true);
        let summaries = HashMap::new();
        let rmap: HashMap<NodeId, CalleeResolution> = HashMap::new();
        let resolve = |c: NodeId| resolve_from_map(&rmap, c);
        let spec = TaintSpec {
            external_overrides: vec![("third_party::log".into(), ExternalTaintModel::Sanitizer)],
            ..Default::default()
        };
        let s = summarize(&cpg, f, &empty_ctx(&summaries, &resolve, &spec));
        assert!(
            s.ambient_findings.is_empty(),
            "Sanitizer override must clear taint before the sink: {s:?}"
        );
    }

    #[test]
    fn external_sink_override_emits_finding() {
        // fn outer() { let u = env::var(); third_party::sh(u); }  sh -> Sink(Command).
        let (cpg, f, ext) = build_outer_through_external("third_party::sh", false);
        let mut rmap = HashMap::new();
        rmap.insert(ext, CalleeResolution::Unresolved("third_party::sh".into()));
        let spec = TaintSpec {
            external_overrides: vec![(
                "third_party::sh".into(),
                ExternalTaintModel::Sink(SinkKind::Command),
            )],
            ..Default::default()
        };
        let units = vec![FunctionUnit {
            symbol_id: 1,
            name: "outer".into(),
            file: "a.rs".into(),
            project: None,
            cpg: &cpg,
            function: f,
            resolution: rmap,
        }];
        let findings = analyze_units(units, &spec, 50);
        assert_eq!(
            findings.len(),
            1,
            "Sink override must emit through the boundary"
        );
        assert_eq!(findings[0].sink_kind, "command");
        assert_eq!(findings[0].callee, "third_party::sh");
        assert_eq!(
            findings[0].callee_symbol_id, -1,
            "external callee has no symbol"
        );
    }

    // ---- 5. Recursive-SCC termination --------------------------------------

    #[test]
    fn mutual_recursion_terminates_and_propagates() {
        // fn a(x) { b(x) }   fn b(y) { a(y); Command::new(y) }
        let mut ca = Cb::new();
        let a_f = ca.func("a");
        let a_p = ca.param(a_f, "x");
        let a_block = ca.block(a_f);
        let a_bcall = ca.call(a_block, "b");
        ca.use_of(a_bcall, a_p, "x");
        let a_cpg = ca.finish("a.rs");

        let mut cb = Cb::new();
        let b_f = cb.func("b");
        let b_p = cb.param(b_f, "y");
        let b_block = cb.block(b_f);
        let b_acall = cb.call(b_block, "a");
        cb.use_of(b_acall, b_p, "y");
        let b_sink = cb.call(b_block, SINK_CMD);
        cb.use_of(b_sink, b_p, "y");
        let b_cpg = cb.finish("b.rs");

        let mut a_res = HashMap::new();
        a_res.insert(a_bcall, CalleeResolution::Resolved(2));
        let mut b_res = HashMap::new();
        b_res.insert(b_acall, CalleeResolution::Resolved(1));

        let units = vec![
            FunctionUnit {
                symbol_id: 1,
                name: "a".into(),
                file: "a.rs".into(),
                project: None,
                cpg: &a_cpg,
                function: a_f,
                resolution: a_res,
            },
            FunctionUnit {
                symbol_id: 2,
                name: "b".into(),
                file: "b.rs".into(),
                project: None,
                cpg: &b_cpg,
                function: b_f,
                resolution: b_res,
            },
        ];

        // Terminates (returns) despite the cycle, and taint propagates around it.
        let summaries = fixpoint_summaries(&units, &TaintSpec::default());
        assert!(
            summaries[&2].param_sinks[0].contains(&SinkKind::Command),
            "b sinks its param directly"
        );
        assert!(
            summaries[&1].param_sinks[0].contains(&SinkKind::Command),
            "a's param reaches b's sink transitively through the cycle"
        );
    }

    #[test]
    fn self_recursion_terminates() {
        // fn f(x) { f(x); Command::new(x) }
        let mut cb = Cb::new();
        let f = cb.func("f");
        let p = cb.param(f, "x");
        let block = cb.block(f);
        let self_call = cb.call(block, "f");
        cb.use_of(self_call, p, "x");
        let sink = cb.call(block, SINK_CMD);
        cb.use_of(sink, p, "x");
        let cpg = cb.finish("f.rs");

        let mut res = HashMap::new();
        res.insert(self_call, CalleeResolution::Resolved(1));
        let units = vec![FunctionUnit {
            symbol_id: 1,
            name: "f".into(),
            file: "f.rs".into(),
            project: None,
            cpg: &cpg,
            function: f,
            resolution: res,
        }];
        let summaries = fixpoint_summaries(&units, &TaintSpec::default());
        assert!(summaries[&1].param_sinks[0].contains(&SinkKind::Command));
    }

    // ---- 6. No mislabel: resolved callee that doesn't sink its param -------

    #[test]
    fn resolved_callee_without_sink_yields_nothing() {
        // helper(c) { println(c); } — does not sink its parameter.
        let mut ch = Cb::new();
        let hf = ch.func("helper");
        let hp = ch.param(hf, "c");
        let hblock = ch.block(hf);
        let pcall = ch.call(hblock, "println");
        ch.use_of(pcall, hp, "c");
        let helper_cpg = ch.finish("b.rs");

        let mut cb = Cb::new();
        let outer_f = cb.func("outer");
        let block = cb.block(outer_f);
        let u = cb.var(block, "u");
        cb.call(u, SRC_ENV);
        let hcall = cb.call(block, "helper");
        cb.use_of(hcall, u, "u");
        let outer_cpg = cb.finish("a.rs");

        let mut outer_res = HashMap::new();
        outer_res.insert(hcall, CalleeResolution::Resolved(2));
        let units = vec![
            FunctionUnit {
                symbol_id: 1,
                name: "outer".into(),
                file: "a.rs".into(),
                project: None,
                cpg: &outer_cpg,
                function: outer_f,
                resolution: outer_res,
            },
            FunctionUnit {
                symbol_id: 2,
                name: "helper".into(),
                file: "b.rs".into(),
                project: None,
                cpg: &helper_cpg,
                function: hf,
                resolution: HashMap::new(),
            },
        ];
        assert!(analyze_units(units, &TaintSpec::default(), 50).is_empty());
    }

    // ---- 7. param → return laundering --------------------------------------

    #[test]
    fn param_to_return_laundering() {
        // fn id(x) -> String { x }   — tail expression is a use of the parameter.
        let mut cb = Cb::new();
        let idf = cb.func("id");
        let p = cb.param(idf, "x");
        let block = cb.block(idf);
        cb.use_of(block, p, "x"); // tail expr
        let id_cpg = cb.finish("id.rs");

        let empty = HashMap::new();
        let noresolve = |_c: NodeId| CalleeResolution::Unresolved(String::new());
        let spec = TaintSpec::default();
        let id_summary = summarize(&id_cpg, idf, &empty_ctx(&empty, &noresolve, &spec));
        assert_eq!(
            id_summary.param_to_return & 1,
            1,
            "param 0 reaches the return"
        );

        // caller: fn caller() { let t = id(env::var()); Command::new(t); }
        let mut cc = Cb::new();
        let cf = cc.func("caller");
        let cblock = cc.block(cf);
        let u = cc.var(cblock, "u");
        cc.call(u, SRC_ENV);
        let t = cc.var(cblock, "t");
        let idcall = cc.call(t, "id");
        cc.use_of(idcall, u, "u");
        let sink = cc.call(cblock, SINK_CMD);
        cc.use_of(sink, t, "t");
        let caller_cpg = cc.finish("caller.rs");

        let mut summaries = HashMap::new();
        summaries.insert(2i64, id_summary);
        let mut rmap = HashMap::new();
        rmap.insert(idcall, CalleeResolution::Resolved(2));
        let resolve = |c: NodeId| resolve_from_map(&rmap, c);
        let s = summarize(&caller_cpg, cf, &empty_ctx(&summaries, &resolve, &spec));
        assert_eq!(
            s.ambient_findings.len(),
            1,
            "laundered taint reaches the sink: {s:?}"
        );
    }

    // ---- 8. source-returning callee ----------------------------------------

    #[test]
    fn source_returning_callee() {
        // fn getcmd() -> String { env::var("C") }  — returns a tainted value.
        let mut cb = Cb::new();
        let gf = cb.func("getcmd");
        let block = cb.block(gf);
        cb.call(block, SRC_ENV); // tail expr = source call
        let g_cpg = cb.finish("g.rs");

        let empty = HashMap::new();
        let noresolve = |_c: NodeId| CalleeResolution::Unresolved(String::new());
        let spec = TaintSpec::default();
        let g_summary = summarize(&g_cpg, gf, &empty_ctx(&empty, &noresolve, &spec));
        assert!(
            g_summary.return_sources.contains(&SourceKind::Env),
            "getcmd returns env-tainted value: {g_summary:?}"
        );

        // caller: fn caller2() { Command::new(getcmd()); }
        let mut cc = Cb::new();
        let cf = cc.func("caller2");
        let cblock = cc.block(cf);
        let sink = cc.call(cblock, SINK_CMD);
        let gcall = cc.call(sink, "getcmd"); // getcmd() as the sink argument
        let caller_cpg = cc.finish("caller2.rs");

        let mut summaries = HashMap::new();
        summaries.insert(3i64, g_summary);
        let mut rmap = HashMap::new();
        rmap.insert(gcall, CalleeResolution::Resolved(3));
        let resolve = |c: NodeId| resolve_from_map(&rmap, c);
        let s = summarize(&caller_cpg, cf, &empty_ctx(&summaries, &resolve, &spec));
        assert_eq!(
            s.ambient_findings.len(),
            1,
            "source-returning callee feeds the sink: {s:?}"
        );
        assert_eq!(s.ambient_findings[0].source, SourceKind::Env);
    }
}
