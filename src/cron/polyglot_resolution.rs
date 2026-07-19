//! Cron job: polyglot cross-language reference resolution (P7f).
//!
//! Rholang / MeTTa bindings are lowered into `file_bindings` for every language
//! (P7a, `symbol_extraction.rs`), but their `target_raw` points *across a
//! language boundary* the project-scoped resolver
//! (`resolve_symbol_reference_targets`, `WHERE project_id = $1`) cannot follow —
//! a Rholang `` `rho:io:stdout` `` names a Rust runtime handler in `f1r3node`, a
//! MeTTa rule head maps to a Rholang contract of the same atom name. This
//! WORKSPACE-WIDE cron resolves those, writing `file_bindings.target_language`
//! and first-class `polyglot_links` edges. It mirrors `graph_analysis.rs`'s
//! cross-project resolver (ADR-031): build the foreign-symbol indices once, then
//! resolve every candidate. Read-mostly (one UPDATE + idempotent upserts) and
//! FK-drift-guarded (`upsert_polyglot_link`).
//!
//! ## Algorithm (design ADR-041 §11)
//!
//! - **Phase 0 — URI index.** Scan indexed Rust content (bounded to chunks
//!   containing `rho:`) for `rho:*` URI string literals, pairing each with the
//!   tightest enclosing `file_symbols` row. General: any `rho:` URN in any Rust
//!   project, not f1r3node-specific.
//! - **Phase 1 — Rholang → Rust.** For each Rholang binding whose `target_raw` is
//!   a `rho:*` URI, look it up in the index → `rholang_system_process` link (0.95)
//!   + `target_language='rust'`.
//! - **Phase 2 — MeTTa → Rholang.** For each MeTTa rule (`file_symbols`
//!   `language='metta' kind='function'`), match its head atom name against
//!   same-name Rholang contracts → `metta_rule_to_rholang` link (0.7).
//! - **Phase 3 — MeTTa `import!` → module.** Resolve a MeTTa import's file
//!   basename against indexed MeTTa/Rholang modules → `metta_space_import` (0.6).
//!
//! Logging follows ADR-021: a failed pass is `error!`; "nothing indexed" is a
//! benign `warn!`.

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::PgPool;
use tracing::{error, info, warn};

use crate::db::queries::{PolyglotLinkInsert, set_binding_target_language, upsert_polyglot_link};
use crate::parsing::polyglot_link_kind::PolyglotLinkKind;
use crate::stats::tracker::StatsTracker;

/// Cron entry point: run the resolution pass, logging any failure (ADR-021).
pub async fn run_or_log(pool: PgPool, _stats: Arc<StatsTracker>) {
    match run(&pool).await {
        Ok(counts) => info!(
            uris = counts.uri_index_size,
            rholang_rust = counts.rholang_to_rust,
            metta_rholang = counts.metta_to_rholang,
            metta_import = counts.metta_import,
            "polyglot-resolution complete"
        ),
        Err(e) => error!(error = %e, "polyglot-resolution failed"),
    }
}

/// Per-pass work counters (returned for logging / test assertions).
#[derive(Debug, Default, Clone, Copy)]
struct PolyglotCounts {
    uri_index_size: usize,
    rholang_to_rust: usize,
    metta_to_rholang: usize,
    metta_import: usize,
}

/// Resolved location of a `rho:` URI's Rust registration.
#[derive(Debug, Clone)]
struct UriTarget {
    project_id: Option<i32>,
    file_id: i64,
    symbol_id: Option<i64>,
}

async fn run(pool: &PgPool) -> Result<PolyglotCounts, sqlx::Error> {
    let mut counts = PolyglotCounts::default();

    // ---- Phase 0: build the rho: URI → Rust symbol index -------------------
    let uri_index = build_rholang_uri_index(pool).await?;
    counts.uri_index_size = uri_index.len();
    if uri_index.is_empty() {
        // Not fatal, but nothing on the Rust side to link Rholang to. Continue to
        // the MeTTa↔Rholang phases, which don't need it.
        warn!("polyglot-resolution: no rho: URI registrations found in indexed Rust content");
    }

    // ---- Phase 1: Rholang binding (rho: URI) → Rust host handler -----------
    counts.rholang_to_rust = resolve_rholang_to_rust(pool, &uri_index).await?;

    // ---- Phase 2: MeTTa rule → Rholang contract (same atom name) -----------
    counts.metta_to_rholang = resolve_metta_to_rholang(pool).await?;

    // ---- Phase 3: MeTTa import! → module -----------------------------------
    counts.metta_import = resolve_metta_imports(pool).await?;

    Ok(counts)
}

// ============================================================================
// Phase 0 — the rho: URI index (Rholang → Rust ground truth)
// ============================================================================

/// Scan indexed Rust content for `rho:*` URI string literals and pair each with
/// the tightest enclosing Rust `file_symbols` row. Disk-free: reads `file_chunks`
/// (present for every indexed file, even content-`NULL` disk-recoverable ones)
/// pre-filtered to chunks containing `rho:`, so the scan is bounded by the count
/// of URI-bearing chunks, not the whole Rust corpus.
async fn build_rholang_uri_index(pool: &PgPool) -> Result<HashMap<String, UriTarget>, sqlx::Error> {
    // Lift the per-statement timeout for the (pre-filtered) content scan — the
    // LIKE seq-scan over file_chunks can exceed the pool's 30 s default on a
    // corpus-scale index (mirrors graph_analysis::load_churn_data).
    let mut tx = crate::db::pool::begin_heavy(pool, "10min", "polyglot-resolution").await?;
    let chunks = sqlx::query_as::<_, (i64, Option<i32>, String, i32)>(
        "SELECT fc.file_id, f.project_id, fc.content, fc.start_line
           FROM file_chunks fc
           JOIN indexed_files f ON f.id = fc.file_id
          WHERE f.language = 'rust' AND fc.content LIKE '%rho:%'",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    // Collect (uri, file_id, project, absolute_line) matches; track file_ids that
    // need their symbol ranges loaded.
    let mut matches: Vec<(String, i64, Option<i32>, i32)> = Vec::with_capacity(chunks.len());
    let mut file_ids: Vec<i64> = Vec::new();
    for (file_id, project_id, content, start_line) in &chunks {
        let uris = extract_rho_uris(content);
        if uris.is_empty() {
            continue;
        }
        file_ids.push(*file_id);
        for (uri, offset) in uris {
            let abs_line = start_line.saturating_add(newlines_before(content, offset));
            matches.push((uri, *file_id, *project_id, abs_line));
        }
    }
    if matches.is_empty() {
        return Ok(HashMap::new());
    }
    file_ids.sort_unstable();
    file_ids.dedup();

    // Load the symbol ranges for the URI-bearing files once, then resolve the
    // tightest enclosing symbol per match in-process.
    let symbol_rows = sqlx::query_as::<_, (i64, i64, i32, i32)>(
        "SELECT id, file_id, start_line, end_line
           FROM file_symbols WHERE file_id = ANY($1::bigint[])",
    )
    .bind(&file_ids)
    .fetch_all(pool)
    .await?;
    let mut by_file: HashMap<i64, Vec<(i64, i32, i32)>> = HashMap::with_capacity(file_ids.len());
    for (id, file_id, start, end) in symbol_rows {
        by_file.entry(file_id).or_default().push((id, start, end));
    }

    let mut index: HashMap<String, UriTarget> = HashMap::with_capacity(matches.len());
    for (uri, file_id, project_id, abs_line) in matches {
        let symbol_id = by_file
            .get(&file_id)
            .and_then(|syms| tightest_enclosing_symbol(syms, abs_line));
        // Last registration wins (dedup by URI), matching the design.
        index.insert(
            uri,
            UriTarget {
                project_id,
                file_id,
                symbol_id,
            },
        );
    }
    Ok(index)
}

// ============================================================================
// Phase 1 — Rholang binding → Rust host handler
// ============================================================================

async fn resolve_rholang_to_rust(
    pool: &PgPool,
    uri_index: &HashMap<String, UriTarget>,
) -> Result<usize, sqlx::Error> {
    if uri_index.is_empty() {
        return Ok(0);
    }
    let bindings = sqlx::query_as::<_, (i64, i64, String, String, i32)>(
        "SELECT b.id, b.file_id, b.bound_name, b.target_raw, b.source_line
           FROM file_bindings b
           JOIN indexed_files f ON f.id = b.file_id
          WHERE f.language = 'rholang' AND b.target_raw LIKE 'rho:%'",
    )
    .fetch_all(pool)
    .await?;

    let kind = PolyglotLinkKind::RholangSystemProcess;
    let mut linked = 0usize;
    for (binding_id, file_id, bound_name, target_raw, source_line) in bindings {
        if !is_rho_uri(&target_raw) {
            continue;
        }
        let Some(target) = uri_index.get(&target_raw) else {
            // Never mislabel: an unregistered URI leaves target_language NULL and
            // writes no link (mirrors P7a's never-mislabel guarantee).
            continue;
        };
        set_binding_target_language(pool, binding_id, "rust", target.project_id).await?;
        upsert_polyglot_link(
            pool,
            &PolyglotLinkInsert {
                source_binding_id: Some(binding_id),
                source_file_id: file_id,
                source_symbol_id: None,
                source_language: "rholang".to_string(),
                source_name: bound_name,
                source_line,
                target_project_id: target.project_id,
                target_file_id: Some(target.file_id),
                target_symbol_id: target.symbol_id,
                target_language: "rust".to_string(),
                target_raw,
                link_kind: kind.as_db_str(),
                confidence: kind.confidence(),
            },
        )
        .await?;
        linked += 1;
    }
    Ok(linked)
}

// ============================================================================
// Phase 2 — MeTTa rule → Rholang contract (same atom name)
// ============================================================================

/// A Rholang/MeTTa `function` symbol (contract / rule head) with its location.
type NamedSymbol = (i64, i64, i32, Option<i32>); // (symbol_id, file_id, start_line, project_id)

async fn resolve_metta_to_rholang(pool: &PgPool) -> Result<usize, sqlx::Error> {
    // Index Rholang contracts by name.
    let rho_rows = sqlx::query_as::<_, (i64, i64, i32, Option<i32>, String)>(
        "SELECT s.id, s.file_id, s.start_line, f.project_id, s.name
           FROM file_symbols s
           JOIN indexed_files f ON f.id = s.file_id
          WHERE f.language = 'rholang' AND s.kind = 'function'",
    )
    .fetch_all(pool)
    .await?;
    let mut rho_by_name: HashMap<String, Vec<NamedSymbol>> = HashMap::with_capacity(rho_rows.len());
    for (id, file_id, start_line, project_id, name) in rho_rows {
        rho_by_name
            .entry(name)
            .or_default()
            .push((id, file_id, start_line, project_id));
    }
    if rho_by_name.is_empty() {
        return Ok(0);
    }

    // Walk MeTTa rule heads and link same-name contracts.
    let metta_rules = sqlx::query_as::<_, (i64, i64, i32, String)>(
        "SELECT s.id, s.file_id, s.start_line, s.name
           FROM file_symbols s
           JOIN indexed_files f ON f.id = s.file_id
          WHERE f.language = 'metta' AND s.kind = 'function'",
    )
    .fetch_all(pool)
    .await?;

    let kind = PolyglotLinkKind::MettaRuleToRholang;
    let mut linked = 0usize;
    for (rule_id, rule_file, rule_line, rule_name) in metta_rules {
        let name = metta_atom_to_rholang_name(&rule_name);
        let Some(targets) = rho_by_name.get(&name) else {
            continue;
        };
        for (tgt_id, tgt_file, _tgt_line, tgt_proj) in targets {
            upsert_polyglot_link(
                pool,
                &PolyglotLinkInsert {
                    source_binding_id: None,
                    source_file_id: rule_file,
                    source_symbol_id: Some(rule_id),
                    source_language: "metta".to_string(),
                    source_name: rule_name.clone(),
                    source_line: rule_line,
                    target_project_id: *tgt_proj,
                    target_file_id: Some(*tgt_file),
                    target_symbol_id: Some(*tgt_id),
                    target_language: "rholang".to_string(),
                    target_raw: name.clone(),
                    link_kind: kind.as_db_str(),
                    confidence: kind.confidence(),
                },
            )
            .await?;
            linked += 1;
        }
        // Best-effort: tag a same-named MeTTa binding with the resolved language.
        sqlx::query(
            "UPDATE file_bindings SET target_language = 'rholang'
              WHERE file_id = $1 AND bound_name = $2 AND target_language IS NULL",
        )
        .bind(rule_file)
        .bind(&rule_name)
        .execute(pool)
        .await?;
    }
    Ok(linked)
}

// ============================================================================
// Phase 3 — MeTTa import! → module (by file basename)
// ============================================================================

async fn resolve_metta_imports(pool: &PgPool) -> Result<usize, sqlx::Error> {
    // Index MeTTa + Rholang modules by file basename (no extension).
    let module_rows = sqlx::query_as::<_, (i64, Option<i32>, String, String)>(
        "SELECT id, project_id, relative_path, language
           FROM indexed_files WHERE language IN ('metta', 'rholang')",
    )
    .fetch_all(pool)
    .await?;
    let mut modules: HashMap<String, Vec<(i64, Option<i32>, String)>> =
        HashMap::with_capacity(module_rows.len());
    for (file_id, project_id, relative_path, language) in module_rows {
        let base = module_basename(&relative_path);
        if base.is_empty() {
            continue;
        }
        modules
            .entry(base)
            .or_default()
            .push((file_id, project_id, language));
    }
    if modules.is_empty() {
        return Ok(0);
    }

    let imports = sqlx::query_as::<_, (i64, i64, String, String, i32, Option<i32>)>(
        "SELECT b.id, b.file_id, b.bound_name, b.target_raw, b.source_line, f.project_id
           FROM file_bindings b
           JOIN indexed_files f ON f.id = b.file_id
          WHERE f.language = 'metta' AND b.binding_kind = 'import'",
    )
    .fetch_all(pool)
    .await?;

    let kind = PolyglotLinkKind::MettaSpaceImport;
    let mut linked = 0usize;
    for (binding_id, file_id, bound_name, target_raw, source_line, src_proj) in imports {
        let base = module_basename(&target_raw);
        if base.is_empty() {
            continue;
        }
        let Some(candidates) = modules.get(&base) else {
            continue;
        };
        // Resolve to a single module: prefer a same-project candidate that is not
        // the importing file itself; else the first non-self candidate.
        let Some((tgt_file, tgt_proj, tgt_lang)) = pick_import_target(candidates, file_id, src_proj)
        else {
            continue;
        };
        set_binding_target_language(pool, binding_id, tgt_lang, *tgt_proj).await?;
        upsert_polyglot_link(
            pool,
            &PolyglotLinkInsert {
                source_binding_id: Some(binding_id),
                source_file_id: file_id,
                source_symbol_id: None,
                source_language: "metta".to_string(),
                source_name: bound_name,
                source_line,
                target_project_id: *tgt_proj,
                target_file_id: Some(*tgt_file),
                target_symbol_id: None,
                target_language: tgt_lang.clone(),
                target_raw,
                link_kind: kind.as_db_str(),
                confidence: kind.confidence(),
            },
        )
        .await?;
        linked += 1;
    }
    Ok(linked)
}

/// Choose one import target: prefer a same-project non-self module, then any
/// non-self module, deterministically (candidates keep DB order).
fn pick_import_target(
    candidates: &[(i64, Option<i32>, String)],
    importing_file: i64,
    src_project: Option<i32>,
) -> Option<&(i64, Option<i32>, String)> {
    candidates
        .iter()
        .find(|(fid, proj, _)| *fid != importing_file && *proj == src_project)
        .or_else(|| candidates.iter().find(|(fid, _, _)| *fid != importing_file))
}

// ============================================================================
// Pure helpers (unit-tested)
// ============================================================================

/// True for a byte that may appear inside a `rho:` URI scheme/segment.
#[inline]
fn is_uri_tail(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b':' || b == b'_' || b == b'-'
}

/// True for a byte that would make `rho` part of a *larger* identifier (so a
/// preceding one means this `rho:` is not a URI token start).
#[inline]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Extract every `rho:<segments>` URI token in `content`, returning
/// `(uri, byte_offset)`. A token must start at a non-identifier boundary and
/// carry at least one segment character after `rho:`; a trailing `:` is trimmed
/// (so `"rho:io:"` yields `rho:io`). No regex — a linear scan, general to any
/// Rust registration form.
fn extract_rho_uris(content: &str) -> Vec<(String, usize)> {
    let bytes = content.as_bytes();
    let needle = b"rho:";
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let boundary_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
            if boundary_ok {
                let mut j = i + needle.len();
                while j < bytes.len() && is_uri_tail(bytes[j]) {
                    j += 1;
                }
                // Trim any trailing ':' so a scheme never ends on a separator.
                let mut end = j;
                while end > i + needle.len() && bytes[end - 1] == b':' {
                    end -= 1;
                }
                if end > i + needle.len() {
                    // Safe: the scanned range is ASCII (is_uri_tail is ASCII-only).
                    out.push((content[i..end].to_string(), i));
                }
                i = j.max(i + 1);
                continue;
            }
        }
        i += 1;
    }
    out
}

/// True iff `s` is exactly a `rho:` URI token (starts with `rho:`, then one or
/// more segment chars, no trailing separator). Used to validate a binding's
/// `target_raw` before an index lookup.
fn is_rho_uri(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("rho:") else {
        return false;
    };
    !rest.is_empty()
        && !rest.ends_with(':')
        && rest.bytes().all(is_uri_tail)
}

/// Number of `\n` bytes strictly before `offset` — the 0-based line delta of a
/// match within its chunk. Added to the chunk's 1-based `start_line` this yields
/// the absolute source line.
fn newlines_before(content: &str, offset: usize) -> i32 {
    let end = offset.min(content.len());
    content.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count() as i32
}

/// The id of the tightest (smallest line span) symbol whose `[start,end]` range
/// contains `line`, or `None` if no symbol encloses it. Ties broken by lower id
/// for determinism.
fn tightest_enclosing_symbol(symbols: &[(i64, i32, i32)], line: i32) -> Option<i64> {
    symbols
        .iter()
        .filter(|(_, start, end)| *start <= line && line <= *end)
        .min_by_key(|(id, start, end)| ((end - start), *id))
        .map(|(id, _, _)| *id)
}

/// Map a MeTTa rule head atom to the Rholang contract name it corresponds to.
/// Identity for well-formed atoms (the MeTTaTron convention); trims incidental
/// whitespace. The compiler's fuzzy name-mangling is a documented follow-up
/// (design D17), out of P7f scope.
fn metta_atom_to_rholang_name(name: &str) -> String {
    name.trim().to_string()
}

/// The base module name of a file/module path: the final path segment with any
/// extension stripped (`"lib/math.metta"` → `"math"`). Empty when the path has no
/// usable basename.
fn module_basename(path: &str) -> String {
    let last = path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .trim();
    match last.rsplit_once('.') {
        Some((stem, _ext)) if !stem.is_empty() => stem.to_string(),
        _ => last.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_uri_from_rust_definition_literal() {
        let src = r#"Definition { urn: "rho:io:stdout", handler: |a| ctx.std_out(a) }"#;
        let uris = extract_rho_uris(src);
        assert_eq!(uris.len(), 1);
        assert_eq!(uris[0].0, "rho:io:stdout");
        // Offset points at the 'r' of rho:.
        assert_eq!(&src[uris[0].1..uris[0].1 + 4], "rho:");
    }

    #[test]
    fn extracts_multiple_and_trims_trailing_colon() {
        let src = "urn: `rho:crypto:blake2b256Hash` and \"rho:registry:\" tail";
        let uris = extract_rho_uris(src);
        let names: Vec<&str> = uris.iter().map(|(u, _)| u.as_str()).collect();
        assert!(names.contains(&"rho:crypto:blake2b256Hash"));
        // Trailing ':' trimmed → the segment-less "rho:registry:" becomes "rho:registry".
        assert!(names.contains(&"rho:registry"));
    }

    #[test]
    fn does_not_match_rho_inside_a_larger_identifier() {
        // `myrho:` is preceded by an identifier byte → not a URI token start.
        let src = "let myrho: Int = 3;";
        assert!(extract_rho_uris(src).is_empty());
    }

    #[test]
    fn bare_rho_prefix_without_segment_is_ignored() {
        assert!(extract_rho_uris("rho: something").is_empty());
        assert!(extract_rho_uris("rho:").is_empty());
    }

    #[test]
    fn is_rho_uri_validates_shape() {
        assert!(is_rho_uri("rho:io:stdout"));
        assert!(is_rho_uri("rho:registry:lookup"));
        assert!(!is_rho_uri("rho:")); // no segment
        assert!(!is_rho_uri("rho:io:")); // trailing separator
        assert!(!is_rho_uri("io:stdout")); // no scheme
        assert!(!is_rho_uri("rho:io stdout")); // space is not a URI byte
    }

    #[test]
    fn newlines_before_counts_correctly() {
        let s = "a\nb\nrho:io:stdout";
        let off = s.find("rho:").expect("offset");
        assert_eq!(newlines_before(s, off), 2);
        assert_eq!(newlines_before("nolines", 3), 0);
    }

    #[test]
    fn tightest_enclosing_prefers_smallest_span() {
        // outer symbol 10..100, inner 40..60; line 50 → inner (id 2).
        let syms = [(1i64, 10i32, 100i32), (2i64, 40i32, 60i32)];
        assert_eq!(tightest_enclosing_symbol(&syms, 50), Some(2));
        // line 20 is only in the outer.
        assert_eq!(tightest_enclosing_symbol(&syms, 20), Some(1));
        // line 200 is in neither.
        assert_eq!(tightest_enclosing_symbol(&syms, 200), None);
    }

    #[test]
    fn metta_atom_name_is_identity_trimmed() {
        assert_eq!(metta_atom_to_rholang_name("double"), "double");
        assert_eq!(metta_atom_to_rholang_name("  greet "), "greet");
    }

    #[test]
    fn module_basename_strips_dir_and_ext() {
        assert_eq!(module_basename("lib/math.metta"), "math");
        assert_eq!(module_basename("a/b/greet.rho"), "greet");
        assert_eq!(module_basename("bare"), "bare");
        assert_eq!(module_basename("dir/"), "");
    }

    #[test]
    fn pick_import_target_prefers_same_project_non_self() {
        let cands = vec![
            (1i64, Some(9i32), "rholang".to_string()), // self file
            (2i64, Some(7i32), "metta".to_string()),   // other project
            (3i64, Some(9i32), "rholang".to_string()), // same project, non-self
        ];
        let got = pick_import_target(&cands, 1, Some(9)).expect("target");
        assert_eq!(got.0, 3);
        // No same-project non-self → first non-self.
        let got2 = pick_import_target(&cands, 3, Some(9)).expect("target");
        assert_eq!(got2.0, 1);
    }
}
