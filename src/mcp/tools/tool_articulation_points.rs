//! `tool_articulation_points` — cut vertices + bridges (graph-roadmap Phase 2.6).
//!
//! libcpg-backed articulation points and bridges over the file import graph or
//! the function call graph: true structural single points of failure
//! (nodes whose removal disconnects the graph) and irreplaceable dependencies
//! (edges with no alternate path). Sharper than the ownership-based
//! `bus_factor`, which is about *who* knows the code, not *what* the structure
//! depends on.

use std::sync::atomic::Ordering;

use libcpg::{
    NodeId,
    analysis::{CutStructure, cut_vertices_and_bridges},
};
use petgraph::graph::NodeIndex;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::graph::algorithms::compute_degrees;
use crate::graph::libcpg_adapter::to_projection;
use crate::mcp::server::ArticulationPointsParams;
use crate::mcp::tools::graph_scope::load_scoped_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};

#[derive(Debug, PartialEq, Eq)]
struct MappedCutStructure {
    articulation_points: Vec<NodeIndex>,
    bridges: Vec<(NodeIndex, NodeIndex)>,
}

fn remap_node(node: NodeId, back_map: &[NodeIndex], role: &str) -> Result<NodeIndex, McpError> {
    back_map
        .get(node.as_u32() as usize)
        .copied()
        .ok_or_else(|| {
            McpError::internal_error(
                format!(
                    "libcpg cut-structure analysis returned unknown dense {role} node {}",
                    node.as_u32()
                ),
                None,
            )
        })
}

fn remap_cut_structure(
    cut: CutStructure,
    back_map: &[NodeIndex],
) -> Result<MappedCutStructure, McpError> {
    let articulation_points = cut
        .articulation_points
        .into_iter()
        .map(|node| remap_node(node, back_map, "articulation"))
        .collect::<Result<_, _>>()?;
    let bridges = cut
        .bridges
        .into_iter()
        .map(|(source, target)| {
            Ok((
                remap_node(source, back_map, "bridge-source")?,
                remap_node(target, back_map, "bridge-target")?,
            ))
        })
        .collect::<Result<_, _>>()?;
    Ok(MappedCutStructure {
        articulation_points,
        bridges,
    })
}

pub async fn tool_articulation_points(
    ctx: &SystemContext,
    params: ArticulationPointsParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "articulation_points", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let scope = params.scope.as_deref().unwrap_or("file");
    let limit = params.limit.unwrap_or(100).clamp(1, 2000) as usize;

    let g = load_scoped_graph(ctx, project_id, scope).await?;
    let (projection, back_map) = to_projection(&g, |_| 1.0);
    let cut = cut_vertices_and_bridges(&projection).map_err(|error| {
        McpError::internal_error(
            format!("libcpg cut-structure analysis failed: {error}"),
            None,
        )
    })?;
    let MappedCutStructure {
        articulation_points: mut cuts,
        bridges,
    } = remap_cut_structure(cut, &back_map)?;
    let degrees = compute_degrees(&g);

    // Rank cut vertices by total degree (high-degree SPOFs are the worst).
    cuts.sort_by(|a, b| {
        let da = degrees.get(a).map(|(i, o)| i + o).unwrap_or(0);
        let db = degrees.get(b).map(|(i, o)| i + o).unwrap_or(0);
        db.cmp(&da).then(a.index().cmp(&b.index()))
    });
    let articulation: Vec<_> = cuts
        .iter()
        .take(limit)
        .filter_map(|&ni| {
            g.node_weight(ni).map(|m| {
                let (i, o) = degrees.get(&ni).copied().unwrap_or((0, 0));
                let mut obj = m.to_json();
                if let Some(map) = obj.as_object_mut() {
                    map.insert("degree".into(), json!(i + o));
                }
                obj
            })
        })
        .collect();

    let bridge_count = bridges.len();
    let bridges: Vec<_> = bridges
        .iter()
        .take(limit)
        .filter_map(|(a, b)| match (g.node_weight(*a), g.node_weight(*b)) {
            (Some(na), Some(nb)) => Some(json!({ "from": na.to_json(), "to": nb.to_json() })),
            _ => None,
        })
        .collect();

    json_result(&json!({
        "project": params.project,
        "scope": scope,
        "articulation_point_count": cuts.len(),
        "bridge_count": bridge_count,
        "articulation_points": articulation,
        "bridges": bridges,
        "guidance": "Articulation points are nodes whose removal disconnects the dependency graph \
            (computed on the undirected projection) — true structural single points of failure, ranked \
            here by degree. Bridges are edges whose removal disconnects it: irreplaceable dependencies \
            with no alternate path. Harden high-degree articulation points (tests, docs, ownership, \
            interface seams) and consider redundancy or an abstraction boundary around a bridge into a \
            critical subsystem. Complements `bus_factor` (who knows it) with what the structure hinges on."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaps_canonical_dense_cut_structure_to_petgraph_nodes() {
        let cut = CutStructure {
            articulation_points: vec![NodeId::new(1), NodeId::new(2)],
            bridges: vec![(NodeId::new(0), NodeId::new(2))],
        };
        let back_map = [NodeIndex::new(3), NodeIndex::new(11), NodeIndex::new(29)];

        let mapped = remap_cut_structure(cut, &back_map).expect("all dense identifiers are known");

        assert_eq!(
            mapped.articulation_points,
            vec![NodeIndex::new(11), NodeIndex::new(29)]
        );
        assert_eq!(
            mapped.bridges,
            vec![(NodeIndex::new(3), NodeIndex::new(29))]
        );
    }

    #[test]
    fn rejects_unknown_dense_cut_structure_node() {
        let cut = CutStructure {
            articulation_points: vec![NodeId::new(2)],
            bridges: Vec::new(),
        };

        assert!(
            remap_cut_structure(cut, &[NodeIndex::new(7), NodeIndex::new(13)]).is_err(),
            "an out-of-range libcpg identifier must not be silently omitted"
        );
    }

    #[test]
    fn rejects_unknown_dense_bridge_endpoint() {
        let cut = CutStructure {
            articulation_points: Vec::new(),
            bridges: vec![(NodeId::new(0), NodeId::new(4))],
        };

        assert!(
            remap_cut_structure(cut, &[NodeIndex::new(7)]).is_err(),
            "an out-of-range libcpg bridge endpoint must not be silently omitted"
        );
    }
}
