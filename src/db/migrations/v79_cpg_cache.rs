//! Migration step 79: `cpg_cache` — content-hashed Code Property Graph blob
//! cache (P7b).
//!
//! # What & why
//!
//! P7b builds a per-file Code Property Graph (libcpg: AST + CFG + intraprocedural
//! DFG + the P7b-added PDG) on demand for the `program_slice` / `data_flow_query`
//! / `structural_pattern_search` tools. A CPG is large (~500 KB for a 10k-node
//! file) and cheaply re-derivable, so materializing all ~21k files (~10 GB) is the
//! wrong trade (Occam). Instead, `CpgService` builds on demand and caches a
//! serialized blob keyed by the source content hash: a hit whose `content_sha`
//! still matches the file's current hash is reused; otherwise the CPG is rebuilt
//! and the row upserted. The cache warms lazily on tool use — no cron.
//!
//! `content_sha` (not `file_id` alone) is the validity key: a re-indexed file with
//! changed content has a new hash, so a stale blob is never served (the `SELECT`
//! filters on the hash; on mismatch `CpgService` rebuilds and `ON CONFLICT
//! (file_id) DO UPDATE` replaces the row). The FK `ON DELETE CASCADE` reclaims
//! blobs for deleted files.
//!
//! Idempotent: `CREATE TABLE IF NOT EXISTS`.

use sqlx::PgPool;

pub(super) const CPG_CACHE: i32 = 79;
pub(super) const CPG_CACHE_NAME: &str = "cpg_cache";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS cpg_cache (
            file_id     BIGINT PRIMARY KEY REFERENCES indexed_files(id) ON DELETE CASCADE,
            content_sha TEXT   NOT NULL,
            lang        TEXT   NOT NULL,
            cpg_blob    BYTEA  NOT NULL,
            node_count  INT    NOT NULL,
            built_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )",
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
        assert_eq!(CPG_CACHE, 79);
        assert_eq!(CPG_CACHE_NAME, "cpg_cache");
    }
}
