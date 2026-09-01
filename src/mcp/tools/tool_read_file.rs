//! `tool_read_file` — MCP tool body, extracted from `super::super::server`.
//!
//! Supports three modes:
//!
//! - **Full file** (no range params): return `indexed_files.content` as
//!   before. Content-NULL, storage-limited files stay on the bounded chunk
//!   path; static-analysis recovery is intentionally separate because it may
//!   materialize the complete source.
//! - **Line region** (`start_line` + `end_line`): return only the chunks
//!   whose ranges overlap, trimmed to the requested lines. A storage-limited
//!   source with no chunks is hash-verified and sliced from disk.
//! - **Chunk range** (`chunk_index_start` + `chunk_index_end`): return
//!   the chunks in that index span verbatim.
//!
//! The region modes always also include `file_info`-style metadata so
//! callers can plan further reads without an extra round-trip.

#![allow(unused_imports)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, Content, LoggingLevel};
use serde::Serialize;
use serde_json::json;
use tracing::{debug, error, info};

use crate::context::SystemContext;
use crate::db::disk_read::{DiskReadOutcome, read_disk_verified};
use crate::db::queries::{FileChunkRow, FileContent};
use crate::mcp::server::*;

#[derive(Debug, Serialize)]
struct ChunkResponse {
    chunk_index: i32,
    start_line: i32,
    end_line: i32,
    content: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
struct RegionResponse {
    path: String,
    language: Option<String>,
    /// True when the response is a strict subset of the file's chunks.
    is_region: bool,
    /// Total chunks in the file (so callers can page).
    total_chunks: i32,
    /// Effective line range covered by the returned chunks (1-based,
    /// inclusive). `None` for empty results.
    region_start_line: Option<i32>,
    region_end_line: Option<i32>,
    chunks: Vec<ChunkResponse>,
}

pub async fn tool_read_file(
    ctx: &SystemContext,
    params: ReadFileParams,
) -> Result<CallToolResult, McpError> {
    let start = Instant::now();
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    debug!(
        tool = "read_file",
        path = %params.path,
        start_line = ?params.start_line,
        end_line = ?params.end_line,
        chunk_index_start = ?params.chunk_index_start,
        chunk_index_end = ?params.chunk_index_end,
        "MCP tool invoked"
    );

    let has_line_range = params.start_line.is_some() || params.end_line.is_some();
    let has_chunk_range = params.chunk_index_start.is_some() || params.chunk_index_end.is_some();
    if has_line_range && has_chunk_range {
        return Err(McpError::invalid_params(
            "Specify either start_line/end_line OR chunk_index_start/chunk_index_end, not both"
                .to_string(),
            None,
        ));
    }

    if has_line_range {
        return read_line_region(ctx, &params, start).await;
    }
    if has_chunk_range {
        return read_chunk_range(ctx, &params, start).await;
    }

    // Default: whole-file read. Storage-limited rows deliberately avoid the
    // whole-file disk fast-path: analysis may need the complete source, but an
    // interactive retrieval should remain bounded. Line-range reads recover a
    // verified slice directly from disk when no indexed chunks exist.
    let file = ctx.db().read_file(&params.path).await.map_err(|e| {
        error!(tool = "read_file", error = %e, "MCP tool failed");
        McpError::internal_error(format!("Read failed: {}", e), None)
    })?;

    let result = match file {
        None => {
            debug!(
                tool = "read_file",
                found = false,
                duration_ms = start.elapsed().as_millis() as u64,
                "MCP tool completed",
            );
            return Ok(CallToolResult::success(vec![Content::text(format!(
                "File not found in index: {}",
                params.path
            ))]));
        }
        Some(file) if file.content.is_none() && file.truncated => {
            stitch_chunks(ctx, &params.path, file).await?
        }
        Some(mut file) if file.content.is_none() => {
            // Content is NULL because the indexer selected asymmetric storage
            // for an ordinary source file. Try the disk fast-path first; on
            // hash mismatch, disk-IO error, or an ineligible row, fall back to
            // stitching indexed chunks.
            match read_disk_verified(
                &params.path,
                file.content_recoverable_from_disk,
                file.content_hash,
            ) {
                DiskReadOutcome::Hit(disk_bytes) => {
                    ctx.stats()
                        .read_file_disk_hits
                        .fetch_add(1, Ordering::Relaxed);
                    file.content = Some(disk_bytes);
                    file
                }
                DiskReadOutcome::HashMismatch => {
                    info!(
                        tool = "read_file",
                        path = %params.path,
                        "Disk file changed since indexing (hash mismatch); falling back to chunks"
                    );
                    ctx.stats()
                        .read_file_disk_hash_mismatches
                        .fetch_add(1, Ordering::Relaxed);
                    stitch_chunks(ctx, &params.path, file).await?
                }
                DiskReadOutcome::Missing | DiskReadOutcome::IoError => {
                    info!(
                        tool = "read_file",
                        path = %params.path,
                        "Disk read failed; falling back to chunks"
                    );
                    ctx.stats()
                        .read_file_disk_io_errors
                        .fetch_add(1, Ordering::Relaxed);
                    stitch_chunks(ctx, &params.path, file).await?
                }
                DiskReadOutcome::NotRecoverable => stitch_chunks(ctx, &params.path, file).await?,
            }
        }
        Some(file) => file,
    };

    let json = serde_json::to_string_pretty(&result)
        .map_err(|e| McpError::internal_error(format!("Serialization failed: {}", e), None))?;

    debug!(
        tool = "read_file",
        found = true,
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );
    Ok(CallToolResult::success(vec![Content::text(json)]))
}

/// Recover `content` by fetching every chunk for the file and joining
/// them with `\n\n`. Falls back to leaving `content = None` if the file
/// has no chunks (e.g. a storage-limited source with no extracted
/// text). Bumps `read_file_chunk_stitches` to record the slower path.
async fn stitch_chunks(
    ctx: &SystemContext,
    path: &str,
    mut file: FileContent,
) -> Result<FileContent, McpError> {
    ctx.stats()
        .read_file_chunk_stitches
        .fetch_add(1, Ordering::Relaxed);
    let summary = ctx
        .db()
        .file_chunk_summary(path)
        .await
        .map_err(|e| McpError::internal_error(format!("Chunk summary failed: {}", e), None))?;
    if summary.chunk_count > 0 {
        let chunks = ctx
            .db()
            .get_chunks_in_index_range(path, 0, i32::MAX)
            .await
            .map_err(|e| McpError::internal_error(format!("Chunk fetch failed: {}", e), None))?;
        // Fail-fast size bound. A content-NULL file only reaches this path because
        // it exceeded the index inline-size cap (it is an OVERSIZED file), so
        // stitching every chunk can materialize a multi-MB string — the source of
        // the pathological read_file tail latency and a token-budget sink. Cap the
        // stitched bytes and direct the caller to a ranged read for the remainder.
        // The first chunk is always included so a lone huge chunk still returns
        // something actionable.
        const MAX_STITCH_BYTES: usize = 1024 * 1024; // 1 MiB
        let mut stitched = String::new();
        let mut truncated_at: Option<i32> = None;
        for c in chunks.iter() {
            let addition = c.content.len() + if stitched.is_empty() { 0 } else { 2 };
            if !stitched.is_empty() && stitched.len() + addition > MAX_STITCH_BYTES {
                truncated_at = Some(c.chunk_index);
                break;
            }
            if !stitched.is_empty() {
                stitched.push_str("\n\n");
            }
            stitched.push_str(&c.content);
        }
        if let Some(idx) = truncated_at {
            stitched.push_str(&format!(
                "\n\n[read_file: content truncated at ~{} KiB (stopped before chunk {} of {}). \
                 This file exceeds the inline-size cap; request a specific range with \
                 start_line/end_line or chunk_index_start/chunk_index_end to read the rest.]",
                MAX_STITCH_BYTES / 1024,
                idx,
                summary.chunk_count
            ));
        }
        file.content = Some(stitched);
    }
    Ok(file)
}

async fn read_line_region(
    ctx: &SystemContext,
    params: &ReadFileParams,
    start: Instant,
) -> Result<CallToolResult, McpError> {
    let start_line = params.start_line.unwrap_or(1).max(1);
    let end_line = params.end_line.unwrap_or(i32::MAX).max(start_line);

    let chunks = ctx
        .db()
        .get_file_region_by_lines(&params.path, start_line, end_line)
        .await
        .map_err(|e| McpError::internal_error(format!("Region fetch failed: {}", e), None))?;

    if chunks.is_empty() {
        if let Some(disk_region) =
            recover_storage_limited_line_region(ctx, &params.path, start_line, end_line).await?
        {
            return finish_region(ctx, &params.path, vec![disk_region], Some(1), start).await;
        }
        return Ok(CallToolResult::success(vec![Content::text(format!(
            "No chunks overlap the requested line range [{}, {}] for path {}",
            start_line, end_line, params.path
        ))]));
    }

    finish_region(
        ctx,
        &params.path,
        clip_chunks_to_lines(chunks, start_line, end_line),
        None,
        start,
    )
    .await
}

async fn read_chunk_range(
    ctx: &SystemContext,
    params: &ReadFileParams,
    start: Instant,
) -> Result<CallToolResult, McpError> {
    let idx_start = params.chunk_index_start.unwrap_or(0).max(0);
    let idx_end = params.chunk_index_end.unwrap_or(i32::MAX).max(idx_start);

    let chunks = ctx
        .db()
        .get_chunks_in_index_range(&params.path, idx_start, idx_end)
        .await
        .map_err(|e| McpError::internal_error(format!("Chunk-range fetch failed: {}", e), None))?;

    if chunks.is_empty() {
        return Ok(CallToolResult::success(vec![Content::text(format!(
            "No chunks in range [{}, {}] for path {}",
            idx_start, idx_end, params.path
        ))]));
    }

    finish_region(ctx, &params.path, chunks, None, start).await
}

/// Recover a bounded line region for a storage-limited source that has no
/// indexed chunks. The complete disk source is hash-verified before any bytes
/// are returned, then dropped after the requested region is materialized.
async fn recover_storage_limited_line_region(
    ctx: &SystemContext,
    path: &str,
    start_line: i32,
    end_line: i32,
) -> Result<Option<FileChunkRow>, McpError> {
    let Some(file) = ctx
        .db()
        .read_file(path)
        .await
        .map_err(|e| McpError::internal_error(format!("File lookup failed: {e}"), None))?
    else {
        return Ok(None);
    };
    if file.content.is_some() || !file.truncated {
        return Ok(None);
    }

    let source = match read_disk_verified(
        &file.path,
        file.content_recoverable_from_disk,
        file.content_hash,
    ) {
        DiskReadOutcome::Hit(source) => source,
        DiskReadOutcome::HashMismatch => {
            return Err(McpError::internal_error(
                format!("'{path}' changed on disk since indexing; re-index before reading it"),
                None,
            ));
        }
        DiskReadOutcome::Missing => {
            return Err(McpError::internal_error(
                format!("'{path}' is missing on disk"),
                None,
            ));
        }
        DiskReadOutcome::IoError => {
            return Err(McpError::internal_error(
                format!("failed to read '{path}' from disk"),
                None,
            ));
        }
        DiskReadOutcome::NotRecoverable => return Ok(None),
    };
    ctx.stats()
        .read_file_disk_hits
        .fetch_add(1, Ordering::Relaxed);

    let requested = i64::from(end_line) - i64::from(start_line) + 1;
    let lines = source
        .lines()
        .skip((start_line - 1) as usize)
        .take(requested as usize)
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return Ok(None);
    }
    let actual_end = start_line.saturating_add(lines.len() as i32 - 1);
    Ok(Some(FileChunkRow {
        chunk_index: 0,
        start_line,
        end_line: actual_end,
        content: lines.join("\n"),
    }))
}

async fn finish_region(
    ctx: &SystemContext,
    path: &str,
    chunks: Vec<FileChunkRow>,
    total_chunks_override: Option<i32>,
    start: Instant,
) -> Result<CallToolResult, McpError> {
    let summary = ctx
        .db()
        .file_chunk_summary(path)
        .await
        .map_err(|e| McpError::internal_error(format!("Chunk summary failed: {}", e), None))?;
    let info = ctx
        .db()
        .file_info(path)
        .await
        .map_err(|e| McpError::internal_error(format!("File info failed: {}", e), None))?;

    let region_start_line = chunks.first().map(|c| c.start_line);
    let region_end_line = chunks.last().map(|c| c.end_line);
    let chunk_responses: Vec<ChunkResponse> = chunks
        .into_iter()
        .map(|c| ChunkResponse {
            chunk_index: c.chunk_index,
            start_line: c.start_line,
            end_line: c.end_line,
            content: c.content,
        })
        .collect();

    let resp = RegionResponse {
        path: path.to_string(),
        language: info.map(|i| i.language),
        is_region: true,
        total_chunks: total_chunks_override.unwrap_or(summary.chunk_count),
        region_start_line,
        region_end_line,
        chunks: chunk_responses,
    };

    // Shadow-ASR channel (Phase D2b): project-scoped effect distribution.
    let effect_breakdown = match ctx.db().pool() {
        Some(pool) => {
            let pid =
                crate::mcp::tools::sema_helpers::effects::project_id_for_path(pool, path).await;
            crate::mcp::tools::sema_helpers::effects::effect_breakdown_json(pool, pid).await
        }
        None => serde_json::json!({}),
    };

    let envelope = serde_json::json!({
        "resp": resp,
        "effect_breakdown": effect_breakdown,
    });

    let json = serde_json::to_string_pretty(&envelope)
        .map_err(|e| McpError::internal_error(format!("Serialization failed: {}", e), None))?;
    debug!(
        tool = "read_file",
        is_region = true,
        duration_ms = start.elapsed().as_millis() as u64,
        "MCP tool completed",
    );
    Ok(CallToolResult::success(vec![Content::text(json)]))
}

fn clip_chunks_to_lines(
    chunks: Vec<FileChunkRow>,
    start_line: i32,
    end_line: i32,
) -> Vec<FileChunkRow> {
    chunks
        .into_iter()
        .map(|c| {
            let want_start = start_line.max(c.start_line);
            let want_end = end_line.min(c.end_line);
            if want_start == c.start_line && want_end == c.end_line {
                return c;
            }
            let body_lines: Vec<&str> = c.content.split('\n').collect();
            let total_in_chunk = (c.end_line - c.start_line) as usize + 1;
            let local_start = (want_start - c.start_line).max(0) as usize;
            let local_end = (want_end - c.start_line).min(total_in_chunk as i32 - 1) as usize;
            let clipped: Vec<&str> = body_lines
                .into_iter()
                .skip(local_start)
                .take(local_end - local_start + 1)
                .collect();
            FileChunkRow {
                chunk_index: c.chunk_index,
                start_line: want_start,
                end_line: want_end,
                content: clipped.join("\n"),
            }
        })
        .collect()
}
