use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub file: String,
    pub start_line: u32,
    pub start_column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

impl SourceSpan {
    pub fn contains(&self, line: u32, column: u32) -> bool {
        (line, column) >= (self.start_line, self.start_column)
            && (line, column) <= (self.end_line, self.end_column)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticSymbol {
    pub symbol_id: String,
    pub parser_symbol_id: Option<i64>,
    pub file_id: Option<i64>,
    pub language: String,
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub relative_path: Option<String>,
    pub definition_span: Option<SourceSpan>,
    pub cfg_context: Value,
    pub generated_origin: Option<Value>,
    pub signature: Option<String>,
    pub evidence: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticEdge {
    pub fingerprint: String,
    pub source_symbol_id: String,
    pub target_symbol_id: Option<String>,
    pub target_display: Option<String>,
    pub edge_kind: String,
    pub call_site_span: Option<SourceSpan>,
    pub dispatch_kind: Option<String>,
    pub resolution_status: String,
    pub confidence: f64,
    pub cfg_context: Value,
    pub generated_origin: Option<Value>,
    pub evidence: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisFinding {
    pub id: uuid::Uuid,
    pub fingerprint: String,
    pub analysis_kind: String,
    pub symbol_id: Option<String>,
    pub severity: String,
    pub confidence: f64,
    pub title: String,
    pub rationale: String,
    pub witness_path: Vec<Value>,
    pub repair_location: Option<SourceSpan>,
    pub details: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Coverage {
    pub indexed_files: usize,
    pub parsed_files: usize,
    /// Files whose token stream was valid but whose proc-macro input is not
    /// accepted by `syn` as ordinary Rust syntax.
    #[serde(default)]
    pub fallback_parsed_files: usize,
    /// Relative paths represented only partially in this snapshot.
    #[serde(default)]
    pub partial_files: Vec<String>,
    pub failed_files: usize,
    pub skipped_unavailable_source: usize,
    pub symbols: usize,
    pub resolved_edges: usize,
    pub unresolved_edges: usize,
    pub compiler_sidecar: String,
    pub limitations: Vec<String>,
}

impl Default for Coverage {
    fn default() -> Self {
        Self {
            indexed_files: 0,
            parsed_files: 0,
            fallback_parsed_files: 0,
            partial_files: Vec::new(),
            failed_files: 0,
            skipped_unavailable_source: 0,
            symbols: 0,
            resolved_edges: 0,
            unresolved_edges: 0,
            compiler_sidecar: "not_requested".to_string(),
            limitations: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotBundle {
    pub language: String,
    pub profile_name: String,
    pub source_fingerprint: String,
    pub analyzer_signature: String,
    pub execution_mode: String,
    pub capabilities: Vec<String>,
    pub coverage: Coverage,
    pub symbols: Vec<SemanticSymbol>,
    pub edges: Vec<SemanticEdge>,
    pub findings: Vec<AnalysisFinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisRequest {
    pub project: String,
    pub profiles: Vec<String>,
    pub analyses: Vec<String>,
    pub execution_mode: String,
}

pub fn stable_id(namespace: &str, value: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{namespace}\0{value}").as_bytes());
    format!("{namespace}:{digest:x}")
}

pub fn fingerprint(parts: &[&str]) -> String {
    stable_id("fact", &parts.join("\0"))
}
