//! `tool_recommend_layering` — infer architectural layers from the import DAG.
//!
//! Libcpg contracts strongly connected components, computes longest-path
//! condensation levels, reverses them into bottom-first architectural layers,
//! and classifies cyclic and skip-layer dependencies. The requested layer
//! count only coarsens adjacent canonical levels for bounded presentation; it
//! never changes SCC membership or invents a different dependency ordering.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::time::Instant;

use libcpg::LayeringViolationKind;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, Content};
use serde_json::json;
use tracing::debug;

use crate::context::SystemContext;
use crate::graph::libcpg_adapter::{ProjectedLayeringReport, infer_layering};
use crate::mcp::server::*;
use crate::mcp::tools::fix_actions::{
    EstimatedEffort, FixAction, PathRange, RecommendedFix, TargetPath,
};
use crate::mcp::tools::fix_helpers::{load_import_graph, lookup_project_id};

const DEFAULT_LAYER_NAMES_4: &[&str] = &["data", "domain", "service", "api"];

pub async fn tool_recommend_layering(
    ctx: &SystemContext,
    params: RecommendLayeringParams,
) -> Result<CallToolResult, McpError> {
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    ctx.stats().layering_scans.fetch_add(1, Ordering::Relaxed);

    let requested_layers = params.num_layers.unwrap_or(4).max(2);
    let severity_threshold = params.severity_threshold.as_deref().unwrap_or("medium");
    if !matches!(severity_threshold, "low" | "medium" | "high" | "critical") {
        return Err(McpError::invalid_params(
            format!(
                "Unknown severity_threshold '{severity_threshold}': expected low | medium | high | critical"
            ),
            None,
        ));
    }
    let limit = params.limit.unwrap_or(50).clamp(1, 500) as usize;

    debug!(
        tool = "recommend_layering",
        project = %params.project,
        requested_layers,
        severity_threshold,
        limit,
        "MCP tool invoked",
    );

    let project_id = lookup_project_id(ctx, &params.project)
        .await?
        .ok_or_else(|| {
            McpError::invalid_params(format!("Project not found: {}", params.project), None)
        })?;
    let bundle = load_import_graph(ctx, project_id).await?;
    if bundle.graph.node_count() == 0 {
        return json_response(json!({
            "proposed_layers": [],
            "violation_count": 0,
            "total_violation_count": 0,
            "violations": [],
            "parameters": parameters_echo(&params, requested_layers, 0, 0, severity_threshold, limit),
            "guidance": "Empty import graph — nothing to layer.",
            "health": health_envelope(false, false),
        }));
    }

    let report = infer_layering(&bundle.graph.graph).map_err(|error| {
        McpError::internal_error(format!("libcpg layering analysis failed: {error}"), None)
    })?;
    let inferred_layers = report.layers.len();
    let display_layers = requested_layers.min(inferred_layers.max(1));
    let component_layer = report
        .layer_of
        .iter()
        .map(|&layer| coarsen_layer(layer, inferred_layers, display_layers))
        .collect::<Vec<_>>();
    let layer_names = layer_names(&params, display_layers);

    let mut components_by_layer = vec![Vec::new(); display_layers];
    for (component, &layer) in component_layer.iter().enumerate() {
        components_by_layer[layer].push(component);
    }
    let proposed_layers = components_by_layer
        .iter()
        .enumerate()
        .map(|(layer, components)| {
            let mut modules = BTreeSet::new();
            let mut file_count = 0usize;
            for &component in components {
                for &node in &report.components[component] {
                    if let Some(file) = bundle.graph.graph.node_weight(node) {
                        modules.insert(file.module.clone());
                        file_count += 1;
                    }
                }
            }
            json!({
                "layer_index": layer,
                "name": layer_names[layer],
                "components": components,
                "modules": modules,
                "file_count": file_count,
            })
        })
        .collect::<Vec<_>>();

    let threshold = severity_rank(severity_threshold);
    let mut violations = Vec::new();
    for violation in &report.violations {
        let source_layer = component_layer[violation.source_component];
        let target_layer = component_layer[violation.target_component];
        let (kind, severity, action) = match violation.kind {
            LayeringViolationKind::CyclicComponent => {
                ("cyclic_component", "critical", FixAction::RemoveDependency)
            }
            LayeringViolationKind::SkipLayer if source_layer > target_layer.saturating_add(1) => (
                "downward_skip_layer",
                skip_severity(source_layer - target_layer),
                FixAction::AddAntiCorruptionLayer,
            ),
            LayeringViolationKind::Upward if source_layer < target_layer => {
                ("upward_dependency", "high", FixAction::InvertDependency)
            }
            LayeringViolationKind::SkipLayer | LayeringViolationKind::Upward => continue,
        };
        if severity_rank(severity) < threshold {
            continue;
        }

        let (source_node, target_node) = component_witness(
            &bundle.graph.graph,
            &report,
            violation.source_component,
            violation.target_component,
        )
        .ok_or_else(|| {
            McpError::internal_error(
                "libcpg layering witness has no corresponding import-graph component edge",
                None,
            )
        })?;
        let source_path = bundle.graph.graph[source_node].relative_path.clone();
        let target_path = bundle.graph.graph[target_node].relative_path.clone();
        let source_layer_name = layer_names[source_layer].clone();
        let target_layer_name = layer_names[target_layer].clone();
        let mut fix = RecommendedFix::new(action, params.project.clone())
            .with_confidence(0.75)
            .with_effort(EstimatedEffort::Medium)
            .add_location(PathRange {
                path: source_path.clone(),
                start_line: 1,
                end_line: 1,
            });
        fix = match action {
            FixAction::AddAntiCorruptionLayer => {
                let acl_path = derive_acl_filename(&target_path, &source_layer_name);
                fix.add_target(TargetPath {
                    suggested_new_path: Some(acl_path.clone()),
                    ..Default::default()
                })
                .add_step(format!(
                    "Insert an anti-corruption layer at {acl_path}; {source_path} depends on that boundary instead of reaching directly into {target_path}."
                ))
            }
            FixAction::InvertDependency => fix.add_step(format!(
                "Invert the dependency from {source_path} to {target_path} by declaring the abstraction in the lower layer and implementing it in the upper layer."
            )),
            FixAction::RemoveDependency => fix.add_step(format!(
                "Break the cyclic SCC by removing or inverting the dependency from {source_path} to {target_path}."
            )),
            _ => unreachable!("layering selects only three fix actions"),
        };
        violations.push(json!({
            "source": source_path,
            "target": target_path,
            "source_component": violation.source_component,
            "target_component": violation.target_component,
            "source_layer": source_layer_name,
            "target_layer": target_layer_name,
            "layers_crossed": source_layer.abs_diff(target_layer),
            "severity": severity,
            "kind": kind,
            "recommended_fix": serde_json::to_value(fix).map_err(|error| {
                McpError::internal_error(format!("Fix serialization failed: {error}"), None)
            })?,
        }));
    }
    let total_violation_count = violations.len();
    let truncated = total_violation_count > limit;
    violations.truncate(limit);

    let effect_breakdown = match ctx.db().pool() {
        Some(pool) => crate::mcp::tools::sema_helpers::effects::effect_counts(pool, project_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(effect, count)| json!({ "effect": effect, "count": count }))
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };

    let result = json!({
        "effect_breakdown": effect_breakdown,
        "proposed_layers": proposed_layers,
        "violation_count": violations.len(),
        "total_violation_count": total_violation_count,
        "truncated": truncated,
        "violations": violations,
        "parameters": parameters_echo(
            &params,
            requested_layers,
            inferred_layers,
            display_layers,
            severity_threshold,
            limit,
        ),
        "guidance": format!(
            "Libcpg inferred {inferred_layers} exact SCC-condensation levels and coarsened adjacent levels into {display_layers} displayed layers. Cyclic SCCs and dependencies that still skip displayed layers require repair."
        ),
        "health": health_envelope(true, true),
    });
    debug!(
        tool = "recommend_layering",
        inferred_layers,
        display_layers,
        violations = violations.len(),
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );
    json_response(result)
}

fn component_witness<N, E>(
    graph: &DiGraph<N, E>,
    report: &ProjectedLayeringReport,
    source_component: usize,
    target_component: usize,
) -> Option<(NodeIndex, NodeIndex)> {
    graph
        .edge_references()
        .filter_map(|edge| {
            let source = edge.source();
            let target = edge.target();
            (report.component_by_node.get(&source) == Some(&source_component)
                && report.component_by_node.get(&target) == Some(&target_component))
            .then_some((source, target))
        })
        .min_by_key(|(source, target)| (source.index(), target.index()))
}

fn coarsen_layer(layer: u32, inferred_layers: usize, display_layers: usize) -> usize {
    if inferred_layers == 0 || display_layers == 0 {
        return 0;
    }
    (layer as usize * display_layers / inferred_layers).min(display_layers - 1)
}

fn layer_names(params: &RecommendLayeringParams, display_layers: usize) -> Vec<String> {
    params
        .layer_names
        .as_ref()
        .filter(|names| names.len() == display_layers)
        .cloned()
        .unwrap_or_else(|| {
            if display_layers == DEFAULT_LAYER_NAMES_4.len() {
                DEFAULT_LAYER_NAMES_4
                    .iter()
                    .map(|name| (*name).to_string())
                    .collect()
            } else {
                (0..display_layers)
                    .map(|layer| format!("layer_{layer}"))
                    .collect()
            }
        })
}

fn skip_severity(layers_crossed: usize) -> &'static str {
    match layers_crossed {
        0 | 1 => "low",
        2 => "medium",
        3 => "high",
        _ => "critical",
    }
}

fn severity_rank(severity: &str) -> u8 {
    match severity {
        "critical" => 4,
        "high" => 3,
        "medium" => 2,
        "low" => 1,
        _ => 0,
    }
}

fn derive_acl_filename(target_path: &str, source_layer_name: &str) -> String {
    let basename = target_path.rsplit('/').next().unwrap_or(target_path);
    let (stem, extension) = basename.rsplit_once('.').unwrap_or((basename, ""));
    let directory = target_path
        .rsplit_once('/')
        .map(|(path, _)| path)
        .unwrap_or("");
    let basename = if extension.is_empty() {
        format!("{source_layer_name}_{stem}_acl")
    } else {
        format!("{source_layer_name}_{stem}_acl.{extension}")
    };
    if directory.is_empty() {
        basename
    } else {
        format!("{directory}/{basename}")
    }
}

fn parameters_echo(
    params: &RecommendLayeringParams,
    requested_layers: usize,
    inferred_layers: usize,
    display_layers: usize,
    severity_threshold: &str,
    limit: usize,
) -> serde_json::Value {
    json!({
        "project": params.project,
        "requested_layers": requested_layers,
        "inferred_layers": inferred_layers,
        "display_layers": display_layers,
        "severity_threshold": severity_threshold,
        "limit": limit,
        "layer_names": params.layer_names,
    })
}

fn health_envelope(graph_present: bool, layering_complete: bool) -> serde_json::Value {
    json!({
        "graph_stale": !graph_present,
        "layering_complete": layering_complete,
    })
}

fn json_response(value: serde_json::Value) -> Result<CallToolResult, McpError> {
    let json = serde_json::to_string_pretty(&value).map_err(|error| {
        McpError::internal_error(format!("Serialization failed: {error}"), None)
    })?;
    Ok(CallToolResult::success(vec![Content::text(json)]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn derive_acl_filename_inserts_layer_and_acl() {
        assert_eq!(
            derive_acl_filename("src/data/pg.rs", "ui"),
            "src/data/ui_pg_acl.rs"
        );
        assert_eq!(derive_acl_filename("Makefile", "ui"), "ui_Makefile_acl");
    }

    #[test]
    fn coarsening_is_bottom_first_and_uses_every_display_bucket() {
        assert_eq!(
            (0..5)
                .map(|layer| coarsen_layer(layer, 5, 3))
                .collect::<Vec<_>>(),
            vec![0, 0, 1, 1, 2]
        );
    }

    proptest! {
        #[test]
        fn coarsening_is_monotone_and_bounded(
            inferred in 1usize..200,
            requested in 1usize..200,
        ) {
            let displayed = requested.min(inferred);
            let layers = (0..inferred)
                .map(|layer| coarsen_layer(layer as u32, inferred, displayed))
                .collect::<Vec<_>>();
            prop_assert_eq!(layers[0], 0);
            prop_assert_eq!(*layers.last().expect("non-empty"), displayed - 1);
            prop_assert!(layers.windows(2).all(|pair| pair[0] <= pair[1]));
            prop_assert!(layers.iter().all(|&layer| layer < displayed));
        }
    }
}
