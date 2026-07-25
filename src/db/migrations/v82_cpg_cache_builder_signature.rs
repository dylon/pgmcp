//! Migration step 82: `cpg_cache.builder_sig` — make the CPG cache aware of the
//! *builder* that produced each blob, not just the source it was built from
//! (ADR-043 §4, the parsing-stack staleness class).
//!
//! # What & why
//!
//! v79 keys cache validity on `content_sha` alone: a hit whose hash still matches
//! the file's current content is served. That is exactly right for *source*
//! changes and exactly blind to *builder* changes. When libcpg v0.1.1 moved to
//! tree-sitter 0.26.11 and bumped `tree-sitter-rust` 0.23 → 0.24, every cached
//! blob became the output of a grammar the code no longer uses — and, because the
//! source bytes were untouched, would have been served forever.
//!
//! This is the same failure mode ADR-017 fixed for topic models and
//! `src/parsing/extraction_signature.rs` fixes for symbol extraction: a cache
//! keyed only by input, when the *function* also varies. The fix is to include the
//! function's identity in the key.
//!
//! # Mechanism
//!
//! `builder_sig` records `cpg::cache::CPG_BUILDER_SIGNATURE` — a descriptive token
//! naming the libcpg release and grammar behind the blob (the same idiom as
//! `pgmcp-pattern-embedding-v6` / `pgmcp-topics-v3`). `CpgService::get` now
//! requires **both** the hash and the signature to match; a blob written by any
//! other builder is a miss, so it is rebuilt and upserted with the current
//! signature. Bump the constant whenever libcpg or its grammar changes.
//!
//! Pre-existing rows get `builder_sig = NULL`, which can never equal the current
//! signature, so the entire cache invalidates exactly once and re-warms lazily on
//! tool use (no cron, no bulk rebuild — the v79 trade stands). The column is
//! deliberately nullable for that reason: it is the "unknown builder" marker, and
//! a NOT NULL default would have to invent a lie about who built those blobs.
//!
//! Idempotent: `ADD COLUMN IF NOT EXISTS`.

use sqlx::PgPool;

pub(super) const CPG_CACHE_BUILDER_SIGNATURE: i32 = 82;
pub(super) const CPG_CACHE_BUILDER_SIGNATURE_NAME: &str = "cpg_cache_builder_signature";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("ALTER TABLE cpg_cache ADD COLUMN IF NOT EXISTS builder_sig TEXT")
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_version_is_stable() {
        assert_eq!(CPG_CACHE_BUILDER_SIGNATURE, 82);
        assert_eq!(
            CPG_CACHE_BUILDER_SIGNATURE_NAME,
            "cpg_cache_builder_signature"
        );
    }
}
