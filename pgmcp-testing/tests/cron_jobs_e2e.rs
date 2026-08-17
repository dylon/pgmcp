//! Cron job end-to-end tests.
//!
//! Each test seeds the minimum viable schema for one cron job, runs the
//! job against `TestDatabase`, and asserts the expected state mutations.

use std::sync::Arc;

use pgmcp::config::{CronConfig, VectorConfig};
use pgmcp::cron::call_graph::run_call_graph;
use pgmcp::cron::graph_analysis::run_graph_analysis;
use pgmcp::cron::similarity::run_similarity_scan;
use pgmcp::cron::topic_clustering::{run_global_topic_scan, topics_effective_signature};
use pgmcp::daemon_state::DaemonLifecycle;
use pgmcp::db::DbClient;
use pgmcp::db::queries;
use pgmcp::embed::EmbeddingBackend;
use pgmcp::stats::tracker::StatsTracker;
use pgmcp_testing::mocks::DeterministicEmbeddingBackend;
use pgmcp_testing::require_test_db;

/// Seed a project + file + N chunks with deterministic embeddings.
/// Returns (project_id, file_id).
async fn seed_chunks(
    pool: &sqlx::PgPool,
    project_name: &str,
    project_path: &str,
    file_rel_path: &str,
    contents: Vec<&str>,
    backend: &Arc<dyn EmbeddingBackend>,
) -> (i32, i64) {
    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3)
         ON CONFLICT (path) DO UPDATE SET workspace_path = $1 RETURNING id",
    )
    .bind("/ws")
    .bind(project_path)
    .bind(project_name)
    .fetch_one(pool)
    .await
    .expect("project");
    let full_path = format!("{}/{}", project_path, file_rel_path);
    let file_id: i64 = sqlx::query_scalar(
        "INSERT INTO indexed_files (project_id, path, relative_path, language, size_bytes, content, content_hash, line_count, modified_at) \
         VALUES ($1, $2, $3, 'rust', $4, $5, $6, $7, NOW()) \
         ON CONFLICT (path) DO UPDATE SET content = $5 RETURNING id"
    )
    .bind(project_id)
    .bind(&full_path)
    .bind(file_rel_path)
    .bind(contents.iter().map(|s| s.len()).sum::<usize>() as i64)
    .bind(contents.join("\n"))
    .bind(42_i64)
    .bind(contents.len() as i32)
    .fetch_one(pool)
    .await
    .expect("file");
    for (i, content) in contents.iter().enumerate() {
        let embedding = backend.embed_one(content).await.expect("embed");
        let v = pgvector::Vector::from(embedding);
        sqlx::query(
            "INSERT INTO file_chunks (file_id, chunk_index, content, start_line, end_line, embedding_v2, embedding_signature) \
             VALUES ($1, $2, $3, $4, $5, $6, 'bge-m3-v1')"
        )
        .bind(file_id)
        .bind(i as i32)
        .bind(*content)
        .bind((i as i32) + 1)
        .bind((i as i32) + 1)
        .bind(v)
        .execute(pool)
        .await
        .expect("chunk");
    }
    (project_id, file_id)
}

/// Insert one deterministic file-level import edge for a graph-topic fixture.
async fn seed_import_edge(pool: &sqlx::PgPool, project_id: i32, source: i64, target: i64) {
    sqlx::query(
        "INSERT INTO code_graph_edges
             (project_id, source_file_id, target_file_id, edge_type, weight)
         VALUES ($1, $2, $3, 'import', 1.0)",
    )
    .bind(project_id)
    .bind(source)
    .bind(target)
    .execute(pool)
    .await
    .expect("graph-topic import edge");
}

#[tokio::test(flavor = "multi_thread")]
async fn similarity_scan_populates_cross_project_similarities() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    // Seed two projects with identical content so the similarity scan
    // finds a cross-project pair.
    let shared = vec!["fn hello_world() { }", "fn process_request() { }"];
    seed_chunks(
        testdb.pool(),
        "alpha",
        "/ws/alpha",
        "src/shared.rs",
        shared.clone(),
        &backend,
    )
    .await;
    seed_chunks(
        testdb.pool(),
        "beta",
        "/ws/beta",
        "src/shared.rs",
        shared,
        &backend,
    )
    .await;

    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let cron_cfg = CronConfig {
        similarity_threshold: 0.5, // lax to ensure matches
        similarity_top_k: 5,
        ..Default::default()
    };
    let vector_cfg = VectorConfig::default();

    run_similarity_scan(
        db.as_ref(),
        &cron_cfg,
        vector_cfg.ef_search,
        &stats,
        &DaemonLifecycle::new(),
    )
    .await;

    let (pair_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM cross_project_similarities")
        .fetch_one(testdb.pool())
        .await
        .expect("count");
    assert!(
        pair_count >= 1,
        "similarity scan must find ≥ 1 pair, got {}",
        pair_count
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn topic_clustering_populates_code_topics() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    const PARSER_CHUNKS: [&str; 4] = [
        "parser lexer grammar syntax token",
        "parser lexer grammar syntax token",
        "parser lexer grammar syntax token",
        "parser lexer grammar syntax token",
    ];
    const STORAGE_CHUNKS: [&str; 4] = [
        "database transaction query index storage",
        "database transaction query index storage",
        "database transaction query index storage",
        "database transaction query index storage",
    ];

    // Two disconnected three-file cliques form a non-degenerate, balanced
    // planted partition. Each community owns 12 chunks, so both clear the
    // minimum-cluster-size gate and neither exceeds max_topic_share=0.60.
    let mut parser_files = Vec::new();
    let mut storage_files = Vec::new();
    let mut project_id = None;
    for i in 0..3 {
        let (pid, file_id) = seed_chunks(
            testdb.pool(),
            "gamma",
            "/ws/gamma",
            &format!("src/parser_{i}.rs"),
            PARSER_CHUNKS.to_vec(),
            &backend,
        )
        .await;
        project_id = Some(pid);
        parser_files.push(file_id);
    }
    for i in 0..3 {
        let (pid, file_id) = seed_chunks(
            testdb.pool(),
            "gamma",
            "/ws/gamma",
            &format!("src/storage_{i}.rs"),
            STORAGE_CHUNKS.to_vec(),
            &backend,
        )
        .await;
        project_id = Some(pid);
        storage_files.push(file_id);
    }
    let project_id = project_id.expect("the planted graph contains files");
    for files in [&parser_files, &storage_files] {
        for left in 0..files.len() {
            for right in (left + 1)..files.len() {
                seed_import_edge(testdb.pool(), project_id, files[left], files[right]).await;
            }
        }
    }

    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let cron_cfg = CronConfig {
        topic_clustering_method: "graph".to_string(),
        topic_min_cluster_size: 3,
        topic_llm_labels: false,
        ..Default::default()
    };

    run_global_topic_scan(db.as_ref(), &cron_cfg, &stats, &DaemonLifecycle::new()).await;

    let read_topics = || async {
        sqlx::query_as::<_, (String, i32, String, i32, i32, Vec<String>)>(
            "SELECT scope, cluster_index, label, chunk_count, file_count,
                    COALESCE(project_names, ARRAY[]::text[])
             FROM code_topics
             WHERE scope = 'project:gamma'
             ORDER BY scope, cluster_index",
        )
        .fetch_all(testdb.pool())
        .await
        .expect("materialized graph topics")
    };
    let read_assignments = || async {
        sqlx::query_as::<_, (String, i32, String, i32, f64)>(
            "SELECT f.relative_path, fc.chunk_index, ct.scope, ct.cluster_index,
                    cta.membership_score
             FROM chunk_topic_assignments cta
             JOIN code_topics ct ON ct.id = cta.topic_id
             JOIN file_chunks fc ON fc.id = cta.chunk_id
             JOIN indexed_files f ON f.id = fc.file_id
             WHERE ct.scope = 'project:gamma'
             ORDER BY f.relative_path, fc.chunk_index, ct.scope, ct.cluster_index",
        )
        .fetch_all(testdb.pool())
        .await
        .expect("materialized graph-topic assignments")
    };
    let first_topics = read_topics().await;
    let first_assignments = read_assignments().await;
    let (topic_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM code_topics WHERE scope = 'project:gamma'")
            .fetch_one(testdb.pool())
            .await
            .expect("count");
    assert_eq!(topic_count, 2, "the two planted cliques must materialize");
    assert_eq!(
        first_topics,
        vec![
            (
                "project:gamma".to_string(),
                0,
                "grammar / lexer / parser / syntax / token".to_string(),
                12,
                3,
                vec!["gamma".to_string()],
            ),
            (
                "project:gamma".to_string(),
                1,
                "database / query / storage / transaction".to_string(),
                12,
                3,
                vec!["gamma".to_string()],
            ),
        ],
        "persisted topics must match the canonical planted partition"
    );
    assert_eq!(first_assignments.len(), 24);
    for (path, chunk_index, scope, cluster, membership) in &first_assignments {
        assert_eq!(scope, "project:gamma");
        assert!((0..4).contains(chunk_index));
        assert_eq!(*membership, 1.0);
        let expected_cluster = if path.starts_with("src/parser_") {
            0
        } else if path.starts_with("src/storage_") {
            1
        } else {
            panic!("unexpected planted-partition path: {path}");
        };
        assert_eq!(
            *cluster, expected_cluster,
            "{path} must inherit its planted file community"
        );
    }

    run_global_topic_scan(db.as_ref(), &cron_cfg, &stats, &DaemonLifecycle::new()).await;
    assert_eq!(
        read_topics().await,
        first_topics,
        "graph-topic rows must be bit-deterministic across cron reruns"
    );
    assert_eq!(
        read_assignments().await,
        first_assignments,
        "chunk-to-community materialization must be bit-deterministic across cron reruns"
    );
}

/// D1 end-to-end: a global topic refresh must stamp the *effective* (engine-aware)
/// signature, and ONLY when a `global`-scope model was actually stored. The
/// invariant `(global stored) ⟺ (signature stamped to the effective value)` holds
/// regardless of whether the graph engine's roll-up succeeds on this small fixture,
/// so the test is robust. When stored, the consumer staleness check must clear and
/// an engine switch must invalidate (D3).
#[tokio::test(flavor = "multi_thread")]
async fn topic_scan_stamps_iff_global_stored() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    let chunk_strings: Vec<String> = (0..20)
        .map(|i| format!("chunk content number {} with unique tokens", i))
        .collect();
    let contents: Vec<&str> = chunk_strings.iter().map(|s| s.as_str()).collect();
    seed_chunks(
        testdb.pool(),
        "sigproj",
        "/ws/sigproj",
        "src/wide.rs",
        contents,
        &backend,
    )
    .await;

    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    // Pin the engine so the asserted suffix is stable (default is already "graph").
    let cron_cfg = CronConfig {
        topic_clustering_method: "graph".to_string(),
        topic_min_cluster_size: 3,
        topic_num_clusters: Some(3),
        topic_fcm_max_iters: 20,
        ..Default::default()
    };

    run_global_topic_scan(db.as_ref(), &cron_cfg, &stats, &DaemonLifecycle::new()).await;

    let effective = topics_effective_signature(&cron_cfg);
    assert_eq!(effective, "pgmcp-topics-v3+graph");

    let (global_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM code_topics WHERE scope = 'global'")
            .fetch_one(testdb.pool())
            .await
            .expect("count");
    let sig: Option<String> =
        sqlx::query_scalar("SELECT value FROM pgmcp_metadata WHERE key = 'topics_algo_signature'")
            .fetch_optional(testdb.pool())
            .await
            .expect("sig query");

    if global_count > 0 {
        assert_eq!(
            sig.as_deref(),
            Some(effective.as_str()),
            "global topics stored but signature not stamped to the effective value"
        );
        assert!(
            !queries::topics_global_stale(testdb.pool(), &effective).await,
            "a freshly-stamped global model must not read as stale"
        );
        let switched = topics_effective_signature(&CronConfig {
            topic_clustering_method: "embedding_hdbscan".to_string(),
            ..Default::default()
        });
        assert!(
            queries::topics_global_stale(testdb.pool(), &switched).await,
            "an engine switch must read as stale (D3)"
        );
    } else {
        assert_eq!(
            sig, None,
            "no global topics stored, so the signature must remain unstamped"
        );
    }
}

/// D3 + consumer mechanism, no clustering: the *effective* signature drives
/// `topics_global_stale`. Unstamped ⟹ stale; matching engine + fresh topics ⟹
/// not stale; a switched engine ⟹ stale.
#[tokio::test]
async fn effective_signature_staleness_contract() {
    let testdb = require_test_db!();
    let graph_sig = topics_effective_signature(&CronConfig {
        topic_clustering_method: "graph".to_string(),
        ..Default::default()
    });
    let hdbscan_sig = topics_effective_signature(&CronConfig {
        topic_clustering_method: "embedding_hdbscan".to_string(),
        ..Default::default()
    });

    // Fresh DB, never stamped ⟹ stale under any signature.
    assert!(
        queries::topics_global_stale(testdb.pool(), &graph_sig).await,
        "an unstamped model must read as stale"
    );

    // A fresh global topic row + a matching stamp ⟹ not stale (no indexed_files,
    // so the corpus-freshness leg cannot trip).
    sqlx::query(
        "INSERT INTO code_topics \
         (scope, cluster_index, label, chunk_count, file_count, project_count, project_names) \
         VALUES ('global', 0, 'demo', 1, 1, 1, ARRAY['p']::text[])",
    )
    .execute(testdb.pool())
    .await
    .expect("insert topic");
    queries::set_topics_algo_signature(testdb.pool(), &graph_sig)
        .await
        .expect("stamp");

    assert!(
        !queries::topics_global_stale(testdb.pool(), &graph_sig).await,
        "matching engine + fresh topics must not be stale"
    );
    assert!(
        queries::topics_global_stale(testdb.pool(), &hdbscan_sig).await,
        "a switched-engine signature must read as stale (D3)"
    );
}

/// D4 / refactor regression lock: `store_topics` is now a pure storage primitive.
/// Even a `global`-scope store must NOT stamp the algorithm signature (stamping
/// moved to the cron orchestration layer). The prior code stamped here.
#[tokio::test]
async fn store_topics_does_not_stamp_signature() {
    let testdb = require_test_db!();
    queries::store_topics(testdb.pool(), "global", &[])
        .await
        .expect("store_topics");
    let sig: Option<String> =
        sqlx::query_scalar("SELECT value FROM pgmcp_metadata WHERE key = 'topics_algo_signature'")
            .fetch_optional(testdb.pool())
            .await
            .expect("sig query");
    assert_eq!(
        sig, None,
        "store_topics must not stamp the algo signature anymore"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn graph_analysis_persists_exact_libcpg_file_centralities_deterministically() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));

    // Directed reference graph: A→B, A→C, B→C, C→A, D→C. Its PageRank
    // values are the analytic four-node oracle in `oracle_graph_algorithms`;
    // directed normalized Brandes scores are A=2/6 and C=3/6.
    let (project_id, _) = seed_chunks(
        testdb.pool(),
        "delta",
        "/ws/delta",
        "src/a.rs",
        vec!["use crate::b;\nuse crate::c;\npub fn a() {}"],
        &backend,
    )
    .await;
    seed_chunks(
        testdb.pool(),
        "delta",
        "/ws/delta",
        "src/b.rs",
        vec!["use crate::c;\npub fn b() {}"],
        &backend,
    )
    .await;
    seed_chunks(
        testdb.pool(),
        "delta",
        "/ws/delta",
        "src/c.rs",
        vec!["use crate::a;\npub fn c() {}"],
        &backend,
    )
    .await;
    seed_chunks(
        testdb.pool(),
        "delta",
        "/ws/delta",
        "src/d.rs",
        vec!["use crate::c;\npub fn d() {}"],
        &backend,
    )
    .await;

    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    run_graph_analysis(db.as_ref(), &stats, None).await;

    let read = || async {
        sqlx::query_as::<_, (String, f64, f64)>(
            "SELECT f.relative_path, fm.pagerank, fm.betweenness
             FROM file_metrics fm
             JOIN indexed_files f ON f.id = fm.file_id
             WHERE fm.project_id = $1
             ORDER BY f.relative_path",
        )
        .bind(project_id)
        .fetch_all(testdb.pool())
        .await
        .expect("persisted file centralities")
    };
    let first = read().await;
    assert_eq!(first.len(), 4);
    let expected = [
        ("src/a.rs", 0.372_526_851_328_434_16, 1.0 / 3.0),
        ("src/b.rs", 0.195_823_911_814_584_5, 0.0),
        ("src/c.rs", 0.394_149_236_856_981_33, 0.5),
        ("src/d.rs", 0.037_5, 0.0),
    ];
    for ((path, pagerank, betweenness), (expected_path, expected_pr, expected_bt)) in
        first.iter().zip(expected)
    {
        assert_eq!(path, expected_path);
        assert!((pagerank - expected_pr).abs() <= 1.0e-6);
        assert!((betweenness - expected_bt).abs() <= 1.0e-12);
    }

    run_graph_analysis(db.as_ref(), &stats, None).await;
    assert_eq!(read().await, first, "cron rerun must be bit-deterministic");

    let runs = stats
        .graph_build_runs
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(runs, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn call_graph_cron_persists_exact_libcpg_function_centralities_deterministically() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    let mut project_id = 0;
    let mut functions = std::collections::BTreeMap::<&str, (i64, i64)>::new();

    for name in ["a", "b", "c", "d"] {
        let relative_path = format!("src/{name}.rs");
        let content = format!("pub fn {name}() {{}}");
        let (seeded_project_id, file_id) = seed_chunks(
            testdb.pool(),
            "call-delta",
            "/ws/call-delta",
            &relative_path,
            vec![&content],
            &backend,
        )
        .await;
        project_id = seeded_project_id;
        let symbol_id: i64 = sqlx::query_scalar(
            "INSERT INTO file_symbols (file_id, name, kind, start_line, end_line)
             VALUES ($1, $2, 'function', 1, 1)
             RETURNING id",
        )
        .bind(file_id)
        .bind(name)
        .fetch_one(testdb.pool())
        .await
        .expect("function symbol");
        sqlx::query(
            "INSERT INTO function_metrics (function_id, file_id, project_id)
             VALUES ($1, $2, $3)",
        )
        .bind(symbol_id)
        .bind(file_id)
        .bind(project_id)
        .execute(testdb.pool())
        .await
        .expect("function metrics seed");
        functions.insert(name, (file_id, symbol_id));
    }

    for (source, target, source_line) in [
        ("a", "b", 1),
        ("a", "c", 2),
        ("b", "c", 1),
        ("c", "a", 1),
        ("d", "c", 1),
    ] {
        let (source_file, source_symbol) = functions[source];
        let (target_file, target_symbol) = functions[target];
        sqlx::query(
            "INSERT INTO symbol_references
                (source_file_id, source_symbol_id, target_file_id, target_symbol_id,
                 target_raw, ref_kind, source_line, resolution_confidence)
             VALUES ($1, $2, $3, $4, $5, 'call', $6, 1.0)",
        )
        .bind(source_file)
        .bind(source_symbol)
        .bind(target_file)
        .bind(target_symbol)
        .bind(target)
        .bind(source_line)
        .execute(testdb.pool())
        .await
        .expect("resolved call reference");
    }

    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let read = || async {
        sqlx::query_as::<_, (String, f64, f64, i32)>(
            "SELECT fs.name, fm.pagerank, fm.betweenness, fm.community_id
             FROM function_metrics fm
             JOIN file_symbols fs ON fs.id = fm.function_id
             WHERE fm.project_id = $1
             ORDER BY fs.name",
        )
        .bind(project_id)
        .fetch_all(testdb.pool())
        .await
        .expect("persisted function centralities")
    };

    run_call_graph(db.as_ref(), &stats, None).await;
    let first = read().await;
    let expected = [
        ("a", 0.372_526_851_328_434_16, 1.0 / 3.0, 0),
        ("b", 0.195_823_911_814_584_5, 0.0, 0),
        ("c", 0.394_149_236_856_981_33, 0.5, 0),
        ("d", 0.037_5, 0.0, 0),
    ];
    assert_eq!(first.len(), expected.len());
    for (
        (name, pagerank, betweenness, community_id),
        (expected_name, expected_pr, expected_bt, expected_community),
    ) in first.iter().zip(expected)
    {
        assert_eq!(name, expected_name);
        assert!((pagerank - expected_pr).abs() <= 1.0e-6);
        assert!((betweenness - expected_bt).abs() <= 1.0e-12);
        assert_eq!(*community_id, expected_community);
    }

    run_call_graph(db.as_ref(), &stats, None).await;
    assert_eq!(read().await, first, "cron rerun must be bit-deterministic");
    assert_eq!(
        stats
            .call_graph_runs
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );

    let (_, a_symbol) = functions["a"];
    let before: (f64, f64) =
        sqlx::query_as("SELECT betweenness, harmonic FROM function_metrics WHERE function_id = $1")
            .bind(a_symbol)
            .fetch_one(testdb.pool())
            .await
            .expect("bounded metrics before partial update");
    queries::update_function_centralities(
        testdb.pool(),
        &[queries::FunctionCentralityUpdate {
            function_id: a_symbol,
            pagerank: 0.25,
            betweenness: None,
            community_id: 7,
            coreness: 8,
            harmonic: None,
        }],
    )
    .await
    .expect("partial bounded-centrality update");
    let after: (f64, f64, i32, i32, f64) = sqlx::query_as(
        "SELECT pagerank, betweenness, community_id, coreness, harmonic
         FROM function_metrics WHERE function_id = $1",
    )
    .bind(a_symbol)
    .fetch_one(testdb.pool())
    .await
    .expect("bounded metrics after partial update");
    assert_eq!(after, (0.25, before.0, 7, 8, before.1));
}

#[tokio::test(flavor = "multi_thread")]
async fn similarity_scan_below_threshold_emits_nothing() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    // Two projects with *different* content so similarity is low.
    seed_chunks(
        testdb.pool(),
        "zeta",
        "/ws/zeta",
        "src/a.rs",
        vec!["fn zeta_a() {}"],
        &backend,
    )
    .await;
    seed_chunks(
        testdb.pool(),
        "eta",
        "/ws/eta",
        "src/x.rs",
        vec!["some totally different content string"],
        &backend,
    )
    .await;
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let cron_cfg = CronConfig {
        similarity_threshold: 0.99, // unreachable for distinct content
        similarity_top_k: 5,
        ..Default::default()
    };
    let vector_cfg = VectorConfig::default();
    run_similarity_scan(
        db.as_ref(),
        &cron_cfg,
        vector_cfg.ef_search,
        &stats,
        &DaemonLifecycle::new(),
    )
    .await;
    let (count,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM cross_project_similarities \
         WHERE project_name_a IN ('zeta', 'eta') OR project_name_b IN ('zeta', 'eta')",
    )
    .fetch_one(testdb.pool())
    .await
    .expect("count");
    assert_eq!(
        count, 0,
        "threshold 0.99 should reject all cross-project distinct content"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn topic_clustering_assigns_chunks_above_threshold() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    let chunk_strings: Vec<String> = (0..20)
        .map(|i| format!("chunk content number {} with unique tokens", i))
        .collect();
    let contents: Vec<&str> = chunk_strings.iter().map(|s| s.as_str()).collect();
    seed_chunks(
        testdb.pool(),
        "iota",
        "/ws/iota",
        "src/wide.rs",
        contents,
        &backend,
    )
    .await;
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let cron_cfg = CronConfig {
        topic_min_cluster_size: 3,
        topic_num_clusters: Some(3),
        topic_fcm_max_iters: 20,
        topic_membership_threshold: 0.1,
        ..Default::default()
    };
    run_global_topic_scan(db.as_ref(), &cron_cfg, &stats, &DaemonLifecycle::new()).await;
    let (assignment_count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM chunk_topic_assignments")
            .fetch_one(testdb.pool())
            .await
            .expect("count");
    assert!(
        assignment_count >= 1,
        "clustering must produce at least one membership assignment"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn graph_analysis_increments_counter_per_run() {
    let testdb = require_test_db!();
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    run_graph_analysis(db.as_ref(), &stats, None).await;
    let first = stats
        .graph_build_runs
        .load(std::sync::atomic::Ordering::Relaxed);
    run_graph_analysis(db.as_ref(), &stats, None).await;
    let second = stats
        .graph_build_runs
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        second > first,
        "graph_build_runs must increment on each invocation: {} → {}",
        first,
        second
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn graph_analysis_with_work_pool_runs_without_hanging() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    seed_chunks(
        testdb.pool(),
        "wp",
        "/ws/wp",
        "src/main.rs",
        vec!["use crate::util;\nfn main() {}"],
        &backend,
    )
    .await;
    seed_chunks(
        testdb.pool(),
        "wp",
        "/ws/wp",
        "src/util.rs",
        vec!["pub fn util() {}"],
        &backend,
    )
    .await;
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pool = Arc::new(pgmcp::work_pool::pool::WorkPool::new(
        2,
        4,
        4,
        Arc::clone(&shutdown),
    ));
    let start = std::time::Instant::now();
    run_graph_analysis(db.as_ref(), &stats, Some(pool)).await;
    shutdown.store(true, std::sync::atomic::Ordering::Release);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(30),
        "graph analysis with work pool took >30s — likely hanging"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn similarity_scan_is_idempotent_across_runs() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    let shared = vec!["fn common() {}"];
    seed_chunks(
        testdb.pool(),
        "ida",
        "/ws/ida",
        "a.rs",
        shared.clone(),
        &backend,
    )
    .await;
    seed_chunks(testdb.pool(), "idb", "/ws/idb", "a.rs", shared, &backend).await;
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let cron_cfg = CronConfig {
        similarity_threshold: 0.5,
        similarity_top_k: 5,
        ..Default::default()
    };
    let vector_cfg = VectorConfig::default();
    run_similarity_scan(
        db.as_ref(),
        &cron_cfg,
        vector_cfg.ef_search,
        &stats,
        &DaemonLifecycle::new(),
    )
    .await;
    let (count_after_first,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM cross_project_similarities \
         WHERE project_name_a IN ('ida', 'idb') OR project_name_b IN ('ida', 'idb')",
    )
    .fetch_one(testdb.pool())
    .await
    .expect("count1");
    run_similarity_scan(
        db.as_ref(),
        &cron_cfg,
        vector_cfg.ef_search,
        &stats,
        &DaemonLifecycle::new(),
    )
    .await;
    let (count_after_second,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM cross_project_similarities \
         WHERE project_name_a IN ('ida', 'idb') OR project_name_b IN ('ida', 'idb')",
    )
    .fetch_one(testdb.pool())
    .await
    .expect("count2");
    assert_eq!(
        count_after_first, count_after_second,
        "back-to-back similarity scans must not double-insert pairs"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn topic_clustering_with_insufficient_chunks_handles_gracefully() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    // Only 2 chunks — below min_cluster_size default (5).
    seed_chunks(
        testdb.pool(),
        "tiny",
        "/ws/tiny",
        "src/tiny.rs",
        vec!["one", "two"],
        &backend,
    )
    .await;
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let cron_cfg = CronConfig::default();
    // Must not panic, even with insufficient data.
    run_global_topic_scan(db.as_ref(), &cron_cfg, &stats, &DaemonLifecycle::new()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn graph_analysis_on_empty_db_does_not_panic() {
    let testdb = require_test_db!();
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    run_graph_analysis(db.as_ref(), &stats, None).await;
    // Primary assertion: no panic. Counter still increments.
    let runs = stats
        .graph_build_runs
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(runs >= 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn git_history_cron_indexes_real_repo() {
    use std::process::Command;
    let testdb = require_test_db!();
    // Create a temp git repo with one commit.
    let workdir = tempfile::TempDir::new().expect("tempdir");
    let repo = workdir.path();
    Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(repo)
        .status()
        .expect("init");
    Command::new("git")
        .args(["config", "user.email", "t@t"])
        .current_dir(repo)
        .status()
        .expect("cfg");
    Command::new("git")
        .args(["config", "user.name", "t"])
        .current_dir(repo)
        .status()
        .expect("cfg");
    std::fs::write(repo.join("x.rs"), "fn x() {}").expect("write");
    Command::new("git")
        .args(["add", "."])
        .current_dir(repo)
        .status()
        .expect("add");
    Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(repo)
        .status()
        .expect("commit");

    let project_id: i32 = sqlx::query_scalar(
        "INSERT INTO projects (workspace_path, path, name) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(repo.to_str().unwrap())
    .bind(repo.to_str().unwrap())
    .bind("git-cron-test")
    .fetch_one(testdb.pool())
    .await
    .expect("seed");

    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let (commit_tx, _commit_rx): (
        crossbeam_channel::Sender<pgmcp::embed::pool::EmbedCommitRequest>,
        _,
    ) = crossbeam_channel::unbounded();
    let stats = pgmcp::stats::tracker::StatsTracker::new();

    // The cron runs index_git_history for every project with
    // `[git] index_history = true` in its `.pgmcp.toml`. Here we call the
    // indexer directly — equivalent to one cron tick after per-project
    // filtering.
    pgmcp::indexer::git_indexer::index_git_history(repo, project_id, &db, &commit_tx, &stats)
        .await
        .expect("git history");
    let (commits,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM git_commits WHERE project_id = $1")
            .bind(project_id)
            .fetch_one(testdb.pool())
            .await
            .expect("count");
    assert!(
        commits >= 1,
        "git history cron should have indexed ≥ 1 commit"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn topic_clustering_num_clusters_override_is_honored() {
    let testdb = require_test_db!();
    let backend: Arc<dyn EmbeddingBackend> = Arc::new(DeterministicEmbeddingBackend::new(1024));
    let strings: Vec<String> = (0..15).map(|i| format!("item number {} text", i)).collect();
    let contents: Vec<&str> = strings.iter().map(|s| s.as_str()).collect();
    seed_chunks(
        testdb.pool(),
        "ncover",
        "/ws/ncover",
        "f.rs",
        contents,
        &backend,
    )
    .await;
    let db: Arc<dyn DbClient> = Arc::new(testdb.pool().clone());
    let stats = Arc::new(StatsTracker::new());
    let cron_cfg = CronConfig {
        topic_min_cluster_size: 2,
        topic_num_clusters: Some(2),
        topic_fcm_max_iters: 20,
        ..Default::default()
    };
    run_global_topic_scan(db.as_ref(), &cron_cfg, &stats, &DaemonLifecycle::new()).await;
    let (topic_count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM code_topics")
        .fetch_one(testdb.pool())
        .await
        .expect("count");
    assert!(
        topic_count <= 4,
        "topic count should be ≲ num_clusters, got {}",
        topic_count
    );
}
