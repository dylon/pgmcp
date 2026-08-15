//! `tool_hits` — Kleinberg HITS hubs & authorities (graph-roadmap Phase 2.6).
//!
//! Over the file import graph or the function call graph: separates
//! *orchestrators* (hubs — point to many good authorities) from *utilities*
//! (authorities — pointed to by many good hubs), a distinction PageRank
//! conflates into a single score.

use std::sync::atomic::Ordering;

use libcpg::{CentralityScores, IterationOptions};
use petgraph::graph::NodeIndex;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::to_projection;
use crate::mcp::server::HitsParams;
use crate::mcp::tools::graph_scope::load_scoped_graph;
use crate::mcp::tools::sota_helpers::{json_result, project_id_or_err};

fn ranked_scores(
    scores: &CentralityScores,
    back_map: &[NodeIndex],
    limit: usize,
) -> Result<Vec<(NodeIndex, f64)>, McpError> {
    if scores.nodes.len() != scores.scores.len() {
        return Err(McpError::internal_error(
            "libcpg HITS returned misaligned node and score vectors",
            None,
        ));
    }
    let mut ranked = scores
        .nodes
        .iter()
        .copied()
        .zip(scores.scores.iter().copied())
        .map(|(node, score)| {
            back_map
                .get(node.as_u32() as usize)
                .copied()
                .map(|mapped| (mapped, score))
                .ok_or_else(|| {
                    McpError::internal_error(
                        format!("libcpg HITS returned unknown dense node {}", node.as_u32()),
                        None,
                    )
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.index().cmp(&b.0.index()))
    });
    ranked.truncate(limit);
    Ok(ranked)
}

pub async fn tool_hits(
    ctx: &SystemContext,
    params: HitsParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "hits", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project_id = project_id_or_err(ctx, &params.project).await?;
    let scope = params.scope.as_deref().unwrap_or("file");
    let limit = params.limit.unwrap_or(25).clamp(1, 500) as usize;

    let g = load_scoped_graph(ctx, project_id, scope).await?;
    let (projection, back_map) = to_projection(&g, |_| 1.0);
    let result = libcpg::hits(
        &projection,
        IterationOptions {
            max_iterations: 100,
            tolerance: 1.0e-8,
        },
    );

    let top = |scores: &CentralityScores| -> Result<Vec<_>, McpError> {
        Ok(ranked_scores(scores, &back_map, limit)?
            .into_iter()
            .filter_map(|(ni, s)| {
                g.node_weight(ni).map(|m| {
                    let mut obj = m.to_json();
                    if let Some(map) = obj.as_object_mut() {
                        map.insert("score".into(), json!(s));
                    }
                    obj
                })
            })
            .collect())
    };

    let hubs = top(&result.hubs)?;
    let authorities = top(&result.authorities)?;

    json_result(&json!({
        "project": params.project,
        "scope": scope,
        "hubs": hubs,
        "authorities": authorities,
        "guidance": "HITS separates two roles PageRank blends: hubs point to many important nodes \
            (orchestrators / entry points / composition roots), authorities are pointed to by many \
            important nodes (core utilities / foundational modules). On a call graph, top hubs are the \
            functions that drive the most machinery; top authorities are the load-bearing leaves \
            everything funnels into. Read top authorities first to learn the core; treat top hubs as the \
            risky change-amplifiers."
    }))
}

#[cfg(test)]
mod tests {
    use libcpg::{CentralityKind, NodeId};

    use super::*;

    fn scores(nodes: Vec<NodeId>, values: Vec<f64>) -> CentralityScores {
        CentralityScores {
            kind: CentralityKind::HitsHub,
            nodes,
            scores: values,
            iterations: 3,
            converged: true,
        }
    }

    #[test]
    fn ranks_remapped_dense_scores_by_value_then_petgraph_index() {
        let back_map = [NodeIndex::new(9), NodeIndex::new(2), NodeIndex::new(7)];
        let result = ranked_scores(
            &scores(
                vec![NodeId::new(0), NodeId::new(1), NodeId::new(2)],
                vec![0.25, 0.75, 0.75],
            ),
            &back_map,
            2,
        )
        .expect("aligned dense scores");

        assert_eq!(
            result,
            vec![(NodeIndex::new(2), 0.75), (NodeIndex::new(7), 0.75)]
        );
    }

    #[test]
    fn rejects_misaligned_score_vectors() {
        let result = ranked_scores(
            &scores(vec![NodeId::new(0), NodeId::new(1)], vec![1.0]),
            &[NodeIndex::new(3), NodeIndex::new(4)],
            2,
        );

        assert!(result.is_err());
    }

    #[test]
    fn rejects_unknown_dense_nodes() {
        let result = ranked_scores(
            &scores(vec![NodeId::new(4)], vec![1.0]),
            &[NodeIndex::new(3)],
            1,
        );

        assert!(result.is_err());
    }
}
