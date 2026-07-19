//! Shared result-slimming helpers for the high-frequency search tools.
//!
//! The central re-encoder (`server::reencode_result_for_format`) handles the
//! *wire format* (compact JSON for token-sensitive clients). This module handles
//! *payload content*: truncating unbounded `chunk_content` to a snippet, capping
//! pathological long lines, projecting / eliding fields, and — critically —
//! enforcing an **absolute per-response ceiling for every client**.
//!
//! Before this, shaping was a *no-op for rich clients* (claude-code): they kept
//! full content with no upper bound, so a single `grep` was measured returning
//! **11.7M tokens** — enough to evict an agent's entire working context. "Rich"
//! now means *generous, never infinite*: rich clients get large per-hit and
//! per-response caps (tens of k tokens) instead of no cap, and every client gets
//! universal per-line truncation (minified/generated files pack multi-KB single
//! lines). When the response ceiling drops hits, a `truncated` envelope tells the
//! agent so it can narrow the query rather than silently paying — the "no silent
//! caps" principle.

use serde_json::Value;

use crate::db::queries::SearchResult;
use crate::mcp::client_profile::RenderCtx;

/// P6c: when `body == Some("summary")`, replace each hit's `chunk_content` with
/// its precomputed extractive `chunk_summary` (when present + non-empty) IN
/// PLACE, so downstream serialization / snippet-building ships the compact
/// summary instead of the code body — the opt-in 10–40×-fewer-tokens lever. A
/// chunk with no summary keeps its body, so the fallback is transparent and the
/// response shape is identical to `body="full"` (the summary is never a separate
/// field — see `SearchResult::chunk_summary`'s `skip_serializing`). Any other
/// `body` value (including the `None` default) is a no-op → full body. Applied
/// AFTER rerank/trim so only the returned hits are rewritten.
pub fn apply_summary_body(results: &mut [SearchResult], body: Option<&str>) {
    if body.map(str::trim) != Some("summary") {
        return;
    }
    for hit in results.iter_mut() {
        if let Some(summary) = hit.chunk_summary.as_deref() {
            let trimmed = summary.trim();
            if !trimmed.is_empty() {
                hit.chunk_content = trimmed.to_string();
            }
        }
    }
}

/// Default snippet length (chars of content) applied to `default_brief` clients
/// when they do not pass an explicit `snippet_length`.
pub const DEFAULT_BRIEF_SNIPPET: usize = 500;

/// Generous per-hit content cap (chars) for rich clients (claude-code) — large
/// enough to be useful, bounded so one giant chunk cannot dominate a response.
pub const RICH_MAX_HIT_CONTENT_CHARS: usize = 4_000;

/// Universal per-line cap (Unicode scalars). Applied regardless of client:
/// minified / generated files (the same class behind the symbol-name btree
/// overflow) carry multi-KB single lines, so even "a few lines of context" can
/// ship kilobytes. Cut lines get a trailing ellipsis.
pub const MAX_LINE_CHARS: usize = 500;

/// Absolute per-response content ceiling (chars) for rich clients — ≈30k tokens.
/// Generous, but finite: beyond this, trailing hits are dropped and a `truncated`
/// envelope is added.
pub const RICH_MAX_RESPONSE_CHARS: usize = 120_000;

/// Absolute per-response content ceiling (chars) for `default_brief` clients —
/// ≈6k tokens.
pub const BRIEF_MAX_RESPONSE_CHARS: usize = 24_000;

/// The content-field names search tools use across their result shapes.
const CONTENT_FIELDS: [&str; 3] = ["chunk_content", "content", "snippet"];
/// Fields that are redundant for a brief client (derivable from `path` / request
/// context) and dropped from `default_brief` output unless an explicit `fields`
/// projection is given.
const BRIEF_DROP_FIELDS: [&str; 2] = ["relative_path", "project_name"];

/// Char-safe truncation to `max_chars` with a trailing ellipsis. Counts by
/// Unicode scalar so we never split a multi-byte char.
pub fn truncate_chunk(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Truncate each `\n`-delimited line of `s` to `max_chars` scalars (cut lines get
/// a trailing ellipsis), preserving line structure. Returns `None` when no line
/// exceeds the cap, so the caller can avoid a reallocation in the common case.
fn truncate_lines(s: &str, max_chars: usize) -> Option<String> {
    let mut changed = false;
    let mut out = String::with_capacity(s.len());
    let mut first = true;
    for line in s.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        if line.chars().count() > max_chars {
            changed = true;
            out.extend(line.chars().take(max_chars));
            out.push('…');
        } else {
            out.push_str(line);
        }
    }
    changed.then_some(out)
}

/// Slim the `results`/`hits` array of a search envelope in place, in three passes:
///
/// 1. **Per-hit content shaping** — universal per-line truncation, then cap each
///    hit's content field to `snippet_len` (explicit), [`DEFAULT_BRIEF_SNIPPET`]
///    (brief), or [`RICH_MAX_HIT_CONTENT_CHARS`] (rich).
/// 2. **Field projection** — `fields` (explicit) keeps exactly those keys;
///    otherwise a `default_brief` client drops the redundant path/project fields.
/// 3. **Response budget** — drop trailing hits once the running serialized size
///    exceeds the per-client response ceiling (the first hit is always kept), and
///    record a `truncated` envelope so the omission is visible.
///
/// Unlike the previous version this is **never a no-op for rich clients**: they
/// still get generous caps, just not infinite ones. Small responses (short lines,
/// content under the caps) pass through unchanged.
pub fn shape_search_results(
    envelope: &mut Value,
    snippet_len: Option<usize>,
    fields: Option<&[String]>,
    rc: RenderCtx,
) {
    // Search tools name their hit array either "results" (semantic/text) or
    // "hits" (grep).
    let key = if envelope.get("results").is_some() {
        "results"
    } else {
        "hits"
    };

    let per_hit_cap = snippet_len.unwrap_or(if rc.default_brief {
        DEFAULT_BRIEF_SNIPPET
    } else {
        RICH_MAX_HIT_CONTENT_CHARS
    });
    let response_cap = if rc.default_brief {
        BRIEF_MAX_RESPONSE_CHARS
    } else {
        RICH_MAX_RESPONSE_CHARS
    };

    let omitted = {
        let Some(arr) = envelope.get_mut(key).and_then(|v| v.as_array_mut()) else {
            return;
        };

        // Pass 1 + 2 — per-hit content shaping and field projection.
        for item in arr.iter_mut() {
            let Some(obj) = item.as_object_mut() else {
                continue;
            };
            for field in CONTENT_FIELDS {
                let Some(Value::String(s)) = obj.get(field) else {
                    continue;
                };
                // Per-line truncation first (kills minified single-line blobs),
                // then the overall per-hit length cap.
                let line_capped = truncate_lines(s, MAX_LINE_CHARS);
                let effective = line_capped.as_deref().unwrap_or(s);
                let replacement = if effective.chars().count() > per_hit_cap {
                    Some(truncate_chunk(effective, per_hit_cap))
                } else {
                    line_capped
                };
                if let Some(t) = replacement {
                    obj.insert(field.to_string(), Value::String(t));
                }
            }

            match fields {
                Some(keep) => {
                    obj.retain(|k, _| keep.iter().any(|f| f == k));
                }
                None if rc.default_brief => {
                    for drop in BRIEF_DROP_FIELDS {
                        obj.remove(drop);
                    }
                }
                None => {}
            }
        }

        // Pass 3 — response budget. Keep at least the first hit; drop the rest
        // once the running serialized size would exceed the ceiling.
        let mut running = 0usize;
        let mut kept = arr.len();
        for (i, item) in arr.iter().enumerate() {
            let sz = serde_json::to_string(item).map(|s| s.len()).unwrap_or(0);
            if i > 0 && running + sz > response_cap {
                kept = i;
                break;
            }
            running += sz;
        }
        let omitted = arr.len() - kept;
        if omitted > 0 {
            arr.truncate(kept);
        }
        omitted
    };

    // The `arr` borrow has ended; record the omission on the envelope so the
    // agent knows the response was capped and can narrow the query.
    if omitted > 0
        && let Some(obj) = envelope.as_object_mut()
    {
        obj.insert(
            "truncated".to_string(),
            serde_json::json!({
                "hits_omitted": omitted,
                "reason": "response exceeded the per-call size ceiling",
                "hint": "narrow with glob/project/language, request an explicit `fields` projection, or page with a smaller `limit`",
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::client_profile::OutputFormat;
    use serde_json::json;

    fn brief() -> RenderCtx {
        RenderCtx {
            output_format: OutputFormat::CompactJson,
            default_brief: true,
            include_provenance: false,
        }
    }

    #[test]
    fn truncate_is_char_safe_and_adds_ellipsis() {
        assert_eq!(truncate_chunk("hello", 10), "hello");
        assert_eq!(truncate_chunk("hello world", 5), "hello…");
        // Multi-byte: never panics on a char boundary.
        let s = "αβγδεζηθ";
        let out = truncate_chunk(s, 3);
        assert_eq!(out, "αβγ…");
    }

    #[test]
    fn truncate_lines_caps_only_long_lines() {
        // No long line → None (no realloc).
        assert!(truncate_lines("short\nlines\nhere", 100).is_none());
        // One long line → capped with ellipsis, structure preserved.
        let s = format!("ok\n{}\nok", "x".repeat(600));
        let out = truncate_lines(&s, 500).expect("a 600-char line must be capped");
        let mid = out.split('\n').nth(1).unwrap();
        assert_eq!(mid.chars().count(), 501); // 500 + ellipsis
        assert_eq!(out.split('\n').next().unwrap(), "ok");
    }

    #[test]
    fn brief_truncates_content_and_drops_redundant_fields() {
        let mut env = json!({
            "results": [{
                "path": "/abs/x.rs",
                "relative_path": "x.rs",
                "project_name": "p",
                "chunk_content": "x".repeat(1000),
                "score": 0.9,
            }]
        });
        shape_search_results(&mut env, None, None, brief());
        let hit = &env["results"][0];
        assert!(hit.get("relative_path").is_none());
        assert!(hit.get("project_name").is_none());
        assert_eq!(
            hit["chunk_content"].as_str().unwrap().chars().count(),
            DEFAULT_BRIEF_SNIPPET + 1 // + ellipsis
        );
        assert!(hit.get("path").is_some()); // kept
    }

    #[test]
    fn explicit_fields_projects_exactly() {
        let mut env = json!({
            "results": [{"path": "a", "score": 0.9, "chunk_content": "body"}]
        });
        shape_search_results(
            &mut env,
            None,
            Some(&["path".to_string(), "score".to_string()]),
            RenderCtx::default(),
        );
        let hit = env["results"][0].as_object().unwrap();
        assert_eq!(hit.len(), 2);
        assert!(hit.contains_key("path") && hit.contains_key("score"));
    }

    #[test]
    fn rich_client_small_content_is_unchanged() {
        // Short lines, small total → under every cap → byte-identical.
        let original = json!({
            "results": [{"path": "a", "relative_path": "a", "project_name": "p",
                         "chunk_content": "fn main() {}\nlet x = 1;"}]
        });
        let mut env = original.clone();
        shape_search_results(&mut env, None, None, RenderCtx::default());
        assert_eq!(env, original, "small rich-client content must be untouched");
    }

    #[test]
    fn rich_client_caps_long_lines_and_huge_content() {
        // A rich client is NOT exempt: a 10k-char single line is line-capped, and
        // content over the rich per-hit cap is truncated.
        let mut env = json!({
            "results": [{"path": "a", "chunk_content": "y".repeat(10_000)}]
        });
        shape_search_results(&mut env, None, None, RenderCtx::default());
        let got = env["results"][0]["chunk_content"].as_str().unwrap();
        // Line-capped to 500 (+ellipsis), which is already under the 4000 per-hit
        // cap, so the final length is the line cap.
        assert_eq!(got.chars().count(), MAX_LINE_CHARS + 1);
    }

    #[test]
    fn response_budget_drops_trailing_hits_with_envelope() {
        // Many large hits → total exceeds the rich response ceiling → trailing
        // hits dropped and a `truncated` envelope recorded.
        // 500 hits × ~440 serialized chars ≈ 220k > the 120k rich response cap.
        let big_line = "z".repeat(400); // under the per-line cap, so it survives
        let hits: Vec<Value> = (0..500)
            .map(|i| json!({"path": format!("f{i}.rs"), "chunk_content": big_line.clone()}))
            .collect();
        let mut env = json!({ "hits": hits });
        shape_search_results(&mut env, None, None, RenderCtx::default());
        let kept = env["hits"].as_array().unwrap().len();
        assert!(kept < 500, "budget must drop some hits (kept {kept})");
        assert!(kept >= 1, "at least the first hit is always kept");
        let trunc = &env["truncated"];
        assert_eq!(trunc["hits_omitted"].as_u64().unwrap() as usize, 500 - kept);
        assert!(trunc.get("hint").is_some());
    }

    fn hit(content: &str, summary: Option<&str>) -> SearchResult {
        SearchResult {
            path: "/ws/p/f.rs".into(),
            relative_path: "f.rs".into(),
            language: "rust".into(),
            chunk_content: content.into(),
            start_line: 1,
            end_line: 2,
            score: None,
            project_name: "p".into(),
            chunk_id: None,
            chunk_summary: summary.map(str::to_string),
        }
    }

    #[test]
    fn summary_body_swaps_only_when_requested_and_present() {
        // Default (None) → full body, no swap.
        let mut hits = vec![hit("fn f() {}", Some("defines f"))];
        apply_summary_body(&mut hits, None);
        assert_eq!(hits[0].chunk_content, "fn f() {}");

        // body="summary" with a present summary → swap in the summary.
        apply_summary_body(&mut hits, Some("summary"));
        assert_eq!(hits[0].chunk_content, "defines f");

        // body="summary" but no summary → transparent fallback to the body.
        let mut absent = vec![hit("fn g() {}", None)];
        apply_summary_body(&mut absent, Some("summary"));
        assert_eq!(absent[0].chunk_content, "fn g() {}");

        // body="summary" with a blank summary → also falls back to the body.
        let mut blank = vec![hit("fn h() {}", Some("   \n "))];
        apply_summary_body(&mut blank, Some("summary"));
        assert_eq!(blank[0].chunk_content, "fn h() {}");

        // Any other body value is a no-op (full body).
        let mut other = vec![hit("fn k() {}", Some("defines k"))];
        apply_summary_body(&mut other, Some("full"));
        assert_eq!(other[0].chunk_content, "fn k() {}");
    }

    #[test]
    fn summary_is_never_serialized_directly() {
        // `chunk_summary` is skip_serializing: it must not leak as its own field.
        let h = hit("fn f() {}", Some("defines f"));
        let v = serde_json::to_value(&h).expect("serialize");
        assert!(
            v.get("chunk_summary").is_none(),
            "chunk_summary must be skip_serializing (source-only), got {v:#}"
        );
        assert_eq!(v["chunk_content"], "fn f() {}");
    }
}
