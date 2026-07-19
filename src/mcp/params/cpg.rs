//! Parameter types for the P7b Code Property Graph tools (`program_slice`,
//! `data_flow_query`, `structural_pattern_search`).
//!
//! Re-exported by `params/mod.rs` and, transitively, by `server.rs` so
//! `crate::mcp::server::<Name>Params` resolves for the tool bodies, the
//! `#[tool]` handlers, and the CLI `dispatch_tool!` path. The nested request
//! shapes (`FlowEndpoint`, `PatternSpec`, …) are also consumed directly by the
//! `src/cpg/` backends.

#![allow(unused_imports)]

use super::*;
use rmcp::schemars;
use serde::Deserialize;

/// Parameters for `program_slice` — a Weiser slice over the Program Dependence
/// Graph.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProgramSliceParams {
    #[schemars(description = "Project name (as in list_projects) that owns the file.")]
    pub project: String,
    #[schemars(description = "Project-relative path of the source file, e.g. \"src/foo.rs\". \
                             Only Rust files have a CPG backend at bring-up.")]
    pub file_path: String,
    #[schemars(description = "1-based line of the slice criterion (the program point to slice \
                             from).")]
    pub line: u32,
    #[schemars(description = "0-based column of the criterion (optional; defaults to the start \
                             of the line).")]
    pub column: Option<u32>,
    #[schemars(description = "Optional variable name to pin the criterion to a specific \
                             identifier on that line.")]
    pub variable: Option<String>,
    #[schemars(description = "Slice direction: \"backward\" (default; what affects the \
                             criterion), \"forward\" (what the criterion affects), or \"both\".")]
    pub direction: Option<String>,
    #[schemars(description = "Traversal bound on the number of sliced nodes (default 400, max \
                             5000).")]
    pub max_nodes: Option<usize>,
}

/// A source point for a data-flow endpoint: by `{line[, col]}`, by
/// `{variable}`, or both.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct FlowEndpoint {
    #[schemars(description = "1-based line of the endpoint (optional if `variable` is given).")]
    pub line: Option<u32>,
    #[schemars(description = "0-based column of the endpoint (optional).")]
    pub col: Option<u32>,
    #[schemars(description = "Variable name to anchor the endpoint to (optional).")]
    pub variable: Option<String>,
}

/// Parameters for `data_flow_query` — DFG reachability from a source to a sink.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DataFlowQueryParams {
    #[schemars(description = "Project name that owns the file.")]
    pub project: String,
    #[schemars(description = "Project-relative path of the source file (Rust only at bring-up).")]
    pub file_path: String,
    #[schemars(description = "Source endpoint the value flows FROM.")]
    pub from: FlowEndpoint,
    #[schemars(description = "Sink endpoint the value flows TO.")]
    pub to: FlowEndpoint,
    #[schemars(description = "Edge filter: \"def_use\" (default), \"reaching_def\" \
                             (def-use + reaching definitions), or \"any\" (all data-flow edges).")]
    pub kind: Option<String>,
}

/// Scope selector for `structural_pattern_search`: one file, one symbol, or —
/// when both are omitted — the whole project (bounded).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PatternScope {
    #[schemars(description = "Restrict the search to this project-relative file.")]
    pub file_path: Option<String>,
    #[schemars(description = "Restrict the search to the line span of this (optionally \
                             qualified) symbol, e.g. \"foo::run\".")]
    pub symbol: Option<String>,
}

/// A pattern node constraint (maps to a libcpg `NodeConstraint`).
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct PatternNodeSpec {
    #[schemars(description = "Index of this node in the pattern; referenced by edges.")]
    pub index: usize,
    #[schemars(description = "Required node kind, e.g. \"If\", \"Call\", \"Assignment\", \
                             \"Function\", \"Identifier\" (case-insensitive). Omit or use an \
                             unknown kind to match any node.")]
    pub kind: Option<String>,
    #[schemars(description = "Optional regex the node's name must match.")]
    pub name_pattern: Option<String>,
}

/// A pattern edge constraint (maps to a libcpg `EdgeConstraint`).
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct PatternEdgeSpec {
    #[schemars(description = "Source node index (from the pattern's `nodes[].index`).")]
    pub source: usize,
    #[schemars(description = "Target node index.")]
    pub target: usize,
    #[schemars(description = "Edge category: \"AnyAst\", \"AnyCfg\", \"AnyDfg\", \"AnyCall\", or \
                             \"Any\" (default).")]
    pub kind: Option<String>,
}

/// A structural pattern (maps 1:1 to a libcpg `PatternTemplate`).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PatternSpec {
    #[schemars(description = "Human-readable pattern name (echoed in the result).")]
    pub name: Option<String>,
    #[schemars(description = "Pattern node constraints.")]
    pub nodes: Vec<PatternNodeSpec>,
    #[schemars(description = "Pattern edge constraints between node indices.")]
    pub edges: Vec<PatternEdgeSpec>,
    #[schemars(description = "Minimum match confidence to report (0.0-1.0).")]
    pub min_confidence: Option<f64>,
}

/// Parameters for `structural_pattern_search` — VF2 subgraph isomorphism.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StructuralPatternSearchParams {
    #[schemars(description = "Project name to search within.")]
    pub project: String,
    #[schemars(description = "Optional scope: {file_path} or {symbol}. Omit for a bounded \
                             whole-project search.")]
    pub scope: Option<PatternScope>,
    #[schemars(description = "The structural pattern to find.")]
    pub pattern: PatternSpec,
    #[schemars(description = "Require exact node-kind matches (default false → same-category \
                             matching).")]
    pub strict_kinds: Option<bool>,
    #[schemars(description = "Require exact edge-kind matches (default false).")]
    pub strict_edges: Option<bool>,
    #[schemars(description = "Maximum matches to return (default 50, max 1000).")]
    pub max_matches: Option<usize>,
    #[schemars(description = "Whole-project scope only: maximum files to scan (default 200).")]
    pub max_files: Option<usize>,
}
