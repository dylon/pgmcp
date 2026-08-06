//! `pgmcp experiment` — the agent-driven experiment executor + importer.
//!
//! `run` reads a JSON `RunRequest` (arms + plan), executes the arms locally
//! with CPU pinning + governor enforcement via
//! [`crate::experiment::runner`], then submits the raw samples through the
//! protocol-enforcing `experiment_record_measurement` tool (and optionally
//! `experiment_decide`). `ingest` imports an existing hyperfine/criterion
//! artifact as samples. The thin CRUD operations (open/protocol/search/get/…)
//! are available via `pgmcp tool experiment_<op> key=value`.

use anyhow::Context as _;
use clap::Subcommand;
use std::path::{Path, PathBuf};

use crate::cli::daemon_client::DaemonClient;
use crate::config::Config;
use crate::experiment::extract;
use crate::experiment::runner;
use crate::experiment::spec::RunRequest;

#[derive(Subcommand, Debug)]
pub enum ExperimentCmd {
    /// Execute control/treatment arms from a JSON spec, then submit the samples.
    Run {
        /// Path to a RunRequest JSON: {experiment_id, hypothesis_id, arms, plan, decide}.
        #[arg(long)]
        spec: PathBuf,
    },
    /// Import a hyperfine/criterion artifact file as samples for one arm.
    Ingest {
        /// Artifact file (hyperfine --export-json or criterion sample.json).
        path: PathBuf,
        /// Artifact kind: hyperfine | criterion.
        #[arg(long)]
        kind: String,
        /// Target experiment id.
        #[arg(long)]
        experiment: i64,
        /// Hypothesis id the samples attach to.
        #[arg(long)]
        hypothesis: Option<i64>,
        /// Arm label (default "treatment").
        #[arg(long, default_value = "treatment")]
        arm: String,
        /// Metric name to record the samples under.
        #[arg(long)]
        metric: String,
    },
}

pub(crate) fn print_result(label: &str, result: &rmcp::model::CallToolResult) {
    println!("=== {label} ===");
    for content in &result.content {
        if let rmcp::model::RawContent::Text(t) = &content.raw {
            match serde_json::from_str::<serde_json::Value>(&t.text) {
                Ok(j) => println!(
                    "{}",
                    serde_json::to_string_pretty(&j).unwrap_or_else(|_| t.text.clone())
                ),
                Err(_) => println!("{}", t.text),
            }
        }
    }
}

pub async fn run(config_override: Option<&Path>, sub: ExperimentCmd) -> anyhow::Result<()> {
    let config = Config::load(config_override)?;
    crate::logging::init_cli_with_config(Some(&config));
    let daemon = DaemonClient::connect(config_override, &config).await?;

    match sub {
        ExperimentCmd::Run { spec } => cmd_run(&daemon, &spec).await,
        ExperimentCmd::Ingest {
            path,
            kind,
            experiment,
            hypothesis,
            arm,
            metric,
        } => cmd_ingest(&daemon, &path, &kind, experiment, hypothesis, &arm, &metric).await,
    }
}

async fn cmd_run(daemon: &DaemonClient, spec_path: &Path) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(spec_path)
        .with_context(|| format!("reading run spec {}", spec_path.display()))?;
    let req: RunRequest = serde_json::from_str(&text).context("parsing RunRequest JSON")?;

    let experiment_id = req.experiment_id.context(
        "run spec must include experiment_id (resolve a slug via `pgmcp tool experiment_get`)",
    )?;

    println!(
        "Executing {} arm(s) × {} replicate(s) (warmup {})…",
        req.arms.len(),
        req.plan.replicates,
        req.plan.warmup
    );
    let outcome =
        runner::execute(&req.arms, &req.plan).map_err(|e| anyhow::anyhow!("runner: {e}"))?;
    for w in &outcome.warnings {
        eprintln!("warning: {w}");
    }

    // Submit each arm's samples through the protocol-enforcing record tool.
    for arm in &req.arms {
        let Some(samples) = outcome.samples.get(&arm.name) else {
            continue;
        };
        let args = serde_json::json!({
            "experiment_id": experiment_id,
            "hypothesis_id": req.hypothesis_id,
            "arm_label": arm.name,
            "arm_kind": arm.kind,
            "metric": outcome.metric_name,
            "samples": samples,
            "source": "external_benchmark",
            "host_meta": outcome.host_meta,
            "git_ref": arm.git_ref,
        });
        match daemon
            .call_tool("experiment_record_measurement", args)
            .await
        {
            Ok(r) => print_result(
                &format!("recorded {} ({} samples)", arm.name, samples.len()),
                &r,
            ),
            Err(e) => anyhow::bail!("record_measurement for arm '{}': {e}", arm.name),
        }
    }

    if req.decide {
        let hyp = req
            .hypothesis_id
            .context("decide=true requires hypothesis_id in the spec")?;
        let args = serde_json::json!({ "hypothesis_id": hyp });
        match daemon.call_tool("experiment_decide", args).await {
            Ok(r) => print_result("decision", &r),
            Err(e) => anyhow::bail!("decide: {e}"),
        }
    }
    Ok(())
}

async fn cmd_ingest(
    daemon: &DaemonClient,
    path: &Path,
    kind: &str,
    experiment: i64,
    hypothesis: Option<i64>,
    arm: &str,
    metric: &str,
) -> anyhow::Result<()> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("reading artifact {}", path.display()))?;
    let samples = match kind {
        "hyperfine" => extract::parse_hyperfine_times(&content),
        "criterion" => extract::parse_criterion_samples(&content),
        other => Err(format!(
            "unsupported ingest kind '{other}' (hyperfine | criterion)"
        )),
    }
    .map_err(|e| anyhow::anyhow!(e))?;

    let arm_kind = if arm == "control" {
        "control"
    } else {
        "treatment"
    };
    let rec_args = serde_json::json!({
        "experiment_id": experiment,
        "hypothesis_id": hypothesis,
        "arm_label": arm,
        "arm_kind": arm_kind,
        "metric": metric,
        "samples": samples,
        "source": kind,
    });
    match daemon
        .call_tool("experiment_record_measurement", rec_args)
        .await
    {
        Ok(r) => print_result(&format!("recorded {} samples", samples.len()), &r),
        Err(e) => anyhow::bail!("record_measurement: {e}"),
    }

    // Also archive the raw artifact (parsed into a metrics summary).
    let art_args = serde_json::json!({
        "experiment_id": experiment,
        "kind": kind,
        "tool": kind,
        "label": format!("{arm}:{metric}"),
        "content": content,
        "parse": true,
    });
    match daemon.call_tool("experiment_log_artifact", art_args).await {
        Ok(r) => print_result("artifact", &r),
        Err(e) => eprintln!("warning: log_artifact failed: {e}"),
    }
    Ok(())
}
