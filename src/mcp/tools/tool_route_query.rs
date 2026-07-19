//! `route_query` — a deterministic query-intent router (P6f).
//!
//! Classifies a search query by CHEAP surface features — not an ML model: there
//! is no labeled training data for pgmcp queries, and a transparent, testable
//! rule set is the honest "classifier" here (Occam) — and recommends the cheapest
//! sufficient pgmcp tool(s), so an agent picks the right index in ONE shot instead
//! of probing `grep` → `semantic_search` → `fuzzy_symbol_search` in turn. Advisory
//! only: it returns a recommendation and rationale, and never dispatches.

use std::sync::atomic::Ordering;

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde_json::json;

use crate::context::SystemContext;
use crate::mcp::server::RouteQueryParams;
use crate::mcp::tools::sota_helpers::json_result;

pub async fn tool_route_query(
    ctx: &SystemContext,
    params: RouteQueryParams,
) -> Result<CallToolResult, McpError> {
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let route = classify(params.query.trim());
    json_result(&json!({
        "query": params.query,
        "intent": route.intent,
        "recommended_tools": route.tools,
        "rationale": route.rationale,
    }))
}

struct Route {
    intent: &'static str,
    tools: Vec<&'static str>,
    rationale: &'static str,
}

/// Ordered rules — most specific first. The first match wins, so a
/// relationship question about an identifier routes to the graph tools, not to
/// symbol lookup.
fn classify(q: &str) -> Route {
    if q.is_empty() {
        return Route {
            intent: "empty",
            tools: vec!["semantic_search"],
            rationale: "Empty query; nothing to route.",
        };
    }
    let lower = q.to_lowercase();
    let words: Vec<&str> = q.split_whitespace().collect();

    // 1. Graph / relationship intent — a question about code structure.
    const GRAPH_CUES: &[&str] = &[
        "who calls",
        "callers of",
        "called by",
        "depends on",
        "what depends",
        "impact of",
        "affected by",
        "call graph",
        "dead code",
        "reachable",
        "coupling",
        "circular depend",
        "who uses",
        "usages of",
        "blast radius",
    ];
    if GRAPH_CUES.iter().any(|c| lower.contains(c)) {
        return Route {
            intent: "graph",
            tools: vec![
                "change_impact_analysis",
                "centrality_analysis",
                "dependency_graph",
                "grep",
            ],
            rationale: "Relationship/impact question — the graph tools answer 'what depends on / \
                        calls this' without reading files; check orient's `call_graph_precision` \
                        first to gauge how far to trust the edges.",
        };
    }

    // 2. Regex — a metacharacter that signals a *pattern* rather than prose.
    // `.` and `?` also occur in ordinary questions ("why is it slow?") and in
    // file names, so they count as a regex signal only in a single-token query;
    // the structural metacharacters (\ ^ $ * + ( ) [ ] { } |) signal a pattern
    // even inside a multi-word phrase.
    let has_strong_regex = q.chars().any(|c| "\\^$*+()[]{}|".contains(c));
    let has_weak_regex = q.contains('.') || q.contains('?');
    if (has_strong_regex || (has_weak_regex && words.len() == 1)) && !looks_like_path(q) {
        return Route {
            intent: "regex",
            tools: vec!["grep"],
            rationale: "Query carries regex metacharacters — `grep` runs it as a regex across \
                        the corpus.",
        };
    }

    // 3. Path-like — a slash or a known source-file extension.
    if looks_like_path(q) {
        return Route {
            intent: "path",
            tools: vec!["fuzzy_path_search", "grep"],
            rationale: "Looks like a file path — `fuzzy_path_search` resolves it typo-tolerantly \
                        (pass `prefix: true` for O(|q|) autocomplete).",
        };
    }

    // 4. A single identifier-like token — exact / typo-tolerant symbol lookup.
    if words.len() == 1 && looks_like_identifier(q) {
        return Route {
            intent: "symbol",
            tools: vec!["fuzzy_symbol_search", "grep"],
            rationale: "A single identifier — `fuzzy_symbol_search` finds it even if misspelled \
                        (`prefix: true` to autocomplete); `grep` for exact locations.",
        };
    }

    // 5. Natural-language / conceptual — a question or a multi-word phrase.
    const QUESTION_CUES: &[&str] = &[
        "how ", "why ", "what ", "where ", "when ", "which ", "explain",
    ];
    if words.len() >= 4 || QUESTION_CUES.iter().any(|c| lower.starts_with(c)) || lower.contains('?')
    {
        return Route {
            intent: "conceptual",
            tools: vec!["semantic_search", "hybrid_search"],
            rationale: "Conceptual/natural-language query — `semantic_search` (now \
                        ColBERT-reranked) matches meaning, not exact tokens.",
        };
    }

    // 6. Short keyword phrase — lexical.
    Route {
        intent: "keyword",
        tools: vec!["hybrid_search", "text_search", "grep"],
        rationale: "Short keyword phrase — `hybrid_search` fuses lexical + semantic ranking; \
                    `text_search` / `grep` for pure keyword matching.",
    }
}

fn looks_like_path(q: &str) -> bool {
    q.contains('/')
        || [
            ".rs", ".py", ".js", ".ts", ".tsx", ".go", ".java", ".scala", ".c", ".cpp", ".h",
            ".md", ".toml", ".json", ".yaml", ".rho", ".metta", ".lean", ".v",
        ]
        .iter()
        .any(|ext| q.ends_with(ext))
}

fn looks_like_identifier(q: &str) -> bool {
    // No whitespace, only identifier characters, and it reads like code rather
    // than a plain English word: has an underscore, a `::` path separator, or an
    // internal capital (CamelCase).
    !q.is_empty()
        && q.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == ':')
        && (q.contains('_') || q.contains("::") || q.chars().skip(1).any(|c| c.is_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_each_intent_class() {
        assert_eq!(classify("who calls parse_config").intent, "graph");
        assert_eq!(classify("what depends on ChunkStore").intent, "graph");
        assert_eq!(classify(r"fn\s+\w+").intent, "regex");
        assert_eq!(classify("src/embed/model.rs").intent, "path");
        assert_eq!(classify("mod.rs").intent, "path");
        assert_eq!(classify("ChunkerInput").intent, "symbol");
        assert_eq!(classify("parse_config").intent, "symbol");
        assert_eq!(classify("std::vec::Vec").intent, "symbol");
        assert_eq!(
            classify("how does the embedding cache work").intent,
            "conceptual"
        );
        assert_eq!(classify("why is startup slow?").intent, "conceptual");
        assert_eq!(classify("error handling").intent, "keyword");
        assert_eq!(classify("").intent, "empty");
    }

    #[test]
    fn plain_english_word_is_not_a_symbol() {
        // A lone lowercase word with no underscore/caps is a keyword, not a symbol.
        assert_eq!(classify("authentication").intent, "keyword");
    }
}
