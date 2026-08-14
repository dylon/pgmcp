//! Public-surface integration coverage for pgmcp's libcpg projection seam.

use petgraph::graph::DiGraph;
use pgmcp::graph::libcpg_adapter::to_projection;

#[test]
fn public_adapter_preserves_pgmcp_graph_connectivity_and_parallel_weight() {
    let mut graph = DiGraph::<&str, f64>::new();
    let source = graph.add_node("source");
    let middle = graph.add_node("middle");
    let sink = graph.add_node("sink");
    graph.add_edge(source, middle, 1.25);
    graph.add_edge(source, middle, 2.75);
    graph.add_edge(middle, sink, 3.0);

    let (projection, back_map) = to_projection(&graph, |edge| *edge);

    assert_eq!(back_map, vec![source, middle, sink]);
    assert_eq!(
        projection.edges().collect::<Vec<_>>(),
        vec![(0, 1, 4.0), (1, 2, 3.0)]
    );
    assert!(projection.is_well_formed());
}
