//! Code Property Graph service (P7b, design §7.3).
//!
//! A [`CodePropertyGraph`] is an ephemeral, per-file deep IR — the join of AST,
//! CFG, and intraprocedural DFG (Yamaguchi et al. 2014,
//! <https://doi.org/10.1109/SP.2014.44>) — built on demand by the external
//! `libcpg` crate. This module is the pgmcp-side integration seam: it builds or
//! loads a CPG for an indexed file, caches the serialized blob keyed by content
//! hash **and builder identity** (table `cpg_cache`, migrations v79 + v82), and
//! anchors CPG nodes back to pgmcp's persistent line/column model so the three
//! P7b tools (`program_slice`, `data_flow_query`, `structural_pattern_search`)
//! cite real `file:line:col`.
//!
//! The two layers are joined **only** by source ranges — the CPG never writes
//! into `symbol_references`; it reads pgmcp source and writes only `cpg_cache`.
//!
//! ## Storage decision (Occam, design §7.3 / D4)
//!
//! CPGs are large (~500 KB per 10k-node file) and cheaply re-derivable, so
//! materializing all ~21k indexed files (~10 GB) is the wrong trade. Instead the
//! cache warms lazily: [`CpgService::get`] serves a blob whose `content_sha`
//! still matches the file's current hash **and** whose `builder_sig` matches
//! [`cache::CPG_BUILDER_SIGNATURE`], else rebuilds and upserts. No cron.
//!
//! The builder half of that key is what keeps the cache honest across libcpg and
//! grammar upgrades: a content-addressed cache is sound only while the function
//! producing it is fixed (ADR-043 §4). The builder enables libcpg's bounded
//! call-resolution phase before DFG extraction, so cached graphs carry the
//! resolved targets and interprocedural value edges required by metrics and
//! taint. Bump the signature whenever libcpg, its grammar, or [`build`] changes;
//! the cache then invalidates once and re-warms.

pub mod analysis;
pub mod anchor;
pub mod build;
pub mod cache;
pub mod dataflow;
pub mod live;
pub mod pattern;
pub mod slice;

use libcpg::{CodePropertyGraph, CpgNodeKind, Language, NodeId};
use rmcp::ErrorData as McpError;
use sqlx::PgPool;

use crate::db::disk_read::{DiskReadOutcome, content_hash_i64, read_analysis_source_verified};
use anchor::LineIndex;

/// A built (or cache-loaded) Code Property Graph plus the source text and line
/// index needed to anchor its nodes back to `file:line:col`.
pub struct Cpg {
    /// The libcpg graph (AST + CFG + DFG). The per-function PDG is added on
    /// demand by the slicing backend.
    pub graph: CodePropertyGraph,
    /// The exact source the graph was built from (byte ranges index into this).
    pub source: String,
    /// Newline index over `source` for O(log n) byte↔line mapping.
    pub line_index: LineIndex,
    /// `indexed_files.id` this graph belongs to.
    pub file_id: i64,
    /// Project-relative path (for tool output's `file` field).
    pub relative_path: String,
    /// The libcpg language the graph was built for.
    pub language: Language,
}

/// Build-or-load service for per-file Code Property Graphs.
pub struct CpgService;

impl CpgService {
    /// Returns the CPG for `file_id`, building it (and caching the blob) on a
    /// miss and reusing the cached blob on a content-hash hit.
    ///
    /// Returns `Ok(None)` when pgmcp has no CPG backend for the file's language;
    /// the caller surfaces a benign
    /// "no CPG for this language" message. Errors are reserved for genuine
    /// failures (unknown `file_id`, unrecoverable/stale source, build failure).
    pub async fn get(pool: &PgPool, file_id: i64) -> Result<Option<Cpg>, McpError> {
        let row = sqlx::query_as::<_, (String, String, String, Option<String>, Option<i64>, Option<bool>, bool)>(
            "SELECT language, path, relative_path, content, content_hash, content_recoverable_from_disk, truncated \
             FROM indexed_files WHERE id = $1",
        )
        .bind(file_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("indexed_files lookup failed: {e}"), None))?;

        let Some((language, path, relative_path, content, content_hash, recoverable, truncated)) =
            row
        else {
            return Err(McpError::invalid_params(
                format!("no indexed file with id {file_id}"),
                None,
            ));
        };

        let Some(libcpg_lang) = build::map_language(&language) else {
            // Benign, by-design condition. Project-wide callers aggregate
            // these by language instead of emitting one warning per file.
            tracing::debug!(
                file_id,
                language = %language,
                "no libcpg Mode-A backend for this language"
            );
            return Ok(None);
        };

        let source = resolve_source(
            &path,
            content,
            content_hash,
            recoverable.unwrap_or(false),
            truncated,
        )?;
        // Always key the CPG cache by the bytes libcpg actually receives. Legacy
        // oversized rows carry a synthetic metadata fingerprint in the index;
        // that value must never become a graph-content identity.
        let content_sha = content_hash_i64(source.as_bytes()).to_string();

        // Cache probe: a blob is reused only if it was built from this source AND
        // by the current builder (`cache::CPG_BUILDER_SIGNATURE`, migration v82) —
        // a libcpg or grammar change must not serve stale graphs (ADR-043 §4).
        let cached = sqlx::query_as::<_, (String, Option<String>, Vec<u8>)>(
            "SELECT content_sha, builder_sig, cpg_blob FROM cpg_cache WHERE file_id = $1",
        )
        .bind(file_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| McpError::internal_error(format!("cpg_cache lookup failed: {e}"), None))?;

        if let Some((_, _, blob)) =
            cached.filter(|(sha, sig, _)| cache::is_cache_fresh(sha, sig.as_deref(), &content_sha))
        {
            match cache::deserialize_cpg(&blob) {
                Ok(graph) => {
                    return Ok(Some(Cpg {
                        graph,
                        line_index: LineIndex::new(&source),
                        source,
                        file_id,
                        relative_path,
                        language: libcpg_lang,
                    }));
                }
                Err(e) => {
                    // A corrupt/format-shifted blob is a degraded fallback
                    // *because* deserialization failed (ADR-021 → error!),
                    // handled by rebuilding below.
                    tracing::error!(
                        file_id,
                        error = %e,
                        "cached CPG blob failed to deserialize; rebuilding"
                    );
                }
            }
        }

        // Cache miss (or stale/corrupt): build fresh and upsert.
        let graph = build::build(&source, libcpg_lang)?;
        let node_count = graph.node_count() as i32;

        match cache::serialize_cpg(&graph) {
            Ok(blob) => {
                if let Err(e) = sqlx::query(
                    "INSERT INTO cpg_cache (file_id, content_sha, lang, cpg_blob, node_count, builder_sig) \
                     VALUES ($1, $2, $3, $4, $5, $6) \
                     ON CONFLICT (file_id) DO UPDATE SET \
                         content_sha = EXCLUDED.content_sha, \
                         lang        = EXCLUDED.lang, \
                         cpg_blob    = EXCLUDED.cpg_blob, \
                         node_count  = EXCLUDED.node_count, \
                         builder_sig = EXCLUDED.builder_sig, \
                         built_at    = NOW()",
                )
                .bind(file_id)
                .bind(&content_sha)
                .bind(language.as_str())
                .bind(&blob)
                .bind(node_count)
                .bind(cache::CPG_BUILDER_SIGNATURE)
                .execute(pool)
                .await
                {
                    // Caching is best-effort; a failed write must not fail the
                    // tool, but it is a caught IO failure (ADR-021 → error!).
                    tracing::error!(file_id, error = %e, "failed to persist CPG cache blob");
                }
            }
            Err(e) => {
                // A graph too large for the bounded cache remains valid for the
                // current request. Skipping persistence preserves the cache's
                // best-effort contract without weakening the decode boundary.
                tracing::error!(file_id, error = %e, "failed to serialize CPG cache blob");
            }
        }

        Ok(Some(Cpg {
            graph,
            line_index: LineIndex::new(&source),
            source,
            file_id,
            relative_path,
            language: libcpg_lang,
        }))
    }
}

/// Resolves the source text for an indexed file: prefers the stored `content`
/// column, else a hash-verified disk read (the asymmetric-storage fast path).
fn resolve_source(
    path: &str,
    content: Option<String>,
    content_hash: Option<i64>,
    recoverable: bool,
    truncated: bool,
) -> Result<String, McpError> {
    if let Some(c) = content {
        return Ok(c);
    }
    match read_analysis_source_verified(path, recoverable, content_hash, truncated) {
        DiskReadOutcome::Hit(s) => Ok(s),
        DiskReadOutcome::HashMismatch => Err(McpError::internal_error(
            format!("'{path}' changed on disk since indexing; re-index before building a CPG"),
            None,
        )),
        DiskReadOutcome::Missing => Err(McpError::internal_error(
            format!("'{path}' is missing on disk"),
            None,
        )),
        DiskReadOutcome::IoError => Err(McpError::internal_error(
            format!("failed to read '{path}' from disk"),
            None,
        )),
        DiskReadOutcome::NotRecoverable => Err(McpError::internal_error(
            format!("source for '{path}' is unavailable (not stored and not disk-recoverable)"),
            None,
        )),
    }
}

#[cfg(test)]
mod source_tests {
    use super::*;

    #[test]
    fn resolves_legacy_oversized_source_for_analysis() {
        let root = tempfile::tempdir().expect("temporary source directory");
        let path = root.path().join("oversized.rs");
        let source = "fn recursive() { recursive(); }\n";
        std::fs::write(&path, source).expect("write source");
        let metadata = std::fs::metadata(&path).expect("source metadata");
        let legacy_hash = crate::db::disk_read::legacy_metadata_content_hash(&metadata)
            .expect("legacy metadata identity");

        let resolved = resolve_source(
            path.to_str().expect("UTF-8 path"),
            None,
            Some(legacy_hash),
            false,
            true,
        )
        .expect("legacy oversized source should remain analyzable");

        assert_eq!(resolved, source);
    }
}

/// Resolves a `(project, file_path)` pair to an `(indexed_files.id, language)`
/// pair. `file_path` may be the project-relative path, the absolute path, or a
/// suffix of the absolute path. Returns `Ok(None)` when no file matches.
pub async fn resolve_file(
    pool: &PgPool,
    project_id: i32,
    file_path: &str,
) -> Result<Option<(i64, String)>, McpError> {
    let suffix = format!("%/{}", file_path.trim_start_matches('/'));
    sqlx::query_as::<_, (i64, String)>(
        "SELECT id, language FROM indexed_files \
         WHERE project_id = $1 AND (relative_path = $2 OR path = $2 OR path LIKE $3) \
         ORDER BY CASE WHEN relative_path = $2 THEN 0 WHEN path = $2 THEN 1 ELSE 2 END, length(path) \
         LIMIT 1",
    )
    .bind(project_id)
    .bind(file_path)
    .bind(suffix)
    .fetch_optional(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("file lookup failed: {e}"), None))
}

/// Best-effort qualified name of the innermost `file_symbols` definition whose
/// `[start_line, end_line]` span contains `line`, for the criterion's `symbol`
/// field. `scope_path` (added by v2) qualifies the name when present.
pub async fn enclosing_symbol(
    pool: &PgPool,
    file_id: i64,
    line: u32,
) -> Result<Option<String>, McpError> {
    let name = sqlx::query_scalar::<_, String>(
        "SELECT CASE \
             WHEN scope_path IS NOT NULL AND scope_path <> '' THEN scope_path || '::' || name \
             ELSE name END \
         FROM file_symbols \
         WHERE file_id = $1 AND start_line <= $2 AND end_line >= $2 \
         ORDER BY (end_line - start_line) ASC \
         LIMIT 1",
    )
    .bind(file_id)
    .bind(line as i32)
    .fetch_optional(pool)
    .await
    .map_err(|e| McpError::internal_error(format!("enclosing symbol lookup failed: {e}"), None))?;
    Ok(name)
}

/// Returns the CPG `Function` node enclosing `node` — the nearest `Function`
/// AST ancestor (or `node` itself), falling back to the smallest function whose
/// byte range covers `off`. Used to scope the per-function PDG build.
pub fn enclosing_function(graph: &CodePropertyGraph, node: NodeId, off: u32) -> Option<NodeId> {
    if matches!(
        graph.node(node).map(|n| &n.kind),
        Some(CpgNodeKind::Function { .. })
    ) {
        return Some(node);
    }
    for ancestor in graph.ast_ancestors(node) {
        if matches!(
            graph.node(ancestor).map(|n| &n.kind),
            Some(CpgNodeKind::Function { .. })
        ) {
            return Some(ancestor);
        }
    }
    graph
        .functions()
        .filter(|f| f.range.start <= off && off < f.range.end)
        .min_by_key(|f| f.range.len())
        .map(|f| f.id)
}

/// Shared builders for the CPG backends' unit tests.
///
/// # libcpg DFG limitation (why these are hand-built)
///
/// libcpg's `DfgExtractor` only emits a def-use edge when the *use* identifier
/// is itself a CFG node (its reaching-definition sets are keyed by CFG nodes;
/// `dfg.rs::build_def_use_edges` looks up `reaching_defs.get(&use_site)`).
/// Nested-expression identifiers — the common case, e.g. `buf` in
/// `decode(buf)` — are not CFG nodes, so a *parsed* Rust function currently
/// yields **zero** data-flow edges (verified empirically). libcpg's own def-use
/// test sidesteps this by hand-building a graph whose use is a direct block
/// child; we do the same here to exercise the pgmcp-side slicing / data-flow
/// logic against a CPG that genuinely carries a def-use edge. See the module
/// docs of [`slice`] and [`dataflow`] and the P7b report for the follow-up.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use anchor::LineIndex;
    use libcpg::{
        CfgExtractor, CpgEdgeKind, CpgNode, DfgExtractor, MethodSignature, ScopeId, SourceRange,
        Visibility,
    };

    fn add_child(graph: &mut CodePropertyGraph, parent: NodeId, kind: CpgNodeKind) -> NodeId {
        let id = graph.add_node(CpgNode::new(NodeId::new(0), kind, SourceRange::default()));
        graph.connect(parent, id, CpgEdgeKind::AstChild);
        if let Some(node) = graph.node_mut(id) {
            node.parent = Some(parent);
        }
        if let Some(parent_node) = graph.node_mut(parent) {
            parent_node.children.push(id);
        }
        id
    }

    fn function_node(graph: &mut CodePropertyGraph, name: &str) -> NodeId {
        graph.add_node(CpgNode::new(
            NodeId::new(0),
            CpgNodeKind::Function {
                signature: Box::new(MethodSignature {
                    name: name.into(),
                    params: Default::default(),
                    return_type: None,
                    is_static: false,
                    is_async: false,
                    visibility: Visibility::Public,
                }),
            },
            SourceRange::default(),
        ))
    }

    /// A hand-built CPG carrying a genuine def-use edge (`let x` → use of `x`,
    /// both direct block children), wrapped as a [`Cpg`]. Returns
    /// `(cpg, def_node, use_node)`.
    pub fn def_use_cpg() -> (Cpg, NodeId, NodeId) {
        let mut graph = CodePropertyGraph::new(Language::Rust);
        let func = function_node(&mut graph, "f");
        let body = add_child(
            &mut graph,
            func,
            CpgNodeKind::Block {
                scope: ScopeId::GLOBAL,
            },
        );
        let def_x = add_child(
            &mut graph,
            body,
            CpgNodeKind::Variable {
                name: "x".into(),
                var_type: None,
                scope: ScopeId::GLOBAL,
                is_mutable: false,
            },
        );
        let use_x = add_child(
            &mut graph,
            body,
            CpgNodeKind::Identifier {
                name: "x".into(),
                definition: None,
            },
        );
        CfgExtractor::new().extract(&mut graph);
        DfgExtractor::new().extract(&mut graph);

        let source = "fn f() {\n    let x;\n    x;\n}\n".to_string();
        let cpg = Cpg {
            line_index: LineIndex::new(&source),
            source,
            graph,
            file_id: 0,
            relative_path: "hand.rs".to_string(),
            language: Language::Rust,
        };
        (cpg, def_x, use_x)
    }
}
