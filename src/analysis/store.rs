use std::collections::HashSet;

use sqlx::{PgPool, Postgres, Row, Transaction};

use super::model::{
    AnalysisFinding, AnalysisRequest, SemanticEdge, SemanticSymbol, SnapshotBundle,
};

#[derive(sqlx::FromRow)]
struct LatestFindingRow {
    snapshot_id: uuid::Uuid,
    id: uuid::Uuid,
    analysis_kind: String,
    severity: String,
    title: String,
    confidence: f64,
    rationale: String,
    symbol_id: Option<String>,
    qualified_name: Option<String>,
    definition_span: Option<serde_json::Value>,
    witness_path: serde_json::Value,
    repair_location: Option<serde_json::Value>,
    details: serde_json::Value,
    profile_name: String,
    language: String,
    cfg_context: Option<serde_json::Value>,
    generated_origin: Option<serde_json::Value>,
}

#[derive(sqlx::FromRow)]
struct AnalysisRunStatusRow {
    id: uuid::Uuid,
    project_id: i32,
    project: String,
    task_id: String,
    run_kind: String,
    status: String,
    progress: serde_json::Value,
    error: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    completed_at: Option<chrono::DateTime<chrono::Utc>>,
    requested_profiles: serde_json::Value,
    requested_analyses: serde_json::Value,
    execution_mode: String,
    result: Option<serde_json::Value>,
}

const SNAPSHOT_STATUS_SQL: &str = r#"
    SELECT jsonb_build_object(
        'snapshot_id', id,
        'language', language,
        'profile', profile_name,
        'status', status,
        'source_fingerprint', source_fingerprint,
        'analyzer_signature', analyzer_signature,
        'execution_mode', execution_mode,
        'capabilities', capabilities,
        'coverage', coverage,
        'availability', CASE
            WHEN COALESCE((coverage->>'failed_files')::int, 0) > 0 THEN 'incomplete'
            WHEN COALESCE((coverage->>'fallback_parsed_files')::int, 0) > 0
              OR COALESCE((coverage->>'skipped_unavailable_source')::int, 0) > 0 THEN 'partial'
            ELSE 'complete'
        END,
        'created_at', created_at,
        'activated_at', activated_at,
        'symbol_count', (
            SELECT COUNT(*) FROM semantic_symbols s
            WHERE s.snapshot_id = semantic_snapshots.id
        ),
        'edge_count', (
            SELECT COUNT(*) FROM semantic_edges e
            WHERE e.snapshot_id = semantic_snapshots.id
        ),
        'finding_count', (
            SELECT COUNT(*) FROM analysis_findings f
            WHERE f.snapshot_id = semantic_snapshots.id
        )
    )
    FROM semantic_snapshots
    WHERE run_id = $1
    ORDER BY language, profile_name
"#;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AnalysisRunIdentity {
    pub project_id: i32,
    pub project: String,
    pub task_id: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DurableAnalysisTask {
    pub task_id: String,
    pub status: String,
    pub progress: serde_json::Value,
    pub error: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub completed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub result: Option<serde_json::Value>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PendingAnalysisRun {
    pub id: uuid::Uuid,
    pub project_id: i32,
    pub project: String,
    pub project_root: String,
    pub task_id: String,
    pub run_kind: String,
    pub request: serde_json::Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub struct EnqueuedAnalysisRun {
    pub id: uuid::Uuid,
    pub task_id: String,
    pub status: String,
    pub created: bool,
}

/// Atomically coalesce an equivalent active semantic refresh. The advisory
/// transaction lock closes the select/insert race without imposing a permanent
/// uniqueness constraint on terminal run history.
pub async fn create_or_reuse_run(
    pool: &PgPool,
    project_id: i32,
    task_id: &str,
    request: &AnalysisRequest,
) -> Result<EnqueuedAnalysisRun, sqlx::Error> {
    let request_json =
        serde_json::to_value(request).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let lock_key = semantic_refresh_lock_key(project_id, &request_json);
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut *tx)
        .await?;
    if let Some((id, existing_task_id, status)) = sqlx::query_as::<_, (uuid::Uuid, String, String)>(
        "SELECT id,task_id,status FROM analysis_runs
         WHERE project_id=$1 AND run_kind='semantic_refresh'
           AND status IN ('queued','running') AND request=$2
         ORDER BY created_at LIMIT 1",
    )
    .bind(project_id)
    .bind(&request_json)
    .fetch_optional(&mut *tx)
    .await?
    {
        tx.commit().await?;
        return Ok(EnqueuedAnalysisRun {
            id,
            task_id: existing_task_id,
            status,
            created: false,
        });
    }
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO analysis_runs
         (id, project_id, task_id, requested_profiles, requested_analyses, execution_mode,
          run_kind, request)
         VALUES ($1, $2, $3, $4, $5, $6, 'semantic_refresh', $7)",
    )
    .bind(id)
    .bind(project_id)
    .bind(task_id)
    .bind(serde_json::json!(request.profiles))
    .bind(serde_json::json!(request.analyses))
    .bind(&request.execution_mode)
    .bind(request_json)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(EnqueuedAnalysisRun {
        id,
        task_id: task_id.to_string(),
        status: "queued".to_string(),
        created: true,
    })
}

/// Build an unambiguous, PostgreSQL-`text`-safe identity for the transaction
/// advisory lock. PostgreSQL text values cannot contain NUL bytes, so the
/// namespace, project, and normalized JSON request are encoded as JSON rather
/// than joined with binary delimiters.
fn semantic_refresh_lock_key(project_id: i32, request: &serde_json::Value) -> String {
    serde_json::json!({
        "namespace": "semantic_refresh",
        "project_id": project_id,
        "request": request,
    })
    .to_string()
}

/// Low-level insertion hook used by integration tests that exercise recovery
/// and status transitions for runs which did not come through the coalescing
/// enqueue path. The binary mirrors the library module tree, so it does not see
/// those external integration-test call sites.
#[allow(dead_code)]
pub async fn create_run(
    pool: &PgPool,
    project_id: i32,
    task_id: &str,
    request: &AnalysisRequest,
) -> Result<uuid::Uuid, sqlx::Error> {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO analysis_runs \
         (id, project_id, task_id, requested_profiles, requested_analyses, execution_mode, \
          run_kind, request) \
         VALUES ($1, $2, $3, $4, $5, $6, 'semantic_refresh', $7)",
    )
    .bind(id)
    .bind(project_id)
    .bind(task_id)
    .bind(serde_json::json!(request.profiles))
    .bind(serde_json::json!(request.analyses))
    .bind(&request.execution_mode)
    .bind(serde_json::to_value(request).unwrap_or_default())
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn create_code_run(
    pool: &PgPool,
    project_id: i32,
    task_id: &str,
    requested_analyses: &[String],
    request: serde_json::Value,
) -> Result<uuid::Uuid, sqlx::Error> {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO analysis_runs \
         (id, project_id, task_id, requested_profiles, requested_analyses, execution_mode, \
          run_kind, request) \
         VALUES ($1, $2, $3, '[]'::jsonb, $4, 'safe', 'classic_code_analysis', $5)",
    )
    .bind(id)
    .bind(project_id)
    .bind(task_id)
    .bind(serde_json::json!(requested_analyses))
    .bind(request)
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn start_run(pool: &PgPool, run_id: uuid::Uuid) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE analysis_runs SET status = 'running', started_at = now(), \
         progress = jsonb_build_object('phase', 'extracting') WHERE id = $1 AND status = 'queued'",
    )
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Put work interrupted by a daemon restart back into the durable PostgreSQL
/// queue. Partially built semantic snapshots are deleted transactionally so a
/// resumed run starts from a clean generation and can reuse its original run
/// and MCP task identifiers.
pub async fn requeue_interrupted_runs(pool: &PgPool) -> Result<u64, sqlx::Error> {
    // Deleting an interrupted large-project generation cascades through every
    // persisted symbol, edge, finding, and artifact link. Startup must retain
    // the atomic delete+requeue contract without inheriting the pool's
    // 30-second per-statement ceiling, or each daemon restart repeats the same
    // timed-out delete forever.
    let mut tx = crate::db::pool::begin_heavy(pool, "10min", "semantic-recovery").await?;
    let runs =
        sqlx::query("SELECT id FROM analysis_runs WHERE status IN ('queued','running') FOR UPDATE")
            .fetch_all(&mut *tx)
            .await?;
    if !runs.is_empty() {
        let ids = runs
            .iter()
            .map(|row| row.get::<uuid::Uuid, _>("id"))
            .collect::<Vec<_>>();
        sqlx::query(
            "DELETE FROM semantic_snapshots WHERE run_id=ANY($1::uuid[]) AND status='building'",
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE analysis_runs SET status='queued',started_at=NULL,completed_at=NULL,
             error=NULL,result=NULL,
             progress=jsonb_build_object('phase','queued','recovered_after_restart',true)
             WHERE id=ANY($1::uuid[])",
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(runs.len() as u64)
}

/// Read queued work in creation order. Claiming remains atomic in
/// [`start_run`], so even if dispatch is accidentally attempted twice only one
/// worker can transition a row to `running`.
pub async fn pending_runs(pool: &PgPool) -> Result<Vec<PendingAnalysisRun>, sqlx::Error> {
    sqlx::query_as::<_, PendingAnalysisRun>(
        "SELECT ar.id,ar.project_id,p.name AS project,p.path AS project_root,
                ar.task_id,ar.run_kind,ar.request,ar.created_at
         FROM analysis_runs ar JOIN projects p ON p.id=ar.project_id
         WHERE ar.status='queued' ORDER BY ar.created_at,ar.id",
    )
    .fetch_all(pool)
    .await
}

pub async fn update_progress(
    pool: &PgPool,
    run_id: uuid::Uuid,
    progress: serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE analysis_runs SET progress = $2 WHERE id = $1 AND status = 'running'")
        .bind(run_id)
        .bind(progress)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn finish_run(
    pool: &PgPool,
    run_id: uuid::Uuid,
    status: &str,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE analysis_runs SET status = $2, error = $3, completed_at = now(), \
         progress = progress || jsonb_build_object('phase', $2) \
         WHERE id = $1 AND status IN ('queued','running')",
    )
    .bind(run_id)
    .bind(status)
    .bind(error)
    .execute(&mut *tx)
    .await?;
    if matches!(status, "failed" | "cancelled") {
        sqlx::query(
            "UPDATE semantic_snapshots SET status='failed' \
             WHERE run_id=$1 AND status='building'",
        )
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn finish_code_run(
    pool: &PgPool,
    run_id: uuid::Uuid,
    result: &serde_json::Value,
) -> Result<bool, sqlx::Error> {
    let updated = sqlx::query(
        "UPDATE analysis_runs SET status='completed',completed_at=now(),result=$2, \
         progress=progress || jsonb_build_object('phase','completed') \
         WHERE id=$1 AND status='running'",
    )
    .bind(run_id)
    .bind(result)
    .execute(pool)
    .await?;
    Ok(updated.rows_affected() == 1)
}

pub async fn persist_snapshot(
    pool: &PgPool,
    run_id: uuid::Uuid,
    project_id: i32,
    bundle: &SnapshotBundle,
) -> Result<uuid::Uuid, sqlx::Error> {
    validate_snapshot_keys(bundle)?;
    let snapshot_id = uuid::Uuid::new_v4();
    let mut tx = pool.begin().await?;
    let run_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM analysis_runs WHERE id=$1 FOR UPDATE")
            .bind(run_id)
            .fetch_optional(&mut *tx)
            .await?;
    if run_status.as_deref() != Some("running") {
        return Err(sqlx::Error::Protocol(format!(
            "analysis run {run_id} is no longer running"
        )));
    }
    sqlx::query(
        "INSERT INTO semantic_snapshots \
         (id, run_id, project_id, language, profile_name, source_fingerprint, \
          analyzer_signature, execution_mode, capabilities, coverage) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(snapshot_id)
    .bind(run_id)
    .bind(project_id)
    .bind(&bundle.language)
    .bind(&bundle.profile_name)
    .bind(&bundle.source_fingerprint)
    .bind(&bundle.analyzer_signature)
    .bind(&bundle.execution_mode)
    .bind(serde_json::json!(bundle.capabilities))
    .bind(serde_json::to_value(&bundle.coverage).unwrap_or_default())
    .execute(&mut *tx)
    .await?;

    for symbol in &bundle.symbols {
        insert_symbol(&mut tx, snapshot_id, symbol).await?;
    }
    for edge in &bundle.edges {
        insert_edge(&mut tx, snapshot_id, edge).await?;
    }
    for finding in &bundle.findings {
        insert_finding(&mut tx, snapshot_id, finding).await?;
        insert_artifact_link(
            &mut tx,
            snapshot_id,
            finding.id,
            "project",
            &project_id.to_string(),
            "found_in",
        )
        .await?;
        if let Some(location) = &finding.repair_location {
            insert_artifact_link(
                &mut tx,
                snapshot_id,
                finding.id,
                "file",
                &location.file,
                "repair_at",
            )
            .await?;
        }
        insert_artifact_link(
            &mut tx,
            snapshot_id,
            finding.id,
            "analysis_kind",
            &finding.analysis_kind,
            "classified_as",
        )
        .await?;
        if let Some(symbol_id) = &finding.symbol_id {
            insert_artifact_link(
                &mut tx,
                snapshot_id,
                finding.id,
                "semantic_symbol",
                symbol_id,
                "concerns",
            )
            .await?;
        }
        if let Some(experiment_id) = finding.details["experiment_id"].as_i64() {
            insert_artifact_link(
                &mut tx,
                snapshot_id,
                finding.id,
                "experiment",
                &experiment_id.to_string(),
                "evidenced_by",
            )
            .await?;
        }
        if let Some(generator) = finding.details["generator"].as_str() {
            insert_artifact_link(
                &mut tx,
                snapshot_id,
                finding.id,
                "source_generator",
                generator,
                "generated_by",
            )
            .await?;
        }
    }

    tx.commit().await?;
    Ok(snapshot_id)
}

fn validate_snapshot_keys(bundle: &SnapshotBundle) -> Result<(), sqlx::Error> {
    let mut symbols = HashSet::with_capacity(bundle.symbols.len());
    for symbol in &bundle.symbols {
        if !symbols.insert(symbol.symbol_id.as_str()) {
            return Err(sqlx::Error::Protocol(format!(
                "semantic snapshot contains duplicate symbol id {} at {} ({:?})",
                symbol.symbol_id, symbol.qualified_name, symbol.definition_span
            )));
        }
    }
    let mut edges = HashSet::with_capacity(bundle.edges.len());
    for edge in &bundle.edges {
        if !edges.insert(edge.fingerprint.as_str()) {
            return Err(sqlx::Error::Protocol(format!(
                "semantic snapshot contains duplicate edge fingerprint {} ({} -> {:?})",
                edge.fingerprint, edge.source_symbol_id, edge.target_symbol_id
            )));
        }
    }
    let mut findings = HashSet::with_capacity(bundle.findings.len());
    for finding in &bundle.findings {
        if !findings.insert(finding.id) {
            return Err(sqlx::Error::Protocol(format!(
                "semantic snapshot contains duplicate finding id {} ({})",
                finding.id, finding.title
            )));
        }
    }
    Ok(())
}

/// Atomically publish every profile/language produced by one successful run.
/// Until this transaction commits, readers continue to see the complete prior
/// generation; a cancelled or failed multi-profile run can never expose a
/// half-refreshed mixture.
pub async fn activate_run_snapshots(
    pool: &PgPool,
    run_id: uuid::Uuid,
    project_id: i32,
    retained: usize,
) -> Result<(), sqlx::Error> {
    // Publishing a large project retires and prunes complete generations:
    // hundreds of thousands of edge rows plus their finding/artifact links may
    // be updated or cascade-deleted. Keep the all-or-nothing transaction, but
    // run it under the same finite heavy-operation contract as other bounded
    // maintenance work instead of the pooled connection's 30-second default.
    let mut tx = crate::db::pool::begin_heavy(pool, "10min", "semantic-activation").await?;
    let run: Option<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT status,requested_profiles FROM analysis_runs WHERE id=$1 AND project_id=$2 FOR UPDATE",
    )
    .bind(run_id)
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await?;
    if run.as_ref().map(|run| run.0.as_str()) != Some("running") {
        return Err(sqlx::Error::Protocol(format!(
            "analysis run {run_id} is no longer running"
        )));
    }
    let requested_profiles = run
        .and_then(|run| serde_json::from_value::<Vec<String>>(run.1).ok())
        .unwrap_or_default();
    // Whole-generation replacement is the stale-symbol/stale-edge deletion
    // contract. All incoming keys switch under the same transaction.
    sqlx::query(
        "UPDATE semantic_snapshots current SET status='superseded' \
         FROM semantic_snapshots incoming \
         WHERE incoming.run_id=$1 AND incoming.status='building' \
           AND current.project_id=$2 AND current.status='active' \
           AND current.language=incoming.language \
           AND current.profile_name=incoming.profile_name",
    )
    .bind(run_id)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;
    // Generic snapshots represent the complete set of currently indexed
    // non-Rust languages. Retire any language that vanished from this run.
    sqlx::query(
        "UPDATE semantic_snapshots current SET status='superseded' \
         WHERE current.project_id=$2 AND current.status='active' \
           AND current.language<>'rust' AND current.profile_name='indexed' \
           AND NOT EXISTS (SELECT 1 FROM semantic_snapshots incoming \
                           WHERE incoming.run_id=$1 AND incoming.status='building' \
                             AND incoming.language=current.language \
                             AND incoming.profile_name=current.profile_name)",
    )
    .bind(run_id)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;
    // An unfiltered Rust request refreshes the complete configured profile set;
    // a filtered request owns only the named profiles. Either form must retire
    // an old profile when Rust files (or that profile) disappear.
    sqlx::query(
        "UPDATE semantic_snapshots current SET status='superseded' \
         WHERE current.project_id=$2 AND current.status='active' \
           AND current.language='rust' \
           AND (cardinality($3::text[])=0 OR current.profile_name=ANY($3)) \
           AND NOT EXISTS (SELECT 1 FROM semantic_snapshots incoming \
                           WHERE incoming.run_id=$1 AND incoming.status='building' \
                             AND incoming.language=current.language \
                             AND incoming.profile_name=current.profile_name)",
    )
    .bind(run_id)
    .bind(project_id)
    .bind(&requested_profiles)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE analysis_artifact_links links SET active=false \
         FROM semantic_snapshots snapshot \
         WHERE links.snapshot_id=snapshot.id AND snapshot.status='superseded' \
           AND snapshot.project_id=$1 AND links.active",
    )
    .bind(project_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE semantic_snapshots SET status='active', activated_at=now() \
         WHERE run_id=$1 AND status='building'",
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE analysis_artifact_links SET active=true WHERE NOT active AND snapshot_id IN (SELECT id FROM semantic_snapshots WHERE run_id=$1 AND status='active')")
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE analysis_runs run SET status='completed', completed_at=now(), \
         progress=progress || jsonb_build_object('phase','completed'), \
         result=jsonb_build_object( \
           'run_id',run.id, \
           'snapshot_ids',COALESCE(( \
             SELECT jsonb_agg(snapshot.id ORDER BY snapshot.created_at,snapshot.id) \
             FROM semantic_snapshots snapshot WHERE snapshot.run_id=run.id \
           ),'[]'::jsonb)) \
         WHERE id=$1 AND status='running'",
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;

    // Retain the active generation plus the newest N-1 superseded generations
    // for every project key, including keys retired because their language
    // vanished and therefore had no incoming snapshot.
    sqlx::query(
        "DELETE FROM semantic_snapshots stale USING (\
           SELECT id, row_number() OVER (\
             PARTITION BY project_id,language,profile_name ORDER BY created_at DESC,id DESC\
           ) AS generation_rank \
           FROM semantic_snapshots \
           WHERE status='superseded' AND project_id=$1\
         ) ranked \
         WHERE stale.id=ranked.id AND ranked.generation_rank >= $2",
    )
    .bind(project_id)
    .bind(retained.max(1) as i64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn insert_artifact_link(
    tx: &mut Transaction<'_, Postgres>,
    snapshot_id: uuid::Uuid,
    finding_id: uuid::Uuid,
    artifact_kind: &str,
    artifact_key: &str,
    relation: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO analysis_artifact_links \
         (snapshot_id,finding_id,artifact_kind,artifact_key,relation,provenance,confidence,evidence) \
         VALUES ($1,$2,$3,$4,$5,'semantic_analysis',1.0,'{}'::jsonb) \
         ON CONFLICT DO NOTHING",
    )
    .bind(snapshot_id)
    .bind(finding_id)
    .bind(artifact_kind)
    .bind(artifact_key)
    .bind(relation)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_symbol(
    tx: &mut Transaction<'_, Postgres>,
    snapshot_id: uuid::Uuid,
    symbol: &SemanticSymbol,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO semantic_symbols \
         (snapshot_id,symbol_id,parser_symbol_id,file_id,language,name,qualified_name,kind,\
          relative_path,definition_span,cfg_context,generated_origin,signature,evidence) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
    )
    .bind(snapshot_id)
    .bind(&symbol.symbol_id)
    .bind(symbol.parser_symbol_id)
    .bind(symbol.file_id)
    .bind(&symbol.language)
    .bind(&symbol.name)
    .bind(&symbol.qualified_name)
    .bind(&symbol.kind)
    .bind(&symbol.relative_path)
    .bind(
        symbol
            .definition_span
            .as_ref()
            .map(|v| serde_json::to_value(v).unwrap()),
    )
    .bind(&symbol.cfg_context)
    .bind(&symbol.generated_origin)
    .bind(&symbol.signature)
    .bind(&symbol.evidence)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_edge(
    tx: &mut Transaction<'_, Postgres>,
    snapshot_id: uuid::Uuid,
    edge: &SemanticEdge,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO semantic_edges \
         (snapshot_id,fingerprint,source_symbol_id,target_symbol_id,target_display,edge_kind,\
          call_site_span,dispatch_kind,resolution_status,confidence,cfg_context,generated_origin,evidence) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
    )
    .bind(snapshot_id)
    .bind(&edge.fingerprint)
    .bind(&edge.source_symbol_id)
    .bind(&edge.target_symbol_id)
    .bind(&edge.target_display)
    .bind(&edge.edge_kind)
    .bind(edge.call_site_span.as_ref().map(|v| serde_json::to_value(v).unwrap()))
    .bind(&edge.dispatch_kind)
    .bind(&edge.resolution_status)
    .bind(edge.confidence)
    .bind(&edge.cfg_context)
    .bind(&edge.generated_origin)
    .bind(&edge.evidence)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_finding(
    tx: &mut Transaction<'_, Postgres>,
    snapshot_id: uuid::Uuid,
    finding: &AnalysisFinding,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO analysis_findings \
         (id,snapshot_id,fingerprint,analysis_kind,symbol_id,severity,confidence,title,rationale,\
          witness_path,repair_location,details) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
    )
    .bind(finding.id)
    .bind(snapshot_id)
    .bind(&finding.fingerprint)
    .bind(&finding.analysis_kind)
    .bind(&finding.symbol_id)
    .bind(&finding.severity)
    .bind(finding.confidence)
    .bind(&finding.title)
    .bind(&finding.rationale)
    .bind(serde_json::json!(finding.witness_path))
    .bind(
        finding
            .repair_location
            .as_ref()
            .map(|v| serde_json::to_value(v).unwrap()),
    )
    .bind(&finding.details)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn run_status(
    pool: &PgPool,
    project_id: i32,
    run_id: Option<uuid::Uuid>,
) -> Result<serde_json::Value, sqlx::Error> {
    let rows = if let Some(run_id) = run_id {
        sqlx::query_as::<_, AnalysisRunStatusRow>(
            "SELECT ar.id,ar.project_id,p.name AS project,ar.task_id,ar.run_kind,ar.status,ar.progress,ar.error,ar.created_at,ar.started_at,ar.completed_at,ar.requested_profiles,ar.requested_analyses,ar.execution_mode,ar.result FROM analysis_runs ar JOIN projects p ON p.id=ar.project_id WHERE ar.project_id=$1 AND ar.id=$2"
        ).bind(project_id).bind(run_id).fetch_all(pool).await?
    } else {
        sqlx::query_as::<_, AnalysisRunStatusRow>(
            "SELECT ar.id,ar.project_id,p.name AS project,ar.task_id,ar.run_kind,ar.status,ar.progress,ar.error,ar.created_at,ar.started_at,ar.completed_at,ar.requested_profiles,ar.requested_analyses,ar.execution_mode,ar.result FROM analysis_runs ar JOIN projects p ON p.id=ar.project_id WHERE ar.project_id=$1 ORDER BY ar.created_at DESC LIMIT 20"
        ).bind(project_id).fetch_all(pool).await?
    };
    render_run_status(pool, rows).await
}

pub async fn run_status_by_id(
    pool: &PgPool,
    run_id: uuid::Uuid,
) -> Result<serde_json::Value, sqlx::Error> {
    let rows = sqlx::query_as::<_, AnalysisRunStatusRow>(
        "SELECT ar.id,ar.project_id,p.name AS project,ar.task_id,ar.run_kind,ar.status,ar.progress,ar.error,ar.created_at,ar.started_at,ar.completed_at,ar.requested_profiles,ar.requested_analyses,ar.execution_mode,ar.result FROM analysis_runs ar JOIN projects p ON p.id=ar.project_id WHERE ar.id=$1",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    render_run_status(pool, rows).await
}

pub async fn recent_run_status(pool: &PgPool) -> Result<serde_json::Value, sqlx::Error> {
    let rows = sqlx::query_as::<_, AnalysisRunStatusRow>(
        "SELECT ar.id,ar.project_id,p.name AS project,ar.task_id,ar.run_kind,ar.status,ar.progress,ar.error,ar.created_at,ar.started_at,ar.completed_at,ar.requested_profiles,ar.requested_analyses,ar.execution_mode,ar.result \
         FROM analysis_runs ar JOIN projects p ON p.id=ar.project_id \
         ORDER BY ar.created_at DESC LIMIT 20",
    )
    .fetch_all(pool)
    .await?;
    render_run_status(pool, rows).await
}

async fn render_run_status(
    pool: &PgPool,
    rows: Vec<AnalysisRunStatusRow>,
) -> Result<serde_json::Value, sqlx::Error> {
    let mut runs = Vec::with_capacity(rows.len());
    for row in rows {
        let snapshots = sqlx::query_scalar::<_, serde_json::Value>(SNAPSHOT_STATUS_SQL)
            .bind(row.id)
            .fetch_all(pool)
            .await?;
        runs.push(serde_json::json!({
            "run_id":row.id,"project_id":row.project_id,"project":row.project,
            "task_id":row.task_id,
            "run_kind":row.run_kind,"status":row.status,"progress":row.progress,
            "error":row.error,"created_at":row.created_at,"started_at":row.started_at,
            "completed_at":row.completed_at,
            "requested_profiles":row.requested_profiles,
            "requested_analyses":row.requested_analyses,
            "execution_mode":row.execution_mode,"snapshots":snapshots,
            "result_available":row.result.is_some(),"result":row.result
        }));
    }
    Ok(serde_json::json!({"runs":runs}))
}

pub async fn run_identity(
    pool: &PgPool,
    run_id: uuid::Uuid,
) -> Result<Option<AnalysisRunIdentity>, sqlx::Error> {
    sqlx::query_as::<_, AnalysisRunIdentity>(
        "SELECT ar.project_id,p.name AS project,ar.task_id \
         FROM analysis_runs ar JOIN projects p ON p.id=ar.project_id WHERE ar.id=$1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await
}

pub async fn task_for_run(
    pool: &PgPool,
    project_id: i32,
    run_id: uuid::Uuid,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT task_id FROM analysis_runs WHERE project_id=$1 AND id=$2")
        .bind(project_id)
        .bind(run_id)
        .fetch_optional(pool)
        .await
}

pub async fn durable_task(
    pool: &PgPool,
    task_id: &str,
) -> Result<Option<DurableAnalysisTask>, sqlx::Error> {
    sqlx::query_as::<_, DurableAnalysisTask>(
        "SELECT task_id,status,progress,error,created_at,started_at,completed_at,result \
         FROM analysis_runs WHERE task_id=$1",
    )
    .bind(task_id)
    .fetch_optional(pool)
    .await
}

/// Return every durable semantic/classic analysis task, newest first. Standard
/// MCP task listing merges these rows with the live in-memory task store so a
/// daemon restart cannot make an otherwise queryable task disappear.
pub async fn list_durable_tasks(pool: &PgPool) -> Result<Vec<DurableAnalysisTask>, sqlx::Error> {
    sqlx::query_as::<_, DurableAnalysisTask>(
        "SELECT task_id,status,progress,error,created_at,started_at,completed_at,result \
         FROM analysis_runs ORDER BY created_at DESC, task_id",
    )
    .fetch_all(pool)
    .await
}

pub async fn cancel_run(pool: &PgPool, run_id: uuid::Uuid) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(
        "UPDATE analysis_runs SET status='cancelled', error='cancelled by client', \
         completed_at=now(), progress=progress || jsonb_build_object('phase','cancelled') \
         WHERE id=$1 AND status IN ('queued','running')",
    )
    .bind(run_id)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 1 {
        sqlx::query(
            "UPDATE semantic_snapshots SET status='failed' \
             WHERE run_id=$1 AND status='building'",
        )
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

pub async fn cancel_run_by_task(pool: &PgPool, task_id: &str) -> Result<bool, sqlx::Error> {
    let run_id: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM analysis_runs WHERE task_id=$1")
            .bind(task_id)
            .fetch_optional(pool)
            .await?;
    match run_id {
        Some(run_id) => cancel_run(pool, run_id).await,
        None => Ok(false),
    }
}

pub async fn latest_findings(
    pool: &PgPool,
    project_id: i32,
    analyses: &[String],
    profile: Option<&str>,
    limit: usize,
    file_id: Option<i64>,
) -> Result<serde_json::Value, sqlx::Error> {
    let rows = sqlx::query_as::<_, LatestFindingRow>(
        "SELECT f.snapshot_id,f.id,f.analysis_kind,f.severity,f.title,f.confidence,f.rationale,\
                f.symbol_id,s.qualified_name,s.definition_span,f.witness_path,f.repair_location,\
                f.details,ss.profile_name,ss.language,s.cfg_context,s.generated_origin \
         FROM analysis_findings f \
         JOIN semantic_snapshots ss ON ss.id=f.snapshot_id \
         JOIN analysis_runs ar ON ar.id=ss.run_id AND ar.status='completed' \
         LEFT JOIN semantic_symbols s ON s.snapshot_id=f.snapshot_id AND s.symbol_id=f.symbol_id \
         WHERE ss.project_id=$1 AND ss.status='active' \
           AND NOT EXISTS (SELECT 1 FROM indexed_files indexed \
                           WHERE indexed.project_id=ss.project_id \
                             AND indexed.indexed_at > ss.activated_at) \
           AND NOT EXISTS (SELECT 1 FROM projects project \
                           WHERE project.id=ss.project_id \
                             AND project.last_scanned_at > ss.activated_at) \
           AND ($2::text[] = '{}' OR f.analysis_kind = ANY($2)) \
           AND ($3::text IS NULL OR ss.profile_name=$3) \
           AND ($5::bigint IS NULL OR s.file_id=$5) \
         ORDER BY CASE f.severity WHEN 'critical' THEN 0 WHEN 'high' THEN 1 WHEN 'medium' THEN 2 WHEN 'low' THEN 3 ELSE 4 END, f.confidence DESC \
         LIMIT $4"
    ).bind(project_id).bind(analyses).bind(profile).bind(limit as i64).bind(file_id).fetch_all(pool).await?;
    let finding_total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM analysis_findings f \
         JOIN semantic_snapshots ss ON ss.id=f.snapshot_id \
         JOIN analysis_runs ar ON ar.id=ss.run_id AND ar.status='completed' \
         LEFT JOIN semantic_symbols s ON s.snapshot_id=f.snapshot_id AND s.symbol_id=f.symbol_id \
         WHERE ss.project_id=$1 AND ss.status='active' \
           AND NOT EXISTS (SELECT 1 FROM indexed_files indexed WHERE indexed.project_id=ss.project_id AND indexed.indexed_at>ss.activated_at) \
           AND NOT EXISTS (SELECT 1 FROM projects project WHERE project.id=ss.project_id AND project.last_scanned_at>ss.activated_at) \
           AND ($2::text[]='{}' OR f.analysis_kind=ANY($2)) \
           AND ($3::text IS NULL OR ss.profile_name=$3) \
           AND ($4::bigint IS NULL OR s.file_id=$4)",
    )
    .bind(project_id)
    .bind(analyses)
    .bind(profile)
    .bind(file_id)
    .fetch_one(pool)
    .await?;
    let stale_profiles = sqlx::query_scalar::<_, String>(
        "SELECT ss.profile_name FROM semantic_snapshots ss \
         WHERE ss.project_id=$1 AND ss.status='active' \
           AND ($2::text IS NULL OR ss.profile_name=$2) \
           AND (EXISTS (SELECT 1 FROM indexed_files indexed \
                        WHERE indexed.project_id=ss.project_id \
                          AND indexed.indexed_at > ss.activated_at) \
                OR EXISTS (SELECT 1 FROM projects project \
                           WHERE project.id=ss.project_id \
                             AND project.last_scanned_at > ss.activated_at)) \
         ORDER BY ss.profile_name",
    )
    .bind(project_id)
    .bind(profile)
    .fetch_all(pool)
    .await?;
    let unresolved_edge_total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM semantic_edges e \
         JOIN semantic_snapshots ss ON ss.id=e.snapshot_id \
         JOIN analysis_runs ar ON ar.id=ss.run_id AND ar.status='completed' \
         JOIN semantic_symbols source ON source.snapshot_id=e.snapshot_id AND source.symbol_id=e.source_symbol_id \
         WHERE ss.project_id=$1 AND ss.status='active' AND e.target_symbol_id IS NULL \
           AND ($2::text IS NULL OR ss.profile_name=$2) \
           AND ($3::bigint IS NULL OR source.file_id=$3) \
           AND NOT EXISTS (SELECT 1 FROM indexed_files indexed WHERE indexed.project_id=ss.project_id AND indexed.indexed_at>ss.activated_at) \
           AND NOT EXISTS (SELECT 1 FROM projects project WHERE project.id=ss.project_id AND project.last_scanned_at>ss.activated_at)",
    )
    .bind(project_id)
    .bind(profile)
    .bind(file_id)
    .fetch_one(pool)
    .await?;
    let snapshots = sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT jsonb_build_object(\
           'snapshot_id',ss.id,'language',ss.language,'profile',ss.profile_name,\
           'source_fingerprint',ss.source_fingerprint,'analyzer_signature',ss.analyzer_signature,\
           'execution_mode',ss.execution_mode,'capabilities',ss.capabilities,'coverage',ss.coverage,\
           'activated_at',ss.activated_at,'stale',(EXISTS(SELECT 1 FROM indexed_files indexed WHERE indexed.project_id=ss.project_id AND indexed.indexed_at>ss.activated_at) OR EXISTS(SELECT 1 FROM projects project WHERE project.id=ss.project_id AND project.last_scanned_at>ss.activated_at)),\
           'symbol_count',(SELECT COUNT(*) FROM semantic_symbols s WHERE s.snapshot_id=ss.id),\
           'edge_count',(SELECT COUNT(*) FROM semantic_edges e WHERE e.snapshot_id=ss.id),\
           'finding_count',(SELECT COUNT(*) FROM analysis_findings f WHERE f.snapshot_id=ss.id)) \
         FROM semantic_snapshots ss JOIN analysis_runs ar ON ar.id=ss.run_id AND ar.status='completed' \
         WHERE ss.project_id=$1 AND ss.status='active' AND ($2::text IS NULL OR ss.profile_name=$2) \
         ORDER BY ss.language,ss.profile_name",
    )
    .bind(project_id)
    .bind(profile)
    .fetch_all(pool)
    .await?;
    let unresolved_edges = sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT jsonb_build_object(\
           'snapshot_id',e.snapshot_id,'source_symbol_id',e.source_symbol_id,\
           'source',source.qualified_name,'target_display',e.target_display,\
           'edge_kind',e.edge_kind,'call_site_span',e.call_site_span,\
           'dispatch_kind',e.dispatch_kind,'resolution_status',e.resolution_status,\
           'confidence',e.confidence,'cfg_context',e.cfg_context,\
           'generated_origin',e.generated_origin,'stale_edge',false,'evidence',e.evidence) \
         FROM semantic_edges e \
         JOIN semantic_snapshots ss ON ss.id=e.snapshot_id \
         JOIN analysis_runs ar ON ar.id=ss.run_id AND ar.status='completed' \
         JOIN semantic_symbols source ON source.snapshot_id=e.snapshot_id AND source.symbol_id=e.source_symbol_id \
         WHERE ss.project_id=$1 AND ss.status='active' AND e.target_symbol_id IS NULL \
           AND ($2::text IS NULL OR ss.profile_name=$2) \
           AND ($3::bigint IS NULL OR source.file_id=$3) \
           AND NOT EXISTS (SELECT 1 FROM indexed_files indexed WHERE indexed.project_id=ss.project_id AND indexed.indexed_at>ss.activated_at) \
           AND NOT EXISTS (SELECT 1 FROM projects project WHERE project.id=ss.project_id AND project.last_scanned_at>ss.activated_at) \
         ORDER BY source.qualified_name,e.call_site_span LIMIT $4",
    )
    .bind(project_id)
    .bind(profile)
    .bind(file_id)
    .bind(limit.min(50) as i64)
    .fetch_all(pool)
    .await?;
    let refresh_required = !stale_profiles.is_empty();
    Ok(serde_json::json!({
        "finding_total": finding_total,
        "returned_findings":rows.len(),
        "stale_profiles": stale_profiles,
        "refresh_required": refresh_required,
        "snapshots": snapshots,
        "unresolved_edge_total":unresolved_edge_total,
        "unresolved_edges": unresolved_edges,
        "findings": rows.into_iter().map(|row| serde_json::json!({
            "snapshot_id":row.snapshot_id,"id": row.id, "analysis": row.analysis_kind,
            "severity": row.severity, "title": row.title,"confidence": row.confidence,
            "risk_rationale": row.rationale, "symbol_id":row.symbol_id,
            "fully_qualified_name":row.qualified_name,"definition_span":row.definition_span,
            "witness_path": row.witness_path, "repair_location": row.repair_location,
            "details": row.details,"profile": row.profile_name,"language":row.language,
            "cfg_context":row.cfg_context,"generated_source_origin":row.generated_origin,
            "stale_edge_status":false
        })).collect::<Vec<_>>()
    }))
}

#[cfg(test)]
mod tests {
    use super::{SNAPSHOT_STATUS_SQL, semantic_refresh_lock_key};

    #[test]
    fn snapshot_status_sql_preserves_case_token_boundaries() {
        assert!(SNAPSHOT_STATUS_SQL.contains("'availability', CASE\n"));
        assert!(SNAPSHOT_STATUS_SQL.contains("THEN 'incomplete'\n"));
        assert!(SNAPSHOT_STATUS_SQL.contains("THEN 'partial'\n"));
        assert!(!SNAPSHOT_STATUS_SQL.contains("CASEWHEN"));
        assert!(!SNAPSHOT_STATUS_SQL.contains("'incomplete'WHEN"));
        assert!(!SNAPSHOT_STATUS_SQL.contains("'partial'ELSE"));
    }

    #[test]
    fn semantic_refresh_lock_key_is_text_safe_and_identity_preserving() {
        let request = serde_json::json!({
            "project": "mettail-rust",
            "profiles": ["default", "all-features"],
            "analyses": ["typed_interprocedural_scc"],
            "execution_mode": "safe",
        });
        let key = semantic_refresh_lock_key(386_164, &request);

        assert!(!key.as_bytes().contains(&0));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&key).expect("lock key is valid JSON"),
            serde_json::json!({
                "namespace": "semantic_refresh",
                "project_id": 386_164,
                "request": request.clone(),
            })
        );
        assert_ne!(key, semantic_refresh_lock_key(386_165, &request));

        let mut different_request = request;
        different_request["execution_mode"] = serde_json::json!("trusted");
        assert_ne!(key, semantic_refresh_lock_key(386_164, &different_request));
    }
}
