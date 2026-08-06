//! `results` subcommand: thin JSON renderer over daemon-owned cached analyses.

use std::path::Path;

use clap::Subcommand;

use crate::cli::daemon_client::DaemonClient;
use crate::config::Config;

#[derive(Subcommand, Clone)]
pub enum ResultsKind {
    /// Show similarity analysis results.
    Similarity,
    /// Show topic clustering results.
    Topics,
}

pub async fn run(
    config_override: Option<&Path>,
    kind: Option<ResultsKind>,
    limit: i32,
) -> anyhow::Result<()> {
    let config = Config::load(config_override)?;
    crate::logging::init_cli_with_config(Some(&config));
    let daemon = DaemonClient::connect(config_override, &config).await?;
    let kind = match kind {
        Some(ResultsKind::Similarity) => "similarity",
        Some(ResultsKind::Topics) => "topics",
        None => "all",
    };
    let limit_string = limit.to_string();
    let response: serde_json::Value = daemon
        .get_json_with_query(
            "/api/cli/results",
            &[("kind", kind), ("limit", limit_string.as_str())],
        )
        .await?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}
