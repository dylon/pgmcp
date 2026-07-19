//! P6b — `EmbedSource::embed_query_hybrid` backend-arm contract.
//!
//! The sparse RRF leg of `hybrid_search` obtains the query's dense + sparse
//! vectors from ONE `embed_query_hybrid` call. A backbone (or, here, a test
//! backend) with no BGE-M3 learned-sparse head must return the dense vector and
//! `sparse = None` — never an error — so the sparse leg degrades to "skipped"
//! rather than failing the tool. This runs WITHOUT a database or a GPU (the
//! deterministic backend embeds inline), so it exercises the new method on every
//! host, not only where the real-DB suite is live.

use pgmcp::embed::{EmbedSource, EmbeddingBackend};
use pgmcp_testing::mocks::DeterministicEmbeddingBackend;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread")]
async fn embed_query_hybrid_backend_yields_dense_and_no_sparse() {
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    let embed = EmbedSource::backend(backend);

    let (dense, sparse) = embed
        .embed_query_hybrid("fn parse_config() -> Result<Config>")
        .await
        .expect("embed_query_hybrid must succeed on a headless backend");

    assert_eq!(
        dense.len(),
        1024,
        "dense vector must be the 1024-d BGE-M3 embedding"
    );
    assert!(
        sparse.is_none(),
        "a backend with no learned-sparse head must yield sparse=None (the sparse leg then \
         self-skips), not an error"
    );
}
