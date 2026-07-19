//! `data_flow_query` backend — data-flow reachability over the DFG (design §7.4).
//!
//! Answers "does a value at `from` flow to `to`?" as a shortest-path search over
//! libcpg's intraprocedural Data Flow Graph (Kildall reaching definitions,
//! <https://doi.org/10.1145/512927.512945>). A breadth-first search from the
//! `from` node over `dfg_successors` (filtered by the requested edge kind)
//! yields the shortest witness path, which is anchored to `file:line:col`.
//!
//! ## Known limitation (libcpg DFG)
//!
//! libcpg's `DfgExtractor` currently emits def-use edges only for uses that are
//! themselves CFG nodes, so a *parsed* Rust function's nested-expression uses
//! (e.g. `buf` in `decode(buf)`) get no edge — the parsed DFG is effectively
//! empty today (verified empirically). This backend is correct against whatever
//! edges libcpg produces; enriching the DFG (propagating reaching definitions to
//! expression uses) is a libcpg-side follow-up — a natural fit for the P7c
//! intraprocedural-engine swap. See `mod.rs::test_support`.

use std::collections::{HashMap, HashSet, VecDeque};

use libcpg::{CpgNodeKind, DfgEdgeKind, NodeId};
use rmcp::ErrorData as McpError;
use serde_json::{Value, json};

use crate::context::SystemContext;
use crate::mcp::server::{DataFlowQueryParams, FlowEndpoint};
use crate::mcp::tools::sota_helpers::{pool_or_err, project_id_or_err};

use super::{Cpg, CpgService, anchor, resolve_file};

/// Safety bound on BFS exploration so a pathological graph cannot spin.
const MAX_VISITED: usize = 20_000;

/// Runs the `data_flow_query` tool: resolves the file, builds/loads its CPG,
/// pins the `from`/`to` nodes, and searches the DFG for a witness path.
pub async fn run(ctx: &SystemContext, params: &DataFlowQueryParams) -> Result<Value, McpError> {
    let pool = pool_or_err(ctx)?;
    let project_id = project_id_or_err(ctx, &params.project).await?;

    let Some((file_id, language)) = resolve_file(pool, project_id, &params.file_path).await? else {
        return Err(McpError::invalid_params(
            format!(
                "file '{}' is not indexed in project '{}'",
                params.file_path, params.project
            ),
            None,
        ));
    };

    let Some(cpg) = CpgService::get(pool, file_id).await? else {
        return Ok(json!({
            "file": params.file_path,
            "language": language,
            "cpg_available": false,
            "message": format!(
                "no CPG backend for language '{language}' yet (Rust supported at bring-up)"
            ),
        }));
    };

    let filter = normalize_kind(params.kind.as_deref());

    let (Some(from_node), Some(to_node)) = (
        find_endpoint(&cpg, &params.from),
        find_endpoint(&cpg, &params.to),
    ) else {
        return Ok(json!({
            "reachable": false,
            "paths": [],
            "edge_kinds": [],
            "kind": filter,
            "message": "could not locate the `from` and/or `to` endpoint in this file",
        }));
    };

    let (reachable, path, edge_kinds) = bfs_witness(&cpg, from_node, to_node, filter);

    let paths = if reachable {
        vec![
            path.iter()
                .map(|&nid| anchor_flow_node(&cpg, nid))
                .collect::<Vec<_>>(),
        ]
    } else {
        Vec::new()
    };

    Ok(json!({
        "from": anchor_flow_node(&cpg, from_node),
        "to": anchor_flow_node(&cpg, to_node),
        "kind": filter,
        "reachable": reachable,
        "paths": paths,
        "edge_kinds": edge_kinds,
    }))
}

/// Normalizes the `kind` param to a canonical filter token.
fn normalize_kind(raw: Option<&str>) -> &'static str {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("reaching_def") => "reaching_def",
        Some("any") => "any",
        _ => "def_use",
    }
}

/// Whether a DFG edge kind is admitted by the filter.
fn kind_matches(kind: DfgEdgeKind, filter: &str) -> bool {
    match filter {
        "reaching_def" => matches!(kind, DfgEdgeKind::DefUse | DfgEdgeKind::ReachingDef),
        "any" => true,
        // "def_use"
        _ => matches!(kind, DfgEdgeKind::DefUse),
    }
}

/// Resolves a flow endpoint (by `{line[,col]}`, `{variable}`, or both) to a CPG
/// node. A bare `{variable}` prefers the variable's definition
/// (`Variable`/`Parameter`), else its first named occurrence.
fn find_endpoint(cpg: &Cpg, ep: &FlowEndpoint) -> Option<NodeId> {
    if let Some(line) = ep.line {
        return anchor::find_criterion(cpg, line, ep.col, ep.variable.as_deref());
    }
    let var = ep.variable.as_deref().filter(|v| !v.is_empty())?;
    let mut first_named: Option<NodeId> = None;
    for n in cpg.graph.nodes() {
        if n.name() != Some(var) {
            continue;
        }
        if matches!(
            n.kind,
            CpgNodeKind::Variable { .. } | CpgNodeKind::Parameter { .. }
        ) {
            return Some(n.id);
        }
        if first_named.is_none() {
            first_named = Some(n.id);
        }
    }
    first_named
}

/// Breadth-first shortest witness path from `from` to `to` over DFG edges
/// admitted by `filter`. Returns `(reachable, path, edge_kind_labels)`.
fn bfs_witness(
    cpg: &Cpg,
    from: NodeId,
    to: NodeId,
    filter: &str,
) -> (bool, Vec<NodeId>, Vec<&'static str>) {
    if from == to {
        return (true, vec![from], Vec::new());
    }
    let mut prev: HashMap<NodeId, (NodeId, DfgEdgeKind)> = HashMap::new();
    let mut visited: HashSet<NodeId> = HashSet::new();
    visited.insert(from);
    let mut queue: VecDeque<NodeId> = VecDeque::new();
    queue.push_back(from);

    while let Some(u) = queue.pop_front() {
        if visited.len() > MAX_VISITED {
            break;
        }
        for (v, kind) in cpg.graph.dfg_successors(u) {
            if !kind_matches(kind, filter) {
                continue;
            }
            if visited.insert(v) {
                prev.insert(v, (u, kind));
                if v == to {
                    return reconstruct(from, to, &prev);
                }
                queue.push_back(v);
            }
        }
    }
    (false, Vec::new(), Vec::new())
}

/// Rebuilds the node path + edge-kind labels from BFS parent pointers.
fn reconstruct(
    from: NodeId,
    to: NodeId,
    prev: &HashMap<NodeId, (NodeId, DfgEdgeKind)>,
) -> (bool, Vec<NodeId>, Vec<&'static str>) {
    let mut nodes = vec![to];
    let mut kinds_rev: Vec<&'static str> = Vec::new();
    let mut cur = to;
    while cur != from {
        let Some(&(parent, kind)) = prev.get(&cur) else {
            return (false, Vec::new(), Vec::new());
        };
        kinds_rev.push(dfg_kind_str(kind));
        nodes.push(parent);
        cur = parent;
    }
    nodes.reverse();
    kinds_rev.reverse();
    (true, nodes, kinds_rev)
}

/// Anchors a flow node to a `{line, col, snippet, kind}` JSON object.
fn anchor_flow_node(cpg: &Cpg, nid: NodeId) -> Value {
    let (line, col) = anchor::node_line_col(cpg, nid).unwrap_or((0, 0));
    let snippet = anchor::node_snippet(cpg, nid);
    let kind = cpg
        .graph
        .node(nid)
        .map(|n| anchor::kind_str(&n.kind))
        .unwrap_or("Unknown");
    json!({ "line": line, "col": col, "snippet": snippet, "kind": kind })
}

/// Stable label for a DFG edge kind.
fn dfg_kind_str(kind: DfgEdgeKind) -> &'static str {
    match kind {
        DfgEdgeKind::DefUse => "DefUse",
        DfgEdgeKind::UseDef => "UseDef",
        DfgEdgeKind::ReachingDef => "ReachingDef",
        DfgEdgeKind::DataDependency => "DataDependency",
        DfgEdgeKind::Parameter => "Parameter",
        DfgEdgeKind::ReturnValue => "ReturnValue",
        DfgEdgeKind::FieldRead => "FieldRead",
        DfgEdgeKind::FieldWrite => "FieldWrite",
        DfgEdgeKind::IndexRead => "IndexRead",
        DfgEdgeKind::IndexWrite => "IndexWrite",
        DfgEdgeKind::Alias => "Alias",
        DfgEdgeKind::Dereference => "Dereference",
        DfgEdgeKind::AddressOf => "AddressOf",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpg::anchor::LineIndex;
    use crate::cpg::build;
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
    fn bfs_traverses_a_def_use_edge() {
        // libcpg's parsed-Rust DFG is currently empty (see mod.rs::test_support),
        // so exercise bfs_witness against a hand-built CPG that carries a real
        // def-use edge; this verifies the pgmcp-side traversal + witness path.
        let (cpg, def_x, use_x) = crate::cpg::test_support::def_use_cpg();
        let (reachable, path, kinds) = bfs_witness(&cpg, def_x, use_x, "any");
        assert!(reachable, "the def-use edge must be traversable");
        assert_eq!(path.first(), Some(&def_x), "path starts at the definition");
        assert_eq!(path.last(), Some(&use_x), "path ends at the use");
        assert_eq!(kinds.len(), path.len() - 1, "one edge label per hop");
    }

    #[test]
    fn unrelated_values_do_not_flow() {
        let source = "fn f() {\n    let a = 1;\n    let b = 2;\n}\n";
        let cpg = cpg_from(source);
        let a = find_endpoint(
            &cpg,
            &FlowEndpoint {
                line: None,
                col: None,
                variable: Some("a".to_string()),
            },
        )
        .expect("a");
        let b = find_endpoint(
            &cpg,
            &FlowEndpoint {
                line: None,
                col: None,
                variable: Some("b".to_string()),
            },
        )
        .expect("b");
        let (reachable, _, _) = bfs_witness(&cpg, a, b, "def_use");
        assert!(
            !reachable,
            "independent locals must not flow into each other"
        );
    }
}
