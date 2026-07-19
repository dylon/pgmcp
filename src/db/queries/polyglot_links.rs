//! Query layer for the P7f cross-language edge table `polyglot_links` (v80).
//!
//! Writers are used by the `polyglot_resolution` cron; loaders by the
//! `polyglot_references` MCP tool. Every write is FK-drift-guarded: a nullable
//! foreign key is resolved through a scalar subquery so a referent that vanished
//! mid-run becomes `NULL` (the `ON DELETE SET NULL` semantics) instead of
//! aborting the INSERT with an FK violation, and the whole insert is skipped when
//! the *source* file itself has vanished (`WHERE EXISTS`). See the long-running
//! job memory (`long_running_jobs_must_handle_fk_drift`).

use sqlx::PgPool;

/// One cross-language edge to upsert. `link_kind` is a `PolyglotLinkKind`
/// `as_db_str()` value (never a string literal) so the writer ⇄ CHECK stay in
/// lockstep. All foreign-key ids are best-effort — a stale one is dropped to
/// `NULL` by [`upsert_polyglot_link`] rather than failing the insert.
#[derive(Debug, Clone)]
pub struct PolyglotLinkInsert {
    pub source_binding_id: Option<i64>,
    pub source_file_id: i64,
    pub source_symbol_id: Option<i64>,
    pub source_language: String,
    pub source_name: String,
    pub source_line: i32,
    pub target_project_id: Option<i32>,
    pub target_file_id: Option<i64>,
    pub target_symbol_id: Option<i64>,
    pub target_language: String,
    pub target_raw: String,
    pub link_kind: &'static str,
    pub confidence: f32,
}

/// Idempotently upsert one cross-language link (`ON CONFLICT` on the
/// `uq_polyglot_link` tuple). FK-drift-safe: each nullable FK is resolved via a
/// scalar subquery (a vanished referent → `NULL`), and the insert is a no-op if
/// the source file has been deleted since the cron read it.
pub async fn upsert_polyglot_link(
    pool: &PgPool,
    link: &PolyglotLinkInsert,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO polyglot_links
            (source_binding_id, source_file_id, source_symbol_id, source_language,
             source_name, source_line, target_project_id, target_file_id,
             target_symbol_id, target_language, target_raw, link_kind, confidence)
         SELECT
            (SELECT id FROM file_bindings WHERE id = $1),
            $2,
            (SELECT id FROM file_symbols  WHERE id = $3),
            $4, $5, $6,
            (SELECT id FROM projects      WHERE id = $7),
            (SELECT id FROM indexed_files WHERE id = $8),
            (SELECT id FROM file_symbols  WHERE id = $9),
            $10, $11, $12, $13
         WHERE EXISTS (SELECT 1 FROM indexed_files WHERE id = $2)
         ON CONFLICT (source_file_id, source_name, source_line, link_kind, target_raw)
         DO UPDATE SET
            source_binding_id = EXCLUDED.source_binding_id,
            source_symbol_id  = EXCLUDED.source_symbol_id,
            target_project_id = EXCLUDED.target_project_id,
            target_file_id    = EXCLUDED.target_file_id,
            target_symbol_id  = EXCLUDED.target_symbol_id,
            target_language   = EXCLUDED.target_language,
            confidence        = EXCLUDED.confidence,
            computed_at       = NOW()",
    )
    .bind(link.source_binding_id)
    .bind(link.source_file_id)
    .bind(link.source_symbol_id)
    .bind(&link.source_language)
    .bind(&link.source_name)
    .bind(link.source_line)
    .bind(link.target_project_id)
    .bind(link.target_file_id)
    .bind(link.target_symbol_id)
    .bind(&link.target_language)
    .bind(&link.target_raw)
    .bind(link.link_kind)
    .bind(link.confidence)
    .execute(pool)
    .await?;
    Ok(())
}

/// Tag a binding with the language (and, optionally, the project) of its resolved
/// FOREIGN target. `target_project_id` is `COALESCE`d so passing `None` leaves any
/// existing project association intact. Set-once-to-same-value → idempotent.
pub async fn set_binding_target_language(
    pool: &PgPool,
    binding_id: i64,
    language: &str,
    target_project_id: Option<i32>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE file_bindings
            SET target_language = $2,
                target_project_id = COALESCE($3, target_project_id)
          WHERE id = $1",
    )
    .bind(binding_id)
    .bind(language)
    .bind(target_project_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// A fully-hydrated cross-language link for the `polyglot_references` tool: both
/// endpoints resolved to `project / file / symbol` names via `LEFT JOIN`s (so a
/// `NULL` FK simply yields `None`).
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct PolyglotLinkRow {
    pub id: i64,
    pub source_binding_id: Option<i64>,
    pub source_file_id: i64,
    pub source_symbol_id: Option<i64>,
    pub source_language: String,
    pub source_name: String,
    pub source_line: i32,
    pub source_project: Option<String>,
    pub source_file_path: Option<String>,
    pub source_symbol_name: Option<String>,
    pub target_project_id: Option<i32>,
    pub target_project: Option<String>,
    pub target_file_id: Option<i64>,
    pub target_file_path: Option<String>,
    pub target_symbol_id: Option<i64>,
    pub target_symbol_name: Option<String>,
    pub target_language: String,
    pub target_raw: String,
    pub link_kind: String,
    pub confidence: f32,
}

/// Optional anchor predicates for a link query. A `None` field is not filtered
/// (`$n IS NULL OR …`), so the same struct drives both directions. `min_confidence`
/// and `limit` are always applied.
#[derive(Debug, Clone, Default)]
pub struct PolyglotLinkFilter {
    /// Side language: `target_language` for `callers_of_target`, `source_language`
    /// for `targets_of_source`.
    pub language: Option<String>,
    /// Exact `target_raw` (a `rho:` URI / a contract name) for `callers_of_target`;
    /// exact `source_name` (bound name / rule head) for `targets_of_source`.
    pub raw_or_name: Option<String>,
    /// Bare `file_symbols.name` on the anchored side.
    pub symbol_name: Option<String>,
    /// Anchored-side file id.
    pub file_id: Option<i64>,
    /// Restrict to one `link_kind`.
    pub link_kind: Option<String>,
    pub min_confidence: f32,
    pub limit: i64,
}

const LINK_SELECT: &str = "SELECT pl.id, pl.source_binding_id, pl.source_file_id, pl.source_symbol_id, \
        pl.source_language, pl.source_name, pl.source_line, \
        sp.name AS source_project, sf.relative_path AS source_file_path, ss.name AS source_symbol_name, \
        pl.target_project_id, tp.name AS target_project, \
        pl.target_file_id, tf.relative_path AS target_file_path, \
        pl.target_symbol_id, ts.name AS target_symbol_name, \
        pl.target_language, pl.target_raw, pl.link_kind, pl.confidence \
     FROM polyglot_links pl \
     LEFT JOIN indexed_files sf ON sf.id = pl.source_file_id \
     LEFT JOIN projects      sp ON sp.id = sf.project_id \
     LEFT JOIN file_symbols  ss ON ss.id = pl.source_symbol_id \
     LEFT JOIN indexed_files tf ON tf.id = pl.target_file_id \
     LEFT JOIN projects      tp ON tp.id = pl.target_project_id \
     LEFT JOIN file_symbols  ts ON ts.id = pl.target_symbol_id ";

/// `callers_of_target`: the anchor selects the FOREIGN (target) side; results are
/// the source constructs (Rholang contracts / MeTTa rules) that reach it.
/// Answers "which Rholang contract calls this Rust host fn / MeTTa rule maps here".
pub async fn load_links_callers_of_target(
    pool: &PgPool,
    filter: &PolyglotLinkFilter,
) -> Result<Vec<PolyglotLinkRow>, sqlx::Error> {
    let sql = format!(
        "{LINK_SELECT} \
         WHERE pl.confidence >= $1 \
           AND ($2::text   IS NULL OR pl.target_language = $2) \
           AND ($3::text   IS NULL OR pl.target_raw = $3) \
           AND ($4::text   IS NULL OR ts.name = $4) \
           AND ($5::bigint IS NULL OR pl.target_file_id = $5) \
           AND ($6::text   IS NULL OR pl.link_kind = $6) \
         ORDER BY pl.confidence DESC, pl.id LIMIT $7"
    );
    sqlx::query_as::<_, PolyglotLinkRow>(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(filter.min_confidence)
        .bind(filter.language.as_deref())
        .bind(filter.raw_or_name.as_deref())
        .bind(filter.symbol_name.as_deref())
        .bind(filter.file_id)
        .bind(filter.link_kind.as_deref())
        .bind(filter.limit)
        .fetch_all(pool)
        .await
}

/// `targets_of_source`: the anchor selects the SOURCE side; results are the
/// FOREIGN symbols reached. Answers "what does this Rholang/MeTTa construct link to".
pub async fn load_links_targets_of_source(
    pool: &PgPool,
    filter: &PolyglotLinkFilter,
) -> Result<Vec<PolyglotLinkRow>, sqlx::Error> {
    let sql = format!(
        "{LINK_SELECT} \
         WHERE pl.confidence >= $1 \
           AND ($2::text   IS NULL OR pl.source_language = $2) \
           AND ($3::text   IS NULL OR pl.source_name = $3) \
           AND ($4::text   IS NULL OR ss.name = $4) \
           AND ($5::bigint IS NULL OR pl.source_file_id = $5) \
           AND ($6::text   IS NULL OR pl.link_kind = $6) \
         ORDER BY pl.confidence DESC, pl.id LIMIT $7"
    );
    sqlx::query_as::<_, PolyglotLinkRow>(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(filter.min_confidence)
        .bind(filter.language.as_deref())
        .bind(filter.raw_or_name.as_deref())
        .bind(filter.symbol_name.as_deref())
        .bind(filter.file_id)
        .bind(filter.link_kind.as_deref())
        .bind(filter.limit)
        .fetch_all(pool)
        .await
}

/// A synchronization send/recv site whose channel (`resource_key`) is the bound
/// name of a polyglot link's source — the exact `!`/`!!`/`<-` line that *reaches*
/// the foreign target (§11.2). Consumed by `polyglot_references` when
/// `include_send_sites` is set.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct PolyglotSendSite {
    pub source_file_id: i64,
    pub channel: String,
    pub line: i32,
    pub op_kind: String,
}

/// Batch-load the send/recv sites for a set of `(file_id, channel-name)` anchors.
/// One query over `sync_ops` for all links, grouped in the caller — never N+1.
pub async fn load_polyglot_send_sites(
    pool: &PgPool,
    file_ids: &[i64],
    channel_names: &[String],
) -> Result<Vec<PolyglotSendSite>, sqlx::Error> {
    if file_ids.is_empty() || channel_names.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, PolyglotSendSite>(
        "SELECT fs.file_id AS source_file_id, so.resource_key AS channel, so.line, so.op_kind
           FROM sync_ops so
           JOIN file_symbols fs ON fs.id = so.symbol_id
          WHERE fs.file_id = ANY($1::bigint[])
            AND so.resource_key = ANY($2::text[])
            AND so.op_kind IN ('send','send_persistent','recv','recv_persistent')
          ORDER BY fs.file_id, so.line",
    )
    .bind(file_ids)
    .bind(channel_names)
    .fetch_all(pool)
    .await
}
