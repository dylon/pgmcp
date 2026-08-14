//! Public-surface integration coverage for the versioned CPG cache envelope.

use pgmcp::cpg::{
    build::build_rust,
    cache::{deserialize_cpg, serialize_cpg},
};

#[test]
fn a_real_libcpg_build_crosses_the_public_cache_boundary_canonically() {
    let source = r#"
        fn identity(value: i64) -> i64 { value }
        fn caller() -> i64 {
            let answer = identity(42);
            answer
        }
    "#;
    let original = build_rust(source).expect("real libcpg build");

    let blob = serialize_cpg(&original).expect("public cache encode");
    let restored = deserialize_cpg(&blob).expect("public cache decode");

    assert_eq!(restored.language(), original.language());
    assert_eq!(restored.root(), original.root());
    assert_eq!(restored.node_count(), original.node_count());
    assert_eq!(restored.edge_count(), original.edge_count());
    assert_eq!(restored.cfg_entries(), original.cfg_entries());
    assert_eq!(restored.cfg_exits(), original.cfg_exits());
    assert_eq!(restored.functions().count(), original.functions().count());
    assert_eq!(
        serialize_cpg(&restored).expect("canonical public re-encode"),
        blob
    );
}
