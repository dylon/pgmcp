//! `structural_pattern_search` backend — VF2 subgraph isomorphism (design §7.4).
//!
//! Maps the tool's JSON pattern spec to a libcpg
//! [`PatternTemplate`](libcpg::pattern::PatternTemplate), realizes it as a small
//! pattern CPG (`to_pattern_graph`), and searches one or more target CPGs for
//! embeddings with [`Vf2Matcher`](libcpg::pattern::Vf2Matcher) (Cordella et al.
//! 2004, <https://doi.org/10.1109/TPAMI.2004.75>). Each match's node mapping is
//! anchored back to `file:line:col`.
//!
//! Whole-project scope is bounded by a `max_files` count and a wall-clock time
//! budget so VF2 cannot blow up combinatorially across the corpus.

use std::time::{Duration, Instant};

use libcpg::pattern::{
    EdgeConstraint, EdgeKindMatcher, NodeConstraint, NodeKindMatcher, NodeKindTag, PatternMatch,
    PatternTemplate, SubgraphMatcher, Vf2Matcher,
};
use rmcp::ErrorData as McpError;
use serde_json::{Value, json};

use crate::context::SystemContext;
use crate::mcp::server::{PatternSpec, StructuralPatternSearchParams};
use crate::mcp::tools::sota_helpers::{pool_or_err, project_id_or_err};

use super::{Cpg, CpgService, anchor, resolve_file};

/// Wall-clock budget for whole-project scope (per call).
const PROJECT_TIME_BUDGET: Duration = Duration::from_secs(20);
/// Default cap on how many files whole-project scope will build a CPG for.
const DEFAULT_MAX_FILES: usize = 200;

/// Runs the `structural_pattern_search` tool.
pub async fn run(
    ctx: &SystemContext,
    params: &StructuralPatternSearchParams,
) -> Result<Value, McpError> {
    let pool = pool_or_err(ctx)?;
    let project_id = project_id_or_err(ctx, &params.project).await?;

    if params.pattern.nodes.is_empty() {
        return Err(McpError::invalid_params(
            "pattern.nodes must contain at least one node constraint",
            None,
        ));
    }

    let (template, index_map) = build_template(&params.pattern);
    let pattern_graph = template.to_pattern_graph();
    let min_conf = params.pattern.min_confidence.unwrap_or(0.0);
    let max_matches = params.max_matches.unwrap_or(50).clamp(1, 1000);

    let matcher = Vf2Matcher::new()
        .with_strict_kinds(params.strict_kinds.unwrap_or(false))
        .with_strict_edges(params.strict_edges.unwrap_or(false))
        .with_max_matches(max_matches);

    let mut matches_out: Vec<Value> = Vec::new();
    let mut files_scanned = 0usize;

    let scope_file = params.scope.as_ref().and_then(|s| s.file_path.clone());
    let scope_symbol = params.scope.as_ref().and_then(|s| s.symbol.clone());

    let scope_label;
    if let Some(file_path) = scope_file {
        scope_label = format!("file:{file_path}");
        let Some((file_id, language)) = resolve_file(pool, project_id, &file_path).await? else {
            return Err(McpError::invalid_params(
                format!(
                    "file '{file_path}' is not indexed in project '{}'",
                    params.project
                ),
                None,
            ));
        };
        match CpgService::get(pool, file_id).await? {
            Some(cpg) => {
                files_scanned += 1;
                collect_matches(
                    &cpg,
                    &matcher,
                    &pattern_graph,
                    min_conf,
                    &index_map,
                    None,
                    max_matches,
                    &mut matches_out,
                );
            }
            None => {
                return Ok(json!({
                    "cpg_available": false,
                    "message": format!(
                        "no CPG backend for language '{language}' yet (Rust supported at bring-up)"
                    ),
                }));
            }
        }
    } else if let Some(symbol) = scope_symbol {
        scope_label = format!("symbol:{symbol}");
        let Some((file_id, start_line, end_line)) =
            resolve_symbol_span(pool, project_id, &symbol).await?
        else {
            return Err(McpError::invalid_params(
                format!(
                    "symbol '{symbol}' not found in project '{}'",
                    params.project
                ),
                None,
            ));
        };
        if let Some(cpg) = CpgService::get(pool, file_id).await? {
            files_scanned += 1;
            collect_matches(
                &cpg,
                &matcher,
                &pattern_graph,
                min_conf,
                &index_map,
                Some((start_line, end_line)),
                max_matches,
                &mut matches_out,
            );
        }
    } else {
        // Whole-project scope: bounded by max_files + a wall-clock budget.
        scope_label = "project".to_string();
        let max_files = params.max_files.unwrap_or(DEFAULT_MAX_FILES).clamp(1, 5000);
        let file_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM indexed_files \
             WHERE project_id = $1 AND lower(language) IN ('rust', 'rs') \
             ORDER BY id LIMIT $2",
        )
        .bind(project_id)
        .bind(max_files as i64)
        .fetch_all(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("project file scan failed: {e}"), None))?;

        let started = Instant::now();
        for file_id in file_ids {
            if matches_out.len() >= max_matches || started.elapsed() > PROJECT_TIME_BUDGET {
                break;
            }
            // A single unbuildable file (deleted/edited mid-scan, parse error)
            // must not abort a whole-project scan — log and skip (ADR-021).
            match CpgService::get(pool, file_id).await {
                Ok(Some(cpg)) => {
                    files_scanned += 1;
                    collect_matches(
                        &cpg,
                        &matcher,
                        &pattern_graph,
                        min_conf,
                        &index_map,
                        None,
                        max_matches,
                        &mut matches_out,
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!(file_id, error = %e, "skipping file in project pattern scan");
                }
            }
        }
    }

    let match_count = matches_out.len();
    Ok(json!({
        "scope": scope_label,
        "pattern": params.pattern.name,
        "files_scanned": files_scanned,
        "matches": matches_out,
        "match_count": match_count,
        "algorithm": "VF2",
    }))
}

/// Builds a [`PatternTemplate`] from the JSON spec, returning it alongside a map
/// from the pattern graph's node id (assigned in spec order, 0-based) to the
/// caller-facing `index`.
fn build_template(pattern: &PatternSpec) -> (PatternTemplate, Vec<usize>) {
    let name = pattern
        .name
        .clone()
        .unwrap_or_else(|| "pattern".to_string());
    let mut template = PatternTemplate::new(name, "structural_pattern_search");
    let mut index_map = Vec::with_capacity(pattern.nodes.len());

    for node in &pattern.nodes {
        let mut constraint = NodeConstraint::new(node.index);
        if let Some(kind) = &node.kind {
            constraint = match tag_from_str(kind) {
                Some(tag) => constraint.with_kind(NodeKindMatcher::Exact(tag)),
                // Unknown kind string → wildcard rather than a hard error.
                None => constraint.with_kind(NodeKindMatcher::Any),
            };
        }
        if let Some(np) = &node.name_pattern {
            constraint = constraint.with_name_pattern(np.clone());
        }
        template = template.with_node(constraint);
        index_map.push(node.index);
    }

    for edge in &pattern.edges {
        template = template.with_edge(
            EdgeConstraint::new(edge.source, edge.target)
                .with_kind(edge_matcher_from_str(edge.kind.as_deref())),
        );
    }

    template = template.with_min_confidence(pattern.min_confidence.unwrap_or(0.0));
    (template, index_map)
}

/// Maps a node-kind string (case-insensitive) to a [`NodeKindTag`]. Returns
/// `None` for an unrecognized kind (the caller treats it as a wildcard).
fn tag_from_str(raw: &str) -> Option<NodeKindTag> {
    let tag = match raw.trim().to_ascii_lowercase().as_str() {
        "root" => NodeKindTag::Root,
        "module" => NodeKindTag::Module,
        "class" => NodeKindTag::Class,
        "struct" => NodeKindTag::Struct,
        "enum" => NodeKindTag::Enum,
        "trait" => NodeKindTag::Trait,
        "impl" => NodeKindTag::Impl,
        "function" | "fn" | "method" => NodeKindTag::Function,
        "parameter" | "param" => NodeKindTag::Parameter,
        "block" => NodeKindTag::Block,
        "variable" | "var" | "let" => NodeKindTag::Variable,
        "field" => NodeKindTag::Field,
        "return" => NodeKindTag::Return,
        "if" => NodeKindTag::If,
        "while" => NodeKindTag::While,
        "for" => NodeKindTag::For,
        "loop" => NodeKindTag::Loop,
        "match" | "switch" => NodeKindTag::Match,
        "binaryop" | "binary_op" | "binop" => NodeKindTag::BinaryOp,
        "unaryop" | "unary_op" => NodeKindTag::UnaryOp,
        "assignment" | "assign" => NodeKindTag::Assignment,
        "call" => NodeKindTag::Call,
        "memberaccess" | "member_access" | "member" => NodeKindTag::MemberAccess,
        "indexaccess" | "index_access" | "index" => NodeKindTag::IndexAccess,
        "identifier" | "ident" => NodeKindTag::Identifier,
        "literal" => NodeKindTag::Literal,
        "lambda" | "closure" => NodeKindTag::Lambda,
        "import" | "use" => NodeKindTag::Import,
        "unknown" => NodeKindTag::Unknown,
        _ => return None,
    };
    Some(tag)
}

/// Maps an edge-kind string (case-insensitive) to an [`EdgeKindMatcher`],
/// defaulting to [`EdgeKindMatcher::Any`].
fn edge_matcher_from_str(raw: Option<&str>) -> EdgeKindMatcher {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("anyast") | Some("ast") => EdgeKindMatcher::AnyAst,
        Some("anycfg") | Some("cfg") => EdgeKindMatcher::AnyCfg,
        Some("anydfg") | Some("dfg") => EdgeKindMatcher::AnyDfg,
        Some("anycall") | Some("call") => EdgeKindMatcher::AnyCall,
        _ => EdgeKindMatcher::Any,
    }
}

/// Resolves a (possibly-qualified) symbol name to its `(file_id, start_line,
/// end_line)` span, picking the widest span for the name (the definition, not a
/// nested occurrence).
async fn resolve_symbol_span(
    pool: &sqlx::PgPool,
    project_id: i32,
    symbol: &str,
) -> Result<Option<(i64, u32, u32)>, McpError> {
    let row = sqlx::query_as::<_, (i64, i32, i32)>(
        "SELECT fs.file_id, fs.start_line, fs.end_line \
         FROM file_symbols fs JOIN indexed_files f ON f.id = fs.file_id \
         WHERE f.project_id = $1 \
           AND (fs.name = $2 \
                OR (fs.scope_path IS NOT NULL AND fs.scope_path <> '' \
                    AND fs.scope_path || '::' || fs.name = $2)) \
         ORDER BY (fs.end_line - fs.start_line) DESC \
         LIMIT 1",
    )
    .bind(project_id)
    .bind(symbol)
    .fetch_optional(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("symbol span lookup failed: {e}"), None))?;
    Ok(row.map(|(fid, s, e)| (fid, s.max(0) as u32, e.max(0) as u32)))
}

/// Runs the matcher against one target CPG and appends anchored match rows to
/// `out`, honoring the `max_matches` cap and an optional line-span filter (used
/// for symbol scope).
#[allow(clippy::too_many_arguments)]
fn collect_matches(
    cpg: &Cpg,
    matcher: &Vf2Matcher,
    pattern_graph: &libcpg::CodePropertyGraph,
    min_conf: f64,
    index_map: &[usize],
    span: Option<(u32, u32)>,
    max_matches: usize,
    out: &mut Vec<Value>,
) {
    if out.len() >= max_matches {
        return;
    }
    let found = matcher.find_matches_limited(pattern_graph, &cpg.graph, max_matches);
    for m in found {
        if m.confidence < min_conf {
            continue;
        }
        if let Some(row) = anchor_match(cpg, &m, index_map, span) {
            out.push(row);
            if out.len() >= max_matches {
                break;
            }
        }
    }
}

/// Anchors a single [`PatternMatch`] to `{confidence, file, nodes:[…]}`.
/// Returns `None` if a span filter is active and any matched node falls outside.
fn anchor_match(
    cpg: &Cpg,
    m: &PatternMatch,
    index_map: &[usize],
    span: Option<(u32, u32)>,
) -> Option<Value> {
    let mut nodes: Vec<(usize, Value)> = Vec::with_capacity(m.node_mapping.len());
    for (pat_id, tgt_id) in &m.node_mapping {
        let pattern_index = index_map
            .get(pat_id.0 as usize)
            .copied()
            .unwrap_or(pat_id.0 as usize);
        let (line, col) = anchor::node_line_col(cpg, *tgt_id).unwrap_or((0, 0));
        if span.is_some_and(|(start, end)| line < start || line > end) {
            return None;
        }
        let kind = cpg
            .graph
            .node(*tgt_id)
            .map(|n| anchor::kind_str(&n.kind))
            .unwrap_or("Unknown");
        nodes.push((
            pattern_index,
            json!({
                "pattern_index": pattern_index,
                "file": cpg.relative_path,
                "line": line,
                "col": col,
                "kind": kind,
            }),
        ));
    }
    nodes.sort_by_key(|(idx, _)| *idx);
    Some(json!({
        "confidence": m.confidence,
        "file": cpg.relative_path,
        "nodes": nodes.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpg::anchor::LineIndex;
    use crate::cpg::build;
    use crate::mcp::server::{PatternEdgeSpec, PatternNodeSpec};
    use libcpg::Language;

    fn cpg_from(source: &str) -> Cpg {
        let graph = build::build_rust(source).expect("rust build should succeed");
        Cpg {
            line_index: LineIndex::new(source),
            source: source.to_string(),
            graph,
            file_id: 0,
            relative_path: "inline.rs".to_string(),
            language: Language::Rust,
        }
    }

    #[test]
    fn kind_strings_map_to_tags() {
        assert_eq!(tag_from_str("If"), Some(NodeKindTag::If));
        assert_eq!(tag_from_str("assignment"), Some(NodeKindTag::Assignment));
        assert_eq!(tag_from_str("CALL"), Some(NodeKindTag::Call));
        assert_eq!(tag_from_str("fn"), Some(NodeKindTag::Function));
        assert_eq!(tag_from_str("nonsense"), None);
    }

    #[test]
    fn edge_strings_map_to_matchers() {
        assert!(matches!(
            edge_matcher_from_str(Some("AnyCfg")),
            EdgeKindMatcher::AnyCfg
        ));
        assert!(matches!(
            edge_matcher_from_str(Some("ast")),
            EdgeKindMatcher::AnyAst
        ));
        assert!(matches!(edge_matcher_from_str(None), EdgeKindMatcher::Any));
    }

    #[test]
    fn index_map_follows_spec_order() {
        let spec = PatternSpec {
            name: Some("t".to_string()),
            nodes: vec![
                PatternNodeSpec {
                    index: 5,
                    kind: Some("If".to_string()),
                    name_pattern: None,
                },
                PatternNodeSpec {
                    index: 9,
                    kind: Some("Call".to_string()),
                    name_pattern: None,
                },
            ],
            edges: vec![PatternEdgeSpec {
                source: 5,
                target: 9,
                kind: Some("AnyAst".to_string()),
            }],
            min_confidence: None,
        };
        let (template, index_map) = build_template(&spec);
        assert_eq!(index_map, vec![5, 9]);
        assert_eq!(template.node_constraints.len(), 2);
        assert_eq!(template.edge_constraints.len(), 1);
    }

    #[test]
    fn matches_if_statements_in_a_file() {
        let source = "fn f(x: bool, y: bool) {\n    if x { a(); }\n    if y { b(); }\n}\n";
        let cpg = cpg_from(source);
        let spec = PatternSpec {
            name: Some("single-if".to_string()),
            nodes: vec![PatternNodeSpec {
                index: 0,
                kind: Some("If".to_string()),
                name_pattern: None,
            }],
            edges: vec![],
            min_confidence: None,
        };
        let (template, index_map) = build_template(&spec);
        let pattern_graph = template.to_pattern_graph();
        // Strict kinds so a single-node If pattern matches only If nodes.
        let matcher = Vf2Matcher::new()
            .with_strict_kinds(true)
            .with_max_matches(50);

        let mut out = Vec::new();
        collect_matches(
            &cpg,
            &matcher,
            &pattern_graph,
            0.0,
            &index_map,
            None,
            50,
            &mut out,
        );

        assert!(
            !out.is_empty(),
            "a single-If strict pattern must match the file's if statements; got {out:?}"
        );
        // Every anchored node reports kind If.
        for m in &out {
            for n in m["nodes"].as_array().unwrap() {
                assert_eq!(n["kind"], "If");
            }
        }
    }
}
