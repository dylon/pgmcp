//! Adapter: expose the Pi coding agent as an A2A peer (Crucible E2).

#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::generic_subprocess::GenericSubprocessAdapter;

#[derive(Clone)]
pub struct PiAdapter {
    pub inner: GenericSubprocessAdapter,
}

impl PiAdapter {
    /// Build a single-shot, MCP-free Pi leaf pinned to one provider/model.
    ///
    /// Pi core has no MCP, but extensions can add it. The resource-discovery
    /// switches and `--no-tools` therefore run an extension-free, stateless
    /// reasoning leaf that cannot reconnect to pgmcp or mutate the workspace.
    /// The executable is fingerprinted before use because several unrelated
    /// programs are also distributed under the command name `pi`.
    pub async fn new(
        executable: Option<PathBuf>,
        provider: Option<String>,
        model: Option<String>,
    ) -> Result<Self, String> {
        let executable = resolve_executable(executable).await?;
        let args = leaf_args(provider, model);
        Ok(Self {
            inner: GenericSubprocessAdapter::new(executable.to_string_lossy(), args),
        })
    }

    /// Full argv override (with a `{{message}}` placeholder) for a previously
    /// validated executable.
    pub fn with_args(executable: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            inner: GenericSubprocessAdapter::new(executable, args),
        }
    }

    pub async fn execute(&self, message: &str) -> Result<String, String> {
        self.inner.execute(message).await
    }
}

fn leaf_args(provider: Option<String>, model: Option<String>) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--no-session".to_string(),
        "--no-tools".to_string(),
        "--no-extensions".to_string(),
        "--no-skills".to_string(),
        "--no-prompt-templates".to_string(),
        "--no-themes".to_string(),
        "--no-context-files".to_string(),
        "--no-approve".to_string(),
    ];
    if let Some(provider) = provider {
        args.push("--provider".to_string());
        args.push(provider);
    }
    if let Some(model) = model {
        args.push("--model".to_string());
        args.push(model);
    }
    args.push("{{message}}".to_string());
    args
}

const REQUIRED_HELP_MARKERS: &[&str] = &[
    "--provider",
    "--model",
    "--no-session",
    "--no-tools",
    "--no-extensions",
];

pub(crate) fn is_coding_agent_help(help: &str) -> bool {
    REQUIRED_HELP_MARKERS
        .iter()
        .all(|marker| help.contains(marker))
}

async fn probe(executable: &Path) -> Result<(), String> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(executable)
            .arg("--help")
            .output(),
    )
    .await
    .map_err(|_| format!("timed out probing Pi executable '{}'", executable.display()))?
    .map_err(|error| format!("cannot execute '{}': {error}", executable.display()))?;
    let mut help = String::from_utf8_lossy(&output.stdout).into_owned();
    help.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() || !is_coding_agent_help(&help) {
        return Err(format!(
            "'{}' is not the Pi coding agent (required CLI markers: {}); set --pi-executable, \
             [a2a].pi_executable, or PGMCP_PI_EXECUTABLE to the @earendil-works/pi-coding-agent binary",
            executable.display(),
            REQUIRED_HELP_MARKERS.join(", ")
        ));
    }
    Ok(())
}

async fn validate_candidate(path: PathBuf) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!(
            "Pi executable path '{}' must be absolute",
            path.display()
        ));
    }
    let canonical = std::fs::canonicalize(&path)
        .map_err(|error| format!("cannot resolve Pi executable '{}': {error}", path.display()))?;
    probe(&canonical).await?;
    Ok(canonical)
}

async fn resolve_executable(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        return validate_candidate(path).await;
    }
    if let Some(path) = std::env::var_os("PGMCP_PI_EXECUTABLE") {
        return validate_candidate(PathBuf::from(path)).await;
    }

    let mut candidates = Vec::new();
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/bin/pi"));
    }
    if let Ok(found) = which::which_all("pi") {
        candidates.extend(found);
    }
    let mut seen = HashSet::new();
    let mut failures = Vec::new();
    for candidate in candidates {
        if !seen.insert(candidate.clone()) || !candidate.is_file() {
            continue;
        }
        match validate_candidate(candidate).await {
            Ok(canonical) => return Ok(canonical),
            Err(error) => failures.push(error),
        }
    }
    let inspected = if failures.is_empty() {
        "no executable named 'pi' was found".to_string()
    } else {
        failures.join("; ")
    };
    Err(format!(
        "Pi coding agent is unavailable: {inspected}. Install it with \
         `npm install -g --ignore-scripts @earendil-works/pi-coding-agent`, then configure its absolute path"
    ))
}

#[cfg(test)]
mod tests {
    use super::{is_coding_agent_help, leaf_args};

    #[test]
    fn coding_agent_signature_requires_all_safety_flags() {
        let coding = "--provider <name> --model <id> --no-session --no-tools --no-extensions";
        assert!(is_coding_agent_help(coding));
        assert!(!is_coding_agent_help(
            "Usage: pi [digits] [-d] [-m] [--help]"
        ));
        assert!(!is_coding_agent_help(
            "--provider <name> --model <id> --no-session --no-tools"
        ));
    }

    #[test]
    fn a2a_leaf_argv_is_ephemeral_tool_free_and_resource_free() {
        let args = leaf_args(Some("provider-a".into()), Some("model-b".into()));
        for required in [
            "-p",
            "--no-session",
            "--no-tools",
            "--no-extensions",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--no-approve",
        ] {
            assert!(args.iter().any(|arg| arg == required), "missing {required}");
        }
        assert_eq!(args.last().map(String::as_str), Some("{{message}}"));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--provider", "provider-a"])
        );
        assert!(args.windows(2).any(|pair| pair == ["--model", "model-b"]));
    }
}
