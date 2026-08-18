//! Language mapping and polyglot libcpg construction.
//!
//! SCC and complexity algorithms are language-independent; this module maps
//! pgmcp's persisted language vocabulary onto every libcpg Mode-A frontend
//! enabled by the `lang-all` feature.

use libcpg::{CodePropertyGraph, CpgBuilder, CpgBuilderConfig, Language, TreeSitterCpgBuilder};
use rmcp::ErrorData as McpError;

pub fn map_language(pgmcp_language: &str) -> Option<Language> {
    match pgmcp_language.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some(Language::Rust),
        "python" | "py" => Some(Language::Python),
        "javascript" | "js" | "jsx" => Some(Language::JavaScript),
        "typescript" | "ts" | "tsx" => Some(Language::TypeScript),
        "go" | "golang" => Some(Language::Go),
        "java" => Some(Language::Java),
        "c" => Some(Language::C),
        "cpp" | "c++" | "cxx" => Some(Language::Cpp),
        "ruby" | "rb" => Some(Language::Ruby),
        "bash" | "shell" | "sh" => Some(Language::Bash),
        "json" => Some(Language::Json),
        "yaml" | "yml" => Some(Language::Yaml),
        "toml" => Some(Language::Toml),
        "html" => Some(Language::Html),
        "css" => Some(Language::Css),
        "markdown" | "md" => Some(Language::Markdown),
        _ => None,
    }
}

pub fn build(source: &str, language: Language) -> Result<CodePropertyGraph, McpError> {
    TreeSitterCpgBuilder::with_config(CpgBuilderConfig {
        // Call resolution must precede DFG extraction: libcpg's parameter and
        // return edges, LCOM4 method-call evidence, and summary-based taint
        // analysis all consume the uniquely supported targets materialized by
        // this phase.
        resolve_imports: true,
        ..CpgBuilderConfig::default()
    })
    .build(source, language)
    .map_err(|e| {
        McpError::internal_error(
            format!("{} CPG construction failed: {e}", language.name()),
            None,
        )
    })
}

/// Compatibility wrapper retained for callers/tests that explicitly build Rust.
#[allow(dead_code)]
pub fn build_rust(source: &str) -> Result<CodePropertyGraph, McpError> {
    build(source, Language::Rust)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_polyglot_language_aliases() {
        assert_eq!(map_language("Rust"), Some(Language::Rust));
        assert_eq!(map_language("python"), Some(Language::Python));
        assert_eq!(map_language("tsx"), Some(Language::TypeScript));
        assert_eq!(map_language("c++"), Some(Language::Cpp));
        assert_eq!(map_language("yaml"), Some(Language::Yaml));
        assert_eq!(map_language("rholang"), None);
    }

    #[test]
    fn builds_rust_python_and_typescript_cpgs() {
        let cases = [
            (Language::Rust, "fn f() { f(); }"),
            (Language::Python, "def f():\n    return f()\n"),
            (Language::TypeScript, "function f(): number { return f(); }"),
        ];
        for (language, source) in cases {
            let graph = build(source, language).expect("polyglot CPG build");
            assert!(graph.node_count() > 1, "empty {} graph", language.name());
            assert!(
                graph.functions().count() >= 1,
                "no {} function",
                language.name()
            );
        }
    }

    #[test]
    fn resolves_supported_calls_before_dataflow_extraction() {
        let graph = build(
            "fn helper(value: i32) -> i32 { value }\nfn caller() { let _ = helper(7); }",
            Language::Rust,
        )
        .expect("resolved Rust CPG");

        assert!(graph.calls().any(|call| matches!(
            call.kind,
            libcpg::CpgNodeKind::Call {
                target: Some(_),
                ..
            }
        )));
        assert!(graph.edges().any(|edge| matches!(
            edge.kind,
            libcpg::CpgEdgeKind::DataFlow(
                libcpg::DfgEdgeKind::Parameter | libcpg::DfgEdgeKind::ReturnValue
            )
        )));
    }
}
