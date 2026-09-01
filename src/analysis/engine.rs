use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use petgraph::algo::tarjan_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use proc_macro2::Span;
use quote::ToTokens;
use serde_json::{Value, json};
use sqlx::PgPool;
use syn::parse::Parser;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::config::{ProjectAnalysisOverride, RustAnalysisProfile};

use super::model::{
    AnalysisFinding, AnalysisRequest, Coverage, SemanticEdge, SemanticSymbol, SnapshotBundle,
    SourceSpan, fingerprint, stable_id,
};
use super::{scip, store};

const CAPABILITIES: &[&str] = &[
    "typed_interprocedural_scc",
    "recursive_ownership_drop_glue",
    "stack_risk",
    "generated_code_provenance",
    "traversal_complexity_memory_slope",
    "representation_escape",
    "behavioral_equivalence_harness",
    "consensus_impact",
    "campaign_audit",
];

#[derive(Debug, Clone)]
struct IndexedSource {
    file_id: i64,
    path: String,
    relative_path: String,
    language: String,
    content: Option<String>,
    content_hash: Option<i64>,
    extracted_content_hash: Option<i64>,
    recoverable: bool,
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IndexedSourceVersion {
    file_id: i64,
    path: String,
    relative_path: String,
    language: String,
    content_hash: Option<i64>,
    extracted_content_hash: Option<i64>,
    recoverable: bool,
    truncated: bool,
    stored_content_fingerprint: Option<String>,
}

#[derive(Debug, Clone)]
struct UnavailableSource {
    relative_path: String,
    reason: &'static str,
}

#[derive(Debug, Clone)]
struct PendingCall {
    source: String,
    target: String,
    target_symbol_hint: Option<String>,
    dispatch: String,
    span: SourceSpan,
    callee_span: SourceSpan,
    receiver: Option<String>,
    arguments: Vec<String>,
}

#[derive(Debug, Clone)]
struct PendingOwnership {
    source: String,
    target: String,
    target_symbol_hint: Option<String>,
    wrappers: Vec<String>,
    field_name: Option<String>,
    span: SourceSpan,
    generated_origin: Option<Value>,
}

#[derive(Debug, Clone)]
struct OwnedPatternUse {
    source_symbol_id: Option<String>,
    target: String,
    span: SourceSpan,
    by_value_bindings: Vec<String>,
    moved_fields: Vec<String>,
}

#[derive(Debug, Clone)]
struct StaticEvent {
    symbol_id: String,
    kind: String,
    span: SourceSpan,
    loop_depth: usize,
    detail: Value,
}

#[derive(Debug, Clone)]
enum CallableAlias {
    Path(String),
    Symbol(String),
}

#[derive(Debug, Default)]
struct ExtractedRust {
    symbols: Vec<SemanticSymbol>,
    calls: Vec<PendingCall>,
    ownership: Vec<PendingOwnership>,
    snippets: HashMap<String, String>,
    derives: HashMap<String, Vec<String>>,
    derive_origins: HashMap<String, Vec<(String, SourceSpan)>>,
    custom_drop: HashSet<String>,
    custom_drop_types: Vec<String>,
    owned_patterns: Vec<OwnedPatternUse>,
    events: Vec<StaticEvent>,
    macro_origins: Vec<(String, SourceSpan)>,
    async_functions: HashSet<String>,
}

/// Build and persist every requested profile for an already atomically claimed
/// run. The durable worker owns lifecycle/status reporting.
pub(crate) async fn refresh(
    pool: &PgPool,
    run_id: uuid::Uuid,
    project_id: i32,
    project_root: &Path,
    request: &AnalysisRequest,
    global: &crate::config::AnalysisConfig,
    project_config: &ProjectAnalysisOverride,
    source_exclude_patterns: &[String],
    cancel: Arc<AtomicBool>,
) -> Result<Vec<uuid::Uuid>, String> {
    validate_analysis_configuration(global, project_config)?;
    if !global.enabled {
        return Err(
            "semantic analysis is disabled by the global [analysis].enabled setting".to_string(),
        );
    }
    let sources = load_stable_sources(
        pool,
        run_id,
        project_id,
        project_root,
        source_exclude_patterns,
        Duration::from_secs(global.timeout_secs),
        &cancel,
    )
    .await?;
    let has_rust = sources.iter().any(|source| source.language == "rust");
    // Validate profile selection even when the latest index contains no Rust.
    // The requested names also define which vanished Rust generations are
    // retired atomically at publication time.
    let selected_profiles = select_profiles(&project_config.rust_profiles, &request.profiles)?;
    let profiles = if has_rust {
        selected_profiles
    } else {
        Vec::new()
    };
    let mut snapshots = Vec::new();
    for (position, profile) in profiles.iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return Err("analysis cancelled".to_string());
        }
        let progress = json!({
            "phase": "analyzing",
            "profile": profile.name,
            "profile_index": position + 1,
            "profile_total": profiles.len(),
        });
        let _ = store::update_progress(pool, run_id, progress).await;
        let mut bundle = rust_bundle(
            &sources,
            project_root,
            profile,
            request,
            global,
            project_config,
            &cancel,
        )
        .await?;
        if cancel.load(Ordering::Acquire) {
            return Err("analysis cancelled".to_string());
        }
        attach_parser_symbol_ids(pool, project_id, &mut bundle).await?;
        attach_benchmark_evidence(pool, project_id, &mut bundle).await?;
        filter_analyses(&mut bundle, &request.analyses);
        let snapshot = store::persist_snapshot(pool, run_id, project_id, &bundle)
            .await
            .map_err(|e| format!("persist semantic snapshot: {e}"))?;
        snapshots.push(snapshot);
    }

    // Every other indexed language gets a language-neutral graph snapshot from
    // pgmcp's parser/resolver facts. It cannot promise compiler dispatch, and
    // says so in coverage, but all higher-order graph analyses use the same
    // symbols/edges/findings schema.
    for language in sources
        .iter()
        .map(|source| source.language.as_str())
        .filter(|language| {
            *language != "rust"
                && crate::parsing::LanguageRegistry::for_language(language).is_some()
        })
        .collect::<BTreeSet<_>>()
    {
        if cancel.load(Ordering::Acquire) {
            return Err("analysis cancelled".to_string());
        }
        let language_sources = sources
            .iter()
            .filter(|source| source.language == language)
            .collect::<Vec<_>>();
        let mut bundle = generic_bundle(
            pool,
            project_id,
            language,
            &language_sources,
            request,
            project_config,
        )
        .await?;
        filter_analyses(&mut bundle, &request.analyses);
        let snapshot = store::persist_snapshot(pool, run_id, project_id, &bundle)
            .await
            .map_err(|e| format!("persist {language} semantic snapshot: {e}"))?;
        snapshots.push(snapshot);
    }
    // An empty generation is meaningful: it retires active snapshots for
    // languages or requested Rust profiles that disappeared from the index.
    // Publication therefore must run even when there are no incoming rows.
    store::activate_run_snapshots(
        pool,
        run_id,
        project_id,
        global.retained_snapshots_per_profile.max(1),
    )
    .await
    .map_err(|e| format!("activate semantic snapshots: {e}"))?;
    Ok(snapshots)
}

async fn fetch_sources(
    pool: &PgPool,
    project_id: i32,
    exclude_patterns: &[String],
) -> Result<Vec<IndexedSource>, sqlx::Error> {
    sqlx::query_as::<_, (i64, String, String, String, Option<String>, Option<i64>, Option<i64>, Option<bool>, bool)>(
        "SELECT id,path,relative_path,language,content,content_hash,extracted_content_hash,content_recoverable_from_disk,truncated FROM indexed_files \
         WHERE project_id=$1 ORDER BY relative_path",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map(|rows| {
        rows.into_iter()
            .map(
                |(file_id, path, relative_path, language, content, content_hash, extracted_content_hash, recoverable, truncated)| IndexedSource {
                    file_id,
                    path,
                    relative_path,
                    language,
                    content,
                    content_hash,
                    extracted_content_hash,
                    recoverable: recoverable.unwrap_or(false),
                    truncated,
                },
            )
            .filter(|source| source_is_included(source, exclude_patterns))
            .collect()
    })
}

fn source_is_included(source: &IndexedSource, exclude_patterns: &[String]) -> bool {
    !exclude_patterns
        .iter()
        .any(|pattern| crate::indexer::event_processor::check_pattern(pattern, &source.path))
}

fn source_version(source: &IndexedSource) -> IndexedSourceVersion {
    IndexedSourceVersion {
        file_id: source.file_id,
        path: source.path.clone(),
        relative_path: source.relative_path.clone(),
        language: source.language.clone(),
        content_hash: source.content_hash,
        extracted_content_hash: source.extracted_content_hash,
        recoverable: source.recoverable,
        truncated: source.truncated,
        stored_content_fingerprint: source
            .content
            .as_ref()
            .map(|content| stable_id("stored-source", content)),
    }
}

fn source_generation(sources: &[IndexedSource]) -> Vec<IndexedSourceVersion> {
    sources.iter().map(source_version).collect()
}

fn verify_analysis_sources(
    sources: &[IndexedSource],
    project_root: &Path,
    verified_sources: &mut HashSet<IndexedSourceVersion>,
) -> Vec<UnavailableSource> {
    let mut unavailable = Vec::new();
    for source in sources
        .iter()
        .filter(|source| crate::parsing::LanguageRegistry::for_language(&source.language).is_some())
    {
        let version = source_version(source);
        if verified_sources.contains(&version) {
            continue;
        }
        if source.content_hash.is_none() {
            unavailable.push(UnavailableSource {
                relative_path: source.relative_path.clone(),
                reason: "index_incomplete",
            });
            continue;
        }
        if source.language != "rust" && source.extracted_content_hash != source.content_hash {
            unavailable.push(UnavailableSource {
                relative_path: source.relative_path.clone(),
                reason: "symbol_extraction_stale",
            });
            continue;
        }
        if let Some(content) = source.content.as_deref() {
            if Some(crate::db::disk_read::content_hash_i64(content.as_bytes()))
                == source.content_hash
            {
                verified_sources.insert(version);
            } else {
                unavailable.push(UnavailableSource {
                    relative_path: source.relative_path.clone(),
                    reason: "hash_mismatch",
                });
            }
            continue;
        }
        if !Path::new(&source.path).starts_with(project_root) {
            unavailable.push(UnavailableSource {
                relative_path: source.relative_path.clone(),
                reason: "outside_project_root",
            });
            continue;
        }
        let outcome = crate::db::disk_read::read_analysis_source_verified(
            &source.path,
            source.recoverable,
            source.content_hash,
            source.truncated,
        );
        match outcome {
            crate::db::disk_read::DiskReadOutcome::Hit(_) => {
                verified_sources.insert(version);
            }
            crate::db::disk_read::DiskReadOutcome::HashMismatch => {
                unavailable.push(UnavailableSource {
                    relative_path: source.relative_path.clone(),
                    reason: "hash_mismatch",
                });
            }
            crate::db::disk_read::DiskReadOutcome::Missing => {
                unavailable.push(UnavailableSource {
                    relative_path: source.relative_path.clone(),
                    reason: "missing",
                });
            }
            crate::db::disk_read::DiskReadOutcome::IoError => {
                unavailable.push(UnavailableSource {
                    relative_path: source.relative_path.clone(),
                    reason: "io_error",
                });
            }
            crate::db::disk_read::DiskReadOutcome::NotRecoverable => {
                unavailable.push(UnavailableSource {
                    relative_path: source.relative_path.clone(),
                    reason: "not_recoverable",
                });
            }
        }
    }
    unavailable
}

async fn load_stable_sources(
    pool: &PgPool,
    run_id: uuid::Uuid,
    project_id: i32,
    project_root: &Path,
    exclude_patterns: &[String],
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<IndexedSource>, String> {
    let started = Instant::now();
    let mut attempt = 0_u64;
    let mut poll_interval = Duration::from_millis(100);
    // Keep only verified identities across polling attempts. Source strings are
    // intentionally dropped after each read so oversized projects do not become
    // resident as one giant in-memory corpus before analysis begins.
    let mut verified_sources = HashSet::<IndexedSourceVersion>::new();

    loop {
        if cancel.load(Ordering::Acquire) {
            return Err("analysis cancelled while waiting for stable indexed sources".to_string());
        }
        attempt += 1;
        let sources = fetch_sources(pool, project_id, exclude_patterns)
            .await
            .map_err(|error| format!("load indexed sources: {error}"))?;
        let selected_generation = source_generation(&sources);
        let unavailable = verify_analysis_sources(&sources, project_root, &mut verified_sources);
        let current_sources = fetch_sources(pool, project_id, exclude_patterns)
            .await
            .map_err(|error| format!("recheck indexed source generation: {error}"))?;
        let generation_changed = selected_generation != source_generation(&current_sources);
        if unavailable.is_empty() && !generation_changed {
            return Ok(sources);
        }

        let unavailable_summary = unavailable
            .iter()
            .take(20)
            .map(|source| format!("{} ({})", source.relative_path, source.reason))
            .collect::<Vec<_>>();
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return Err(format!(
                "indexed sources did not reach a stable, hash-verified generation within {}s; generation_changed={generation_changed}; unavailable={unavailable_summary:?}",
                timeout.as_secs()
            ));
        }
        let _ = store::update_progress(
            pool,
            run_id,
            json!({
                "phase": "waiting_for_stable_sources",
                "attempt": attempt,
                "elapsed_ms": elapsed.as_millis() as u64,
                "generation_changed": generation_changed,
                "unavailable_files": unavailable_summary,
                "unavailable_total": unavailable.len(),
            }),
        )
        .await;

        let remaining = timeout.saturating_sub(elapsed);
        tokio::time::sleep(poll_interval.min(remaining)).await;
        poll_interval = (poll_interval * 2).min(Duration::from_secs(2));
    }
}

fn select_profiles<'a>(
    configured: &'a [RustAnalysisProfile],
    requested: &[String],
) -> Result<Vec<&'a RustAnalysisProfile>, String> {
    let wanted: BTreeSet<_> = requested.iter().map(String::as_str).collect();
    let selected = configured
        .iter()
        .filter(|profile| wanted.is_empty() || wanted.contains(profile.name.as_str()))
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Err(format!(
            "none of the requested profiles {:?} are configured; available: {:?}",
            requested,
            configured.iter().map(|p| &p.name).collect::<Vec<_>>()
        ));
    }
    Ok(selected)
}

fn validate_analysis_configuration(
    global: &crate::config::AnalysisConfig,
    project: &ProjectAnalysisOverride,
) -> Result<(), String> {
    if !matches!(project.execution_mode.as_str(), "safe" | "trusted") {
        return Err(format!(
            "invalid project analysis execution_mode '{}'; expected safe or trusted",
            project.execution_mode
        ));
    }
    if global.timeout_secs == 0 {
        return Err("analysis.timeout_secs must be greater than zero".to_string());
    }
    if global.max_output_bytes == 0 {
        return Err("analysis.max_output_bytes must be greater than zero".to_string());
    }
    if global.cargo_binary.trim().is_empty()
        || global.cargo_expand_binary.trim().is_empty()
        || global.rust_analyzer_binary.trim().is_empty()
    {
        return Err(
            "analysis cargo_binary, cargo_expand_binary, and rust_analyzer_binary must not be empty"
                .to_string(),
        );
    }
    if global.retained_snapshots_per_profile == 0 {
        return Err(
            "analysis.retained_snapshots_per_profile must be greater than zero".to_string(),
        );
    }
    if project.rust_profiles.is_empty() {
        return Err("analysis.rust_profiles must contain at least one profile".to_string());
    }
    let mut names = HashSet::new();
    for profile in &project.rust_profiles {
        if profile.name.trim().is_empty() {
            return Err("analysis profile names must not be empty".to_string());
        }
        if !names.insert(profile.name.as_str()) {
            return Err(format!(
                "duplicate analysis profile name '{}'",
                profile.name
            ));
        }
        if profile.all_features && !profile.features.is_empty() {
            return Err(format!(
                "analysis profile '{}' cannot combine all_features with an explicit features list",
                profile.name
            ));
        }
    }
    Ok(())
}

async fn rust_bundle(
    sources: &[IndexedSource],
    project_root: &Path,
    profile: &RustAnalysisProfile,
    request: &AnalysisRequest,
    global: &crate::config::AnalysisConfig,
    project_config: &ProjectAnalysisOverride,
    cancel: &AtomicBool,
) -> Result<SnapshotBundle, String> {
    let mut coverage = Coverage::default();
    let rust_sources = sources
        .iter()
        .filter(|source| source.language == "rust")
        .collect::<Vec<_>>();
    coverage.indexed_files = rust_sources.len();
    let mut extracted = ExtractedRust::default();
    let mut source_fingerprint_parts = Vec::new();
    let mut source_errors = Vec::new();
    for source in rust_sources {
        if cancel.load(Ordering::Acquire) {
            return Err("analysis cancelled".to_string());
        }
        let disk_content;
        let content = match source.content.as_deref() {
            Some(content) => content,
            None if Path::new(&source.path).starts_with(project_root) => {
                match crate::db::disk_read::read_analysis_source_verified(
                    &source.path,
                    source.recoverable,
                    source.content_hash,
                    source.truncated,
                ) {
                    crate::db::disk_read::DiskReadOutcome::Hit(content) => {
                        disk_content = content;
                        &disk_content
                    }
                    _ => {
                        coverage.skipped_unavailable_source += 1;
                        source_errors.push(format!(
                            "{} is neither stored in the index nor recoverable from its verified on-disk identity",
                            source.relative_path
                        ));
                        continue;
                    }
                }
            }
            None => {
                coverage.skipped_unavailable_source += 1;
                source_errors.push(format!(
                    "{} is outside the project root and has no stored source",
                    source.relative_path
                ));
                continue;
            }
        };
        source_fingerprint_parts.push(format!(
            "{}:{}",
            source.relative_path,
            crate::db::disk_read::content_hash_i64(content.as_bytes())
        ));
        match syn::parse_file(content) {
            Ok(file) => {
                coverage.parsed_files += 1;
                let mut visitor = RustVisitor::new(source.file_id, &source.relative_path, content);
                visitor.visit_file(&file);
                let output = visitor.output;
                extracted.symbols.extend(output.symbols);
                extracted.calls.extend(output.calls);
                extracted.ownership.extend(output.ownership);
                extracted.snippets.extend(output.snippets);
                extracted.derives.extend(output.derives);
                extracted.derive_origins.extend(output.derive_origins);
                extracted.custom_drop.extend(output.custom_drop);
                extracted.custom_drop_types.extend(output.custom_drop_types);
                extracted.owned_patterns.extend(output.owned_patterns);
                extracted.events.extend(output.events);
                extracted.macro_origins.extend(output.macro_origins);
                extracted.async_functions.extend(output.async_functions);
            }
            Err(error) => {
                if contains_non_inert_attribute_tokens(content) {
                    coverage.fallback_parsed_files += 1;
                    coverage.partial_files.push(source.relative_path.clone());
                    coverage.limitations.push(format!(
                        "{} contains proc-macro input that syn cannot parse as ordinary Rust; the file is present in the snapshot but lexical symbols and edges from it are unavailable ({error})",
                        source.relative_path
                    ));
                } else {
                    coverage.failed_files += 1;
                    source_errors.push(format!(
                        "{} could not be parsed by syn: {error}",
                        source.relative_path
                    ));
                }
            }
        }
    }
    if !source_errors.is_empty() {
        return Err(format!(
            "refusing to publish an incomplete Rust semantic generation for profile '{}': {}",
            profile.name,
            source_errors.join("; ")
        ));
    }

    for type_name in std::mem::take(&mut extracted.custom_drop_types) {
        let candidates = extracted
            .symbols
            .iter()
            .filter(|symbol| {
                is_rust_type_symbol(symbol)
                    && (symbol.qualified_name == type_name
                        || symbol.qualified_name.ends_with(&format!("::{type_name}")))
            })
            .collect::<Vec<_>>();
        if candidates.len() == 1 {
            extracted
                .custom_drop
                .insert(candidates[0].symbol_id.clone());
        } else {
            coverage.limitations.push(format!(
                "could not uniquely associate custom Drop impl for {type_name}"
            ));
        }
    }
    let profile_context = json!({
        "name": profile.name,
        "features": profile.features,
        "all_features": profile.all_features,
        "no_default_features": profile.no_default_features,
        "target": profile.target,
        "cfgs": profile.cfgs,
    });
    for symbol in &mut extracted.symbols {
        symbol.cfg_context = json!({
            "profile": profile_context,
            "source_attributes": symbol.cfg_context["attributes"].clone(),
        });
    }

    let trusted = request.execution_mode == "trusted";
    let (scip_index, expanded_units, compiler_tool_signature) = if trusted {
        let index = match scip::run_rust_analyzer(
            &global.rust_analyzer_binary,
            project_root,
            profile,
            Duration::from_secs(global.timeout_secs),
            global.max_output_bytes,
            cancel,
        )
        .await
        {
            Ok(index) => index,
            Err(error) => {
                return Err(format!(
                    "trusted Rust analysis requires compiler-resolved SCIP facts for profile '{}': {error}",
                    profile.name
                ));
            }
        };
        let expansion = super::rust_expand::run_cargo_expand(
            &global.cargo_binary,
            &global.cargo_expand_binary,
            project_root,
            profile,
            Duration::from_secs(global.timeout_secs),
            global.max_output_bytes,
            cancel,
        )
        .await
        .map_err(|error| {
            format!(
                "trusted Rust analysis requires compiler-expanded source facts for profile '{}': {error}",
                profile.name
            )
        })?;
        coverage.compiler_sidecar = "rust-analyzer-scip+cargo-expand".to_string();
        let rust_analyzer = [index.tool_name.as_str(), index.tool_version.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        (
            Some(index),
            expansion.units,
            format!("{}+{}", rust_analyzer, expansion.tool_version),
        )
    } else {
        coverage.compiler_sidecar = "disabled_safe_mode".to_string();
        coverage.limitations.push(
            "safe mode does not execute Cargo/rust-analyzer/cargo-expand; trait dispatch, indirect function pointers without a local binding, macro-expanded definition identities, generated field ownership, and compiler enablement of cfg/feature variants are reported as unresolved, while each source cfg variant keeps a distinct identity/context and lexical closures/function pointers plus modeled async lowering retain explicit provenance".to_string(),
        );
        (None, Vec::new(), "safe-source-only".to_string())
    };

    let mut edges = resolve_rust_edges(&mut extracted, scip_index.as_ref(), &mut coverage);
    if scip_index.is_some() {
        retain_compiler_enabled_profile(&mut extracted, &mut edges);
        merge_expanded_ownership(&mut extracted, &expanded_units, &mut coverage)?;
    }
    materialize_rust_generated_facts(&mut extracted, &mut edges);
    reconcile_symbol_id_collisions(&mut extracted, &mut coverage)?;
    edges.extend(resolve_ownership_edges(
        &extracted,
        project_config,
        &mut coverage,
    ));
    attach_edge_context(&extracted.symbols, &mut edges);
    reconcile_edge_fingerprint_collisions(&mut edges, &mut coverage)?;
    let mut findings = analyze_rust(&extracted, &edges, project_config);
    findings.extend(generated_provenance_findings(&extracted));
    coverage.symbols = extracted.symbols.len();
    coverage.partial_files.sort();
    coverage.partial_files.dedup();
    coverage.limitations.sort();
    coverage.limitations.dedup();
    let semantic_fact_signature = serde_json::to_string(&(
        extracted
            .symbols
            .iter()
            .map(|symbol| {
                (
                    &symbol.symbol_id,
                    &symbol.kind,
                    &symbol.cfg_context,
                    &symbol.generated_origin,
                    &symbol.signature,
                )
            })
            .collect::<Vec<_>>(),
        edges
            .iter()
            .map(|edge| {
                (
                    &edge.fingerprint,
                    &edge.resolution_status,
                    &edge.cfg_context,
                    &edge.generated_origin,
                )
            })
            .collect::<Vec<_>>(),
    ))
    .unwrap_or_default();
    let source_fingerprint = stable_id(
        "snapshot",
        &format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}",
            request.project,
            profile.name,
            request.execution_mode,
            source_fingerprint_parts.join("\n"),
            serde_json::to_string(profile).unwrap_or_default(),
            serde_json::to_string(project_config).unwrap_or_default(),
            semantic_fact_signature
        ),
    );
    Ok(SnapshotBundle {
        language: "rust".to_string(),
        profile_name: profile.name.clone(),
        source_fingerprint,
        analyzer_signature: format!(
            "pgmcp-semantic-v1+syn{}+{}+{}",
            env!("CARGO_PKG_VERSION"),
            coverage.compiler_sidecar,
            compiler_tool_signature
        ),
        execution_mode: request.execution_mode.clone(),
        capabilities: CAPABILITIES.iter().map(|v| (*v).to_string()).collect(),
        coverage,
        symbols: extracted.symbols,
        edges,
        findings,
    })
}

fn retain_compiler_enabled_profile(extracted: &mut ExtractedRust, edges: &mut Vec<SemanticEdge>) {
    let mut enabled = extracted
        .symbols
        .iter()
        .filter(|symbol| {
            symbol.evidence["scip_identity"].as_bool().unwrap_or(false)
                || is_macro_generated_symbol(symbol)
        })
        .map(|symbol| symbol.symbol_id.clone())
        .collect::<HashSet<_>>();
    loop {
        let inherited = extracted
            .symbols
            .iter()
            .filter(|symbol| symbol.kind == "closure")
            .filter_map(|symbol| {
                symbol.evidence["parent_symbol_id"]
                    .as_str()
                    .filter(|parent| enabled.contains(*parent))
                    .map(|_| symbol.symbol_id.clone())
            })
            .collect::<Vec<_>>();
        let previous = enabled.len();
        enabled.extend(inherited);
        if enabled.len() == previous {
            break;
        }
    }
    extracted
        .symbols
        .retain(|symbol| enabled.contains(&symbol.symbol_id));
    extracted
        .calls
        .retain(|call| enabled.contains(&call.source));
    extracted
        .ownership
        .retain(|ownership| enabled.contains(&ownership.source));
    extracted
        .events
        .retain(|event| enabled.contains(&event.symbol_id));
    extracted
        .snippets
        .retain(|symbol_id, _| enabled.contains(symbol_id));
    extracted
        .derives
        .retain(|symbol_id, _| enabled.contains(symbol_id));
    extracted
        .derive_origins
        .retain(|symbol_id, _| enabled.contains(symbol_id));
    extracted
        .custom_drop
        .retain(|symbol_id| enabled.contains(symbol_id));
    extracted
        .async_functions
        .retain(|symbol_id| enabled.contains(symbol_id));
    extracted.owned_patterns.retain(|pattern| {
        pattern
            .source_symbol_id
            .as_ref()
            .is_some_and(|symbol_id| enabled.contains(symbol_id))
    });
    edges.retain(|edge| {
        enabled.contains(&edge.source_symbol_id)
            && edge
                .target_symbol_id
                .as_ref()
                .is_none_or(|target| enabled.contains(target))
    });
}

fn attach_edge_context(symbols: &[SemanticSymbol], edges: &mut [SemanticEdge]) {
    let by_id = symbols
        .iter()
        .map(|symbol| (symbol.symbol_id.as_str(), symbol))
        .collect::<HashMap<_, _>>();
    for edge in edges {
        if let Some(source) = by_id.get(edge.source_symbol_id.as_str()) {
            edge.cfg_context = source.cfg_context.clone();
            if edge.generated_origin.is_none() {
                edge.generated_origin = source.generated_origin.clone();
            }
        }
    }
}

fn merge_expanded_ownership(
    extracted: &mut ExtractedRust,
    units: &[super::rust_expand::ExpandedUnit],
    coverage: &mut Coverage,
) -> Result<(), String> {
    let mut existing = extracted
        .ownership
        .iter()
        .map(|ownership| {
            (
                ownership.source.clone(),
                ownership
                    .target
                    .rsplit("::")
                    .next()
                    .unwrap_or(&ownership.target)
                    .to_string(),
                ownership.wrappers.clone(),
                ownership.field_name.clone(),
            )
        })
        .collect::<HashSet<_>>();
    let mut generated_fields = Vec::new();
    let mut generated_ownership = Vec::new();
    let mut generated_occurrences = HashMap::<String, usize>::new();

    for unit in units {
        let file = match syn::parse_file(&unit.source) {
            Ok(file) => file,
            Err(error) => {
                return Err(format!(
                    "compiler expansion {}:{} could not be parsed by syn: {error}",
                    unit.package, unit.target
                ));
            }
        };
        let expanded_path = format!("<cargo-expand:{}:{}>", unit.package, unit.target);
        let mut visitor = RustVisitor::new(-1, &expanded_path, &unit.source);
        visitor.visit_file(&file);
        let expanded = visitor.output;
        let expanded_symbols = expanded
            .symbols
            .iter()
            .map(|symbol| (symbol.symbol_id.as_str(), symbol))
            .collect::<HashMap<_, _>>();
        for ownership in expanded.ownership {
            let Some(expanded_owner) = expanded_symbols.get(ownership.source.as_str()) else {
                continue;
            };
            let owner_candidates = extracted
                .symbols
                .iter()
                .filter(|symbol| is_rust_type_symbol(symbol))
                .filter(|symbol| {
                    symbol.name == expanded_owner.name
                        && (symbol.qualified_name == expanded_owner.qualified_name
                            || symbol
                                .qualified_name
                                .ends_with(&format!("::{}", expanded_owner.qualified_name))
                            || expanded_owner
                                .qualified_name
                                .ends_with(&format!("::{}", symbol.qualified_name))
                            || symbol.generated_origin.is_some())
                })
                .collect::<Vec<_>>();
            if owner_candidates.len() != 1 {
                coverage.limitations.push(format!(
                    "expanded owner {} in {}:{} mapped to {} source symbols",
                    expanded_owner.qualified_name,
                    unit.package,
                    unit.target,
                    owner_candidates.len()
                ));
                continue;
            }
            let owner = owner_candidates[0];
            let target_name = ownership
                .target
                .rsplit("::")
                .next()
                .unwrap_or(&ownership.target);
            let target_candidates = extracted
                .symbols
                .iter()
                .filter(|symbol| is_rust_type_symbol(symbol))
                .filter(|symbol| symbol.name == target_name)
                .collect::<Vec<_>>();
            let target_hint =
                (target_candidates.len() == 1).then(|| target_candidates[0].symbol_id.clone());
            let key = (
                owner.symbol_id.clone(),
                target_name.to_string(),
                ownership.wrappers.clone(),
                ownership.field_name.clone(),
            );
            if !existing.insert(key) {
                continue;
            }
            let origin = owner.generated_origin.clone().or_else(|| {
                owner.evidence["attribute_generators"]
                    .as_array()
                    .and_then(|generators| generators.first())
                    .and_then(|generator| {
                        let name = generator["name"].as_str()?;
                        let source = generator["source"].clone();
                        Some(json!({
                            "kind":"attribute_macro_expansion",
                            "generator":name,
                            "source":source,
                            "source_of_truth":"attribute macro invocation"
                        }))
                    })
            });
            let Some(mut origin) = origin else {
                // If neither SCIP nor a source attribute identifies a
                // generator, persisting an expanded-only edge would lose the
                // required source-of-truth mapping. Report the limitation
                // instead of manufacturing provenance.
                coverage.limitations.push(format!(
                    "expanded field {} on {} had no unique source generator",
                    ownership.field_name.as_deref().unwrap_or("<unnamed>"),
                    owner.qualified_name
                ));
                continue;
            };
            origin["expanded_unit"] = json!({"package":unit.package,"target":unit.target});
            let source_span = serde_json::from_value::<SourceSpan>(origin["source"].clone())
                .ok()
                .or_else(|| owner.definition_span.clone())
                .unwrap_or_else(|| ownership.span.clone());
            let occurrence_key = format!(
                "{}\0{}\0{}\0{:?}",
                owner.symbol_id,
                ownership.field_name.as_deref().unwrap_or("field"),
                ownership.target,
                ownership.wrappers
            );
            let occurrence = generated_occurrences
                .entry(occurrence_key.clone())
                .or_default();
            let field_id = stable_id("rust-generated", &format!("{occurrence_key}\0{occurrence}"));
            *occurrence += 1;
            let field_name = ownership
                .field_name
                .clone()
                .unwrap_or_else(|| format!("field#{occurrence}"));
            generated_fields.push(SemanticSymbol {
                symbol_id: field_id,
                parser_symbol_id: None,
                file_id: owner.file_id,
                language: "rust".to_string(),
                name: field_name.clone(),
                qualified_name: format!("{}::{}", owner.qualified_name, field_name),
                kind: "generated_field".to_string(),
                relative_path: owner.relative_path.clone(),
                definition_span: Some(source_span.clone()),
                cfg_context: owner.cfg_context.clone(),
                generated_origin: Some(origin.clone()),
                signature: Some(ownership.target.clone()),
                evidence: json!({
                    "engine":"cargo-expand+rust-analyzer-scip",
                    "owner_symbol_id":owner.symbol_id,
                    "ownership_target":ownership.target,
                    "wrappers":ownership.wrappers
                }),
            });
            generated_ownership.push(PendingOwnership {
                source: owner.symbol_id.clone(),
                target: ownership.target,
                target_symbol_hint: target_hint,
                wrappers: ownership.wrappers,
                field_name: ownership.field_name,
                span: source_span,
                generated_origin: Some(origin),
            });
        }
    }
    extracted.symbols.extend(generated_fields);
    extracted.ownership.extend(generated_ownership);
    Ok(())
}

fn materialize_rust_generated_facts(extracted: &mut ExtractedRust, edges: &mut Vec<SemanticEdge>) {
    let originals = extracted
        .symbols
        .iter()
        .map(|symbol| (symbol.symbol_id.clone(), symbol.clone()))
        .collect::<HashMap<_, _>>();
    let source_calls = edges
        .iter()
        .filter(|edge| edge.edge_kind == "call")
        .cloned()
        .collect::<Vec<_>>();
    let mut generated_symbols = Vec::new();
    let mut generated_edges = Vec::new();

    for source_id in extracted.async_functions.clone() {
        let Some(source) = originals.get(&source_id) else {
            continue;
        };
        let generated_id = stable_id("rust-generated", &format!("{source_id}\0async-poll"));
        let origin = json!({
            "kind": "async_lowering",
            "generator": "async fn",
            "source": source.definition_span,
            "source_of_truth": "async function declaration"
        });
        generated_symbols.push(SemanticSymbol {
            symbol_id: generated_id.clone(),
            parser_symbol_id: None,
            file_id: source.file_id,
            language: "rust".to_string(),
            name: "poll".to_string(),
            qualified_name: format!("{}::{{async_state_machine}}::poll", source.qualified_name),
            kind: "generated_async_poll".to_string(),
            relative_path: source.relative_path.clone(),
            definition_span: source.definition_span.clone(),
            cfg_context: source.cfg_context.clone(),
            generated_origin: Some(origin.clone()),
            signature: None,
            evidence: json!({"engine":"rust-lowering-model","logical_source_symbol":source_id}),
        });
        generated_edges.push(edge(
            &source_id,
            Some(generated_id.clone()),
            Some("compiler-generated Future::poll state machine".to_string()),
            "lowers_to",
            source.definition_span.clone(),
            Some("compiler_generated"),
            "generated_exact",
            1.0,
            origin.clone(),
        ));
        for call in source_calls
            .iter()
            .filter(|call| call.source_symbol_id == source_id)
        {
            generated_edges.push(edge(
                &generated_id,
                call.target_symbol_id.clone(),
                call.target_display.clone(),
                "call",
                call.call_site_span.clone(),
                Some("async_poll_body"),
                &call.resolution_status,
                call.confidence,
                json!({
                    "origin":"async lowering",
                    "logical_call_fingerprint":call.fingerprint,
                    "source_of_truth":"async function body"
                }),
            ));
        }
    }

    for (type_id, source) in originals
        .iter()
        .filter(|(_, symbol)| is_rust_type_symbol(symbol))
    {
        let mut operations = vec![(
            "Drop".to_string(),
            "drop_glue".to_string(),
            source.definition_span.clone(),
            None,
        )];
        for (derive, span) in extracted.derive_origins.get(type_id).into_iter().flatten() {
            for (operation, method) in generated_operations_for_derive(derive) {
                operations.push((
                    operation.to_string(),
                    method.to_string(),
                    Some(span.clone()),
                    Some(format!("derive({derive})")),
                ));
            }
        }
        operations.sort_by(|left, right| {
            (left.0.as_str(), left.1.as_str()).cmp(&(right.0.as_str(), right.1.as_str()))
        });
        operations.dedup_by(|left, right| left.0 == right.0 && left.1 == right.1);
        for (operation, method, repair_span, declared_generator) in operations {
            let generated_id = stable_id(
                "rust-generated",
                &format!("{type_id}\0{operation}\0{method}"),
            );
            let custom_drop = operation == "Drop" && extracted.custom_drop.contains(type_id);
            let generator = if let Some(generator) = declared_generator {
                generator
            } else if custom_drop {
                "custom Drop impl with compiler field-drop glue".to_string()
            } else if operation == "Drop" {
                "compiler drop glue".to_string()
            } else {
                unreachable!("non-Drop generated operations have a declared source generator")
            };
            let origin = json!({
                "kind": if operation == "Drop" { "drop_glue" } else { "derive" },
                "generator": generator,
                "source": repair_span,
                "source_of_truth": if operation == "Drop" { "type definition" } else { "derive attribute" }
            });
            generated_symbols.push(SemanticSymbol {
                symbol_id: generated_id.clone(),
                parser_symbol_id: None,
                file_id: source.file_id,
                language: "rust".to_string(),
                name: method.clone(),
                qualified_name: format!("<{} as {operation}>::{method}", source.qualified_name),
                kind: "generated_operation".to_string(),
                relative_path: source.relative_path.clone(),
                definition_span: repair_span.clone(),
                cfg_context: source.cfg_context.clone(),
                generated_origin: Some(origin.clone()),
                signature: None,
                evidence: json!({
                    "engine":"rust-generated-operation-model",
                    "operation":operation,
                    "owner_symbol_id":type_id,
                    "custom_drop":custom_drop
                }),
            });
            generated_edges.push(edge(
                type_id,
                Some(generated_id),
                Some(format!("{operation}::{method}")),
                "generates_operation",
                repair_span,
                Some("compiler_generated"),
                "generated_exact",
                1.0,
                origin,
            ));
        }
    }

    extracted.symbols.extend(generated_symbols);
    edges.extend(generated_edges);
}

fn generated_operations_for_derive(derive: &str) -> &'static [(&'static str, &'static str)] {
    match derive.rsplit("::").next().unwrap_or(derive) {
        "Clone" => &[("Clone", "clone")],
        "Debug" => &[("Debug", "fmt")],
        // `Eq` is a marker trait. Recursive field comparison is emitted by
        // `PartialEq`, whose operation is reported under the requested `Eq`
        // risk family rather than inventing a traversal that never executes.
        "Eq" => &[],
        "PartialEq" => &[("Eq", "eq")],
        "Hash" => &[("Hash", "hash")],
        "Serialize" => &[("serde::Serialize", "serialize")],
        "Deserialize" => &[("serde::Deserialize", "deserialize")],
        "Encode" => &[("bincode::Encode", "encode")],
        "Decode" | "BorrowDecode" => &[("bincode::Decode", "decode")],
        "Message" | "Oneof" | "Enumeration" => &[
            ("protobuf", "encode"),
            ("protobuf", "encoded_len"),
            ("protobuf", "merge"),
        ],
        _ => &[],
    }
}

fn resolve_rust_edges(
    extracted: &mut ExtractedRust,
    scip: Option<&scip::ScipIndex>,
    coverage: &mut Coverage,
) -> Vec<SemanticEdge> {
    let mut remap = HashMap::<String, String>::new();
    let mut scip_identity = HashMap::<String, String>::new();
    let mut scip_definitions = HashMap::<String, String>::new();
    let mut generated_definitions = Vec::<SemanticSymbol>::new();
    if let Some(index) = scip {
        for doc in &index.documents {
            let symbol_info = doc
                .symbols
                .iter()
                .map(|symbol| (symbol.symbol.as_str(), symbol))
                .collect::<HashMap<_, _>>();
            for occurrence in doc.occurrences.iter().filter(|o| o.is_definition()) {
                let Some((line, column)) = occurrence.start() else {
                    continue;
                };
                let display = symbol_info
                    .get(occurrence.symbol.as_str())
                    .map(|s| s.display_name.as_str())
                    .unwrap_or("");
                if let Some(symbol) = extracted
                    .symbols
                    .iter()
                    .filter(|symbol| {
                        symbol.relative_path.as_ref().is_some_and(|path| {
                            path == &doc.relative_path || doc.relative_path.ends_with(path)
                        }) && symbol.definition_span.as_ref().is_some_and(|span| {
                            span.contains(line + 1, column)
                                && (display.is_empty() || symbol.name == display)
                        })
                    })
                    .min_by_key(|symbol| {
                        symbol.definition_span.as_ref().map_or(u64::MAX, |span| {
                            u64::from(span.end_line - span.start_line) * 1_000_000
                                + u64::from(span.end_column.saturating_sub(span.start_column))
                        })
                    })
                {
                    let id = stable_id("scip", &occurrence.symbol);
                    remap.insert(symbol.symbol_id.clone(), id.clone());
                    scip_identity.insert(symbol.symbol_id.clone(), occurrence.symbol.clone());
                    scip_definitions.insert(occurrence.symbol.clone(), id);
                } else if let Some((macro_name, macro_span)) = extracted
                    .macro_origins
                    .iter()
                    .filter(|(_, span)| {
                        (span.file == doc.relative_path || doc.relative_path.ends_with(&span.file))
                            && span.contains(line + 1, column)
                    })
                    .min_by_key(|(_, span)| {
                        u64::from(span.end_line - span.start_line) * 1_000_000
                            + u64::from(span.end_column.saturating_sub(span.start_column))
                    })
                {
                    let id = stable_id("scip", &occurrence.symbol);
                    scip_definitions.insert(occurrence.symbol.clone(), id.clone());
                    generated_definitions.push(SemanticSymbol {
                        symbol_id: id,
                        parser_symbol_id: None,
                        file_id: extracted
                            .symbols
                            .iter()
                            .find(|symbol| {
                                symbol.relative_path.as_deref() == Some(&macro_span.file)
                            })
                            .and_then(|symbol| symbol.file_id),
                        language: "rust".to_string(),
                        name: if display.is_empty() {
                            occurrence.symbol.clone()
                        } else {
                            display.to_string()
                        },
                        qualified_name: occurrence.symbol.clone(),
                        kind: scip_generated_kind(
                            symbol_info
                                .get(occurrence.symbol.as_str())
                                .map(|symbol| symbol.kind)
                                .unwrap_or_default(),
                        )
                        .to_string(),
                        relative_path: Some(macro_span.file.clone()),
                        definition_span: Some(scip_occurrence_span(
                            &doc.relative_path,
                            &occurrence.range,
                        )),
                        cfg_context: extracted
                            .symbols
                            .iter()
                            .find(|symbol| {
                                symbol.relative_path.as_deref() == Some(&macro_span.file)
                            })
                            .map(|symbol| symbol.cfg_context.clone())
                            .unwrap_or_else(|| json!({})),
                        generated_origin: Some(json!({
                            "kind": "macro_invocation",
                            "generator": macro_name,
                            "source": macro_span,
                            "source_of_truth": "macro invocation"
                        })),
                        signature: None,
                        evidence: json!({
                            "engine": "rust-analyzer-scip",
                            "compiler_qualified_name": occurrence.symbol,
                            "scip_kind":symbol_info.get(occurrence.symbol.as_str()).map(|symbol|symbol.kind),
                            "generated": true
                        }),
                    });
                }
            }
        }
        for symbol in &mut extracted.symbols {
            if let Some(id) = remap.get(&symbol.symbol_id) {
                symbol.evidence["scip_identity"] = json!(true);
                symbol.evidence["compiler_qualified_name"] =
                    json!(scip_identity.get(&symbol.symbol_id));
                symbol.evidence["lexical_symbol_id"] = json!(symbol.symbol_id);
                symbol.symbol_id = id.clone();
            }
        }
        remap_extracted(extracted, &remap);
        for symbol in generated_definitions {
            if !extracted
                .symbols
                .iter()
                .any(|existing| existing.symbol_id == symbol.symbol_id)
            {
                extracted.symbols.push(symbol);
            }
        }
    }

    let by_name = extracted.symbols.iter().fold(
        HashMap::<String, Vec<&SemanticSymbol>>::new(),
        |mut out, symbol| {
            out.entry(symbol.name.clone()).or_default().push(symbol);
            out
        },
    );
    let mut edges = Vec::new();
    let mut exact_sites = HashSet::<(String, u32, u32)>::new();
    if let Some(index) = scip {
        for doc in &index.documents {
            for occurrence in doc
                .occurrences
                .iter()
                .filter(|occurrence| !occurrence.is_definition())
            {
                let Some(target_id) = scip_definitions.get(&occurrence.symbol) else {
                    continue;
                };
                let Some((line0, column)) = occurrence.start() else {
                    continue;
                };
                let line = line0 + 1;
                let Some(call) = extracted.calls.iter().find(|call| {
                    (call.callee_span.file == doc.relative_path
                        || doc.relative_path.ends_with(&call.callee_span.file))
                        && call.callee_span.contains(line, column)
                }) else {
                    continue;
                };
                exact_sites.insert((call.source.clone(), line, column));
                edges.push(edge(
                    &call.source,
                    Some(target_id.clone()),
                    Some(occurrence.symbol.clone()),
                    "call",
                    Some(call.span.clone()),
                    Some("compiler_resolved"),
                    "exact_scip",
                    1.0,
                    json!({"engine": "rust-analyzer-scip", "profile_aware": true}),
                ));
            }
        }
    }

    for call in &extracted.calls {
        // If SCIP resolved any reference on the same call expression, its edge
        // supersedes the lexical fallback.
        if exact_sites.iter().any(|(source, line, column)| {
            source == &call.source && call.callee_span.contains(*line, *column)
        }) {
            continue;
        }
        let source_symbol = extracted
            .symbols
            .iter()
            .find(|s| s.symbol_id == call.source);
        let owner = source_symbol.and_then(|s| s.qualified_name.rsplit_once("::").map(|p| p.0));
        let target_name = call.target.rsplit("::").next().unwrap_or(&call.target);
        let candidates = by_name.get(target_name).cloned().unwrap_or_default();
        let target = if let Some(hint) = &call.target_symbol_hint {
            extracted
                .symbols
                .iter()
                .find(|symbol| &symbol.symbol_id == hint)
        } else if call.dispatch == "self_method" {
            candidates
                .iter()
                .find(|candidate| {
                    owner.is_some_and(|owner| candidate.qualified_name.starts_with(owner))
                })
                .copied()
        } else if call.dispatch == "method" && candidates.len() == 1 {
            // The conservative syn fallback cannot infer the receiver type, but
            // a workspace-unique method definition is still unambiguous. SCIP
            // supersedes this edge whenever compiler resolution is available.
            candidates.first().copied()
        } else if matches!(call.dispatch.as_str(), "absolute_direct" | "qualified_type") {
            // An absolute path names an external-crate root in modern Rust, and
            // a qualified-self call such as `<T>::decode` requires type
            // resolution. Treat both as unresolved when SCIP is unavailable;
            // matching only the leaf name can otherwise turn a wrapper with the
            // same name into a fabricated self-cycle.
            None
        } else if call.dispatch == "direct" && call.target.contains("::") {
            let qualified_target = call
                .target
                .strip_prefix("Self::")
                .and_then(|method| owner.map(|owner| format!("{owner}::{method}")))
                .unwrap_or_else(|| call.target.clone());
            candidates
                .iter()
                .find(|candidate| candidate.qualified_name.ends_with(&qualified_target))
                .copied()
        } else if call.dispatch == "direct" {
            // Bare function syntax does not search inherent or trait methods.
            // In an impl, `walk(value)` can call a same-named free helper, while
            // recursive method syntax must be `self.walk(...)`, `Self::walk(...)`,
            // or an explicit type-qualified path.
            let free_candidates = candidates
                .iter()
                .filter(|candidate| !matches!(candidate.kind.as_str(), "method" | "trait_method"))
                .copied()
                .collect::<Vec<_>>();
            let lexical_owner = source_symbol.and_then(|symbol| {
                let owner = symbol.qualified_name.rsplit_once("::").map(|pair| pair.0);
                if matches!(symbol.kind.as_str(), "method" | "trait_method") {
                    owner.and_then(|owner| owner.rsplit_once("::").map(|pair| pair.0))
                } else {
                    owner
                }
            });
            let scoped_name = lexical_owner
                .map(|owner| format!("{owner}::{}", call.target))
                .unwrap_or_else(|| call.target.clone());
            let scoped = free_candidates
                .iter()
                .filter(|candidate| candidate.qualified_name == scoped_name)
                .copied()
                .collect::<Vec<_>>();
            if scoped.len() == 1 {
                Some(scoped[0])
            } else if free_candidates.len() == 1 {
                free_candidates.first().copied()
            } else {
                None
            }
        } else if matches!(
            call.dispatch.as_str(),
            "function_pointer" | "macro_argument"
        ) {
            let scoped_name = owner
                .map(|owner| format!("{owner}::{}", call.target))
                .unwrap_or_else(|| call.target.clone());
            let scoped = candidates
                .iter()
                .filter(|candidate| candidate.qualified_name == scoped_name)
                .copied()
                .collect::<Vec<_>>();
            if scoped.len() == 1 {
                Some(scoped[0])
            } else if candidates.len() == 1 {
                candidates.first().copied()
            } else {
                None
            }
        } else {
            None
        };
        // A workspace-unique method name is useful lexical evidence only when
        // it does not point back to the caller through a different receiver.
        // Without compiler receiver typing, `other.run()` must not become an
        // exact self-cycle merely because the caller is the only indexed
        // `run` definition. Explicit `self.run()` uses the self_method branch
        // above and remains exactly resolvable.
        let target = target.filter(|candidate| {
            call.dispatch != "method"
                || candidate.symbol_id != call.source
                || source_symbol.is_some_and(|source| {
                    call.receiver.as_deref().is_some_and(|receiver| {
                        receiver_is_proven_same_type(extracted, source, receiver)
                    })
                })
        });
        let (target_id, status, confidence) = match target {
            Some(target) if target.symbol_id == call.source => {
                (Some(target.symbol_id.clone()), "exact_self", 1.0)
            }
            Some(target) if call.target_symbol_hint.is_some() => {
                (Some(target.symbol_id.clone()), "exact_closure_binding", 1.0)
            }
            Some(target) => (Some(target.symbol_id.clone()), "lexically_unique", 0.9),
            None => (None, "unresolved", 0.0),
        };
        if target_id.is_some() {
            coverage.resolved_edges += 1;
        } else {
            coverage.unresolved_edges += 1;
        }
        edges.push(edge(
            &call.source,
            target_id,
            Some(call.target.clone()),
            "call",
            Some(call.span.clone()),
            Some(&call.dispatch),
            status,
            confidence,
            json!({"engine": "syn", "stale_edge": false}),
        ));
    }
    coverage.resolved_edges += edges
        .iter()
        .filter(|edge| edge.resolution_status == "exact_scip")
        .count();
    edges
}

fn scip_occurrence_span(file: &str, range: &[u32]) -> SourceSpan {
    let start_line = range.first().copied().unwrap_or_default() + 1;
    let start_column = range.get(1).copied().unwrap_or_default();
    let (end_line, end_column) = if range.len() >= 4 {
        (range[2] + 1, range[3])
    } else {
        (start_line, range.get(2).copied().unwrap_or(start_column))
    };
    SourceSpan {
        file: file.to_string(),
        start_line,
        start_column,
        end_line,
        end_column,
    }
}

fn remap_extracted(extracted: &mut ExtractedRust, remap: &HashMap<String, String>) {
    for call in &mut extracted.calls {
        if let Some(id) = remap.get(&call.source) {
            call.source = id.clone();
        }
        if let Some(target) = call.target_symbol_hint.as_mut()
            && let Some(id) = remap.get(target)
        {
            *target = id.clone();
        }
    }
    for ownership in &mut extracted.ownership {
        if let Some(id) = remap.get(&ownership.source) {
            ownership.source = id.clone();
        }
        if let Some(target) = ownership.target_symbol_hint.as_mut()
            && let Some(id) = remap.get(target)
        {
            *target = id.clone();
        }
    }
    extracted.snippets = std::mem::take(&mut extracted.snippets)
        .into_iter()
        .map(|(id, value)| (remap.get(&id).cloned().unwrap_or(id), value))
        .collect();
    extracted.derives = std::mem::take(&mut extracted.derives)
        .into_iter()
        .map(|(id, value)| (remap.get(&id).cloned().unwrap_or(id), value))
        .collect();
    extracted.derive_origins = std::mem::take(&mut extracted.derive_origins)
        .into_iter()
        .map(|(id, value)| (remap.get(&id).cloned().unwrap_or(id), value))
        .collect();
    extracted.custom_drop = std::mem::take(&mut extracted.custom_drop)
        .into_iter()
        .map(|id| remap.get(&id).cloned().unwrap_or(id))
        .collect();
    for pattern in &mut extracted.owned_patterns {
        if let Some(source) = pattern.source_symbol_id.as_mut()
            && let Some(id) = remap.get(source)
        {
            *source = id.clone();
        }
    }
    for event in &mut extracted.events {
        if let Some(id) = remap.get(&event.symbol_id) {
            event.symbol_id = id.clone();
        }
    }
    extracted.async_functions = std::mem::take(&mut extracted.async_functions)
        .into_iter()
        .map(|id| remap.get(&id).cloned().unwrap_or(id))
        .collect();
    for symbol in &mut extracted.symbols {
        if let Some(parent) = symbol.evidence["parent_symbol_id"].as_str()
            && let Some(id) = remap.get(parent)
        {
            symbol.evidence["parent_symbol_id"] = json!(id);
        }
    }
}

/// Collapse two lexical views of the same compiler definition, but reject any
/// genuinely conflicting identity before it can surface as a database primary
/// key violation. The SCIP remap is intentionally many-to-one: macro-expanded
/// or cfg-sensitive lexical symbols can resolve to one compiler definition.
fn reconcile_symbol_id_collisions(
    extracted: &mut ExtractedRust,
    coverage: &mut Coverage,
) -> Result<(), String> {
    let mut positions = HashMap::<String, usize>::new();
    let mut unique = Vec::<SemanticSymbol>::with_capacity(extracted.symbols.len());
    let mut merged = 0usize;
    for symbol in std::mem::take(&mut extracted.symbols) {
        let Some(position) = positions.get(&symbol.symbol_id).copied() else {
            positions.insert(symbol.symbol_id.clone(), unique.len());
            unique.push(symbol);
            continue;
        };
        let first = &unique[position];
        let same_compiler_identity = first.evidence["scip_identity"] == json!(true)
            && symbol.evidence["scip_identity"] == json!(true)
            && first.evidence["compiler_qualified_name"]
                == symbol.evidence["compiler_qualified_name"];
        let same_definition = first.language == symbol.language
            && first.name == symbol.name
            && first.qualified_name == symbol.qualified_name
            && first.kind == symbol.kind
            && first.relative_path == symbol.relative_path
            && first.definition_span == symbol.definition_span
            && first.generated_origin == symbol.generated_origin
            && first.signature == symbol.signature;
        if same_compiler_identity || same_definition {
            merged += 1;
            continue;
        }
        return Err(format!(
            "semantic symbol identity collision for {} between {} ({:?}) and {} ({:?}); refusing persistence",
            symbol.symbol_id,
            first.qualified_name,
            first.definition_span,
            symbol.qualified_name,
            symbol.definition_span
        ));
    }
    extracted.symbols = unique;
    if merged > 0 {
        coverage.limitations.push(format!(
            "merged {merged} duplicate lexical symbol view(s) that resolved to the same semantic definition"
        ));
    }
    Ok(())
}

fn reconcile_edge_fingerprint_collisions(
    edges: &mut Vec<SemanticEdge>,
    coverage: &mut Coverage,
) -> Result<(), String> {
    let mut positions = HashMap::<String, usize>::new();
    let mut unique = Vec::<SemanticEdge>::with_capacity(edges.len());
    let mut merged = 0usize;
    for mut edge in std::mem::take(edges) {
        // Resolution and source context can add provenance after construction.
        // Recompute the content address only once every persisted field is final.
        edge.fingerprint = semantic_edge_fingerprint(&edge);
        let Some(position) = positions.get(&edge.fingerprint).copied() else {
            positions.insert(edge.fingerprint.clone(), unique.len());
            unique.push(edge);
            continue;
        };
        if serde_json::to_value(&unique[position]).ok() == serde_json::to_value(&edge).ok() {
            merged += 1;
            continue;
        }
        return Err(format!(
            "semantic edge fingerprint collision for {} ({} -> {:?}); refusing persistence",
            edge.fingerprint, edge.source_symbol_id, edge.target_symbol_id
        ));
    }
    *edges = unique;
    if merged > 0 {
        coverage.limitations.push(format!(
            "merged {merged} duplicate semantic edge(s) produced by equivalent compiler definitions"
        ));
    }
    Ok(())
}

fn resolve_ownership_edges(
    extracted: &ExtractedRust,
    project_config: &ProjectAnalysisOverride,
    coverage: &mut Coverage,
) -> Vec<SemanticEdge> {
    let type_by_name = extracted.symbols.iter().fold(
        HashMap::<String, Vec<&SemanticSymbol>>::new(),
        |mut out, symbol| {
            if is_rust_type_symbol(symbol) {
                out.entry(symbol.name.clone()).or_default().push(symbol);
            }
            out
        },
    );
    extracted
        .ownership
        .iter()
        .map(|pending| {
            let target_name = pending
                .target
                .rsplit("::")
                .next()
                .unwrap_or(&pending.target);
            let candidates = type_by_name.get(target_name).cloned().unwrap_or_default();
            let target = pending
                .target_symbol_hint
                .as_ref()
                .and_then(|hint| {
                    extracted
                        .symbols
                        .iter()
                        .find(|symbol| &symbol.symbol_id == hint)
                })
                .or_else(|| (candidates.len() == 1).then(|| candidates[0]));
            let wrappers = pending.wrappers.clone();
            let wrapper_names = wrappers
                .iter()
                .map(|wrapper| wrapper.rsplit("::").next().unwrap_or(wrapper.as_str()))
                .collect::<Vec<_>>();
            let known_owning = wrapper_names.iter().any(|wrapper| {
                matches!(
                    *wrapper,
                    "Box"
                        | "Vec"
                        | "VecDeque"
                        | "Option"
                        | "Result"
                        | "Arc"
                        | "Rc"
                        | "HashMap"
                        | "BTreeMap"
                        | "HashSet"
                        | "BTreeSet"
                        | "SmallVec"
                        | "Cow"
                        | "ManuallyDrop"
                        | "MaybeUninit"
                )
            });
            let configured_owning = wrappers.iter().any(|wrapper| {
                project_config.owning_wrappers.iter().any(|configured| {
                    configured == wrapper
                        || configured.rsplit("::").next() == wrapper.rsplit("::").next()
                })
            });
            let explicitly_non_owning = wrapper_names.iter().any(|wrapper| {
                matches!(*wrapper, "Weak" | "PhantomData" | "NonNull")
            });
            let owning = !explicitly_non_owning
                && (pending.wrappers.is_empty() || known_owning || configured_owning);
            if !owning && !explicitly_non_owning && !pending.wrappers.is_empty() {
                coverage.limitations.push(format!(
                    "ownership semantics for wrapper chain {} are unknown; configure [analysis].owning_wrappers when it owns its type argument",
                    wrappers.join(" -> ")
                ));
            }
            if target.is_some() {
                coverage.resolved_edges += 1;
            } else {
                coverage.unresolved_edges += 1;
            }
            let mut resolved = edge(
                &pending.source,
                target.map(|target| target.symbol_id.clone()),
                Some(pending.target.clone()),
                if owning { "owns" } else if explicitly_non_owning { "references_type" } else { "ownership_unknown" },
                Some(pending.span.clone()),
                Some("field_type"),
                if pending.target_symbol_hint.is_some() && target.is_some() {
                    "compiler_expansion_exact"
                } else if target.is_some() {
                    "lexically_unique"
                } else {
                    "unresolved"
                },
                if target.is_some() { 0.95 } else { 0.0 },
                json!({
                    "wrappers": wrappers,
                    "field_name":pending.field_name,
                    "operation_traversal": {
                        "Drop": operation_traverses(&wrapper_names, "Drop"),
                        "Clone": operation_traverses(&wrapper_names, "Clone"),
                        "Debug": operation_traverses(&wrapper_names, "Debug"),
                        "Eq": operation_traverses(&wrapper_names, "Eq"),
                        "Hash": operation_traverses(&wrapper_names, "Hash"),
                        "serde": operation_traverses(&wrapper_names, "serde"),
                        "bincode": operation_traverses(&wrapper_names, "bincode"),
                        "protobuf": operation_traverses(&wrapper_names, "protobuf")
                    },
                    "configured_wrapper": configured_owning
                }),
            );
            resolved.generated_origin = pending.generated_origin.clone();
            resolved
        })
        .collect()
}

fn operation_traverses(wrappers: &[&str], operation: &str) -> bool {
    if wrappers
        .iter()
        .any(|wrapper| matches!(*wrapper, "Weak" | "PhantomData" | "NonNull"))
    {
        return false;
    }
    // MaybeUninit suppresses the wrapped value's automatic validity and drop
    // semantics; generated operations cannot safely delegate through it.
    if wrappers.contains(&"MaybeUninit") {
        return false;
    }
    if operation == "Drop" && wrappers.contains(&"ManuallyDrop") {
        return false;
    }
    if operation == "Clone"
        && wrappers
            .iter()
            .any(|wrapper| matches!(*wrapper, "Arc" | "Rc"))
    {
        return false;
    }
    true
}

fn analyze_rust(
    extracted: &ExtractedRust,
    edges: &[SemanticEdge],
    project_config: &ProjectAnalysisOverride,
) -> Vec<AnalysisFinding> {
    let symbols = extracted
        .symbols
        .iter()
        .map(|symbol| (symbol.symbol_id.as_str(), symbol))
        .collect::<HashMap<_, _>>();
    let events_by_symbol = extracted.events.iter().fold(
        HashMap::<&str, Vec<&StaticEvent>>::new(),
        |mut indexed, event| {
            indexed
                .entry(event.symbol_id.as_str())
                .or_default()
                .push(event);
            indexed
        },
    );
    let call_edges = edges
        .iter()
        .filter(|edge| edge.edge_kind == "call" && edge.target_symbol_id.is_some())
        .filter(|edge| edge.confidence >= 0.9)
        .collect::<Vec<_>>();
    let call_sccs = cyclic_components(&symbols, &call_edges);
    let recursive_members = call_sccs
        .iter()
        .flatten()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let mut findings = Vec::new();
    for component in &call_sccs {
        let component_set = component.iter().map(String::as_str).collect::<HashSet<_>>();
        let internal = call_edges
            .iter()
            .filter(|edge| {
                component_set.contains(edge.source_symbol_id.as_str())
                    && edge
                        .target_symbol_id
                        .as_deref()
                        .is_some_and(|target| component_set.contains(target))
            })
            .copied()
            .collect::<Vec<_>>();
        let direct = component.len() == 1;
        let cycle = cycle_edge_witness(component, &internal);
        let witness = cycle
            .iter()
            .map(|edge| {
                json!({
                    "from": symbols.get(edge.source_symbol_id.as_str()).map(|s| &s.qualified_name),
                    "to": edge.target_symbol_id.as_deref().and_then(|id| symbols.get(id)).map(|s| &s.qualified_name),
                    "call_site": edge.call_site_span,
                    "resolution": edge.resolution_status,
                })
            })
            .collect::<Vec<_>>();
        let anchor = component
            .first()
            .and_then(|id| symbols.get(id.as_str()))
            .copied();
        let confidence = internal
            .iter()
            .map(|edge| edge.confidence)
            .fold(1.0_f64, f64::min);
        let compiler_resolved = internal
            .iter()
            .all(|edge| edge.resolution_status == "exact_scip");
        let unresolved_incident_edges = edges
            .iter()
            .filter(|edge| {
                component_set.contains(edge.source_symbol_id.as_str())
                    && edge.target_symbol_id.is_none()
            })
            .map(|edge| {
                json!({
                    "target":edge.target_display,
                    "call_site":edge.call_site_span,
                    "dispatch":edge.dispatch_kind,
                    "resolution":edge.resolution_status
                })
            })
            .collect::<Vec<_>>();
        findings.push(finding(
            "typed_interprocedural_scc",
            anchor.map(|s| s.symbol_id.clone()),
            "high",
            confidence,
            if direct { "Direct recursive call cycle" } else { "Mutually recursive call cycle" },
            if compiler_resolved {
                "Compiler-resolved call edges form a strongly connected component."
            } else {
                "Stable source-definition identities and unambiguous call edges form a strongly connected component; resolution provenance is reported per edge."
            },
            witness.clone(),
            cycle
                .first()
                .and_then(|edge| edge.call_site_span.clone())
                .or_else(|| anchor.and_then(|s| s.definition_span.clone())),
            json!({
                "recursion_kind": if direct { "direct" } else { "mutual" },
                "members": component.iter().filter_map(|id| symbols.get(id.as_str())).map(|s| json!({
                    "symbol_id": s.symbol_id, "qualified_name": s.qualified_name,
                    "definition": s.definition_span,
                    "cfg_context":s.cfg_context,
                    "generated_origin":s.generated_origin
                })).collect::<Vec<_>>(),
                "edges": internal.iter().map(|edge|json!({
                    "fingerprint":edge.fingerprint,
                    "source_symbol_id":edge.source_symbol_id,
                    "target_symbol_id":edge.target_symbol_id,
                    "call_site":edge.call_site_span,
                    "dispatch":edge.dispatch_kind,
                    "resolution":edge.resolution_status,
                    "confidence":edge.confidence
                })).collect::<Vec<_>>(),
                "compiler_resolved":compiler_resolved,
                "unresolved_incident_edges":unresolved_incident_edges,
                "stale_edge_status": false
            }),
        ));

        let measures = cycle
            .iter()
            .map(|edge| recursion_measure(extracted, edge))
            .collect::<Vec<_>>();
        let decreasing =
            !measures.is_empty() && measures.iter().all(|measure| measure["kind"] != "unknown");
        let async_lowered = component
            .iter()
            .any(|member| extracted.async_functions.contains(member));
        let input_controlled = component.iter().any(|member| {
            symbols
                .get(member.as_str())
                .and_then(|symbol| symbol.evidence["parameters"].as_array())
                .is_some_and(|parameters| {
                    parameters
                        .iter()
                        .any(|parameter| !parameter["receiver"].as_bool().unwrap_or(false))
                })
        }) || measures.iter().any(|measure| {
            matches!(
                measure["kind"].as_str(),
                Some(
                    "structural_subvalue_receiver"
                        | "structural_subvalue_argument"
                        | "mutated_collection_shrink"
                )
            )
        });
        let maximum_test_depth =
            maximum_test_depth_for_component(extracted, &call_edges, &component_set);
        let classification = if async_lowered {
            "async_state_machine_depth"
        } else if decreasing {
            "bounded_by_input_not_static"
        } else {
            "unbounded_native_stack_or_unknown_measure"
        };
        findings.push(finding(
            "stack_risk",
            anchor.map(|s| s.symbol_id.clone()),
            if async_lowered { "low" } else if decreasing { "medium" } else { "high" },
            confidence,
            if async_lowered {
                "Recursive async state-machine depth"
            } else if decreasing {
                "Input-controlled recursive native-stack depth"
            } else {
                "Unbounded recursive native-stack traversal"
            },
            if async_lowered {
                "The recursive path is lowered through Future::poll state machines, so it does not consume one native frame per logical step; pending futures and heap state can still grow with input depth."
            } else if decreasing {
                "Every edge in the witness has a syntactically evident decreasing argument or structural-subvalue measure, but the initial input controls native-stack depth."
            } else {
                "At least one edge in the cycle has no proven decreasing measure, so native-stack depth is unbounded or cannot be bounded from the indexed source facts."
            },
            witness,
            cycle
                .first()
                .and_then(|edge| edge.call_site_span.clone())
                .or_else(|| anchor.and_then(|s| s.definition_span.clone())),
            json!({
                "recursion_measures":measures,
                "input_controlled":input_controlled,
                "maximum_known_test_depth": maximum_test_depth,
                "native_stack_growth": !async_lowered,
                "classification": classification,
                "safe_bounded_native_stack": !async_lowered && decreasing && !input_controlled,
                "unbounded_native_stack": !async_lowered && (input_controlled || !decreasing)
            }),
        ));
    }

    let ownership_edges = edges
        .iter()
        .filter(|edge| edge.edge_kind == "owns" && edge.target_symbol_id.is_some())
        .collect::<Vec<_>>();
    for component in cyclic_components(&symbols, &ownership_edges) {
        let anchor = component
            .first()
            .and_then(|id| symbols.get(id.as_str()))
            .copied();
        let component_set = component.iter().map(String::as_str).collect::<HashSet<_>>();
        let internal = ownership_edges
            .iter()
            .filter(|edge| {
                component_set.contains(edge.source_symbol_id.as_str())
                    && edge
                        .target_symbol_id
                        .as_deref()
                        .is_some_and(|target| component_set.contains(target))
            })
            .copied()
            .collect::<Vec<_>>();
        let generated_paths = recursive_generated_operation_paths(
            &component,
            &internal,
            &symbols,
            &extracted.symbols,
        );
        let pattern_hazards = extracted
            .owned_patterns
            .iter()
            .filter(|pattern| {
                let (owner_target, target_name) = pattern
                    .target
                    .rsplit_once("::")
                    .map_or((pattern.target.as_str(), pattern.target.as_str()), |(owner, leaf)| {
                        (owner, leaf)
                    });
                let owner_name = owner_target.rsplit("::").next().unwrap_or(owner_target);
                let candidates = extracted
                    .symbols
                    .iter()
                    .filter(|symbol| {
                        is_rust_type_symbol(symbol)
                            && (symbol.qualified_name == pattern.target
                                || symbol.qualified_name.ends_with(&format!("::{}", pattern.target))
                                || symbol.qualified_name == owner_target
                                || symbol.qualified_name.ends_with(&format!("::{owner_target}"))
                                || symbol.name == target_name
                                || symbol.name == owner_name)
                    })
                    .collect::<Vec<_>>();
                candidates.len() == 1
                    && component_set.contains(candidates[0].symbol_id.as_str())
                    && extracted.ownership.iter().any(|ownership| {
                        ownership.source == candidates[0].symbol_id
                            && ownership.field_name.as_ref().is_some_and(|field| {
                                pattern.moved_fields.iter().any(|moved| moved == field)
                            })
                    })
            })
            .map(|pattern| json!({
                "source_symbol_id":pattern.source_symbol_id,
                "type":pattern.target,
                "pattern_span":pattern.span,
                "by_value_bindings":pattern.by_value_bindings,
                "moved_non_copy_fields":pattern.moved_fields,
                "reason":"moving fields out of this pattern becomes illegal for non-Copy fields when custom Drop is introduced"
            }))
            .collect::<Vec<_>>();
        findings.push(finding(
            "recursive_ownership_drop_glue",
            anchor.map(|s| s.symbol_id.clone()),
            "high",
            0.95,
            "Recursive owning type component",
            "Owning field edges form a cycle, so compiler-generated operations can recursively traverse the native stack.",
            generated_paths.clone(),
            pattern_hazards
                .first()
                .and_then(|hazard| serde_json::from_value(hazard["pattern_span"].clone()).ok())
                .or_else(|| internal.first().and_then(|edge| edge.call_site_span.clone()))
                .or_else(|| anchor.and_then(|s| s.definition_span.clone())),
            json!({
                "members": component.iter().filter_map(|id| symbols.get(id.as_str())).map(|s| json!({
                    "symbol_id":s.symbol_id,
                    "qualified_name":s.qualified_name,
                    "definition":s.definition_span,
                    "cfg_context":s.cfg_context,
                    "generated_origin":s.generated_origin
                })).collect::<Vec<_>>(),
                "generated_operation_paths": generated_paths,
                "owned_pattern_match_hazards": pattern_hazards,
                "ownership_edges":internal.iter().map(|edge|json!({
                    "source_symbol_id":edge.source_symbol_id,
                    "target_symbol_id":edge.target_symbol_id,
                    "field_span":edge.call_site_span,
                    "wrappers":edge.evidence["wrappers"],
                    "operation_traversal":edge.evidence["operation_traversal"]
                })).collect::<Vec<_>>(),
                "custom_drop_members": component.iter().filter(|id| extracted.custom_drop.contains(*id)).filter_map(|id|symbols.get(id.as_str())).map(|symbol|&symbol.qualified_name).collect::<Vec<_>>()
            }),
        ));
    }

    for symbol in extracted
        .symbols
        .iter()
        .filter(|symbol| matches!(symbol.kind.as_str(), "function" | "method" | "closure"))
    {
        let snippet = extracted
            .snippets
            .get(&symbol.symbol_id)
            .map(String::as_str)
            .unwrap_or("");
        let events = events_by_symbol
            .get(symbol.symbol_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let recursive = recursive_members.contains(symbol.symbol_id.as_str());
        let split_events = events
            .iter()
            .filter(|event| matches!(event.kind.as_str(), "method:split_off" | "method:split_at"))
            .copied()
            .collect::<Vec<_>>();
        let rebuild_events = events
            .iter()
            .filter(|event| {
                matches!(
                    event.kind.as_str(),
                    "method:collect"
                        | "method:to_vec"
                        | "call:to_vec"
                        | "call:from_iter"
                        | "macro:vec"
                )
            })
            .copied()
            .collect::<Vec<_>>();
        let clone_events = events
            .iter()
            .filter(|event| event.kind == "method:clone")
            .copied()
            .collect::<Vec<_>>();
        let mut clone_receiver_counts = HashMap::<&str, usize>::new();
        for event in &clone_events {
            if let Some(receiver) = event.detail["receiver"].as_str() {
                *clone_receiver_counts.entry(receiver).or_default() += 1;
            }
        }
        let repeated_clone_receiver = clone_receiver_counts.values().any(|count| *count >= 2);
        let frontier_events = events
            .iter()
            .filter(|event| {
                matches!(
                    event.kind.as_str(),
                    "method:push" | "method:push_back" | "method:insert" | "method:extend"
                )
            })
            .copied()
            .collect::<Vec<_>>();
        let maximum_loop_depth = events
            .iter()
            .map(|event| event.loop_depth)
            .max()
            .unwrap_or(0);
        let repeated_linear_work = split_events
            .iter()
            .chain(rebuild_events.iter())
            .any(|event| event.loop_depth > 0 || recursive);
        let clone_amplification = clone_events
            .iter()
            .any(|event| event.loop_depth > 0 || recursive)
            || repeated_clone_receiver;
        let frontier_growth = frontier_events
            .iter()
            .any(|event| event.loop_depth > 0 || recursive);
        let retained_arena = snippet.contains("Arena")
            && frontier_events.iter().any(|event| {
                matches!(
                    event.kind.as_str(),
                    "method:push" | "method:insert" | "method:extend"
                )
            });
        let depth_snapshots =
            snippet.to_ascii_lowercase().contains("snapshot") && clone_amplification;
        if repeated_linear_work
            || clone_amplification
            || frontier_growth
            || retained_arena
            || depth_snapshots
            || maximum_loop_depth >= 2
        {
            let estimated_time = if repeated_linear_work || maximum_loop_depth >= 2 {
                "quadratic_or_higher_candidate"
            } else if recursive {
                "linear_in_visited_nodes_with_recursive_call_overhead"
            } else {
                "linear_candidate"
            };
            let strongest = split_events
                .first()
                .or_else(|| rebuild_events.first())
                .or_else(|| clone_events.first())
                .or_else(|| frontier_events.first());
            let event_witness = events
                .iter()
                .filter(|event| !event.kind.starts_with("loop:") || maximum_loop_depth >= 2)
                .map(|event| {
                    json!({
                        "operation":event.kind,
                        "span":event.span,
                        "loop_depth":event.loop_depth,
                        "detail":event.detail
                    })
                })
                .collect::<Vec<_>>();
            findings.push(finding(
                "traversal_complexity_memory_slope",
                Some(symbol.symbol_id.clone()),
                if repeated_linear_work || maximum_loop_depth >= 2 { "high" } else { "medium" },
                0.9,
                "Traversal materialization or frontier-growth risk",
                "The traversal contains operations associated with repeated subtree rebuilding, clone amplification, or a growing live frontier.",
                event_witness.clone(),
                strongest.map(|event| event.span.clone()).or_else(|| symbol.definition_span.clone()),
                json!({
                    "static_operation_witnesses":event_witness,
                    "split_or_partition_calls": split_events.len(),
                    "rebuild_or_materialization_calls": rebuild_events.len(),
                    "clone_calls": clone_events.len(),
                    "repeated_clone_receiver": repeated_clone_receiver,
                    "maximum_loop_depth":maximum_loop_depth,
                    "recursive_scc_member":recursive,
                    "repeated_linear_work":repeated_linear_work,
                    "clone_amplification":clone_amplification,
                    "frontier_growth": frontier_growth,
                    "retained_arena": retained_arena,
                    "depth_growing_snapshots": depth_snapshots,
                    "estimated_time":estimated_time,
                    "peak_live_continuations": if recursive { "O(recursion_depth)" } else if frontier_growth { "O(frontier_width)" } else { "O(loop_nesting)" },
                    "benchmark_dimensions": ["rss_bytes", "allocation_count", "input_nodes", "traversal_depth"]
                }),
            ));
        }
        let mentions_path_map = snippet.contains("PathMap") || snippet.contains("EPathMap");
        if mentions_path_map {
            let iterates = events.iter().any(|event| {
                matches!(
                    event.kind.as_str(),
                    "method:iter" | "method:into_iter" | "method:drain" | "loop:for"
                )
            });
            for event in events.iter().filter(|event| {
                if !is_representation_escape_event(&event.kind) {
                    return false;
                }
                if matches!(
                    event.kind.as_str(),
                    "method:serialize" | "method:encode" | "call:serialize" | "call:encode"
                ) {
                    return iterates;
                }
                if is_collection_build_event(&event.kind) {
                    return iterates;
                }
                if event.kind == "materialize:tuple" {
                    return iterates && event.loop_depth > 0;
                }
                true
            }) {
                let replacements = representation_replacements(&event.kind);
                let serialization_walk = iterates
                    && matches!(
                        event.kind.as_str(),
                        "method:serialize" | "method:encode" | "call:serialize" | "call:encode"
                    );
                findings.push(finding(
                "representation_escape",
                Some(symbol.symbol_id.clone()),
                "medium",
                    0.92,
                "PathMap representation escapes into materialized elements",
                    "A PathMap/EPathMap-facing function performs a concrete collection, tuple/index, or element-wise serialization conversion.",
                    vec![json!({"operation":event.kind,"span":event.span,"detail":event.detail})],
                    Some(event.span.clone()),
                json!({
                        "escape_operation":event.kind,
                        "operation_span":event.span,
                        "serialization_walks_elements":serialization_walk,
                        "candidate_replacements":replacements
                }),
            ));
            }
        }
    }

    // Interprocedural representation escape: a PathMap-facing API may hand off
    // to a helper that performs the actual Vec/set/map/serialization walk.
    let escape_sinks = extracted
        .symbols
        .iter()
        .filter(|symbol| {
            let symbol_events = events_by_symbol
                .get(symbol.symbol_id.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let iterates = symbol_events.iter().any(|event| {
                matches!(
                    event.kind.as_str(),
                    "method:iter" | "method:into_iter" | "method:drain" | "loop:for"
                )
            });
            symbol_events.iter().any(|event| {
                is_representation_escape_event(&event.kind)
                    && if matches!(
                        event.kind.as_str(),
                        "method:serialize" | "method:encode" | "call:serialize" | "call:encode"
                    ) || is_collection_build_event(&event.kind)
                    {
                        iterates
                    } else if event.kind == "materialize:tuple" {
                        iterates && event.loop_depth > 0
                    } else {
                        true
                    }
            })
        })
        .map(|symbol| symbol.symbol_id.as_str())
        .collect::<HashSet<_>>();
    let escape_next_hops = shortest_next_hops_to_targets(&call_edges, &escape_sinks);
    for origin in extracted.symbols.iter().filter(|symbol| {
        extracted
            .snippets
            .get(&symbol.symbol_id)
            .is_some_and(|snippet| snippet.contains("PathMap") || snippet.contains("EPathMap"))
    }) {
        if let Some(path) = path_from_next_hops(&origin.symbol_id, &escape_sinks, &escape_next_hops)
        {
            if path.len() <= 1 {
                continue;
            }
            findings.push(finding(
                "representation_escape",
                Some(origin.symbol_id.clone()),
                "medium",
                0.92,
                "Interprocedural PathMap representation escape",
                "A compiler-resolved call path leads from a PathMap/EPathMap API to collection materialization or element-wise serialization.",
                path.iter().filter_map(|id| symbols.get(id.as_str())).map(|symbol| json!({
                    "symbol_id": symbol.symbol_id, "qualified_name": symbol.qualified_name,
                    "definition": symbol.definition_span
                })).collect(),
                origin.definition_span.clone(),
                json!({
                    "sink_symbol_id":path.last(),
                    "candidate_replacements":["PathMap byte representation","zipper traversal","algebraic/lattice merge","Merkle API"]
                }),
            ));
        }
    }

    consensus_findings(
        &mut findings,
        &symbols,
        &call_edges,
        edges,
        project_config,
        extracted,
    );
    findings
}

fn cycle_edge_witness<'a>(
    component: &[String],
    internal: &[&'a SemanticEdge],
) -> Vec<&'a SemanticEdge> {
    let members = component.iter().map(String::as_str).collect::<HashSet<_>>();
    let mut candidates = internal
        .iter()
        .copied()
        .filter(|edge| {
            members.contains(edge.source_symbol_id.as_str())
                && edge
                    .target_symbol_id
                    .as_deref()
                    .is_some_and(|target| members.contains(target))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.fingerprint.cmp(&right.fingerprint));
    for first in &candidates {
        let Some(target) = first.target_symbol_id.as_deref() else {
            continue;
        };
        if target == first.source_symbol_id {
            return vec![*first];
        }
        if let Some(mut remainder) =
            shortest_edge_path(target, &first.source_symbol_id, &candidates)
        {
            let mut cycle = vec![*first];
            cycle.append(&mut remainder);
            return cycle;
        }
    }
    candidates
}

fn shortest_edge_path<'a>(
    start: &str,
    goal: &str,
    edges: &[&'a SemanticEdge],
) -> Option<Vec<&'a SemanticEdge>> {
    let mut outgoing = HashMap::<String, Vec<usize>>::new();
    for (index, edge) in edges.iter().enumerate() {
        outgoing
            .entry(edge.source_symbol_id.clone())
            .or_default()
            .push(index);
    }
    let mut queue = VecDeque::from([start.to_string()]);
    let mut seen = HashSet::from([start.to_string()]);
    let mut previous = HashMap::<String, (String, usize)>::new();
    while let Some(node) = queue.pop_front() {
        if node == goal {
            let mut cursor = goal.to_string();
            let mut path = Vec::new();
            while cursor != start {
                let (parent, edge_index) = previous.get(&cursor)?.clone();
                path.push(edges[edge_index]);
                cursor = parent;
            }
            path.reverse();
            return Some(path);
        }
        for edge_index in outgoing.get(&node).into_iter().flatten() {
            let target = edges[*edge_index].target_symbol_id.as_ref()?;
            if seen.insert(target.clone()) {
                previous.insert(target.clone(), (node.clone(), *edge_index));
                queue.push_back(target.clone());
            }
        }
    }
    None
}

fn recursion_measure(extracted: &ExtractedRust, edge: &SemanticEdge) -> Value {
    let pending = extracted.calls.iter().find(|call| {
        call.source == edge.source_symbol_id
            && call.span
                == edge
                    .call_site_span
                    .clone()
                    .unwrap_or_else(|| call.span.clone())
    });
    let Some(call) = pending else {
        return json!({
            "kind":"unknown",
            "reason":"the compiler-resolved edge has no source-level call expression (usually macro-generated)",
            "call_site":edge.call_site_span
        });
    };
    if let Some(receiver) = &call.receiver
        && extracted
            .symbols
            .iter()
            .find(|symbol| symbol.symbol_id == call.source)
            .is_some_and(|source| receiver_is_proven_same_type(extracted, source, receiver))
    {
        return json!({
            "kind":"structural_subvalue_receiver",
            "expression":receiver,
            "call_site":call.span
        });
    }
    let parameters = extracted
        .symbols
        .iter()
        .find(|symbol| symbol.symbol_id == call.source)
        .and_then(|symbol| symbol.evidence["parameters"].as_array())
        .cloned()
        .unwrap_or_default();
    for (index, argument) in call.arguments.iter().enumerate() {
        let compact = argument.replace(' ', "");
        let parameter = parameters
            .get(index)
            .and_then(|parameter| parameter["pattern"].as_str())
            .unwrap_or("")
            .trim_start_matches("mut ")
            .replace(' ', "");
        if !parameter.is_empty()
            && (compact.contains(&format!("{parameter}-1"))
                || compact.contains(&format!("{parameter}.saturating_sub("))
                || compact.contains(&format!("{parameter}.checked_sub(")))
        {
            return json!({
                "kind":"decreasing_numeric_argument",
                "parameter":parameter,
                "expression":argument,
                "call_site":call.span
            });
        }
        if compact.contains("[1..]")
            || compact.contains(".tail(")
            || compact.contains(".next(")
            || compact.contains("split_first")
            || (!parameter.is_empty()
                && compact.starts_with(&format!("{parameter}."))
                && compact != parameter)
        {
            return json!({
                "kind":"structural_subvalue_argument",
                "parameter":parameter,
                "expression":argument,
                "call_site":call.span
            });
        }
    }
    let source_snippet = extracted
        .snippets
        .get(&call.source)
        .map(String::as_str)
        .unwrap_or("");
    if source_snippet.contains(".pop()") || source_snippet.contains("split_first") {
        return json!({
            "kind":"mutated_collection_shrink",
            "evidence":if source_snippet.contains(".pop()") { ".pop()" } else { "split_first" },
            "call_site":call.span
        });
    }
    json!({
        "kind":"unknown",
        "arguments":call.arguments,
        "receiver":call.receiver,
        "call_site":call.span
    })
}

fn receiver_is_proven_same_type(
    extracted: &ExtractedRust,
    source: &SemanticSymbol,
    receiver: &str,
) -> bool {
    let Some(owner) = source
        .qualified_name
        .rsplit_once("::")
        .map(|(owner, _)| owner)
    else {
        return false;
    };
    let normalized_owner = rust_type_without_generics(owner);
    if normalized_owner.starts_with('<') {
        // Trait-impl owner recovery requires compiler type resolution. Exact
        // `self.method()` calls are handled separately as `self_method`.
        return false;
    }
    let owner_leaf = normalized_owner
        .rsplit("::")
        .next()
        .unwrap_or(normalized_owner.as_str());
    let owner_types = extracted
        .symbols
        .iter()
        .filter(|symbol| {
            is_rust_type_symbol(symbol)
                && rust_type_without_generics(&symbol.qualified_name) == normalized_owner
        })
        .collect::<Vec<_>>();
    let owner_type = if owner_types.len() == 1 {
        owner_types[0]
    } else {
        let leaf_matches = extracted
            .symbols
            .iter()
            .filter(|symbol| is_rust_type_symbol(symbol) && symbol.name == owner_leaf)
            .collect::<Vec<_>>();
        let [owner_type] = leaf_matches.as_slice() else {
            return false;
        };
        *owner_type
    };
    let Ok(expression) = syn::parse_str::<syn::Expr>(receiver) else {
        return false;
    };
    if let Some(field_name) = receiver_self_field(&expression) {
        return extracted.ownership.iter().any(|field| {
            field.source == owner_type.symbol_id
                && field.field_name.as_deref() == Some(field_name.as_str())
                && rust_type_without_generics(&field.target)
                    .rsplit("::")
                    .next()
                    .is_some_and(|target| target == owner_leaf)
        });
    }
    let syn::Expr::Path(path) = expression else {
        return false;
    };
    if path.qself.is_some() || path.path.leading_colon.is_some() || path.path.segments.len() != 1 {
        return false;
    }
    let binding = path.path.segments[0].ident.to_string();
    source.evidence["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|parameter| {
            !parameter["receiver"].as_bool().unwrap_or(false)
                && simple_pattern_binding(parameter["pattern"].as_str().unwrap_or(""))
                    .is_some_and(|pattern| pattern == binding)
                && parameter["type"]
                    .as_str()
                    .is_some_and(|ty| rust_type_mentions_owner(ty, owner_leaf))
        })
}

fn rust_type_without_generics(value: &str) -> String {
    let mut depth = 0usize;
    value
        .chars()
        .filter(|character| match character {
            '<' => {
                depth += 1;
                false
            }
            '>' => {
                depth = depth.saturating_sub(1);
                false
            }
            character if character.is_whitespace() => false,
            _ => depth == 0,
        })
        .collect()
}

fn receiver_self_field(expression: &syn::Expr) -> Option<String> {
    match expression {
        syn::Expr::Field(field) if matches!(field.base.as_ref(), syn::Expr::Path(path) if path.path.is_ident("self")) => {
            Some(match &field.member {
                syn::Member::Named(name) => name.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            })
        }
        syn::Expr::MethodCall(call)
            if matches!(
                call.method.to_string().as_str(),
                "as_ref" | "as_mut" | "as_deref" | "as_deref_mut" | "unwrap" | "expect"
            ) =>
        {
            receiver_self_field(&call.receiver)
        }
        syn::Expr::Reference(reference) => receiver_self_field(&reference.expr),
        syn::Expr::Paren(paren) => receiver_self_field(&paren.expr),
        syn::Expr::Group(group) => receiver_self_field(&group.expr),
        syn::Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Deref(_)) => {
            receiver_self_field(&unary.expr)
        }
        syn::Expr::Index(index) => receiver_self_field(&index.expr),
        syn::Expr::Try(try_expression) => receiver_self_field(&try_expression.expr),
        _ => None,
    }
}

fn simple_pattern_binding(pattern: &str) -> Option<String> {
    let compact = pattern.replace(' ', "");
    let binding = compact
        .strip_prefix("&mut")
        .or_else(|| compact.strip_prefix('&'))
        .unwrap_or(&compact)
        .strip_prefix("mut")
        .unwrap_or_else(|| {
            compact
                .strip_prefix("&mut")
                .or_else(|| compact.strip_prefix('&'))
                .unwrap_or(&compact)
        });
    (!binding.is_empty()
        && binding
            .chars()
            .all(|character| character == '_' || character.is_alphanumeric()))
    .then(|| binding.to_string())
}

fn rust_type_mentions_owner(type_source: &str, owner_leaf: &str) -> bool {
    let Ok(ty) = syn::parse_str::<syn::Type>(type_source) else {
        return false;
    };
    fn contains(ty: &syn::Type, owner_leaf: &str) -> bool {
        match ty {
            syn::Type::Path(path) => path.path.segments.iter().any(|segment| {
                (segment.ident == owner_leaf || segment.ident == "Self")
                    || match &segment.arguments {
                        syn::PathArguments::AngleBracketed(arguments) => arguments
                            .args
                            .iter()
                            .filter_map(|argument| match argument {
                                syn::GenericArgument::Type(ty) => Some(ty),
                                _ => None,
                            })
                            .any(|ty| contains(ty, owner_leaf)),
                        syn::PathArguments::Parenthesized(arguments) => {
                            arguments.inputs.iter().any(|ty| contains(ty, owner_leaf))
                                || match &arguments.output {
                                    syn::ReturnType::Default => false,
                                    syn::ReturnType::Type(_, ty) => contains(ty, owner_leaf),
                                }
                        }
                        syn::PathArguments::None => false,
                    }
            }),
            syn::Type::Reference(reference) => contains(&reference.elem, owner_leaf),
            syn::Type::Ptr(pointer) => contains(&pointer.elem, owner_leaf),
            syn::Type::Slice(slice) => contains(&slice.elem, owner_leaf),
            syn::Type::Array(array) => contains(&array.elem, owner_leaf),
            syn::Type::Tuple(tuple) => tuple.elems.iter().any(|ty| contains(ty, owner_leaf)),
            syn::Type::Paren(paren) => contains(&paren.elem, owner_leaf),
            syn::Type::Group(group) => contains(&group.elem, owner_leaf),
            _ => false,
        }
    }
    contains(&ty, owner_leaf)
}

fn maximum_test_depth_for_component(
    extracted: &ExtractedRust,
    call_edges: &[&SemanticEdge],
    component: &HashSet<&str>,
) -> Value {
    let next_hops = shortest_next_hops_to_targets(call_edges, component);
    let calls_by_source = extracted.calls.iter().fold(
        HashMap::<&str, Vec<&PendingCall>>::new(),
        |mut indexed, call| {
            indexed.entry(call.source.as_str()).or_default().push(call);
            indexed
        },
    );
    let edges_by_source = call_edges.iter().fold(
        HashMap::<&str, Vec<&SemanticEdge>>::new(),
        |mut indexed, edge| {
            indexed
                .entry(edge.source_symbol_id.as_str())
                .or_default()
                .push(*edge);
            indexed
        },
    );
    let test_symbols = extracted.symbols.iter().filter(|symbol| {
        symbol.evidence["is_test"].as_bool().unwrap_or(false)
            && matches!(symbol.kind.as_str(), "function" | "method")
    });
    let mut maximum = None::<u64>;
    let mut evidence = Vec::new();
    for test in test_symbols {
        let Some(path) = path_from_next_hops(&test.symbol_id, component, &next_hops) else {
            continue;
        };
        for pair in path.windows(2) {
            for call in calls_by_source.get(pair[0].as_str()).into_iter().flatten() {
                let resolved_to_next = edges_by_source
                    .get(call.source.as_str())
                    .into_iter()
                    .flatten()
                    .any(|edge| {
                        edge.source_symbol_id == call.source
                            && edge.call_site_span.as_ref() == Some(&call.span)
                            && edge.target_symbol_id.as_deref() == Some(pair[1].as_str())
                    });
                if !resolved_to_next {
                    continue;
                }
                for value in call
                    .arguments
                    .iter()
                    .flat_map(|argument| numeric_literals(argument))
                {
                    maximum = Some(maximum.map_or(value, |current| current.max(value)));
                    evidence.push(json!({
                        "test":test.qualified_name,
                        "call_site":call.span,
                        "argument_value":value
                    }));
                }
            }
        }
    }
    json!({"value":maximum,"evidence":evidence})
}

fn numeric_literals(source: &str) -> Vec<u64> {
    source
        .split(|ch: char| !ch.is_ascii_digit() && ch != '_')
        .filter(|token| !token.is_empty())
        .filter_map(|token| token.replace('_', "").parse::<u64>().ok())
        .collect()
}

fn recursive_generated_operation_paths(
    component: &[String],
    ownership_edges: &[&SemanticEdge],
    symbols: &HashMap<&str, &SemanticSymbol>,
    all_symbols: &[SemanticSymbol],
) -> Vec<Value> {
    let mut operations_by_owner = HashMap::<&str, BTreeMap<String, &SemanticSymbol>>::new();
    for symbol in all_symbols
        .iter()
        .filter(|symbol| symbol.kind == "generated_operation")
    {
        let Some(owner) = symbol.evidence["owner_symbol_id"].as_str() else {
            continue;
        };
        let Some(operation) = symbol.evidence["operation"].as_str() else {
            continue;
        };
        operations_by_owner
            .entry(owner)
            .or_default()
            .insert(operation.to_string(), symbol);
    }
    let Some(first) = component.first() else {
        return Vec::new();
    };
    let mut common = operations_by_owner
        .get(first.as_str())
        .map(|operations| operations.keys().cloned().collect::<BTreeSet<_>>())
        .unwrap_or_default();
    for member in component.iter().skip(1) {
        let available = operations_by_owner
            .get(member.as_str())
            .map(|operations| operations.keys().cloned().collect::<BTreeSet<_>>())
            .unwrap_or_default();
        common = common.intersection(&available).cloned().collect();
    }
    common
        .into_iter()
        .filter_map(|operation| {
            let traversal_key = generated_operation_traversal_key(&operation);
            let traversing = ownership_edges
                .iter()
                .copied()
                .filter(|edge| {
                    edge.evidence["operation_traversal"][traversal_key]
                        .as_bool()
                        .unwrap_or(false)
                })
                .collect::<Vec<_>>();
            let cycle = cycle_edge_witness(component, &traversing);
            if cycle.is_empty() {
                return None;
            }
            let witness = cycle
                .iter()
                .map(|edge| {
                    let source_operation = operations_by_owner
                        .get(edge.source_symbol_id.as_str())
                        .and_then(|operations| operations.get(&operation));
                    let target_id = edge.target_symbol_id.as_deref().unwrap_or_default();
                    let target_operation = operations_by_owner
                        .get(target_id)
                        .and_then(|operations| operations.get(&operation));
                    json!({
                        "from":source_operation.map(|symbol|&symbol.qualified_name),
                        "through_wrappers":edge.evidence["wrappers"],
                        "field_span":edge.call_site_span,
                        "to":target_operation.map(|symbol|&symbol.qualified_name)
                    })
                })
                .collect::<Vec<_>>();
            Some(json!({
                "operation":operation,
                "witness":witness,
                "members":component.iter().filter_map(|id|symbols.get(id.as_str())).map(|symbol|&symbol.qualified_name).collect::<Vec<_>>()
            }))
        })
        .collect()
}

fn generated_operation_traversal_key(operation: &str) -> &str {
    if operation.starts_with("serde::") {
        "serde"
    } else if operation.starts_with("bincode::") {
        "bincode"
    } else if operation == "protobuf" {
        "protobuf"
    } else {
        operation
    }
}

fn is_representation_escape_event(kind: &str) -> bool {
    matches!(
        kind,
        "method:collect"
            | "method:to_vec"
            | "call:to_vec"
            | "call:from_iter"
            | "macro:vec"
            | "materialize:tuple"
            | "method:push"
            | "method:push_back"
            | "method:extend"
            | "method:insert"
            | "method:entry"
            | "method:or_insert"
            | "method:or_insert_with"
            | "method:or_default"
            | "method:serialize"
            | "method:encode"
            | "call:serialize"
            | "call:encode"
    )
}

fn is_collection_build_event(kind: &str) -> bool {
    matches!(
        kind,
        "method:push"
            | "method:push_back"
            | "method:extend"
            | "method:insert"
            | "method:entry"
            | "method:or_insert"
            | "method:or_insert_with"
            | "method:or_default"
    )
}

fn representation_replacements(kind: &str) -> Vec<&'static str> {
    if kind.contains("serialize") || kind.contains("encode") {
        vec!["PathMap byte representation", "Merkle API"]
    } else if is_collection_build_event(kind) {
        vec![
            "PathMap-native lookup/index API",
            "zipper traversal",
            "algebraic/lattice merge",
        ]
    } else if kind.contains("collect") || kind.contains("to_vec") || kind == "macro:vec" {
        vec!["zipper traversal", "algebraic/lattice merge"]
    } else {
        vec!["zipper traversal", "PathMap-native tuple/path API"]
    }
}

fn shortest_symbol_path(
    start: &str,
    targets: &HashSet<&str>,
    edges: &[&SemanticEdge],
) -> Option<Vec<String>> {
    let mut outgoing = HashMap::<&str, Vec<&str>>::new();
    for edge in edges {
        if let Some(target) = edge.target_symbol_id.as_deref() {
            outgoing
                .entry(&edge.source_symbol_id)
                .or_default()
                .push(target);
        }
    }
    let mut previous = HashMap::<&str, &str>::new();
    let mut queue = VecDeque::from([start]);
    let mut seen = HashSet::from([start]);
    while let Some(node) = queue.pop_front() {
        if node != start && targets.contains(node) {
            let mut path = vec![node.to_string()];
            let mut cursor = node;
            while let Some(parent) = previous.get(cursor) {
                path.push((*parent).to_string());
                cursor = parent;
            }
            path.reverse();
            return Some(path);
        }
        for target in outgoing.get(node).into_iter().flatten() {
            if seen.insert(target) {
                previous.insert(target, node);
                queue.push_back(target);
            }
        }
    }
    None
}

/// Compute one deterministic next hop from every node that can reach any
/// target. A reverse multi-source breadth-first traversal does this once in
/// `O(V + E)` instead of rebuilding and searching the graph for every source.
fn shortest_next_hops_to_targets(
    edges: &[&SemanticEdge],
    targets: &HashSet<&str>,
) -> HashMap<String, String> {
    let mut reverse = HashMap::<&str, Vec<&str>>::new();
    for edge in edges {
        if let Some(target) = edge.target_symbol_id.as_deref() {
            reverse
                .entry(target)
                .or_default()
                .push(edge.source_symbol_id.as_str());
        }
    }
    for sources in reverse.values_mut() {
        sources.sort_unstable();
        sources.dedup();
    }

    let mut ordered_targets = targets.iter().copied().collect::<Vec<_>>();
    ordered_targets.sort_unstable();
    let mut queue = ordered_targets
        .iter()
        .map(|target| (*target).to_string())
        .collect::<VecDeque<_>>();
    let mut seen = ordered_targets
        .iter()
        .map(|target| (*target).to_string())
        .collect::<HashSet<_>>();
    let mut next_hops = HashMap::<String, String>::new();
    while let Some(node) = queue.pop_front() {
        for source in reverse.get(node.as_str()).into_iter().flatten() {
            if seen.insert((*source).to_string()) {
                next_hops.insert((*source).to_string(), node.clone());
                queue.push_back((*source).to_string());
            }
        }
    }
    next_hops
}

fn path_from_next_hops(
    start: &str,
    targets: &HashSet<&str>,
    next_hops: &HashMap<String, String>,
) -> Option<Vec<String>> {
    let mut path = vec![start.to_string()];
    let mut cursor = start;
    let mut seen = HashSet::from([start]);
    while !targets.contains(cursor) {
        let next = next_hops.get(cursor)?;
        if !seen.insert(next.as_str()) {
            return None;
        }
        path.push(next.clone());
        cursor = next;
    }
    Some(path)
}

fn consensus_findings(
    findings: &mut Vec<AnalysisFinding>,
    symbols: &HashMap<&str, &SemanticSymbol>,
    call_edges: &[&SemanticEdge],
    all_edges: &[SemanticEdge],
    project_config: &ProjectAnalysisOverride,
    extracted: &ExtractedRust,
) {
    let mut sink_categories = BTreeMap::<String, String>::new();
    for symbol in symbols.values() {
        if let Some(category) = consensus_sink_category(&symbol.qualified_name, project_config) {
            sink_categories.insert(symbol.symbol_id.clone(), category);
        }
    }
    for event in &extracted.events {
        let category = match event.kind.as_str() {
            "method:serialize" | "method:encode" | "call:serialize" | "call:encode" => {
                Some("serialization")
            }
            _ => None,
        };
        if let Some(category) = category {
            sink_categories
                .entry(event.symbol_id.clone())
                .or_insert_with(|| category.to_string());
        }
    }
    for edge in all_edges
        .iter()
        .filter(|edge| edge.target_symbol_id.is_none())
    {
        if let Some(category) = edge
            .target_display
            .as_deref()
            .and_then(|target| consensus_sink_category(target, project_config))
        {
            sink_categories
                .entry(edge.source_symbol_id.clone())
                .or_insert(category);
        }
    }
    let sinks = sink_categories
        .keys()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let next_hops = shortest_next_hops_to_targets(call_edges, &sinks);
    let mut edge_by_pair = HashMap::<(&str, &str), &SemanticEdge>::new();
    for edge in call_edges {
        let edge = *edge;
        let Some(target) = edge.target_symbol_id.as_deref() else {
            continue;
        };
        edge_by_pair
            .entry((edge.source_symbol_id.as_str(), target))
            .and_modify(|current| {
                if edge.fingerprint < current.fingerprint {
                    *current = edge;
                }
            })
            .or_insert(edge);
    }
    let existing = findings.iter().fold(
        BTreeMap::<String, BTreeSet<String>>::new(),
        |mut out, finding| {
            if let Some(symbol) = &finding.symbol_id {
                out.entry(symbol.clone())
                    .or_default()
                    .insert(finding.analysis_kind.clone());
            }
            out
        },
    );
    for source_symbol in symbols.values().filter(|symbol| {
        matches!(
            symbol.kind.as_str(),
            "function" | "method" | "closure" | "generated_async_poll"
        )
    }) {
        let source = source_symbol.symbol_id.clone();
        let path = if sinks.contains(source.as_str()) {
            Some(vec![source.clone()])
        } else {
            path_from_next_hops(&source, &sinks, &next_hops)
        };
        let Some(path) = path else { continue };
        let Some(sink) = path.last() else { continue };
        let finding_kinds = existing.get(&source).cloned().unwrap_or_default();
        let Some(source_symbol) = symbols.get(source.as_str()) else {
            continue;
        };
        let sink_symbol = symbols.get(sink.as_str());
        let impact_surface = sink_categories
            .get(sink)
            .map(String::as_str)
            .unwrap_or("configured_consensus_sink");
        let witness = if path.len() == 1 {
            path.iter()
                .filter_map(|id| symbols.get(id.as_str()))
                .map(|symbol| {
                    json!({
                        "source_symbol_id":symbol.symbol_id,
                        "source":symbol.qualified_name,
                        "definition":symbol.definition_span,
                        "sink":true
                    })
                })
                .collect::<Vec<_>>()
        } else {
            path.windows(2)
                .filter_map(|pair| {
                    edge_by_pair
                        .get(&(pair[0].as_str(), pair[1].as_str()))
                        .copied()
                })
                .map(|edge| json!({
                    "source_symbol_id":edge.source_symbol_id,
                    "source":symbols.get(edge.source_symbol_id.as_str()).map(|symbol|&symbol.qualified_name),
                    "target_symbol_id":edge.target_symbol_id,
                    "target":edge.target_symbol_id.as_deref().and_then(|id|symbols.get(id)).map(|symbol|&symbol.qualified_name),
                    "call_site":edge.call_site_span,
                    "dispatch":edge.dispatch_kind,
                    "resolution":edge.resolution_status,
                    "confidence":edge.confidence,
                    "stale_edge":false
                }))
                .collect::<Vec<_>>()
        };
        findings.push(finding(
            "consensus_impact",
            Some(source.clone()),
            if finding_kinds.is_empty() { "info" } else { "high" },
            0.95,
            if path.len() == 1 {
                "Function is a consensus-sensitive sink"
            } else {
                "Function can reach a consensus-sensitive sink"
            },
            "A resolved call path reaches COMM selection, state hashing, serialization, cost accounting, or externally persisted data.",
            witness,
            source_symbol.definition_span.clone(),
            json!({
                "classification":if finding_kinds.is_empty() { "reachability_only" } else { impact_classification(&finding_kinds) },
                "change_semantics":consensus_change_semantics(impact_surface),
                "impact_surface":impact_surface,
                "sink": sink_symbol.map(|s| &s.qualified_name),
                "concrete_path":path,
                "finding_kinds_at_source":finding_kinds,
                "inference": true
            }),
        ));
    }
}

fn consensus_sink_category(
    qualified_name: &str,
    project_config: &ProjectAnalysisOverride,
) -> Option<String> {
    if project_config
        .consensus_sinks
        .iter()
        .any(|sink| qualified_name == sink || qualified_name.ends_with(sink))
    {
        return Some("configured_consensus_sink".to_string());
    }
    let normalized = qualified_name.to_ascii_lowercase();
    let tokens = normalized
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    if tokens.contains(&"comm")
        || normalized.contains("select_comm")
        || normalized.contains("comm_select")
    {
        Some("comm_selection".to_string())
    } else if normalized.contains("state_hash")
        || normalized.contains("hash_state")
        || (tokens.contains(&"state") && tokens.contains(&"hash"))
    {
        Some("state_hashing".to_string())
    } else if tokens
        .iter()
        .any(|token| matches!(*token, "serialize" | "serialization" | "encode" | "decode"))
    {
        Some("serialization".to_string())
    } else if tokens
        .iter()
        .any(|token| matches!(*token, "cost" | "costing" | "gas" | "charge"))
    {
        Some("cost_accounting".to_string())
    } else if tokens
        .iter()
        .any(|token| matches!(*token, "persist" | "persistence" | "checkpoint"))
        || normalized.contains("store_state")
        || normalized.contains("write_state")
    {
        Some("externally_persisted_data".to_string())
    } else {
        None
    }
}

fn consensus_change_semantics(impact_surface: &str) -> &'static str {
    match impact_surface {
        "serialization" | "externally_persisted_data" => "representation_or_semantic",
        "cost_accounting" => "performance_and_consensus_semantic",
        "comm_selection" | "state_hashing" | "configured_consensus_sink" => "semantic",
        _ => "semantic_review_required",
    }
}

fn impact_classification(kinds: &BTreeSet<String>) -> &'static str {
    if kinds.iter().all(|kind| {
        matches!(
            kind.as_str(),
            "traversal_complexity_memory_slope" | "stack_risk"
        )
    }) {
        "performance_only"
    } else if kinds.iter().all(|kind| kind == "representation_escape") {
        "representation_only"
    } else {
        "semantic_review_required"
    }
}

fn generated_provenance_findings(extracted: &ExtractedRust) -> Vec<AnalysisFinding> {
    let mut grouped =
        BTreeMap::<String, (String, SourceSpan, Vec<&SemanticSymbol>, Option<String>)>::new();
    for symbol in extracted.symbols.iter().filter(|symbol| {
        matches!(
            symbol.kind.as_str(),
            "generated_operation" | "generated_async_poll" | "generated_field"
        ) || is_macro_generated_symbol(symbol)
    }) {
        let Some(origin) = &symbol.generated_origin else {
            continue;
        };
        let Some(generator) = origin["generator"].as_str() else {
            continue;
        };
        let Ok(source) = serde_json::from_value::<SourceSpan>(origin["source"].clone()) else {
            continue;
        };
        let owner = symbol.evidence["owner_symbol_id"]
            .as_str()
            .or_else(|| symbol.evidence["logical_source_symbol"].as_str())
            .map(str::to_string);
        let key = format!(
            "{}\0{}\0{}\0{}",
            generator, source.file, source.start_line, source.start_column
        );
        grouped
            .entry(key)
            .and_modify(|(_, _, symbols, existing_owner)| {
                symbols.push(symbol);
                if existing_owner.is_none() {
                    *existing_owner = owner.clone();
                }
            })
            .or_insert_with(|| (generator.to_string(), source, vec![symbol], owner));
    }
    grouped
        .into_values()
        .map(|(generator, repair, mut generated, owner)| {
            generated.sort_by(|left, right| left.qualified_name.cmp(&right.qualified_name));
            let anchor = owner.or_else(|| generated.first().map(|symbol| symbol.symbol_id.clone()));
            let witness = generated
                .iter()
                .map(|symbol| {
                    json!({
                        "symbol_id":symbol.symbol_id,
                        "qualified_name":symbol.qualified_name,
                        "kind":symbol.kind,
                        "definition":symbol.definition_span
                    })
                })
                .collect::<Vec<_>>();
            finding(
                "generated_code_provenance",
                anchor,
                "info",
                1.0,
                "Generated symbols collapse to one source generator",
                "Compiler-emitted symbols are grouped by their source derive, macro invocation, or async declaration so one source-level repair addresses the generated fan-out.",
                witness.clone(),
                Some(repair.clone()),
                json!({
                    "generator":generator,
                    "generated_symbol_count":generated.len(),
                    "generated_symbols":witness,
                    "smallest_source_level_repair":repair,
                    "generated_output_is_source_of_truth":false
                }),
            )
        })
        .collect()
}

fn cyclic_components<'a>(
    symbols: &HashMap<&'a str, &'a SemanticSymbol>,
    edges: &[&'a SemanticEdge],
) -> Vec<Vec<String>> {
    let mut graph = DiGraph::<&str, ()>::new();
    let mut indices = HashMap::<&str, NodeIndex>::new();
    for id in symbols.keys() {
        indices.insert(id, graph.add_node(id));
    }
    for edge in edges {
        if let (Some(source), Some(target)) = (
            indices.get(edge.source_symbol_id.as_str()),
            edge.target_symbol_id
                .as_deref()
                .and_then(|id| indices.get(id)),
        ) {
            graph.add_edge(*source, *target, ());
        }
    }
    let mut components = tarjan_scc(&graph)
        .into_iter()
        .filter(|component| {
            component.len() > 1
                || component
                    .first()
                    .is_some_and(|node| graph.contains_edge(*node, *node))
        })
        .map(|component| {
            let mut component = component
                .into_iter()
                .map(|node| graph[node].to_string())
                .collect::<Vec<_>>();
            component.sort_by(|left, right| {
                symbols
                    .get(left.as_str())
                    .map(|symbol| symbol.qualified_name.as_str())
                    .cmp(
                        &symbols
                            .get(right.as_str())
                            .map(|symbol| symbol.qualified_name.as_str()),
                    )
                    .then_with(|| left.cmp(right))
            });
            component
        })
        .collect::<Vec<_>>();
    components.sort_by(|left, right| left.first().cmp(&right.first()));
    components
}

fn filter_analyses(bundle: &mut SnapshotBundle, requested: &[String]) {
    if requested.is_empty() {
        return;
    }
    let selected = requested
        .iter()
        .map(|name| canonical_analysis(name))
        .collect::<HashSet<_>>();
    bundle
        .findings
        .retain(|finding| selected.contains(finding.analysis_kind.as_str()));
}

pub fn canonical_analysis(value: &str) -> &str {
    match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "scc" | "sccs" | "recursion" | "typed_scc" | "typed_interprocedural_scc" => {
            "typed_interprocedural_scc"
        }
        "ownership" | "drop_glue" | "recursive_ownership" | "recursive_ownership_drop_glue" => {
            "recursive_ownership_drop_glue"
        }
        "stack" | "stack_risk" => "stack_risk",
        "generated" | "provenance" | "generated_code_provenance" => "generated_code_provenance",
        "complexity"
        | "time_complexity"
        | "space_complexity"
        | "memory_slope"
        | "traversal_complexity_memory_slope" => "traversal_complexity_memory_slope",
        "escape" | "representation_escape" => "representation_escape",
        "equivalence" | "behavioral_equivalence" => "behavioral_equivalence",
        "consensus" | "consensus_impact" => "consensus_impact",
        "campaign" | "campaign_audit" | "campaign_stale_artifacts" => "campaign_stale_artifacts",
        _ => value,
    }
}

fn scip_generated_kind(kind: u32) -> &'static str {
    match kind {
        11 => "macro_generated_enum",
        17 => "macro_generated_function",
        26 | 66 | 67 | 68 | 69 | 70 | 71 | 80 => "macro_generated_method",
        49 => "macro_generated_struct",
        59 => "macro_generated_union",
        15 | 77 | 79 => "macro_generated_field",
        _ => "macro_generated_symbol",
    }
}

fn is_macro_generated_symbol(symbol: &SemanticSymbol) -> bool {
    symbol.kind.starts_with("macro_generated_")
}

fn is_rust_type_symbol(symbol: &SemanticSymbol) -> bool {
    matches!(
        symbol.kind.as_str(),
        "struct"
            | "enum"
            | "union"
            | "macro_generated_struct"
            | "macro_generated_enum"
            | "macro_generated_union"
    )
}

fn edge(
    source: &str,
    target: Option<String>,
    target_display: Option<String>,
    kind: &str,
    span: Option<SourceSpan>,
    dispatch: Option<&str>,
    resolution: &str,
    confidence: f64,
    evidence: Value,
) -> SemanticEdge {
    let mut edge = SemanticEdge {
        fingerprint: String::new(),
        source_symbol_id: source.to_string(),
        target_symbol_id: target,
        target_display,
        edge_kind: kind.to_string(),
        call_site_span: span,
        dispatch_kind: dispatch.map(str::to_string),
        resolution_status: resolution.to_string(),
        confidence,
        cfg_context: json!({}),
        generated_origin: None,
        evidence,
    };
    edge.fingerprint = semantic_edge_fingerprint(&edge);
    edge
}

/// Content-address every persisted semantic dimension of an edge. Two
/// ownership traversals can intentionally share an owner, target, kind, and
/// source span while following different wrapper paths; their evidence is
/// therefore part of the fact identity rather than incidental metadata.
fn semantic_edge_fingerprint(edge: &SemanticEdge) -> String {
    let span = serde_json::to_string(&edge.call_site_span)
        .expect("SourceSpan serialization is infallible");
    let cfg_context =
        serde_json::to_string(&edge.cfg_context).expect("JSON value serialization is infallible");
    let generated_origin = serde_json::to_string(&edge.generated_origin)
        .expect("JSON value serialization is infallible");
    let evidence =
        serde_json::to_string(&edge.evidence).expect("JSON value serialization is infallible");
    let confidence_bits = format!("{:016x}", edge.confidence.to_bits());
    fingerprint(&[
        &edge.source_symbol_id,
        edge.target_symbol_id.as_deref().unwrap_or(""),
        edge.target_display.as_deref().unwrap_or(""),
        &edge.edge_kind,
        &span,
        edge.dispatch_kind.as_deref().unwrap_or(""),
        &edge.resolution_status,
        &confidence_bits,
        &cfg_context,
        &generated_origin,
        &evidence,
    ])
}

fn finding(
    kind: &str,
    symbol_id: Option<String>,
    severity: &str,
    confidence: f64,
    title: &str,
    rationale: &str,
    witness_path: Vec<Value>,
    repair_location: Option<SourceSpan>,
    details: Value,
) -> AnalysisFinding {
    let fp = fingerprint(&[
        kind,
        symbol_id.as_deref().unwrap_or("project"),
        title,
        &serde_json::to_string(&witness_path).unwrap_or_default(),
    ]);
    AnalysisFinding {
        id: uuid::Uuid::new_v4(),
        fingerprint: fp,
        analysis_kind: kind.to_string(),
        symbol_id,
        severity: severity.to_string(),
        confidence,
        title: title.to_string(),
        rationale: rationale.to_string(),
        witness_path,
        repair_location,
        details,
    }
}

struct RustVisitor<'a> {
    file_id: i64,
    relative_path: &'a str,
    source: &'a str,
    scopes: Vec<String>,
    inherited_cfg: Vec<Vec<String>>,
    current_functions: Vec<String>,
    closure_counter: usize,
    closure_occurrences: HashMap<String, usize>,
    symbol_occurrences: HashMap<String, usize>,
    pending_closure_binding: Option<String>,
    function_aliases: Vec<HashMap<String, CallableAlias>>,
    borrowed_bindings: Vec<HashSet<String>>,
    pattern_borrowed_context: Vec<bool>,
    loop_depth: usize,
    output: ExtractedRust,
}

struct MacroCallCollector<'a> {
    source_symbol_id: &'a str,
    relative_path: &'a str,
    calls: Vec<PendingCall>,
}

impl<'ast> Visit<'ast> for MacroCallCollector<'_> {
    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Some(target) = callable_path(node.func.as_ref()) {
            self.calls.push(PendingCall {
                source: self.source_symbol_id.to_string(),
                target,
                target_symbol_hint: None,
                dispatch: "macro_argument".to_string(),
                span: source_span(self.relative_path, node.span()),
                callee_span: source_span(self.relative_path, node.func.span()),
                receiver: None,
                arguments: node
                    .args
                    .iter()
                    .map(|argument| argument.to_token_stream().to_string())
                    .collect(),
            });
        }
        visit::visit_expr_call(self, node);
    }
}

impl<'a> RustVisitor<'a> {
    fn new(file_id: i64, relative_path: &'a str, source: &'a str) -> Self {
        Self {
            file_id,
            relative_path,
            source,
            scopes: Vec::new(),
            inherited_cfg: Vec::new(),
            current_functions: Vec::new(),
            closure_counter: 0,
            closure_occurrences: HashMap::new(),
            symbol_occurrences: HashMap::new(),
            pending_closure_binding: None,
            function_aliases: Vec::new(),
            borrowed_bindings: Vec::new(),
            pattern_borrowed_context: Vec::new(),
            loop_depth: 0,
            output: ExtractedRust::default(),
        }
    }

    fn qualified(&self, name: &str) -> String {
        let mut parts = self.scopes.clone();
        parts.push(name.to_string());
        parts.join("::")
    }

    fn add_symbol(
        &mut self,
        name: &str,
        kind: &str,
        span: Span,
        signature: Option<String>,
        attrs: &[syn::Attribute],
    ) -> String {
        let qualified = self.qualified(name);
        let definition_span = source_span(self.relative_path, span);
        let mut cfg = self
            .inherited_cfg
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        cfg.extend(cfg_attributes(attrs));
        cfg.sort();
        cfg.dedup();
        let mut identity_attributes = attrs
            .iter()
            .filter(|attribute| !is_inert_rust_attribute(attribute))
            .map(|attribute| attribute.to_token_stream().to_string())
            .collect::<Vec<_>>();
        identity_attributes.sort();
        identity_attributes.dedup();
        let lexical = if kind == "closure" {
            let parent = self
                .current_functions
                .last()
                .map(String::as_str)
                .unwrap_or("file");
            let body = stable_id("closure-body", &self.snippet(span));
            let occurrence = self
                .closure_occurrences
                .entry(format!("{parent}\0{body}"))
                .and_modify(|value| *value += 1)
                .or_insert(0);
            format!(
                "{}\0{}\0{}\0{}",
                self.relative_path, parent, body, occurrence
            )
        } else {
            let identity = format!(
                "{}\0{}\0{}\0{}\0{}\0{}",
                self.relative_path,
                qualified,
                kind,
                signature.as_deref().unwrap_or(""),
                cfg.join("\0"),
                identity_attributes.join("\0")
            );
            let occurrence = self
                .symbol_occurrences
                .entry(identity.clone())
                .and_modify(|value| *value += 1)
                .or_insert(0);
            if *occurrence == 0 {
                identity
            } else {
                format!("{identity}\0occurrence:{occurrence}")
            }
        };
        let id = stable_id("rust", &lexical);
        let derives = derive_names(attrs);
        let mut evidence = json!({"engine": "syn", "stable_identity": "lexical_fallback"});
        if let Some(parent) = self.current_functions.last() {
            evidence["parent_symbol_id"] = json!(parent);
        }
        let attribute_generators = attrs
            .iter()
            .filter(|attribute| !is_inert_rust_attribute(attribute))
            .map(|attribute| {
                json!({
                    "name":attribute.path().to_token_stream().to_string().replace(' ', ""),
                    "source":source_span(self.relative_path, attribute.span())
                })
            })
            .collect::<Vec<_>>();
        if !attribute_generators.is_empty() {
            evidence["attribute_generators"] = json!(attribute_generators);
        }
        if kind != "closure"
            && let Some(occurrence) = self.symbol_occurrences.get(&format!(
                "{}\0{}\0{}\0{}\0{}\0{}",
                self.relative_path,
                qualified,
                kind,
                signature.as_deref().unwrap_or(""),
                cfg.join("\0"),
                identity_attributes.join("\0")
            ))
            && *occurrence > 0
        {
            evidence["lexical_collision_ordinal"] = json!(occurrence);
        }
        if !derives.is_empty() {
            evidence["declared_generators"] = json!(derives.clone());
        }
        self.output.symbols.push(SemanticSymbol {
            symbol_id: id.clone(),
            parser_symbol_id: None,
            file_id: Some(self.file_id),
            language: "rust".to_string(),
            name: name.to_string(),
            qualified_name: qualified,
            kind: kind.to_string(),
            relative_path: Some(self.relative_path.to_string()),
            definition_span: Some(definition_span),
            cfg_context: json!({"attributes": cfg}),
            generated_origin: None,
            signature,
            evidence,
        });
        if !derives.is_empty() {
            self.output.derives.insert(id.clone(), derives.clone());
            self.output.derive_origins.insert(
                id.clone(),
                attrs
                    .iter()
                    .filter(|attr| attr.path().is_ident("derive"))
                    .flat_map(|attr| {
                        derive_names(std::slice::from_ref(attr))
                            .into_iter()
                            .map(|name| (name, source_span(self.relative_path, attr.span())))
                            .collect::<Vec<_>>()
                    })
                    .collect(),
            );
        }
        id
    }

    fn annotate_function(
        &mut self,
        id: &str,
        signature: &syn::Signature,
        attrs: &[syn::Attribute],
    ) {
        let parameters = signature
            .inputs
            .iter()
            .map(|input| match input {
                syn::FnArg::Receiver(receiver) => json!({
                    "pattern": "self",
                    "type": receiver.to_token_stream().to_string(),
                    "receiver": true
                }),
                syn::FnArg::Typed(typed) => json!({
                    "pattern": typed.pat.to_token_stream().to_string(),
                    "type": typed.ty.to_token_stream().to_string(),
                    "receiver": false
                }),
            })
            .collect::<Vec<_>>();
        let output = match &signature.output {
            syn::ReturnType::Default => "()".to_string(),
            syn::ReturnType::Type(_, ty) => ty.to_token_stream().to_string(),
        };
        if let Some(symbol) = self
            .output
            .symbols
            .iter_mut()
            .find(|symbol| symbol.symbol_id == id)
        {
            symbol.evidence["parameters"] = json!(parameters);
            symbol.evidence["return_type"] = json!(output);
            symbol.evidence["async"] = json!(signature.asyncness.is_some());
            symbol.evidence["unsafe"] = json!(signature.unsafety.is_some());
            symbol.evidence["is_test"] = json!(attrs.iter().any(|attr| {
                attr.path().is_ident("test")
                    || (attr.path().is_ident("cfg")
                        && attr.meta.to_token_stream().to_string().contains("test"))
            }));
        }
    }

    fn snippet(&self, span: Span) -> String {
        let start = span.start();
        let end = span.end();
        self.source
            .lines()
            .enumerate()
            .filter_map(|(index, line)| {
                let line_no = index + 1;
                (line_no >= start.line && line_no <= end.line).then_some(line)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn expression_is_borrowed(&self, expression: &syn::Expr) -> bool {
        match expression {
            syn::Expr::Reference(_) => true,
            syn::Expr::Path(path) if path.path.segments.len() == 1 => {
                self.borrowed_bindings.last().is_some_and(|bindings| {
                    bindings.contains(&path.path.segments[0].ident.to_string())
                })
            }
            syn::Expr::Paren(paren) => self.expression_is_borrowed(&paren.expr),
            syn::Expr::Group(group) => self.expression_is_borrowed(&group.expr),
            syn::Expr::MethodCall(call) => matches!(
                call.method.to_string().as_str(),
                "as_ref" | "as_deref" | "borrow" | "borrow_mut"
            ),
            _ => false,
        }
    }
}

impl<'ast> Visit<'ast> for RustVisitor<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if let Some((_, items)) = &node.content {
            self.scopes.push(node.ident.to_string());
            self.inherited_cfg.push(cfg_attributes(&node.attrs));
            for item in items {
                self.visit_item(item);
            }
            self.inherited_cfg.pop();
            self.scopes.pop();
        }
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        let name = node.sig.ident.to_string();
        let id = self.add_symbol(
            &name,
            "function",
            node.span(),
            Some(node.sig.to_token_stream().to_string()),
            &node.attrs,
        );
        self.annotate_function(&id, &node.sig, &node.attrs);
        if node.sig.asyncness.is_some() {
            self.output.async_functions.insert(id.clone());
        }
        self.output
            .snippets
            .insert(id.clone(), self.snippet(node.span()));
        self.current_functions.push(id);
        self.function_aliases.push(HashMap::new());
        self.borrowed_bindings
            .push(signature_borrowed_bindings(&node.sig));
        visit::visit_block(self, &node.block);
        self.borrowed_bindings.pop();
        self.function_aliases.pop();
        self.current_functions.pop();
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        let owner = type_display(&node.self_ty);
        if node.trait_.as_ref().is_some_and(|(_, path, _)| {
            path.segments
                .last()
                .is_some_and(|segment| segment.ident == "Drop")
        }) {
            self.output.custom_drop_types.push(owner.clone());
        }
        let scope = node.trait_.as_ref().map_or_else(
            || owner.clone(),
            |(_, path, _)| format!("<{owner} as {}>", path.to_token_stream()),
        );
        self.scopes.push(scope);
        self.inherited_cfg.push(cfg_attributes(&node.attrs));
        for item in &node.items {
            self.visit_impl_item(item);
        }
        self.inherited_cfg.pop();
        self.scopes.pop();
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        let name = node.sig.ident.to_string();
        let id = self.add_symbol(
            &name,
            "method",
            node.span(),
            Some(node.sig.to_token_stream().to_string()),
            &node.attrs,
        );
        self.annotate_function(&id, &node.sig, &node.attrs);
        if node.sig.asyncness.is_some() {
            self.output.async_functions.insert(id.clone());
        }
        self.output
            .snippets
            .insert(id.clone(), self.snippet(node.span()));
        self.current_functions.push(id);
        self.function_aliases.push(HashMap::new());
        self.borrowed_bindings
            .push(signature_borrowed_bindings(&node.sig));
        visit::visit_block(self, &node.block);
        self.borrowed_bindings.pop();
        self.function_aliases.pop();
        self.current_functions.pop();
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        let name = node.sig.ident.to_string();
        let id = self.add_symbol(
            &name,
            "trait_method",
            node.span(),
            Some(node.sig.to_token_stream().to_string()),
            &node.attrs,
        );
        self.annotate_function(&id, &node.sig, &node.attrs);
        if node.sig.asyncness.is_some() {
            self.output.async_functions.insert(id.clone());
        }
        if let Some(block) = &node.default {
            self.output
                .snippets
                .insert(id.clone(), self.snippet(node.span()));
            self.current_functions.push(id);
            self.function_aliases.push(HashMap::new());
            self.borrowed_bindings
                .push(signature_borrowed_bindings(&node.sig));
            visit::visit_block(self, block);
            self.borrowed_bindings.pop();
            self.function_aliases.pop();
            self.current_functions.pop();
        }
    }

    fn visit_item_trait(&mut self, node: &'ast syn::ItemTrait) {
        self.add_symbol(
            &node.ident.to_string(),
            "trait",
            node.span(),
            None,
            &node.attrs,
        );
        self.scopes.push(node.ident.to_string());
        self.inherited_cfg.push(cfg_attributes(&node.attrs));
        for item in &node.items {
            self.visit_trait_item(item);
        }
        self.inherited_cfg.pop();
        self.scopes.pop();
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        let id = self.add_symbol(
            &node.ident.to_string(),
            "struct",
            node.span(),
            None,
            &node.attrs,
        );
        for (index, field) in node.fields.iter().enumerate() {
            let mut names = Vec::new();
            collect_owned_types(&field.ty, &mut Vec::new(), &mut names);
            for (target, wrappers) in names {
                self.output.ownership.push(PendingOwnership {
                    source: id.clone(),
                    target,
                    target_symbol_hint: None,
                    wrappers,
                    field_name: Some(
                        field
                            .ident
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| index.to_string()),
                    ),
                    span: source_span(self.relative_path, field.span()),
                    generated_origin: None,
                });
            }
        }
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        let id = self.add_symbol(
            &node.ident.to_string(),
            "enum",
            node.span(),
            None,
            &node.attrs,
        );
        for variant in &node.variants {
            for (index, field) in variant.fields.iter().enumerate() {
                let mut names = Vec::new();
                collect_owned_types(&field.ty, &mut Vec::new(), &mut names);
                for (target, wrappers) in names {
                    self.output.ownership.push(PendingOwnership {
                        source: id.clone(),
                        target,
                        target_symbol_hint: None,
                        wrappers,
                        field_name: Some(format!(
                            "{}::{}",
                            variant.ident,
                            field
                                .ident
                                .as_ref()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| index.to_string())
                        )),
                        span: source_span(self.relative_path, field.span()),
                        generated_origin: None,
                    });
                }
            }
        }
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let (Some(source), syn::Expr::Path(path)) =
            (self.current_functions.last(), node.func.as_ref())
        {
            let lexical_target = path
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect::<Vec<_>>()
                .join("::");
            let alias_target = self
                .function_aliases
                .last()
                .and_then(|aliases| aliases.get(&lexical_target))
                .cloned();
            let lexical_dispatch = if path.qself.is_some() {
                "qualified_type"
            } else if path.path.leading_colon.is_some() {
                "absolute_direct"
            } else {
                "direct"
            };
            let (target, target_symbol_hint, dispatch) = match alias_target {
                Some(CallableAlias::Path(target)) => (target, None, "function_pointer".to_string()),
                Some(CallableAlias::Symbol(symbol_id)) => {
                    (lexical_target, Some(symbol_id), "closure".to_string())
                }
                None => (lexical_target, None, lexical_dispatch.to_string()),
            };
            let event_target = target.clone();
            self.output.calls.push(PendingCall {
                source: source.clone(),
                target,
                target_symbol_hint,
                dispatch,
                span: source_span(self.relative_path, node.span()),
                callee_span: source_span(self.relative_path, node.func.span()),
                receiver: None,
                arguments: node
                    .args
                    .iter()
                    .map(|argument| argument.to_token_stream().to_string())
                    .collect(),
            });
            let leaf = event_target.rsplit("::").next().unwrap_or(&event_target);
            if matches!(leaf, "serialize" | "encode" | "to_vec" | "from_iter") {
                self.output.events.push(StaticEvent {
                    symbol_id: source.clone(),
                    kind: format!("call:{leaf}"),
                    span: source_span(self.relative_path, node.span()),
                    loop_depth: self.loop_depth,
                    detail: json!({"target":event_target}),
                });
            }
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if let Some(source) = self.current_functions.last() {
            let self_method = matches!(node.receiver.as_ref(), syn::Expr::Path(path) if path.path.is_ident("self"));
            self.output.calls.push(PendingCall {
                source: source.clone(),
                target: node.method.to_string(),
                target_symbol_hint: None,
                dispatch: if self_method { "self_method" } else { "method" }.to_string(),
                span: source_span(self.relative_path, node.span()),
                callee_span: source_span(self.relative_path, node.method.span()),
                receiver: Some(node.receiver.to_token_stream().to_string()),
                arguments: node
                    .args
                    .iter()
                    .map(|argument| argument.to_token_stream().to_string())
                    .collect(),
            });
            let method = node.method.to_string();
            if matches!(
                method.as_str(),
                "split_off"
                    | "split_at"
                    | "clone"
                    | "collect"
                    | "to_vec"
                    | "push"
                    | "push_back"
                    | "insert"
                    | "entry"
                    | "or_insert"
                    | "or_insert_with"
                    | "or_default"
                    | "extend"
                    | "retain"
                    | "snapshot"
                    | "serialize"
                    | "encode"
                    | "iter"
                    | "into_iter"
                    | "drain"
            ) {
                self.output.events.push(StaticEvent {
                    symbol_id: source.clone(),
                    kind: format!("method:{method}"),
                    span: source_span(self.relative_path, node.span()),
                    loop_depth: self.loop_depth,
                    detail: json!({
                        "receiver": node.receiver.to_token_stream().to_string(),
                        "arguments": node.args.iter().map(|argument| argument.to_token_stream().to_string()).collect::<Vec<_>>()
                    }),
                });
            }
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_closure(&mut self, node: &'ast syn::ExprClosure) {
        self.closure_counter += 1;
        let name = format!("{{closure#{}}}", self.closure_counter);
        let id = self.add_symbol(&name, "closure", node.span(), None, &[]);
        self.output
            .snippets
            .insert(id.clone(), self.snippet(node.span()));
        if let Some(binding) = self.pending_closure_binding.take()
            && let Some(aliases) = self.function_aliases.last_mut()
        {
            aliases.insert(binding, CallableAlias::Symbol(id.clone()));
        }
        self.current_functions.push(id);
        self.function_aliases.push(HashMap::new());
        self.borrowed_bindings.push(
            node.inputs
                .iter()
                .filter(|pattern| pattern_declares_reference(pattern))
                .filter_map(pattern_binding_name)
                .collect(),
        );
        visit::visit_expr(self, &node.body);
        self.borrowed_bindings.pop();
        self.function_aliases.pop();
        self.current_functions.pop();
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        if let syn::Pat::Ident(binding) = &node.pat
            && let Some(init) = &node.init
        {
            if let Some(target) = callable_path(init.expr.as_ref())
                && let Some(aliases) = self.function_aliases.last_mut()
            {
                aliases.insert(binding.ident.to_string(), CallableAlias::Path(target));
            } else if matches!(init.expr.as_ref(), syn::Expr::Closure(_)) {
                self.pending_closure_binding = Some(binding.ident.to_string());
            }
        }
        if let Some(binding) = pattern_binding_name(&node.pat)
            && let Some(bindings) = self.borrowed_bindings.last_mut()
        {
            let borrowed = pattern_declares_reference(&node.pat)
                || node
                    .init
                    .as_ref()
                    .is_some_and(|init| matches!(init.expr.as_ref(), syn::Expr::Reference(_)));
            if borrowed {
                bindings.insert(binding.clone());
            } else {
                bindings.remove(&binding);
            }
        }
        visit::visit_local(self, node);
        self.pending_closure_binding = None;
    }

    fn visit_expr_assign(&mut self, node: &'ast syn::ExprAssign) {
        if let syn::Expr::Path(destination) = node.left.as_ref()
            && destination.path.segments.len() == 1
            && let Some(target) = callable_path(node.right.as_ref())
            && let Some(aliases) = self.function_aliases.last_mut()
        {
            aliases.insert(
                destination.path.segments[0].ident.to_string(),
                CallableAlias::Path(target),
            );
        }
        if let syn::Expr::Path(destination) = node.left.as_ref()
            && destination.path.segments.len() == 1
            && let Some(bindings) = self.borrowed_bindings.last_mut()
        {
            let binding = destination.path.segments[0].ident.to_string();
            if matches!(node.right.as_ref(), syn::Expr::Reference(_)) {
                bindings.insert(binding);
            }
        }
        visit::visit_expr_assign(self, node);
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        let borrowed = self.expression_is_borrowed(&node.expr);
        self.visit_expr(&node.expr);
        self.pattern_borrowed_context.push(borrowed);
        for arm in &node.arms {
            self.visit_arm(arm);
        }
        self.pattern_borrowed_context.pop();
    }

    fn visit_pat_struct(&mut self, node: &'ast syn::PatStruct) {
        let mut bindings = Vec::new();
        let mut moved_fields = Vec::new();
        let behind_reference = self
            .pattern_borrowed_context
            .last()
            .copied()
            .unwrap_or(false);
        for field in &node.fields {
            let before = bindings.len();
            collect_by_value_bindings(&field.pat, behind_reference, &mut bindings);
            if bindings.len() > before {
                let member = field.member.to_token_stream().to_string().replace(' ', "");
                moved_fields.push(member.clone());
                if let Some(owner) = node.path.segments.last() {
                    moved_fields.push(format!("{}::{member}", owner.ident));
                }
            }
        }
        if !bindings.is_empty() {
            self.output.owned_patterns.push(OwnedPatternUse {
                source_symbol_id: self.current_functions.last().cloned(),
                target: node.path.to_token_stream().to_string().replace(' ', ""),
                span: source_span(self.relative_path, node.span()),
                by_value_bindings: bindings,
                moved_fields,
            });
        }
        visit::visit_pat_struct(self, node);
    }

    fn visit_pat_tuple_struct(&mut self, node: &'ast syn::PatTupleStruct) {
        let mut bindings = Vec::new();
        let mut moved_fields = Vec::new();
        let behind_reference = self
            .pattern_borrowed_context
            .last()
            .copied()
            .unwrap_or(false);
        for (index, element) in node.elems.iter().enumerate() {
            let before = bindings.len();
            collect_by_value_bindings(element, behind_reference, &mut bindings);
            if bindings.len() > before {
                moved_fields.push(index.to_string());
                if let Some(owner) = node.path.segments.last() {
                    moved_fields.push(format!("{}::{index}", owner.ident));
                }
            }
        }
        if !bindings.is_empty() {
            self.output.owned_patterns.push(OwnedPatternUse {
                source_symbol_id: self.current_functions.last().cloned(),
                target: node.path.to_token_stream().to_string().replace(' ', ""),
                span: source_span(self.relative_path, node.span()),
                by_value_bindings: bindings,
                moved_fields,
            });
        }
        visit::visit_pat_tuple_struct(self, node);
    }

    fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
        if let Some(source) = self.current_functions.last() {
            self.output.events.push(StaticEvent {
                symbol_id: source.clone(),
                kind: "loop:for".to_string(),
                span: source_span(self.relative_path, node.span()),
                loop_depth: self.loop_depth + 1,
                detail: json!({"iterator":node.expr.to_token_stream().to_string()}),
            });
        }
        self.loop_depth += 1;
        visit::visit_expr_for_loop(self, node);
        self.loop_depth -= 1;
    }

    fn visit_expr_while(&mut self, node: &'ast syn::ExprWhile) {
        if let Some(source) = self.current_functions.last() {
            self.output.events.push(StaticEvent {
                symbol_id: source.clone(),
                kind: "loop:while".to_string(),
                span: source_span(self.relative_path, node.span()),
                loop_depth: self.loop_depth + 1,
                detail: json!({"condition":node.cond.to_token_stream().to_string()}),
            });
        }
        self.loop_depth += 1;
        visit::visit_expr_while(self, node);
        self.loop_depth -= 1;
    }

    fn visit_expr_loop(&mut self, node: &'ast syn::ExprLoop) {
        if let Some(source) = self.current_functions.last() {
            self.output.events.push(StaticEvent {
                symbol_id: source.clone(),
                kind: "loop:loop".to_string(),
                span: source_span(self.relative_path, node.span()),
                loop_depth: self.loop_depth + 1,
                detail: json!({}),
            });
        }
        self.loop_depth += 1;
        visit::visit_expr_loop(self, node);
        self.loop_depth -= 1;
    }

    fn visit_expr_tuple(&mut self, node: &'ast syn::ExprTuple) {
        if let Some(source) = self.current_functions.last() {
            self.output.events.push(StaticEvent {
                symbol_id: source.clone(),
                kind: "materialize:tuple".to_string(),
                span: source_span(self.relative_path, node.span()),
                loop_depth: self.loop_depth,
                detail: json!({"arity":node.elems.len()}),
            });
        }
        visit::visit_expr_tuple(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let name = node
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect::<Vec<_>>()
            .join("::");
        let leaf = node
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string());
        if leaf.as_deref().is_some_and(|leaf| {
            matches!(
                leaf,
                "assert"
                    | "assert_eq"
                    | "assert_ne"
                    | "debug_assert"
                    | "debug_assert_eq"
                    | "debug_assert_ne"
            )
        }) && let Some(source_symbol_id) = self.current_functions.last()
            && let Ok(arguments) =
                syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated
                    .parse2(node.tokens.clone())
        {
            let mut collector = MacroCallCollector {
                source_symbol_id,
                relative_path: self.relative_path,
                calls: Vec::new(),
            };
            for argument in &arguments {
                collector.visit_expr(argument);
            }
            self.output.calls.extend(collector.calls);
        }
        self.output
            .macro_origins
            .push((name, source_span(self.relative_path, node.span())));
        if let Some(source) = self.current_functions.last()
            && node
                .path
                .segments
                .last()
                .is_some_and(|segment| segment.ident == "vec")
        {
            self.output.events.push(StaticEvent {
                symbol_id: source.clone(),
                kind: "macro:vec".to_string(),
                span: source_span(self.relative_path, node.span()),
                loop_depth: self.loop_depth,
                detail: json!({"tokens": node.tokens.to_string()}),
            });
        }
        visit::visit_macro(self, node);
    }
}

fn signature_borrowed_bindings(signature: &syn::Signature) -> HashSet<String> {
    signature
        .inputs
        .iter()
        .filter_map(|input| match input {
            syn::FnArg::Receiver(receiver) if receiver.reference.is_some() => {
                Some("self".to_string())
            }
            syn::FnArg::Typed(typed)
                if matches!(typed.ty.as_ref(), syn::Type::Reference(_))
                    || pattern_declares_reference(&typed.pat) =>
            {
                pattern_binding_name(&typed.pat)
            }
            _ => None,
        })
        .collect()
}

fn pattern_binding_name(pattern: &syn::Pat) -> Option<String> {
    match pattern {
        syn::Pat::Ident(binding) => Some(binding.ident.to_string()),
        syn::Pat::Type(typed) => pattern_binding_name(&typed.pat),
        syn::Pat::Paren(paren) => pattern_binding_name(&paren.pat),
        _ => None,
    }
}

fn pattern_declares_reference(pattern: &syn::Pat) -> bool {
    match pattern {
        syn::Pat::Ident(binding) => binding.by_ref.is_some(),
        syn::Pat::Reference(_) => true,
        syn::Pat::Type(typed) => {
            matches!(typed.ty.as_ref(), syn::Type::Reference(_))
                || pattern_declares_reference(&typed.pat)
        }
        syn::Pat::Paren(paren) => pattern_declares_reference(&paren.pat),
        _ => false,
    }
}

fn callable_path(expression: &syn::Expr) -> Option<String> {
    match expression {
        syn::Expr::Path(path) => Some(
            path.path
                .segments
                .iter()
                .map(|segment| segment.ident.to_string())
                .collect::<Vec<_>>()
                .join("::"),
        ),
        syn::Expr::Cast(cast) => callable_path(&cast.expr),
        syn::Expr::Paren(paren) => callable_path(&paren.expr),
        syn::Expr::Reference(reference) => callable_path(&reference.expr),
        syn::Expr::Group(group) => callable_path(&group.expr),
        _ => None,
    }
}

fn collect_by_value_bindings(pattern: &syn::Pat, behind_reference: bool, out: &mut Vec<String>) {
    match pattern {
        syn::Pat::Ident(binding) => {
            if !behind_reference && binding.by_ref.is_none() {
                out.push(binding.ident.to_string());
            }
            if let Some((_, nested)) = &binding.subpat {
                collect_by_value_bindings(
                    nested,
                    behind_reference || binding.by_ref.is_some(),
                    out,
                );
            }
        }
        syn::Pat::Reference(reference) => {
            collect_by_value_bindings(&reference.pat, true, out);
        }
        syn::Pat::Struct(value) => {
            for field in &value.fields {
                collect_by_value_bindings(&field.pat, behind_reference, out);
            }
        }
        syn::Pat::Tuple(value) => {
            for element in &value.elems {
                collect_by_value_bindings(element, behind_reference, out);
            }
        }
        syn::Pat::TupleStruct(value) => {
            for element in &value.elems {
                collect_by_value_bindings(element, behind_reference, out);
            }
        }
        syn::Pat::Slice(value) => {
            for element in &value.elems {
                collect_by_value_bindings(element, behind_reference, out);
            }
        }
        syn::Pat::Type(value) => collect_by_value_bindings(&value.pat, behind_reference, out),
        syn::Pat::Or(value) => {
            for case in &value.cases {
                collect_by_value_bindings(case, behind_reference, out);
            }
        }
        syn::Pat::Paren(value) => collect_by_value_bindings(&value.pat, behind_reference, out),
        _ => {}
    }
}

fn source_span(file: &str, span: Span) -> SourceSpan {
    let start = span.start();
    let end = span.end();
    SourceSpan {
        file: file.to_string(),
        start_line: start.line as u32,
        start_column: start.column as u32,
        end_line: end.line as u32,
        end_column: end.column as u32,
    }
}

fn derive_names(attrs: &[syn::Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("derive"))
        .filter_map(|attr| {
            let syn::Meta::List(list) = &attr.meta else {
                return None;
            };
            Some(
                list.tokens
                    .to_string()
                    .split(',')
                    .map(|value| {
                        value
                            .chars()
                            .filter(|ch| !ch.is_whitespace())
                            .collect::<String>()
                    })
                    .filter(|v| !v.is_empty())
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .collect()
}

fn cfg_attributes(attrs: &[syn::Attribute]) -> Vec<String> {
    attrs
        .iter()
        .filter(|attribute| {
            attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr")
        })
        .map(|attribute| attribute.meta.to_token_stream().to_string())
        .collect()
}

fn type_display(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(path) => path
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect::<Vec<_>>()
            .join("::"),
        syn::Type::Reference(reference) => type_display(&reference.elem),
        syn::Type::Paren(paren) => type_display(&paren.elem),
        _ => format!("{:?}", ty),
    }
}

fn is_inert_rust_attribute(attribute: &syn::Attribute) -> bool {
    let leaf = attribute
        .path()
        .segments
        .last()
        .map(|segment| segment.ident.to_string())
        .unwrap_or_default();
    is_inert_rust_attribute_name(&leaf)
}

fn is_inert_rust_attribute_name(leaf: &str) -> bool {
    matches!(
        leaf,
        "derive"
            | "cfg"
            | "cfg_attr"
            | "repr"
            | "doc"
            | "allow"
            | "warn"
            | "deny"
            | "forbid"
            | "deprecated"
            | "must_use"
            | "non_exhaustive"
            | "path"
            | "no_mangle"
            | "unsafe_no_mangle"
            | "export_name"
            | "link"
            | "link_name"
            | "inline"
            | "cold"
            | "track_caller"
            | "target_feature"
            | "test"
            | "bench"
            | "should_panic"
            | "ignore"
            | "used"
            | "global_allocator"
            | "panic_handler"
            | "alloc_error_handler"
            | "crate_name"
            | "crate_type"
            | "feature"
            | "recursion_limit"
            | "type_length_limit"
            | "windows_subsystem"
            | "no_std"
            | "no_main"
            | "serde"
            | "bincode"
            | "prost"
            | "protobuf"
    )
}

/// A proc macro may deliberately accept a token grammar that is not valid Rust
/// syntax (for example `duplicate_item` placeholders). Only permit a partial
/// snapshot when the whole file is a balanced token stream and it contains a
/// non-inert attribute; ordinary syntax errors continue to fail closed.
fn contains_non_inert_attribute_tokens(source: &str) -> bool {
    let Ok(tokens) = source.parse::<proc_macro2::TokenStream>() else {
        return false;
    };
    fn visit(stream: proc_macro2::TokenStream) -> bool {
        let tokens = stream.into_iter().collect::<Vec<_>>();
        for (index, token) in tokens.iter().enumerate() {
            if matches!(token, proc_macro2::TokenTree::Punct(punct) if punct.as_char() == '#')
                && let Some(proc_macro2::TokenTree::Group(group)) = tokens.get(index + 1)
                && group.delimiter() == proc_macro2::Delimiter::Bracket
                && let Some(proc_macro2::TokenTree::Ident(name)) = group.stream().into_iter().next()
                && !is_inert_rust_attribute_name(&name.to_string())
            {
                return true;
            }
            if let proc_macro2::TokenTree::Group(group) = token
                && visit(group.stream())
            {
                return true;
            }
        }
        false
    }
    visit(tokens)
}

fn collect_owned_types(
    ty: &syn::Type,
    wrappers: &mut Vec<String>,
    out: &mut Vec<(String, Vec<String>)>,
) {
    match ty {
        syn::Type::Path(path) => {
            let Some(segment) = path.path.segments.last() else {
                return;
            };
            let name = segment.ident.to_string();
            if let syn::PathArguments::AngleBracketed(args) = &segment.arguments {
                wrappers.push(name);
                for arg in &args.args {
                    if let syn::GenericArgument::Type(inner) = arg {
                        collect_owned_types(inner, wrappers, out);
                    }
                }
                wrappers.pop();
            } else if !is_scalar_type(&name) {
                out.push((type_display(ty), wrappers.clone()));
            }
        }
        syn::Type::Tuple(tuple) => {
            for elem in &tuple.elems {
                collect_owned_types(elem, wrappers, out);
            }
        }
        syn::Type::Array(array) => collect_owned_types(&array.elem, wrappers, out),
        syn::Type::Paren(paren) => collect_owned_types(&paren.elem, wrappers, out),
        syn::Type::Reference(_) | syn::Type::Ptr(_) => {}
        _ => {}
    }
}

fn is_scalar_type(name: &str) -> bool {
    matches!(
        name,
        "bool"
            | "char"
            | "str"
            | "usize"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "f32"
            | "f64"
    )
}

async fn attach_parser_symbol_ids(
    pool: &PgPool,
    project_id: i32,
    bundle: &mut SnapshotBundle,
) -> Result<(), String> {
    let parser_symbols = sqlx::query_as::<_, (i64, i64, String, i32, i32, Option<String>)>(
        "SELECT fs.id,fs.file_id,fs.name,fs.start_line,fs.end_line,fs.scope_path \
         FROM file_symbols fs JOIN indexed_files f ON f.id=fs.file_id \
         WHERE f.project_id=$1",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("join canonical parser symbols: {e}"))?;
    for symbol in &mut bundle.symbols {
        let Some(file_id) = symbol.file_id else {
            continue;
        };
        let definition_line = symbol
            .definition_span
            .as_ref()
            .map(|span| span.start_line as i32);
        let matched = parser_symbols
            .iter()
            .filter(|(_, parser_file, name, _, _, _)| {
                *parser_file == file_id && name == &symbol.name
            })
            .min_by_key(|(_, _, _, start, end, scope)| {
                let line_distance = definition_line.map_or(0, |line| {
                    if *start <= line && line <= *end {
                        0
                    } else {
                        (line - *start).unsigned_abs()
                    }
                });
                let scope_penalty = if scope
                    .as_ref()
                    .is_some_and(|scope| symbol.qualified_name.ends_with(scope))
                {
                    0
                } else {
                    1
                };
                (line_distance, scope_penalty)
            });
        if let Some((parser_id, _, _, _, _, scope)) = matched {
            symbol.parser_symbol_id = Some(*parser_id);
            if let Some(scope) = scope.as_ref().filter(|scope| !scope.is_empty()) {
                symbol.qualified_name = scope.clone();
            }
        }
    }
    Ok(())
}

async fn attach_benchmark_evidence(
    pool: &PgPool,
    project_id: i32,
    bundle: &mut SnapshotBundle,
) -> Result<(), String> {
    let samples = sqlx::query_as::<_, (i64, String, Option<i64>, String, String, String, f64, Value)>(
        "SELECT e.id,e.slug,r.hypothesis_id,s.metric_name,s.arm,r.arm_kind,s.value,s.dimensions \
         FROM experiment_samples s \
         JOIN experiment_runs r ON r.id=s.run_id \
         JOIN experiments e ON e.id=r.experiment_id \
         WHERE e.project_id=$1 AND NOT s.is_warmup \
           AND (lower(s.metric_name) LIKE '%rss%' OR lower(s.metric_name) LIKE '%alloc%') \
           AND s.dimensions <> '{}'::jsonb",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("load benchmark slope evidence: {e}"))?;
    type BenchmarkGroup = (i64, String, Option<i64>, String);
    type BenchmarkArm = (String, String);
    let mut groups =
        BTreeMap::<BenchmarkGroup, BTreeMap<BenchmarkArm, Vec<(f64, f64, String)>>>::new();
    for (experiment_id, slug, hypothesis_id, metric, arm, arm_kind, value, dimensions) in samples {
        let x = ["input_depth", "traversal_depth", "input_nodes", "nodes"]
            .iter()
            .find_map(|key| {
                dimensions
                    .get(key)
                    .and_then(Value::as_f64)
                    .map(|value| (value, *key))
            });
        if let Some((x, dimension)) = x {
            groups
                .entry((experiment_id, slug.clone(), hypothesis_id, metric))
                .or_default()
                .entry((arm, arm_kind))
                .or_default()
                .push((x, value, dimension.to_string()));
        }
    }
    for ((experiment_id, slug, hypothesis_id, metric), arms) in groups {
        let arm_slopes = arms
            .into_iter()
            .filter_map(|((label, kind), points)| {
                let numeric = points.iter().map(|(x, y, _)| (*x, *y)).collect::<Vec<_>>();
                let slope = linear_slope(&numeric)?;
                let min_x = numeric
                    .iter()
                    .map(|point| point.0)
                    .fold(f64::INFINITY, f64::min);
                let max_x = numeric
                    .iter()
                    .map(|point| point.0)
                    .fold(f64::NEG_INFINITY, f64::max);
                Some((
                    label,
                    kind,
                    slope,
                    points.len(),
                    min_x,
                    max_x,
                    points[0].2.clone(),
                ))
            })
            .collect::<Vec<_>>();
        if arm_slopes.is_empty() {
            continue;
        }
        let control = arm_slopes
            .iter()
            .find(|(_, kind, _, _, _, _, _)| kind == "control");
        let comparisons = arm_slopes
            .iter()
            .filter(|(_,kind,_,_,_,_,_)|kind == "treatment")
            .filter_map(|treatment|control.map(|control|(control,treatment)))
            .map(|(control,treatment)|json!({
                "control_arm":control.0,"control_slope":control.2,
                "treatment_arm":treatment.0,"treatment_slope":treatment.2,
                "absolute_slope_change":treatment.2-control.2,
                "relative_slope_change":if control.2.abs()>f64::EPSILON {Some((treatment.2-control.2)/control.2.abs())} else {None}
            }))
            .collect::<Vec<_>>();
        let slope_values = arm_slopes.iter().map(|arm| arm.2).collect::<Vec<_>>();
        let min = slope_values.iter().copied().fold(f64::INFINITY, f64::min);
        let max = slope_values
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        bundle.findings.push(finding(
            "traversal_complexity_memory_slope",
            None,
            if max > min * 1.25 { "high" } else { "info" },
            0.98,
            "Measured traversal memory slope",
            "Stored benchmark samples include an input-size dimension, allowing a measured before/after RSS or allocation slope comparison.",
            Vec::new(),
            None,
            json!({
                "experiment_id":experiment_id,"experiment_slug":slug,
                "hypothesis_id":hypothesis_id,"metric": metric,
                "slopes":arm_slopes.into_iter().map(|(label,kind,slope,samples,min_x,max_x,dimension)|json!({"arm":label,"arm_kind":kind,"slope":slope,"sample_count":samples,"input_dimension":dimension,"input_range":[min_x,max_x]})).collect::<Vec<_>>(),
                "control_treatment_comparisons":comparisons,
                "best_slope": min,
                "worst_slope": max,
                "relative_slope_reduction": if max.abs() > f64::EPSILON { Some((max-min)/max.abs()) } else { None },
                "evidence_source": "experiment_samples.dimensions"
            }),
        ));
    }
    Ok(())
}

fn linear_slope(points: &[(f64, f64)]) -> Option<f64> {
    if points.len() < 2 {
        return None;
    }
    let n = points.len() as f64;
    let mean_x = points.iter().map(|p| p.0).sum::<f64>() / n;
    let mean_y = points.iter().map(|p| p.1).sum::<f64>() / n;
    let covariance = points
        .iter()
        .map(|(x, y)| (x - mean_x) * (y - mean_y))
        .sum::<f64>();
    let variance = points
        .iter()
        .map(|(x, _)| (x - mean_x).powi(2))
        .sum::<f64>();
    (variance > f64::EPSILON).then_some(covariance / variance)
}

async fn generic_bundle(
    pool: &PgPool,
    project_id: i32,
    language: &str,
    sources: &[&IndexedSource],
    request: &AnalysisRequest,
    project_config: &ProjectAnalysisOverride,
) -> Result<SnapshotBundle, String> {
    let selected_file_ids = sources
        .iter()
        .map(|source| source.file_id)
        .collect::<Vec<_>>();
    let rows = sqlx::query_as::<_, (i64, i64, String, String, String, String, i32, i32, Option<String>)>(
        "SELECT fs.id,fs.file_id,fs.name,COALESCE(fs.scope_path,fs.name),fs.kind,f.relative_path,fs.start_line,fs.end_line,fs.signature \
         FROM file_symbols fs JOIN indexed_files f ON f.id=fs.file_id \
         WHERE f.project_id=$1 AND f.language=$2 AND fs.file_id = ANY($3::bigint[]) \
           AND fs.kind IN ('function','method','lambda') \
         ORDER BY f.relative_path,COALESCE(fs.scope_path,fs.name),fs.signature NULLS FIRST,fs.start_line",
    )
    .bind(project_id)
    .bind(language)
    .bind(&selected_file_ids)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("load {language} symbols: {e}"))?;
    let mut occurrences = HashMap::<String, usize>::new();
    let symbols = rows
        .into_iter()
        .map(
            |(parser_id, file_id, name, qualified, kind, path, start, end, signature)| {
                let base = format!(
                    "{path}\0{qualified}\0{kind}\0{}",
                    signature.as_deref().unwrap_or("")
                );
                let occurrence = occurrences.entry(base.clone()).or_default();
                let symbol_id = stable_id(language, &format!("{base}\0{occurrence}"));
                *occurrence += 1;
                SemanticSymbol {
                    symbol_id,
                    parser_symbol_id: Some(parser_id),
                    file_id: Some(file_id),
                    language: language.to_string(),
                    name,
                    qualified_name: qualified,
                    kind,
                    relative_path: Some(path.clone()),
                    definition_span: Some(SourceSpan {
                        file: path,
                        start_line: start.max(1) as u32,
                        start_column: 0,
                        end_line: end.max(start) as u32,
                        end_column: 0,
                    }),
                    cfg_context: json!({}),
                    generated_origin: None,
                    signature,
                    evidence: json!({"engine":"pgmcp-parser", "compiler_resolved":false}),
                }
            },
        )
        .collect::<Vec<_>>();
    let by_parser = symbols
        .iter()
        .filter_map(|s| s.parser_symbol_id.map(|id| (id, s.symbol_id.clone())))
        .collect::<HashMap<_, _>>();
    let symbol_by_id = symbols
        .iter()
        .map(|symbol| (symbol.symbol_id.as_str(), symbol))
        .collect::<HashMap<_, _>>();
    let raw_edges = crate::db::queries::list_call_edges_for_project(pool, project_id)
        .await
        .map_err(|e| format!("load call edges: {e}"))?;
    let edges = raw_edges
        .into_iter()
        .filter_map(|raw| {
            let source = raw.source_symbol_id.and_then(|id| by_parser.get(&id))?;
            let target = raw
                .target_symbol_id
                .and_then(|id| by_parser.get(&id))
                .cloned();
            Some(edge(
                source,
                target,
                Some(raw.target_raw),
                "call",
                Some(SourceSpan {
                    file: symbol_by_id
                        .get(source.as_str())
                        .and_then(|symbol| symbol.relative_path.clone())
                        .unwrap_or_default(),
                    start_line: raw.source_line.max(1) as u32,
                    start_column: 0,
                    end_line: raw.source_line.max(1) as u32,
                    end_column: 0,
                }),
                None,
                raw.resolution_kind.as_deref().unwrap_or("unresolved"),
                raw.resolution_confidence.unwrap_or(0.0),
                json!({"engine":"pgmcp-symbol-resolver"}),
            ))
        })
        .collect::<Vec<_>>();
    let trusted = edges
        .iter()
        .filter(|e| e.confidence >= 0.9 && e.target_symbol_id.is_some())
        .collect::<Vec<_>>();
    let mut findings = Vec::new();
    for component in cyclic_components(&symbol_by_id, &trusted) {
        let anchor = component
            .first()
            .and_then(|id| symbol_by_id.get(id.as_str()))
            .copied();
        let component_set = component.iter().map(String::as_str).collect::<HashSet<_>>();
        let internal = trusted
            .iter()
            .copied()
            .filter(|edge| {
                component_set.contains(edge.source_symbol_id.as_str())
                    && edge
                        .target_symbol_id
                        .as_deref()
                        .is_some_and(|target| component_set.contains(target))
            })
            .collect::<Vec<_>>();
        let cycle = cycle_edge_witness(&component, &internal);
        let cycle_witness = cycle
            .iter()
            .map(|edge|json!({
                "source_symbol_id":edge.source_symbol_id,"target_symbol_id":edge.target_symbol_id,
                "call_site_span":edge.call_site_span,"resolution_status":edge.resolution_status,
                "stale_edge":false
            }))
            .collect::<Vec<_>>();
        let member_facts = component
            .iter()
            .filter_map(|id| symbol_by_id.get(id.as_str()))
            .map(|symbol| {
                json!({
                    "symbol_id":symbol.symbol_id,"fully_qualified_name":symbol.qualified_name,
                    "definition_span":symbol.definition_span,"cfg_context":symbol.cfg_context,
                    "generated_source_origin":symbol.generated_origin
                })
            })
            .collect::<Vec<_>>();
        let edge_facts = internal
            .iter()
            .map(|edge| json!({
                "source_symbol_id":edge.source_symbol_id,"target_symbol_id":edge.target_symbol_id,
                "call_site_span":edge.call_site_span,"dispatch_kind":edge.dispatch_kind,
                "resolution_status":edge.resolution_status,"confidence":edge.confidence,
                "stale_edge":false
            }))
            .collect::<Vec<_>>();
        let kind = if component.len() == 1 {
            "direct"
        } else {
            "mutual"
        };
        findings.push(finding(
            "typed_interprocedural_scc",
            anchor.map(|symbol| symbol.symbol_id.clone()),
            "medium",
            internal.iter().map(|edge| edge.confidence).fold(1.0_f64, f64::min),
            "Resolved recursive call component",
            "The language-neutral parser/resolver found an identity-resolved call SCC; the coverage record distinguishes this evidence from compiler dispatch.",
            cycle_witness.clone(),
            internal.first().and_then(|edge| edge.call_site_span.clone()).or_else(||anchor.and_then(|symbol|symbol.definition_span.clone())),
            json!({"recursion_kind":kind,"members":member_facts,"edges":edge_facts,"backend":"generic_parser_resolver","compiler_resolved":false,"stale_edges":false}),
        ));
        findings.push(finding(
            "stack_risk",
            anchor.map(|symbol| symbol.symbol_id.clone()),
            "high",
            0.8,
            "Input-dependent recursive component has an unknown stack bound",
            "The generic backend proves recursion reachability but cannot prove a decreasing language-specific measure, so native-stack depth remains input-controlled until bounded by evidence.",
            cycle_witness,
            internal.first().and_then(|edge| edge.call_site_span.clone()),
            json!({"members":component,"recursion_measure":"unknown","input_controlled":true,"maximum_known_test_depth":null,"native_stack":"unbounded_or_unknown","backend":"generic_parser_resolver"}),
        ));
    }
    let sink_ids = symbols
        .iter()
        .filter(|symbol| consensus_sink_category(&symbol.qualified_name, project_config).is_some())
        .map(|symbol| symbol.symbol_id.as_str())
        .collect::<HashSet<_>>();
    for source in &symbols {
        let symbol_path = if sink_ids.contains(source.symbol_id.as_str()) {
            vec![source.symbol_id.clone()]
        } else {
            let Some(path) = shortest_symbol_path(&source.symbol_id, &sink_ids, &trusted) else {
                continue;
            };
            path
        };
        let path = symbol_path
            .windows(2)
            .filter_map(|pair| {
                trusted.iter().copied().find(|edge| {
                    edge.source_symbol_id == pair[0]
                        && edge.target_symbol_id.as_deref() == Some(pair[1].as_str())
                })
            })
            .collect::<Vec<_>>();
        let terminal = symbol_path
            .last()
            .and_then(|id| symbol_by_id.get(id.as_str()))
            .copied()
            .unwrap_or(source);
        let surface = consensus_sink_category(&terminal.qualified_name, project_config)
            .unwrap_or_else(|| "configured_consensus_sink".to_string());
        findings.push(finding(
            "consensus_impact",
            Some(source.symbol_id.clone()),
            "high",
            path.iter().map(|edge| edge.confidence).fold(1.0_f64, f64::min),
            "Function reaches a consensus-sensitive surface",
            "Identity-resolved language-neutral call reachability connects this function to consensus selection, state hashing, serialization, cost accounting, or persistence.",
            path.iter().map(|edge|json!({"source_symbol_id":edge.source_symbol_id,"target_symbol_id":edge.target_symbol_id,"call_site_span":edge.call_site_span,"resolution_status":edge.resolution_status,"stale_edge":false})).collect(),
            path.first().and_then(|edge|edge.call_site_span.clone()).or_else(||source.definition_span.clone()),
            json!({
                "impact_surface": surface,
                "sink": terminal.qualified_name,
                "classification": "reachability_only",
                "change_semantics": consensus_change_semantics(&surface),
                "inference": true,
                "backend": "generic_parser_resolver"
            }),
        ));
    }
    let fingerprint_source = serde_json::to_string(&(
        "pgmcp-semantic-v1+generic-resolver",
        &request.execution_mode,
        project_config,
        sources
            .iter()
            .map(|source| (&source.relative_path, source.content_hash))
            .collect::<Vec<_>>(),
        symbols
            .iter()
            .map(|symbol| (&symbol.symbol_id, &symbol.definition_span))
            .collect::<Vec<_>>(),
        edges
            .iter()
            .map(|edge| (&edge.fingerprint, &edge.resolution_status))
            .collect::<Vec<_>>(),
    ))
    .unwrap_or_default();
    Ok(SnapshotBundle {
        language:language.to_string(),profile_name:"indexed".to_string(),
        source_fingerprint:stable_id("generic-snapshot",&fingerprint_source),
        analyzer_signature:"pgmcp-semantic-v1+generic-resolver".to_string(),execution_mode:request.execution_mode.clone(),
        capabilities:vec!["typed_interprocedural_scc".to_string(),"stack_risk".to_string(),"consensus_impact".to_string(),"campaign_audit".to_string()],
        coverage:Coverage{indexed_files:sources.len(),parsed_files:sources.len(),failed_files:0,skipped_unavailable_source:0,symbols:symbols.len(),resolved_edges:trusted.len(),unresolved_edges:edges.len().saturating_sub(trusted.len()),compiler_sidecar:"not_applicable".to_string(),limitations:vec!["generic backend uses parser/resolver identities and does not claim compiler dispatch, ownership/drop glue, generated-language lowering, or language-specific representation events".to_string()],..Coverage::default()},
        symbols,edges,findings
    })
}

#[derive(Debug, Clone, Copy)]
enum HarnessArgumentMode {
    Value,
    SharedReference,
    MutableReference,
    StrReference,
    SliceReference,
}

#[derive(Debug, Clone)]
struct HarnessArgument {
    input_type: String,
    mode: HarnessArgumentMode,
}

fn validate_equivalent_signatures(
    oracle: &syn::Signature,
    replacement: &syn::Signature,
) -> Result<(), String> {
    if !oracle.generics.params.is_empty()
        || oracle.generics.where_clause.is_some()
        || !replacement.generics.params.is_empty()
        || replacement.generics.where_clause.is_some()
    {
        return Err(
            "generic functions require a concrete monomorphic wrapper before harness generation"
                .to_string(),
        );
    }
    if oracle.constness.is_some() != replacement.constness.is_some()
        || oracle.abi.to_token_stream().to_string() != replacement.abi.to_token_stream().to_string()
    {
        return Err("oracle/replacement constness or ABI differs".to_string());
    }
    if oracle.inputs.len() != replacement.inputs.len() {
        return Err(format!(
            "oracle/replacement arity differs: {} versus {}",
            oracle.inputs.len(),
            replacement.inputs.len()
        ));
    }
    if oracle.asyncness.is_some() != replacement.asyncness.is_some() {
        return Err("oracle/replacement asyncness differs".to_string());
    }
    if oracle.unsafety.is_some() != replacement.unsafety.is_some() {
        return Err("oracle/replacement safety contract differs".to_string());
    }
    if oracle.variadic.is_some() || replacement.variadic.is_some() {
        return Err(
            "variadic functions are not supported by the generated Rust harness".to_string(),
        );
    }
    for (index, (left, right)) in oracle.inputs.iter().zip(&replacement.inputs).enumerate() {
        let left_shape = function_argument_shape(left);
        let right_shape = function_argument_shape(right);
        if left_shape != right_shape {
            return Err(format!(
                "oracle/replacement argument {index} differs: {left_shape} versus {right_shape}"
            ));
        }
    }
    let left_output = return_type(oracle);
    let right_output = return_type(replacement);
    if left_output != right_output {
        return Err(format!(
            "oracle/replacement return types differ: {left_output} versus {right_output}"
        ));
    }
    if left_output == "!" || left_output.starts_with("impl ") {
        return Err(
            "never-returning and opaque impl-Trait outputs require a concrete comparison wrapper"
                .to_string(),
        );
    }
    Ok(())
}

fn function_argument_shape(argument: &syn::FnArg) -> String {
    match argument {
        syn::FnArg::Receiver(receiver) => receiver.to_token_stream().to_string().replace(' ', ""),
        syn::FnArg::Typed(typed) => typed.ty.to_token_stream().to_string().replace(' ', ""),
    }
}

fn return_type(signature: &syn::Signature) -> String {
    match &signature.output {
        syn::ReturnType::Default => "()".to_string(),
        syn::ReturnType::Type(_, ty) => ty.to_token_stream().to_string(),
    }
}

fn harness_arguments(
    qualified_name: &str,
    signature: &syn::Signature,
) -> Result<Vec<HarnessArgument>, String> {
    let owner = qualified_name
        .rsplit_once("::")
        .map(|(owner, _)| owner)
        .unwrap_or("");
    let owner_type = if owner.starts_with('<') && owner.ends_with('>') {
        owner
            .trim_start_matches('<')
            .trim_end_matches('>')
            .split_once(" as ")
            .map(|(owner, _)| owner.trim())
            .unwrap_or(owner)
    } else {
        owner
    };
    signature
        .inputs
        .iter()
        .map(|argument| match argument {
            syn::FnArg::Receiver(receiver) => {
                if receiver.colon_token.is_some() {
                    return harness_typed_argument(&receiver.ty);
                }
                if owner_type.is_empty() {
                    return Err("method receiver has no recoverable owner type".to_string());
                }
                let mode = if receiver.reference.is_some() && receiver.mutability.is_some() {
                    HarnessArgumentMode::MutableReference
                } else if receiver.reference.is_some() {
                    HarnessArgumentMode::SharedReference
                } else {
                    HarnessArgumentMode::Value
                };
                Ok(HarnessArgument {
                    input_type: owner_type.to_string(),
                    mode,
                })
            }
            syn::FnArg::Typed(typed) => harness_typed_argument(&typed.ty),
        })
        .collect()
}

fn harness_typed_argument(ty: &syn::Type) -> Result<HarnessArgument, String> {
    let rendered = ty.to_token_stream().to_string();
    if matches!(ty, syn::Type::ImplTrait(_))
        || rendered.split_whitespace().any(|token| token == "Self")
    {
        return Err(
            "impl Trait and Self-typed arguments require a concrete monomorphic wrapper"
                .to_string(),
        );
    }
    let syn::Type::Reference(reference) = ty else {
        return Ok(HarnessArgument {
            input_type: rendered,
            mode: HarnessArgumentMode::Value,
        });
    };
    let compact = reference
        .elem
        .to_token_stream()
        .to_string()
        .replace(' ', "");
    if reference.mutability.is_some() {
        return Ok(HarnessArgument {
            input_type: reference.elem.to_token_stream().to_string(),
            mode: HarnessArgumentMode::MutableReference,
        });
    }
    if compact == "str" {
        return Ok(HarnessArgument {
            input_type: "String".to_string(),
            mode: HarnessArgumentMode::StrReference,
        });
    }
    if let syn::Type::Slice(slice) = reference.elem.as_ref() {
        return Ok(HarnessArgument {
            input_type: format!("Vec < {} >", slice.elem.to_token_stream()),
            mode: HarnessArgumentMode::SliceReference,
        });
    }
    Ok(HarnessArgument {
        input_type: reference.elem.to_token_stream().to_string(),
        mode: HarnessArgumentMode::SharedReference,
    })
}

fn harness_tuple_type(arguments: &[HarnessArgument]) -> String {
    match arguments {
        [] => "()".to_string(),
        [argument] => format!("({},)", argument.input_type),
        arguments => format!(
            "({})",
            arguments
                .iter()
                .map(|argument| argument.input_type.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn harness_call_body(
    oracle: &str,
    replacement: &str,
    arguments: &[HarnessArgument],
    differential: bool,
    is_async: bool,
    is_unsafe: bool,
) -> String {
    let bindings = arguments
        .iter()
        .enumerate()
        .map(|(index, argument)| {
            if matches!(argument.mode, HarnessArgumentMode::MutableReference) {
                format!("mut pgmcp_arg_{index}")
            } else {
                format!("pgmcp_arg_{index}")
            }
        })
        .collect::<Vec<_>>();
    let tuple_pattern = match bindings.as_slice() {
        [] => "()".to_string(),
        [binding] => format!("({binding},)"),
        _ => format!("({})", bindings.join(", ")),
    };
    let mut lines = vec![format!("        let {tuple_pattern} = input;")];
    if is_async {
        lines.push("        let runtime = tokio::runtime::Builder::new_current_thread().build().expect(\"build equivalence runtime\");".to_string());
    }
    if differential {
        for (index, _) in arguments.iter().enumerate() {
            lines.push(format!(
                "        let mut pgmcp_expected_arg_{index} = pgmcp_arg_{index}.clone();"
            ));
        }
        let expected = arguments
            .iter()
            .enumerate()
            .map(|(index, argument)| harness_argument_expression(index, argument.mode, true))
            .collect::<Vec<_>>()
            .join(", ");
        let actual = arguments
            .iter()
            .enumerate()
            .map(|(index, argument)| harness_argument_expression(index, argument.mode, false))
            .collect::<Vec<_>>()
            .join(", ");
        let expected = harness_invocation(oracle, &expected, is_async, is_unsafe);
        let actual = harness_invocation(replacement, &actual, is_async, is_unsafe);
        lines.push(format!("        let expected = {expected};"));
        lines.push(format!("        let actual = {actual};"));
        lines.push("        assert_eq!(expected, actual);".to_string());
        for (index, argument) in arguments.iter().enumerate() {
            if matches!(argument.mode, HarnessArgumentMode::MutableReference) {
                lines.push(format!(
                    "        assert_eq!(pgmcp_expected_arg_{index}, pgmcp_arg_{index});"
                ));
            }
        }
    } else {
        let actual = arguments
            .iter()
            .enumerate()
            .map(|(index, argument)| harness_argument_expression(index, argument.mode, false))
            .collect::<Vec<_>>()
            .join(", ");
        let actual = harness_invocation(replacement, &actual, is_async, is_unsafe);
        lines.push(format!("        let _ = {actual};"));
    }
    lines.join("\n")
}

fn harness_invocation(path: &str, arguments: &str, is_async: bool, is_unsafe: bool) -> String {
    let call = if is_unsafe {
        format!("unsafe {{ {path}({arguments}) }}")
    } else {
        format!("{path}({arguments})")
    };
    if is_async {
        format!("runtime.block_on({call})")
    } else {
        call
    }
}

fn harness_argument_expression(index: usize, mode: HarnessArgumentMode, expected: bool) -> String {
    let binding = if expected {
        format!("pgmcp_expected_arg_{index}")
    } else {
        format!("pgmcp_arg_{index}")
    };
    match mode {
        HarnessArgumentMode::Value => binding,
        HarnessArgumentMode::SharedReference => format!("&{binding}"),
        HarnessArgumentMode::MutableReference => format!("&mut {binding}"),
        HarnessArgumentMode::StrReference => format!("{binding}.as_str()"),
        HarnessArgumentMode::SliceReference => format!("{binding}.as_slice()"),
    }
}

fn primitive_domain(input_type: &str, depth: usize) -> Option<(String, String, String)> {
    let ty = input_type.replace(' ', "");
    if ty == "bool" {
        return Some((
            "[false, true]".to_string(),
            "any::<bool>()".to_string(),
            "false".to_string(),
        ));
    }
    const UNSIGNED: &[&str] = &["u8", "u16", "u32", "u64", "u128", "usize"];
    const SIGNED: &[&str] = &["i8", "i16", "i32", "i64", "i128", "isize"];
    if UNSIGNED.contains(&ty.as_str()) {
        return Some((
            format!("0{ty}..={depth}{ty}"),
            format!("0{ty}..={depth}{ty}"),
            format!("{}{ty}", depth.max(10_000)),
        ));
    }
    if SIGNED.contains(&ty.as_str()) {
        return Some((
            format!("(-{depth}{ty})..={depth}{ty}"),
            format!("(-{depth}{ty})..={depth}{ty}"),
            format!("{}{ty}", depth.max(10_000)),
        ));
    }
    None
}

fn primitive_case_builder(arguments: &[HarnessArgument], depth: usize) -> Result<String, String> {
    if arguments.is_empty() {
        return Ok("vec![()]".to_string());
    }
    let domains = arguments
        .iter()
        .map(|argument| {
            primitive_domain(&argument.input_type, depth)
                .map(|domain| domain.0)
                .ok_or_else(|| format!("{} is not a primitive bounded domain", argument.input_type))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut source = "{ let mut pgmcp_cases = Vec::new(); ".to_string();
    for (index, domain) in domains.iter().enumerate() {
        source.push_str(&format!("for pgmcp_value_{index} in {domain} {{ "));
    }
    let tuple = match arguments {
        [_] => "(pgmcp_value_0,)".to_string(),
        _ => format!(
            "({})",
            (0..arguments.len())
                .map(|index| format!("pgmcp_value_{index}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    source.push_str(&format!("pgmcp_cases.push({tuple});"));
    source.push_str(&" }".repeat(arguments.len()));
    source.push_str(" pgmcp_cases }");
    Ok(source)
}

fn primitive_strategy(arguments: &[HarnessArgument], depth: usize) -> Result<String, String> {
    if arguments.is_empty() {
        return Ok("Just(())".to_string());
    }
    let strategies = arguments
        .iter()
        .map(|argument| {
            primitive_domain(&argument.input_type, depth)
                .map(|domain| domain.1)
                .ok_or_else(|| {
                    format!("{} has no automatic proptest strategy", argument.input_type)
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(if strategies.len() == 1 {
        format!("({},)", strategies[0])
    } else {
        format!("({})", strategies.join(", "))
    })
}

fn primitive_deep_case(arguments: &[HarnessArgument], depth: usize) -> Result<String, String> {
    if arguments.is_empty() {
        return Ok("()".to_string());
    }
    let values = arguments
        .iter()
        .map(|argument| {
            primitive_domain(&argument.input_type, depth)
                .map(|domain| domain.2)
                .ok_or_else(|| format!("{} has no automatic deep case", argument.input_type))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(if values.len() == 1 {
        format!("({},)", values[0])
    } else {
        format!("({})", values.join(", "))
    })
}

fn normalize_harness_case(source: &str, argument_count: usize) -> Result<String, String> {
    let expression = syn::parse_str::<syn::Expr>(source)
        .map_err(|error| format!("harness case is not a Rust expression: {error}"))?;
    match (argument_count, &expression) {
        (0, syn::Expr::Tuple(tuple)) if tuple.elems.is_empty() => Ok("()".to_string()),
        (0, _) => Err("zero-argument harness cases must be ()".to_string()),
        (1, syn::Expr::Tuple(tuple)) if tuple.elems.len() == 1 => {
            Ok(expression.to_token_stream().to_string())
        }
        (1, _) => Ok(format!("({},)", expression.to_token_stream())),
        (count, syn::Expr::Tuple(tuple)) if tuple.elems.len() == count => {
            Ok(expression.to_token_stream().to_string())
        }
        (count, _) => Err(format!(
            "a {count}-argument harness case must be a {count}-element Rust tuple"
        )),
    }
}

pub async fn generate_equivalence_harness(
    pool: &PgPool,
    project_id: i32,
    oracle: &str,
    replacement: &str,
    max_depth: usize,
    profile: Option<&str>,
    shallow_cases: Option<&[String]>,
    random_strategy: Option<&str>,
    deep_case: Option<&str>,
) -> Result<Value, String> {
    if oracle == replacement {
        return Err("oracle and replacement must be different symbols".to_string());
    }
    syn::parse_str::<syn::ExprPath>(oracle)
        .map_err(|error| format!("oracle is not a callable Rust path: {error}"))?;
    syn::parse_str::<syn::ExprPath>(replacement)
        .map_err(|error| format!("replacement is not a callable Rust path: {error}"))?;
    let snapshot = sqlx::query_as::<_, (uuid::Uuid, String, String)>(
        "SELECT ss.id,ss.profile_name,ss.language \
         FROM semantic_snapshots ss JOIN analysis_runs ar ON ar.id=ss.run_id \
         WHERE ss.project_id=$1 AND ss.status='active' AND ar.status='completed' \
           AND ($4::text IS NULL OR ss.profile_name=$4) \
           AND NOT EXISTS (SELECT 1 FROM indexed_files indexed \
                           WHERE indexed.project_id=ss.project_id AND indexed.indexed_at>ss.activated_at) \
           AND NOT EXISTS (SELECT 1 FROM projects project \
                           WHERE project.id=ss.project_id AND project.last_scanned_at>ss.activated_at) \
           AND EXISTS (SELECT 1 FROM semantic_symbols s WHERE s.snapshot_id=ss.id AND s.qualified_name=$2) \
           AND EXISTS (SELECT 1 FROM semantic_symbols s WHERE s.snapshot_id=ss.id AND s.qualified_name=$3) \
         ORDER BY (ss.profile_name='default') DESC,ss.profile_name LIMIT 1",
    )
    .bind(project_id)
    .bind(oracle)
    .bind(replacement)
    .bind(profile)
    .fetch_optional(pool)
    .await
    .map_err(|error| format!("select harness snapshot: {error}"))?
    .ok_or_else(|| {
        "oracle and replacement must coexist in one fresh active semantic snapshot/profile"
            .to_string()
    })?;
    let (snapshot_id, profile_name, language) = snapshot;
    if language != "rust" {
        return Err(format!(
            "complete harness generation currently requires Rust signatures; snapshot language is {language}"
        ));
    }
    let rows = sqlx::query_as::<_, (String, Option<String>, Value, Option<i64>)>(
        "SELECT qualified_name,signature,evidence,parser_symbol_id \
         FROM semantic_symbols WHERE snapshot_id=$1 AND qualified_name IN ($2,$3)",
    )
    .bind(snapshot_id)
    .bind(oracle)
    .bind(replacement)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load harness signatures: {error}"))?;
    let (arguments, is_async, is_unsafe, output_type, scaffold) = {
        let row_for = |name: &str| {
            rows.iter()
                .find(|(qualified, _, _, _)| qualified == name)
                .ok_or_else(|| format!("missing {name} in selected snapshot"))
        };
        let oracle_row = row_for(oracle)?;
        let replacement_row = row_for(replacement)?;
        let oracle_signature = oracle_row
            .1
            .as_deref()
            .ok_or_else(|| format!("{oracle} has no source signature"))?;
        let replacement_signature = replacement_row
            .1
            .as_deref()
            .ok_or_else(|| format!("{replacement} has no source signature"))?;
        let oracle_signature = syn::parse_str::<syn::Signature>(oracle_signature)
            .map_err(|error| format!("parse oracle signature: {error}"))?;
        let replacement_signature = syn::parse_str::<syn::Signature>(replacement_signature)
            .map_err(|error| format!("parse replacement signature: {error}"))?;
        validate_equivalent_signatures(&oracle_signature, &replacement_signature)?;
        let arguments = harness_arguments(oracle, &oracle_signature)?;
        let primitive = arguments
            .iter()
            .all(|argument| primitive_domain(&argument.input_type, max_depth).is_some());
        if !primitive
            && (shallow_cases.is_none() || random_strategy.is_none() || deep_case.is_none())
        {
            return Err(
            "non-primitive harness inputs require shallow_cases, random_strategy, and deep_case so generated tests contain no undefined generators or placeholder cases"
                .to_string(),
        );
        }
        let cases_source = if let Some(cases) = shallow_cases {
            if cases.is_empty() {
                return Err("shallow_cases must not be empty".to_string());
            }
            let normalized = cases
                .iter()
                .map(|case| normalize_harness_case(case, arguments.len()))
                .collect::<Result<Vec<_>, _>>()?;
            format!("vec![{}]", normalized.join(",\n            "))
        } else {
            primitive_case_builder(&arguments, max_depth)?
        };
        let strategy_source = if let Some(strategy) = random_strategy {
            syn::parse_str::<syn::Expr>(strategy)
                .map_err(|error| format!("random_strategy is not a Rust expression: {error}"))?;
            strategy.to_string()
        } else {
            primitive_strategy(&arguments, max_depth)?
        };
        let deep_source = if let Some(case) = deep_case {
            normalize_harness_case(case, arguments.len())?
        } else {
            primitive_deep_case(&arguments, max_depth.max(10_000))?
        };
        let tuple_type = harness_tuple_type(&arguments);
        let is_async = oracle_signature.asyncness.is_some();
        let is_unsafe = oracle_signature.unsafety.is_some();
        let output_type = return_type(&oracle_signature);
        let differential_body =
            harness_call_body(oracle, replacement, &arguments, true, is_async, is_unsafe);
        let replacement_body =
            harness_call_body(oracle, replacement, &arguments, false, is_async, is_unsafe);
        let scaffold = format!(
            r#"#[cfg(test)]
mod pgmcp_behavioral_equivalence {{
    use super::*;
    use proptest::prelude::*;

    fn assert_differential(input: {tuple_type}) {{
{differential_body}
    }}

    fn run_replacement(input: {tuple_type}) {{
{replacement_body}
    }}

    #[test]
    fn shallow_exhaustive_equivalence() {{
        let cases: Vec<{tuple_type}> = {cases_source};
        for input in cases {{
            assert_differential(input);
        }}
    }}

    proptest! {{
        #![proptest_config(ProptestConfig::with_cases(1024))]
        #[test]
        fn randomized_differential_equivalence(input in {strategy_source}) {{
            assert_differential(input);
        }}
    }}

    #[test]
    fn replacement_survives_deep_small_stack() {{
        let worker = std::thread::Builder::new()
            .name("pgmcp-deep-small-stack".to_string())
            .stack_size(64 * 1024)
            .spawn(|| run_replacement({deep_source}))
            .expect("spawn deep small-stack equivalence gate");
        if let Err(payload) = worker.join() {{
            std::panic::resume_unwind(payload);
        }}
    }}
}}
"#,
        );
        (arguments, is_async, is_unsafe, output_type, scaffold)
    };
    let effects = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT se.effect FROM semantic_symbols s \
         JOIN symbol_effects se ON se.symbol_id=s.parser_symbol_id \
         WHERE s.snapshot_id=$1 AND (s.qualified_name=$2 OR s.qualified_name=$3) ORDER BY se.effect",
    )
    .bind(snapshot_id)
    .bind(oracle)
    .bind(replacement)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("load harness effects: {e}"))?;
    let consensus_reachable: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM analysis_findings f \
         JOIN semantic_symbols s ON s.snapshot_id=f.snapshot_id AND s.symbol_id=f.symbol_id \
         WHERE f.snapshot_id=$1 AND f.analysis_kind='consensus_impact' \
           AND (s.qualified_name=$2 OR s.qualified_name=$3))",
    )
    .bind(snapshot_id)
    .bind(oracle)
    .bind(replacement)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("classify harness consensus impact: {e}"))?;
    let impure = effects.iter().any(|effect| {
        matches!(
            effect.as_str(),
            "io" | "network" | "filesystem" | "database" | "global_mutation" | "process"
        )
    });
    let mut verifiers = vec!["property-based differential testing"];
    if !impure {
        verifiers.push("Kani for bounded exhaustive Rust checks");
        verifiers.push("Verus or Creusot for pure functional invariants");
    }
    if consensus_reachable {
        verifiers.push("TLA+ for consensus/state-machine refinement");
    }
    Ok(json!({
        "oracle":oracle,"replacement":replacement,"language":language,"profile":profile_name,
        "snapshot_id":snapshot_id,"scaffold":scaffold,"scaffold_complete":true,
        "required_dev_dependencies":if is_async { vec!["proptest = \"1\"","tokio = { version = \"1\", features = [\"rt\"] }"] } else { vec!["proptest = \"1\""] },
        "obligations":[
            {"kind":"bounded_exhaustive","bound":max_depth,"claim":"same return value or error for every supplied shallow structurally distinct input"},
            {"kind":"randomized_differential","cases":1024,"claim":"same return value or error over the generated distribution"},
            {"kind":"deep_small_stack","stack_bytes":65536,"claim":"replacement completes without native-stack overflow"},
            {"kind":"effects","observed":effects,"claim":"externally visible effects and ordering are equal"},
            {"kind":"consensus_bytes","required":consensus_reachable,"claim":"serialization and ordering remain byte-for-byte equal"}
        ],
        "observed_effects":effects,
        "consensus_reachable":consensus_reachable,
        "suggested_verifiers":verifiers,
        "required_trait_bounds":{
            "inputs":["Clone for differential duplication"],
            "mutable_inputs":["PartialEq + Debug for post-mutation state comparison"],
            "output":["PartialEq + Debug for assert_eq!"],
            "custom_domain_contract":"supplied shallow cases, proptest strategy, and deep case must construct semantically valid inputs"
        },
        "signature":{"inputs":arguments.iter().map(|argument|&argument.input_type).collect::<Vec<_>>(),"output":output_type,"async":is_async,"unsafe":is_unsafe},
        "writes_source":false
    }))
}

pub async fn campaign_audit(
    pool: &PgPool,
    project_id: i32,
    campaign: &str,
) -> Result<Value, String> {
    if campaign.trim().is_empty() {
        return Err("campaign must not be empty".to_string());
    }
    type ItemRow = (
        i64,
        String,
        Option<i64>,
        Option<i64>,
        String,
        String,
        String,
        Option<String>,
        chrono::DateTime<chrono::Utc>,
    );
    let items = sqlx::query_as::<_, ItemRow>(
        "SELECT id,public_id,parent_id,root_id,kind,status,title,body,updated_at \
         FROM work_items WHERE project_id=$1 ORDER BY public_id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load project work items: {error}"))?;
    let relations = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT r.from_item_id,r.to_item_id,r.relation_type FROM item_relations r \
         JOIN work_items source ON source.id=r.from_item_id \
         JOIN work_items target ON target.id=r.to_item_id \
         WHERE source.project_id=$1 AND target.project_id=$1",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign item relations: {error}"))?;
    let campaign_lower = campaign.to_ascii_lowercase();
    let mentions_campaign = |item: &ItemRow| {
        item.1.eq_ignore_ascii_case(campaign)
            || item.6.to_ascii_lowercase().contains(&campaign_lower)
            || item
                .7
                .as_deref()
                .is_some_and(|body| body.to_ascii_lowercase().contains(&campaign_lower))
    };
    let mentioned_ids = items
        .iter()
        .filter(|item| mentions_campaign(item))
        .map(|item| item.0)
        .collect::<HashSet<_>>();
    let exact_roots = items
        .iter()
        .filter(|item| item.1.eq_ignore_ascii_case(campaign))
        .map(|item| item.0)
        .collect::<HashSet<_>>();
    let mut campaign_ids = if exact_roots.is_empty() {
        items
            .iter()
            .filter(|item| {
                mentions_campaign(item) && matches!(item.4.as_str(), "plan" | "goal" | "epic")
            })
            .map(|item| item.0)
            .collect::<HashSet<_>>()
    } else {
        exact_roots.clone()
    };
    if campaign_ids.is_empty() {
        campaign_ids.extend(mentioned_ids.iter().copied());
    }
    loop {
        let before = campaign_ids.len();
        for item in &items {
            if item.2.is_some_and(|parent| campaign_ids.contains(&parent))
                || item.3.is_some_and(|root| campaign_ids.contains(&root))
            {
                campaign_ids.insert(item.0);
            }
        }
        for (from, to, _) in &relations {
            if campaign_ids.contains(from) || campaign_ids.contains(to) {
                campaign_ids.insert(*from);
                campaign_ids.insert(*to);
            }
        }
        if campaign_ids.len() == before {
            break;
        }
    }
    let mut campaign_item_ids = campaign_ids.iter().copied().collect::<Vec<_>>();
    campaign_item_ids.sort_unstable();
    let mapped_items = items
        .iter()
        .filter(|item| campaign_ids.contains(&item.0))
        .map(|item| {
            json!({
                "id":item.0,"public_id":item.1,"parent_id":item.2,"root_id":item.3,
                "kind":item.4,"status":item.5,"title":item.6,"updated_at":item.8
            })
        })
        .collect::<Vec<_>>();
    let unreachable = items
        .iter()
        .filter(|item| mentioned_ids.contains(&item.0) && !campaign_ids.contains(&item.0))
        .map(|item|json!({
            "public_id":item.1,"kind":item.4,"status":item.5,"title":item.6,
            "reason":"mentions the campaign but is unreachable from its hierarchy and relation graph"
        }))
        .collect::<Vec<_>>();
    let follow_up_tasks = items
        .iter()
        .filter(|item| campaign_ids.contains(&item.0) && !exact_roots.contains(&item.0))
        .filter(|item| {
            matches!(
                item.4.as_str(),
                "task"
                    | "sub_task"
                    | "todo"
                    | "fixme"
                    | "bug"
                    | "question"
                    | "nice_to_have"
                    | "action_item"
            )
        })
        .map(|item| json!({"public_id":item.1,"kind":item.4,"status":item.5,"title":item.6}))
        .collect::<Vec<_>>();

    let commits = sqlx::query_as::<
        _,
        (
            String,
            String,
            chrono::DateTime<chrono::Utc>,
            Option<String>,
            Option<String>,
        ),
    >(
        "SELECT DISTINCT gc.commit_hash,gc.subject,gc.author_date,w.public_id,l.link_type \
         FROM git_commits gc LEFT JOIN work_item_git_links l ON l.commit_id=gc.id \
         LEFT JOIN work_items w ON w.id=l.item_id \
         WHERE gc.project_id=$1 AND (l.item_id=ANY($2::bigint[]) \
              OR gc.subject ILIKE '%'||$3||'%' OR gc.body ILIKE '%'||$3||'%') \
         ORDER BY gc.author_date,gc.commit_hash",
    )
    .bind(project_id)
    .bind(&campaign_item_ids)
    .bind(campaign)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign commits: {error}"))?;

    let anchors = sqlx::query_as::<_, (i64, Option<i64>, Option<i64>, Option<String>)>(
        "SELECT a.item_id,a.file_id,a.symbol_id,f.relative_path \
         FROM work_item_code_anchor a LEFT JOIN indexed_files f ON f.id=a.file_id \
         WHERE a.item_id=ANY($1::bigint[])",
    )
    .bind(&campaign_item_ids)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign code anchors: {error}"))?;
    let anchored_files = anchors
        .iter()
        .filter_map(|(_, file_id, _, _)| *file_id)
        .collect::<Vec<_>>();
    let anchored_symbols = anchors
        .iter()
        .filter_map(|(_, _, symbol_id, _)| *symbol_id)
        .collect::<Vec<_>>();

    let semantic_findings = sqlx::query_as::<_, (uuid::Uuid,String,String,String,f64,Option<String>,Option<String>,Option<Value>)>(
        "SELECT DISTINCT f.id,f.analysis_kind,f.severity,f.title,f.confidence,s.qualified_name,s.relative_path,f.repair_location \
         FROM analysis_findings f JOIN semantic_snapshots ss ON ss.id=f.snapshot_id \
         JOIN analysis_runs ar ON ar.id=ss.run_id AND ar.status='completed' \
         LEFT JOIN semantic_symbols s ON s.snapshot_id=f.snapshot_id AND s.symbol_id=f.symbol_id \
         WHERE ss.project_id=$1 AND ss.status='active' \
           AND NOT EXISTS (SELECT 1 FROM indexed_files indexed WHERE indexed.project_id=ss.project_id AND indexed.indexed_at>ss.activated_at) \
           AND NOT EXISTS (SELECT 1 FROM projects project WHERE project.id=ss.project_id AND project.last_scanned_at>ss.activated_at) \
           AND (s.file_id=ANY($2::bigint[]) OR s.parser_symbol_id=ANY($3::bigint[]) \
                OR f.title ILIKE '%'||$4||'%' OR f.details::text ILIKE '%'||$4||'%') \
         ORDER BY f.severity,f.analysis_kind,f.title",
    )
    .bind(project_id)
    .bind(&anchored_files)
    .bind(&anchored_symbols)
    .bind(campaign)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign semantic findings: {error}"))?;

    let progress = sqlx::query_as::<_, (String,String,String,chrono::DateTime<chrono::Utc>)>(
        "SELECT w.public_id,p.note,p.provenance,p.created_at FROM work_item_progress p \
         JOIN work_items w ON w.id=p.item_id WHERE p.item_id=ANY($1::bigint[]) ORDER BY p.created_at",
    )
    .bind(&campaign_item_ids)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign progress reports: {error}"))?;
    let evidence = sqlx::query_as::<_, (String,String,String,String,Value,chrono::DateTime<chrono::Utc>)>(
        "SELECT w.public_id,c.description,e.verdict,e.source,e.detail_json,e.created_at \
         FROM verification_evidence e JOIN acceptance_criteria c ON c.id=e.criterion_id \
         JOIN work_items w ON w.id=e.item_id WHERE e.item_id=ANY($1::bigint[]) ORDER BY e.created_at",
    )
    .bind(&campaign_item_ids)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign verification reports: {error}"))?;
    let experiments = sqlx::query_as::<_, (String, String, String, Option<String>, i64, i64)>(
        "SELECT DISTINCT e.slug,e.title,e.status,e.git_ref, \
           (SELECT COUNT(*) FROM experiment_results r WHERE r.experiment_id=e.id), \
           (SELECT COUNT(*) FROM experiment_artifacts a WHERE a.experiment_id=e.id) \
         FROM experiments e LEFT JOIN work_item_experiment bridge ON bridge.experiment_id=e.id \
         WHERE e.project_id=$1 AND (bridge.work_item_id=ANY($2::bigint[]) \
              OR e.plan_ref ILIKE '%'||$3||'%' OR e.context ILIKE '%'||$3||'%') \
         ORDER BY e.slug",
    )
    .bind(project_id)
    .bind(&campaign_item_ids)
    .bind(campaign)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign experiments: {error}"))?;

    let mut needles = campaign_ids
        .iter()
        .filter_map(|id| items.iter().find(|item| item.0 == *id))
        .map(|item| format!("%{}%", item.1))
        .collect::<Vec<_>>();
    needles.push(format!("%{campaign}%"));
    let document_chunks = sqlx::query_as::<_, (i64,String,String,i32,i32)>(
        "SELECT f.id,f.relative_path,c.content,c.start_line,c.end_line \
         FROM indexed_files f JOIN file_chunks c ON c.file_id=f.id \
         WHERE f.project_id=$1 AND (c.content ILIKE ANY($2::text[]) \
              OR lower(c.content) ~ '(deleted|removed|retired|obsolete|unfinished|follow-up|pending)' \
              OR lower(f.relative_path) ~ '(\\.(md|mdx|rst|adoc|org|txt)$|(^|/)tests?/|_test\\.|\\.test\\.|spec\\.)') \
         ORDER BY f.relative_path,c.start_line",
    )
    .bind(project_id)
    .bind(&needles)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load campaign document/test evidence: {error}"))?;
    let known_symbols = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT name,scope_path FROM file_symbols fs JOIN indexed_files f ON f.id=fs.file_id WHERE f.project_id=$1",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(|error| format!("load living parser symbols: {error}"))?
    .into_iter()
    .flat_map(|(name, qualified)| [name, qualified.unwrap_or_default()])
    .filter(|name| !name.is_empty())
    .collect::<HashSet<_>>();
    let mut stale_document_api_references = Vec::new();
    let mut obsolete_test_candidates = Vec::new();
    let mut mapped_tests = Vec::new();
    let mut retired_catalog = BTreeMap::<String, Vec<Value>>::new();
    for (_, path, content, start_line, end_line) in &document_chunks {
        for token in retired_api_tokens(content).into_iter().filter(|token| {
            !known_symbols.contains(token)
                && !known_symbols
                    .iter()
                    .any(|known| known.ends_with(&format!("::{token}")))
        }) {
            retired_catalog.entry(token).or_default().push(json!({
                "file":path,"start_line":start_line,"end_line":end_line
            }));
        }
    }
    for (file_id, path, content, start_line, end_line) in &document_chunks {
        let lower = content.to_ascii_lowercase();
        let declared_here = retired_api_tokens(content)
            .into_iter()
            .collect::<HashSet<_>>();
        let mentioned_retired = retired_catalog
            .keys()
            .filter(|token| content.contains(token.as_str()) && !declared_here.contains(*token))
            .cloned()
            .collect::<Vec<_>>();
        let campaign_related = anchored_files.contains(file_id)
            || needles.iter().any(|needle| {
                lower.contains(needle.trim_matches('%').to_ascii_lowercase().as_str())
            });
        if is_document_path(path) && campaign_related && !mentioned_retired.is_empty() {
            stale_document_api_references.push(json!({
                "file":path,"start_line":start_line,"end_line":end_line,
                "deleted_api_candidates":mentioned_retired,
                "retirement_declarations":mentioned_retired.iter().filter_map(|token|retired_catalog.get(token).map(|evidence|json!({"api":token,"evidence":evidence}))).collect::<Vec<_>>(),
                "evidence":"campaign-related living documentation names an API declared retired/removed elsewhere and no living parser symbol matches"
            }));
        }
        if is_test_path(path) {
            if campaign_related {
                mapped_tests.push(json!({"file":path,"start_line":start_line,"end_line":end_line,"mapping":"code anchor or campaign reference"}));
            }
            if campaign_related
                && (!mentioned_retired.is_empty()
                    || !declared_here.is_empty()
                    || ["retired model", "obsolete model", "deleted model"]
                        .iter()
                        .any(|marker| lower.contains(marker)))
            {
                obsolete_test_candidates.push(json!({
                    "file":path,"start_line":start_line,"end_line":end_line,
                    "retired_api_candidates":mentioned_retired,
                    "reason":"test references an explicitly retired/removed model or API"
                }));
            }
        }
    }
    mapped_tests.sort_by_key(|value| value["file"].as_str().unwrap_or("").to_string());
    mapped_tests.dedup();
    obsolete_test_candidates.dedup();
    stale_document_api_references.dedup();

    let completed_but_contradicted = items
        .iter()
        .filter(|item| campaign_ids.contains(&item.0) && item.5 == "verified")
        .flat_map(|item| {
            document_chunks.iter().filter_map(move |(_, path, content, start_line, end_line)| {
                let lower = content.to_ascii_lowercase();
                (content.contains(&item.1)
                    && ["todo","pending","unfinished","follow-up","not done"]
                        .iter().any(|marker| lower.contains(marker)))
                .then(||json!({
                    "public_id":item.1,"status":item.5,"title":item.6,
                    "document":path,"start_line":start_line,"end_line":end_line,
                    "reason":"living indexed text still marks the verified item as pending or unfinished"
                }))
            })
        })
        .collect::<Vec<_>>();
    let retired_api_count = retired_catalog.len();

    Ok(json!({
        "campaign":campaign,
        "mapping":{
            "work_items":mapped_items,
            "follow_up_tasks":follow_up_tasks,
            "relations":relations.into_iter().filter(|(from,to,_)|campaign_ids.contains(from)&&campaign_ids.contains(to)).map(|(from,to,kind)|json!({"from_item_id":from,"to_item_id":to,"relation":kind})).collect::<Vec<_>>(),
            "commits":commits.into_iter().map(|(hash,subject,date,item,link_type)|json!({"commit":hash,"subject":subject,"author_date":date,"work_item":item,"link_type":link_type})).collect::<Vec<_>>(),
            "tests":mapped_tests,
            "semantic_findings":semantic_findings.into_iter().map(|(id,kind,severity,title,confidence,symbol,path,repair)|json!({"id":id,"analysis":kind,"severity":severity,"title":title,"confidence":confidence,"symbol":symbol,"file":path,"repair_location":repair})).collect::<Vec<_>>(),
            "reports":{
                "progress":progress.into_iter().map(|(item,note,provenance,date)|json!({"work_item":item,"note":note,"provenance":provenance,"created_at":date})).collect::<Vec<_>>(),
                "verification":evidence.into_iter().map(|(item,criterion,verdict,source,detail,date)|json!({"work_item":item,"criterion":criterion,"verdict":verdict,"source":source,"detail":detail,"created_at":date})).collect::<Vec<_>>(),
                "experiments":experiments.into_iter().map(|(slug,title,status,git_ref,result_count,artifact_count)|json!({"slug":slug,"title":title,"status":status,"git_ref":git_ref,"result_count":result_count,"artifact_count":artifact_count})).collect::<Vec<_>>()
            },
            "code_anchors":anchors.into_iter().map(|(item,file,symbol,path)|json!({"item_id":item,"file_id":file,"symbol_id":symbol,"path":path})).collect::<Vec<_>>(),
            "retired_api_catalog":retired_catalog
        },
        "findings":{
            "unreachable_tasks":unreachable,
            "completed_but_contradicted":completed_but_contradicted,
            "obsolete_tests_for_retired_models":obsolete_test_candidates,
            "documentation_naming_deleted_apis":stale_document_api_references
        },
        "coverage":{
            "project_work_items":items.len(),
            "campaign_work_items":campaign_ids.len(),
            "document_test_chunks_examined":document_chunks.len(),
            "living_symbol_count":known_symbols.len(),
            "retired_api_count":retired_api_count
        },
        "read_only":true,
        "methodology":"hierarchy/relation closure joined to git links, code anchors, active semantic findings, indexed tests/documents, progress/evidence, and experiments"
    }))
}

fn is_document_path(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, extension)| {
        matches!(
            extension.to_ascii_lowercase().as_str(),
            "md" | "mdx" | "rst" | "adoc" | "org" | "txt"
        )
    })
}

fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/test")
        || lower.starts_with("test")
        || lower.contains("_test.")
        || lower.contains(".test.")
        || lower.contains("spec.")
}

fn retired_api_tokens(content: &str) -> Vec<String> {
    let markers = ["deleted", "removed", "retired", "obsolete"];
    let stop_words = [
        "deleted", "removed", "retired", "obsolete", "model", "type", "function", "method",
        "struct", "enum", "trait", "api", "the", "this", "that", "from", "with", "was", "is",
    ];
    let mut tokens = BTreeSet::new();
    for line in content.lines().filter(|line| {
        let lower = line.to_ascii_lowercase();
        markers.iter().any(|marker| lower.contains(marker))
    }) {
        for token in line
            .split(|character: char| {
                !(character.is_ascii_alphanumeric() || character == '_' || character == ':')
            })
            .filter(|token| token.len() >= 3)
        {
            let lower = token.to_ascii_lowercase();
            if !stop_words.contains(&lower.as_str())
                && (token.contains("::")
                    || token.contains('_')
                    || token.chars().next().is_some_and(char::is_uppercase))
            {
                tokens.insert(token.trim_matches(':').to_string());
            }
        }
    }
    tokens.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(source: &str) -> ExtractedRust {
        let file = syn::parse_file(source).expect("valid Rust fixture");
        let mut visitor = RustVisitor::new(1, "src/lib.rs", source);
        visitor.visit_file(&file);
        visitor.output
    }

    fn analyze_fixture(source: &str) -> (ExtractedRust, Vec<SemanticEdge>, Vec<AnalysisFinding>) {
        let mut extracted = extract(source);
        let mut coverage = Coverage::default();
        let mut edges = resolve_rust_edges(&mut extracted, None, &mut coverage);
        materialize_rust_generated_facts(&mut extracted, &mut edges);
        edges.extend(resolve_ownership_edges(
            &extracted,
            &ProjectAnalysisOverride::default(),
            &mut coverage,
        ));
        attach_edge_context(&extracted.symbols, &mut edges);
        let mut findings = analyze_rust(&extracted, &edges, &ProjectAnalysisOverride::default());
        findings.extend(generated_provenance_findings(&extracted));
        (extracted, edges, findings)
    }

    #[test]
    fn same_named_methods_do_not_manufacture_an_scc() {
        let mut extracted = extract(
            r#"
            struct A;
            struct B;
            impl A { fn run(&self) { self.run(); } }
            impl B { fn run(&self) {} }
            "#,
        );
        let mut coverage = Coverage::default();
        let edges = resolve_rust_edges(&mut extracted, None, &mut coverage);
        let symbols = extracted
            .symbols
            .iter()
            .map(|symbol| (symbol.symbol_id.as_str(), symbol))
            .collect::<HashMap<_, _>>();
        let calls = edges
            .iter()
            .filter(|edge| edge.edge_kind == "call" && edge.target_symbol_id.is_some())
            .collect::<Vec<_>>();
        let components = cyclic_components(&symbols, &calls);
        assert_eq!(components.len(), 1);
        assert_eq!(components[0].len(), 1);
        let member = symbols[components[0][0].as_str()];
        assert_eq!(member.qualified_name, "A::run");
    }

    #[test]
    fn foreign_receiver_with_unique_method_name_does_not_become_self_recursion() {
        let (_, edges, findings) = analyze_fixture(
            r#"
            struct Local;
            impl Local {
                fn run(&self, foreign: External) { foreign.run(); }
            }
            "#,
        );
        let call = edges
            .iter()
            .find(|edge| edge.target_display.as_deref() == Some("run"))
            .expect("foreign receiver call edge");

        assert_eq!(call.dispatch_kind.as_deref(), Some("method"));
        assert_eq!(call.resolution_status, "unresolved");
        assert!(call.target_symbol_id.is_none());
        assert!(findings.iter().all(|finding| {
            !matches!(
                finding.analysis_kind.as_str(),
                "typed_interprocedural_scc" | "stack_risk"
            )
        }));
    }

    #[test]
    fn foreign_field_and_chained_receivers_do_not_become_self_recursion() {
        let (_, edges, findings) = analyze_fixture(
            r#"
            struct External;
            struct FirstSet { tokens: External }
            impl FirstSet {
                fn is_disjoint(&self) { self.tokens.is_disjoint(); }
            }
            struct TupleWrapper(External);
            impl TupleWrapper {
                fn iter_mut(&mut self) { self.0.iter_mut(); }
            }
            struct Runtime { reducer: External }
            struct Sandbox { runtime: Runtime }
            impl Sandbox {
                fn dispatch(&self) { self.runtime.reducer.dispatch(); }
            }
            "#,
        );
        let calls = edges
            .iter()
            .filter(|edge| {
                matches!(
                    edge.target_display.as_deref(),
                    Some("is_disjoint" | "iter_mut" | "dispatch")
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|call| {
            call.dispatch_kind.as_deref() == Some("method")
                && call.resolution_status == "unresolved"
                && call.target_symbol_id.is_none()
        }));
        assert!(findings.iter().all(|finding| {
            !matches!(
                finding.analysis_kind.as_str(),
                "typed_interprocedural_scc" | "stack_risk"
            )
        }));
    }

    #[test]
    fn same_type_parameter_receiver_is_proven_recursion() {
        let (_, edges, findings) = analyze_fixture(
            r#"
            struct Node;
            impl Node {
                fn walk(&self, next: &Node) { next.walk(self); }
            }
            "#,
        );
        let call = edges
            .iter()
            .find(|edge| edge.target_display.as_deref() == Some("walk"))
            .expect("same-type receiver call edge");

        assert_eq!(call.resolution_status, "exact_self");
        assert_eq!(
            call.target_symbol_id.as_deref(),
            Some(call.source_symbol_id.as_str())
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.analysis_kind == "typed_interprocedural_scc")
        );
    }

    #[test]
    fn absolute_and_qualified_type_calls_do_not_become_self_recursion() {
        let (_, edges, findings) = analyze_fixture(
            r#"
            mod serde_bytes {
                fn deserialize<D>(input: D) {
                    let _ = ::serde_bytes::deserialize(input);
                }
            }
            mod unit_value {
                fn deserialize<D>(input: D) {
                    let _ = <()>::deserialize(input);
                }
            }
            "#,
        );
        let dispatches = edges
            .iter()
            .filter_map(|edge| edge.dispatch_kind.as_deref())
            .collect::<HashSet<_>>();

        assert!(dispatches.contains("absolute_direct"));
        assert!(dispatches.contains("qualified_type"));
        assert!(edges.iter().all(|edge| {
            !matches!(
                edge.dispatch_kind.as_deref(),
                Some("absolute_direct" | "qualified_type")
            ) || (edge.resolution_status == "unresolved" && edge.target_symbol_id.is_none())
        }));
        assert!(findings.iter().all(|finding| {
            !matches!(
                finding.analysis_kind.as_str(),
                "typed_interprocedural_scc" | "stack_risk"
            )
        }));
    }

    #[test]
    fn bare_same_named_call_in_method_resolves_to_free_function() {
        let (extracted, edges, findings) = analyze_fixture(
            r#"
            fn walk(_: usize) {}
            struct Local;
            impl Local {
                fn walk(&self, value: usize) { walk(value); }
            }
            "#,
        );
        let method = extracted
            .symbols
            .iter()
            .find(|symbol| symbol.qualified_name == "Local::walk")
            .expect("method symbol");
        let free = extracted
            .symbols
            .iter()
            .find(|symbol| symbol.qualified_name == "walk")
            .expect("free function symbol");
        let call = edges
            .iter()
            .find(|edge| edge.source_symbol_id == method.symbol_id && edge.edge_kind == "call")
            .expect("delegate call edge");

        assert_eq!(call.dispatch_kind.as_deref(), Some("direct"));
        assert_eq!(
            call.target_symbol_id.as_deref(),
            Some(free.symbol_id.as_str())
        );
        assert_eq!(call.resolution_status, "lexically_unique");
        assert!(findings.iter().all(|finding| {
            !matches!(
                finding.analysis_kind.as_str(),
                "typed_interprocedural_scc" | "stack_risk"
            )
        }));
    }

    #[test]
    fn explicit_self_type_call_remains_exact_recursion() {
        let (_, edges, findings) = analyze_fixture(
            r#"
            struct Node;
            impl Node {
                fn walk(&self) { Self::walk(self); }
            }
            "#,
        );
        let call = edges
            .iter()
            .find(|edge| edge.target_display.as_deref() == Some("Self::walk"))
            .expect("explicit Self call edge");

        assert_eq!(call.dispatch_kind.as_deref(), Some("direct"));
        assert_eq!(call.resolution_status, "exact_self");
        assert_eq!(
            call.target_symbol_id.as_deref(),
            Some(call.source_symbol_id.as_str())
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.analysis_kind == "typed_interprocedural_scc")
        );
    }

    #[test]
    fn local_function_pointer_alias_resolves_to_its_definition() {
        let mut extracted = extract(
            r#"
            fn target() {}
            fn caller() { let invoke = target; invoke(); }
            "#,
        );
        let mut coverage = Coverage::default();
        let edges = resolve_rust_edges(&mut extracted, None, &mut coverage);
        let edge = edges
            .iter()
            .find(|edge| edge.dispatch_kind.as_deref() == Some("function_pointer"))
            .expect("function pointer call edge");
        assert!(edge.target_symbol_id.is_some());
        assert_eq!(edge.resolution_status, "lexically_unique");
    }

    #[test]
    fn mutual_recursion_has_exact_cycle_sites_measure_and_scoped_test_depth() {
        let (_, _, findings) = analyze_fixture(
            r#"
            fn even(n: u32) -> bool { n == 0 || odd(n - 1) }
            fn odd(n: u32) -> bool { n != 0 && even(n - 1) }
            #[test] fn deep_gate() { assert!(even(4096)); }
            fn unrelated_number() { let _ = 999_999; }
            "#,
        );
        let scc = findings
            .iter()
            .find(|finding| finding.analysis_kind == "typed_interprocedural_scc")
            .expect("mutual SCC");
        assert_eq!(scc.details["recursion_kind"], "mutual");
        assert_eq!(scc.witness_path.len(), 2);
        assert!(
            scc.witness_path
                .iter()
                .all(|hop| !hop["call_site"].is_null())
        );
        let stack = findings
            .iter()
            .find(|finding| finding.analysis_kind == "stack_risk")
            .expect("stack classification");
        assert_eq!(
            stack.details["classification"],
            "bounded_by_input_not_static"
        );
        assert_eq!(stack.details["maximum_known_test_depth"]["value"], 4096);
    }

    #[test]
    fn stable_definition_identity_survives_line_movement() {
        let before = extract("fn stable(value: u32) -> u32 { value + 1 }");
        let after = extract("\n\nfn stable(value: u32) -> u32 { value + 1 }\n");
        assert_eq!(before.symbols[0].symbol_id, after.symbols[0].symbol_id);
        assert_ne!(
            before.symbols[0].definition_span,
            after.symbols[0].definition_span
        );
    }

    #[test]
    fn closures_and_reassigned_function_pointers_keep_definition_identity() {
        let mut extracted = extract(
            r#"
            fn left() {}
            fn right() {}
            fn caller() {
                let closure = || left();
                closure();
                let mut invoke = left;
                invoke();
                invoke = right;
                invoke();
            }
            "#,
        );
        let mut coverage = Coverage::default();
        let edges = resolve_rust_edges(&mut extracted, None, &mut coverage);
        assert!(edges.iter().any(|edge| {
            edge.resolution_status == "exact_closure_binding"
                && edge.target_symbol_id.as_deref().is_some_and(|target| {
                    extracted
                        .symbols
                        .iter()
                        .any(|symbol| symbol.symbol_id == target && symbol.kind == "closure")
                })
        }));
        let pointer_targets = edges
            .iter()
            .filter(|edge| edge.dispatch_kind.as_deref() == Some("function_pointer"))
            .filter_map(|edge| edge.target_symbol_id.as_deref())
            .collect::<HashSet<_>>();
        assert_eq!(pointer_targets.len(), 2);
    }

    #[test]
    fn async_lowering_is_materialized_and_stack_classification_is_not_native() {
        let (extracted, edges, findings) =
            analyze_fixture("async fn descend(n: u32) { if n > 0 { descend(n - 1).await; } }");
        let source = extracted
            .symbols
            .iter()
            .find(|symbol| symbol.qualified_name == "descend")
            .expect("async source");
        let poll = extracted
            .symbols
            .iter()
            .find(|symbol| symbol.kind == "generated_async_poll")
            .expect("generated poll symbol");
        assert!(edges.iter().any(|edge| {
            edge.edge_kind == "lowers_to"
                && edge.source_symbol_id == source.symbol_id
                && edge.target_symbol_id.as_deref() == Some(&poll.symbol_id)
        }));
        let stack = findings
            .iter()
            .find(|finding| finding.analysis_kind == "stack_risk")
            .expect("async recursive stack finding");
        assert_eq!(stack.details["native_stack_growth"], false);
        assert_eq!(stack.details["classification"], "async_state_machine_depth");
    }

    #[test]
    fn receiver_structural_recursion_is_input_controlled_and_unbounded_across_inputs() {
        let (_, _, findings) = analyze_fixture(
            r#"
            struct Node { next: Option<Box<Node>> }
            impl Node {
                fn walk(&self) {
                    self.next.as_deref().expect("next node").walk();
                }
            }
            "#,
        );
        let stack = findings
            .iter()
            .find(|finding| finding.analysis_kind == "stack_risk")
            .expect("receiver-recursive stack finding");
        assert_eq!(stack.details["input_controlled"], true);
        assert_eq!(stack.details["safe_bounded_native_stack"], false);
        assert_eq!(stack.details["unbounded_native_stack"], true);
    }

    #[test]
    fn wrapper_ownership_predicts_recursive_drop_glue() {
        let (_, _, findings) = analyze_fixture(
            r#"
            #[derive(Clone, Debug)]
            enum Node { Leaf, Next(Option<Box<Node>>) }
            "#,
        );
        let ownership = findings
            .iter()
            .find(|finding| finding.analysis_kind == "recursive_ownership_drop_glue")
            .expect("recursive ownership finding");
        let generated = ownership.details["generated_operation_paths"]
            .as_array()
            .expect("operation paths");
        assert!(generated.iter().any(|path| path["operation"] == "Drop"));
        assert!(generated.iter().any(|path| path["operation"] == "Clone"));
    }

    #[test]
    fn operation_specific_wrapper_semantics_prevent_false_clone_and_drop_paths() {
        let (_, _, arc_findings) =
            analyze_fixture("#[derive(Clone)] enum Node { Next(std::sync::Arc<Node>), Leaf }");
        let arc = arc_findings
            .iter()
            .find(|finding| finding.analysis_kind == "recursive_ownership_drop_glue")
            .expect("Arc ownership cycle");
        let operations = arc.details["generated_operation_paths"]
            .as_array()
            .expect("operation paths");
        assert!(operations.iter().any(|path| path["operation"] == "Drop"));
        assert!(!operations.iter().any(|path| path["operation"] == "Clone"));

        let (_, _, manual_findings) =
            analyze_fixture("enum Manual { Next(std::mem::ManuallyDrop<Box<Manual>>), Leaf }");
        let manual = manual_findings
            .iter()
            .find(|finding| finding.analysis_kind == "recursive_ownership_drop_glue")
            .expect("ManuallyDrop ownership cycle");
        assert!(
            manual.details["generated_operation_paths"]
                .as_array()
                .expect("operation paths")
                .iter()
                .all(|path| path["operation"] != "Drop")
        );
    }

    #[test]
    fn compiler_profile_pruning_removes_owned_patterns_from_disabled_functions() {
        let mut extracted = extract(
            r#"
            struct Node { next: Option<Box<Node>> }
            fn enabled(node: Node) { match node { Node { next } => drop(next) } }
            #[cfg(feature = "disabled")]
            fn disabled(node: Node) { match node { Node { next } => drop(next) } }
            "#,
        );
        for symbol in &mut extracted.symbols {
            if matches!(symbol.name.as_str(), "Node" | "enabled") {
                symbol.evidence["scip_identity"] = json!(true);
            }
        }
        assert_eq!(extracted.owned_patterns.len(), 2);

        let mut edges = Vec::new();
        retain_compiler_enabled_profile(&mut extracted, &mut edges);

        assert_eq!(extracted.owned_patterns.len(), 1);
        let enabled = extracted
            .symbols
            .iter()
            .find(|symbol| symbol.name == "enabled")
            .expect("enabled function retained");
        assert_eq!(
            extracted.owned_patterns[0].source_symbol_id.as_deref(),
            Some(enabled.symbol_id.as_str())
        );
    }

    #[test]
    fn mutually_exclusive_cfg_definitions_have_distinct_stable_identities() {
        let extracted = extract(
            r#"
            struct Node;
            #[cfg(feature = "a")]
            fn select() {}
            #[cfg(feature = "b")]
            fn select() {}
            #[cfg(feature = "a")]
            impl Node { fn run(&self) {} }
            #[cfg(feature = "b")]
            impl Node { fn run(&self) {} }
            "#,
        );
        for name in ["select", "run"] {
            let variants = extracted
                .symbols
                .iter()
                .filter(|symbol| symbol.name == name)
                .collect::<Vec<_>>();
            assert_eq!(variants.len(), 2);
            assert_ne!(variants[0].symbol_id, variants[1].symbol_id);
            assert_ne!(variants[0].cfg_context, variants[1].cfg_context);
        }
    }

    #[test]
    fn custom_drop_reports_only_owned_pattern_moves() {
        let (_, _, findings) = analyze_fixture(
            r#"
            enum ActionArg { Next(Box<ActionArg>), Leaf }
            impl Drop for ActionArg { fn drop(&mut self) {} }
            fn consume(value: ActionArg) {
                match value { ActionArg::Next(inner) => drop(inner), ActionArg::Leaf => {} }
            }
            fn borrow(value: &ActionArg) {
                match value { ActionArg::Next(inner) => { let _ = inner; }, ActionArg::Leaf => {} }
            }
            "#,
        );
        let ownership = findings
            .iter()
            .find(|finding| finding.analysis_kind == "recursive_ownership_drop_glue")
            .expect("recursive ownership");
        let hazards = ownership.details["owned_pattern_match_hazards"]
            .as_array()
            .expect("hazards");
        assert_eq!(hazards.len(), 1);
        assert_eq!(hazards[0]["by_value_bindings"][0], "inner");
    }

    #[test]
    fn derived_serialization_families_have_recursive_generated_paths() {
        let (_, _, findings) = analyze_fixture(
            r#"
            #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Encode, Decode, Message)]
            enum Node { Next(Box<Node>), Leaf }
            "#,
        );
        let ownership = findings
            .iter()
            .find(|finding| finding.analysis_kind == "recursive_ownership_drop_glue")
            .expect("recursive ownership");
        let operations = ownership.details["generated_operation_paths"]
            .as_array()
            .expect("generated operations")
            .iter()
            .filter_map(|path| path["operation"].as_str())
            .collect::<HashSet<_>>();
        for expected in [
            "Drop",
            "Clone",
            "Debug",
            "Eq",
            "Hash",
            "serde::Serialize",
            "serde::Deserialize",
            "bincode::Encode",
            "bincode::Decode",
            "protobuf",
        ] {
            assert!(
                operations.contains(expected),
                "missing {expected}: {operations:?}"
            );
        }
    }

    #[test]
    fn traversal_and_representation_findings_have_operation_witnesses() {
        let (_, _, findings) = analyze_fixture(
            r#"
            struct PathMap;
            impl PathMap { fn iter(&self) -> std::vec::IntoIter<u8> { vec![].into_iter() } }
            fn materialize(map: PathMap) -> Vec<u8> {
                let mut frontier = Vec::new();
                for value in map.iter() { frontier.push(value); }
                frontier.split_off(0).to_vec()
            }
            fn duplicate_index(map: PathMap) {
                let mut by_path = std::collections::HashMap::new();
                for value in map.iter() { by_path.insert(value, true); }
            }
            fn vectorize(map: PathMap) {
                let mut paths = Vec::new();
                for value in map { paths.push(value); }
            }
            fn api(map: PathMap) -> Vec<u8> { materialize(map) }
            "#,
        );
        let complexity = findings
            .iter()
            .find(|finding| finding.analysis_kind == "traversal_complexity_memory_slope")
            .expect("complexity finding");
        assert!(
            !complexity.details["static_operation_witnesses"]
                .as_array()
                .expect("operation witnesses")
                .is_empty()
        );
        assert!(findings.iter().any(|finding| {
            finding.analysis_kind == "representation_escape"
                && finding.title.contains("Interprocedural")
        }));
        assert!(findings.iter().any(|finding| {
            finding.analysis_kind == "representation_escape"
                && finding.details["escape_operation"] == "method:insert"
                && finding.details["candidate_replacements"]
                    .as_array()
                    .is_some_and(|replacements| {
                        replacements
                            .iter()
                            .any(|replacement| replacement == "PathMap-native lookup/index API")
                    })
        }));
        assert!(findings.iter().any(|finding| {
            finding.analysis_kind == "representation_escape"
                && finding.details["escape_operation"] == "method:push"
        }));
    }

    #[test]
    fn distinct_nonrecursive_clones_do_not_imply_clone_amplification() {
        let (extracted, _, findings) = analyze_fixture(
            r#"
            fn clone_distinct(left: Vec<u8>, right: Vec<u8>) -> (Vec<u8>, Vec<u8>) {
                (left.clone(), right.clone())
            }
            fn clone_repeated(input: Vec<u8>) -> (Vec<u8>, Vec<u8>) {
                (input.clone(), input.clone())
            }
            "#,
        );
        let symbol_id = |name: &str| {
            extracted
                .symbols
                .iter()
                .find(|symbol| symbol.name == name)
                .map(|symbol| symbol.symbol_id.as_str())
                .expect("fixture function")
        };
        assert!(!findings.iter().any(|finding| {
            finding.analysis_kind == "traversal_complexity_memory_slope"
                && finding.symbol_id.as_deref() == Some(symbol_id("clone_distinct"))
        }));
        let repeated = findings
            .iter()
            .find(|finding| {
                finding.analysis_kind == "traversal_complexity_memory_slope"
                    && finding.symbol_id.as_deref() == Some(symbol_id("clone_repeated"))
            })
            .expect("repeated receiver clone amplification");
        assert_eq!(repeated.details["repeated_clone_receiver"], true);
    }

    #[test]
    fn pathmap_native_serialization_without_element_walk_is_not_an_escape() {
        let (_, _, findings) = analyze_fixture(
            r#"
            struct PathMap;
            impl PathMap { fn serialize(&self) {} }
            fn native(map: PathMap) { map.serialize(); }
            "#,
        );
        assert!(
            !findings
                .iter()
                .any(|finding| finding.analysis_kind == "representation_escape")
        );
    }

    #[test]
    fn consensus_reachability_reports_every_resolved_caller_path() {
        let (_, _, findings) = analyze_fixture(
            r#"
            fn entry() { helper(); }
            fn helper() { persist_state(); }
            fn persist_state() {}
            "#,
        );
        let impacts = findings
            .iter()
            .filter(|finding| finding.analysis_kind == "consensus_impact")
            .collect::<Vec<_>>();
        assert_eq!(impacts.len(), 3);
        assert!(impacts.iter().any(|finding| {
            finding.details["concrete_path"]
                .as_array()
                .is_some_and(|path| path.len() == 3)
        }));
    }

    #[test]
    fn generated_provenance_points_to_source_generator() {
        let (_, _, findings) = analyze_fixture("#[derive(Clone)] struct Item(u8);");
        let provenance = findings
            .iter()
            .filter(|finding| finding.analysis_kind == "generated_code_provenance")
            .collect::<Vec<_>>();
        assert!(provenance.iter().any(|finding| {
            finding.details["generator"] == "derive(Clone)"
                && finding.details["generated_symbol_count"] == 1
                && finding.details["generated_output_is_source_of_truth"] == false
        }));
    }

    #[test]
    fn generated_operation_provenance_preserves_the_declared_derive_name() {
        let (_, _, findings) = analyze_fixture("#[derive(PartialEq)] struct Item(u8);");
        assert!(findings.iter().any(|finding| {
            finding.analysis_kind == "generated_code_provenance"
                && finding.details["generator"] == "derive(PartialEq)"
                && finding.witness_path.iter().any(|symbol| {
                    symbol["qualified_name"]
                        .as_str()
                        .is_some_and(|name| name.contains(" as Eq>::eq"))
                })
        }));
    }

    #[test]
    fn scip_macro_definition_maps_back_to_invocation_generator() {
        let source = "macro_rules! make { () => { fn emitted() {} } }\nmake!();\n";
        let mut extracted = extract(source);
        let index = scip::ScipIndex {
            documents: vec![scip::ScipDocument {
                relative_path: "src/lib.rs".to_string(),
                occurrences: vec![scip::ScipOccurrence {
                    range: vec![1, 0, 4],
                    symbol: "rust-analyzer cargo fixture emitted().".to_string(),
                    roles: 1,
                    enclosing_range: vec![],
                }],
                symbols: vec![scip::ScipSymbol {
                    symbol: "rust-analyzer cargo fixture emitted().".to_string(),
                    kind: 12,
                    display_name: "emitted".to_string(),
                    enclosing_symbol: String::new(),
                }],
            }],
            ..Default::default()
        };
        let mut coverage = Coverage::default();
        let _ = resolve_rust_edges(&mut extracted, Some(&index), &mut coverage);
        let generated = extracted
            .symbols
            .iter()
            .find(|symbol| is_macro_generated_symbol(symbol))
            .expect("macro-generated definition");
        assert_eq!(
            generated.generated_origin.as_ref().unwrap()["generator"],
            "make"
        );
        assert_eq!(generated.definition_span.as_ref().unwrap().start_line, 2);
    }

    #[test]
    fn compiler_expansion_adds_generated_recursive_field_ownership() {
        let source = "macro_rules! make { () => { struct GeneratedNode { next: Option<Box<GeneratedNode>> } } }\nmake!();\n";
        let mut extracted = extract(source);
        let invocation = SourceSpan {
            file: "src/lib.rs".to_string(),
            start_line: 2,
            start_column: 0,
            end_line: 2,
            end_column: 8,
        };
        let generated_id = stable_id("scip", "fixture GeneratedNode#");
        extracted.symbols.push(SemanticSymbol {
            symbol_id: generated_id.clone(),
            parser_symbol_id: None,
            file_id: Some(1),
            language: "rust".to_string(),
            name: "GeneratedNode".to_string(),
            qualified_name: "rust-analyzer cargo fixture GeneratedNode#".to_string(),
            kind: "macro_generated_struct".to_string(),
            relative_path: Some("src/lib.rs".to_string()),
            definition_span: Some(invocation.clone()),
            cfg_context: json!({"profile":{"name":"default"}}),
            generated_origin: Some(json!({
                "kind":"macro_invocation","generator":"make","source":invocation,
                "source_of_truth":"macro invocation"
            })),
            signature: None,
            evidence: json!({"engine":"rust-analyzer-scip","generated":true,"scip_kind":49}),
        });
        let expansion = super::super::rust_expand::ExpandedUnit {
            package: "fixture".to_string(),
            target: "lib".to_string(),
            source: "struct GeneratedNode { next: Option<Box<GeneratedNode>> }".to_string(),
        };
        let mut coverage = Coverage::default();
        merge_expanded_ownership(&mut extracted, &[expansion], &mut coverage)
            .expect("valid compiler expansion");
        let generated_field = extracted
            .symbols
            .iter()
            .find(|symbol| symbol.kind == "generated_field")
            .expect("expanded field fact");
        assert_eq!(generated_field.name, "next");
        assert_eq!(
            generated_field.generated_origin.as_ref().unwrap()["generator"],
            "make"
        );
        let mut edges = resolve_ownership_edges(
            &extracted,
            &ProjectAnalysisOverride::default(),
            &mut coverage,
        );
        materialize_rust_generated_facts(&mut extracted, &mut edges);
        attach_edge_context(&extracted.symbols, &mut edges);
        assert!(edges.iter().any(|edge| {
            edge.edge_kind == "owns"
                && edge.source_symbol_id == generated_id
                && edge.target_symbol_id.as_deref() == Some(generated_id.as_str())
                && edge.resolution_status == "compiler_expansion_exact"
        }));
        let mut findings = analyze_rust(&extracted, &edges, &ProjectAnalysisOverride::default());
        findings.extend(generated_provenance_findings(&extracted));
        assert!(findings.iter().any(|finding| {
            finding.analysis_kind == "recursive_ownership_drop_glue"
                && finding.details["generated_operation_paths"]
                    .as_array()
                    .is_some_and(|paths| !paths.is_empty())
        }));
        assert!(findings.iter().any(|finding| {
            finding.analysis_kind == "generated_code_provenance"
                && finding.details["generator"] == "make"
                && finding.details["generated_symbol_count"] == 2
        }));
    }

    #[test]
    fn malformed_compiler_expansion_fails_the_snapshot() {
        let mut extracted = extract("struct Source;");
        let expansion = super::super::rust_expand::ExpandedUnit {
            package: "fixture".to_string(),
            target: "lib".to_string(),
            source: "struct".to_string(),
        };
        let mut coverage = Coverage::default();
        let error = merge_expanded_ownership(&mut extracted, &[expansion], &mut coverage)
            .expect_err("invalid compiler output must not publish partial facts");
        assert!(error.contains("compiler expansion fixture:lib could not be parsed"));
    }

    #[test]
    fn scip_reference_outside_exact_callee_span_does_not_create_call_edge() {
        let source = "fn target() {}\nfn other() {}\nfn caller() { other(); let _ = target; }\n";
        let mut extracted = extract(source);
        let index = scip::ScipIndex {
            documents: vec![scip::ScipDocument {
                relative_path: "src/lib.rs".to_string(),
                occurrences: vec![scip::ScipOccurrence {
                    range: vec![2, 31, 37],
                    symbol: "rust-analyzer cargo fixture target().".to_string(),
                    roles: 0,
                    enclosing_range: vec![],
                }],
                symbols: vec![],
            }],
            ..Default::default()
        };
        let mut coverage = Coverage::default();
        let edges = resolve_rust_edges(&mut extracted, Some(&index), &mut coverage);
        let caller = extracted
            .symbols
            .iter()
            .find(|symbol| symbol.name == "caller")
            .expect("caller");
        assert_eq!(
            edges
                .iter()
                .filter(|edge| edge.source_symbol_id == caller.symbol_id)
                .count(),
            1
        );
        assert!(
            edges
                .iter()
                .all(|edge| edge.resolution_status != "exact_scip")
        );
    }

    #[test]
    fn generated_harness_body_parses_for_mutable_async_unsafe_inputs() {
        let arguments = vec![HarnessArgument {
            input_type: "u32".to_string(),
            mode: HarnessArgumentMode::MutableReference,
        }];
        let body = harness_call_body("oracle", "replacement", &arguments, true, true, true);
        let fixture = format!("fn check(input: (u32,)) {{ {body} }}");
        syn::parse_file(&fixture).expect("generated harness body must be valid Rust syntax");
        assert!(body.contains("let (mut pgmcp_arg_0,) = input"));
        assert!(body.contains("runtime.block_on(unsafe"));
        assert!(body.contains("assert_eq!(pgmcp_expected_arg_0, pgmcp_arg_0)"));
    }

    #[test]
    fn invalid_analysis_configuration_is_rejected_before_execution() {
        let global = crate::config::AnalysisConfig {
            timeout_secs: 0,
            ..Default::default()
        };
        assert!(
            validate_analysis_configuration(&global, &ProjectAnalysisOverride::default()).is_err()
        );
        let mut project = ProjectAnalysisOverride::default();
        project.rust_profiles.push(project.rust_profiles[0].clone());
        assert!(
            validate_analysis_configuration(&crate::config::AnalysisConfig::default(), &project)
                .is_err()
        );
    }

    #[test]
    fn analysis_aliases_are_language_neutral() {
        assert_eq!(
            canonical_analysis("drop-glue"),
            "recursive_ownership_drop_glue"
        );
        assert_eq!(
            canonical_analysis("memory-slope"),
            "traversal_complexity_memory_slope"
        );
        assert_eq!(canonical_analysis("consensus"), "consensus_impact");
    }

    #[test]
    fn slope_uses_input_dimension_not_replicate_order() {
        let points = [(100.0, 1_000.0), (10.0, 100.0), (50.0, 500.0)];
        assert!((linear_slope(&points).expect("slope") - 10.0).abs() < 1e-9);
    }

    #[test]
    fn reverse_multi_source_paths_are_deterministic() {
        let make = |source: &str, target: &str| {
            edge(
                source,
                Some(target.to_string()),
                Some(target.to_string()),
                "call",
                None,
                Some("direct"),
                "lexically_unique",
                0.9,
                json!({"engine":"fixture"}),
            )
        };
        let mut edges = [
            make("start", "right"),
            make("right", "sink"),
            make("start", "left"),
            make("left", "sink"),
        ];
        let targets = HashSet::from(["sink"]);
        let forward_refs = edges.iter().collect::<Vec<_>>();
        let forward = shortest_next_hops_to_targets(&forward_refs, &targets);
        edges.reverse();
        let reverse_refs = edges.iter().collect::<Vec<_>>();
        let reverse = shortest_next_hops_to_targets(&reverse_refs, &targets);

        assert_eq!(forward, reverse);
        assert_eq!(
            path_from_next_hops("start", &targets, &forward),
            Some(vec![
                "start".to_string(),
                "left".to_string(),
                "sink".to_string()
            ])
        );
        assert_eq!(path_from_next_hops("missing", &targets, &forward), None);
    }

    #[test]
    fn generated_operation_model_does_not_invent_eq_marker_traversal() {
        assert!(generated_operations_for_derive("Eq").is_empty());
        assert_eq!(
            generated_operations_for_derive("PartialEq"),
            &[("Eq", "eq")]
        );
    }

    #[test]
    fn maybe_uninit_blocks_every_generated_traversal_family() {
        for operation in [
            "Drop", "Clone", "Debug", "Eq", "Hash", "serde", "bincode", "protobuf",
        ] {
            assert!(!operation_traverses(&["Option", "MaybeUninit"], operation));
        }
        assert!(!operation_traverses(&["ManuallyDrop"], "Drop"));
        assert!(operation_traverses(&["ManuallyDrop"], "Debug"));
    }

    #[test]
    fn unresolved_edge_identity_includes_the_display_target() {
        let span = SourceSpan {
            file: "src/lib.rs".to_string(),
            start_line: 4,
            start_column: 8,
            end_line: 4,
            end_column: 31,
        };
        let left = edge(
            "rust:owner",
            None,
            Some("Key".to_string()),
            "owns",
            Some(span.clone()),
            Some("field_type"),
            "unresolved",
            0.0,
            json!({"field_name":"entries"}),
        );
        let right = edge(
            "rust:owner",
            None,
            Some("Value".to_string()),
            "owns",
            Some(span),
            Some("field_type"),
            "unresolved",
            0.0,
            json!({"field_name":"entries"}),
        );

        assert_ne!(left.fingerprint, right.fingerprint);
        let mut edges = vec![left, right];
        reconcile_edge_fingerprint_collisions(&mut edges, &mut Coverage::default())
            .expect("distinct unresolved targets must persist independently");
        assert_eq!(edges.len(), 2);
    }

    #[test]
    fn exact_duplicate_edges_still_coalesce() {
        let duplicate = edge(
            "rust:owner",
            None,
            Some("Node".to_string()),
            "owns",
            None,
            Some("field_type"),
            "unresolved",
            0.0,
            json!({"field_name":"children"}),
        );
        let mut edges = vec![duplicate.clone(), duplicate];
        let mut coverage = Coverage::default();

        reconcile_edge_fingerprint_collisions(&mut edges, &mut coverage)
            .expect("equivalent edges should coalesce");
        assert_eq!(edges.len(), 1);
        assert!(coverage.limitations[0].contains("merged 1 duplicate semantic edge"));
    }

    #[test]
    fn edge_identity_preserves_distinct_ownership_paths() {
        let span = SourceSpan {
            file: "src/lib.rs".to_string(),
            start_line: 9,
            start_column: 4,
            end_line: 9,
            end_column: 44,
        };
        let mut direct = edge(
            "rust:owner",
            None,
            Some("Node".to_string()),
            "owns",
            Some(span.clone()),
            Some("field_type"),
            "unresolved",
            0.0,
            json!({"field_name":"nodes","wrappers":["Result"]}),
        );
        let mut nested = edge(
            "rust:owner",
            None,
            Some("Node".to_string()),
            "owns",
            Some(span),
            Some("field_type"),
            "unresolved",
            0.0,
            json!({"field_name":"nodes","wrappers":["Result","Vec"]}),
        );
        direct.cfg_context = json!({"profile":{"name":"default"}});
        nested.cfg_context = direct.cfg_context.clone();
        // The final persisted context is attached after edge construction, so
        // collision reconciliation must re-address both records.
        direct.fingerprint.clear();
        nested.fingerprint.clear();
        let mut edges = vec![direct, nested];

        reconcile_edge_fingerprint_collisions(&mut edges, &mut Coverage::default())
            .expect("different ownership paths are separate semantic facts");
        assert_eq!(edges.len(), 2);
        assert_ne!(edges[0].fingerprint, edges[1].fingerprint);
    }

    #[test]
    fn repeated_and_attribute_generated_symbols_get_unique_ids() {
        let extracted = extract(
            r#"
                #[cfg(feature = "same")]
                fn repeated() {}
                #[cfg(feature = "same")]
                fn repeated() {}
                #[route(alpha)]
                fn generated() {}
                #[route(beta)]
                fn generated() {}
            "#,
        );
        let ids = extracted
            .symbols
            .iter()
            .map(|symbol| symbol.symbol_id.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(ids.len(), extracted.symbols.len());
        assert!(extracted.symbols.iter().any(|symbol| {
            symbol.name == "repeated" && symbol.evidence["lexical_collision_ordinal"] == json!(1)
        }));
    }

    #[tokio::test]
    async fn proc_macro_token_grammar_publishes_explicit_partial_coverage() {
        let root = tempfile::tempdir().expect("temporary project root");
        let source = IndexedSource {
            file_id: 1,
            path: root.path().join("src/lib.rs").display().to_string(),
            relative_path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            content: Some(
                "#[duplicate_item(T; [u8]; [u16])] fn generated(value: reft([T])) {}".to_string(),
            ),
            content_hash: None,
            extracted_content_hash: None,
            recoverable: false,
            truncated: false,
        };
        let project = ProjectAnalysisOverride::default();
        let request = AnalysisRequest {
            project: "fixture".to_string(),
            profiles: vec!["default".to_string()],
            analyses: Vec::new(),
            execution_mode: "safe".to_string(),
        };
        let cancel = AtomicBool::new(false);
        let bundle = rust_bundle(
            &[source],
            root.path(),
            &project.rust_profiles[0],
            &request,
            &crate::config::AnalysisConfig::default(),
            &project,
            &cancel,
        )
        .await
        .expect("balanced proc-macro token grammar should publish partial coverage");
        assert_eq!(bundle.coverage.fallback_parsed_files, 1);
        assert_eq!(bundle.coverage.partial_files, ["src/lib.rs"]);
        assert_eq!(bundle.coverage.failed_files, 0);
    }

    #[tokio::test]
    async fn incomplete_rust_source_generation_fails_closed() {
        let root = tempfile::tempdir().expect("temporary project root");
        let source = IndexedSource {
            file_id: 1,
            path: root.path().join("src/lib.rs").display().to_string(),
            relative_path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            content: Some("fn broken(".to_string()),
            content_hash: None,
            extracted_content_hash: None,
            recoverable: false,
            truncated: false,
        };
        let project = ProjectAnalysisOverride::default();
        let request = AnalysisRequest {
            project: "fixture".to_string(),
            profiles: vec!["default".to_string()],
            analyses: Vec::new(),
            execution_mode: "safe".to_string(),
        };
        let cancel = AtomicBool::new(false);
        let error = rust_bundle(
            &[source],
            root.path(),
            &project.rust_profiles[0],
            &request,
            &crate::config::AnalysisConfig::default(),
            &project,
            &cancel,
        )
        .await
        .expect_err("partial Rust facts must never replace an active generation");
        assert!(error.contains("refusing to publish an incomplete Rust semantic generation"));
        assert!(error.contains("src/lib.rs"));
    }

    #[tokio::test]
    async fn legacy_oversized_rust_source_is_included_in_semantic_analysis() {
        let root = tempfile::tempdir().expect("temporary project root");
        let path = root.path().join("src/lib.rs");
        std::fs::create_dir_all(path.parent().expect("source parent"))
            .expect("create source directory");
        let content = "fn recursive() { recursive(); }\n";
        std::fs::write(&path, content).expect("write source");
        let metadata = std::fs::metadata(&path).expect("source metadata");
        let legacy_hash = crate::db::disk_read::legacy_metadata_content_hash(&metadata)
            .expect("legacy metadata identity");
        let source = IndexedSource {
            file_id: 1,
            path: path.display().to_string(),
            relative_path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            content: None,
            content_hash: Some(legacy_hash),
            extracted_content_hash: Some(legacy_hash),
            recoverable: false,
            truncated: true,
        };
        let project = ProjectAnalysisOverride::default();
        let request = AnalysisRequest {
            project: "fixture".to_string(),
            profiles: vec!["default".to_string()],
            analyses: Vec::new(),
            execution_mode: "safe".to_string(),
        };
        let cancel = AtomicBool::new(false);

        let bundle = rust_bundle(
            &[source],
            root.path(),
            &project.rust_profiles[0],
            &request,
            &crate::config::AnalysisConfig::default(),
            &project,
            &cancel,
        )
        .await
        .expect("legacy oversized source should be parsed into the semantic snapshot");

        assert_eq!(bundle.coverage.indexed_files, 1);
        assert_eq!(bundle.coverage.parsed_files, 1);
        assert_eq!(bundle.coverage.skipped_unavailable_source, 0);
    }

    #[tokio::test]
    async fn missing_disk_backed_rust_source_fails_closed() {
        let root = tempfile::tempdir().expect("temporary project root");
        let path = root.path().join("src/missing.rs");
        let source = IndexedSource {
            file_id: 1,
            path: path.display().to_string(),
            relative_path: "src/missing.rs".to_string(),
            language: "rust".to_string(),
            content: None,
            content_hash: Some(crate::db::disk_read::content_hash_i64(b"fn missing() {}\n")),
            extracted_content_hash: None,
            recoverable: true,
            truncated: true,
        };
        let project = ProjectAnalysisOverride::default();
        let request = AnalysisRequest {
            project: "fixture".to_string(),
            profiles: vec!["default".to_string()],
            analyses: Vec::new(),
            execution_mode: "safe".to_string(),
        };
        let cancel = AtomicBool::new(false);

        let error = rust_bundle(
            &[source],
            root.path(),
            &project.rust_profiles[0],
            &request,
            &crate::config::AnalysisConfig::default(),
            &project,
            &cancel,
        )
        .await
        .expect_err("a missing storage-limited source must prevent partial publication");

        assert!(error.contains("src/missing.rs"));
        assert!(error.contains("recoverable"));
    }

    #[test]
    fn missing_source_is_not_filtered_before_verification() {
        let source = IndexedSource {
            file_id: 1,
            path: "/definitely/missing/src/lib.rs".to_string(),
            relative_path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            content: None,
            content_hash: Some(1),
            extracted_content_hash: None,
            recoverable: true,
            truncated: true,
        };

        assert!(source_is_included(&source, &[]));
        assert!(!source_is_included(&source, &["missing".to_string()]));
    }

    #[test]
    fn rust_source_verification_requires_a_verified_disk_hash() {
        let root = tempfile::tempdir().expect("temporary project root");
        let path = root.path().join("src/lib.rs");
        std::fs::create_dir_all(path.parent().expect("source parent"))
            .expect("create source directory");
        let content = "fn verified() {}\n";
        std::fs::write(&path, content).expect("write source");
        let sources = [IndexedSource {
            file_id: 1,
            path: path.display().to_string(),
            relative_path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            content: None,
            content_hash: Some(crate::db::disk_read::content_hash_i64(content.as_bytes())),
            extracted_content_hash: None,
            recoverable: true,
            truncated: false,
        }];
        let mut verified = HashSet::new();

        let unavailable = verify_analysis_sources(&sources, root.path(), &mut verified);

        assert!(unavailable.is_empty());
        assert!(sources[0].content.is_none());
        assert_eq!(verified.len(), 1);
    }

    #[test]
    fn rust_source_verification_reports_a_concurrent_edit() {
        let root = tempfile::tempdir().expect("temporary project root");
        let path = root.path().join("src/lib.rs");
        std::fs::create_dir_all(path.parent().expect("source parent"))
            .expect("create source directory");
        std::fs::write(&path, "fn current() {}\n").expect("write source");
        let sources = [IndexedSource {
            file_id: 1,
            path: path.display().to_string(),
            relative_path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            content: None,
            content_hash: Some(crate::db::disk_read::content_hash_i64(
                b"fn previously_indexed() {}\n",
            )),
            extracted_content_hash: None,
            recoverable: true,
            truncated: false,
        }];

        let unavailable = verify_analysis_sources(&sources, root.path(), &mut HashSet::new());

        assert_eq!(unavailable.len(), 1);
        assert_eq!(unavailable[0].relative_path, "src/lib.rs");
        assert_eq!(unavailable[0].reason, "hash_mismatch");
        assert!(sources[0].content.is_none());
    }

    #[test]
    fn generic_source_requires_current_symbol_extraction() {
        let root = tempfile::tempdir().expect("temporary project root");
        let path = root.path().join("src/module.py");
        std::fs::create_dir_all(path.parent().expect("source parent"))
            .expect("create source directory");
        let content = "def analyzed():\n    return 1\n";
        std::fs::write(&path, content).expect("write source");
        let content_hash = crate::db::disk_read::content_hash_i64(content.as_bytes());
        let mut sources = [IndexedSource {
            file_id: 1,
            path: path.display().to_string(),
            relative_path: "src/module.py".to_string(),
            language: "python".to_string(),
            content: None,
            content_hash: Some(content_hash),
            extracted_content_hash: None,
            recoverable: true,
            truncated: true,
        }];

        let stale = verify_analysis_sources(&sources, root.path(), &mut HashSet::new());
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].reason, "symbol_extraction_stale");

        sources[0].extracted_content_hash = Some(content_hash);
        let current = verify_analysis_sources(&sources, root.path(), &mut HashSet::new());
        assert!(current.is_empty());
    }

    #[test]
    fn stored_source_requires_matching_content_hash() {
        let root = tempfile::tempdir().expect("temporary project root");
        let content = "def analyzed():\n    return 1\n";
        let actual_hash = crate::db::disk_read::content_hash_i64(content.as_bytes());
        let mut sources = [IndexedSource {
            file_id: 1,
            path: root.path().join("src/module.py").display().to_string(),
            relative_path: "src/module.py".to_string(),
            language: "python".to_string(),
            content: Some(content.to_string()),
            content_hash: Some(actual_hash.wrapping_add(1)),
            extracted_content_hash: Some(actual_hash.wrapping_add(1)),
            recoverable: false,
            truncated: false,
        }];

        let stale = verify_analysis_sources(&sources, root.path(), &mut HashSet::new());
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].reason, "hash_mismatch");

        sources[0].content_hash = Some(actual_hash);
        sources[0].extracted_content_hash = Some(actual_hash);
        let current = verify_analysis_sources(&sources, root.path(), &mut HashSet::new());
        assert!(current.is_empty());
    }

    #[test]
    fn source_generation_changes_when_indexed_content_changes() {
        let source = IndexedSource {
            file_id: 1,
            path: "/workspace/src/lib.rs".to_string(),
            relative_path: "src/lib.rs".to_string(),
            language: "rust".to_string(),
            content: None,
            content_hash: Some(1),
            extracted_content_hash: None,
            recoverable: true,
            truncated: false,
        };
        let before = source_generation(std::slice::from_ref(&source));
        let mut changed = source;
        changed.content_hash = Some(2);

        assert_ne!(before, source_generation(&[changed]));
    }
}
