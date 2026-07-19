//! Per-session response de-duplication for repeat idempotent tool calls (P5
//! O3/O4).
//!
//! Telemetry showed agents re-issuing identical calls within a session:
//! `documentation_guidelines` / `engineering_principles` re-emit byte-identical
//! *static* content on every call, and `orient` / `project_tree` are frequently
//! re-derived unchanged. Each repeat re-ships the full payload for no new
//! information.
//!
//! This cache lets a tool body short-circuit a repeat with a compact
//! "unchanged" pointer instead of the full body. Two safety properties keep it
//! from ever hiding real data from the agent:
//!
//! 1. **Freshness token.** The caller passes a `version` string that MUST change
//!    whenever the underlying data changes (a constant for truly-static content;
//!    e.g. a project's `last_scanned_at` for a project-scoped view). A different
//!    version is a different cache key, so changed data always returns in full.
//! 2. **Bounded TTL.** The caller passes `ttl` — the window in which a repeat is
//!    considered redundant. For re-derivable views (orient/project_tree) a SHORT
//!    ttl means a genuine re-call after a context compaction (which happens
//!    later) still gets the full payload, so the agent can never be stranded
//!    without data it can no longer see. Static content can use a long ttl since
//!    it is also available via the MCP `instructions` banner + resources.
//!
//! No session (the CLI / stdio path) ⇒ never dedup (a safe degradation).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use dashmap::DashMap;

/// Process-global session-dedup cache. Keyed internally by session id, so a
/// single instance is correct across all connections and avoids threading a
/// field through `SystemContext`'s several constructors. Bounded + TTL-evicted.
pub fn global() -> &'static SessionDedup {
    static GLOBAL: OnceLock<SessionDedup> = OnceLock::new();
    GLOBAL.get_or_init(SessionDedup::new)
}

/// Upper bound on tracked `(session, call)` entries before an opportunistic
/// TTL-sweep + oldest-first eviction runs. Each entry is tiny (an `Instant`).
const MAX_ENTRIES: usize = 16_384;

/// Per-session idempotent-call cache. Keyed by `(session_id, call_hash)` where
/// `call_hash` folds the tool name, params, and freshness `version`.
#[derive(Default)]
pub struct SessionDedup {
    seen: DashMap<(String, u64), Instant>,
}

impl SessionDedup {
    pub fn new() -> Self {
        Self {
            seen: DashMap::new(),
        }
    }

    fn call_hash(tool: &str, params: &str, version: &str) -> u64 {
        let mut h = DefaultHasher::new();
        tool.hash(&mut h);
        0u8.hash(&mut h);
        params.hash(&mut h);
        0u8.hash(&mut h);
        version.hash(&mut h);
        h.finish()
    }

    /// If this `(session, tool, params, version)` was returned in full within
    /// `ttl`, return `Some(compact_pointer)`; otherwise record it (bumping its
    /// freshness) and return `None` — signaling the caller to send the full
    /// response. `force` bypasses the cache (records and returns `None`), for a
    /// caller-exposed re-fetch flag.
    pub fn check_or_record(
        &self,
        session: Option<&str>,
        tool: &str,
        params: &str,
        version: &str,
        ttl: Duration,
        force: bool,
    ) -> Option<serde_json::Value> {
        let session = session?; // CLI / no session → never dedup.
        if self.seen.len() > MAX_ENTRIES {
            self.evict();
        }
        let key = (session.to_string(), Self::call_hash(tool, params, version));
        let now = Instant::now();
        if force {
            self.seen.insert(key, now);
            return None;
        }
        match self.seen.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut e) => {
                let first = *e.get();
                if now.duration_since(first) <= ttl {
                    return Some(serde_json::json!({
                        "unchanged": true,
                        "tool": tool,
                        "note": format!(
                            "Identical `{tool}` result was already returned in this session \
                             {}s ago and the underlying data is unchanged; the full body is \
                             omitted to save tokens. Re-run with `force: true` (or after the \
                             data changes) to fetch it again.",
                            now.duration_since(first).as_secs()
                        ),
                    }));
                }
                // Past the TTL — refresh and fall through to a full response.
                e.insert(now);
                None
            }
            dashmap::mapref::entry::Entry::Vacant(v) => {
                v.insert(now);
                None
            }
        }
    }

    /// Drop entries older than an hour, then, if still over capacity, the oldest
    /// until back under `MAX_ENTRIES`. Called opportunistically from
    /// `check_or_record`, so no dedicated sweeper task is needed.
    fn evict(&self) {
        let now = Instant::now();
        self.seen
            .retain(|_, t| now.duration_since(*t) < Duration::from_secs(3600));
        if self.seen.len() <= MAX_ENTRIES {
            return;
        }
        let mut ages: Vec<((String, u64), Instant)> = self
            .seen
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect();
        ages.sort_by_key(|(_, t)| *t); // oldest first
        let evict = self.seen.len().saturating_sub(MAX_ENTRIES);
        for (key, _) in ages.into_iter().take(evict) {
            self.seen.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_call_full_repeat_compact_within_ttl() {
        let d = SessionDedup::new();
        let ttl = Duration::from_secs(60);
        // First call for a session → None (send full).
        assert!(
            d.check_or_record(Some("s1"), "docs", "", "static", ttl, false)
                .is_none()
        );
        // Immediate repeat → compact pointer.
        let compact = d.check_or_record(Some("s1"), "docs", "", "static", ttl, false);
        assert!(compact.is_some());
        assert_eq!(compact.unwrap()["unchanged"], serde_json::json!(true));
    }

    #[test]
    fn no_session_never_dedups() {
        let d = SessionDedup::new();
        let ttl = Duration::from_secs(60);
        assert!(
            d.check_or_record(None, "docs", "", "static", ttl, false)
                .is_none()
        );
        assert!(
            d.check_or_record(None, "docs", "", "static", ttl, false)
                .is_none()
        );
    }

    #[test]
    fn different_version_is_a_fresh_full_response() {
        let d = SessionDedup::new();
        let ttl = Duration::from_secs(60);
        assert!(
            d.check_or_record(Some("s"), "tree", "p", "v1", ttl, false)
                .is_none()
        );
        // Same tool+params but a changed freshness token → NOT deduped.
        assert!(
            d.check_or_record(Some("s"), "tree", "p", "v2", ttl, false)
                .is_none()
        );
    }

    #[test]
    fn force_bypasses_cache() {
        let d = SessionDedup::new();
        let ttl = Duration::from_secs(60);
        assert!(
            d.check_or_record(Some("s"), "docs", "", "static", ttl, false)
                .is_none()
        );
        assert!(
            d.check_or_record(Some("s"), "docs", "", "static", ttl, true)
                .is_none(),
            "force must bypass the cache and return None"
        );
    }

    #[test]
    fn different_sessions_are_isolated() {
        let d = SessionDedup::new();
        let ttl = Duration::from_secs(60);
        assert!(
            d.check_or_record(Some("a"), "docs", "", "static", ttl, false)
                .is_none()
        );
        // A different session's first call is still full.
        assert!(
            d.check_or_record(Some("b"), "docs", "", "static", ttl, false)
                .is_none()
        );
    }
}
