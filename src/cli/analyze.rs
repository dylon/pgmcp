//! `analyze` subcommand: thin wrappers around daemon-owned analysis jobs.

use std::path::Path;

use clap::Subcommand;

use crate::cli::daemon_client::DaemonClient;
use crate::config::Config;

#[derive(Subcommand, Clone)]
pub enum AnalyzeJob {
    /// Run canonical libcpg-backed SCC, recursion, and complexity analysis.
    Code {
        /// Indexed project name.
        #[arg(long)]
        project: String,
        /// Optional project-relative, absolute, or suffix file path.
        #[arg(long)]
        file: Option<String>,
        /// Analysis selector; repeat for multiple values. Omit for all.
        #[arg(long = "analysis")]
        analyses: Vec<String>,
        /// Include tests, fixtures, scratch files, build output, and vendors.
        #[arg(long)]
        include_nonproduction: bool,
        /// Minimum confidence for exact cross-file edges.
        #[arg(long, default_value = "0.9")]
        min_confidence: f64,
        /// Optional maximum number of files to inspect.
        #[arg(long)]
        max_files: Option<usize>,
        /// Maximum result records per section.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Run only the cross-project similarity scan.
    Similarity,
    /// Run only the FCM topic clustering scan.
    Topics,
    /// Run only graph analysis.
    Graph,
    /// Run the topic-clustering bake-off.
    TopicBakeoff,
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    config_override: Option<&Path>,
    job: Option<AnalyzeJob>,
    similarity_threshold: Option<f64>,
    similarity_top_k: Option<i32>,
    min_cluster_size: Option<usize>,
    num_clusters: Option<usize>,
    fuzziness: Option<f64>,
) -> anyhow::Result<()> {
    let config = Config::load(config_override)?;
    crate::logging::init_cli_with_config(Some(&config));
    let daemon = DaemonClient::connect(config_override, &config).await?;
    if let Some(AnalyzeJob::Code {
        project,
        file,
        analyses,
        include_nonproduction,
        min_confidence,
        max_files,
        limit,
    }) = job.clone()
    {
        let result = daemon
            .call_tool(
                "analyze_code",
                serde_json::json!({
                    "project": project,
                    "file_path": file,
                    "analyses": if analyses.is_empty() { None } else { Some(analyses) },
                    "include_nonproduction": include_nonproduction,
                    "min_confidence": min_confidence,
                    "max_files": max_files,
                    "limit": limit,
                }),
            )
            .await?;
        crate::cli::experiment::print_result("code analysis", &result);
        if result.is_error == Some(true) {
            anyhow::bail!("daemon code analysis failed");
        }
        return Ok(());
    }
    let jobs: Vec<&str> = match job {
        Some(AnalyzeJob::Code { .. }) => unreachable!("handled above"),
        Some(AnalyzeJob::Similarity) => vec!["similarity"],
        Some(AnalyzeJob::Topics) => vec!["topic-clustering"],
        Some(AnalyzeJob::Graph) => vec!["graph-analysis"],
        Some(AnalyzeJob::TopicBakeoff) => vec!["topic-bakeoff"],
        None => vec!["similarity", "topic-clustering", "graph-analysis"],
    };

    for job in jobs {
        let result = daemon
            .call_tool(
                "trigger_cron",
                serde_json::json!({
                    "job": job,
                    "similarity_threshold": similarity_threshold,
                    "similarity_top_k": similarity_top_k,
                    "min_cluster_size": min_cluster_size,
                    "num_clusters": num_clusters,
                    "fuzziness": fuzziness,
                }),
            )
            .await?;
        crate::cli::experiment::print_result(job, &result);
        if result.is_error == Some(true) {
            anyhow::bail!("daemon analysis job {job} failed");
        }
    }
    Ok(())
}
