//! Hash-verified disk reads for files indexed under the asymmetric-storage
//! policy (`indexed_files.content IS NULL` + `content_recoverable_from_disk`).
//!
//! The production indexing path (`src/embed/pool.rs`) deliberately stores
//! `content = NULL` for plain-text files whose bytes are cheap to re-read from
//! disk, keeping only a `content_hash` (xxHash3-64). Consumers that need the
//! full text — the `read_file` MCP tool and the symbol-extraction cron —
//! recover it from disk and verify it against `content_hash`, so a file edited
//! since indexing is never silently mis-read. This module is the single shared
//! implementation of that fast-path so the call sites cannot diverge.
//!
//! Oversized plaintext files use the same policy without being admitted to
//! chunking or embedding: new rows carry a streaming byte hash and are fully
//! recoverable by static analysis. Rows created before v85 instead carry a
//! synthetic size/mtime fingerprint and `recoverable = false`; analysis-only
//! recovery verifies that legacy fingerprint before and after the read so
//! existing installations do not need a full reindex.

use std::fs::Metadata;
use std::io::{self, Read};
use std::path::Path;

use chrono::{DateTime, Utc};
use xxhash_rust::xxh3::{Xxh3, xxh3_64};

/// Identity and basic source metrics computed in one bounded-memory pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileFingerprint {
    /// xxHash3-64 of the complete byte stream, reinterpreted for PostgreSQL.
    pub content_hash: i64,
    /// Rust `str::lines()`-equivalent line count, saturated at `i32::MAX` for
    /// the `indexed_files.line_count` column.
    pub line_count: i32,
}

/// Outcome of a hash-verified disk read for a content-NULL file.
pub enum DiskReadOutcome {
    /// Disk bytes read and hash-verified against `indexed_files.content_hash`.
    Hit(String),
    /// The file exists but its bytes no longer match the indexed hash (edited
    /// since indexing); the caller should fall back or skip rather than trust
    /// stale content.
    HashMismatch,
    /// The file is gone from disk (deleted/moved since indexing).
    Missing,
    /// Read failed for any other reason (permissions, non-UTF-8 bytes, …).
    IoError,
    /// Not eligible for the disk fast-path: `content_recoverable_from_disk` is
    /// false or `content_hash` is absent.
    NotRecoverable,
}

/// The canonical content hash pgmcp stores in `indexed_files.content_hash`:
/// xxHash3-64 of the bytes, reinterpreted as `i64` for Postgres `BIGINT`.
/// Centralizes the `xxh3_64(..) as i64` convention shared by the indexer
/// (`src/embed/pool.rs`) and the read/extract disk fast-paths.
pub fn content_hash_i64(bytes: &[u8]) -> i64 {
    xxh3_64(bytes) as i64
}

/// Stream a file through XXH3 and count its lines without retaining contents.
///
/// `expected` is the metadata snapshot that made the indexer choose the
/// oversized path. The file must have the same size and modification time both
/// immediately before and after hashing; otherwise the caller retries instead
/// of publishing a hash paired with stale metadata.
pub fn fingerprint_file(path: &Path, expected: &Metadata) -> io::Result<FileFingerprint> {
    let before = std::fs::metadata(path)?;
    if !same_file_version(expected, &before)? {
        return Err(changed_during_read_error(path));
    }

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Xxh3::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut newline_count = 0_u64;
    let mut final_byte = None;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let bytes = &buffer[..read];
        hasher.update(bytes);
        newline_count = newline_count
            .saturating_add(bytes.iter().filter(|&&byte| byte == b'\n').count() as u64);
        final_byte = bytes.last().copied();
    }

    let after = std::fs::metadata(path)?;
    if !same_file_version(expected, &after)? {
        return Err(changed_during_read_error(path));
    }
    let logical_lines = if before.len() == 0 {
        0
    } else {
        newline_count.saturating_add(u64::from(final_byte != Some(b'\n')))
    };
    Ok(FileFingerprint {
        content_hash: hasher.digest() as i64,
        line_count: i32::try_from(logical_lines).unwrap_or(i32::MAX),
    })
}

/// Reproduces the pre-v85 oversized-placeholder identity: XXH3 over the
/// little-endian `(size_bytes, mtime_nanos)` pair.
pub fn legacy_metadata_content_hash(metadata: &Metadata) -> io::Result<i64> {
    let size_bytes = metadata.len() as i64;
    let modified_at: DateTime<Utc> = metadata.modified()?.into();
    let mtime_nanos = modified_at.timestamp_nanos_opt().unwrap_or(0);
    let mut hash_buf = [0_u8; 16];
    hash_buf[..8].copy_from_slice(&size_bytes.to_le_bytes());
    hash_buf[8..].copy_from_slice(&mtime_nanos.to_le_bytes());
    Ok(content_hash_i64(&hash_buf))
}

/// Read `path` from disk and verify it against `expected_hash`
/// (`indexed_files.content_hash`, an xxHash3-64 stored as `i64`). Mirrors the
/// `read_file` tool's disk fast-path so the two consumers cannot drift.
pub fn read_disk_verified(
    path: &str,
    recoverable: bool,
    expected_hash: Option<i64>,
) -> DiskReadOutcome {
    let Some(expected) = expected_hash else {
        return DiskReadOutcome::NotRecoverable;
    };
    if !recoverable {
        return DiskReadOutcome::NotRecoverable;
    }
    match std::fs::read_to_string(path) {
        Ok(bytes) => {
            if content_hash_i64(bytes.as_bytes()) == expected {
                DiskReadOutcome::Hit(bytes)
            } else {
                DiskReadOutcome::HashMismatch
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DiskReadOutcome::Missing,
        Err(_) => DiskReadOutcome::IoError,
    }
}

/// Resolve disk-backed source for static analysis.
///
/// New asymmetric-storage and oversized rows take the normal byte-hash path.
/// A legacy oversized placeholder (`truncated && !recoverable`) is admitted by
/// its historical size/mtime identity, checked before and after the read. This
/// compatibility path is intentionally not used by general file retrieval.
pub fn read_analysis_source_verified(
    path: &str,
    recoverable: bool,
    expected_hash: Option<i64>,
    truncated: bool,
) -> DiskReadOutcome {
    if recoverable || !truncated {
        return read_disk_verified(path, recoverable, expected_hash);
    }
    let Some(expected) = expected_hash else {
        return DiskReadOutcome::NotRecoverable;
    };

    let before = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => return disk_error_outcome(error),
    };
    match legacy_metadata_content_hash(&before) {
        Ok(hash) if hash == expected => {}
        Ok(_) => return DiskReadOutcome::HashMismatch,
        Err(error) => return disk_error_outcome(error),
    }

    let source = match std::fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) => return disk_error_outcome(error),
    };
    let after = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => return disk_error_outcome(error),
    };
    match legacy_metadata_content_hash(&after) {
        Ok(hash) if hash == expected => DiskReadOutcome::Hit(source),
        Ok(_) => DiskReadOutcome::HashMismatch,
        Err(error) => disk_error_outcome(error),
    }
}

fn same_file_version(left: &Metadata, right: &Metadata) -> io::Result<bool> {
    Ok(left.len() == right.len() && left.modified()? == right.modified()?)
}

fn changed_during_read_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "'{}' changed while its content hash was being computed",
            path.display()
        ),
    )
}

fn disk_error_outcome(error: io::Error) -> DiskReadOutcome {
    if error.kind() == io::ErrorKind::NotFound {
        DiskReadOutcome::Missing
    } else {
        DiskReadOutcome::IoError
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "pgmcp_disk_read_{}_{}.txt",
            std::process::id(),
            tag
        ))
    }

    #[test]
    fn hit_when_hash_matches() {
        let path = scratch_path("hit");
        let body = "fn alpha() {}\n";
        std::fs::write(&path, body).expect("write scratch");
        let outcome = read_disk_verified(
            path.to_str().expect("utf8 path"),
            true,
            Some(content_hash_i64(body.as_bytes())),
        );
        let _ = std::fs::remove_file(&path);
        assert!(
            matches!(outcome, DiskReadOutcome::Hit(ref s) if s == body),
            "matching hash must return Hit with the disk bytes"
        );
    }

    #[test]
    fn mismatch_when_hash_differs() {
        let path = scratch_path("mismatch");
        std::fs::write(&path, "current bytes\n").expect("write scratch");
        let outcome = read_disk_verified(path.to_str().expect("utf8 path"), true, Some(0x1234));
        let _ = std::fs::remove_file(&path);
        assert!(matches!(outcome, DiskReadOutcome::HashMismatch));
    }

    #[test]
    fn missing_when_file_absent() {
        let path = scratch_path("absent");
        let _ = std::fs::remove_file(&path); // ensure absent
        let outcome = read_disk_verified(path.to_str().expect("utf8 path"), true, Some(42));
        assert!(matches!(outcome, DiskReadOutcome::Missing));
    }

    #[test]
    fn not_recoverable_without_flag_or_hash() {
        let path = scratch_path("flag");
        std::fs::write(&path, "x").expect("write scratch");
        // recoverable=false → NotRecoverable regardless of hash
        assert!(matches!(
            read_disk_verified(path.to_str().expect("utf8 path"), false, Some(1)),
            DiskReadOutcome::NotRecoverable
        ));
        // hash absent → NotRecoverable regardless of flag
        assert!(matches!(
            read_disk_verified(path.to_str().expect("utf8 path"), true, None),
            DiskReadOutcome::NotRecoverable
        ));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn streaming_fingerprint_matches_in_memory_source() {
        let path = scratch_path("stream_hash");
        let body = "0123456789abcdef\n".repeat(20_000);
        std::fs::write(&path, &body).expect("write scratch");
        let metadata = std::fs::metadata(&path).expect("metadata");
        let streamed = fingerprint_file(&path, &metadata).expect("streaming fingerprint");
        let _ = std::fs::remove_file(&path);
        assert_eq!(streamed.content_hash, content_hash_i64(body.as_bytes()));
        assert_eq!(streamed.line_count, body.lines().count() as i32);
    }

    #[test]
    fn streaming_line_count_matches_str_lines_edge_cases() {
        for (tag, body) in [
            ("empty", ""),
            ("single", "one"),
            ("trailing_newline", "one\n"),
            ("blank_line", "\n"),
            ("crlf", "one\r\ntwo\r\n"),
        ] {
            let path = scratch_path(tag);
            std::fs::write(&path, body).expect("write scratch");
            let metadata = std::fs::metadata(&path).expect("metadata");
            let streamed = fingerprint_file(&path, &metadata).expect("streaming fingerprint");
            let _ = std::fs::remove_file(&path);
            assert_eq!(
                streamed.line_count,
                body.lines().count() as i32,
                "line-count mismatch for {tag}"
            );
        }
    }

    #[test]
    fn legacy_oversized_placeholder_is_analysis_recoverable() {
        let path = scratch_path("legacy_oversized");
        let body = "fn recursive() { recursive(); }\n";
        std::fs::write(&path, body).expect("write scratch");
        let metadata = std::fs::metadata(&path).expect("metadata");
        let legacy_hash = legacy_metadata_content_hash(&metadata).expect("legacy hash");

        let outcome = read_analysis_source_verified(
            path.to_str().expect("utf8 path"),
            false,
            Some(legacy_hash),
            true,
        );
        let _ = std::fs::remove_file(&path);
        assert!(matches!(outcome, DiskReadOutcome::Hit(ref source) if source == body));
    }

    #[test]
    fn legacy_oversized_placeholder_rejects_stale_metadata() {
        let path = scratch_path("legacy_stale");
        std::fs::write(&path, "old\n").expect("write scratch");
        let metadata = std::fs::metadata(&path).expect("metadata");
        let legacy_hash = legacy_metadata_content_hash(&metadata).expect("legacy hash");
        std::fs::write(&path, "new and differently sized\n").expect("rewrite scratch");

        let outcome = read_analysis_source_verified(
            path.to_str().expect("utf8 path"),
            false,
            Some(legacy_hash),
            true,
        );
        let _ = std::fs::remove_file(&path);
        assert!(matches!(outcome, DiskReadOutcome::HashMismatch));
    }
}
