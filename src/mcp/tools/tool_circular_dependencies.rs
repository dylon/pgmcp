//! `circular_dependencies` — canonical bounded import-cycle enumeration.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, Content};
use serde_json::json;
use tracing::debug;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::{self, CycleOptions};
use crate::mcp::server::*;
use crate::mcp::tools::fix_helpers::{load_import_graph, lookup_project_id, pool_or_err};

pub async fn tool_circular_dependencies(
    ctx: &SystemContext,
    params: CircularDependenciesParams,
) -> Result<CallToolResult, McpError> {
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    ctx.stats().cycle_scans.fetch_add(1, Ordering::Relaxed);

    let options = CycleOptions {
        max_length: params
            .max_cycle_length
            .unwrap_or(10)
            .clamp(1, libcpg::MAX_CYCLE_LENGTH as i32) as usize,
        max_cycles: params
            .max_cycles
            .unwrap_or(10_000)
            .clamp(0, libcpg::MAX_SIMPLE_CYCLES as i32) as usize,
    };

    debug!(
        tool = "circular_dependencies",
        project = %params.project,
        max_cycle_length = options.max_length,
        max_cycles = options.max_cycles,
        "MCP tool invoked",
    );

    let project_id = lookup_project_id(ctx, &params.project)
        .await?
        .ok_or_else(|| {
            McpError::invalid_params(format!("Project not found: {}", params.project), None)
        })?;
    let bundle = load_import_graph(ctx, project_id).await?;
    let graph = &bundle.graph.graph;

    let scc_count = libcpg_adapter::cyclic_component_count(graph);
    let cycle_set = libcpg_adapter::simple_cycles(graph, &options).map_err(|error| {
        McpError::internal_error(format!("Cycle enumeration failed: {error}"), None)
    })?;

    let cycle_json = |cycle: &[petgraph::graph::NodeIndex]| {
        let paths: Vec<&str> = cycle
            .iter()
            .map(|node| {
                graph
                    .node_weight(*node)
                    .expect("checked libcpg cycle node belongs to the source graph")
                    .relative_path
                    .as_str()
            })
            .collect();
        json!({
            "length": cycle.len(),
            "files": paths,
        })
    };
    let cycles: Vec<_> = cycle_set
        .cycles
        .iter()
        .map(|cycle| cycle_json(cycle))
        .collect();
    let first_dropped_cycle = cycle_set.first_dropped_cycle.as_deref().map(cycle_json);

    let pool = pool_or_err(ctx)?;
    let effect_counts: BTreeMap<_, _> =
        crate::mcp::tools::sema_helpers::effects::effect_counts(pool, project_id)
            .await
            .map_err(|error| {
                McpError::internal_error(format!("Effect-breakdown query failed: {error}"), None)
            })?
            .into_iter()
            .collect();
    let effect_breakdown: Vec<serde_json::Value> = effect_counts
        .into_iter()
        .map(|(effect, count)| json!({ "effect": effect, "count": count }))
        .collect();

    let result = json!({
        "effect_breakdown": effect_breakdown,
        "project": params.project,
        "max_cycle_length": cycle_set.max_length,
        "max_cycles": cycle_set.max_cycles,
        "scc_count": scc_count,
        "cycle_count": cycles.len(),
        "cycles": cycles,
        "truncated": cycle_set.truncated,
        "dropped_cycles": cycle_set.dropped_cycles,
        "first_dropped_cycle": first_dropped_cycle,
        "guidance": "Cycles are canonical: shortest first, then stable file identity, with each cycle rotated to its smallest stable file identity. Self-imports are length-one cycles. Break cycles through dependency inversion or interface extraction, then re-run this tool; if truncated is true, increase max_cycles only within the documented hard cap.",
        "rebaseline": "libcpg canonical cycle semantics replace pgmcp's former hash-order-dependent DFS: the hard maximum length is 32, self-loops are reported, and count-cap truncation is explicit.",
    });

    let json = serde_json::to_string_pretty(&result).map_err(|error| {
        McpError::internal_error(format!("Serialization failed: {error}"), None)
    })?;

    debug!(
        tool = "circular_dependencies",
        sccs = scc_count,
        cycles = cycle_set.cycles.len(),
        truncated = cycle_set.truncated,
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );

    Ok(CallToolResult::success(vec![Content::text(json)]))
}
