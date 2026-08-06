pub mod admission;
pub mod backend;
pub mod failure_kind;
pub mod model;
pub mod pool;
pub mod rerank_ext;
pub mod signature;

pub use backend::EmbeddingBackend;
#[allow(unused_imports)]
pub use signature::{ActiveSignatureCache, EmbeddingSignature};
// CandleBackend re-exported for callers (incl. tests) wanting to plug
// the real model into EmbedSource::Backend(...). Not yet used by the
// daemon's primary embed path (which goes through EmbedSource::Pool).
#[allow(unused_imports)]
pub use backend::CandleBackend;
pub use model::Embedder;

use std::sync::Arc;

use crate::config::EmbeddingsConfig;
use crate::error::{PgmcpError, Result};

/// Source for query-time embeddings. Abstracts daemon (pool) vs CLI (lazy)
/// modes, plus the runtime-injectable backend used in tests.
#[derive(Clone)]
pub enum EmbedSource {
    /// Daemon mode: route through the embed pool's priority query channel.
    Pool(pool::QueryEmbedder),
    /// CLI mode: lazily create a local model on first use (no pool running).
    /// The model is held behind a `parking_lot::Mutex` so the synchronous
    /// `embed` call inside `embed_query` doesn't park the calling tokio
    /// task with a tokio mutex held — see the rationale on
    /// [`backend::CandleBackend`].
    // Kept for cross-crate integration tests and embedders that intentionally
    // construct a context without the resident daemon.
    #[allow(dead_code)]
    Lazy {
        cell: Arc<tokio::sync::OnceCell<Arc<parking_lot::Mutex<Embedder>>>>,
        config: EmbeddingsConfig,
    },
    /// Direct trait dispatch — production wraps `CandleBackend`; tests
    /// wrap `DeterministicEmbeddingBackend` from `pgmcp-testing`. Not yet
    /// constructed by daemon-mode `main.rs`, but consumed end-to-end by
    /// `pgmcp-testing/tests/mcp_tool_smoke.rs`.
    #[allow(dead_code)]
    Backend(Arc<dyn EmbeddingBackend>),
}

impl EmbedSource {
    /// Convenience constructor for CLI lazy mode.
    #[allow(dead_code)]
    pub fn lazy(config: EmbeddingsConfig) -> Self {
        Self::Lazy {
            cell: Arc::new(tokio::sync::OnceCell::new()),
            config,
        }
    }

    /// Wrap a trait-object embedding backend. Tests pass
    /// `DeterministicEmbeddingBackend`; production code that wants to
    /// bypass the pool can pass `CandleBackend`. Currently used only by
    /// the `pgmcp-testing` cross-crate tests.
    #[allow(dead_code)]
    pub fn backend(backend: Arc<dyn EmbeddingBackend>) -> Self {
        Self::Backend(backend)
    }

    /// Embed a single query string.
    pub async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        match self {
            Self::Pool(embedder) => embedder.embed_query(text.to_string()).await,
            Self::Lazy { cell, config } => {
                let model_arc = cell
                    .get_or_try_init(|| async {
                        let m = Embedder::new(config)?;
                        Ok::<_, PgmcpError>(Arc::new(parking_lot::Mutex::new(m)))
                    })
                    .await?;
                let guard = model_arc.lock();
                let mut vecs = guard.embed(&[text])?;
                vecs.pop()
                    .ok_or_else(|| PgmcpError::Embedding("No embedding returned".into()))
            }
            Self::Backend(b) => b.embed_one(text).await,
        }
    }

    /// ColBERT late-interaction token embeddings for a batch of texts (the query
    /// and its candidate documents share ONE forward pass). Each entry is
    /// `Some(token_matrix)` when the backbone carries a ColBERT head, else `None`
    /// (⇒ no rerank possible — a safe degradation, never an error). This is the
    /// same primitive the `/api/search` ColBERT rerank uses; exposing it here lets
    /// the MCP search tools late-interaction-rerank without a second model or any
    /// extra VRAM (it reuses the resident embedder).
    pub async fn embed_colbert_batch(
        &self,
        texts: Vec<String>,
    ) -> Result<Vec<Option<Vec<Vec<f32>>>>> {
        match self {
            Self::Pool(embedder) => embedder.embed_colbert_batch(texts).await,
            Self::Lazy { cell, config } => {
                let model_arc = cell
                    .get_or_try_init(|| async {
                        let m = Embedder::new(config)?;
                        Ok::<_, PgmcpError>(Arc::new(parking_lot::Mutex::new(m)))
                    })
                    .await?;
                let refs: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
                let guard = model_arc.lock();
                guard.embed_colbert(&refs)
            }
            // Test/deterministic backends have no ColBERT head.
            Self::Backend(_) => Ok(texts.iter().map(|_| None).collect()),
        }
    }

    /// Embed a query for hybrid retrieval: the dense vector plus, when the
    /// backbone ships a BGE-M3 learned-sparse head, the query's SPLADE sparse
    /// vector that feeds the sparse RRF leg. Returns `(dense, None)` when there
    /// is no sparse head (a safe degradation — the sparse leg simply contributes
    /// nothing, never an error). This is the SAME `embed_query_hybrid` primitive
    /// `/api/search` uses; exposing it here lets the MCP search tools run the
    /// sparse leg against the identical head that produced the indexed
    /// `sparse_v2` vectors — a hard fidelity requirement, since a query encoded
    /// by a different head would live in a different space than the documents.
    pub async fn embed_query_hybrid(
        &self,
        text: &str,
    ) -> Result<(Vec<f32>, Option<pgvector::SparseVector>)> {
        match self {
            Self::Pool(embedder) => {
                let r = embedder.embed_query_hybrid(text.to_string()).await?;
                Ok((r.dense, r.sparse))
            }
            Self::Lazy { cell, config } => {
                let model_arc = cell
                    .get_or_try_init(|| async {
                        let m = Embedder::new(config)?;
                        Ok::<_, PgmcpError>(Arc::new(parking_lot::Mutex::new(m)))
                    })
                    .await?;
                let guard = model_arc.lock();
                let mut dense = guard.embed(&[text])?;
                let dense = dense
                    .pop()
                    .ok_or_else(|| PgmcpError::Embedding("No embedding returned".into()))?;
                // `embed_sparse` yields one `Option<SparseVector>` per input
                // (None when the head is absent or the text has no salient
                // tokens). Flatten the single-element batch.
                let sparse = guard
                    .embed_sparse(&[text])
                    .ok()
                    .and_then(|mut v| v.pop())
                    .flatten();
                Ok((dense, sparse))
            }
            // Test/deterministic backends have no sparse head.
            Self::Backend(b) => Ok((b.embed_one(text).await?, None)),
        }
    }

    /// True when a query will be embedded promptly. The daemon `Pool` variant
    /// gates on worker readiness — so search surfaces can 503 / early-return
    /// during cold-start warmup instead of parking the request in the bounded
    /// query channel until a worker loads its model. The CLI `Lazy` and direct
    /// `Backend` variants embed inline and are always ready.
    pub fn is_ready(&self) -> bool {
        match self {
            Self::Pool(embedder) => embedder.is_ready(),
            Self::Lazy { .. } | Self::Backend(_) => true,
        }
    }
}

/// ColBERT late-interaction reordering of the top-`n` of `docs` by MaxSim against
/// `query`. Returns a new order over ALL `docs` indices: the first `n` reordered
/// by descending MaxSim (a *stable* sort, so the caller's prior order breaks
/// ties), then `n..` in their original order. Returns `None` on any failure —
/// `n <= 1`, no ColBERT head on the backbone, or an embed error — so the caller
/// keeps its original ordering; reranking must never hard-fail a search. Shared
/// by `/api/search` and the MCP search tools so the late-interaction stage has a
/// single implementation.
pub async fn colbert_rerank_order(
    embed: &EmbedSource,
    query: &str,
    docs: &[&str],
    n: usize,
) -> Option<Vec<usize>> {
    let n = n.min(docs.len());
    if n <= 1 {
        return None;
    }
    // [query, cand_0, .., cand_{n-1}] share one forward pass.
    let mut texts = Vec::with_capacity(n + 1);
    texts.push(query.to_string());
    texts.extend(docs[..n].iter().map(|s| s.to_string()));
    let mats = embed.embed_colbert_batch(texts).await.ok()?;
    let (query_tokens, cand_mats) = match mats.split_first() {
        Some((Some(q), rest)) => (q, rest),
        _ => return None, // backbone has no ColBERT head
    };
    let mut scored: Vec<(usize, f32)> = (0..n)
        .map(|i| {
            let score = cand_mats
                .get(i)
                .and_then(|m| m.as_ref())
                .map(|doc| crate::embed::model::colbert_maxsim(query_tokens, doc))
                .unwrap_or(f32::NEG_INFINITY);
            (i, score)
        })
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let mut order: Vec<usize> = scored.into_iter().map(|(i, _)| i).collect();
    order.extend(n..docs.len());
    Some(order)
}
