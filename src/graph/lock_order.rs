//! Interprocedural lock-order graph + cycle detection (shadow-ASR concurrency).
//!
//! Pure algorithm (no DB): given each symbol's ordered lock events (acquire /
//! release / call, from the `sync_ops` skeleton) and a per-symbol summary of
//! the locks acquirable within K calls, build the lock-order graph — a directed
//! edge `A → B` for every "B acquired while A is held" — and report its cycles
//! through libcpg's canonical, bounded, iterative cycle kernel. A cycle is a
//! Havender (1968) circular-wait
//! deadlock candidate; soundness (`acyclic ⇒ deadlock-free`) is proved in
//! `docs/formal/rocq/LockOrderDeadlock.v`.
//!
//! The interprocedural edges are the RacerD/Infer "deadlock domain" idea: at a
//! call site reached while holding `A`, every lock the callee can acquire
//! (within K hops) is ordered after `A`. This is the precision the old
//! regex-only `deadlock_candidates` lacks (it never crossed a function
//! boundary).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use petgraph::graph::DiGraph;
use thiserror::Error;

use crate::graph::libcpg_adapter::{self, CycleOptions};

/// Default hard-bounded retained-cycle budget for lock-order analyses.
pub const DEFAULT_MAX_LOCK_CYCLES: usize = 10_000;

/// Read vs. write acquisition — drives the rwlock refinement (an all-read cycle
/// cannot deadlock).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AcqMode {
    Read,
    Write,
}

/// One lock-relevant event in a symbol's body, in program (line/seq) order.
#[derive(Clone, Debug)]
pub enum LockEvent {
    Acquire {
        key: String,
        mode: AcqMode,
        conf: f32,
        line: u32,
    },
    Release {
        key: String,
    },
    /// A resolved outgoing call — at this point the callee may acquire any lock
    /// in its reachable-acquire summary (interprocedural inlining).
    Call {
        callee: i64,
    },
}

/// A representative acquisition of a lock, used to witness interprocedural
/// edges (where the acquire happens inside a callee subtree).
#[derive(Clone, Debug)]
pub struct ReachAcq {
    pub mode: AcqMode,
    pub conf: f32,
    pub symbol_id: i64,
    pub line: u32,
}

/// A directed lock-order edge `from → to` ("`to` acquired while `from` held").
#[derive(Clone, Debug)]
pub struct LockEdge {
    pub from: String,
    pub to: String,
    pub from_mode: AcqMode,
    pub to_mode: AcqMode,
    pub min_confidence: f32,
    pub interprocedural: bool,
    /// Symbol + line where `from` is held.
    pub held_symbol: i64,
    pub held_line: u32,
    /// Symbol + line where `to` is acquired (the callee side, for interproc).
    pub acquired_symbol: i64,
    pub acquired_line: u32,
    /// The immediate callee through which `to` becomes reachable (interproc).
    pub via_callee: Option<i64>,
}

/// A detected lock-order cycle: the participating resources (normalized order)
/// plus one representative edge per consecutive pair (closing the loop).
#[derive(Clone, Debug)]
pub struct LockCycle {
    pub resources: Vec<String>,
    pub edges: Vec<LockEdge>,
}

/// Canonical bounded lock-order cycles and explicit count-cap evidence.
#[derive(Clone, Debug)]
pub struct LockCycleSet {
    pub cycles: Vec<LockCycle>,
    pub max_cycle_len: usize,
    pub max_cycles: usize,
    pub truncated: bool,
    pub dropped_cycles: usize,
    pub first_dropped_resources: Option<Vec<String>>,
}

/// Failure while validating or witnessing lock-order cycles.
#[derive(Debug, Error)]
pub enum LockCycleError {
    #[error(transparent)]
    Enumeration(#[from] libcpg_adapter::CycleEnumerationError),
    #[error("lock-order edge {edge} has non-finite confidence {confidence}")]
    NonFiniteConfidence { edge: usize, confidence: f32 },
    #[error("canonical lock cycle contains unwitnessed edge {from}->{to}")]
    MissingWitness { from: String, to: String },
}

impl LockCycle {
    /// True iff every edge is read-held→read-acquired — shared reads do not
    /// deadlock under a standard rwlock, so such a cycle is informational.
    pub fn is_all_read(&self) -> bool {
        !self.edges.is_empty()
            && self
                .edges
                .iter()
                .all(|e| e.from_mode == AcqMode::Read && e.to_mode == AcqMode::Read)
    }

    /// The weakest resource-identity confidence along the cycle (its strength).
    pub fn min_confidence(&self) -> f32 {
        self.edges
            .iter()
            .map(|e| e.min_confidence)
            .fold(f32::INFINITY, f32::min)
    }
}

/// One held lock on the per-symbol acquisition stack.
#[derive(Clone)]
struct Held {
    key: String,
    mode: AcqMode,
    conf: f32,
    line: u32,
}

/// Build the lock-order edges. `events_by_symbol` is each symbol's ordered lock
/// events; `reachable_acq[callee]` is the locks acquirable within K hops from a
/// callee (keyed by resource). Edges below `confidence_floor` are dropped.
pub fn build_lock_order(
    events_by_symbol: &HashMap<i64, Vec<LockEvent>>,
    reachable_acq: &HashMap<i64, HashMap<String, ReachAcq>>,
    confidence_floor: f32,
) -> Vec<LockEdge> {
    let mut edges: Vec<LockEdge> = Vec::new();

    for (&sym, events) in events_by_symbol {
        let mut held: Vec<Held> = Vec::new();
        for ev in events {
            match ev {
                LockEvent::Acquire {
                    key,
                    mode,
                    conf,
                    line,
                } => {
                    if *conf < confidence_floor || key.is_empty() {
                        continue;
                    }
                    for h in &held {
                        if h.key != *key {
                            edges.push(LockEdge {
                                from: h.key.clone(),
                                to: key.clone(),
                                from_mode: h.mode,
                                to_mode: *mode,
                                min_confidence: h.conf.min(*conf),
                                interprocedural: false,
                                held_symbol: sym,
                                held_line: h.line,
                                acquired_symbol: sym,
                                acquired_line: *line,
                                via_callee: None,
                            });
                        }
                    }
                    held.push(Held {
                        key: key.clone(),
                        mode: *mode,
                        conf: *conf,
                        line: *line,
                    });
                }
                LockEvent::Release { key } => {
                    if let Some(pos) = held.iter().rposition(|h| h.key == *key) {
                        held.remove(pos);
                    }
                }
                LockEvent::Call { callee } => {
                    if held.is_empty() {
                        continue;
                    }
                    let Some(reach) = reachable_acq.get(callee) else {
                        continue;
                    };
                    for (bkey, racq) in reach {
                        if racq.conf < confidence_floor {
                            continue;
                        }
                        for h in &held {
                            if h.key != *bkey {
                                edges.push(LockEdge {
                                    from: h.key.clone(),
                                    to: bkey.clone(),
                                    from_mode: h.mode,
                                    to_mode: racq.mode,
                                    min_confidence: h.conf.min(racq.conf),
                                    interprocedural: true,
                                    held_symbol: sym,
                                    held_line: h.line,
                                    acquired_symbol: racq.symbol_id,
                                    acquired_line: racq.line,
                                    via_callee: Some(*callee),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    edges
}

/// Detect canonical cycles in the lock-order graph and witness each with a
/// representative edge. Both search dimensions are explicitly bounded;
/// truncation returns the first omitted resource cycle.
pub fn find_lock_cycles(
    edges: &[LockEdge],
    max_cycle_len: usize,
    max_cycles: usize,
) -> Result<LockCycleSet, LockCycleError> {
    for (edge, value) in edges.iter().enumerate() {
        if !value.min_confidence.is_finite() {
            return Err(LockCycleError::NonFiniteConfidence {
                edge,
                confidence: value.min_confidence,
            });
        }
    }

    let resources: BTreeSet<_> = edges
        .iter()
        .filter(|edge| edge.from != edge.to)
        .flat_map(|edge| [edge.from.clone(), edge.to.clone()])
        .collect();
    let mut g: DiGraph<String, ()> = DiGraph::new();
    let mut idx = BTreeMap::new();
    for resource in resources {
        let node = g.add_node(resource.clone());
        idx.insert(resource, node);
    }
    let mut topology = BTreeSet::new();
    let mut best_edge: BTreeMap<(String, String), usize> = BTreeMap::new();

    for (i, e) in edges.iter().enumerate() {
        if e.from == e.to {
            continue;
        }
        let a = idx[&e.from];
        let b = idx[&e.to];
        if topology.insert((e.from.clone(), e.to.clone())) {
            g.add_edge(a, b, ());
        }
        let pair = (e.from.clone(), e.to.clone());
        match best_edge.get(&pair) {
            Some(&previous)
                if e.min_confidence > edges[previous].min_confidence
                    || (e.min_confidence == edges[previous].min_confidence
                        && witness_key(e) < witness_key(&edges[previous])) =>
            {
                best_edge.insert(pair, i);
            }
            None => {
                best_edge.insert(pair, i);
            }
            Some(_) => {}
        }
    }
    let enumerated = libcpg_adapter::simple_cycles(
        &g,
        &CycleOptions {
            max_length: max_cycle_len,
            max_cycles,
        },
    )?;
    let mut cycles = Vec::with_capacity(enumerated.cycles.len());
    for cycle in &enumerated.cycles {
        let keys: Vec<_> = cycle.iter().map(|node| g[*node].clone()).collect();
        let mut witnesses = Vec::with_capacity(keys.len());
        for position in 0..keys.len() {
            let from = &keys[position];
            let to = &keys[(position + 1) % keys.len()];
            let edge = best_edge
                .get(&(from.clone(), to.clone()))
                .copied()
                .ok_or_else(|| LockCycleError::MissingWitness {
                    from: from.clone(),
                    to: to.clone(),
                })?;
            witnesses.push(edges[edge].clone());
        }
        cycles.push(LockCycle {
            resources: keys,
            edges: witnesses,
        });
    }

    Ok(LockCycleSet {
        cycles,
        max_cycle_len: enumerated.max_length,
        max_cycles: enumerated.max_cycles,
        truncated: enumerated.truncated,
        dropped_cycles: enumerated.dropped_cycles,
        first_dropped_resources: enumerated
            .first_dropped_cycle
            .map(|cycle| cycle.into_iter().map(|node| g[node].clone()).collect()),
    })
}

fn witness_key(edge: &LockEdge) -> (bool, i64, u32, i64, u32, Option<i64>, u8, u8) {
    (
        edge.interprocedural,
        edge.held_symbol,
        edge.held_line,
        edge.acquired_symbol,
        edge.acquired_line,
        edge.via_callee,
        match edge.from_mode {
            AcqMode::Read => 0,
            AcqMode::Write => 1,
        },
        match edge.to_mode {
            AcqMode::Read => 0,
            AcqMode::Write => 1,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{collection::vec, prelude::*};

    type CycleSignature = (Vec<(Vec<String>, Vec<i64>)>, bool, Option<Vec<String>>);

    fn direct_edge(from: impl Into<String>, to: impl Into<String>, witness: i64) -> LockEdge {
        LockEdge {
            from: from.into(),
            to: to.into(),
            from_mode: AcqMode::Write,
            to_mode: AcqMode::Write,
            min_confidence: 0.9,
            interprocedural: false,
            held_symbol: witness,
            held_line: 1,
            acquired_symbol: witness,
            acquired_line: 2,
            via_callee: None,
        }
    }

    fn cycle_signature(set: &LockCycleSet) -> CycleSignature {
        (
            set.cycles
                .iter()
                .map(|cycle| {
                    (
                        cycle.resources.clone(),
                        cycle.edges.iter().map(|edge| edge.held_symbol).collect(),
                    )
                })
                .collect(),
            set.truncated,
            set.first_dropped_resources.clone(),
        )
    }

    fn acq(key: &str, mode: AcqMode, line: u32) -> LockEvent {
        LockEvent::Acquire {
            key: key.into(),
            mode,
            conf: 0.9,
            line,
        }
    }
    fn rel(key: &str) -> LockEvent {
        LockEvent::Release { key: key.into() }
    }

    #[test]
    fn intraprocedural_ab_ba_cycle() {
        // f: lock A; lock B   |   g: lock B; lock A   → cycle {A,B}.
        let mut ev = HashMap::new();
        ev.insert(
            1,
            vec![acq("A", AcqMode::Write, 1), acq("B", AcqMode::Write, 2)],
        );
        ev.insert(
            2,
            vec![acq("B", AcqMode::Write, 1), acq("A", AcqMode::Write, 2)],
        );
        let edges = build_lock_order(&ev, &HashMap::new(), 0.3);
        let cycles = find_lock_cycles(&edges, 6, 10)
            .expect("finite lock edges produce a bounded cycle set")
            .cycles;
        assert_eq!(cycles.len(), 1, "one A/B cycle, got {cycles:?}");
        let mut res = cycles[0].resources.clone();
        res.sort();
        assert_eq!(res, vec!["A".to_string(), "B".to_string()]);
        assert!(!cycles[0].is_all_read());
    }

    #[test]
    fn correct_lock_order_has_no_cycle() {
        // Both functions acquire A then B → acyclic.
        let mut ev = HashMap::new();
        ev.insert(
            1,
            vec![
                acq("A", AcqMode::Write, 1),
                acq("B", AcqMode::Write, 2),
                rel("B"),
                rel("A"),
            ],
        );
        ev.insert(
            2,
            vec![
                acq("A", AcqMode::Write, 1),
                acq("B", AcqMode::Write, 2),
                rel("B"),
                rel("A"),
            ],
        );
        let edges = build_lock_order(&ev, &HashMap::new(), 0.3);
        assert!(
            find_lock_cycles(&edges, 6, 10)
                .expect("finite lock edges produce a bounded cycle set")
                .cycles
                .is_empty()
        );
    }

    #[test]
    fn reentrant_same_lock_no_self_edge() {
        let mut ev = HashMap::new();
        ev.insert(
            1,
            vec![acq("A", AcqMode::Write, 1), acq("A", AcqMode::Write, 2)],
        );
        let edges = build_lock_order(&ev, &HashMap::new(), 0.3);
        assert!(edges.is_empty(), "no self A→A edge for re-entrant lock");
    }

    #[test]
    fn interprocedural_cycle_via_callee() {
        // f(sym1): hold A, then call g(sym2). g reaches acquire of B.
        // h(sym3): hold B, then call k(sym4). k reaches acquire of A.
        // → A→B (via g) and B→A (via k) ⇒ cycle.
        let mut ev = HashMap::new();
        ev.insert(
            1,
            vec![acq("A", AcqMode::Write, 1), LockEvent::Call { callee: 2 }],
        );
        ev.insert(
            3,
            vec![acq("B", AcqMode::Write, 1), LockEvent::Call { callee: 4 }],
        );
        let mut reach = HashMap::new();
        let mut g_reach = HashMap::new();
        g_reach.insert(
            "B".to_string(),
            ReachAcq {
                mode: AcqMode::Write,
                conf: 0.8,
                symbol_id: 20,
                line: 9,
            },
        );
        reach.insert(2i64, g_reach);
        let mut k_reach = HashMap::new();
        k_reach.insert(
            "A".to_string(),
            ReachAcq {
                mode: AcqMode::Write,
                conf: 0.8,
                symbol_id: 40,
                line: 9,
            },
        );
        reach.insert(4i64, k_reach);
        let edges = build_lock_order(&ev, &reach, 0.3);
        let cycles = find_lock_cycles(&edges, 6, 10)
            .expect("finite lock edges produce a bounded cycle set")
            .cycles;
        assert_eq!(cycles.len(), 1, "interprocedural A/B cycle: {edges:?}");
        assert!(cycles[0].edges.iter().any(|e| e.interprocedural));
    }

    #[test]
    fn all_read_cycle_flagged() {
        // Two read-locks acquired in opposite order — a cycle, but all-read.
        let mut ev = HashMap::new();
        ev.insert(
            1,
            vec![acq("A", AcqMode::Read, 1), acq("B", AcqMode::Read, 2)],
        );
        ev.insert(
            2,
            vec![acq("B", AcqMode::Read, 1), acq("A", AcqMode::Read, 2)],
        );
        let edges = build_lock_order(&ev, &HashMap::new(), 0.3);
        let cycles = find_lock_cycles(&edges, 6, 10)
            .expect("finite lock edges produce a bounded cycle set")
            .cycles;
        assert_eq!(cycles.len(), 1);
        assert!(cycles[0].is_all_read(), "RR cycle must be flagged all-read");
    }

    #[test]
    fn confidence_floor_drops_weak_edges() {
        let mut ev = HashMap::new();
        ev.insert(
            1,
            vec![
                LockEvent::Acquire {
                    key: "A".into(),
                    mode: AcqMode::Write,
                    conf: 0.2,
                    line: 1,
                },
                LockEvent::Acquire {
                    key: "B".into(),
                    mode: AcqMode::Write,
                    conf: 0.2,
                    line: 2,
                },
            ],
        );
        let edges = build_lock_order(&ev, &HashMap::new(), 0.5);
        assert!(
            edges.is_empty(),
            "0.2-confidence acquires are below the 0.5 floor"
        );
    }

    #[test]
    fn lock_cycles_are_canonical_and_report_the_first_count_cap_witness() {
        let edges = vec![
            direct_edge("D", "C", 4),
            direct_edge("B", "A", 2),
            direct_edge("C", "D", 3),
            direct_edge("A", "B", 1),
        ];

        let result = find_lock_cycles(&edges, 2, 1).expect("finite lock graph is bounded");

        assert_eq!(result.cycles.len(), 1);
        assert_eq!(result.cycles[0].resources, vec!["A", "B"]);
        assert!(result.truncated);
        assert_eq!(result.dropped_cycles, 1);
        assert_eq!(
            result.first_dropped_resources,
            Some(vec!["C".to_string(), "D".to_string()])
        );
    }

    #[test]
    fn lock_cycle_witness_ties_are_independent_of_edge_input_order() {
        let edges = vec![
            direct_edge("A", "B", 9),
            direct_edge("A", "B", 3),
            direct_edge("B", "A", 7),
        ];
        let mut reversed = edges.clone();
        reversed.reverse();

        let forward = find_lock_cycles(&edges, 2, 10).expect("finite lock graph");
        let permuted = find_lock_cycles(&reversed, 2, 10).expect("permuted finite lock graph");

        assert_eq!(cycle_signature(&forward), cycle_signature(&permuted));
        assert_eq!(forward.cycles[0].edges[0].held_symbol, 3);
    }

    #[test]
    fn lock_cycle_enumeration_rejects_non_finite_confidence() {
        let mut edge = direct_edge("A", "B", 1);
        edge.min_confidence = f32::NAN;
        assert!(matches!(
            find_lock_cycles(&[edge], 2, 10),
            Err(LockCycleError::NonFiniteConfidence { edge: 0, confidence })
                if confidence.is_nan()
        ));
    }

    #[test]
    fn lock_cycle_enumeration_is_stack_safe_on_a_deep_chain() {
        std::thread::Builder::new()
            .name("deep-lock-cycle-enumeration".into())
            .stack_size(64 * 1024)
            .spawn(|| {
                const NODE_COUNT: usize = 4_096;
                let mut edges = Vec::with_capacity(NODE_COUNT);
                for node in 0..NODE_COUNT - 1 {
                    edges.push(direct_edge(
                        format!("resource-{node:04}"),
                        format!("resource-{:04}", node + 1),
                        node as i64,
                    ));
                }
                edges.push(direct_edge(
                    format!("resource-{:04}", NODE_COUNT - 1),
                    format!("resource-{:04}", NODE_COUNT - 2),
                    NODE_COUNT as i64,
                ));

                let result = find_lock_cycles(&edges, 2, 1)
                    .expect("deep lock graph uses iterative SCC and cycle traversal");
                assert_eq!(result.cycles.len(), 1);
                assert_eq!(result.cycles[0].resources.len(), 2);
            })
            .expect("small-stack lock-cycle thread")
            .join()
            .expect("lock cycle enumeration remains stack safe");
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 128, ..ProptestConfig::default() })]

        #[test]
        fn lock_cycle_output_is_invariant_under_edge_permutation(
            resource_count in 1usize..8,
            edge_specs in vec((0usize..8, 0usize..8, 0i64..32), 0..32),
        ) {
            let edges: Vec<_> = edge_specs
                .into_iter()
                .filter(|(source, target, _)| {
                    source < &resource_count && target < &resource_count
                })
                .map(|(source, target, witness)| {
                    direct_edge(
                        format!("resource-{source}"),
                        format!("resource-{target}"),
                        witness,
                    )
                })
                .collect();
            let mut reversed = edges.clone();
            reversed.reverse();

            let forward = find_lock_cycles(&edges, 6, 32)
                .expect("generated confidences are finite");
            let repeated = find_lock_cycles(&edges, 6, 32)
                .expect("repeated generated confidences are finite");
            let permuted = find_lock_cycles(&reversed, 6, 32)
                .expect("permuted generated confidences are finite");

            prop_assert_eq!(cycle_signature(&forward), cycle_signature(&repeated));
            prop_assert_eq!(cycle_signature(&forward), cycle_signature(&permuted));
        }
    }
}
