//! Migration step 73: backfill `indexed_files.content_recoverable_from_disk` for
//! the code/plain-text rows that a missing backfill stranded at `false` (P2b).
//!
//! # The bug
//!
//! The column was added (see `migrations.rs`, the `ALTER TABLE … ADD COLUMN
//! content_recoverable_from_disk BOOLEAN NOT NULL DEFAULT FALSE`) **without a
//! backfill**. Under the asymmetric-storage policy the indexer stores
//! `content = NULL` for plain-text / code languages and recovers their text from
//! disk on demand — those rows must carry `content_recoverable_from_disk = true`.
//! But every row that had already been indexed (as `content = NULL`) *before* the
//! column existed inherited the `DEFAULT FALSE`, and an unchanged file is never
//! re-indexed (Level-2 content-hash skip in `src/embed/pool.rs`), so those rows
//! were frozen at `false` forever.
//!
//! Consequence: `read_disk_verified` (`src/db/disk_read.rs`) returns
//! `NotRecoverable` whenever `content IS NULL AND NOT content_recoverable_from_disk`,
//! so symbol extraction, `read_file`'s disk fallback, and `graph_analysis`'s disk
//! fallback all **refused to read these files from disk** — silently dropping
//! symbols, references, and occurrences for them. Live count at the time of this
//! fix: **8,134** such rows (down to 0-byte `__init__.py` files), spanning
//! rust/python/text/… — none of them genuinely oversized.
//!
//! # Why the backfill is safe
//!
//! The target rows are exactly `content IS NULL AND NOT content_recoverable_from_disk
//! AND NOT truncated AND content_hash IS NOT NULL`:
//!   - `content IS NULL` — inline-content rows (document languages) are untouched.
//!   - `NOT truncated` — at the time v73 shipped, the size-gate path
//!     (`src/embed/pool.rs`) wrote `content = NULL` + `recoverable = false` with a
//!     synthetic size/mtime identity. Excluding those historical rows kept this
//!     migration from mislabeling that identity as a byte hash. v85 later gave
//!     static analysis a dedicated verifier for those legacy rows; current
//!     oversized rows carry a real streaming byte hash and set `recoverable`.
//!   - `content_hash IS NOT NULL` — a **real** xxHash3 of the file bytes (verified
//!     live: all 8,134 rows have one), so the disk read is hash-checked. An
//!     unchanged file verifies (Hit → extracted); a changed file mismatches
//!     (`HashMismatch` → transient skip until re-indexed); a deleted file is
//!     `Missing` (skip). Flipping the flag can therefore never surface stale bytes.
//!
//! The `DEFAULT FALSE` is intentionally left in place: every live insert path sets
//! the flag explicitly (`src/embed/pool.rs`), so the default is never consulted by
//! current code; and the companion self-healing change to
//! `list_files_for_symbol_extraction` (always list a `recoverable` file that was
//! never successfully extracted) drains this backfill on the next extraction pass
//! and prevents any future recoverable row from being stranded past the watermark.
//!
//! Idempotent: a second run matches nothing (the rows are already `true`).

use sqlx::PgPool;

pub(super) const BACKFILL_CONTENT_RECOVERABLE: i32 = 73;
pub(super) const BACKFILL_CONTENT_RECOVERABLE_NAME: &str = "backfill_content_recoverable";

pub(super) async fn apply(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE indexed_files
            SET content_recoverable_from_disk = true
          WHERE content IS NULL
            AND content_recoverable_from_disk = false
            AND truncated = false
            AND content_hash IS NOT NULL",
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
        assert_eq!(BACKFILL_CONTENT_RECOVERABLE, 73);
        assert_eq!(
            BACKFILL_CONTENT_RECOVERABLE_NAME,
            "backfill_content_recoverable"
        );
    }
}
