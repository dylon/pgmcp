pub mod algorithms;
pub mod algorithms_ext;
pub mod builder;
pub mod call_graph;
pub mod cargo_layout;
pub mod connectivity;
pub mod dsm;
pub mod import_extractor;
pub mod info_theory;
// T4.0 publishes the adapter through the library; T4.1 begins binary call-site
// rewiring. The binary compiles this same module tree, so the seam is staged
// dead code there until that immediately following task lands.
#[allow(dead_code)]
pub mod libcpg_adapter;
pub mod lock_order;
pub mod metrics;
pub mod pathrank;
pub mod petri;
#[allow(dead_code)]
pub mod ports;
pub mod spectral;
pub mod types;
pub mod wl_hash;
pub mod workspace_crate_map;

#[allow(unused_imports)]
pub use call_graph::{CallEdge, CallGraph, FunctionNode, RawCallEdge};
#[allow(unused_imports)]
pub use types::{CodeGraph, EdgeType, EdgeWeight, FileNode};
