//! CLI subcommand handlers — one module per `Commands` variant.
//!
//! Each module exposes a `pub async fn run(...)` (or one of the named
//! entry points used by `admin`) that owns the full body of the matching
//! match arm in `main.rs`. `main.rs` itself stays thin — it parses args
//! and dispatches.
//!
//! Tests for any helper that previously lived as a private function in
//! `main.rs` (notably `tool::parse_tool_args`) become externally visible
//! once they live here.

pub mod a2a_adapter;
pub mod admin;
pub mod analyze;
pub mod bug_gate;
pub mod context;
pub mod daemon;
pub mod daemon_client;
pub mod experiment;
pub mod import_advisories;
pub mod ledger;
pub mod mcp_proxy;
pub mod reindex;
pub mod results;
pub mod rmas_loop;
pub mod statistics;
pub mod status;
pub mod task;
pub mod tool;
pub mod train_link;
pub mod train_outer_link;

#[cfg(test)]
mod architecture_tests {
    /// CLI surfaces are clients of the resident daemon.  Database creation,
    /// migrations, and construction of the core MCP server belong exclusively
    /// to `daemon.rs`; this source-level invariant catches accidental fallback
    /// paths before they can revive per-command migration races.
    #[test]
    fn non_daemon_cli_modules_cannot_construct_core_state() {
        let modules = [
            ("admin", include_str!("admin.rs")),
            ("analyze", include_str!("analyze.rs")),
            ("bug_gate", include_str!("bug_gate.rs")),
            ("context", include_str!("context.rs")),
            ("experiment", include_str!("experiment.rs")),
            ("import_advisories", include_str!("import_advisories.rs")),
            ("ledger", include_str!("ledger.rs")),
            ("reindex", include_str!("reindex.rs")),
            ("results", include_str!("results.rs")),
            ("statistics", include_str!("statistics.rs")),
            ("status", include_str!("status.rs")),
            ("task", include_str!("task.rs")),
            ("tool", include_str!("tool.rs")),
        ];
        let forbidden = [
            "create_pool(",
            "run_migrations",
            "McpServer::new",
            "SystemContext::production",
        ];
        for (name, source) in modules {
            for symbol in forbidden {
                assert!(
                    !source.contains(symbol),
                    "CLI module {name} illegally constructs daemon-owned state via {symbol}"
                );
            }
        }
    }
}
