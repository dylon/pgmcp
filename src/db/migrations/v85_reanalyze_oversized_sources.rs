//! Migration step 85: make previously reconciled oversized placeholders
//! eligible for symbol extraction again.
//!
//! Before v85, an oversized row stored a synthetic size/mtime hash and was
//! deliberately marked non-recoverable. Symbol extraction recorded that hash
//! in `extracted_content_hash` after its permanent skip, so merely teaching the
//! analysis reader how to verify legacy placeholders would not re-list them.
//! Clearing the extraction marker once lets the normal hash-drift predicate
//! select each row. A successful extraction records the marker again.

use sqlx::PgPool;

pub(super) const REANALYZE_OVERSIZED_SOURCES: i32 = 85;
pub(super) const REANALYZE_OVERSIZED_SOURCES_NAME: &str = "reanalyze_oversized_sources";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE indexed_files
            SET extracted_content_hash = NULL
          WHERE truncated = true
            AND content IS NULL
            AND content_recoverable_from_disk = false
            AND extracted_content_hash IS NOT NULL",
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
        assert_eq!(REANALYZE_OVERSIZED_SOURCES, 85);
        assert_eq!(
            REANALYZE_OVERSIZED_SOURCES_NAME,
            "reanalyze_oversized_sources"
        );
    }
}
