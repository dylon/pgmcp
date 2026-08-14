//! Deterministic adapters from pgmcp's petgraph graphs to libcpg projections.
//!
//! The adapter is deliberately one-way: pgmcp retains its node and edge
//! payloads while libcpg receives a compact, read-only compressed-sparse-row
//! (CSR) graph kernel. The returned back-map translates every dense projection
//! identifier to the corresponding petgraph [`NodeIndex`].

use std::collections::BTreeMap;

use libcpg::{
    NodeId,
    analysis::{GraphProjection, ProjectionKind},
};
use petgraph::{
    graph::{DiGraph, NodeIndex},
    visit::EdgeRef,
};

/// Projects a petgraph directed graph into libcpg's deterministic CSR kernel.
///
/// Nodes are enumerated in [`petgraph::graph::Graph::node_indices`] order and
/// assigned the dense identifiers `0..node_count`. Position `d` in the returned
/// vector is therefore the original petgraph node for dense identifier `d`.
/// Edges are translated through that map, and `weight` supplies the numeric
/// weight stored in the projection. Parallel edges are combined according to
/// [`GraphProjection::from_edges`].
///
/// The conversion does not mutate `graph` or retain references to it.
/// Repeating it with the same graph and weight function returns equal values.
///
/// # Panics
///
/// Panics only when the node count exceeds libcpg's documented `u32` dense-ID
/// domain.
pub fn to_projection<N, E>(
    graph: &DiGraph<N, E>,
    weight: impl Fn(&E) -> f64,
) -> (GraphProjection, Vec<NodeIndex>) {
    let back_map: Vec<_> = graph.node_indices().collect();
    let dense_by_node: BTreeMap<_, _> = back_map
        .iter()
        .copied()
        .enumerate()
        .map(|(dense, node)| {
            let dense = u32::try_from(dense)
                .expect("petgraph node count exceeds libcpg's u32 dense-ID domain");
            (node, NodeId::new(dense))
        })
        .collect();
    let nodes = (0..back_map.len()).map(|dense| {
        NodeId::new(
            u32::try_from(dense).expect("petgraph node count exceeds libcpg's u32 dense-ID domain"),
        )
    });
    let edges = graph.edge_references().map(|edge| {
        let source = dense_by_node
            .get(&edge.source())
            .copied()
            .expect("every petgraph edge source belongs to the graph");
        let target = dense_by_node
            .get(&edge.target())
            .copied()
            .expect("every petgraph edge target belongs to the graph");
        (source, target, weight(edge.weight()))
    });

    (
        GraphProjection::from_edges(ProjectionKind::External, nodes, edges),
        back_map,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::{collection::vec, prelude::*};

    use super::*;

    fn projection_edges(projection: &GraphProjection) -> Vec<(u32, u32, f64)> {
        projection.edges().collect()
    }

    #[test]
    fn adapter_round_trips_nodes_edges_and_weights() {
        let mut graph = DiGraph::<&str, f64>::new();
        let parse = graph.add_node("parse");
        let analyze = graph.add_node("analyze");
        let report = graph.add_node("report");
        graph.add_edge(parse, analyze, 2.5);
        graph.add_edge(analyze, report, 4.0);
        graph.add_edge(parse, report, 1.0);

        let (projection, back_map) = to_projection(&graph, |edge| *edge);

        assert_eq!(back_map, vec![parse, analyze, report]);
        assert_eq!(projection.kind, ProjectionKind::External);
        assert_eq!(
            projection.nodes,
            vec![NodeId::new(0), NodeId::new(1), NodeId::new(2)]
        );
        assert_eq!(
            projection_edges(&projection),
            vec![(0, 1, 2.5), (0, 2, 1.0), (1, 2, 4.0)]
        );
        assert!(projection.is_well_formed());
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

        #[test]
        fn adapter_is_deterministic_and_preserves_generated_graphs(
            node_count in 0usize..32,
            edge_specs in vec((0usize..32, 0usize..32, -1_000i16..=1_000), 0..128),
        ) {
            let mut canonical = BTreeMap::new();
            if node_count > 0 {
                for (source, target, weight) in edge_specs {
                    canonical.insert((source % node_count, target % node_count), weight);
                }
            }

            let mut forward = DiGraph::<usize, i16>::new();
            let forward_nodes: Vec<_> =
                (0..node_count).map(|node| forward.add_node(node)).collect();
            for (&(source, target), &weight) in &canonical {
                forward.add_edge(forward_nodes[source], forward_nodes[target], weight);
            }

            let mut reversed = DiGraph::<usize, i16>::new();
            let reversed_nodes: Vec<_> =
                (0..node_count).map(|node| reversed.add_node(node)).collect();
            for (&(source, target), &weight) in canonical.iter().rev() {
                reversed.add_edge(reversed_nodes[source], reversed_nodes[target], weight);
            }

            let (first, first_back_map) = to_projection(&forward, |edge| f64::from(*edge));
            let (repeated, repeated_back_map) =
                to_projection(&forward, |edge| f64::from(*edge));
            let (permuted, permuted_back_map) =
                to_projection(&reversed, |edge| f64::from(*edge));
            let expected_edges: Vec<_> = canonical
                .iter()
                .map(|(&(source, target), &weight)| {
                    (
                        u32::try_from(source).expect("generated source fits u32"),
                        u32::try_from(target).expect("generated target fits u32"),
                        f64::from(weight),
                    )
                })
                .collect();

            prop_assert_eq!(first_back_map.as_slice(), forward.node_indices().collect::<Vec<_>>());
            prop_assert_eq!(repeated_back_map, first_back_map);
            prop_assert_eq!(permuted_back_map.as_slice(), reversed.node_indices().collect::<Vec<_>>());
            prop_assert_eq!(&first, &repeated);
            prop_assert_eq!(&first, &permuted);
            prop_assert_eq!(projection_edges(&first), expected_edges);
            prop_assert!(first.is_well_formed());
        }
    }
}
