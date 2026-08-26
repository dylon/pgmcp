//! Public-surface integration coverage for the versioned CPG cache envelope.

use libcpg::{PropertyKey, PropertyValue, PropertyValueKind};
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

#[test]
fn a_depth_100k_property_crosses_the_public_cache_boundary_on_a_small_stack() {
    const DEPTH: usize = 100_000;

    let mut original = build_rust("fn property_owner() {}").expect("real libcpg build");
    let root = original.root().expect("built graph root");
    let handle = std::thread::Builder::new()
        .name("public-cpg-cache-property-small-stack".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut property = PropertyValue::Null;
            for _ in 0..DEPTH {
                property = PropertyValue::List(vec![property]);
            }
            original
                .node_mut(root)
                .expect("root node")
                .properties
                .get_or_insert_with(Box::default)
                .insert(PropertyKey::Custom("deep".into()), property);

            let blob = serialize_cpg(&original).expect("public cache encode");
            let restored = deserialize_cpg(&blob).expect("public cache decode");
            let value = restored
                .node(root)
                .and_then(|node| node.properties.as_deref())
                .and_then(|properties| properties.get(&PropertyKey::Custom("deep".into())))
                .expect("restored deep property");

            let mut cursor = value.as_ref();
            let mut depth = 0usize;
            loop {
                match cursor.kind() {
                    PropertyValueKind::List(children) => {
                        assert_eq!(children.len(), 1);
                        cursor = children.get(0).expect("unary child");
                        depth += 1;
                    }
                    PropertyValueKind::Null => break,
                    _ => panic!("deep public-cache fixture changed shape"),
                }
            }
            assert_eq!(depth, DEPTH);
        })
        .expect("spawn public cache small-stack test");

    handle
        .join()
        .expect("public cache remains stack-safe at depth 100k");
}
