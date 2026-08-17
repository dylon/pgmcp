//! Multi-resolution PageRank over a project's import graph.
//!
//! The tool separates file importance into three views: a global PageRank over
//! every indexed file, an intra-community PageRank within each community found
//! by [Louvain modularity maximization], and an inter-community PageRank over a
//! graph whose nodes represent whole communities ("supernodes"). Its combined
//! score is the intra-community score multiplied by one plus the
//! inter-community score, so locally important files in globally important
//! communities rise together.
//!
//! PageRank follows the random-surfer construction described by
//! [Brin and Page](https://doi.org/10.1016/S0169-7552(98)00110-X). All three
//! PageRank evaluations use libcpg's deterministic compressed-sparse-row graph
//! kernel; pgmcp retains petgraph node identities for response construction.
//!
//! [Louvain modularity maximization]: https://doi.org/10.1088/1742-5468/2008/10/P10008

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::Ordering;

use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::{louvain_communities, pagerank};
use crate::graph::types::{EdgeWeight, FileNode};
use crate::mcp::server::MultiResolutionPagerankParams;
use crate::mcp::tools::fix_helpers::load_import_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};

const PAGERANK_OPTIONS: libcpg::PageRankOptions = libcpg::PageRankOptions {
    damping: 0.85,
    max_iterations: 100,
    tolerance: 1.0e-6,
};

pub async fn tool_multi_resolution_pagerank(
    ctx: &SystemContext,
    params: MultiResolutionPagerankParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "multi_resolution_pagerank", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let bundle = load_import_graph(ctx, project_id).await?;
    let limit = params.limit.unwrap_or(50);

    let graph = &bundle.graph.graph;
    let louv = louvain_communities(graph, 1.0).map_err(|error| {
        McpError::internal_error(
            format!("libcpg Louvain community detection failed: {error}"),
            None,
        )
    })?;
    let global_pr: HashMap<_, _> = pagerank(graph, PAGERANK_OPTIONS)
        .map_err(|error| {
            McpError::internal_error(
                format!("libcpg global PageRank analysis failed: {error}"),
                None,
            )
        })?
        .scores
        .into_iter()
        .collect();

    // Invert node-to-community assignments in graph order, then build each
    // induced subgraph in stable NodeIndex order.
    let comm_for_node = louv.communities.clone();
    let mut members_by_cid: BTreeMap<usize, Vec<NodeIndex>> = BTreeMap::new();
    for node in graph.node_indices() {
        let cid = comm_for_node.get(&node).copied().ok_or_else(|| {
            McpError::internal_error(
                format!(
                    "Louvain analysis omitted graph node {} from its community assignment",
                    node.index()
                ),
                None,
            )
        })?;
        members_by_cid.entry(cid).or_default().push(node);
    }
    for members in members_by_cid.values_mut() {
        members.sort_by_key(|node| node.index());
    }

    let total_communities = members_by_cid.len();
    let mut intra: HashMap<NodeIndex, f64> = HashMap::new();
    for members in members_by_cid.values() {
        let mut sub: DiGraph<FileNode, EdgeWeight> = DiGraph::new();
        let mut projected_by_original: HashMap<NodeIndex, NodeIndex> = HashMap::new();
        for &member in members {
            let file = graph.node_weight(member).cloned().ok_or_else(|| {
                McpError::internal_error(
                    format!("community contains absent graph node {}", member.index()),
                    None,
                )
            })?;
            projected_by_original.insert(member, sub.add_node(file));
        }
        for edge in graph.edge_references() {
            if let (Some(&source), Some(&target)) = (
                projected_by_original.get(&edge.source()),
                projected_by_original.get(&edge.target()),
            ) {
                sub.add_edge(source, target, edge.weight().clone());
            }
        }
        let sub_pr: HashMap<_, _> = pagerank(&sub, PAGERANK_OPTIONS)
            .map_err(|error| {
                McpError::internal_error(
                    format!("libcpg intra-community PageRank analysis failed: {error}"),
                    None,
                )
            })?
            .scores
            .into_iter()
            .collect();
        for (&original, &projected) in &projected_by_original {
            let score = sub_pr.get(&projected).copied().ok_or_else(|| {
                McpError::internal_error(
                    format!(
                        "libcpg intra-community PageRank omitted projected node {}",
                        projected.index()
                    ),
                    None,
                )
            })?;
            intra.insert(original, score);
        }
    }

    // Collapse cross-community topology into a deterministic simple graph.
    // PageRank is unweighted, so duplicate cross-community edges carry no
    // additional transition mass.
    let mut super_graph: DiGraph<usize, ()> = DiGraph::new();
    let mut super_node_by_cid: HashMap<usize, NodeIndex> = HashMap::new();
    for &cid in members_by_cid.keys() {
        super_node_by_cid.insert(cid, super_graph.add_node(cid));
    }
    let mut inter_edges = BTreeSet::new();
    for edge in graph.edge_references() {
        if let (Some(&source_cid), Some(&target_cid)) = (
            comm_for_node.get(&edge.source()),
            comm_for_node.get(&edge.target()),
        ) && source_cid != target_cid
        {
            inter_edges.insert((source_cid, target_cid));
        }
    }
    for (source_cid, target_cid) in inter_edges {
        super_graph.add_edge(
            super_node_by_cid[&source_cid],
            super_node_by_cid[&target_cid],
            (),
        );
    }
    let inter_pr: HashMap<_, _> = pagerank(&super_graph, PAGERANK_OPTIONS)
        .map_err(|error| {
            McpError::internal_error(
                format!("libcpg inter-community PageRank analysis failed: {error}"),
                None,
            )
        })?
        .scores
        .into_iter()
        .map(|(node, score)| (super_graph[node], score))
        .collect();

    let mut rows: Vec<(String, f64, f64, f64, f64)> = Vec::new();
    for node in graph.node_indices() {
        let path = graph
            .node_weight(node)
            .map(|file| file.relative_path.clone())
            .ok_or_else(|| {
                McpError::internal_error(
                    format!("graph node {} has no file payload", node.index()),
                    None,
                )
            })?;
        let cid = comm_for_node[&node];
        let global = global_pr[&node];
        let local = intra[&node];
        let inter = inter_pr[&cid];
        let combined = local * (1.0 + inter);
        rows.push((path, global, local, inter, combined));
    }
    rows.sort_by(|left, right| {
        right
            .4
            .total_cmp(&left.4)
            .then_with(|| left.0.cmp(&right.0))
    });
    rows.truncate(limit.max(0) as usize);
    let files: Vec<_> = rows
        .iter()
        .map(|(p, g, intra, inter, comb)| {
            json!({
                "file": p,
                "global_pagerank": g,
                "intra_community": intra,
                "inter_community": inter,
                "combined_score": comb,
            })
        })
        .collect();
    // Shadow-ASR channel (Phase D2b): per-effect symbol-count breakdown
    // for the project. Universal enrichment — every tool benefits from
    // surfacing the effect distribution alongside its primary output.
    // Gracefully degrades to empty when the project lookup or
    // shadow-ASR data isn't populated.
    let effect_breakdown: Vec<serde_json::Value> = (async {
        let Some(pool) = ctx.db().pool() else {
            return Vec::new();
        };
        let project_id_opt: Option<i32> =
            sqlx::query_scalar("SELECT id FROM projects WHERE name = $1")
                .bind(&params.project)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);
        match project_id_opt {
            Some(pid) => crate::mcp::tools::sema_helpers::effects::effect_counts(pool, pid)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|(eff, count)| serde_json::json!({ "effect": eff, "count": count }))
                .collect(),
            None => Vec::new(),
        }
    })
    .await;

    json_result(&json!({
        "effect_breakdown": effect_breakdown,
        "project": params.project,
        "communities": total_communities,
        "modularity": louv.modularity,
        "files": files,
        "guidance": "Multi-resolution PageRank distinguishes within-module importance (intra) from module importance (inter). Both leaders and bridges become visible."
    }))
}
