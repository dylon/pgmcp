//! Declarative taint specification (graph-roadmap Phase 2.1): classifies callee
//! names into taint **sources** (attacker-controllable input), **sinks**
//! (dangerous consumption), and **sanitizers** (taint-clearing). Used by
//! per-language `extract_dataflow` implementations to tag flow nodes; the
//! reachability rigor comes from the engine (`taint_dataflow`), which only
//! reports when a source actually *flows into* a sink. Patterns are substring
//! matches on the callee path, chosen to work across Rust/Python/JS/Go/Java.

use std::collections::HashSet;

use crate::code_analysis::taint_interproc::{SinkKind, SourceKind, TaintToken};

/// Classify a callee path as a taint source, returning the source category.
pub fn source_kind(callee: &str) -> Option<&'static str> {
    let c = callee;
    if c.contains("env::var")
        || c.contains("getenv")
        || c.contains("os.environ")
        || c.contains("process.env")
    {
        return Some("env");
    }
    if c.contains("env::args")
        || c.contains("sys.argv")
        || c.contains("process.argv")
        || c.contains("os.Args")
    {
        return Some("argv");
    }
    if c.contains("io::stdin")
        || c.contains("sys.stdin")
        || c.contains("read_line")
        || c.contains("readLine")
    {
        return Some("stdin");
    }
    // Web-framework request inputs (body/query/params/headers/form).
    if c.contains("req.body")
        || c.contains("req.query")
        || c.contains("req.params")
        || c.contains("request.body")
        || c.contains("request.form")
        || c.contains("request.args")
        || c.contains("query_string")
        || c.contains("form_data")
        || c.contains("FormData")
    {
        return Some("request");
    }
    None
}

/// Classify a callee path as a dangerous sink, returning the sink category.
pub fn sink_kind(callee: &str) -> Option<&'static str> {
    let c = callee;
    if c.contains("Command::new")
        || c.contains("process::Command")
        || c.contains("os.system")
        || c.contains("subprocess.")
        || c.contains("Popen")
        || c.contains("Runtime.exec")
        || c.contains("child_process")
        || c == "system"
        || c == "execvp"
        || c == "execve"
        || c.ends_with("::exec")
    {
        return Some("command");
    }
    if c.contains("sqlx::query")
        || c.contains("cursor.execute")
        || c.contains("executeQuery")
        || c.contains("rawQuery")
        || c.ends_with(".execute")
        || c.ends_with(".query")
        || c.contains("db.query")
    {
        return Some("sql");
    }
    if c == "eval"
        || c.ends_with("::eval")
        || c.ends_with(".eval")
        || c.contains("Function(")
        || c.contains("vm.run")
    {
        return Some("eval");
    }
    if c.contains("pickle.load")
        || c.contains("yaml.load")
        || c.contains("ObjectInputStream")
        || c.contains("Marshal.load")
        || c.contains("unserialize")
    {
        return Some("deserialize");
    }
    if c.contains("File::open")
        || c.contains("fs::read")
        || c.contains("fs::write")
        || c.contains("fopen")
        || c.contains("readFile")
        || c.contains("sendfile")
    {
        return Some("path");
    }
    None
}

/// `true` when the callee clears taint (escaping, validation, parameterization,
/// numeric parsing, canonicalization). Taint never propagates out of a value
/// passed through one of these.
pub fn is_sanitizer(callee: &str) -> bool {
    let c = callee;
    c.contains("escape")
        || c.contains("sanitize")
        || c.contains("quote")
        || c.contains("htmlspecialchars")
        || c.contains("parameterize")
        || c.contains("canonicalize")
        || c.contains("validate")
        || c.contains("parse::<")
        || c.contains("parseInt")
        || c.contains("parseFloat")
        || c.contains("to_int")
        || c.contains(".bind(")
}

// ============================================================================
// P7c — the external / opaque-callee taint model (design §6, ADR-040)
// ============================================================================

/// How taint crosses an opaque (external / unresolved) callee boundary.
///
/// Closed enum (ADR-003 idiom). Default [`ExternalTaintModel::Passthrough`]: for
/// a security tool this is the sound direction — args flow to the result so a
/// real flow through a thin wrapper is never silently dropped, and no sink is
/// *invented* so no false positive is added. Curated `Sink(_)` upgrades are pure
/// precision gains.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ExternalTaintModel {
    /// Args flow to the result; no source, no sink.
    #[default]
    Passthrough,
    /// The result is a fresh untainted value (optimistic; drops taint).
    Havoc,
    /// The callee is itself a source of kind `s` (a wrapper over env/argv/…).
    Source(SourceKind),
    /// The callee is a sink of kind `k` (e.g. `tokio::process::Command::new`).
    Sink(SinkKind),
    /// The callee clears taint (a vetted escaping crate fn).
    Sanitizer,
}

impl ExternalTaintModel {
    /// Token set the call **result** carries, given the union of its arguments'
    /// tokens. `Sink`'s finding/summary side effects are recorded by the caller
    /// (`summarize`'s `CALL_OUT`); a sink's *result* is untainted.
    pub fn apply(self, arg_tokens: &HashSet<TaintToken>) -> HashSet<TaintToken> {
        match self {
            Self::Passthrough => arg_tokens.clone(),
            Self::Havoc | Self::Sanitizer | Self::Sink(_) => HashSet::new(),
            Self::Source(s) => {
                let mut out = HashSet::with_capacity(1);
                out.insert(TaintToken::Ambient(s));
                out
            }
        }
    }
}

/// Built-in model for an external/unresolved callee, by name. Sinks the intra
/// classifier already knows ([`sink_kind`]) are matched *before* this is
/// consulted, so this table covers the residue (async wrappers, ORM builders).
/// Default `Passthrough`. Substring match, same style as [`source_kind`] /
/// [`sink_kind`] / [`is_sanitizer`].
pub fn external_model(callee: &str) -> ExternalTaintModel {
    let c = callee;
    if c.contains("tokio::process::Command") || c.contains("duct::cmd") {
        return ExternalTaintModel::Sink(SinkKind::Command);
    }
    if c.contains("diesel::sql_query") || (c.contains("rusqlite") && c.contains("execute")) {
        return ExternalTaintModel::Sink(SinkKind::Sql);
    }
    if c.contains("std::fs::") || c.contains("tokio::fs::") {
        return ExternalTaintModel::Sink(SinkKind::Path);
    }
    ExternalTaintModel::Passthrough
}

/// Tunable interprocedural-taint bounds + per-project external-model overrides,
/// threaded through `analyze_project` so it stays pure. `Default` mirrors the
/// bounded posture of design §5.6.
#[derive(Clone, Debug)]
pub struct TaintSpec {
    /// Min call-edge resolution confidence admitted onto the project spine —
    /// `0.7` drops `bare_name_ambiguous` (0.3) by default.
    pub min_conf: f32,
    /// Project-specific `(substring pattern → model)` rules, consulted *before*
    /// the built-in [`external_model`] table.
    pub external_overrides: Vec<(String, ExternalTaintModel)>,
    /// `param_to_return` is a `u64` mask; params beyond this are treated as
    /// opaque-passthrough (never observed in practice).
    pub max_summary_params: u16,
    /// Belt-and-suspenders cap on the per-SCC Kleene fixpoint (height-6 lattice).
    pub max_scc_iters: u32,
    /// Skip pathological projects — `warn!` and return partial (ADR-021 benign).
    pub max_project_functions: usize,
}

impl Default for TaintSpec {
    fn default() -> Self {
        Self {
            min_conf: 0.7,
            external_overrides: Vec::new(),
            max_summary_params: 64,
            max_scc_iters: 16,
            max_project_functions: 20_000,
        }
    }
}

impl TaintSpec {
    /// The external model for `callee`: a matching per-project override wins,
    /// else the built-in [`external_model`] floor.
    pub fn external_model(&self, callee: &str) -> ExternalTaintModel {
        for (pat, model) in &self.external_overrides {
            if callee.contains(pat.as_str()) {
                return *model;
            }
        }
        external_model(callee)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_analysis::taint_interproc::{SinkKind, SourceKind};

    #[test]
    fn sources_classified() {
        assert_eq!(source_kind("std::env::var"), Some("env"));
        assert_eq!(source_kind("os.environ.get"), Some("env"));
        assert_eq!(source_kind("std::env::args"), Some("argv"));
        assert_eq!(source_kind("sys.argv"), Some("argv"));
        assert_eq!(source_kind("req.query"), Some("request"));
        assert_eq!(source_kind("compute_sum"), None);
    }

    #[test]
    fn sinks_classified() {
        assert_eq!(sink_kind("std::process::Command::new"), Some("command"));
        assert_eq!(sink_kind("os.system"), Some("command"));
        assert_eq!(sink_kind("subprocess.run"), Some("command"));
        assert_eq!(sink_kind("sqlx::query"), Some("sql"));
        assert_eq!(sink_kind("cursor.execute"), Some("sql"));
        assert_eq!(sink_kind("eval"), Some("eval"));
        assert_eq!(sink_kind("pickle.loads"), Some("deserialize"));
        assert_eq!(sink_kind("std::fs::read_to_string"), Some("path"));
        assert_eq!(sink_kind("println"), None);
    }

    #[test]
    fn sanitizers_classified() {
        assert!(is_sanitizer("shell_escape"));
        assert!(is_sanitizer("html.escape"));
        assert!(is_sanitizer("input.parse::<i64>"));
        assert!(is_sanitizer("validate_path"));
        assert!(!is_sanitizer("format"));
    }

    // ---- ADR-003 golden tests: SourceKind/SinkKind ⇄ classifier categories ----

    #[test]
    fn source_kind_enum_matches_classifier_categories() {
        // Every &str category the classifier can emit round-trips through the enum.
        for cat in ["env", "argv", "stdin", "request"] {
            let sk = SourceKind::from_category(cat).expect("category maps to SourceKind");
            assert_eq!(sk.as_str(), cat, "round-trip {cat}");
        }
        // The enum's closed set is exactly those four categories.
        let all: HashSet<&str> = SourceKind::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            all,
            ["env", "argv", "stdin", "request"].into_iter().collect()
        );
        // Representative classifier outputs are all covered by the enum.
        for callee in ["std::env::var", "std::env::args", "io::stdin", "req.query"] {
            let cat = source_kind(callee).expect("classified");
            assert!(
                SourceKind::from_category(cat).is_some(),
                "{callee} → {cat} covered"
            );
        }
        assert!(SourceKind::from_category("nope").is_none());
    }

    #[test]
    fn sink_kind_enum_matches_classifier_categories() {
        for cat in ["command", "sql", "eval", "deserialize", "path"] {
            let sk = SinkKind::from_category(cat).expect("category maps to SinkKind");
            assert_eq!(sk.as_str(), cat, "round-trip {cat}");
        }
        let all: HashSet<&str> = SinkKind::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            all,
            ["command", "sql", "eval", "deserialize", "path"]
                .into_iter()
                .collect()
        );
        for callee in [
            "Command::new",
            "sqlx::query",
            "eval",
            "pickle.load",
            "File::open",
        ] {
            let cat = sink_kind(callee).expect("classified");
            assert!(
                SinkKind::from_category(cat).is_some(),
                "{callee} → {cat} covered"
            );
        }
    }

    #[test]
    fn external_model_defaults_passthrough_and_overrides_win() {
        assert_eq!(
            external_model("some::random::fn"),
            ExternalTaintModel::Passthrough
        );
        assert!(matches!(
            external_model("tokio::process::Command::new"),
            ExternalTaintModel::Sink(SinkKind::Command)
        ));
        assert!(matches!(
            external_model("std::fs::read_to_string"),
            ExternalTaintModel::Sink(SinkKind::Path)
        ));
        let spec = TaintSpec {
            external_overrides: vec![(
                "third_party::sh".into(),
                ExternalTaintModel::Sink(SinkKind::Command),
            )],
            ..Default::default()
        };
        assert!(matches!(
            spec.external_model("third_party::sh"),
            ExternalTaintModel::Sink(SinkKind::Command)
        ));
        assert_eq!(
            spec.external_model("unlisted"),
            ExternalTaintModel::Passthrough
        );
    }

    #[test]
    fn external_model_apply_token_semantics() {
        use crate::code_analysis::taint_interproc::TaintToken;
        let mut toks = HashSet::new();
        toks.insert(TaintToken::Ambient(SourceKind::Env));
        assert_eq!(ExternalTaintModel::Passthrough.apply(&toks), toks);
        assert!(ExternalTaintModel::Havoc.apply(&toks).is_empty());
        assert!(ExternalTaintModel::Sanitizer.apply(&toks).is_empty());
        assert!(
            ExternalTaintModel::Sink(SinkKind::Command)
                .apply(&toks)
                .is_empty()
        );
        let src = ExternalTaintModel::Source(SourceKind::Argv).apply(&HashSet::new());
        assert!(src.contains(&TaintToken::Ambient(SourceKind::Argv)));
    }
}
