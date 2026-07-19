//! `polyglot_references` — cross-language (Rholang / MeTTa ↔ Rust) reference
//! lookup (P7f, design ADR-041 §12).
//!
//! Answers the two motivating questions directly off `polyglot_links` (+ the
//! `sync_ops` send-sites): "which Rholang contract calls this Rust host fn?"
//! (`direction=callers_of_target`, anchor the Rust/URI target) and "which MeTTa
//! rule maps to this Rholang name?" (`direction=targets_of_source`, or anchor the
//! Rholang target). Read-only; each side is anchored to a real `file:line` so
//! results chain into `program_slice` / `data_flow_query` across the boundary.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use crate::context::SystemContext;
use crate::db::queries::{
    PolyglotLinkFilter, load_links_callers_of_target, load_links_targets_of_source,
    load_polyglot_send_sites,
};
use crate::mcp::server::{PolyglotAnchor, PolyglotReferencesParams};
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err};

pub async fn tool_polyglot_references(
    ctx: &SystemContext,
    params: PolyglotReferencesParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let pool = pool_or_err(ctx)?;

    let direction = match params.direction.as_deref() {
        Some("targets_of_source") => "targets_of_source",
        _ => "callers_of_target",
    };
    let min_confidence = params.min_confidence.unwrap_or(0.0).clamp(0.0, 1.0) as f32;
    let limit = params.limit.unwrap_or(100).clamp(1, 1000);
    let include_send_sites = params.include_send_sites.unwrap_or(false);

    // The anchor names the side being *fixed* by the query.
    let anchor: Option<PolyglotAnchor> = match direction {
        "targets_of_source" => params.source.clone(),
        _ => params.target.clone(),
    };

    let mut filter = PolyglotLinkFilter {
        link_kind: params.link_kind.clone(),
        min_confidence,
        limit,
        ..Default::default()
    };
    if let Some(a) = &anchor {
        filter.language = a.language.clone();
        // A URI and a bare foreign name both live in target_raw (target side) /
        // source_name (source side) — the `raw_or_name` predicate.
        filter.raw_or_name = a.rholang_uri.clone().or_else(|| a.name.clone());
        filter.symbol_name = a.symbol.as_deref().map(bare_symbol_name);
        if let Some(fp) = &a.file_path {
            // Resolve the path to a file id; an unresolved path must match NOTHING
            // (a sentinel non-existent id), not silently drop the predicate.
            let resolved = resolve_file_id(pool, fp, a.project.as_deref())
                .await
                .map_err(db_err)?;
            filter.file_id = Some(resolved.unwrap_or(-1));
        }
    }

    let links = match direction {
        "targets_of_source" => load_links_targets_of_source(pool, &filter).await,
        _ => load_links_callers_of_target(pool, &filter).await,
    }
    .map_err(db_err)?;

    // Optionally join sync_ops for the exact send/recv lines of each source
    // Rholang binding (batched — never N+1).
    let send_sites: HashMap<(i64, String), Vec<Value>> = if include_send_sites && !links.is_empty()
    {
        let mut file_ids: Vec<i64> = links.iter().map(|l| l.source_file_id).collect();
        file_ids.sort_unstable();
        file_ids.dedup();
        let mut names: Vec<String> = links.iter().map(|l| l.source_name.clone()).collect();
        names.sort();
        names.dedup();
        let sites = load_polyglot_send_sites(pool, &file_ids, &names)
            .await
            .map_err(db_err)?;
        let mut map: HashMap<(i64, String), Vec<Value>> = HashMap::new();
        for s in sites {
            map.entry((s.source_file_id, s.channel.clone()))
                .or_default()
                .push(json!({ "line": s.line, "op": s.op_kind, "channel": s.channel }));
        }
        map
    } else {
        HashMap::new()
    };

    let out_links: Vec<Value> = links
        .iter()
        .map(|l| {
            let mut source = json!({
                "language": l.source_language,
                "project": l.source_project,
                "file": l.source_file_path,
                "line": l.source_line,
                "name": l.source_name,
                "symbol": l.source_symbol_name,
                "binding_id": l.source_binding_id,
            });
            if include_send_sites {
                let sites = send_sites
                    .get(&(l.source_file_id, l.source_name.clone()))
                    .cloned()
                    .unwrap_or_default();
                source["send_sites"] = json!(sites);
            }
            json!({
                "source": source,
                "target": {
                    "language": l.target_language,
                    "project": l.target_project,
                    "project_id": l.target_project_id,
                    "file": l.target_file_path,
                    "symbol": l.target_symbol_name,
                    "raw": l.target_raw,
                },
                "link_kind": l.link_kind,
                "confidence": l.confidence,
            })
        })
        .collect();

    json_result(&json!({
        "direction": direction,
        "link_count": out_links.len(),
        "links": out_links,
    }))
}

/// The bare symbol name — the last `::`-separated segment — so a qualified anchor
/// (`f1r3node::…::std_out`) matches the DB's bare `file_symbols.name`.
fn bare_symbol_name(s: &str) -> String {
    s.rsplit("::").next().unwrap_or(s).trim().to_string()
}

/// Resolve `(relative_path[, project])` to a single `indexed_files.id`.
async fn resolve_file_id(
    pool: &sqlx::PgPool,
    relative_path: &str,
    project: Option<&str>,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(
        "SELECT f.id
           FROM indexed_files f
           LEFT JOIN projects p ON p.id = f.project_id
          WHERE f.relative_path = $1 AND ($2::text IS NULL OR p.name = $2)
          LIMIT 1",
    )
    .bind(relative_path)
    .bind(project)
    .fetch_optional(pool)
    .await
}

fn db_err(e: sqlx::Error) -> McpError {
    McpError::internal_error(format!("polyglot_references query failed: {e}"), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_symbol_name_takes_last_segment() {
        assert_eq!(
            bare_symbol_name("f1r3node::rho_runtime::std_out"),
            "std_out"
        );
        assert_eq!(bare_symbol_name("double"), "double");
        assert_eq!(bare_symbol_name(" a::b "), "b");
    }
}
