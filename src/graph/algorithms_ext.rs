//! Extended graph algorithms from the state-of-the-art (SOTA) roadmap.
//!
//! These complement the existing PageRank / Brandes / Louvain / Tarjan SCC in
//! `algorithms.rs`. K-core, distance centrality, and dominator trees have moved
//! to libcpg, as have k-truss decomposition and Brandes edge betweenness. The
//! remaining local kernels are
//! [eigenvector centrality](https://doi.org/10.1086/228631);
//! [Katz centrality](https://doi.org/10.1007/BF02289026); Burt's
//! structural-holes constraint; and
//! [modularity-based attack vulnerability](https://doi.org/10.1103/PhysRevE.65.056109).

#![allow(dead_code)] // Consumers (cron + MCP tools) wire up incrementally.

use std::collections::{HashMap, HashSet, VecDeque};

use petgraph::Direction;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;

use super::types::EdgeCost;

/// Compatibility name for the checked libcpg-backed k-truss result.
pub type KTrussResult = crate::graph::libcpg_adapter::ProjectedKTrussDecomposition;

/// Delegates deterministic bounded k-truss decomposition to libcpg.
pub fn k_truss_decomposition<N, E>(
    graph: &DiGraph<N, E>,
) -> Result<KTrussResult, crate::graph::libcpg_adapter::KTrussDecompositionError> {
    crate::graph::libcpg_adapter::k_truss_decomposition(graph)
}

// ============================================================================
// 2.5 Eigenvector centrality (Bonacich 1987 — power iteration on adjacency)
// ============================================================================

pub fn eigenvector_centrality<N, E: EdgeCost>(
    graph: &DiGraph<N, E>,
    max_iter: usize,
    tolerance: f64,
) -> HashMap<NodeIndex, f64> {
    let n = graph.node_count();
    if n == 0 {
        return HashMap::new();
    }
    let nodes: Vec<NodeIndex> = graph.node_indices().collect();
    let init = 1.0 / (n as f64).sqrt();
    let mut x: HashMap<NodeIndex, f64> = nodes.iter().map(|&v| (v, init)).collect();

    // Symmetric undirected adjacency with weights.
    let mut adj: HashMap<NodeIndex, Vec<(NodeIndex, f64)>> = HashMap::with_capacity(n);
    for ni in &nodes {
        adj.entry(*ni).or_default();
    }
    for e in graph.edge_references() {
        let w = e.weight().cost().max(0.0);
        adj.entry(e.source()).or_default().push((e.target(), w));
        adj.entry(e.target()).or_default().push((e.source(), w));
    }

    for _ in 0..max_iter {
        let mut nx: HashMap<NodeIndex, f64> = HashMap::with_capacity(n);
        for &v in &nodes {
            let mut s = 0.0;
            for &(u, w) in adj.get(&v).map(|x| x.as_slice()).unwrap_or(&[]) {
                s += w * x[&u];
            }
            nx.insert(v, s);
        }
        // L2-normalize
        let norm = nx.values().map(|v| v * v).sum::<f64>().sqrt();
        if norm > 0.0 {
            for v in nx.values_mut() {
                *v /= norm;
            }
        }
        let diff = nodes
            .iter()
            .map(|v| (nx[v] - x[v]).abs())
            .fold(0.0_f64, f64::max);
        x = nx;
        if diff < tolerance {
            break;
        }
    }
    x
}

// ============================================================================
// 2.6 Katz centrality (Katz 1953)
// ============================================================================

pub fn katz_centrality<N, E: EdgeCost>(
    graph: &DiGraph<N, E>,
    alpha: f64,
    beta: f64,
    max_iter: usize,
    tolerance: f64,
) -> HashMap<NodeIndex, f64> {
    let n = graph.node_count();
    if n == 0 {
        return HashMap::new();
    }
    let nodes: Vec<NodeIndex> = graph.node_indices().collect();
    let mut x: HashMap<NodeIndex, f64> = nodes.iter().map(|&v| (v, 0.0)).collect();

    // Use the undirected adjacency for Katz (typical convention).
    let mut adj: HashMap<NodeIndex, Vec<(NodeIndex, f64)>> = HashMap::with_capacity(n);
    for ni in &nodes {
        adj.entry(*ni).or_default();
    }
    for e in graph.edge_references() {
        let w = e.weight().cost().max(0.0);
        adj.entry(e.source()).or_default().push((e.target(), w));
        adj.entry(e.target()).or_default().push((e.source(), w));
    }

    for _ in 0..max_iter {
        let mut nx: HashMap<NodeIndex, f64> = HashMap::with_capacity(n);
        for &v in &nodes {
            let mut s = 0.0;
            for &(u, w) in adj.get(&v).map(|x| x.as_slice()).unwrap_or(&[]) {
                s += w * x[&u];
            }
            nx.insert(v, alpha * s + beta);
        }
        let diff = nodes
            .iter()
            .map(|v| (nx[v] - x[v]).abs())
            .fold(0.0_f64, f64::max);
        x = nx;
        if diff < tolerance {
            break;
        }
    }

    // L2-normalize for comparability with eigenvector.
    let norm = x.values().map(|v| v * v).sum::<f64>().sqrt();
    if norm > 0.0 {
        for v in x.values_mut() {
            *v /= norm;
        }
    }
    x
}

// ============================================================================
// 2.7c Reverse PageRank / SinkRank (Berkhin 2005) — PageRank on the transpose.
// ============================================================================

/// PageRank computed on the *transposed* graph: a node's score flows to the
/// nodes it points to (rather than from them). High reverse-PageRank marks
/// foundational **sinks** that much of the system ultimately depends on — the
/// dual of PageRank's "depends-on-everything" hubs. Same power-iteration as
/// `pagerank`, with edge directions swapped.
pub fn reverse_pagerank<N, E>(
    graph: &DiGraph<N, E>,
    damping: f64,
    max_iter: usize,
    tolerance: f64,
) -> HashMap<NodeIndex, f64> {
    let n = graph.node_count();
    if n == 0 {
        return HashMap::new();
    }
    let nodes: Vec<NodeIndex> = graph.node_indices().collect();
    let mut scores: HashMap<NodeIndex, f64> =
        nodes.iter().map(|&ni| (ni, 1.0 / n as f64)).collect();

    for _ in 0..max_iter {
        let mut new_scores: HashMap<NodeIndex, f64> = HashMap::with_capacity(n);
        let base = (1.0 - damping) / n as f64;

        // Dangling mass in the transpose = nodes with no incoming edges.
        let mut dangling_sum = 0.0;
        for &node in &nodes {
            if graph
                .neighbors_directed(node, Direction::Incoming)
                .next()
                .is_none()
            {
                dangling_sum += scores[&node];
            }
        }
        let dangling_contrib = damping * dangling_sum / n as f64;

        for &node in &nodes {
            // In the transpose, score arrives from this node's OUTGOING
            // neighbours, normalized by each neighbour's in-degree.
            let mut incoming_sum = 0.0;
            for neighbor in graph.neighbors_directed(node, Direction::Outgoing) {
                let in_deg = graph
                    .neighbors_directed(neighbor, Direction::Incoming)
                    .count();
                if in_deg > 0 {
                    incoming_sum += scores[&neighbor] / in_deg as f64;
                }
            }
            new_scores.insert(node, base + damping * incoming_sum + dangling_contrib);
        }

        let max_diff = nodes
            .iter()
            .map(|ni| (new_scores[ni] - scores[ni]).abs())
            .fold(0.0_f64, f64::max);
        scores = new_scores;
        if max_diff < tolerance {
            break;
        }
    }
    scores
}

// ============================================================================
// 2.8 Burt's structural-holes constraint (Burt 1992)
// ============================================================================

/// Per-node Burt constraint. Low values = bridges across structural holes,
/// high values = redundantly-embedded.
pub fn burt_constraint<N, E: EdgeCost>(graph: &DiGraph<N, E>) -> HashMap<NodeIndex, f64> {
    let n = graph.node_count();
    if n == 0 {
        return HashMap::new();
    }
    // Build undirected weighted adjacency.
    let mut adj: HashMap<NodeIndex, HashMap<NodeIndex, f64>> = HashMap::with_capacity(n);
    for ni in graph.node_indices() {
        adj.entry(ni).or_default();
    }
    for e in graph.edge_references() {
        let w = e.weight().cost().max(0.0);
        if e.source() == e.target() {
            continue;
        }
        *adj.entry(e.source())
            .or_default()
            .entry(e.target())
            .or_insert(0.0) += w;
        *adj.entry(e.target())
            .or_default()
            .entry(e.source())
            .or_insert(0.0) += w;
    }

    let mut out: HashMap<NodeIndex, f64> = HashMap::with_capacity(n);
    for &i in &graph.node_indices().collect::<Vec<_>>() {
        let neighbours_i = adj.get(&i).cloned().unwrap_or_default();
        let total_i: f64 = neighbours_i.values().sum();
        if total_i <= 0.0 || neighbours_i.is_empty() {
            out.insert(i, 0.0);
            continue;
        }
        let mut constraint: f64 = 0.0;
        for (&j, w_ij) in &neighbours_i {
            let p_ij = w_ij / total_i;
            // Indirect: sum over q in N(i) ∩ N(j), q != i, j
            let neighbours_j = adj.get(&j).cloned().unwrap_or_default();
            let mut indirect: f64 = 0.0;
            for (&q, w_iq) in &neighbours_i {
                if q == j || q == i {
                    continue;
                }
                if let Some(w_qj) = neighbours_j.get(&q) {
                    let p_iq = w_iq / total_i;
                    let total_q: f64 = adj.get(&q).map(|m| m.values().sum()).unwrap_or(0.0);
                    if total_q > 0.0 {
                        let p_qj = w_qj / total_q;
                        indirect += p_iq * p_qj;
                    }
                }
            }
            constraint += (p_ij + indirect).powi(2);
        }
        out.insert(i, constraint);
    }
    out
}

// ============================================================================
// 2.11 Modularity-based attack vulnerability (Holme et al. PRE 2002)
// ============================================================================

#[derive(Debug, Clone)]
pub struct AttackStep {
    pub step: u32,
    pub removed: NodeIndex,
    pub largest_component: usize,
    pub remaining_nodes: usize,
}

#[derive(Debug, Clone)]
pub struct AttackResult {
    pub trace: Vec<AttackStep>,
    /// Area-under-curve of largest_component/n vs step/max_steps. Lower = more vulnerable.
    pub auc: f64,
}

/// Simulate sequential removal in `order`, recording largest connected component
/// (undirected projection) after each removal. `order` is processed up to
/// `max_steps` items.
pub fn modularity_attack<N, E>(
    graph: &DiGraph<N, E>,
    order: &[NodeIndex],
    max_steps: usize,
) -> AttackResult {
    let n = graph.node_count();
    if n == 0 || order.is_empty() {
        return AttackResult {
            trace: Vec::new(),
            auc: 0.0,
        };
    }
    let mut adj: HashMap<NodeIndex, HashSet<NodeIndex>> = HashMap::with_capacity(n);
    for ni in graph.node_indices() {
        adj.entry(ni).or_default();
    }
    for e in graph.edge_references() {
        if e.source() == e.target() {
            continue;
        }
        adj.entry(e.source()).or_default().insert(e.target());
        adj.entry(e.target()).or_default().insert(e.source());
    }

    let mut trace: Vec<AttackStep> = Vec::with_capacity(max_steps);
    let mut alive: HashSet<NodeIndex> = adj.keys().copied().collect();

    let steps = order.len().min(max_steps);
    for (i, ni) in order.iter().take(steps).enumerate() {
        if let Some(nbrs) = adj.remove(ni) {
            for nb in nbrs {
                if let Some(set) = adj.get_mut(&nb) {
                    set.remove(ni);
                }
            }
        }
        alive.remove(ni);
        let lcc = largest_component_size(&adj, &alive);
        trace.push(AttackStep {
            step: (i + 1) as u32,
            removed: *ni,
            largest_component: lcc,
            remaining_nodes: alive.len(),
        });
    }

    // AUC: trapezoid rule on (lcc / n) vs (step / steps), normalized
    let mut auc = 0.0;
    if !trace.is_empty() {
        let denom = n as f64;
        let dt = 1.0 / steps as f64;
        let mut prev = 1.0_f64;
        for s in &trace {
            let cur = s.largest_component as f64 / denom.max(1.0);
            auc += 0.5 * (prev + cur) * dt;
            prev = cur;
        }
    }

    AttackResult { trace, auc }
}

fn largest_component_size(
    adj: &HashMap<NodeIndex, HashSet<NodeIndex>>,
    alive: &HashSet<NodeIndex>,
) -> usize {
    let mut visited: HashSet<NodeIndex> = HashSet::new();
    let mut best: usize = 0;
    for &start in alive {
        if visited.contains(&start) {
            continue;
        }
        let mut q: VecDeque<NodeIndex> = VecDeque::new();
        q.push_back(start);
        visited.insert(start);
        let mut size = 0;
        while let Some(v) = q.pop_front() {
            size += 1;
            if let Some(nbrs) = adj.get(&v) {
                for &nb in nbrs {
                    if alive.contains(&nb) && !visited.contains(&nb) {
                        visited.insert(nb);
                        q.push_back(nb);
                    }
                }
            }
        }
        best = best.max(size);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::super::types::{EdgeWeight, FileNode};
    use super::*;
    use petgraph::graph::DiGraph;

    fn fnode(id: i64, name: &str) -> FileNode {
        FileNode {
            file_id: id,
            relative_path: name.into(),
            language: "rust".into(),
            module: "test".into(),
        }
    }

    fn ew() -> EdgeWeight {
        EdgeWeight {
            edge_type: super::super::types::EdgeType::Import,
            weight: 1.0,
        }
    }

    fn build_chain(n: usize) -> DiGraph<FileNode, EdgeWeight> {
        let mut g: DiGraph<FileNode, EdgeWeight> = DiGraph::new();
        let nodes: Vec<NodeIndex> = (0..n)
            .map(|i| g.add_node(fnode(i as i64 + 1, &format!("f{}", i))))
            .collect();
        for i in 0..n - 1 {
            g.add_edge(nodes[i], nodes[i + 1], ew());
        }
        g
    }

    #[test]
    fn eigenvector_centrality_returns_nonempty() {
        let g = build_chain(5);
        let r = eigenvector_centrality(&g, 100, 1e-6);
        assert_eq!(r.len(), 5);
    }

    #[test]
    fn katz_centrality_returns_nonempty() {
        let g = build_chain(5);
        let r = katz_centrality(&g, 0.1, 1.0, 100, 1e-6);
        assert_eq!(r.len(), 5);
    }

    #[test]
    fn burt_constraint_isolated_node_is_zero() {
        let mut g: DiGraph<FileNode, EdgeWeight> = DiGraph::new();
        let n = g.add_node(fnode(1, "a"));
        let r = burt_constraint(&g);
        assert_eq!(r.get(&n).copied().unwrap_or(-1.0), 0.0);
    }

    #[test]
    fn attack_collapses_chain() {
        let g = build_chain(5);
        let nodes: Vec<NodeIndex> = g.node_indices().collect();
        let r = modularity_attack(&g, &nodes, 5);
        assert_eq!(r.trace.len(), 5);
        assert_eq!(r.trace.last().expect("last").largest_component, 0);
    }

    #[test]
    fn reverse_pagerank_covers_nodes_and_conserves_mass() {
        let g = build_chain(5);
        let rp = reverse_pagerank(&g, 0.85, 100, 1e-8);
        assert_eq!(rp.len(), 5);
        let total: f64 = rp.values().sum();
        assert!(
            (total - 1.0).abs() < 1e-4,
            "reverse pagerank sum = {}",
            total
        );
    }
}
