//! `context` subcommand: a thin renderer over the daemon's project-context API.

use std::path::{Path, PathBuf};

use crate::api::handlers::ContextResponse;
use crate::cli::daemon_client::DaemonClient;
use crate::config::Config;

pub async fn run(
    config_override: Option<&Path>,
    cwd: Option<PathBuf>,
    depth: i32,
) -> anyhow::Result<()> {
    let config = Config::load(config_override)?;
    crate::logging::init_cli_with_config(Some(&config));
    let daemon = DaemonClient::connect(config_override, &config).await?;
    let cwd = cwd.unwrap_or(std::env::current_dir()?);
    let cwd_string = cwd.to_string_lossy().into_owned();
    let response: ContextResponse = daemon
        .get_json_with_query(
            "/api/context",
            &[("cwd", cwd_string.as_str()), ("depth", &depth.to_string())],
        )
        .await?;
    render_context(&response, &cwd_string, depth);
    Ok(())
}

fn render_context(response: &ContextResponse, cwd: &str, depth: i32) {
    if let Some(project) = response.project.as_ref() {
        println!("## pgmcp: Project Context for \"{}\"", project.name);
        println!();
        println!(
            "**Root:** {}  |  **Files indexed:** {}  |  **Last scanned:** {}",
            project.path,
            project.file_count,
            project.last_scanned.as_deref().unwrap_or("never")
        );
        if !project.languages.is_empty() {
            println!();
            println!("### Languages");
            for language in &project.languages {
                println!("- {}: {} files", language.language, language.count);
            }
        }
        if !project.tree.is_empty() {
            println!();
            println!("### File Tree (depth {depth})");
            for path in &project.tree {
                println!("{path}");
            }
        }
    } else {
        println!("## pgmcp: No indexed project found for {cwd}");
        println!();
        match response.indexed_projects.as_deref() {
            Some([]) | None => println!("No projects are currently indexed."),
            Some(projects) => {
                println!("### Indexed projects");
                for project in projects {
                    println!(
                        "- **{}** ({}, {} files)",
                        project.name, project.path, project.file_count
                    );
                }
            }
        }
    }

    if !response.additional_context.is_empty() {
        println!();
        print!("{}", response.additional_context);
    }
    println!();
    println!("### Available pgmcp tools");
    println!(
        "Use ToolSearch to load: semantic_search, text_search, grep, read_file, list_projects, project_tree, mandate_context, file_info, index_stats, reindex, search_commits, software_pattern_search, recommend_design_patterns, review_design_patterns"
    );
    println!();
    println!(
        "**Tip:** Use mandate_context to reload effective AGENTS.md/CLAUDE.md/.pgmcp.toml context. Use search_commits for git history. Use semantic_search with project: \"claude\" or project: \"codex\" for past agent sessions/memory."
    );
}
