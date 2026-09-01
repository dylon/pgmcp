//! Symbol-extraction queries (file enumeration/content fetch, bulk
//! symbol/parameter/effect/reference inserts, reference resolution, watermarks,
//! import + naming distribution). Extracted from `queries.rs` (god-file split).
#![allow(unused_imports)]

use crate::db::queries::*;
use crate::parsing::resolution_kind::ResolutionKind;
use chrono::{DateTime, Utc};
use sqlx::PgPool;

/// Bump when resolver semantics change in a way that must be applied to rows
/// whose source content did not change.  v2 makes the exact-in-file and
/// exact-via-import tiers uniqueness-gated instead of arbitrary on duplicates.
const SYMBOL_RESOLUTION_SIGNATURE: &str = "unique-exact-v2";

// ============================================================================
// Tier-0e — Symbol extraction (file_symbols + symbol_references)
// ============================================================================

/// One row backing the symbol-extraction Phase A scan.
#[derive(Debug, sqlx::FromRow)]
pub struct SymbolExtractionFileMeta {
    pub file_id: i64,
    pub relative_path: String,
    pub language: String,
}

/// Phase-A metadata fetch — per-project list of files routed to a backend that exists,
/// optionally filtered by `since` watermark.
pub async fn list_files_for_symbol_extraction(
    pool: &PgPool,
    project_id: i32,
    backend_languages: &[&str],
    since: Option<DateTime<Utc>>,
) -> Result<Vec<SymbolExtractionFileMeta>, sqlx::Error> {
    let langs: Vec<String> = backend_languages.iter().map(|s| s.to_string()).collect();
    sqlx::query_as::<_, SymbolExtractionFileMeta>(
        // No `content IS NOT NULL` filter: files stored under the
        // asymmetric-storage policy (content NULL, recoverable from disk) MUST
        // be listed — Phase B recovers their text from disk. Filtering them out
        // here is what historically left ~90% of an actively-reindexed project
        // unextracted (RC2).
        "SELECT id as file_id, relative_path, language
         FROM indexed_files
         WHERE project_id = $1
           AND language = ANY($2::text[])
           AND (
                 ($3::timestamptz IS NULL OR modified_at > $3)
                 -- Content identity is the authoritative freshness signal.
                 -- A checkout/restore can preserve or rewind mtime, leaving a
                 -- changed indexed row below the project watermark.  Always
                 -- re-list a successfully indexed file whose current hash no
                 -- longer matches the hash its symbols were extracted from.
                 OR (content_hash IS NOT NULL
                     AND extracted_content_hash IS DISTINCT FROM content_hash)
                 -- Self-healing arm: always (re)list a file whose text is
                 -- recoverable from disk but was never successfully extracted,
                 -- regardless of the watermark. Without this an unchanged file
                 -- below the watermark that got stranded — e.g. by the v73
                 -- recoverable-flag backfill, or any transient Phase-B failure —
                 -- would never be picked up again. A file leaves this arm as soon
                 -- as extraction records its `extracted_content_hash`, so in
                 -- steady state it matches nothing.
                 OR (content_recoverable_from_disk AND extracted_content_hash IS NULL)
               )
         ORDER BY id",
    )
    .bind(project_id)
    .bind(&langs)
    .bind(since)
    .fetch_all(pool)
    .await
}

/// Per-batch content fetch for the symbol-extraction cron's Phase B.
///
/// `content` is `NULL` for files stored under the asymmetric-storage policy
/// (`content_recoverable_from_disk = true`); the cron recovers their text from
/// disk via `db::disk_read::read_analysis_source_verified`, keyed off `path` +
/// `content_hash`. That reader also validates the historical metadata identity
/// used by pre-v85 oversized placeholders. `extracted_content_hash` records the
/// `content_hash` at the last successful extraction so an unchanged file can be
/// skipped on a full re-scan (RC2 incremental-skip).
#[derive(Debug, sqlx::FromRow)]
pub struct SymbolExtractionFileContent {
    pub file_id: i64,
    pub path: String,
    pub relative_path: String,
    pub language: String,
    pub content: Option<String>,
    pub content_recoverable_from_disk: bool,
    pub truncated: bool,
    pub content_hash: Option<i64>,
    pub extracted_content_hash: Option<i64>,
    pub modified_at: DateTime<Utc>,
}

/// Fetch content (+ disk-fallback / incremental-skip metadata) for a batch of
/// file IDs. No `content IS NOT NULL` filter — content-NULL files are recovered
/// from disk in Phase B.
pub async fn fetch_file_content_batch(
    pool: &PgPool,
    project_id: i32,
    file_ids: &[i64],
) -> Result<Vec<SymbolExtractionFileContent>, sqlx::Error> {
    // Follow `duplicate_of_file_id` to the canonical row for the content-bearing
    // columns (content / recoverable-flag / path / hash) via COALESCE, exactly as
    // `insert_duplicate_file`'s contract promises. A duplicate-pointer row carries
    // `content = NULL` and (historically) `content_recoverable_from_disk = FALSE`,
    // so without this join every duplicate file resolved to `NotRecoverable` and
    // was skipped — the general bug behind Lean's symbol-coverage collapse (3204
    // files → 289 symbols). `relative_path` / `language` / `extracted_content_hash`
    // / `modified_at` stay the duplicate's own. For non-duplicates `canon.*` is NULL
    // and COALESCE is a no-op, so behavior is unchanged.
    sqlx::query_as::<_, SymbolExtractionFileContent>(
        "SELECT f.id as file_id,
                COALESCE(canon.path, f.path) as path,
                f.relative_path, f.language,
                COALESCE(canon.content, f.content) as content,
                COALESCE(canon.content_recoverable_from_disk, f.content_recoverable_from_disk)
                    as content_recoverable_from_disk,
                COALESCE(canon.truncated, f.truncated) as truncated,
                COALESCE(canon.content_hash, f.content_hash) as content_hash,
                f.extracted_content_hash, f.modified_at
         FROM indexed_files f
         LEFT JOIN indexed_files canon ON canon.id = f.duplicate_of_file_id
         WHERE f.project_id = $1 AND f.id = ANY($2::bigint[])",
    )
    .bind(project_id)
    .bind(file_ids)
    .fetch_all(pool)
    .await
}

/// Record the `content_hash` that was just successfully extracted, so a later
/// full re-scan can skip the file while its content is unchanged (RC2
/// incremental-skip). Idempotent.
pub async fn set_extracted_content_hash(
    pool: &PgPool,
    file_id: i64,
    content_hash: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE indexed_files SET extracted_content_hash = $1 WHERE id = $2")
        .bind(content_hash)
        .bind(file_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete all `file_symbols` rows for a file (CASCADE wipes children + dependent
/// `symbol_references` via the FK on `source_symbol_id`/`target_symbol_id`).
pub async fn delete_symbols_for_file(pool: &PgPool, file_id: i64) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM file_symbols WHERE file_id = $1")
        .bind(file_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Delete all `symbol_references` rows whose source is the given file.
pub async fn delete_symbol_references_for_file(
    pool: &PgPool,
    source_file_id: i64,
) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM symbol_references WHERE source_file_id = $1")
        .bind(source_file_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Bulk-insert symbols for a file via UNNEST. Caller must dedupe by
/// `(file_id, kind, name, start_line)` before invoking. Returns the inserted
/// row IDs **in input order**, so the cron can resolve `parent_id` (impl-method
/// → struct) by joining names within the same file.
///
/// On UNIQUE conflict (which should not happen if the caller deletes existing
/// rows first), `DO UPDATE` updates the metadata fields and returns the existing
/// id — preserving the input-order invariant.
pub async fn bulk_insert_file_symbols(
    pool: &PgPool,
    file_id: i64,
    symbols: &[crate::parsing::symbols::Symbol],
) -> Result<(Vec<i64>, usize), sqlx::Error> {
    if symbols.is_empty() {
        return Ok((Vec::new(), 0));
    }

    // Drop identifier names too long for a `name`-indexed btree tuple (minified /
    // generated tokenizer artifacts): a >2704-byte tuple fails the WHOLE insert
    // for the file. Keep each surviving symbol's ORIGINAL index so the returned
    // id vector stays 1:1 with the caller's `symbols` — a dropped symbol keeps a
    // 0 in its slot, which `extract_and_persist_file`'s nonzero filter already
    // treats as "not inserted" (identical to the ON CONFLICT-no-row case).
    let orig_len = symbols.len();
    let kept_idx: Vec<usize> = (0..orig_len)
        .filter(|&i| crate::parsing::symbols::name_is_indexable(&symbols[i].name))
        .collect();
    let dropped = orig_len - kept_idx.len();
    let symbols: Vec<&crate::parsing::symbols::Symbol> =
        kept_idx.iter().map(|&i| &symbols[i]).collect();
    if symbols.is_empty() {
        return Ok((vec![0i64; orig_len], dropped));
    }

    let names: Vec<String> = symbols.iter().map(|s| s.name.clone()).collect();
    let kinds: Vec<String> = symbols
        .iter()
        .map(|s| s.kind.as_db_str().to_string())
        .collect();
    let start_lines: Vec<i32> = symbols.iter().map(|s| s.start_line as i32).collect();
    let end_lines: Vec<i32> = symbols.iter().map(|s| s.end_line as i32).collect();
    let visibilities: Vec<Option<String>> = symbols.iter().map(|s| s.visibility.clone()).collect();
    let signatures: Vec<Option<String>> = symbols.iter().map(|s| s.signature.clone()).collect();

    // Shadow-ASR fields. Defaulted to None / empty arrays so backends that
    // haven't been upgraded yet still produce well-typed inputs.
    let return_type_raws: Vec<Option<String>> = symbols
        .iter()
        .map(|s| s.return_type.as_ref().and_then(|rt| rt.type_raw.clone()))
        .collect();
    // Per-symbol return_type_tags as JSON arrays. Postgres `text[][]` would
    // require ragged-array support that sqlx doesn't ship, so we wrap each
    // symbol's tag list in a JSONB scalar and expand it server-side.
    let return_type_tags_json: Vec<serde_json::Value> = symbols
        .iter()
        .map(|s| {
            let tags = s
                .return_type
                .as_ref()
                .map(|rt| rt.type_tags.clone())
                .unwrap_or_default();
            serde_json::Value::Array(tags.into_iter().map(serde_json::Value::String).collect())
        })
        .collect();
    let return_type_shapes: Vec<Option<serde_json::Value>> = symbols
        .iter()
        .map(|s| {
            s.return_type
                .as_ref()
                .and_then(|rt| rt.type_shape.as_ref())
                .and_then(|sh| serde_json::to_value(sh).ok())
        })
        .collect();
    let generic_params: Vec<Option<serde_json::Value>> = symbols
        .iter()
        .map(|s| {
            if s.generic_params.is_empty() {
                None
            } else {
                serde_json::to_value(&s.generic_params).ok()
            }
        })
        .collect();
    let scope_paths: Vec<Option<String>> = symbols.iter().map(|s| s.scope_path.clone()).collect();
    let scope_depths: Vec<Option<i32>> = symbols
        .iter()
        .map(|s| s.scope_depth.map(|d| d as i32))
        .collect();
    let test_only_flags: Vec<bool> = symbols.iter().map(|s| s.is_test_only).collect();

    // Generate a per-batch ordinal so RETURNING comes back in input order
    // even when ON CONFLICT DO UPDATE fires.
    let ordinals: Vec<i32> = (0..symbols.len() as i32).collect();

    let rows: Vec<(i32, i64)> = sqlx::query_as::<_, (i32, i64)>(
        "WITH input AS (
             SELECT u.*,
                    COALESCE(
                        ARRAY(SELECT jsonb_array_elements_text(u.return_type_tags_json)),
                        '{}'::text[]
                    ) AS return_type_tags
             FROM UNNEST(
                 $1::int4[], $2::int8[], $3::text[], $4::text[],
                 $5::int4[], $6::int4[], $7::text[], $8::text[],
                 $9::text[], $10::jsonb[], $11::jsonb[], $12::jsonb[],
                 $13::text[], $14::int4[], $15::bool[]
             ) AS u(
                 ord, file_id, name, kind, start_line, end_line, visibility, signature,
                 return_type_raw, return_type_tags_json, return_type_shape, generic_params,
                 scope_path, scope_depth, is_test_only
             )
         ),
         inserted AS (
             INSERT INTO file_symbols (
                 file_id, name, kind, start_line, end_line, visibility, signature,
                 return_type_raw, return_type_tags, return_type_shape, generic_params,
                 scope_path, scope_depth, is_test_only
             )
             SELECT file_id, name, kind, start_line, end_line, visibility, signature,
                    return_type_raw, return_type_tags, return_type_shape, generic_params,
                    scope_path, scope_depth, is_test_only
             FROM input
             ON CONFLICT (file_id, kind, name, start_line) DO UPDATE SET
                 end_line = EXCLUDED.end_line,
                 visibility = EXCLUDED.visibility,
                 signature = EXCLUDED.signature,
                 return_type_raw = EXCLUDED.return_type_raw,
                 return_type_tags = EXCLUDED.return_type_tags,
                 return_type_shape = EXCLUDED.return_type_shape,
                 generic_params = EXCLUDED.generic_params,
                 scope_path = EXCLUDED.scope_path,
                 scope_depth = EXCLUDED.scope_depth,
                 is_test_only = EXCLUDED.is_test_only
             RETURNING id, file_id, kind, name, start_line
         )
         SELECT input.ord, inserted.id
         FROM input
         JOIN inserted USING (file_id, kind, name, start_line)
         ORDER BY input.ord",
    )
    .bind(&ordinals)
    .bind(vec![file_id; symbols.len()])
    .bind(&names)
    .bind(&kinds)
    .bind(&start_lines)
    .bind(&end_lines)
    .bind(&visibilities)
    .bind(&signatures)
    .bind(&return_type_raws)
    .bind(&return_type_tags_json)
    .bind(&return_type_shapes)
    .bind(&generic_params)
    .bind(&scope_paths)
    .bind(&scope_depths)
    .bind(&test_only_flags)
    .fetch_all(pool)
    .await?;

    let mut ids: Vec<i64> = vec![0i64; orig_len];
    for (ord, id) in rows {
        // `ord` indexes the kept array; map it back to the original slot so the
        // returned vector aligns 1:1 with the caller's input `symbols`.
        if let Some(&orig_i) = kept_idx.get(ord as usize)
            && let Some(slot) = ids.get_mut(orig_i)
        {
            *slot = id;
        }
    }
    Ok((ids, dropped))
}

/// Bulk-insert the structured parameter rows that go with each symbol.
/// `symbol_ids` must align 1:1 with `symbols` (typically what
/// `bulk_insert_file_symbols` returned). Existing rows for a given
/// `symbol_id` are deleted first so re-runs replace the parameter set
/// rather than accumulating duplicates.
pub async fn bulk_insert_symbol_parameters(
    pool: &PgPool,
    symbol_ids: &[i64],
    symbols: &[crate::parsing::symbols::Symbol],
) -> Result<u64, sqlx::Error> {
    debug_assert_eq!(symbol_ids.len(), symbols.len());
    if symbols.is_empty() {
        return Ok(0);
    }

    // Flatten (symbol_id, parameter) pairs into column-oriented vecs.
    // type_tags is the only ragged column — encode as JSONB and expand
    // server-side via `jsonb_array_elements_text`.
    let mut sids: Vec<i64> = Vec::new();
    let mut positions: Vec<i32> = Vec::new();
    let mut names: Vec<Option<String>> = Vec::new();
    let mut type_raws: Vec<Option<String>> = Vec::new();
    let mut type_tags_json: Vec<serde_json::Value> = Vec::new();
    let mut type_shapes: Vec<Option<serde_json::Value>> = Vec::new();
    let mut default_values: Vec<Option<String>> = Vec::new();
    let mut modifiers: Vec<Option<String>> = Vec::new();
    let mut is_variadics: Vec<bool> = Vec::new();
    let mut is_selfs: Vec<bool> = Vec::new();
    let mut affected_sids: Vec<i64> = Vec::new();

    for (sid, sym) in symbol_ids.iter().zip(symbols.iter()) {
        if !sym.parameters.is_empty() {
            affected_sids.push(*sid);
        }
        for p in &sym.parameters {
            sids.push(*sid);
            positions.push(p.position as i32);
            names.push(p.name.clone());
            type_raws.push(p.type_raw.clone());
            type_tags_json.push(serde_json::Value::Array(
                p.type_tags
                    .iter()
                    .cloned()
                    .map(serde_json::Value::String)
                    .collect(),
            ));
            type_shapes.push(
                p.type_shape
                    .as_ref()
                    .and_then(|sh| serde_json::to_value(sh).ok()),
            );
            default_values.push(p.default_value.clone());
            modifiers.push(p.modifier.map(|m| m.as_db_str().to_string()));
            is_variadics.push(p.is_variadic);
            is_selfs.push(p.is_self);
        }
    }

    let mut tx = pool.begin().await?;

    // Replace semantics: clear out the existing parameters for the symbols
    // we're about to write, so a backend re-run that produces a different
    // signature shape doesn't leave orphan rows from the previous run.
    if !affected_sids.is_empty() {
        sqlx::query("DELETE FROM symbol_parameters WHERE symbol_id = ANY($1::int8[])")
            .bind(&affected_sids)
            .execute(&mut *tx)
            .await?;
    }

    if !sids.is_empty() {
        sqlx::query(
            "INSERT INTO symbol_parameters (
                 symbol_id, position, name, type_raw, type_tags, type_shape,
                 default_value, modifier, is_variadic, is_self
             )
             SELECT
                 symbol_id, position, name, type_raw,
                 COALESCE(
                     ARRAY(SELECT jsonb_array_elements_text(type_tags_json)),
                     '{}'::text[]
                 ) AS type_tags,
                 type_shape,
                 default_value, modifier, is_variadic, is_self
             FROM UNNEST(
                 $1::int8[], $2::int4[], $3::text[], $4::text[],
                 $5::jsonb[], $6::jsonb[],
                 $7::text[], $8::text[], $9::bool[], $10::bool[]
             ) AS u(
                 symbol_id, position, name, type_raw,
                 type_tags_json, type_shape,
                 default_value, modifier, is_variadic, is_self
             )",
        )
        .bind(&sids)
        .bind(&positions)
        .bind(&names)
        .bind(&type_raws)
        .bind(&type_tags_json)
        .bind(&type_shapes)
        .bind(&default_values)
        .bind(&modifiers)
        .bind(&is_variadics)
        .bind(&is_selfs)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(sids.len() as u64)
}

/// Bulk-insert the effect membership rows for each symbol. Replace
/// semantics, same as `bulk_insert_symbol_parameters`: existing rows for
/// each `symbol_id` are deleted before insert. The effect names must
/// exist in `effect_catalog` (enforced by the FK).
pub async fn bulk_insert_symbol_effects(
    pool: &PgPool,
    symbol_ids: &[i64],
    symbols: &[crate::parsing::symbols::Symbol],
) -> Result<u64, sqlx::Error> {
    debug_assert_eq!(symbol_ids.len(), symbols.len());
    if symbols.is_empty() {
        return Ok(0);
    }

    let mut sids: Vec<i64> = Vec::new();
    let mut effects: Vec<String> = Vec::new();
    let mut affected_sids: Vec<i64> = Vec::new();

    for (sid, sym) in symbol_ids.iter().zip(symbols.iter()) {
        if !sym.effects.is_empty() {
            affected_sids.push(*sid);
        }
        for eff in &sym.effects {
            sids.push(*sid);
            effects.push(eff.clone());
        }
    }

    let mut tx = pool.begin().await?;

    if !affected_sids.is_empty() {
        sqlx::query("DELETE FROM symbol_effects WHERE symbol_id = ANY($1::int8[])")
            .bind(&affected_sids)
            .execute(&mut *tx)
            .await?;
    }

    if !sids.is_empty() {
        sqlx::query(
            "INSERT INTO symbol_effects (symbol_id, effect)
             SELECT * FROM UNNEST($1::int8[], $2::text[])
             ON CONFLICT (symbol_id, effect) DO NOTHING",
        )
        .bind(&sids)
        .bind(&effects)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(sids.len() as u64)
}

// ============================================================================
// Temporal effect-drift ledger (v15 symbol_effect_history)
// ============================================================================

/// Current effect sets for a file, keyed by the stable `(symbol_kind,
/// symbol_name)` identity the drift ledger uses (line numbers move; kind+name
/// is what a human means by "this function"). Read BEFORE the symbol-extraction
/// cron rewrites a file's `symbol_effects`, so the cron can diff it against the
/// freshly-extracted set and record `gained` / `lost` transitions.
pub async fn effect_sets_for_file(
    pool: &PgPool,
    file_id: i64,
) -> Result<
    std::collections::HashMap<(String, String), std::collections::HashSet<String>>,
    sqlx::Error,
> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT fs.kind, fs.name, se.effect
         FROM file_symbols fs
         JOIN symbol_effects se ON se.symbol_id = fs.id
         WHERE fs.file_id = $1",
    )
    .bind(file_id)
    .fetch_all(pool)
    .await?;
    let mut map: std::collections::HashMap<(String, String), std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    for (kind, name, effect) in rows {
        map.entry((kind, name)).or_default().insert(effect);
    }
    Ok(map)
}

/// Append `gained` / `lost` effect-drift rows for a file. Each tuple is
/// `(symbol_kind, symbol_name, effect, change)` where `change` is `"gained"` or
/// `"lost"`. Append-only — never updates or deletes existing history.
pub async fn record_effect_drift(
    pool: &PgPool,
    file_id: i64,
    rows: &[(String, String, String, &'static str)],
) -> Result<u64, sqlx::Error> {
    if rows.is_empty() {
        return Ok(0);
    }
    let kinds: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let names: Vec<String> = rows.iter().map(|r| r.1.clone()).collect();
    let effects: Vec<String> = rows.iter().map(|r| r.2.clone()).collect();
    let changes: Vec<String> = rows.iter().map(|r| r.3.to_string()).collect();
    let res = sqlx::query(
        "INSERT INTO symbol_effect_history
             (file_id, symbol_kind, symbol_name, effect, change)
         SELECT $1, u.kind, u.name, u.effect, u.change
         FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[])
              AS u(kind, name, effect, change)",
    )
    .bind(file_id)
    .bind(&kinds)
    .bind(&names)
    .bind(&effects)
    .bind(&changes)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// One row of the effect-drift ledger, enriched with project + path. Returned
/// by [`query_effect_drift`] for the `effect_drift` MCP tool.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct EffectDriftRow {
    pub relative_path: String,
    pub project_name: String,
    pub symbol_kind: String,
    pub symbol_name: String,
    pub effect: String,
    pub change: String,
    pub observed_at: DateTime<Utc>,
}

/// Query the effect-drift ledger newest-first, with optional project / effect /
/// change (`gained`|`lost`) / recency filters.
pub async fn query_effect_drift(
    pool: &PgPool,
    project: Option<&str>,
    effect: Option<&str>,
    change: Option<&str>,
    since: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<EffectDriftRow>, sqlx::Error> {
    sqlx::query_as::<_, EffectDriftRow>(
        "SELECT f.relative_path, p.name AS project_name,
                h.symbol_kind, h.symbol_name, h.effect, h.change, h.observed_at
         FROM symbol_effect_history h
         JOIN indexed_files f ON f.id = h.file_id
         JOIN projects p ON p.id = f.project_id
         WHERE ($1::text IS NULL OR p.name = $1)
           AND ($2::text IS NULL OR h.effect = $2)
           AND ($3::text IS NULL OR h.change = $3)
           AND ($4::timestamptz IS NULL OR h.observed_at >= $4)
         ORDER BY h.observed_at DESC, h.id DESC
         LIMIT $5",
    )
    .bind(project)
    .bind(effect)
    .bind(change)
    .bind(since)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Apply resolution metadata to existing `symbol_references` rows. Pairs
/// align with rows by `(source_file_id, source_line, target_raw,
/// ref_kind)` — the same composite key the cron uses to identify them.
///
/// Each entry is `(source_file_id, source_line, target_raw, ref_kind,
/// target_path, resolution_kind, resolution_confidence)`. Rows that don't
/// match silently no-op (typical when reindex deleted them mid-run).
#[allow(clippy::type_complexity)]
pub async fn update_symbol_reference_resolutions(
    pool: &PgPool,
    rows: &[(i64, u32, String, String, Option<String>, String, f32)],
) -> Result<u64, sqlx::Error> {
    if rows.is_empty() {
        return Ok(0);
    }
    let source_files: Vec<i64> = rows.iter().map(|r| r.0).collect();
    let source_lines: Vec<i32> = rows.iter().map(|r| r.1 as i32).collect();
    let target_raws: Vec<String> = rows.iter().map(|r| r.2.clone()).collect();
    let ref_kinds: Vec<String> = rows.iter().map(|r| r.3.clone()).collect();
    let target_paths: Vec<Option<String>> = rows.iter().map(|r| r.4.clone()).collect();
    let resolution_kinds: Vec<String> = rows.iter().map(|r| r.5.clone()).collect();
    let confidences: Vec<f32> = rows.iter().map(|r| r.6).collect();
    let res = sqlx::query(
        "UPDATE symbol_references sr
         SET target_path = u.target_path,
             resolution_kind = u.resolution_kind,
             resolution_confidence = u.resolution_confidence
         FROM UNNEST(
             $1::int8[], $2::int4[], $3::text[], $4::text[],
             $5::text[], $6::text[], $7::real[]
         ) AS u(source_file_id, source_line, target_raw, ref_kind,
                target_path, resolution_kind, resolution_confidence)
         WHERE sr.source_file_id = u.source_file_id
           AND sr.source_line = u.source_line
           AND sr.target_raw = u.target_raw
           AND sr.ref_kind = u.ref_kind",
    )
    .bind(&source_files)
    .bind(&source_lines)
    .bind(&target_raws)
    .bind(&ref_kinds)
    .bind(&target_paths)
    .bind(&resolution_kinds)
    .bind(&confidences)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Apply resolved `parent_id` values for a file's symbols. The cron computes
/// `parent_id` by name+line-range matching in Rust; this helper writes them
/// back in one round-trip.
pub async fn update_symbol_parent_ids(
    pool: &PgPool,
    pairs: &[(i64, i64)], // (child_id, parent_id)
) -> Result<u64, sqlx::Error> {
    if pairs.is_empty() {
        return Ok(0);
    }
    let child_ids: Vec<i64> = pairs.iter().map(|(c, _)| *c).collect();
    let parent_ids: Vec<i64> = pairs.iter().map(|(_, p)| *p).collect();
    let res = sqlx::query(
        "UPDATE file_symbols
         SET parent_id = u.parent_id
         FROM UNNEST($1::int8[], $2::int8[]) AS u(child_id, parent_id)
         WHERE file_symbols.id = u.child_id",
    )
    .bind(&child_ids)
    .bind(&parent_ids)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Bulk-insert symbol references for a file via UNNEST. Caller must dedupe by
/// `(source_line, target_raw, ref_kind)` before invoking. ON CONFLICT DO NOTHING
/// — duplicate rows from re-runs are silently dropped.
pub async fn bulk_insert_symbol_references(
    pool: &PgPool,
    source_file_id: i64,
    refs: &[crate::parsing::symbols::SymbolReference],
) -> Result<u64, sqlx::Error> {
    if refs.is_empty() {
        return Ok(0);
    }

    let source_files: Vec<i64> = vec![source_file_id; refs.len()];
    let source_symbols: Vec<Option<i64>> = refs.iter().map(|r| r.source_symbol_id).collect();
    let target_files: Vec<Option<i64>> = refs.iter().map(|r| r.target_file_id).collect();
    let target_symbols: Vec<Option<i64>> = refs.iter().map(|r| r.target_symbol_id).collect();
    let target_raws: Vec<String> = refs.iter().map(|r| r.target_raw.clone()).collect();
    let ref_kinds: Vec<String> = refs
        .iter()
        .map(|r| r.ref_kind.as_db_str().to_string())
        .collect();
    let source_lines: Vec<i32> = refs.iter().map(|r| r.source_line as i32).collect();

    let res = sqlx::query(
        "INSERT INTO symbol_references (
             source_file_id, source_symbol_id, target_file_id, target_symbol_id,
             target_raw, ref_kind, source_line
         )
         SELECT * FROM UNNEST(
             $1::int8[], $2::int8[], $3::int8[], $4::int8[],
             $5::text[], $6::text[], $7::int4[]
         )
         ON CONFLICT (source_file_id, source_line, target_raw, ref_kind) DO NOTHING",
    )
    .bind(&source_files)
    .bind(&source_symbols)
    .bind(&target_files)
    .bind(&target_symbols)
    .bind(&target_raws)
    .bind(&ref_kinds)
    .bind(&source_lines)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Run one resolution phase in its own short transaction.
///
/// Splitting the four-phase walk into one transaction *per phase* (rather than a
/// single transaction spanning all four) makes partial progress durable: if a
/// later phase still hits the per-statement timeout, the phases that already
/// committed are not rolled back, so the project converges over successive cron
/// runs instead of looping forever. This is safe because every phase only
/// updates rows with `resolution_kind IS NULL` and marks them non-NULL, so a
/// committed phase is never re-touched by a subsequent one. The `'300s'`
/// `SET LOCAL` lifts the 30s pool default (`DatabaseConfig::statement_timeout_ms`)
/// for this heavy, project-wide UPDATE — it reverts when the connection returns
/// to the pool — and the `application_name` labels the backend for the
/// graceful-shutdown sweep (`db::admin::terminate_heavy_backends`). See
/// `~/.claude/plans/pgmcp-has-not-logged-structured-sprout.md`.
async fn run_resolution_phase(
    pool: &PgPool,
    project_id: i32,
    sql: &str,
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '300s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL application_name = 'pgmcp:heavy:symbol-extraction'")
        .execute(&mut *tx)
        .await?;
    let res = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(res.rows_affected())
}

/// Per-project second pass — resolve `target_symbol_id` and `target_file_id`
/// for any unresolved `symbol_references` rows by joining `target_raw` against
/// `file_symbols.name` within the project. Exact tiers require one candidate;
/// ambiguous name-only references stay in the explicitly low-confidence tier.
pub async fn resolve_symbol_reference_targets(
    pool: &PgPool,
    project_id: i32,
) -> Result<u64, sqlx::Error> {
    // Resolution pass v2: a four-phase walk that populates not only
    // `target_symbol_id` (legacy) but also `target_path`,
    // `resolution_kind`, and `resolution_confidence`. The phases are
    // ordered by precision so each phase only touches rows the earlier
    // ones couldn't resolve. Every tier string + confidence is sourced from
    // the closed `ResolutionKind` enum (see `src/parsing/resolution_kind.rs`)
    // so the writer and the `chk_symbol_refs_resolution_kind` CHECK
    // (`v14_resolution_kind_vocab`) cannot drift — the exact failure that
    // previously rolled this whole transaction back.
    //
    //   1. exact_in_file        — name matches a symbol in the same file
    //                            (confidence 1.0).
    //   2. exact_via_import     — name matches a symbol reachable through an
    //                            `import` edge within the project (0.95).
    //   3a. bare_name_unique    — exactly one project-wide same-name candidate
    //                            (0.7); 3b. bare_name_ambiguous — multiple
    //                            candidates, the DB picks one but it's an
    //                            unreliable guess (0.3).
    //   4. unresolved           — final mark for everything else
    //                            (confidence 0.0, target_symbol_id NULL).
    //
    // Each UPDATE is gated by `resolution_kind IS NULL` so the earlier-tier
    // assignments stick even when a later phase would also match.

    // Resolver semantics are versioned independently from parser signatures.
    // Re-grade every reference once after an upgrade; otherwise already-marked
    // `exact_in_file` rows would retain the old arbitrary same-name target
    // forever because every phase below intentionally touches only NULL rows.
    let resolution_key = format!("symbol_resolution_signature:{project_id}");
    let stored_resolution_signature: Option<String> =
        sqlx::query_scalar("SELECT value FROM pgmcp_metadata WHERE key = $1")
            .bind(&resolution_key)
            .fetch_optional(pool)
            .await?;
    let resolver_changed =
        stored_resolution_signature.as_deref() != Some(SYMBOL_RESOLUTION_SIGNATURE);
    if resolver_changed {
        sqlx::query(
            "UPDATE symbol_references sr
                SET target_file_id = NULL,
                    target_symbol_id = NULL,
                    target_path = NULL,
                    resolution_kind = NULL,
                    resolution_confidence = NULL
              FROM indexed_files f
             WHERE f.id = sr.source_file_id AND f.project_id = $1",
        )
        .bind(project_id)
        .execute(pool)
        .await?;
    }

    // Cheap backlog guard: if the project has no unresolved references, skip the
    // whole pass — including phase 3's project-wide aggregation. This makes it
    // safe (and near-free, via the partial `idx_symbol_refs_unresolved` index
    // from v20) to call resolution unconditionally — e.g. on a symbol-extraction
    // cron cycle that found no new files but must still DRAIN a backlog stranded
    // by an earlier interrupted pass. Without the guard, every such call would
    // rebuild phase 3's `proj_counts` CTE for nothing.
    let has_unresolved: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM symbol_references sr
             JOIN indexed_files f ON f.id = sr.source_file_id
             WHERE f.project_id = $1 AND sr.resolution_kind IS NULL
         )",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;
    if !has_unresolved {
        if resolver_changed {
            sqlx::query(
                "INSERT INTO pgmcp_metadata (key, value) VALUES ($1, $2)
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            )
            .bind(&resolution_key)
            .bind(SYMBOL_RESOLUTION_SIGNATURE)
            .execute(pool)
            .await?;
        }
        return Ok(0);
    }

    // Each phase below runs in its OWN short transaction via
    // `run_resolution_phase`, which lifts the per-statement timeout to 300s and
    // commits independently. Per-phase commits make partial progress durable: a
    // later phase that still hits the timeout no longer rolls back the phases
    // that already succeeded — the permanent-failure loop that 300s-cancelled
    // the bare-name phase on large projects ("Symbol extraction failed for
    // project") and `?`-propagated out of `extract_project_symbols`.

    // Phase 1: exact_in_file. Same source file, same name. Tier string +
    // confidence come from the closed `ResolutionKind` enum so the values
    // written here cannot drift from the `chk_symbol_refs_resolution_kind`
    // CHECK (built from the same enum in `v14_resolution_kind_vocab`).
    let phase1_sql = format!(
        "WITH cand AS (
             SELECT sr.id AS ref_id, fs.id AS sym_id, fs.file_id AS sym_file,
                    fs.scope_path AS sym_path,
                    COUNT(*) OVER (PARTITION BY sr.id) AS n_cand
             FROM symbol_references sr
             JOIN file_symbols fs
               ON fs.file_id = sr.source_file_id
              AND sr.target_raw = fs.name
             WHERE sr.resolution_kind IS NULL
               AND EXISTS (
                   SELECT 1 FROM indexed_files f
                    WHERE f.id = sr.source_file_id AND f.project_id = $1
               )
         )
         UPDATE symbol_references sr
         SET target_symbol_id = c.sym_id,
             target_file_id = c.sym_file,
             target_path = c.sym_path,
             resolution_kind = '{kind}',
             resolution_confidence = {conf}
         FROM cand c
         WHERE c.ref_id = sr.id
           AND c.n_cand = 1
           AND sr.resolution_kind IS NULL
        ",
        kind = ResolutionKind::ExactInFile.as_db_str(),
        conf = ResolutionKind::ExactInFile.confidence(),
    );
    let phase1 = run_resolution_phase(pool, project_id, &phase1_sql).await?;

    // Phase 2: exact_via_import. The reference's source file imports a
    // module/symbol whose `target_raw` ends with `::<name>` (or `.<name>`
    // for languages using dot-notation). Match against `scope_path` so the
    // resolution is namespace-aware.
    //
    // The UPDATE target alias `sr` is in scope ONLY for SET/WHERE/RETURNING
    // — Postgres rejects references to `sr` inside `JOIN ... ON` predicates
    // between FROM-list members with `invalid reference to FROM-clause
    // entry for table "sr"`. The `e.source_file_id = sr.source_file_id`
    // correlation belongs in WHERE, not in the JOIN ON. See plan
    // ~/.claude/plans/pgmcp-is-already-partially-glittery-graham.md F2.
    let phase2_sql = format!(
        "WITH candidates AS (
             SELECT DISTINCT sr.id AS ref_id, fs.id AS sym_id,
                    fs.file_id AS sym_file, fs.scope_path AS sym_path
             FROM symbol_references sr
             JOIN file_symbols fs ON sr.target_raw = fs.name
             JOIN indexed_files tgt_f ON tgt_f.id = fs.file_id
             JOIN code_graph_edges e
               ON e.target_file_id = fs.file_id
              AND e.edge_type = 'import'
             WHERE sr.resolution_kind IS NULL
               AND tgt_f.project_id = $1
               AND e.source_file_id = sr.source_file_id
               AND EXISTS (
                   SELECT 1 FROM indexed_files f
                    WHERE f.id = sr.source_file_id AND f.project_id = $1
               )
         ), cand AS (
             SELECT candidates.*,
                    COUNT(*) OVER (PARTITION BY ref_id) AS n_cand
             FROM candidates
         )
         UPDATE symbol_references sr
         SET target_symbol_id = c.sym_id,
             target_file_id = c.sym_file,
             target_path = c.sym_path,
             resolution_kind = '{kind}',
             resolution_confidence = {conf}
         FROM cand c
         WHERE c.ref_id = sr.id
           AND c.n_cand = 1
           AND sr.resolution_kind IS NULL",
        kind = ResolutionKind::ExactViaImport.as_db_str(),
        conf = ResolutionKind::ExactViaImport.confidence(),
    );
    let phase2 = run_resolution_phase(pool, project_id, &phase2_sql).await?;

    // Phase 2.5: exact_via_binding (P7a). The callee name is bound in this file's
    // import scope (`use foo::Bar` / `use foo::Bar as B`) to a qualified target;
    // resolve that target to a UNIQUE in-project symbol. Because this runs BEFORE
    // phase 3's project-wide `proj_counts`, a name that is ambiguous project-wide
    // but unique in *this file's* import scope is resolved exactly here and never
    // reaches the arbitrary-pick `bare_name_ambiguous` tier. `is_external = FALSE`
    // excludes bindings to third-party/cross-project targets (those are handled by
    // phase 3.7). The `n_cand = 1` window guard keeps only unambiguous matches;
    // the `IS NULL` gate keeps it monotone (nothing already resolved is touched).
    let phase25_sql = format!(
        "WITH cand AS (
             SELECT sr.id AS ref_id, fs.id AS sym_id, fs.file_id AS sym_file,
                    fs.scope_path AS sym_path,
                    COUNT(*) OVER (PARTITION BY sr.id) AS n_cand
             FROM symbol_references sr
             JOIN file_bindings b
                   ON b.file_id = sr.source_file_id
                  AND b.bound_name = sr.target_raw
                  AND b.is_external = FALSE
             JOIN file_symbols fs
                   ON fs.name = split_part(b.target_raw, '::', -1)
                  AND (fs.scope_path = b.target_path OR fs.scope_path = b.target_raw)
             WHERE sr.resolution_kind IS NULL
               AND EXISTS (
                   SELECT 1 FROM indexed_files f
                    WHERE f.id = sr.source_file_id AND f.project_id = $1
               )
         )
         UPDATE symbol_references sr
            SET target_symbol_id = c.sym_id,
                target_file_id = c.sym_file,
                target_path = c.sym_path,
                resolution_kind = '{kind}',
                resolution_confidence = {conf}
           FROM cand c
          WHERE c.ref_id = sr.id
            AND c.n_cand = 1
            AND sr.resolution_kind IS NULL",
        kind = ResolutionKind::ExactViaBinding.as_db_str(),
        conf = ResolutionKind::ExactViaBinding.confidence(),
    );
    let phase25 = run_resolution_phase(pool, project_id, &phase25_sql).await?;

    // Phase 3: bare-name match within the project, now CONFIDENCE-GRADED by
    // ambiguity (graph-roadmap Phase 4.1). The legacy single 0.5 tier matched
    // ANY same-name symbol and picked one arbitrarily, fabricating edges that
    // distort centrality/communities. We now split by candidate count:
    //   - `bare_name_unique`    (exactly one project-wide candidate) — the
    //                            match is almost certainly right → confidence 0.7.
    //   - `bare_name_ambiguous` (multiple candidates) — the DB still picks one,
    //                            but it's an unreliable guess → confidence 0.3,
    //                            so downstream call-graph weighting and tool
    //                            `min_confidence` filters can discount it.
    // (Full receiver-type resolution — resolving `recv.method()` against the
    // receiver's inferred type — is the per-language extractor follow-up; it
    // needs a `receiver_type` the symbol extractors don't yet emit.)
    // De-correlated: a single `proj_counts` pre-aggregation replaces the original
    // per-row correlated `COUNT(*)` (one project-wide count per *unresolved ref*),
    // which on large projects (`default`, `Documents`) blew the 300s
    // statement_timeout and rolled the whole pass back every run. The grouped CTE
    // is one pass over the project's symbols (O(symbols)); the UPDATE then
    // hash-joins refs → candidates (O(refs)). Semantics are unchanged:
    // `n_cand = 1` → `bare_name_unique`, else `bare_name_ambiguous`, and a
    // multi-candidate name still resolves to an arbitrary same-name symbol.
    //
    // `proj_counts pc` is a FROM-list member correlated to the UPDATE target in
    // WHERE (`pc.nm = sr.target_raw`), NOT in a JOIN ... ON — Postgres rejects
    // `sr` references inside FROM-list JOIN predicates (the same trap noted in
    // phase 2). The source-in-project guard uses the EXISTS idiom from phase 1.
    let phase3_sql = format!(
        "WITH proj_counts AS (
             SELECT fs2.name AS nm, COUNT(*) AS n_cand
             FROM file_symbols fs2
             JOIN indexed_files tf2 ON tf2.id = fs2.file_id
             WHERE tf2.project_id = $1
             GROUP BY fs2.name
         )
         UPDATE symbol_references sr
         SET target_symbol_id = fs.id,
             target_file_id = fs.file_id,
             target_path = fs.scope_path,
             resolution_kind = CASE WHEN pc.n_cand = 1
                                    THEN '{uniq}'
                                    ELSE '{ambig}' END,
             resolution_confidence = CASE WHEN pc.n_cand = 1 THEN {uniq_conf} ELSE {ambig_conf} END
         FROM file_symbols fs
         JOIN indexed_files tgt_f ON tgt_f.id = fs.file_id,
              proj_counts pc
         WHERE tgt_f.project_id = $1
           AND pc.nm = sr.target_raw
           AND sr.target_raw = fs.name
           AND sr.resolution_kind IS NULL
           AND EXISTS (
               SELECT 1 FROM indexed_files f
                WHERE f.id = sr.source_file_id AND f.project_id = $1
           )",
        uniq = ResolutionKind::BareNameUnique.as_db_str(),
        ambig = ResolutionKind::BareNameAmbiguous.as_db_str(),
        uniq_conf = ResolutionKind::BareNameUnique.confidence(),
        ambig_conf = ResolutionKind::BareNameAmbiguous.confidence(),
    );
    let phase3 = run_resolution_phase(pool, project_id, &phase3_sql).await?;

    // Phase 3.7: external (P7a). The callee is bound to something demonstrably
    // OUTSIDE this project — a POSITIVE property of the binding computed once at
    // extraction (`is_external`: the import root is a third-party/stdlib crate,
    // i.e. not an in-workspace crate; or `target_project_id`: it resolves to
    // another indexed project). Record it as a retained `external` edge instead of
    // dropping it as `unresolved`, so `use tokio::spawn; spawn(...)` shows up as an
    // external dependency edge. This runs BEFORE phase 4, and its predicate is
    // POSITIVE evidence only — a genuine intra-project resolver gap (callee bound
    // to nothing, or bound to an in-project target the extractor simply missed)
    // has no `is_external`/`target_project_id` and correctly falls through to
    // phase 4's `unresolved`. That is the never-mislabel guarantee (§6.5).
    let phase37_sql = format!(
        "UPDATE symbol_references sr
            SET resolution_kind = '{kind}',
                resolution_confidence = {conf},
                target_path = b.target_raw
           FROM file_bindings b
          WHERE sr.resolution_kind IS NULL
            AND b.file_id = sr.source_file_id
            AND b.bound_name = sr.target_raw
            AND (b.is_external = TRUE OR b.target_project_id IS NOT NULL)
            AND EXISTS (
                SELECT 1 FROM indexed_files f
                 WHERE f.id = sr.source_file_id AND f.project_id = $1
            )",
        kind = ResolutionKind::External.as_db_str(),
        conf = ResolutionKind::External.confidence(),
    );
    let phase37 = run_resolution_phase(pool, project_id, &phase37_sql).await?;

    // Phase 4: anything still unresolved within the project's references is
    // marked `unresolved` so tools can distinguish "we tried" from "not yet
    // processed".
    let phase4_sql = format!(
        "UPDATE symbol_references sr
         SET resolution_kind = '{kind}',
             resolution_confidence = {conf}
         FROM indexed_files f
         WHERE sr.source_file_id = f.id
           AND f.project_id = $1
           AND sr.resolution_kind IS NULL",
        kind = ResolutionKind::Unresolved.as_db_str(),
        conf = ResolutionKind::Unresolved.confidence(),
    );
    let phase4 = run_resolution_phase(pool, project_id, &phase4_sql).await?;

    sqlx::query(
        "INSERT INTO pgmcp_metadata (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(&resolution_key)
    .bind(SYMBOL_RESOLUTION_SIGNATURE)
    .execute(pool)
    .await?;

    Ok(phase1 + phase2 + phase25 + phase3 + phase37 + phase4)
}

/// Read the symbol-extraction watermark for a project.
pub async fn get_symbol_extraction_watermark(
    pool: &PgPool,
    project_id: i32,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let key = format!("symbol_extraction_last_run:{}", project_id);
    let val: Option<String> = sqlx::query_scalar("SELECT value FROM pgmcp_metadata WHERE key = $1")
        .bind(&key)
        .fetch_optional(pool)
        .await?;
    Ok(val.and_then(|s| {
        DateTime::parse_from_rfc3339(&s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    }))
}

/// True when this project has source files in a backend language yet zero
/// `import_use` rows in `symbol_references` — the signature of the
/// "advance-on-empty watermark" trap (or a pre-fix extraction that dropped
/// imports). A normal incremental run would skip the project forever because
/// the watermark is already set, so callers force a full re-scan
/// (watermark = None) when this returns true and the import graph self-heals
/// without a manual `pgmcp_metadata` reset. Two short-circuiting EXISTS scans.
pub async fn project_missing_import_refs(
    pool: &PgPool,
    project_id: i32,
    languages: &[&str],
) -> Result<bool, sqlx::Error> {
    let langs: Vec<String> = languages.iter().map(|s| s.to_string()).collect();
    let (needs,): (bool,) = sqlx::query_as::<_, (bool,)>(
        "SELECT EXISTS(
                 SELECT 1 FROM indexed_files
                 WHERE project_id = $1 AND language = ANY($2::text[])
             ) AND NOT EXISTS(
                 SELECT 1 FROM symbol_references sr
                 JOIN indexed_files f ON f.id = sr.source_file_id
                 WHERE f.project_id = $1 AND sr.ref_kind = 'import_use'
             )",
    )
    .bind(project_id)
    .bind(&langs)
    .fetch_one(pool)
    .await?;
    Ok(needs)
}

/// Set the symbol-extraction watermark for a project.
pub async fn set_symbol_extraction_watermark(
    pool: &PgPool,
    project_id: i32,
    ts: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let key = format!("symbol_extraction_last_run:{}", project_id);
    sqlx::query(
        "INSERT INTO pgmcp_metadata (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(&key)
    .bind(ts.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// `pgmcp_metadata` key holding the per-language parsing-stack signatures that
/// produced the current `file_symbols` rows. See
/// `crate::parsing::extraction_signature`.
const EXTRACTION_SIGNATURES_KEY: &str = "symbol_extraction_signatures";

/// What an extraction-signature invalidation touched. Both counts are zero when
/// no language's signature moved (the steady state).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExtractionInvalidation {
    /// Files whose `extracted_content_hash` was cleared, making them Phase-B
    /// re-parse candidates.
    pub files_invalidated: u64,
    /// Per-project watermarks dropped so Phase A lists those files again.
    pub watermarks_cleared: u64,
}

/// Read the stored per-language extraction signatures (language → signature).
///
/// An absent key yields an empty map, which
/// `parsing::extraction_signature::stale_languages` reads as "everything is at
/// the bootstrap signature".
pub async fn get_symbol_extraction_signatures(
    pool: &PgPool,
) -> Result<std::collections::BTreeMap<String, String>, sqlx::Error> {
    let raw: Option<String> = sqlx::query_scalar("SELECT value FROM pgmcp_metadata WHERE key = $1")
        .bind(EXTRACTION_SIGNATURES_KEY)
        .fetch_optional(pool)
        .await?;
    let Some(raw) = raw else {
        return Ok(std::collections::BTreeMap::new());
    };
    match serde_json::from_str::<std::collections::BTreeMap<String, String>>(&raw) {
        Ok(map) => Ok(map),
        Err(e) => {
            // Corrupt value: fall back to the bootstrap reading rather than
            // failing the pass. Consequence is bounded — languages whose
            // signature is past the bootstrap value are re-extracted once, after
            // which the key is rewritten well-formed.
            tracing::error!(
                error = %e,
                value = %raw,
                "pgmcp_metadata['{EXTRACTION_SIGNATURES_KEY}'] is not a JSON language→signature object; treating as absent"
            );
            Ok(std::collections::BTreeMap::new())
        }
    }
}

/// Invalidate the extraction state of `stale_languages` and stamp `signatures`,
/// atomically.
///
/// Invalidation is two statements, because the Phase-A candidate query gates on
/// *both* pieces of state:
///
/// 1. `extracted_content_hash = NULL` for that language's files — defeats the
///    RC2 incremental-skip in Phase B, which would otherwise skip every file
///    whose content is unchanged (which is all of them: the grammar changed, the
///    files did not).
/// 2. Drop `symbol_extraction_last_run:<project_id>` for every project holding
///    such a file — Phase A filters on `modified_at > watermark`, so without this
///    an unchanged file below the watermark is never even listed. (Its
///    self-healing arm covers only `content_recoverable_from_disk` rows, so it
///    cannot be relied on for inline-content files.)
///
/// Stamping in the same transaction makes the pass crash-safe in the useful
/// direction: either the invalidation and the new signatures both land, or
/// neither does and the next pass retries. A pass that stamped without
/// invalidating would strand stale symbols permanently.
pub async fn apply_extraction_signature_changes(
    pool: &PgPool,
    stale_languages: &[&str],
    signatures: &std::collections::BTreeMap<String, String>,
) -> Result<ExtractionInvalidation, sqlx::Error> {
    // `Value::to_string` is infallible for a string→string map (no non-string
    // keys, no non-finite numbers), so no serialization error path exists.
    let payload = serde_json::Value::Object(
        signatures
            .iter()
            .map(|(lang, sig)| (lang.clone(), serde_json::Value::String(sig.clone())))
            .collect(),
    )
    .to_string();
    let langs: Vec<String> = stale_languages.iter().map(|s| (*s).to_string()).collect();

    let mut tx = pool.begin().await?;

    let mut outcome = ExtractionInvalidation::default();
    if !langs.is_empty() {
        outcome.files_invalidated = sqlx::query(
            "UPDATE indexed_files SET extracted_content_hash = NULL
             WHERE language = ANY($1::text[]) AND extracted_content_hash IS NOT NULL",
        )
        .bind(&langs)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        outcome.watermarks_cleared = sqlx::query(
            "DELETE FROM pgmcp_metadata
             WHERE key IN (
                 SELECT 'symbol_extraction_last_run:' || project_id
                 FROM indexed_files
                 WHERE language = ANY($1::text[])
                 GROUP BY project_id
             )",
        )
        .bind(&langs)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }

    sqlx::query(
        "INSERT INTO pgmcp_metadata (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(EXTRACTION_SIGNATURES_KEY)
    .bind(&payload)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(outcome)
}

/// One symbol-derived import edge for the graph-analysis migration.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ImportFromSymbols {
    pub source_file_id: i64,
    pub target_raw: String,
    pub target_file_id: Option<i64>,
    pub source_line: i32,
}

/// Fetch all `import_use` symbol-references for a project's files. Used by
/// `graph_analysis::analyze_project` to materialize import edges without
/// re-parsing file content (the symbol-extraction cron has already run).
pub async fn get_imports_from_symbols(
    pool: &PgPool,
    project_id: i32,
    file_ids: &[i64],
) -> Result<Vec<ImportFromSymbols>, sqlx::Error> {
    if file_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, ImportFromSymbols>(
        "SELECT sr.source_file_id,
                sr.target_raw,
                sr.target_file_id,
                sr.source_line
         FROM symbol_references sr
         JOIN indexed_files f ON f.id = sr.source_file_id
         WHERE f.project_id = $1
           AND sr.source_file_id = ANY($2::bigint[])
           AND sr.ref_kind = 'import_use'",
    )
    .bind(project_id)
    .bind(file_ids)
    .fetch_all(pool)
    .await
}

/// Per-file abstract / concrete TYPE-symbol counts for a project, from
/// `file_symbols` (content-independent — survives the `content = NULL` disk
/// storage policy). A "type" is one of Martin's countable type declarations;
/// abstract = `trait`/`interface`, concrete = `struct`/`enum`/`class`. The kind
/// strings match `crate::parsing::symbols::SymbolKind::as_db_str` exactly (pinned
/// by `file_abstract_kind_strings_match_enum`). Only files with ≥1 type symbol
/// appear; callers treat absent file_ids as `(0, 0)` → not abstract.
/// `file_symbols` has no `project_id`, so scope via `indexed_files`.
pub async fn file_abstract_type_counts(
    pool: &PgPool,
    project_id: i32,
) -> Result<Vec<(i64, i64, i64)>, sqlx::Error> {
    sqlx::query_as::<_, (i64, i64, i64)>(
        "SELECT fs.file_id,
                COUNT(*) FILTER (WHERE fs.kind IN ('trait','interface'))    AS abstract_cnt,
                COUNT(*) FILTER (WHERE fs.kind IN ('struct','enum','class')) AS concrete_cnt
         FROM file_symbols fs
         JOIN indexed_files f ON f.id = fs.file_id
         WHERE f.project_id = $1
           AND fs.kind IN ('trait','interface','struct','enum','class')
         GROUP BY fs.file_id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// Per-file abstractness booleans `(relative_path, is_abstract)` for a project,
/// from the persisted `file_metrics.is_abstract` (computed content-independently
/// from `file_symbols` by the graph-analysis cron). The SINGLE source of truth
/// for Martin's per-file Abstractness across every consumer
/// (`coupling_cohesion_report` / `architecture_violations` /
/// `fix_circular_dependency`), replacing the divergent content-regex and
/// path-name heuristics those tools used to carry. Absent rows (cron not yet
/// run) simply don't appear, and callers default them to not-abstract.
pub async fn file_abstractions(
    pool: &PgPool,
    project_id: i32,
) -> Result<Vec<(String, bool)>, sqlx::Error> {
    sqlx::query_as::<_, (String, bool)>(
        "SELECT f.relative_path, fm.is_abstract
         FROM file_metrics fm
         JOIN indexed_files f ON f.id = fm.file_id AND f.project_id = fm.project_id
         WHERE fm.project_id = $1",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// One import-hygiene violation: an `import_use` reference whose resolved
/// enclosing symbol (`source_symbol_id`) is a callable body — `function` /
/// `method` / `lambda` — rather than a file / module / test-module top.
/// `dup_count` is how many violation rows in the same file share this
/// `target_raw`: the "same import re-typed in N function bodies" signal that
/// hoisting to the top eliminates.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NestedImportRow {
    pub relative_path: String,
    pub language: String,
    pub source_line: i32,
    pub target_raw: String,
    pub enclosing_name: String,
    pub enclosing_kind: String,
    pub enclosing_line: i32,
    pub dup_count: i64,
}

/// Imports that sit inside a callable body rather than at the top of their scope —
/// the import-hygiene violation set surfaced by the `import_hygiene` collector/tool.
///
/// Pure shadow-ASR analysis over the *persisted* scope resolution: the
/// symbol-extraction cron's `resolve_source_symbol_ids` has already pointed each
/// `import_use` row at its innermost enclosing symbol, so this is a direct FK join
/// (`symbol_references.source_symbol_id` → `file_symbols.id`) filtered to callable
/// enclosing kinds. A `use`/`import` at a file root resolves to no symbol (`NULL`)
/// and one at a module / test-module top resolves to that `module`; both are
/// excluded by the inner join + the kind filter, so only function-body imports
/// survive. `language = Some("rust")` scopes to one backend; `None` spans all.
///
/// Returns empty until the symbol-extraction cron has run (and resolved
/// `source_symbol_id`) for the project — the same "empty until cron" posture as the
/// other quality collectors. Stale (pre-resolution) projects under-report rather
/// than mis-report, and self-heal on the next extraction.
pub async fn nested_import_violations(
    pool: &PgPool,
    project_id: i32,
    language: Option<&str>,
) -> Result<Vec<NestedImportRow>, sqlx::Error> {
    sqlx::query_as::<_, NestedImportRow>(
        "WITH violations AS (
             SELECT sr.source_file_id,
                    f.relative_path,
                    f.language,
                    sr.source_line,
                    sr.target_raw,
                    fs.name       AS enclosing_name,
                    fs.kind       AS enclosing_kind,
                    fs.start_line AS enclosing_line
             FROM symbol_references sr
             JOIN indexed_files f  ON f.id  = sr.source_file_id
             JOIN file_symbols   fs ON fs.id = sr.source_symbol_id
             WHERE f.project_id = $1
               AND sr.ref_kind = 'import_use'
               AND ($2::text IS NULL OR f.language = $2)
               AND fs.kind IN ('function', 'method', 'lambda')
         )
         SELECT relative_path,
                language,
                source_line,
                target_raw,
                enclosing_name,
                enclosing_kind,
                enclosing_line,
                COUNT(*) OVER (PARTITION BY source_file_id, target_raw) AS dup_count
         FROM violations
         ORDER BY relative_path, source_line",
    )
    .bind(project_id)
    .bind(language)
    .fetch_all(pool)
    .await
}

/// Return the subset of `file_ids` that have at least one row in
/// `symbol_references`. Used by graph_analysis to decide which files take
/// the symbol-aware path vs the regex fallback.
pub async fn file_ids_with_symbol_refs(
    pool: &PgPool,
    project_id: i32,
    file_ids: &[i64],
) -> Result<std::collections::HashSet<i64>, sqlx::Error> {
    if file_ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let rows: Vec<(i64,)> = sqlx::query_as::<_, (i64,)>(
        "SELECT DISTINCT sr.source_file_id
         FROM symbol_references sr
         JOIN indexed_files f ON f.id = sr.source_file_id
         WHERE f.project_id = $1
           AND sr.source_file_id = ANY($2::bigint[])",
    )
    .bind(project_id)
    .bind(file_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// One row of the per-project naming distribution: a symbol's name + kind +
/// containing file path. Consumed by `tool_naming_consistency` for in-Rust
/// per-(directory, kind) convention dominance analysis.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NamingDistributionRow {
    pub symbol_name: String,
    pub kind: String,
    pub file_id: i64,
    pub relative_path: String,
    pub start_line: i32,
    pub language: String,
}

/// Fetch all symbol names + kinds for a project (optionally filtered by language).
/// Sorted by `(relative_path, start_line)` so the consumer's directory-grouping
/// stays stable across runs.
pub async fn get_naming_distribution(
    pool: &PgPool,
    project_id: i32,
    language: Option<&str>,
) -> Result<Vec<NamingDistributionRow>, sqlx::Error> {
    sqlx::query_as::<_, NamingDistributionRow>(
        "SELECT fs.name as symbol_name,
                fs.kind,
                fs.file_id,
                f.relative_path,
                fs.start_line,
                f.language
         FROM file_symbols fs
         JOIN indexed_files f ON fs.file_id = f.id
         WHERE f.project_id = $1
           AND ($2::text IS NULL OR f.language = $2)
         ORDER BY f.relative_path, fs.start_line",
    )
    .bind(project_id)
    .bind(language)
    .fetch_all(pool)
    .await
}

// ============================================================================
// SOTA Phase 1 — function_metrics + call-graph queries
// ============================================================================

/// One row identifying a function symbol in a file. Returned by
/// `lookup_function_symbol_ids` so the function-metrics cron can map
/// (name, start_line) → file_symbols.id.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FunctionSymbolRow {
    pub symbol_id: i64,
    pub name: String,
    pub start_line: i32,
}

/// Look up `file_symbols.id` for every function in a file. Returned ordered
/// by `(name, start_line)` for deterministic matching by callers.
pub async fn lookup_function_symbol_ids(
    pool: &PgPool,
    file_id: i64,
) -> Result<Vec<FunctionSymbolRow>, sqlx::Error> {
    sqlx::query_as::<_, FunctionSymbolRow>(
        "SELECT id as symbol_id, name, start_line
         FROM file_symbols
         WHERE file_id = $1 AND kind = 'function'",
    )
    .bind(file_id)
    .fetch_all(pool)
    .await
}

// ============================================================================
// Token-level occurrences (symbol_occurrences, v45 / ADR-024)
// ============================================================================

/// A cron-resolved occurrence row ready for insert. `occurrence_kind` is the
/// `OccurrenceKind::as_str()` form; `enclosing_symbol_id` / `resolved_target_id`
/// are resolved `file_symbols.id` values (or `None`).
#[derive(Debug, Clone)]
pub struct ResolvedOccurrence {
    pub name: String,
    pub start_line: i32,
    pub start_col: i32,
    pub end_col: i32,
    pub occurrence_kind: String,
    pub enclosing_symbol_id: Option<i64>,
    pub resolved_target_id: Option<i64>,
}

/// Replace ALL occurrences for `file_id` with `rows` (delete-then-bulk-insert in
/// one transaction). `type_tags` defaults to `'{}'` (occurrence type info is
/// reached via `resolved_target_id` → the target symbol's shadow-ASR types).
pub async fn replace_file_occurrences(
    pool: &PgPool,
    file_id: i64,
    rows: &[ResolvedOccurrence],
) -> Result<(u64, usize), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '15s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM symbol_occurrences WHERE file_id = $1")
        .bind(file_id)
        .execute(&mut *tx)
        .await?;
    // Drop occurrence names too long for the `name` btree (`ix_symbol_occ_name` /
    // `ix_symbol_occ_def`): a single >2704-byte tuple fails the whole file insert.
    // These are tokenizer artifacts on minified/generated code with no search
    // value; dropping (not truncating) avoids fabricating a false identifier.
    let orig_len = rows.len();
    let rows: Vec<&ResolvedOccurrence> = rows
        .iter()
        .filter(|r| crate::parsing::symbols::name_is_indexable(&r.name))
        .collect();
    let dropped = orig_len - rows.len();
    if rows.is_empty() {
        tx.commit().await?;
        return Ok((0, dropped));
    }
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    let slines: Vec<i32> = rows.iter().map(|r| r.start_line).collect();
    let scols: Vec<i32> = rows.iter().map(|r| r.start_col).collect();
    let ecols: Vec<i32> = rows.iter().map(|r| r.end_col).collect();
    let kinds: Vec<&str> = rows.iter().map(|r| r.occurrence_kind.as_str()).collect();
    let encl: Vec<Option<i64>> = rows.iter().map(|r| r.enclosing_symbol_id).collect();
    let resv: Vec<Option<i64>> = rows.iter().map(|r| r.resolved_target_id).collect();
    sqlx::query(
        "INSERT INTO symbol_occurrences
            (file_id, name, start_line, start_col, end_col, occurrence_kind,
             enclosing_symbol_id, resolved_target_id)
         SELECT $1, * FROM UNNEST(
             $2::text[], $3::int[], $4::int[], $5::int[], $6::text[], $7::int8[], $8::int8[]
         )",
    )
    .bind(file_id)
    .bind(&names)
    .bind(&slines)
    .bind(&scols)
    .bind(&ecols)
    .bind(&kinds)
    .bind(&encl)
    .bind(&resv)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((rows.len() as u64, dropped))
}

/// Replace all `file_bindings` rows for one file with `bindings` (P7a):
/// delete-then-bulk-insert, exactly like [`replace_file_occurrences`]. The
/// resolver reads these back (phase 2.5 `exact_via_binding`, phase 3.7
/// `external`). `is_external` / `target_project_id` carry the positive external
/// evidence the caller computed from the crate layout (§6.5). FK-drift discipline
/// (memory: long-running jobs): the DELETE is by `file_id` and the CASCADE handles
/// a file vanishing mid-run; the bulk INSERT is guarded by `WHERE EXISTS` on the
/// file so a concurrent delete can't orphan a row.
pub async fn replace_file_bindings(
    pool: &PgPool,
    file_id: i64,
    bindings: &[crate::parsing::symbols::FileBinding],
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '15s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM file_bindings WHERE file_id = $1")
        .bind(file_id)
        .execute(&mut *tx)
        .await?;
    if bindings.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }
    let bound_names: Vec<&str> = bindings.iter().map(|b| b.bound_name.as_str()).collect();
    let target_raws: Vec<&str> = bindings.iter().map(|b| b.target_raw.as_str()).collect();
    let kinds: Vec<&str> = bindings
        .iter()
        .map(|b| b.binding_kind.as_db_str())
        .collect();
    let target_paths: Vec<Option<&str>> =
        bindings.iter().map(|b| b.target_path.as_deref()).collect();
    let scope_paths: Vec<Option<&str>> = bindings.iter().map(|b| b.scope_path.as_deref()).collect();
    let scope_depths: Vec<Option<i32>> = bindings.iter().map(|b| b.scope_depth).collect();
    let source_lines: Vec<i32> = bindings.iter().map(|b| b.source_line).collect();
    let is_externals: Vec<bool> = bindings.iter().map(|b| b.is_external).collect();
    let target_pids: Vec<Option<i32>> = bindings.iter().map(|b| b.target_project_id).collect();
    sqlx::query(
        "INSERT INTO file_bindings
            (file_id, bound_name, target_raw, binding_kind, target_path,
             scope_path, scope_depth, source_line, is_external, target_project_id)
         SELECT $1, * FROM UNNEST(
             $2::text[], $3::text[], $4::text[], $5::text[],
             $6::text[], $7::int[], $8::int[], $9::bool[], $10::int[]
         )
         WHERE EXISTS (SELECT 1 FROM indexed_files WHERE id = $1)
         ON CONFLICT (file_id, bound_name, source_line, binding_kind) DO NOTHING",
    )
    .bind(file_id)
    .bind(&bound_names)
    .bind(&target_raws)
    .bind(&kinds)
    .bind(&target_paths)
    .bind(&scope_paths)
    .bind(&scope_depths)
    .bind(&source_lines)
    .bind(&is_externals)
    .bind(&target_pids)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(bindings.len() as u64)
}

/// Per-project distribution of `symbol_references.resolution_kind` — a proxy for
/// call-graph precision that `orient` surfaces so an agent can gauge how far to
/// trust graph-shaped answers (`change_impact_analysis`, `dead_code_reachability`,
/// `centrality`) before relying on them. `exact_*` / `bare_name_unique` / cross-
/// project `external` edges are trustworthy; `bare_name_ambiguous` picks an
/// ARBITRARY same-name symbol; and `unresolved` references are dropped from the
/// call graph entirely. Returns `null` when the project has no references yet.
pub async fn call_graph_precision(pool: &PgPool, project_id: i32) -> serde_json::Value {
    use crate::parsing::resolution_kind::ResolutionKind as RK;
    let rows: Vec<(String, i64)> = match sqlx::query_as(
        "SELECT sr.resolution_kind, COUNT(*)::int8
           FROM symbol_references sr
           JOIN indexed_files f ON f.id = sr.source_file_id
          WHERE f.project_id = $1
          GROUP BY sr.resolution_kind",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(_) => return serde_json::Value::Null,
    };
    if rows.is_empty() {
        return serde_json::Value::Null;
    }
    let total: i64 = rows.iter().map(|(_, c)| *c).sum();
    let count_of = |k: RK| -> i64 {
        rows.iter()
            .find(|(kind, _)| kind == k.as_db_str())
            .map(|(_, c)| *c)
            .unwrap_or(0)
    };
    let exact = count_of(RK::ExactInFile)
        + count_of(RK::ExactViaImport)
        + count_of(RK::ExactViaBinding)
        + count_of(RK::BareNameUnique)
        + count_of(RK::External);
    let ambiguous = count_of(RK::BareNameAmbiguous);
    let unresolved = count_of(RK::Unresolved);
    let pct = |n: i64| -> i64 { if total > 0 { 100 * n / total } else { 0 } };
    let exact_pct = pct(exact);
    serde_json::json!({
        "total_refs": total,
        "exact_pct": exact_pct,
        "ambiguous_pct": pct(ambiguous),
        "unresolved_pct": pct(unresolved),
        "by_kind": rows
            .iter()
            .map(|(k, c)| serde_json::json!({ "kind": k, "count": c }))
            .collect::<Vec<_>>(),
        "note": if exact_pct < 50 {
            "LOW call-graph precision (<50% exact): many references are ambiguous (an arbitrary \
             same-name pick) or unresolved (dropped), so change_impact_analysis / \
             dead_code_reachability / centrality may miss or fabricate edges — corroborate graph \
             answers with grep/read before relying on them."
        } else {
            "Acceptable call-graph precision."
        },
    })
}

/// One occurrence row for read-back (LSP references / document_highlight).
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct OccurrenceRow {
    pub file_id: i64,
    pub name: String,
    pub start_line: i32,
    pub start_col: i32,
    pub end_col: i32,
    pub occurrence_kind: String,
    pub enclosing_symbol_id: Option<i64>,
    pub resolved_target_id: Option<i64>,
}

/// All occurrences of `name` in a project (optionally only a single file), for
/// LSP `references` / `document_highlight`. Capped by `limit`.
pub async fn occurrences_of_name(
    pool: &PgPool,
    project_id: i32,
    name: &str,
    file_id: Option<i64>,
    limit: i64,
) -> Result<Vec<OccurrenceRow>, sqlx::Error> {
    sqlx::query_as::<_, OccurrenceRow>(
        "SELECT o.file_id, o.name, o.start_line, o.start_col, o.end_col,
                o.occurrence_kind, o.enclosing_symbol_id, o.resolved_target_id
           FROM symbol_occurrences o
           JOIN indexed_files f ON f.id = o.file_id
          WHERE f.project_id = $1
            AND o.name = $2
            AND ($3::int8 IS NULL OR o.file_id = $3)
          ORDER BY o.file_id, o.start_line, o.start_col
          LIMIT $4",
    )
    .bind(project_id)
    .bind(name)
    .bind(file_id)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Occurrences lexically scoped to a symbol: those whose `enclosing_symbol_id`
/// is `symbol_id` OR a descendant of it (via `file_symbols.scope_path` prefix).
/// Answers "uses of `name` within scope S" without shadowing resolution
/// (documented limitation — same-name binders in nested scopes are not split).
pub async fn occurrences_in_scope(
    pool: &PgPool,
    enclosing_symbol_id: i64,
    name: Option<&str>,
    limit: i64,
) -> Result<Vec<OccurrenceRow>, sqlx::Error> {
    sqlx::query_as::<_, OccurrenceRow>(
        "WITH root AS (SELECT id, scope_path FROM file_symbols WHERE id = $1),
              scoped AS (
                  SELECT s.id FROM file_symbols s, root r
                   WHERE s.id = r.id
                      OR (r.scope_path IS NOT NULL AND s.scope_path IS NOT NULL
                          AND s.scope_path LIKE r.scope_path || '%')
              )
         SELECT o.file_id, o.name, o.start_line, o.start_col, o.end_col,
                o.occurrence_kind, o.enclosing_symbol_id, o.resolved_target_id
           FROM symbol_occurrences o
          WHERE o.enclosing_symbol_id IN (SELECT id FROM scoped)
            AND ($2::text IS NULL OR o.name = $2)
          ORDER BY o.file_id, o.start_line, o.start_col
          LIMIT $3",
    )
    .bind(enclosing_symbol_id)
    .bind(name)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// One resolved profile symbol: a `file_symbols` row matched by exact name,
/// enriched with file path + function-level metrics (PageRank, cyclomatic,
/// fan-in/out, panic-paths). Used by `profile_ingest` to bridge a profiler's
/// hot symbols to the static code graph. `panic_paths` doubles as the
/// missing-preallocation proxy surface — high panic-path + hot is a refactor
/// signal (the `missing_preallocation` analyzer keys off the same functions).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ResolvedProfileSymbolRow {
    pub symbol_id: i64,
    pub file_id: i64,
    pub name: String,
    pub relative_path: String,
    pub language: String,
    pub start_line: i32,
    /// Function-level PageRank from the call-graph cron (0.0 when uncomputed).
    pub pagerank: Option<f64>,
    pub cyclomatic: Option<i32>,
    pub cognitive: Option<i32>,
    pub fan_in: Option<i32>,
    pub fan_out: Option<i32>,
    pub panic_paths: Option<i32>,
    /// File-level PageRank (fallback centrality when the function-level value
    /// is absent — e.g. a language without a call-graph backend).
    pub file_pagerank: Option<f64>,
}

/// Resolve a batch of (bare) symbol names to their `file_symbols` rows within a
/// project, joined with `function_metrics` (function-level PageRank / cyclomatic
/// / fan-in/out / panic-paths) and `file_metrics` (file-level PageRank). A
/// single symbol name may resolve to multiple rows (overloads / same-named
/// methods across files); all are returned, ranked by function PageRank then
/// cyclomatic descending so the caller can take the most-central match.
///
/// Pure read. `names` are matched case-sensitively against `file_symbols.name`.
pub async fn resolve_profile_symbols(
    pool: &PgPool,
    project_id: i32,
    names: &[String],
) -> Result<Vec<ResolvedProfileSymbolRow>, sqlx::Error> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, ResolvedProfileSymbolRow>(
        "SELECT fs.id          AS symbol_id,
                fs.file_id     AS file_id,
                fs.name        AS name,
                f.relative_path AS relative_path,
                f.language     AS language,
                fs.start_line  AS start_line,
                fm.pagerank    AS pagerank,
                fm.cyclomatic  AS cyclomatic,
                fm.cognitive   AS cognitive,
                fm.fan_in      AS fan_in,
                fm.fan_out     AS fan_out,
                fm.panic_paths AS panic_paths,
                flm.pagerank   AS file_pagerank
         FROM file_symbols fs
         JOIN indexed_files f       ON fs.file_id = f.id
         LEFT JOIN function_metrics fm ON fm.function_id = fs.id
         LEFT JOIN file_metrics flm    ON flm.file_id = fs.file_id
         WHERE f.project_id = $1
           AND fs.kind = 'function'
           AND fs.name = ANY($2::text[])
         ORDER BY COALESCE(fm.pagerank, 0.0) DESC, COALESCE(fm.cyclomatic, 0) DESC",
    )
    .bind(project_id)
    .bind(names)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod abstractness_kind_tests {
    use crate::parsing::symbols::SymbolKind;

    /// The kind strings hardcoded in `file_abstract_type_counts`'s SQL must stay
    /// in lockstep with the `SymbolKind` enum (the ADR-003 golden-test idiom): if
    /// a rename drifts the enum's `as_db_str`, this fails loudly instead of
    /// silently zeroing every project's abstractness.
    #[test]
    fn abstract_and_concrete_kind_strings_match_enum() {
        // Abstract numerator.
        assert_eq!(SymbolKind::Trait.as_db_str(), "trait");
        assert_eq!(SymbolKind::Interface.as_db_str(), "interface");
        // Concrete denominator (with the abstract kinds = total type kinds).
        assert_eq!(SymbolKind::Struct.as_db_str(), "struct");
        assert_eq!(SymbolKind::Enum.as_db_str(), "enum");
        assert_eq!(SymbolKind::Class.as_db_str(), "class");
    }
}
