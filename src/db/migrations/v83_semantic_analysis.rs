//! Durable, replaceable semantic-analysis snapshots.
//!
//! The existing graph-RAG schema is an excellent projection/query plane, but
//! it deliberately does not model compiler identities, call-site resolution,
//! cfg profiles, or provenance-rich analyzer findings.  These tables are the
//! language-neutral fact plane underneath that projection.  A refresh writes a
//! complete snapshot and atomically makes it active; old snapshots remain
//! available for audit until normal retention removes them.

use sqlx::PgPool;

pub(super) const SEMANTIC_ANALYSIS: i32 = 83;
pub(super) const SEMANTIC_ANALYSIS_NAME: &str = "semantic_analysis_snapshots";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::raw_sql(
        r#"
        CREATE TABLE IF NOT EXISTS analysis_runs (
            id UUID PRIMARY KEY,
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            task_id TEXT NOT NULL UNIQUE,
            requested_profiles JSONB NOT NULL DEFAULT '[]'::jsonb,
            requested_analyses JSONB NOT NULL DEFAULT '[]'::jsonb,
            execution_mode TEXT NOT NULL DEFAULT 'safe'
                CHECK (execution_mode IN ('safe', 'trusted')),
            status TEXT NOT NULL DEFAULT 'queued'
                CHECK (status IN ('queued', 'running', 'completed', 'failed', 'cancelled')),
            progress JSONB NOT NULL DEFAULT '{}'::jsonb,
            error TEXT,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
            started_at TIMESTAMPTZ,
            completed_at TIMESTAMPTZ
        );
        CREATE INDEX IF NOT EXISTS idx_analysis_runs_project_created
            ON analysis_runs(project_id, created_at DESC);

        CREATE TABLE IF NOT EXISTS semantic_snapshots (
            id UUID PRIMARY KEY,
            run_id UUID NOT NULL REFERENCES analysis_runs(id) ON DELETE CASCADE,
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            language TEXT NOT NULL,
            profile_name TEXT NOT NULL,
            source_fingerprint TEXT NOT NULL,
            analyzer_signature TEXT NOT NULL,
            execution_mode TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'building'
                CHECK (status IN ('building', 'active', 'superseded', 'failed')),
            capabilities JSONB NOT NULL DEFAULT '[]'::jsonb,
            coverage JSONB NOT NULL DEFAULT '{}'::jsonb,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
            activated_at TIMESTAMPTZ
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_semantic_snapshots_run_key
            ON semantic_snapshots(run_id, language, profile_name);
        CREATE INDEX IF NOT EXISTS idx_semantic_snapshots_project_profile
            ON semantic_snapshots(project_id, language, profile_name, created_at DESC);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_semantic_snapshots_one_active
            ON semantic_snapshots(project_id, language, profile_name)
            WHERE status = 'active';

        CREATE TABLE IF NOT EXISTS semantic_symbols (
            snapshot_id UUID NOT NULL REFERENCES semantic_snapshots(id) ON DELETE CASCADE,
            symbol_id TEXT NOT NULL,
            parser_symbol_id BIGINT REFERENCES file_symbols(id) ON DELETE SET NULL,
            file_id BIGINT REFERENCES indexed_files(id) ON DELETE SET NULL,
            language TEXT NOT NULL,
            name TEXT NOT NULL,
            qualified_name TEXT NOT NULL,
            kind TEXT NOT NULL,
            relative_path TEXT,
            definition_span JSONB,
            cfg_context JSONB NOT NULL DEFAULT '{}'::jsonb,
            generated_origin JSONB,
            signature TEXT,
            evidence JSONB NOT NULL DEFAULT '{}'::jsonb,
            PRIMARY KEY (snapshot_id, symbol_id)
        );
        CREATE INDEX IF NOT EXISTS idx_semantic_symbols_lookup
            ON semantic_symbols(snapshot_id, qualified_name);
        CREATE INDEX IF NOT EXISTS idx_semantic_symbols_parser
            ON semantic_symbols(parser_symbol_id) WHERE parser_symbol_id IS NOT NULL;

        CREATE TABLE IF NOT EXISTS semantic_edges (
            id BIGSERIAL PRIMARY KEY,
            snapshot_id UUID NOT NULL REFERENCES semantic_snapshots(id) ON DELETE CASCADE,
            fingerprint TEXT NOT NULL,
            source_symbol_id TEXT NOT NULL,
            target_symbol_id TEXT,
            target_display TEXT,
            edge_kind TEXT NOT NULL,
            call_site_span JSONB,
            dispatch_kind TEXT,
            resolution_status TEXT NOT NULL,
            confidence DOUBLE PRECISION NOT NULL CHECK (confidence >= 0 AND confidence <= 1),
            cfg_context JSONB NOT NULL DEFAULT '{}'::jsonb,
            generated_origin JSONB,
            evidence JSONB NOT NULL DEFAULT '{}'::jsonb,
            UNIQUE (snapshot_id, fingerprint),
            FOREIGN KEY (snapshot_id, source_symbol_id)
                REFERENCES semantic_symbols(snapshot_id, symbol_id) ON DELETE CASCADE,
            FOREIGN KEY (snapshot_id, target_symbol_id)
                REFERENCES semantic_symbols(snapshot_id, symbol_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_semantic_edges_source
            ON semantic_edges(snapshot_id, source_symbol_id, edge_kind);
        CREATE INDEX IF NOT EXISTS idx_semantic_edges_target
            ON semantic_edges(snapshot_id, target_symbol_id, edge_kind);

        CREATE TABLE IF NOT EXISTS analysis_findings (
            id UUID PRIMARY KEY,
            snapshot_id UUID NOT NULL REFERENCES semantic_snapshots(id) ON DELETE CASCADE,
            fingerprint TEXT NOT NULL,
            analysis_kind TEXT NOT NULL CHECK (analysis_kind IN (
                'typed_interprocedural_scc',
                'recursive_ownership_drop_glue',
                'stack_risk',
                'generated_code_provenance',
                'traversal_complexity_memory_slope',
                'representation_escape',
                'consensus_impact'
            )),
            symbol_id TEXT,
            severity TEXT NOT NULL CHECK (severity IN ('info', 'low', 'medium', 'high', 'critical')),
            confidence DOUBLE PRECISION NOT NULL CHECK (confidence >= 0 AND confidence <= 1),
            title TEXT NOT NULL,
            rationale TEXT NOT NULL,
            witness_path JSONB NOT NULL DEFAULT '[]'::jsonb,
            repair_location JSONB,
            details JSONB NOT NULL DEFAULT '{}'::jsonb,
            created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
            UNIQUE (snapshot_id, fingerprint),
            FOREIGN KEY (snapshot_id, symbol_id)
                REFERENCES semantic_symbols(snapshot_id, symbol_id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_analysis_findings_snapshot_kind
            ON analysis_findings(snapshot_id, analysis_kind, severity);

        CREATE TABLE IF NOT EXISTS analysis_artifact_links (
            id BIGSERIAL PRIMARY KEY,
            snapshot_id UUID NOT NULL REFERENCES semantic_snapshots(id) ON DELETE CASCADE,
            finding_id UUID REFERENCES analysis_findings(id) ON DELETE CASCADE,
            artifact_kind TEXT NOT NULL,
            artifact_key TEXT NOT NULL,
            relation TEXT NOT NULL,
            provenance TEXT NOT NULL,
            confidence DOUBLE PRECISION NOT NULL DEFAULT 1.0
                CHECK (confidence >= 0 AND confidence <= 1),
            active BOOLEAN NOT NULL DEFAULT FALSE,
            evidence JSONB NOT NULL DEFAULT '{}'::jsonb,
            UNIQUE (snapshot_id, finding_id, artifact_kind, artifact_key, relation, provenance)
        );
        CREATE INDEX IF NOT EXISTS idx_analysis_artifact_links_artifact
            ON analysis_artifact_links(artifact_kind, artifact_key) WHERE active;

        ALTER TABLE experiment_samples
            ADD COLUMN IF NOT EXISTS dimensions JSONB NOT NULL DEFAULT '{}'::jsonb;
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(SEMANTIC_ANALYSIS, 83);
        assert_eq!(SEMANTIC_ANALYSIS_NAME, "semantic_analysis_snapshots");
    }
}
