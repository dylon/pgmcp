//! Public integration coverage for graph analyses delegated to libcpg.

use libcpg::CentralityBudget;
use petgraph::graph::{DiGraph, NodeIndex};
use pgmcp::graph::libcpg_adapter::{
    ProjectedCommunityAssignment, attack_simulation, burt_constraint, global_min_cut,
    hierarchy_metrics, infer_layering, martin_metrics, refine_communities_connected,
};
use proptest::prelude::*;

fn graph(node_count: usize, edges: &[(usize, usize)]) -> DiGraph<(), ()> {
    let mut graph = DiGraph::new();
    let nodes = (0..node_count)
        .map(|_| graph.add_node(()))
        .collect::<Vec<_>>();
    for &(source, target) in edges {
        graph.add_edge(nodes[source], nodes[target], ());
    }
    graph
}

#[test]
fn checked_public_adapters_cover_cohesion_attack_and_refinement() {
    let graph = graph(6, &[(0, 1), (1, 2), (3, 4), (4, 5)]);
    let nodes = graph.node_indices().collect::<Vec<_>>();

    let cut = global_min_cut(&graph, |_| 1.0)
        .expect("finite unit weights")
        .expect("nontrivial graph");
    assert_eq!(cut.weight, 0.0, "the two components are already separated");

    let attack = attack_simulation(&graph, &nodes, 2).expect("bounded unique order");
    assert_eq!(attack.trace.len(), 2);
    assert!(attack.truncated);

    let assignment = ProjectedCommunityAssignment {
        communities: nodes.iter().copied().map(|node| (node, 0)).collect(),
        num_communities: 1,
        modularity: 0.0,
    };
    let refined = refine_communities_connected(&graph, &assignment, 1.0)
        .expect("complete canonical input assignment");
    assert_eq!(refined.num_communities, 2);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, ..ProptestConfig::default() })]

    #[test]
    fn delegated_results_are_invariant_under_edge_insertion_order(
        node_count in 2usize..18,
        raw_edges in prop::collection::vec((0usize..36, 0usize..36), 0..100),
    ) {
        let edges = raw_edges
            .into_iter()
            .map(|(source, target)| (source % node_count, target % node_count))
            .collect::<Vec<_>>();
        let mut reversed = edges.clone();
        reversed.reverse();
        let forward = graph(node_count, &edges);
        let backward = graph(node_count, &reversed);

        let first_cut = global_min_cut(&forward, |_| 1.0).expect("finite weights");
        let second_cut = global_min_cut(&backward, |_| 1.0).expect("finite weights");
        prop_assert_eq!(first_cut, second_cut);

        let first_burt = burt_constraint(&forward, |_| 1.0, CentralityBudget::default())
            .expect("small generated graph fits the default budget");
        let second_burt = burt_constraint(&backward, |_| 1.0, CentralityBudget::default())
            .expect("small generated graph fits the default budget");
        prop_assert_eq!(first_burt, second_burt);

        let order = (0..node_count).map(NodeIndex::new).collect::<Vec<_>>();
        let first_attack = attack_simulation(&forward, &order, node_count)
            .expect("canonical full order");
        let second_attack = attack_simulation(&backward, &order, node_count)
            .expect("canonical full order");
        prop_assert_eq!(first_attack, second_attack);

        let module = |node: NodeIndex, _: &()| format!("module_{}", node.index() % 3);
        let first_martin = martin_metrics(&forward, module).expect("canonical module assignment");
        let second_martin = martin_metrics(&backward, module).expect("canonical module assignment");
        prop_assert_eq!(first_martin, second_martin);

        let first_layers = infer_layering(&forward).expect("complete generated condensation");
        let second_layers = infer_layering(&backward).expect("complete generated condensation");
        prop_assert_eq!(first_layers, second_layers);
    }

    #[test]
    fn external_hierarchy_identity_and_relation_order_are_inert(
        node_count in 1i64..50,
        raw_relations in prop::collection::vec((0i64..100, 0i64..100), 0..160),
    ) {
        let nodes = (0..node_count).map(|node| node * 17 - 300).collect::<Vec<_>>();
        let relations = raw_relations
            .into_iter()
            .map(|(child, parent)| {
                (nodes[(child % node_count) as usize], nodes[(parent % node_count) as usize])
            })
            .collect::<Vec<_>>();
        let mut reversed = relations.clone();
        reversed.reverse();
        reversed.extend(relations.iter().copied());
        let mut reversed_nodes = nodes.clone();
        reversed_nodes.reverse();

        let first = hierarchy_metrics(&nodes, &relations).expect("aligned hierarchy");
        let second = hierarchy_metrics(&reversed_nodes, &reversed).expect("aligned hierarchy");
        prop_assert_eq!(first, second);
    }
}
