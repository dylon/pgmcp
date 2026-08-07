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
use serde::{Deserialize, Serialize};

/// Parameters for the canonical libcpg-backed code-analysis report.
///
/// A project is always named explicitly so an absolute or suffix file match
/// cannot silently select a file from another indexed project.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct AnalyzeCodeParams {
    #[schemars(description = "Project name (as in list_projects).")]
    pub project: String,
    #[schemars(
        description = "Optional project-relative, absolute, or suffix file path. Omit to analyze the project."
    )]
    pub file_path: Option<String>,
    #[schemars(
        description = "Analyses to run. Classic: scc, recursion, time_complexity, space_complexity. Snapshot-backed: typed_interprocedural_scc, recursive_ownership_drop_glue, stack_risk, generated_code_provenance, traversal_complexity_memory_slope, representation_escape, consensus_impact. Equivalence and campaign audits have dedicated tools. Omit for the classic set."
    )]
    pub analyses: Option<Vec<String>>,
    #[schemars(
        description = "Include tests, fixtures, scratch files, build output, and vendored dependencies (default false)."
    )]
    pub include_nonproduction: Option<bool>,
    #[schemars(
        description = "Minimum confidence for persisted cross-file call edges (default 0.9, range 0-1)."
    )]
    pub min_confidence: Option<f64>,
    #[schemars(
        description = "Optional maximum files to inspect. Omit for complete project coverage (max 5000)."
    )]
    pub max_files: Option<usize>,
    #[schemars(
        description = "Maximum function/cluster records returned per section (default 500, max 5000)."
    )]
    pub limit: Option<usize>,
    #[schemars(
        description = "Semantic snapshot profile to query (for example default or all-features)."
    )]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct AnalysisRefreshParams {
    #[schemars(description = "Project name (as in list_projects).")]
    pub project: String,
    #[schemars(description = "Configured profile names. Omit for every configured profile.")]
    pub profiles: Option<Vec<String>>,
    #[schemars(
        description = "Snapshot analyses to persist. Omit for all seven refreshable analyses; equivalence and campaign audit are on-demand tools."
    )]
    pub analyses: Option<Vec<String>>,
    #[schemars(description = "safe or trusted. May only downgrade the project's configured mode.")]
    pub execution_mode: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct AnalysisStatusParams {
    #[schemars(
        description = "Optional project filter. When both project and run_id are supplied, ownership is validated; when neither is supplied, returns the 20 most recent runs across the shared daemon."
    )]
    pub project: Option<String>,
    #[schemars(
        description = "Globally unique run UUID. May be used without project; omit to list the 20 most recent runs in the selected or shared scope."
    )]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct AnalysisCancelParams {
    #[schemars(description = "Optional project name used to validate run ownership.")]
    pub project: Option<String>,
    #[schemars(description = "Globally unique run UUID.")]
    pub run_id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct BehavioralEquivalenceHarnessParams {
    pub project: String,
    #[schemars(description = "Fully qualified recursive oracle symbol.")]
    pub oracle: String,
    #[schemars(description = "Fully qualified iterative/PDA replacement symbol.")]
    pub replacement: String,
    #[schemars(description = "Shallow exhaustive generation bound (default 6, max 12).")]
    pub shallow_depth: Option<usize>,
    #[schemars(
        description = "Optional semantic build profile. Defaults to `default` when available."
    )]
    pub profile: Option<String>,
    #[schemars(
        description = "For signatures not composed solely of primitive scalars, explicit Rust tuple expressions covering every shallow structurally distinct case."
    )]
    pub shallow_cases: Option<Vec<String>>,
    #[schemars(
        description = "For non-primitive signatures, a complete proptest Strategy expression yielding the argument tuple."
    )]
    pub random_strategy: Option<String>,
    #[schemars(
        description = "For non-primitive signatures, a Rust tuple expression representing a deep input for the small-stack replacement gate."
    )]
    pub deep_case: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct CampaignAuditParams {
    pub project: String,
    #[schemars(description = "Epic/work-item public ID or stable campaign label, e.g. 4131.")]
    pub campaign: String,
}

/// Parameters for `program_slice` — a Weiser slice over the Program Dependence
/// Graph.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProgramSliceParams {
    #[schemars(description = "Project name (as in list_projects) that owns the file.")]
    pub project: String,
    #[schemars(
        description = "Project-relative path of the source file, e.g. \"src/foo.rs\". \
                             Only Rust files have a CPG backend at bring-up."
    )]
    pub file_path: String,
    #[schemars(
        description = "1-based line of the slice criterion (the program point to slice \
                             from)."
    )]
    pub line: u32,
    #[schemars(
        description = "0-based column of the criterion (optional; defaults to the start \
                             of the line)."
    )]
    pub column: Option<u32>,
    #[schemars(
        description = "Optional variable name to pin the criterion to a specific \
                             identifier on that line."
    )]
    pub variable: Option<String>,
    #[schemars(
        description = "Slice direction: \"backward\" (default; what affects the \
                             criterion), \"forward\" (what the criterion affects), or \"both\"."
    )]
    pub direction: Option<String>,
    #[schemars(
        description = "Traversal bound on the number of sliced nodes (default 400, max \
                             5000)."
    )]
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
    #[schemars(
        description = "Restrict the search to the line span of this (optionally \
                             qualified) symbol, e.g. \"foo::run\"."
    )]
    pub symbol: Option<String>,
}

/// A pattern node constraint (maps to a libcpg `NodeConstraint`).
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct PatternNodeSpec {
    #[schemars(description = "Index of this node in the pattern; referenced by edges.")]
    pub index: usize,
    #[schemars(
        description = "Required node kind, e.g. \"If\", \"Call\", \"Assignment\", \
                             \"Function\", \"Identifier\" (case-insensitive). Omit or use an \
                             unknown kind to match any node."
    )]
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
    #[schemars(
        description = "Edge category: \"AnyAst\", \"AnyCfg\", \"AnyDfg\", \"AnyCall\", or \
                             \"Any\" (default)."
    )]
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

/// An anchor selecting one side of a polyglot link (P7f). Any subset of fields
/// may be given; all provided predicates must match (AND).
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
pub struct PolyglotAnchor {
    #[schemars(description = "Language of this side: \"rust\" | \"rholang\" | \"metta\".")]
    pub language: Option<String>,
    #[schemars(
        description = "Anchor by a Rholang system URI, e.g. \"rho:io:stdout\" — matches \
                             the target_raw of a rholang_system_process link."
    )]
    pub rholang_uri: Option<String>,
    #[schemars(
        description = "Anchor by the raw foreign/contract name as written (target_raw on \
                             the target side, source_name on the source side)."
    )]
    pub name: Option<String>,
    #[schemars(
        description = "Anchor by resolved symbol name (matches the bare file_symbols.name \
                             on this side; a qualified name like \"a::b::foo\" matches on \"foo\")."
    )]
    pub symbol: Option<String>,
    #[schemars(
        description = "Anchor by project-relative file path on this side, e.g. \
                             \"rholang/src/rust/interpreter/rho_runtime.rs\"."
    )]
    pub file_path: Option<String>,
    #[schemars(
        description = "Project name owning `file_path` (disambiguates a path shared across \
                             projects)."
    )]
    pub project: Option<String>,
}

/// Parameters for `polyglot_references` — cross-language (Rholang / MeTTa ↔ Rust)
/// reference lookup over the `polyglot_links` edge table (P7f).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PolyglotReferencesParams {
    #[schemars(
        description = "View direction: \"callers_of_target\" (default) — which Rholang/MeTTa \
                             source reaches the FOREIGN target — or \"targets_of_source\" — what a \
                             given Rholang/MeTTa source links to."
    )]
    pub direction: Option<String>,
    #[schemars(
        description = "Anchor the FOREIGN (target) side; used by direction=callers_of_target, \
                             e.g. {language:\"rust\", rholang_uri:\"rho:io:stdout\"}."
    )]
    pub target: Option<PolyglotAnchor>,
    #[schemars(
        description = "Anchor the SOURCE side; used by direction=targets_of_source, e.g. \
                             {language:\"metta\", name:\"double\"}."
    )]
    pub source: Option<PolyglotAnchor>,
    #[schemars(
        description = "Restrict to one link_kind: \"rholang_system_process\" | \
                             \"metta_rule_to_rholang\" | \"metta_space_import\" | \
                             \"rholang_contract_from_metta\" | \"rholang_registry_lookup\"."
    )]
    pub link_kind: Option<String>,
    #[schemars(description = "Minimum confidence to report (0.0-1.0, default 0.0).")]
    pub min_confidence: Option<f64>,
    #[schemars(
        description = "Join sync_ops to list the exact !/!!/<- send-sites whose channel is \
                             the linked Rholang binding (default false)."
    )]
    pub include_send_sites: Option<bool>,
    #[schemars(description = "Maximum links to return (default 100, max 1000).")]
    pub limit: Option<i64>,
}

/// Parameters for `structural_pattern_search` — VF2 subgraph isomorphism.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StructuralPatternSearchParams {
    #[schemars(description = "Project name to search within.")]
    pub project: String,
    #[schemars(
        description = "Optional scope: {file_path} or {symbol}. Omit for a bounded \
                             whole-project search."
    )]
    pub scope: Option<PatternScope>,
    #[schemars(description = "The structural pattern to find.")]
    pub pattern: PatternSpec,
    #[schemars(
        description = "Require exact node-kind matches (default false → same-category \
                             matching)."
    )]
    pub strict_kinds: Option<bool>,
    #[schemars(description = "Require exact edge-kind matches (default false).")]
    pub strict_edges: Option<bool>,
    #[schemars(description = "Maximum matches to return (default 50, max 1000).")]
    pub max_matches: Option<usize>,
    #[schemars(description = "Whole-project scope only: maximum files to scan (default 200).")]
    pub max_files: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::{AnalysisCancelParams, AnalysisStatusParams};

    #[test]
    fn analysis_run_id_does_not_require_project() {
        let recent: AnalysisStatusParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(recent.project, None);
        assert_eq!(recent.run_id, None);

        let status: AnalysisStatusParams =
            serde_json::from_value(serde_json::json!({"run_id": "run"})).unwrap();
        assert_eq!(status.project, None);
        assert_eq!(status.run_id.as_deref(), Some("run"));

        let cancel: AnalysisCancelParams =
            serde_json::from_value(serde_json::json!({"run_id": "run"})).unwrap();
        assert_eq!(cancel.project, None);
        assert_eq!(cancel.run_id, "run");
    }
}
