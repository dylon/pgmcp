//! `tool_architecture_dsm` — Design Structure Matrix metrics (graph-roadmap
//! Phase 3.2).
//!
//! Propagation cost + core-periphery classification (MacCormack-Rusnak-Baldwin,
//! Management Science 2006) over the file import graph or the function call
//! graph. Propagation cost is the density of the transitive-closure (visibility)
//! matrix — the average fraction of the system reachable from / affected by a
//! random element; the industry maintainability proxy that Lattix / Structure101
//! report. Files are classified Core / Shared / Control / Peripheral by their
//! visibility fan-in (VFI) and fan-out (VFO), and the largest cyclic group
//! (largest SCC) is surfaced as the architectural core.

use std::sync::atomic::Ordering;

use libcpg::{
    MAX_DSM_NODES,
    analysis::{CorePeriphery, analyze_dsm, classify_core_periphery},
};
use petgraph::graph::NodeIndex;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::to_projection;
use crate::mcp::server::ArchitectureDsmParams;
use crate::mcp::tools::graph_scope::load_scoped_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};

fn remap_dense_nodes(
    dense_nodes: &[usize],
    back_map: &[NodeIndex],
) -> Result<Vec<NodeIndex>, McpError> {
    dense_nodes
        .iter()
        .map(|&dense| {
            back_map.get(dense).copied().ok_or_else(|| {
                McpError::internal_error(
                    format!(
                        "libcpg DSM classification returned unknown dense cyclic-core node {dense}"
                    ),
                    None,
                )
            })
        })
        .collect()
}

fn incomplete_dsm_payload(project: &str, scope: &str, node_count: usize, capped: bool) -> Value {
    json!({
        "project": project,
        "scope": scope,
        "node_count": node_count,
        "complete": false,
        "capped": capped,
        "max_nodes": MAX_DSM_NODES,
        "guidance": if capped {
            format!(
                "DSM visibility analysis is O(n(n+m)) and is capped at {MAX_DSM_NODES} nodes; narrow the graph scope before retrying."
            )
        } else {
            "libcpg rejected the projected graph as malformed; rebuild the graph index before retrying."
                .to_string()
        }
    })
}

pub async fn tool_architecture_dsm(
    ctx: &SystemContext,
    params: ArchitectureDsmParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "architecture_dsm", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let scope = params.scope.as_deref().unwrap_or("file");
    let limit = params.limit.unwrap_or(20).clamp(1, 500) as usize;

    let g = load_scoped_graph(ctx, project_id, scope).await?;
    let n = g.node_count();
    if n == 0 {
        return json_result(&json!({
            "project": params.project,
            "scope": scope,
            "node_count": 0,
            "guidance": "Empty dependency graph — run symbol-extraction / graph-analysis crons first."
        }));
    }

    let (projection, back_map) = to_projection(&g, |_| 1.0);
    let dsm = analyze_dsm(&projection);
    if !dsm.complete {
        return json_result(&incomplete_dsm_payload(
            &params.project,
            scope,
            n,
            dsm.capped,
        ));
    }
    let cp = classify_core_periphery(&projection, &dsm);
    if !cp.complete {
        return Err(McpError::internal_error(
            "libcpg DSM core-periphery classification was incomplete for a complete analysis",
            None,
        ));
    }
    let cyclic_core_nodes = remap_dense_nodes(&cp.cyclic_core, &back_map)?;

    // Class counts.
    let mut counts = [0usize; 4]; // core, shared, control, peripheral
    for c in &cp.classes {
        let i = match c {
            CorePeriphery::Core => 0,
            CorePeriphery::Shared => 1,
            CorePeriphery::Control => 2,
            CorePeriphery::Peripheral => 3,
        };
        counts[i] += 1;
    }

    // Per-node rows enriched with visibility metrics + class, for ranking.
    let mut rows: Vec<(usize, usize, usize, CorePeriphery, serde_json::Value)> = back_map
        .iter()
        .copied()
        .enumerate()
        .filter_map(|(i, ni)| {
            g.node_weight(ni).map(|m| {
                (
                    dsm.visibility_fan_in[i],
                    dsm.visibility_fan_out[i],
                    i,
                    cp.classes[i],
                    m.to_json(),
                )
            })
        })
        .collect();

    // Top by VFI (most depended-upon — change-risk hubs).
    rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.2.cmp(&b.2)));
    let top_fan_in: Vec<_> = rows
        .iter()
        .take(limit)
        .map(|(vfi, vfo, _, class, node)| {
            json!({ "node": node, "class": class.as_str(),
                    "visibility_fan_in": vfi, "visibility_fan_out": vfo })
        })
        .collect();

    // Top by VFO (widest blast radius — a change here reaches the most code).
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
    let top_fan_out: Vec<_> = rows
        .iter()
        .take(limit)
        .map(|(vfi, vfo, _, class, node)| {
            json!({ "node": node, "class": class.as_str(),
                    "visibility_fan_in": vfi, "visibility_fan_out": vfo })
        })
        .collect();

    // Cyclic-core members (resolve indices → node labels).
    let cyclic_core: Vec<_> = cyclic_core_nodes
        .iter()
        .take(limit)
        .filter_map(|&node| g.node_weight(node).map(|m| m.to_json()))
        .collect();

    let pc = dsm.propagation_cost;
    let pc_band = if pc < 0.05 {
        "low (loosely coupled / well-decoupled)"
    } else if pc < 0.20 {
        "moderate"
    } else {
        "high (a change ripples across much of the system)"
    };

    json_result(&json!({
        "project": params.project,
        "scope": scope,
        "node_count": n,
        "propagation_cost": format!("{:.4}", pc),
        "propagation_cost_band": pc_band,
        "vfi_threshold": format!("{:.1}", cp.vfi_threshold),
        "vfo_threshold": format!("{:.1}", cp.vfo_threshold),
        "class_counts": {
            "core": counts[0],
            "shared": counts[1],
            "control": counts[2],
            "peripheral": counts[3],
        },
        "cyclic_core_size": cp.cyclic_core.len(),
        "cyclic_core": cyclic_core,
        "top_by_visibility_fan_in": top_fan_in,
        "top_by_visibility_fan_out": top_fan_out,
        "guidance": "Propagation cost is the density of the transitive-closure (visibility) matrix — \
            the average fraction of the system reachable from a random file; lower is more loosely \
            coupled. The MacCormack quadrants split files by visibility fan-in (VFI = how much of the \
            system can reach this file) and fan-out (VFO = how much this file can reach), at the median: \
            Core (hub, high both), Shared (utility, high VFI), Control (orchestrator, high VFO), \
            Peripheral (leaf). A large `cyclic_core` (the dominant SCC) is the classic 'hidden structure' \
            risk — break it with `circular_dependencies` / `recommend_module_split`. High-VFO files are \
            the widest blast radius for a change; high-VFI files concentrate change risk."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaps_dense_cyclic_core_to_petgraph_nodes_in_kernel_order() {
        let back_map = [NodeIndex::new(3), NodeIndex::new(11), NodeIndex::new(29)];

        assert_eq!(
            remap_dense_nodes(&[0, 2], &back_map).expect("known dense identifiers"),
            vec![NodeIndex::new(3), NodeIndex::new(29)]
        );
    }

    #[test]
    fn rejects_unknown_dense_cyclic_core_node() {
        assert!(
            remap_dense_nodes(&[0, 2], &[NodeIndex::new(7), NodeIndex::new(13)]).is_err(),
            "an out-of-range libcpg cyclic-core identifier must not be silently omitted"
        );
    }

    #[test]
    fn incomplete_payload_distinguishes_resource_cap_from_malformed_projection() {
        let capped = incomplete_dsm_payload("project", "file", MAX_DSM_NODES + 1, true);
        assert_eq!(capped["project"], "project");
        assert_eq!(capped["scope"], "file");
        assert_eq!(
            capped["node_count"].as_u64(),
            u64::try_from(MAX_DSM_NODES + 1).ok()
        );
        assert_eq!(capped["complete"], false);
        assert_eq!(capped["capped"], true);
        assert_eq!(
            capped["max_nodes"].as_u64(),
            u64::try_from(MAX_DSM_NODES).ok()
        );
        assert!(
            capped["guidance"]
                .as_str()
                .expect("capped guidance")
                .contains("narrow the graph scope")
        );

        let malformed = incomplete_dsm_payload("project", "function", 4, false);
        assert_eq!(malformed["complete"], false);
        assert_eq!(malformed["capped"], false);
        assert!(
            malformed["guidance"]
                .as_str()
                .expect("malformed guidance")
                .contains("rebuild the graph index")
        );
    }
}
