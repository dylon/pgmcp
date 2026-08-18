//! Exact libcpg clone classes plus deterministic embedding-LSH candidates.
//!
//! libcpg classifies Type-1/2 syntax, Type-3 multiset, and bounded Type-4 PDG
//! clones over the project's import-aware live CPG. The independent embedding
//! channel uses seeded random-hyperplane SimHash only to generate candidate
//! pairs, then ranks those candidates by exact cosine similarity. Neither
//! channel silently truncates internal search: libcpg and this adapter return
//! explicit budget errors before candidate omission.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;

use libcpg::pattern::CloneOptions;
use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use serde::Serialize;
use serde_json::json;

use crate::context::SystemContext;
use crate::cpg::live::LiveProject;
use crate::mcp::server::LshCloneDetectionParams;
use crate::mcp::tools::sema_helpers::effects::effect_counts;
use crate::mcp::tools::sota_helpers::{json_result, pool_or_err, project_id_or_err};

const DEFAULT_CLONE_SIMILARITY: f64 = 0.85;
const DEFAULT_CLONE_LIMIT: i32 = 50;
const MAX_CLONE_LIMIT: i32 = 500;
const MAX_EMBEDDED_CHUNKS: usize = 5_000;
const MAX_LSH_CANDIDATE_PAIRS: usize = 100_000;
const HYPERPLANE_BITS: usize = 64;
const BAND_BITS: u8 = 16;
const BAND_COUNT: u8 = 4;

type EmbeddedChunk = (i64, String, i32, i32, Vec<f32>, u64);

/// One exact-cosine-ranked pair admitted by a shared SimHash band.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct LshPair {
    chunk_a_id: i64,
    file_a: String,
    lines_a: [i32; 2],
    chunk_b_id: i64,
    file_b: String,
    lines_b: [i32; 2],
    cosine_similarity: f64,
    simhash_cosine_estimate: f64,
    hamming: u32,
}

/// Deterministic per-seed Gaussian hyperplanes via xorshift64 + Box-Muller.
fn make_hyperplanes(num_bits: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut state = seed.max(1);
    let next = |state: &mut u64| {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        (*state as f64) / (u64::MAX as f64)
    };
    let mut out = Vec::with_capacity(num_bits);
    for _ in 0..num_bits {
        let mut row = Vec::with_capacity(dim);
        for _ in 0..dim {
            let u1 = next(&mut state).max(1e-12);
            let u2 = next(&mut state);
            let radius = ((-2.0_f64 * u1.ln()).max(0.0)).sqrt();
            row.push((radius * (2.0 * std::f64::consts::PI * u2).cos()) as f32);
        }
        out.push(row);
    }
    out
}

fn signature(embedding: &[f32], hyperplanes: &[Vec<f32>]) -> u64 {
    let mut signature = 0u64;
    for (index, hyperplane) in hyperplanes.iter().enumerate() {
        let dot = embedding
            .iter()
            .zip(hyperplane)
            .fold(0.0_f64, |sum, (left, right)| {
                sum + f64::from(*left) * f64::from(*right)
            });
        if dot >= 0.0 {
            signature |= 1u64 << index;
        }
    }
    signature
}

fn hamming(left: u64, right: u64) -> u32 {
    (left ^ right).count_ones()
}

fn cosine(left: &[f32], right: &[f32]) -> f64 {
    let (dot, left_norm, right_norm) = left.iter().zip(right).fold(
        (0.0_f64, 0.0_f64, 0.0_f64),
        |(dot, left_norm, right_norm), (left, right)| {
            let left = f64::from(*left);
            let right = f64::from(*right);
            (
                dot + left * right,
                left_norm + left * left,
                right_norm + right * right,
            )
        },
    );
    if left_norm == 0.0 || right_norm == 0.0 {
        0.0
    } else {
        (dot / (left_norm.sqrt() * right_norm.sqrt())).clamp(-1.0, 1.0)
    }
}

fn lsh_pairs(
    chunks: &[EmbeddedChunk],
    min_similarity: f64,
    limit: usize,
) -> Result<(Vec<LshPair>, usize), McpError> {
    let mut buckets = BTreeMap::<(u8, u16), Vec<usize>>::new();
    for (index, chunk) in chunks.iter().enumerate() {
        for band in 0..BAND_COUNT {
            let bits = ((chunk.5 >> (band * BAND_BITS)) & 0xffff) as u16;
            buckets.entry((band, bits)).or_default().push(index);
        }
    }

    let mut candidates = BTreeSet::new();
    for indices in buckets.values() {
        for left in 0..indices.len() {
            for right in left + 1..indices.len() {
                let pair = (
                    indices[left].min(indices[right]),
                    indices[left].max(indices[right]),
                );
                if candidates.insert(pair) && candidates.len() > MAX_LSH_CANDIDATE_PAIRS {
                    return Err(McpError::internal_error(
                        format!(
                            "embedding LSH needs more than {MAX_LSH_CANDIDATE_PAIRS} distinct candidate pairs; refine the indexed chunk corpus"
                        ),
                        None,
                    ));
                }
            }
        }
    }
    let candidate_count = candidates.len();

    let mut pairs = candidates
        .into_iter()
        .filter_map(|(left, right)| {
            let first = &chunks[left];
            let second = &chunks[right];
            let exact = cosine(&first.4, &second.4);
            (exact >= min_similarity).then(|| {
                let distance = hamming(first.5, second.5);
                LshPair {
                    chunk_a_id: first.0,
                    file_a: first.1.clone(),
                    lines_a: [first.2, first.3],
                    chunk_b_id: second.0,
                    file_b: second.1.clone(),
                    lines_b: [second.2, second.3],
                    cosine_similarity: exact,
                    simhash_cosine_estimate: (std::f64::consts::PI * f64::from(distance)
                        / HYPERPLANE_BITS as f64)
                        .cos(),
                    hamming: distance,
                }
            })
        })
        .collect::<Vec<_>>();
    pairs.sort_by(|left, right| {
        right
            .cosine_similarity
            .total_cmp(&left.cosine_similarity)
            .then_with(|| left.file_a.cmp(&right.file_a))
            .then_with(|| left.lines_a.cmp(&right.lines_a))
            .then_with(|| left.chunk_a_id.cmp(&right.chunk_a_id))
            .then_with(|| left.file_b.cmp(&right.file_b))
            .then_with(|| left.lines_b.cmp(&right.lines_b))
            .then_with(|| left.chunk_b_id.cmp(&right.chunk_b_id))
    });
    pairs.truncate(limit);
    Ok((pairs, candidate_count))
}

pub async fn tool_lsh_clone_detection(
    ctx: &SystemContext,
    params: LshCloneDetectionParams,
) -> Result<CallToolResult, McpError> {
    tracing::debug!(tool = "lsh_clone_detection", "MCP tool invoked");
    ctx.stats().mcp_requests.fetch_add(1, Ordering::Relaxed);
    let project = params.project.trim();
    let project_id = project_id_or_err(ctx, project).await?;
    let pool = pool_or_err(ctx)?;
    let min_similarity = normalize_similarity(params.min_similarity)?;
    let limit = params
        .limit
        .unwrap_or(DEFAULT_CLONE_LIMIT)
        .clamp(1, MAX_CLONE_LIMIT) as usize;

    let live = LiveProject::load(pool, project_id).await?;
    let analyzed_files = live.files.len();
    let analyzed_nodes = live.total_nodes;
    let analyzed_edges = live.total_edges;
    let program = live.into_program()?;
    let unsupported_by_language = program.unsupported_by_language.clone();
    let mut clone_classes = program.clone_classes(&CloneOptions {
        type3_threshold: min_similarity,
        ..CloneOptions::default()
    })?;
    let exact_clone_class_count = clone_classes.len();
    clone_classes.truncate(limit);

    let active = crate::embed::signature::read_active_signature(pool)
        .await
        .map_err(|error| {
            McpError::internal_error(format!("active embedding signature failed: {error}"), None)
        })?;
    let column = active.read_column();
    let sql = format!(
        "SELECT fc.id, f.relative_path, fc.start_line, fc.end_line, fc.{column}
         FROM file_chunks fc
         JOIN indexed_files f ON fc.file_id = f.id
         WHERE f.project_id = $1 AND fc.{column} IS NOT NULL
         ORDER BY f.relative_path, fc.start_line, fc.end_line, fc.id
         LIMIT $2"
    );
    let rows = sqlx::query_as::<_, (i64, String, i32, i32, Option<pgvector::Vector>)>(
        sqlx::AssertSqlSafe(sql.as_str()),
    )
    .bind(project_id)
    .bind(
        i64::try_from(MAX_EMBEDDED_CHUNKS.saturating_add(1)).expect("embedded chunk cap fits i64"),
    )
    .fetch_all(pool)
    .await
    .map_err(|error| {
        McpError::internal_error(format!("embedding clone query failed: {error}"), None)
    })?;

    if rows.len() > MAX_EMBEDDED_CHUNKS {
        return Err(McpError::internal_error(
            format!(
                "embedding clone analysis needs {} chunks, exceeding the configured cap of {}",
                rows.len(),
                MAX_EMBEDDED_CHUNKS
            ),
            None,
        ));
    }

    let dimension = rows
        .first()
        .and_then(|row| row.4.as_ref())
        .map_or_else(|| active.dim(), |vector| vector.as_slice().len());
    let hyperplanes = make_hyperplanes(HYPERPLANE_BITS, dimension, 42);
    let chunks = rows
        .into_iter()
        .filter_map(|(id, path, start, end, embedding)| {
            embedding.map(|embedding| {
                let values = embedding.as_slice().to_vec();
                let signature = signature(&values, &hyperplanes);
                (id, path, start, end, values, signature)
            })
        })
        .collect::<Vec<_>>();
    let (embedding_pairs, lsh_candidate_pairs) = lsh_pairs(&chunks, min_similarity, limit)?;

    let effect_breakdown = effect_counts(pool, project_id)
        .await
        .map_err(|error| {
            McpError::internal_error(format!("clone effect query failed: {error}"), None)
        })?
        .into_iter()
        .collect::<BTreeMap<_, _>>();

    json_result(&json!({
        "project": project,
        "min_similarity": min_similarity,
        "limit": limit,
        "analyzed_files": analyzed_files,
        "analyzed_cpg_nodes": analyzed_nodes,
        "analyzed_cpg_edges": analyzed_edges,
        "unsupported_by_language": unsupported_by_language,
        "exact_clone_classes": clone_classes,
        "exact_clone_class_count": exact_clone_class_count,
        "exact_clone_classes_truncated": exact_clone_class_count > clone_classes.len(),
        "embedding_pairs": embedding_pairs,
        "embedded_chunks": chunks.len(),
        "lsh_candidate_pairs": lsh_candidate_pairs,
        "embedding_model": active.model_name(),
        "embedding_dimension": active.dim(),
        "effect_breakdown": effect_breakdown,
        "guidance": "exact_clone_classes are libcpg Type-1/2 AST, Type-3 multiset, and bounded Type-4 PDG clone evidence over the import-aware live program CPG. embedding_pairs are a separate semantic-similarity screen: seeded 64-bit SimHash bands generate candidates, then exact cosine ranks and filters them. Inspect the exact class type and anchored members before extracting a shared abstraction."
    }))
}

fn normalize_similarity(raw: Option<f64>) -> Result<f64, McpError> {
    let value = raw.unwrap_or(DEFAULT_CLONE_SIMILARITY);
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(McpError::invalid_params(
            "min_similarity must be finite and in the range 0..=1",
            None,
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn chunk(id: i64, embedding: Vec<f32>) -> EmbeddedChunk {
        let hyperplanes = make_hyperplanes(HYPERPLANE_BITS, embedding.len(), 42);
        let signature = signature(&embedding, &hyperplanes);
        (
            id,
            format!("src/{id}.rs"),
            id as i32,
            id as i32,
            embedding,
            signature,
        )
    }

    #[test]
    fn hyperplanes_are_deterministic_for_seed() {
        assert_eq!(make_hyperplanes(4, 16, 42), make_hyperplanes(4, 16, 42));
    }

    #[test]
    fn exact_cosine_ranking_is_deterministic_and_descending() {
        let chunks = vec![
            chunk(1, vec![1.0, 0.0]),
            chunk(2, vec![0.9, 0.1]),
            chunk(3, vec![0.8, 0.2]),
        ];
        let (first, _) = lsh_pairs(&chunks, 0.0, 10).expect("LSH pairs");
        let (second, _) = lsh_pairs(&chunks, 0.0, 10).expect("repeat LSH pairs");
        assert_eq!(first, second);
        assert!(
            first
                .windows(2)
                .all(|pair| { pair[0].cosine_similarity >= pair[1].cosine_similarity })
        );
    }

    #[test]
    fn zero_vector_cosine_is_total() {
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    #[test]
    fn invalid_similarity_is_rejected() {
        for value in [f64::NAN, f64::INFINITY, -0.1, 1.1] {
            assert!(normalize_similarity(Some(value)).is_err());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]

        #[test]
        fn cosine_is_symmetric_finite_and_bounded(
            left in prop::collection::vec(-100.0f32..100.0, 0..32),
            right in prop::collection::vec(-100.0f32..100.0, 0..32),
        ) {
            let length = left.len().min(right.len());
            let first = cosine(&left[..length], &right[..length]);
            let second = cosine(&right[..length], &left[..length]);
            prop_assert!(first.is_finite());
            prop_assert!((-1.0..=1.0).contains(&first));
            prop_assert!((first - second).abs() <= 1e-12);
        }
    }
}
