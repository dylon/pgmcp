//! Bounded compiler-expansion sidecar for trusted Rust analysis.
//!
//! rust-analyzer's SCIP index gives pgmcp exact identities and source
//! provenance for macro-emitted symbols, but it intentionally does not carry
//! expanded field types. `cargo-expand` supplies that missing compiler view.
//! The expanded text is ephemeral evidence only: every emitted fact is mapped
//! back to a source symbol and generator before persistence.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::config::RustAnalysisProfile;

#[derive(Debug, Clone)]
pub struct ExpandedUnit {
    pub package: String,
    pub target: String,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct ExpansionOutput {
    pub units: Vec<ExpandedUnit>,
    pub tool_version: String,
}

#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<MetadataPackage>,
    workspace_members: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct MetadataPackage {
    id: String,
    name: String,
    #[serde(default)]
    features: HashMap<String, serde_json::Value>,
    targets: Vec<MetadataTarget>,
}

#[derive(Debug, Deserialize)]
struct MetadataTarget {
    name: String,
    kind: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TargetSelector {
    Lib,
    Bin(String),
    Example(String),
    Test(String),
    Bench(String),
}

impl TargetSelector {
    fn label(&self) -> String {
        match self {
            Self::Lib => "lib".to_string(),
            Self::Bin(name) => format!("bin:{name}"),
            Self::Example(name) => format!("example:{name}"),
            Self::Test(name) => format!("test:{name}"),
            Self::Bench(name) => format!("bench:{name}"),
        }
    }

    fn append_args(&self, command: &mut tokio::process::Command) {
        match self {
            Self::Lib => {
                command.arg("--lib").arg("--tests");
            }
            Self::Bin(name) => {
                command.arg("--bin").arg(name).arg("--tests");
            }
            Self::Example(name) => {
                command.arg("--example").arg(name);
            }
            Self::Test(name) => {
                command.arg("--test").arg(name);
            }
            Self::Bench(name) => {
                command.arg("--bench").arg(name);
            }
        }
    }
}

#[derive(Debug)]
struct Captured {
    retained: Vec<u8>,
    total: usize,
}

async fn drain_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    retain_limit: usize,
) -> Result<Captured, String> {
    let mut retained = Vec::with_capacity(retain_limit.min(64 * 1024));
    let mut total = 0_usize;
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .await
            .map_err(|error| format!("read compiler-expansion stream: {error}"))?;
        if read == 0 {
            return Ok(Captured { retained, total });
        }
        total = total.saturating_add(read);
        let remaining = retain_limit.saturating_sub(retained.len());
        retained.extend_from_slice(&buffer[..read.min(remaining)]);
    }
}

async fn run_bounded(
    mut command: tokio::process::Command,
    label: &str,
    timeout: Duration,
    stdout_limit: usize,
    cancel: &AtomicBool,
) -> Result<Captured, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("start {label}: {error}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("capture {label} stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("capture {label} stderr"))?;
    let diagnostic_limit = stdout_limit.min(1024 * 1024);
    let execution = async {
        tokio::try_join!(
            async {
                child
                    .wait()
                    .await
                    .map_err(|error| format!("wait for {label}: {error}"))
            },
            drain_bounded(stdout, stdout_limit),
            drain_bounded(stderr, diagnostic_limit),
        )
    };
    tokio::pin!(execution);
    let (status, stdout, stderr) = tokio::time::timeout(timeout, async {
        loop {
            tokio::select! {
                output = &mut execution => return output,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    if cancel.load(Ordering::Acquire) {
                        return Err(format!("{label} cancelled"));
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| format!("{label} timed out after {}s", timeout.as_secs()))??;
    if !status.success() {
        return Err(format!(
            "{label} failed: {}",
            String::from_utf8_lossy(&stderr.retained)
        ));
    }
    if stdout.total > stdout_limit {
        return Err(format!(
            "{label} produced {} stdout bytes, above the remaining {} byte analysis limit",
            stdout.total, stdout_limit
        ));
    }
    Ok(stdout)
}

fn remaining(deadline: Instant, label: &str) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| format!("trusted Rust expansion timed out before {label}"))
}

fn selectors(targets: &[MetadataTarget]) -> BTreeSet<TargetSelector> {
    let mut out = BTreeSet::new();
    for target in targets {
        for kind in &target.kind {
            match kind.as_str() {
                "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro" => {
                    out.insert(TargetSelector::Lib);
                }
                "bin" => {
                    out.insert(TargetSelector::Bin(target.name.clone()));
                }
                "example" => {
                    out.insert(TargetSelector::Example(target.name.clone()));
                }
                "test" => {
                    out.insert(TargetSelector::Test(target.name.clone()));
                }
                "bench" => {
                    out.insert(TargetSelector::Bench(target.name.clone()));
                }
                _ => {}
            }
        }
    }
    out
}

fn package_features(package: &MetadataPackage, profile: &RustAnalysisProfile) -> Vec<String> {
    profile
        .features
        .iter()
        .filter_map(|feature| {
            let (prefix, leaf) = feature
                .split_once('/')
                .map_or((None, feature.as_str()), |(prefix, leaf)| {
                    (Some(prefix), leaf)
                });
            if prefix.is_some_and(|prefix| prefix != package.name) {
                None
            } else if package.features.contains_key(leaf) {
                Some(leaf.to_string())
            } else {
                None
            }
        })
        .collect()
}

fn cargo_expand_command(binary: &str) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    // Cargo invokes external subcommands as `cargo-expand expand ...`. When
    // pgmcp launches the configured executable directly, it must supply that
    // argv[1] itself; otherwise cargo-expand only accepts its top-level
    // `cargo <COMMAND>` grammar and rejects expansion flags such as `--ugly`.
    command.arg("expand");
    command
}

pub async fn run_cargo_expand(
    cargo_binary: &str,
    cargo_expand_binary: &str,
    project_root: &Path,
    profile: &RustAnalysisProfile,
    timeout: Duration,
    max_output_bytes: usize,
    cancel: &AtomicBool,
) -> Result<ExpansionOutput, String> {
    let manifest = project_root.join("Cargo.toml");
    if !manifest.is_file() {
        return Err(format!(
            "trusted Rust expansion requires {}",
            manifest.display()
        ));
    }
    let deadline = Instant::now() + timeout;
    let target_dir = tempfile::Builder::new()
        .prefix("pgmcp-cargo-expand-")
        .tempdir()
        .map_err(|error| format!("create cargo-expand target directory: {error}"))?;
    let mut version_command = tokio::process::Command::new(cargo_expand_binary);
    version_command.arg("--version");
    let version = run_bounded(
        version_command,
        "cargo-expand --version",
        remaining(deadline, "cargo-expand --version")?,
        16 * 1024,
        cancel,
    )
    .await?;
    let tool_version = String::from_utf8(version.retained)
        .map_err(|error| format!("cargo-expand --version emitted non-UTF-8 text: {error}"))?
        .trim()
        .to_string();
    let mut metadata_command = tokio::process::Command::new(cargo_binary);
    metadata_command
        .arg("metadata")
        .arg("--format-version=1")
        .arg("--no-deps")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--offline")
        .arg("--locked");
    let metadata_output = run_bounded(
        metadata_command,
        "cargo metadata",
        remaining(deadline, "cargo metadata")?,
        max_output_bytes,
        cancel,
    )
    .await?;
    let metadata: Metadata = serde_json::from_slice(&metadata_output.retained)
        .map_err(|error| format!("decode cargo metadata: {error}"))?;
    let workspace_members = metadata
        .workspace_members
        .into_iter()
        .collect::<BTreeSet<_>>();
    let packages = metadata
        .packages
        .into_iter()
        .filter(|package| workspace_members.contains(&package.id))
        .collect::<Vec<_>>();
    if packages.is_empty() {
        return Err("cargo metadata returned no workspace packages".to_string());
    }

    let mut remaining_output = max_output_bytes;
    let mut units = Vec::new();
    for package in &packages {
        for selector in selectors(&package.targets) {
            if cancel.load(Ordering::Acquire) {
                return Err("cargo-expand cancelled".to_string());
            }
            let label = format!("cargo-expand {} {}", package.name, selector.label());
            let mut command = cargo_expand_command(cargo_expand_binary);
            command
                .arg("--ugly")
                .arg("--color")
                .arg("never")
                .arg("--manifest-path")
                .arg(&manifest)
                .arg("--offline")
                .arg("--locked")
                .arg("--target-dir")
                .arg(target_dir.path())
                .arg("-p")
                .arg(&package.name);
            selector.append_args(&mut command);
            if profile.all_features {
                command.arg("--all-features");
            } else {
                let features = package_features(package, profile);
                if !features.is_empty() {
                    command.arg("--features").arg(features.join(","));
                }
            }
            if profile.no_default_features {
                command.arg("--no-default-features");
            }
            if let Some(target) = &profile.target {
                command.arg("--target").arg(target);
            }
            if !profile.cfgs.is_empty() {
                let inherited = std::env::var("RUSTFLAGS").unwrap_or_default();
                let cfgs = profile
                    .cfgs
                    .iter()
                    .map(|cfg| format!("--cfg {cfg}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                command.env(
                    "RUSTFLAGS",
                    [inherited.as_str(), cfgs.as_str()]
                        .into_iter()
                        .filter(|value| !value.is_empty())
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
            let output = run_bounded(
                command,
                &label,
                remaining(deadline, &label)?,
                remaining_output,
                cancel,
            )
            .await?;
            remaining_output = remaining_output.saturating_sub(output.total);
            let source = String::from_utf8(output.retained)
                .map_err(|error| format!("{label} emitted non-UTF-8 source: {error}"))?;
            units.push(ExpandedUnit {
                package: package.name.clone(),
                target: selector.label(),
                source,
            });
        }
    }
    Ok(ExpansionOutput {
        units,
        tool_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_cargo_expand_invocation_supplies_subcommand() {
        let command = cargo_expand_command("cargo-expand");
        assert_eq!(
            command
                .as_std()
                .get_args()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["expand"]
        );
    }

    #[test]
    fn target_selection_is_complete_and_deduplicated() {
        let targets = vec![
            MetadataTarget {
                name: "crate".to_string(),
                kind: vec!["lib".to_string(), "rlib".to_string()],
            },
            MetadataTarget {
                name: "tool".to_string(),
                kind: vec!["bin".to_string()],
            },
            MetadataTarget {
                name: "integration".to_string(),
                kind: vec!["test".to_string()],
            },
        ];
        assert_eq!(
            selectors(&targets),
            BTreeSet::from([
                TargetSelector::Lib,
                TargetSelector::Bin("tool".to_string()),
                TargetSelector::Test("integration".to_string())
            ])
        );
    }

    #[test]
    fn feature_selection_is_scoped_to_each_package() {
        let package = MetadataPackage {
            id: "id".to_string(),
            name: "core".to_string(),
            features: HashMap::from([
                ("serde".to_string(), serde_json::json!([])),
                ("consensus".to_string(), serde_json::json!([])),
            ]),
            targets: Vec::new(),
        };
        let profile = RustAnalysisProfile {
            name: "selected".to_string(),
            features: vec![
                "serde".to_string(),
                "other/feature".to_string(),
                "core/consensus".to_string(),
            ],
            all_features: false,
            no_default_features: false,
            target: None,
            cfgs: Vec::new(),
        };
        assert_eq!(package_features(&package, &profile), ["serde", "consensus"]);
    }
}
