//! Thin CLI access to daemon-owned asynchronous task state.

use std::path::Path;
use std::time::Duration;

use clap::Subcommand;

use crate::cli::daemon_client::DaemonClient;
use crate::config::Config;

#[derive(Debug, Subcommand)]
pub enum TaskAction {
    /// Print the task's current state.
    Status { task_id: String },
    /// Print the completed result, or the current state while it is running.
    Result { task_id: String },
    /// Cooperatively cancel a queued or running task.
    Cancel { task_id: String },
    /// Poll until the task completes, fails, or is cancelled.
    Wait {
        task_id: String,
        /// Polling interval in milliseconds.
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(100..=60_000))]
        poll_ms: u64,
    },
}

pub async fn run(config_override: Option<&Path>, action: TaskAction) -> anyhow::Result<()> {
    let config = Config::load(config_override)?;
    crate::logging::init_cli_with_config(Some(&config));
    let daemon = DaemonClient::connect(config_override, &config).await?;
    match action {
        TaskAction::Status { task_id } => {
            print_json(daemon.get_json(&format!("/api/tasks/{task_id}")).await?)
        }
        TaskAction::Result { task_id } => print_json(
            daemon
                .get_json(&format!("/api/tasks/{task_id}/result"))
                .await?,
        ),
        TaskAction::Cancel { task_id } => {
            let value = daemon
                .post_json::<_, serde_json::Value>(
                    &format!("/api/tasks/{task_id}/cancel"),
                    &serde_json::json!({}),
                )
                .await?;
            print_json(value)
        }
        TaskAction::Wait { task_id, poll_ms } => loop {
            let task: serde_json::Value = daemon.get_json(&format!("/api/tasks/{task_id}")).await?;
            match task.get("status").and_then(serde_json::Value::as_str) {
                Some("completed") => {
                    let result = daemon
                        .get_json(&format!("/api/tasks/{task_id}/result"))
                        .await?;
                    print_json(result)?;
                    break Ok(());
                }
                Some("failed") | Some("cancelled") => {
                    print_json(task.clone())?;
                    anyhow::bail!(
                        "task {task_id} ended with status {}",
                        task["status"].as_str().unwrap_or("unknown")
                    );
                }
                Some(_) => tokio::time::sleep(Duration::from_millis(poll_ms)).await,
                None => anyhow::bail!("daemon returned a task without a status: {task}"),
            }
        },
    }
}

fn print_json(value: serde_json::Value) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
