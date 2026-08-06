//! `reindex` subcommand: a thin wrapper over the resident daemon's MCP tool.
//!
//! The daemon owns the database, migrations, indexer queue, and serialization
//! lock. The CLI never opens PostgreSQL or deletes index rows itself.

use std::path::Path;

use crate::cli::daemon_client::DaemonClient;
use crate::config::Config;

pub async fn run(
    config_override: Option<&Path>,
    force: bool,
    project: Option<String>,
    file: Option<String>,
    language: Option<String>,
) -> anyhow::Result<()> {
    let config = Config::load(config_override)?;
    crate::logging::init_cli_with_config(Some(&config));
    if force {
        eprintln!(
            "warning: --force no longer bypasses the daemon; reindex is serialized by the daemon"
        );
    }
    let daemon = DaemonClient::connect(config_override, &config).await?;
    let result = daemon
        .call_tool(
            "reindex",
            serde_json::json!({
                "project": project,
                "file": file,
                "language": language,
            }),
        )
        .await?;
    crate::cli::experiment::print_result("reindex", &result);
    if result.is_error == Some(true) {
        anyhow::bail!("daemon rejected reindex request");
    }
    Ok(())
}
