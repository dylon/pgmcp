//! Deterministic live-CPG project analyses used by MCP tool adapters.
//!
//! This module is the single project-loading boundary for analyses that need
//! libcpg's deep intermediate representation. It never parses source itself:
//! [`LiveProject::load`] obtains content-hash- and builder-signature-validated
//! graphs from [`CpgService`], admits the whole requested project or returns an
//! explicit resource error, and preserves file order for stable public output.
//!
//! Per-file metrics operate directly on those graphs. Analyses whose semantics
//! cross files consume [`LiveProgram`], which composes the same graphs with
//! libcpg's collision-free program merge, import overlay, and evidence-bounded
//! call resolver. All traversals in this adapter are iterative.

use std::collections::BTreeMap;

use libcpg::pattern::{CloneOptions, CloneType, detect_clones};
use libcpg::{
    CallGraphResolution, CodePropertyGraph, CpgNodeKind, IfdsCapEvent, IfdsCaps, IfdsIssue,
    ImportGraph, LcomSuite, NodeId, ProgramCpg, ResolveConfig, TaintAnalysis, TaintCatalog,
    TaintFlow, analyze_taint_report, build_import_graph, merge_programs, method_field_graph,
    resolve_calls,
};
use rmcp::ErrorData as McpError;
use serde::Serialize;
use sqlx::PgPool;

use super::{Cpg, CpgService, anchor::LineIndex};

/// Maximum supported CPG-backed files in one live project request.
pub const MAX_LIVE_CPG_FILES: usize = 10_000;
/// Maximum aggregate CPG nodes admitted by one live project request.
pub const MAX_LIVE_CPG_NODES: usize = 2_000_000;
/// Maximum aggregate CPG edges admitted before program overlays are built.
pub const MAX_LIVE_CPG_EDGES: usize = 8_000_000;

/// A complete, deterministically ordered set of live CPGs for one project.
pub struct LiveProject {
    /// CPG-capable files ordered by project-relative path then database id.
    pub files: Vec<Cpg>,
    /// Unsupported indexed files counted by normalized language name.
    pub unsupported_by_language: BTreeMap<String, usize>,
    /// Total nodes across `files`.
    pub total_nodes: usize,
    /// Total edges across `files`, before program overlays.
    pub total_edges: usize,
}

impl LiveProject {
    /// Loads every indexed file in `project_id` through [`CpgService`].
    ///
    /// The loader fails before returning a partial supported-file set when its
    /// explicit file, node, or edge admission bound is exceeded. Languages
    /// without a libcpg frontend are not failures; they are counted in
    /// [`unsupported_by_language`](Self::unsupported_by_language).
    pub async fn load(pool: &PgPool, project_id: i32) -> Result<Self, McpError> {
        let row_limit = i64::try_from(MAX_LIVE_CPG_FILES.saturating_add(1))
            .expect("live CPG file cap fits i64");
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, language
             FROM indexed_files
             WHERE project_id = $1
             ORDER BY relative_path, id
             LIMIT $2",
        )
        .bind(project_id)
        .bind(row_limit)
        .fetch_all(pool)
        .await
        .map_err(|error| {
            McpError::internal_error(format!("live CPG file inventory failed: {error}"), None)
        })?;

        if rows.len() > MAX_LIVE_CPG_FILES {
            return Err(resource_error("files", rows.len(), MAX_LIVE_CPG_FILES));
        }

        let mut files = Vec::with_capacity(rows.len());
        let mut unsupported_by_language = BTreeMap::new();
        let mut total_nodes = 0usize;
        let mut total_edges = 0usize;
        for (file_id, language) in rows {
            let Some(cpg) = CpgService::get(pool, file_id).await? else {
                *unsupported_by_language
                    .entry(language.trim().to_ascii_lowercase())
                    .or_default() += 1;
                continue;
            };
            total_nodes = total_nodes.saturating_add(cpg.graph.node_count());
            total_edges = total_edges.saturating_add(cpg.graph.edge_count());
            if total_nodes > MAX_LIVE_CPG_NODES {
                return Err(resource_error("nodes", total_nodes, MAX_LIVE_CPG_NODES));
            }
            if total_edges > MAX_LIVE_CPG_EDGES {
                return Err(resource_error("edges", total_edges, MAX_LIVE_CPG_EDGES));
            }
            files.push(cpg);
        }

        Ok(Self {
            files,
            unsupported_by_language,
            total_nodes,
            total_edges,
        })
    }

    /// Computes exact LCOM evidence for every nominal type in every live file.
    pub fn lcom4(&self) -> Lcom4Analysis {
        let mut containers = self.files.iter().flat_map(lcom4_file).collect::<Vec<_>>();
        containers.sort_by(|left, right| {
            right
                .lcom
                .lcom4
                .cmp(&left.lcom.lcom4)
                .then_with(|| right.methods.cmp(&left.methods))
                .then_with(|| left.file.cmp(&right.file))
                .then_with(|| left.line.cmp(&right.line))
                .then_with(|| left.container.cmp(&right.container))
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        Lcom4Analysis {
            analyzed_files: self.files.len(),
            unsupported_by_language: self.unsupported_by_language.clone(),
            containers,
        }
    }

    /// Runs bounded libcpg taint analysis independently for every live file.
    ///
    /// This scope deliberately excludes cross-file summaries. Every per-file
    /// solver report remains visible so callers can distinguish a complete
    /// empty result from one made partial by a cap or structural issue.
    pub fn taint_files(
        self,
        catalog: &TaintCatalog,
        caps: &IfdsCaps,
        min_confidence: f32,
    ) -> Result<LiveTaintAnalysis, McpError> {
        validate_confidence(min_confidence)?;
        let Self {
            files,
            unsupported_by_language,
            ..
        } = self;
        let analyzed_files = files.len();
        let mut findings = Vec::new();
        let mut runs = Vec::with_capacity(analyzed_files);
        let mut evidence = TaintResolutionEvidence::default();

        for (file_index, mut file) in files.into_iter().enumerate() {
            let resolution = resolve_calls(&mut file.graph, &ResolveConfig::default());
            accumulate_call_evidence(&mut evidence, &resolution);
            let analysis = analyze_taint_report(&file.graph, &resolution, catalog, caps);
            for flow in analysis
                .flows
                .iter()
                .filter(|flow| flow.confidence >= min_confidence)
            {
                findings.push(file_taint_finding(&file, file_index, &resolution, flow)?);
            }
            runs.push(run_evidence(Some(file.relative_path.clone()), &analysis));
        }

        findings.sort_by(compare_taint_findings);
        let complete = runs.iter().all(|run| run.complete);
        Ok(LiveTaintAnalysis {
            findings,
            complete,
            analyzed_files,
            unsupported_by_language,
            runs,
            resolution: evidence,
        })
    }

    /// Composes all supported files into libcpg's import-aware program CPG.
    pub fn into_program(self) -> Result<LiveProgram, McpError> {
        let mut evidence = Vec::with_capacity(self.files.len());
        let mut graphs = Vec::with_capacity(self.files.len());
        for file in self.files {
            evidence.push(FileEvidence {
                file_id: file.file_id,
                relative_path: file.relative_path.clone(),
                language: file.language.name().to_owned(),
                source: file.source,
                line_index: file.line_index,
            });
            graphs.push(file.graph.with_source_path(file.relative_path));
        }

        let mut program = merge_programs(graphs);
        let imports = build_import_graph(&mut program);
        let resolution = resolve_calls(&mut program.cpg, &ResolveConfig::default());
        if program.cpg.edge_count() > MAX_LIVE_CPG_EDGES {
            return Err(resource_error(
                "composed edges",
                program.cpg.edge_count(),
                MAX_LIVE_CPG_EDGES,
            ));
        }

        Ok(LiveProgram {
            program,
            files: evidence,
            imports,
            resolution,
            unsupported_by_language: self.unsupported_by_language,
        })
    }
}

/// Exact LCOM metrics and their evidence counts for one nominal declaration.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Lcom4Container {
    /// Project-relative source path.
    pub file: String,
    /// libcpg language name.
    pub language: String,
    /// Stable per-file libcpg node identifier.
    pub node_id: u32,
    /// One-based source line.
    pub line: u32,
    /// Nominal declaration name.
    pub container: String,
    /// Nominal kind (`class`, `struct`, `enum`, or `trait`).
    pub kind: &'static str,
    /// Number of owned methods.
    pub methods: usize,
    /// Number of owned fields.
    pub fields: usize,
    /// Number of typed field-access witnesses.
    pub field_accesses: usize,
    /// Number of resolved calls between owned methods.
    pub internal_method_calls: usize,
    /// Exact LCOM1 through LCOM5 projection.
    pub lcom: LcomSuite,
}

/// Project-wide exact LCOM result before response limiting.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Lcom4Analysis {
    /// Number of files with a live CPG backend.
    pub analyzed_files: usize,
    /// Unsupported files counted by language.
    pub unsupported_by_language: BTreeMap<String, usize>,
    /// Nominal declarations with at least two methods and LCOM4 at least two.
    pub containers: Vec<Lcom4Container>,
}

/// One function member of a clone class, anchored to source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CloneMember {
    /// Stable `indexed_files.id` owning this member.
    pub file_id: i64,
    /// Project-relative source path.
    pub file: String,
    /// libcpg language name.
    pub language: String,
    /// Stable program-CPG node identifier.
    pub node_id: u32,
    /// Function name when the frontend retained one.
    pub function: Option<String>,
    /// One-based source line.
    pub line: u32,
    /// Zero-based UTF-8 character column.
    pub column: u32,
}

/// One deterministic libcpg Type-1 through Type-4 clone class.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveCloneClass {
    /// Strongest relation connecting the class.
    pub clone_type: CloneType,
    /// Minimum similarity on the class's connecting relation edges.
    pub similarity: f64,
    /// Sorted stable members with source anchors.
    pub members: Vec<CloneMember>,
}

/// One function enclosing a taint endpoint, anchored to source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FunctionSite {
    /// Source location and stable identities for the function declaration.
    pub site: NodeSite,
    /// Frontend-retained function name.
    pub name: Option<String>,
}

/// One evidence-backed advisory source-to-sink flow.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveTaintFinding {
    /// Open source class selected by the taint catalog.
    pub source_class: String,
    /// Open sink class selected by the taint catalog.
    pub sink_class: String,
    /// Common Weakness Enumeration identifier when catalogued.
    pub cwe: Option<u32>,
    /// Concrete source expression or call.
    pub source: NodeSite,
    /// Concrete sink expression or call.
    pub sink: NodeSite,
    /// Function enclosing the source when one exists.
    pub source_function: Option<FunctionSite>,
    /// Function enclosing the sink when one exists.
    pub sink_function: Option<FunctionSite>,
    /// Sink-argument position when known.
    pub param_index: Option<u16>,
    /// Ordered typed-transfer predecessor chain.
    pub witness: Vec<NodeSite>,
    /// Minimum classification and resolution evidence score on the path.
    pub confidence: f32,
    /// Whether a relevant resource cap made this finding partial.
    pub capped: bool,
    /// Whether the witness crosses at least one function boundary.
    pub interprocedural: bool,
    /// Whether the witness crosses at least one file boundary.
    pub cross_file: bool,
}

/// Completeness and bounded-solver evidence for one analyzed graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaintRunEvidence {
    /// File analyzed by a per-file run, or `None` for the composed program.
    pub file: Option<String>,
    /// Whether this run can support negative claims within its modeled scope.
    pub complete: bool,
    /// Whether the shared solver or a domain traversal hit a resource cap.
    pub capped: bool,
    /// Number of represented functions evaluated.
    pub processed_functions: usize,
    /// Shared solver worklist steps consumed.
    pub worklist_steps: usize,
    /// Ordered resource-cap evidence.
    pub cap_events: Vec<IfdsCapEvent>,
    /// Ordered malformed-input or lattice-law observations.
    pub issues: Vec<IfdsIssue>,
}

/// Import and call-resolution evidence retained beside taint findings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TaintResolutionEvidence {
    /// Exact file dependencies emitted by the program import overlay.
    pub import_dependencies: usize,
    /// Import statements classified by the import resolver.
    pub import_resolutions: usize,
    /// Import/export CPG edges emitted by the overlay.
    pub import_edges: usize,
    /// Call sites classified by the call resolver.
    pub call_resolutions: usize,
    /// Interprocedural call-topology edges emitted by call resolution.
    pub call_topology_edges: usize,
    /// Calls with multiple supported targets.
    pub ambiguous_calls: usize,
    /// Calls without sufficient resolution evidence.
    pub unresolved_calls: usize,
    /// Calls modeled as external to the represented graph.
    pub external_calls: usize,
}

/// Complete live-project taint result before response limiting.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveTaintAnalysis {
    /// Candidate flows in canonical source/sink order.
    pub findings: Vec<LiveTaintFinding>,
    /// Whether every constituent solver run completed without issues.
    pub complete: bool,
    /// Number of files with a live CPG backend.
    pub analyzed_files: usize,
    /// Unsupported files counted by normalized language.
    pub unsupported_by_language: BTreeMap<String, usize>,
    /// Completeness evidence for each deterministic analysis run.
    pub runs: Vec<TaintRunEvidence>,
    /// Import and call-resolution evidence used by the analysis.
    pub resolution: TaintResolutionEvidence,
}

/// One import-aware composed project plus its source anchoring evidence.
pub struct LiveProgram {
    /// Collision-free libcpg program graph and file scopes.
    pub program: ProgramCpg,
    /// Source evidence in the same order as `program.files`.
    pub files: Vec<FileEvidence>,
    /// Exact/ambiguous/external import-resolution evidence.
    pub imports: ImportGraph,
    /// Evidence-bounded call-resolution report over the composed graph.
    pub resolution: CallGraphResolution,
    /// Unsupported indexed files counted by language.
    pub unsupported_by_language: BTreeMap<String, usize>,
}

impl LiveProgram {
    /// Detects bounded Type-1 through Type-4 clone classes across all files.
    pub fn clone_classes(&self, options: &CloneOptions) -> Result<Vec<LiveCloneClass>, McpError> {
        let classes = detect_clones(&self.program.cpg, options).map_err(|error| {
            McpError::internal_error(format!("libcpg clone detection failed: {error}"), None)
        })?;
        classes
            .into_iter()
            .map(|class| {
                let members = class
                    .members
                    .into_iter()
                    .map(|node| {
                        self.clone_member(node).ok_or_else(|| {
                            McpError::internal_error(
                                format!(
                                    "libcpg clone member {} has no owning live file",
                                    node.as_u32()
                                ),
                                None,
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(LiveCloneClass {
                    clone_type: class.clone_type,
                    similarity: class.similarity,
                    members,
                })
            })
            .collect()
    }

    /// Runs bounded import-aware interprocedural taint analysis.
    pub fn taint(
        &self,
        catalog: &TaintCatalog,
        caps: &IfdsCaps,
        min_confidence: f32,
    ) -> Result<LiveTaintAnalysis, McpError> {
        validate_confidence(min_confidence)?;
        let analysis = analyze_taint_report(&self.program.cpg, &self.resolution, catalog, caps);
        let mut findings = analysis
            .flows
            .iter()
            .filter(|flow| flow.confidence >= min_confidence)
            .map(|flow| self.taint_finding(flow))
            .collect::<Result<Vec<_>, _>>()?;
        findings.sort_by(compare_taint_findings);

        let mut resolution = TaintResolutionEvidence {
            import_dependencies: self.imports.dependencies.len(),
            import_resolutions: self.imports.resolutions.len(),
            import_edges: self.imports.emitted_edges,
            ..TaintResolutionEvidence::default()
        };
        accumulate_call_evidence(&mut resolution, &self.resolution);
        let run = run_evidence(None, &analysis);
        Ok(LiveTaintAnalysis {
            findings,
            complete: run.complete,
            analyzed_files: self.files.len(),
            unsupported_by_language: self.unsupported_by_language.clone(),
            runs: vec![run],
            resolution,
        })
    }

    /// Returns the file-scope index containing `node`.
    pub fn file_index(&self, node: NodeId) -> Option<usize> {
        let index = self
            .program
            .files
            .partition_point(|scope| scope.nodes.last().is_some_and(|last| *last < node));
        self.program
            .files
            .get(index)
            .is_some_and(|scope| scope.contains(node))
            .then_some(index)
    }

    /// Anchors one program node to a file, line, and column.
    pub fn node_site(&self, node: NodeId) -> Option<NodeSite> {
        let file_index = self.file_index(node)?;
        let file = self.files.get(file_index)?;
        let graph_node = self.program.cpg.node(node)?;
        let (line, column) = file
            .line_index
            .line_col(&file.source, graph_node.range.start);
        Some(NodeSite {
            file_index,
            file_id: file.file_id,
            file: file.relative_path.clone(),
            language: file.language.clone(),
            node_id: node.as_u32(),
            line,
            column,
        })
    }

    fn function_site(&self, node: NodeId) -> Option<FunctionSite> {
        let function = enclosing_function(&self.program.cpg, node)?;
        Some(FunctionSite {
            site: self.node_site(function)?,
            name: function_name(&self.program.cpg, function),
        })
    }

    fn taint_finding(&self, flow: &TaintFlow) -> Result<LiveTaintFinding, McpError> {
        let source = self
            .node_site(flow.source)
            .ok_or_else(|| missing_taint_node("source", flow.source))?;
        let sink = self
            .node_site(flow.sink)
            .ok_or_else(|| missing_taint_node("sink", flow.sink))?;
        let source_function = self.function_site(flow.source);
        let sink_function = self.function_site(flow.sink);
        let witness = flow
            .witness
            .iter()
            .map(|&node| {
                self.node_site(node)
                    .ok_or_else(|| missing_taint_node("witness", node))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let interprocedural = taint_crosses_functions(&self.program.cpg, &self.resolution, flow);
        let anchored_cross_file = std::iter::once(&source)
            .chain(std::iter::once(&sink))
            .chain(witness.iter())
            .map(|site| site.file_index)
            .any(|file_index| file_index != source.file_index);
        let resolved_cross_file = std::iter::once(flow.source)
            .chain(flow.witness.iter().copied())
            .chain(std::iter::once(flow.sink))
            .any(|call| {
                self.resolution
                    .resolutions
                    .get(&call)
                    .and_then(|record| record.target)
                    .is_some_and(|target| self.file_index(call) != self.file_index(target))
            });
        let cross_file = anchored_cross_file || resolved_cross_file;

        Ok(LiveTaintFinding {
            source_class: flow.source_class.to_string(),
            sink_class: flow.sink_class.to_string(),
            cwe: flow.cwe,
            source,
            sink,
            source_function,
            sink_function,
            param_index: flow.param_index,
            witness,
            confidence: flow.confidence,
            capped: flow.capped,
            interprocedural,
            cross_file,
        })
    }

    fn clone_member(&self, node: NodeId) -> Option<CloneMember> {
        let site = self.node_site(node)?;
        Some(CloneMember {
            file_id: site.file_id,
            file: site.file,
            language: site.language,
            node_id: site.node_id,
            function: self
                .program
                .cpg
                .node(node)
                .and_then(|function| function.name().map(str::to_owned)),
            line: site.line,
            column: site.column,
        })
    }
}

/// Source evidence retained for one composed file.
pub struct FileEvidence {
    /// `indexed_files.id`.
    pub file_id: i64,
    /// Project-relative path.
    pub relative_path: String,
    /// libcpg language name.
    pub language: String,
    /// Exact source used to build the CPG.
    pub source: String,
    /// Newline index over `source`.
    pub line_index: LineIndex,
}

/// One program node anchored to its owning source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeSite {
    /// Index into [`LiveProgram::files`].
    #[serde(skip)]
    pub file_index: usize,
    /// Stable `indexed_files.id` owning this node.
    pub file_id: i64,
    /// Project-relative source path.
    pub file: String,
    /// libcpg language name.
    pub language: String,
    /// Stable program-CPG node identifier.
    pub node_id: u32,
    /// One-based source line.
    pub line: u32,
    /// Zero-based UTF-8 character column.
    pub column: u32,
}

fn lcom4_file(cpg: &Cpg) -> Vec<Lcom4Container> {
    let mut nodes = cpg
        .graph
        .nodes()
        .filter_map(|node| nominal(&node.kind).map(|(name, kind)| (node.id, name, kind)))
        .collect::<Vec<_>>();
    nodes.sort_by_key(|(node, _, _)| *node);
    nodes
        .into_iter()
        .filter_map(|(node_id, container, kind)| {
            let graph = method_field_graph(&cpg.graph, node_id);
            let lcom = graph.lcom();
            (graph.methods.len() >= 2 && lcom.lcom4 >= 2).then(|| {
                let line = cpg
                    .graph
                    .node(node_id)
                    .map(|node| cpg.line_index.line_col(&cpg.source, node.range.start).0)
                    .unwrap_or(0);
                Lcom4Container {
                    file: cpg.relative_path.clone(),
                    language: cpg.language.name().to_owned(),
                    node_id: node_id.as_u32(),
                    line,
                    container: container.to_owned(),
                    kind,
                    methods: graph.methods.len(),
                    fields: graph.fields.len(),
                    field_accesses: graph.accesses.len(),
                    internal_method_calls: graph.method_calls.len(),
                    lcom,
                }
            })
        })
        .collect()
}

fn file_taint_finding(
    file: &Cpg,
    file_index: usize,
    resolution: &CallGraphResolution,
    flow: &TaintFlow,
) -> Result<LiveTaintFinding, McpError> {
    let source = file_node_site(file, file_index, flow.source)
        .ok_or_else(|| missing_taint_node("source", flow.source))?;
    let sink = file_node_site(file, file_index, flow.sink)
        .ok_or_else(|| missing_taint_node("sink", flow.sink))?;
    let source_function = file_function_site(file, file_index, flow.source);
    let sink_function = file_function_site(file, file_index, flow.sink);
    let witness = flow
        .witness
        .iter()
        .map(|&node| {
            file_node_site(file, file_index, node)
                .ok_or_else(|| missing_taint_node("witness", node))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let interprocedural = taint_crosses_functions(&file.graph, resolution, flow);

    Ok(LiveTaintFinding {
        source_class: flow.source_class.to_string(),
        sink_class: flow.sink_class.to_string(),
        cwe: flow.cwe,
        source,
        sink,
        source_function,
        sink_function,
        param_index: flow.param_index,
        witness,
        confidence: flow.confidence,
        capped: flow.capped,
        interprocedural,
        cross_file: false,
    })
}

fn file_node_site(file: &Cpg, file_index: usize, node: NodeId) -> Option<NodeSite> {
    let graph_node = file.graph.node(node)?;
    let (line, column) = file
        .line_index
        .line_col(&file.source, graph_node.range.start);
    Some(NodeSite {
        file_index,
        file_id: file.file_id,
        file: file.relative_path.clone(),
        language: file.language.name().to_owned(),
        node_id: node.as_u32(),
        line,
        column,
    })
}

fn file_function_site(file: &Cpg, file_index: usize, node: NodeId) -> Option<FunctionSite> {
    let function = enclosing_function(&file.graph, node)?;
    Some(FunctionSite {
        site: file_node_site(file, file_index, function)?,
        name: function_name(&file.graph, function),
    })
}

fn enclosing_function(cpg: &CodePropertyGraph, node: NodeId) -> Option<NodeId> {
    std::iter::once(node)
        .chain(cpg.ast_ancestors(node))
        .find(|&candidate| {
            cpg.node(candidate)
                .is_some_and(|node| matches!(node.kind, CpgNodeKind::Function { .. }))
        })
}

fn function_name(cpg: &CodePropertyGraph, function: NodeId) -> Option<String> {
    cpg.node(function)
        .and_then(|node| node.name().map(str::to_owned))
}

fn taint_crosses_functions(
    cpg: &CodePropertyGraph,
    resolution: &CallGraphResolution,
    flow: &TaintFlow,
) -> bool {
    let mut owner = None;
    for node in std::iter::once(flow.source)
        .chain(flow.witness.iter().copied())
        .chain(std::iter::once(flow.sink))
    {
        let Some(function) = enclosing_function(cpg, node) else {
            continue;
        };
        match owner {
            Some(first) if first != function => return true,
            None => owner = Some(function),
            _ => {}
        }
        if resolution
            .resolutions
            .get(&node)
            .and_then(|record| record.target)
            .is_some()
        {
            return true;
        }
    }
    false
}

fn run_evidence(file: Option<String>, analysis: &TaintAnalysis) -> TaintRunEvidence {
    TaintRunEvidence {
        file,
        complete: analysis.is_complete(),
        capped: analysis.capped,
        processed_functions: analysis.processed_functions.len(),
        worklist_steps: analysis.worklist_steps,
        cap_events: analysis.cap_events.iter().cloned().collect(),
        issues: analysis.issues.iter().cloned().collect(),
    }
}

fn accumulate_call_evidence(
    evidence: &mut TaintResolutionEvidence,
    resolution: &CallGraphResolution,
) {
    evidence.call_resolutions = evidence
        .call_resolutions
        .saturating_add(resolution.resolutions.len());
    evidence.call_topology_edges = evidence
        .call_topology_edges
        .saturating_add(resolution.topology_edges);
    evidence.ambiguous_calls = evidence
        .ambiguous_calls
        .saturating_add(resolution.ambiguous);
    evidence.unresolved_calls = evidence
        .unresolved_calls
        .saturating_add(resolution.unresolved);
    evidence.external_calls = evidence.external_calls.saturating_add(resolution.external);
}

fn compare_taint_findings(left: &LiveTaintFinding, right: &LiveTaintFinding) -> std::cmp::Ordering {
    left.source
        .file
        .cmp(&right.source.file)
        .then_with(|| left.source.line.cmp(&right.source.line))
        .then_with(|| left.source.column.cmp(&right.source.column))
        .then_with(|| left.sink.file.cmp(&right.sink.file))
        .then_with(|| left.sink.line.cmp(&right.sink.line))
        .then_with(|| left.sink.column.cmp(&right.sink.column))
        .then_with(|| left.source_class.cmp(&right.source_class))
        .then_with(|| left.sink_class.cmp(&right.sink_class))
        .then_with(|| left.cwe.cmp(&right.cwe))
        .then_with(|| {
            left.witness
                .iter()
                .map(|site| site.node_id)
                .cmp(right.witness.iter().map(|site| site.node_id))
        })
        .then_with(|| right.confidence.total_cmp(&left.confidence))
}

fn validate_confidence(min_confidence: f32) -> Result<(), McpError> {
    if min_confidence.is_finite() && (0.0..=1.0).contains(&min_confidence) {
        Ok(())
    } else {
        Err(McpError::invalid_params(
            "min_confidence must be finite and in the inclusive range [0, 1]",
            None,
        ))
    }
}

fn missing_taint_node(role: &'static str, node: NodeId) -> McpError {
    McpError::internal_error(
        format!(
            "libcpg taint {role} node {} has no owning live file",
            node.as_u32()
        ),
        None,
    )
}

fn nominal(kind: &CpgNodeKind) -> Option<(&str, &'static str)> {
    match kind {
        CpgNodeKind::Class { name, .. } => Some((name, "class")),
        CpgNodeKind::Struct { name } => Some((name, "struct")),
        CpgNodeKind::Enum { name } => Some((name, "enum")),
        CpgNodeKind::Trait { name } => Some((name, "trait")),
        _ => None,
    }
}

fn resource_error(unit: &'static str, needed: usize, cap: usize) -> McpError {
    McpError::internal_error(
        format!("live CPG project needs {needed} {unit}, exceeding the configured cap of {cap}"),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpg::build;
    use proptest::prelude::*;

    fn live_file(path: &str, source: &str) -> Cpg {
        live_file_with_id(1, path, source)
    }

    fn live_file_with_id(file_id: i64, path: &str, source: &str) -> Cpg {
        let language = libcpg::Language::Rust;
        Cpg {
            graph: build::build(source, language).expect("test CPG"),
            source: source.to_owned(),
            line_index: LineIndex::new(source),
            file_id,
            relative_path: path.to_owned(),
            language,
        }
    }

    #[test]
    fn exact_lcom4_uses_disjoint_typed_field_evidence() {
        let source = r#"
struct Split { left: i32, right: i32 }
impl Split {
    fn left(&self) -> i32 { self.left }
    fn right(&self) -> i32 { self.right }
}
"#;
        let project = LiveProject {
            files: vec![live_file("src/split.rs", source)],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        };
        let analysis = project.lcom4();
        assert_eq!(analysis.containers.len(), 1);
        let split = &analysis.containers[0];
        assert_eq!(split.container, "Split");
        assert_eq!(
            (split.methods, split.fields, split.field_accesses),
            (2, 2, 2)
        );
        assert_eq!(split.lcom.lcom4, 2);
    }

    #[test]
    fn exact_lcom4_omits_one_connected_component() {
        let source = r#"
struct Joined { value: i32 }
impl Joined {
    fn first(&self) -> i32 { self.value }
    fn second(&self) -> i32 { self.value + 1 }
}
"#;
        let project = LiveProject {
            files: vec![live_file("src/joined.rs", source)],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        };
        assert!(project.lcom4().containers.is_empty());
    }

    #[test]
    fn clone_detection_crosses_composed_file_boundaries_deterministically() {
        let project = LiveProject {
            files: vec![
                live_file("src/alpha.rs", "fn alpha() -> i32 { let x = 7; x + 1 }"),
                live_file("src/beta.rs", "fn beta() -> i32 { let y = 9; y + 2 }"),
            ],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        };
        let program = project.into_program().expect("composed program");
        let first = program
            .clone_classes(&CloneOptions::default())
            .expect("clone classes");
        let second = program
            .clone_classes(&CloneOptions::default())
            .expect("repeat clone classes");
        assert_eq!(first, second);
        let class = first
            .iter()
            .find(|class| class.members.len() == 2)
            .expect("cross-file clone");
        assert_eq!(class.clone_type, CloneType::Type2);
        assert_eq!(
            class
                .members
                .iter()
                .map(|member| member.file.as_str())
                .collect::<Vec<_>>(),
            vec!["src/alpha.rs", "src/beta.rs"]
        );
    }

    #[test]
    fn clone_pair_budget_fails_explicitly_instead_of_omitting_candidates() {
        let project = LiveProject {
            files: vec![
                live_file("src/alpha.rs", "fn alpha() -> i32 { 1 }"),
                live_file("src/beta.rs", "fn beta() -> i32 { 2 }"),
            ],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        };
        let program = project.into_program().expect("composed program");
        let error = program
            .clone_classes(&CloneOptions {
                max_pairs: 0,
                ..CloneOptions::default()
            })
            .expect_err("candidate omission is an error");
        assert!(error.message.contains("candidate pairs"));
    }

    #[test]
    fn live_file_taint_reports_typed_source_to_sink_evidence() {
        let source = r#"
fn entry() {
    let input = std::env::var("CMD").unwrap();
    std::process::Command::new(input);
}
"#;
        let analysis = LiveProject {
            files: vec![live_file("src/main.rs", source)],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        }
        .taint_files(&TaintCatalog::builtin_generic(), &IfdsCaps::default(), 0.0)
        .expect("complete file taint analysis");

        assert!(analysis.complete);
        let finding = analysis
            .findings
            .iter()
            .find(|finding| finding.sink_class == "command")
            .expect("environment input reaches command sink");
        assert_eq!(finding.source_class, "env");
        assert_eq!(finding.cwe, Some(78));
        assert_eq!(finding.source.file_id, 1);
        assert_eq!(finding.source.file, "src/main.rs");
        assert!(!finding.interprocedural);
        assert!(!finding.cross_file);
        assert!(!finding.witness.is_empty());
    }

    #[test]
    fn live_file_taint_composes_resolved_helper_summaries() {
        let source = r#"
fn relay(value: String) -> String { value }
fn entry() {
    let input = std::env::var("CMD").unwrap();
    std::process::Command::new(relay(input));
}
"#;
        let project = || LiveProject {
            files: vec![live_file("src/main.rs", source)],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        };
        let first = project()
            .taint_files(&TaintCatalog::builtin_generic(), &IfdsCaps::default(), 0.0)
            .expect("first helper analysis");
        let second = project()
            .taint_files(&TaintCatalog::builtin_generic(), &IfdsCaps::default(), 0.0)
            .expect("repeat helper analysis");

        assert_eq!(first, second);
        assert!(
            first.findings.iter().any(|finding| {
                finding.sink_class == "command" && finding.interprocedural && !finding.cross_file
            }),
            "helper analysis did not retain its interprocedural witness: {first:#?}"
        );
    }

    #[test]
    fn live_file_taint_preserves_sanitizer_kill_semantics() {
        let source = r#"
fn entry() {
    let input = std::env::var("COUNT").unwrap();
    let parsed = input.parse::<i64>();
    std::process::Command::new(parsed);
}
"#;
        let analysis = LiveProject {
            files: vec![live_file("src/main.rs", source)],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        }
        .taint_files(&TaintCatalog::builtin_generic(), &IfdsCaps::default(), 0.0)
        .expect("sanitizer analysis");

        assert!(analysis.complete);
        assert!(analysis.findings.is_empty());
    }

    #[test]
    fn live_file_taint_exposes_empty_but_capped_results() {
        let source = r#"
fn entry() {
    let input = std::env::var("CMD").unwrap();
    std::process::Command::new(input);
}
"#;
        let analysis = LiveProject {
            files: vec![live_file("src/main.rs", source)],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        }
        .taint_files(
            &TaintCatalog::builtin_generic(),
            &IfdsCaps {
                max_functions: 0,
                ..IfdsCaps::default()
            },
            0.0,
        )
        .expect("capped analysis still returns evidence");

        assert!(!analysis.complete);
        assert!(analysis.findings.is_empty());
        assert!(analysis.runs[0].capped);
        assert!(matches!(
            analysis.runs[0].cap_events.as_slice(),
            [IfdsCapEvent::Functions {
                observed: 1,
                cap: 0
            }]
        ));
    }

    #[test]
    fn live_program_taint_resolves_imported_cross_file_sink() {
        let app = r#"
use crate::sink::run;
fn entry() {
    let input = std::env::var("CMD").unwrap();
    run(input);
}
"#;
        let sink = r#"
pub fn run(value: String) {
    std::process::Command::new(value);
}
"#;
        let analysis = LiveProject {
            files: vec![
                live_file_with_id(1, "src/app.rs", app),
                live_file_with_id(2, "src/sink.rs", sink),
            ],
            unsupported_by_language: BTreeMap::new(),
            total_nodes: 0,
            total_edges: 0,
        }
        .into_program()
        .expect("import-aware program")
        .taint(&TaintCatalog::builtin_generic(), &IfdsCaps::default(), 0.0)
        .expect("cross-file taint analysis");

        assert!(analysis.complete);
        assert!(analysis.resolution.import_dependencies >= 1);
        assert!(analysis.resolution.call_resolutions >= 1);
        let finding = analysis
            .findings
            .iter()
            .find(|finding| finding.sink_class == "command")
            .expect("imported command sink receives environment source");
        assert_eq!(finding.source.file, "src/app.rs");
        assert_eq!(finding.sink.file, "src/sink.rs");
        assert!(finding.interprocedural);
        assert!(finding.cross_file);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn generated_two_field_lcom4_matches_component_oracle(
            accesses_left in prop::collection::vec(any::<bool>(), 2..16),
        ) {
            let methods = accesses_left
                .iter()
                .enumerate()
                .map(|(index, left)| {
                    let field = if *left { "left" } else { "right" };
                    format!("fn m{index}(&self) -> i32 {{ self.{field} }}")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let source = format!(
                "struct Pair {{ left: i32, right: i32 }}\nimpl Pair {{\n{methods}\n}}"
            );
            let project = LiveProject {
                files: vec![live_file("src/pair.rs", &source)],
                unsupported_by_language: BTreeMap::new(),
                total_nodes: 0,
                total_edges: 0,
            };
            let first = project.lcom4();
            let second = project.lcom4();
            prop_assert_eq!(&first, &second);
            let expected = usize::from(accesses_left.iter().any(|left| *left))
                + usize::from(accesses_left.iter().any(|left| !*left));
            if expected == 1 {
                prop_assert!(first.containers.is_empty());
            } else {
                prop_assert_eq!(first.containers.len(), 1);
                prop_assert_eq!(first.containers[0].lcom.lcom4, expected as u32);
            }
        }
    }
}
