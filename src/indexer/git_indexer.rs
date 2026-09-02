//! Git history indexer: extracts commit messages, diffs, and blame metadata.
//!
//! Runs as a background cron job for projects with `git.index_history = true`
//! in their `.pgmcp.toml`. Tracks the last-indexed commit SHA per project
//! in `pgmcp_metadata` to enable incremental updates.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use crossbeam_channel::Sender;
use tracing::{debug, error, info};

use crate::config::ProjectOverride;
use crate::db::DbClient;
use crate::embed::pool::{ChunkData, EmbedCommitRequest};
use crate::stats::tracker::StatsTracker;

/// Maximum diff size (in bytes) per commit before we skip the diff and only index the message.
const MAX_DIFF_BYTES: usize = 100_000;

/// Separator between fields in git log --format output.
const FIELD_SEP: &str = "\x1f"; // ASCII Unit Separator
/// Separator between commits in git log output.
const COMMIT_SEP: &str = "\x1e"; // ASCII Record Separator

/// Returns the canonical absolute path of the shared `.git` directory for
/// a project, or `None` if the project isn't a git repo (or `git` is missing
/// from PATH).
///
/// All worktrees of one upstream repo return the same path; the main
/// checkout returns its own `.git`. This is the *primary* worktree-grouping
/// key persisted on `projects.git_common_dir` and used by cross-project
/// analysis queries to skip same-repo pairs (literal worktrees of the same
/// upstream).
///
/// Canonicalization is critical: `git rev-parse --git-common-dir` returns
/// `".git"` (relative) for the main checkout but absolute paths for
/// worktrees. Without canonicalization the main checkout wouldn't match
/// its own worktrees on text equality.
pub fn detect_git_common_dir(project_root: &Path) -> Option<String> {
    if !project_root.join(".git").exists() {
        return None;
    }
    let output = Command::new("git")
        .current_dir(project_root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let raw_path = Path::new(&raw);
    let abs = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        project_root.join(raw_path)
    };
    abs.canonicalize()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Returns the project's root commit SHA(s), sorted and joined with
/// commas — a stable single-column key for "same upstream history".
///
/// Independent clones of the same repo share the same set of root
/// commits even though their `.git` directories are unrelated. Used as
/// a *secondary* same-repo signal alongside [`detect_git_common_dir`]:
/// two projects are considered the same repo when *either* signal
/// matches non-NULL.
///
/// Returns `None` for non-git projects, when `git` is missing, or when
/// the repo has no commits yet.
pub fn detect_git_root_commits(project_root: &Path) -> Option<String> {
    if !project_root.join(".git").exists() {
        return None;
    }
    let output = Command::new("git")
        .current_dir(project_root)
        .args(["rev-list", "--max-parents=0", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut roots: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if roots.is_empty() {
        return None;
    }
    roots.sort();
    Some(roots.join(","))
}

/// Index git history for a project. Only processes commits newer than the last indexed SHA.
pub async fn index_git_history(
    project_root: &Path,
    project_id: i32,
    db: &Arc<dyn DbClient>,
    embed_tx: &Sender<EmbedCommitRequest>,
    stats: &StatsTracker,
) -> Result<(), crate::error::PgmcpError> {
    // Check if the project has a .git/ directory
    if !project_root.join(".git").is_dir() {
        return Ok(());
    }

    // Get last indexed commit
    let last_sha = db.get_git_last_commit(project_id).await.unwrap_or(None);

    // Build git log command
    let format_str = format!(
        "{}%H{}%an{}%aI{}%s{}%b{}",
        COMMIT_SEP, FIELD_SEP, FIELD_SEP, FIELD_SEP, FIELD_SEP, FIELD_SEP
    );

    let mut cmd = Command::new("git");
    cmd.current_dir(project_root)
        .arg("log")
        .arg(format!("--format={}", format_str))
        .arg("--no-merges")
        .arg("--max-count=500"); // Safety limit per run

    if let Some(ref sha) = last_sha {
        cmd.arg(format!("{}..HEAD", sha));
    }

    let output = cmd.output().map_err(|e| {
        crate::error::PgmcpError::Other(format!(
            "Failed to run git log in {}: {}",
            project_root.display(),
            e
        ))
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_unborn_repository_error(&stderr) {
            debug!(
                project = %project_root.display(),
                "Git repository has no commits yet; history indexing is a no-op"
            );
            return Ok(());
        }
        // Classify the git stderr — if it's a permanent fault for this
        // project (e.g. the on-disk `.git/` corrupted in a way that
        // makes git refuse to operate on it), mark the cron job as
        // disabled so the scheduler stops retrying every hour.
        let action = crate::cron::shutdown::classify_git_error(&stderr);
        error!(
            project = %project_root.display(),
            stderr = %stderr,
            action = ?action,
            "git log failed"
        );
        if action == crate::cron::shutdown::CronAction::Disable {
            stats.disable_cron_job(
                "git-history-index",
                format!(
                    "permanent git fault in {}: {}",
                    project_root.display(),
                    stderr.lines().next().unwrap_or("").trim()
                ),
            );
        }
        return Ok(());
    }

    let log_output = String::from_utf8_lossy(&output.stdout);
    let commits = parse_git_log(&log_output);

    if commits.is_empty() {
        debug!(project = %project_root.display(), "No new commits to index");
        return Ok(());
    }

    info!(
        project = %project_root.display(),
        count = commits.len(),
        "Indexing git history"
    );

    let mut newest_sha: Option<String> = None;

    // Phase 3: per-project gate on commit→work-item auto-linkage. Defaults ON
    // when `index_history` is on; an explicit `[git] auto_link_items = false`
    // opts out while still indexing history.
    let auto_link = is_auto_link_items_enabled(project_root);

    for commit in &commits {
        // Track the newest commit (first in output, since git log is reverse chronological)
        if newest_sha.is_none() {
            newest_sha = Some(commit.hash.clone());
        }

        // Get the diff for this commit
        let diff = get_commit_diff(project_root, &commit.hash);

        // Build chunk content: commit message + diff
        let mut chunk_text = format!(
            "commit {}\nAuthor: {}\nDate: {}\n\n{}\n",
            commit.hash, commit.author, commit.date, commit.subject
        );
        if !commit.body.is_empty() {
            chunk_text.push_str(&commit.body);
            chunk_text.push('\n');
        }
        if let Some(ref diff_text) = diff
            && diff_text.len() <= MAX_DIFF_BYTES
        {
            chunk_text.push_str("\n---\n");
            chunk_text.push_str(diff_text);
        }

        // Upsert commit in DB
        let author_date = commit
            .date
            .parse::<DateTime<Utc>>()
            .unwrap_or_else(|_| Utc::now());

        let commit_id = match db
            .upsert_git_commit(
                project_id,
                &commit.hash,
                &commit.author,
                author_date,
                &commit.subject,
                if commit.body.is_empty() {
                    None
                } else {
                    Some(&commit.body)
                },
            )
            .await
        {
            Ok(id) => id,
            Err(e) => {
                error!(hash = %commit.hash, error = %e, "Failed to upsert git commit");
                stats
                    .git_commits_failed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
        };

        // Index files changed in this commit
        if let Err(e) = index_commit_files(db.as_ref(), project_root, commit_id, &commit.hash).await
        {
            debug!(hash = %commit.hash, error = %e, "Failed to index commit files");
        }

        // Phase 3 auto-linkage: scan the commit subject+body for #<public_id> /
        // `fixes <public_id>` references, link each (project-scope-guarded), and
        // run the AGENT-grade auto-transition (at most → verify candidate, never
        // → verified). Best-effort: a failure here never aborts indexing.
        if auto_link {
            auto_link_commit(
                db,
                project_id,
                commit_id,
                &commit.hash,
                &commit.subject,
                &commit.body,
                stats,
            )
            .await;
        }

        // Submit for embedding
        let chunk = ChunkData {
            chunk_index: 0,
            content: chunk_text,
            start_line: 0,
            end_line: 0,
        };

        let request = EmbedCommitRequest {
            commit_id,
            chunks: vec![chunk],
            db: Arc::clone(db),
        };

        if let Err(e) = embed_tx.send(request) {
            error!(hash = %commit.hash, error = %e, "Failed to submit commit for embedding");
            stats
                .git_commits_failed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            stats
                .git_commits_indexed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    // Backfill git_commit_files for any commits that were previously indexed
    // without file change tracking
    backfill_commit_files(db.as_ref(), project_root, project_id).await;

    // Update last indexed commit
    if let Some(sha) = newest_sha
        && let Err(e) = db.set_git_last_commit(project_id, &sha).await
    {
        error!(project_id, error = %e, "Failed to update last indexed commit");
    }

    Ok(())
}

fn is_unborn_repository_error(stderr: &str) -> bool {
    stderr.contains("does not have any commits yet")
}

/// Update blame metadata for a file's chunks.
#[allow(dead_code)]
pub async fn update_blame_metadata(
    project_root: &Path,
    file_path: &Path,
    file_id: i64,
    db: &dyn DbClient,
) -> Result<(), crate::error::PgmcpError> {
    let relative = file_path.strip_prefix(project_root).unwrap_or(file_path);

    let output = Command::new("git")
        .current_dir(project_root)
        .arg("blame")
        .arg("--line-porcelain")
        .arg(relative.to_string_lossy().as_ref())
        .output()
        .map_err(|e| {
            crate::error::PgmcpError::Other(format!(
                "Failed to run git blame on {}: {}",
                file_path.display(),
                e
            ))
        })?;

    if !output.status.success() {
        return Ok(()); // File may not be tracked
    }

    let blame_output = String::from_utf8_lossy(&output.stdout);
    let blame_entries = parse_blame_porcelain(&blame_output);

    for entry in &blame_entries {
        if let Err(e) = db
            .update_blame_for_file(
                file_id,
                &entry.commit_hash,
                &entry.author,
                entry.date,
                entry.start_line,
                entry.end_line,
            )
            .await
        {
            debug!(file_id, error = %e, "Failed to update blame metadata");
        }
    }

    Ok(())
}

/// Check if a project has git history indexing enabled via `.pgmcp.toml`.
pub fn is_git_history_enabled(project_root: &Path) -> bool {
    ProjectOverride::load(project_root)
        .and_then(|o| o.git)
        .map(|g| g.index_history)
        .unwrap_or(false)
}

/// Check if a project has commit→work-item auto-linkage enabled (Phase 3).
/// Defaults to ON when `index_history` is on (see
/// [`crate::config::GitConfig::auto_link_items_enabled`]); an explicit
/// `[git] auto_link_items = false` opts out.
fn is_auto_link_items_enabled(project_root: &Path) -> bool {
    ProjectOverride::load(project_root)
        .and_then(|o| o.git)
        .map(|g| g.auto_link_items_enabled())
        .unwrap_or(false)
}

/// Phase 3 commit→work-item auto-linkage for one commit. Scans the commit
/// subject+body for `#<public_id>` / `fixes <public_id>` references, links each
/// referenced item to this commit (`detected_by='auto_scan'`, idempotent), and
/// runs the AGENT-grade auto-transition.
///
/// TRUST BOUNDARY: every status change here runs as
/// [`crate::tracker::transition::Actor::Agent`] through `set_work_item_status` →
/// `check_transition`. The matrix has **no `Agent` arm into `verified`**, and
/// [`crate::tracker::auto_transition::next_auto_status`] never proposes one — so
/// a commit can advance an item at most to `claimed_done` (a verify candidate),
/// never to `verified`. A closing verb (`fixes`) → `claimed_done`; a bare `#id`
/// → `in_progress`; terminal / in-review / `triage` states → no-op.
///
/// PROJECT SCOPE GUARD: a referenced item is linked only when it belongs to the
/// same project as the commit (`row.project_id == Some(project_id)`) or is
/// workspace-global (`project_id IS NULL`). This stops a commit in repo A from
/// hijacking an identically-named id in repo B.
///
/// Best-effort: any DB error is logged and skipped; `db.pool()` being `None`
/// (a non-PgPool DbClient, e.g. in some tests) silently skips the whole step.
async fn auto_link_commit(
    db: &Arc<dyn DbClient>,
    project_id: i32,
    commit_id: i64,
    commit_hash: &str,
    subject: &str,
    body: &str,
    stats: &StatsTracker,
) {
    let Some(pool) = db.pool() else {
        return; // non-PgPool client — nothing to link against
    };
    let text = format!("{subject}\n{body}");
    let ids = crate::tracker::commit_ref::extract_public_ids(&text);
    if ids.is_empty() {
        return;
    }
    for public_id in &ids {
        let item = match crate::db::queries::get_work_item_by_public_id(pool, public_id).await {
            Ok(Some(row)) => row,
            Ok(None) => continue, // a #token that is not a real work item
            Err(e) => {
                debug!(public_id, error = %e, "auto-link: lookup failed");
                continue;
            }
        };
        // Project-scope guard: same project, or workspace-global (NULL).
        if !(item.project_id == Some(project_id) || item.project_id.is_none()) {
            debug!(
                public_id,
                item_project = ?item.project_id,
                commit_project = project_id,
                "auto-link: skipping cross-project reference"
            );
            continue;
        }

        let is_closing = crate::tracker::commit_ref::is_closing_ref(&text, public_id);
        let primary_boundary = is_closing && item.completion_commit_required;
        // A closing reference supplies the primary completion boundary for at
        // most one leaf. If one commit names multiple closing leaves, the
        // uniqueness guard rejects later primary assignments; retain those as
        // supporting links, but their completion transition remains gated.
        let linked = crate::db::queries::insert_git_link(
            pool,
            item.id,
            item.project_id,
            crate::tracker::git_link::GitLinkType::Commit.as_str(),
            commit_hash,
            Some(commit_id),
            "auto_scan",
            None,
            primary_boundary,
        )
        .await;
        let linked = match linked {
            Err(error)
                if primary_boundary
                    && error
                        .as_database_error()
                        .and_then(|db| db.code())
                        .is_some_and(|code| code == "23505") =>
            {
                crate::db::queries::insert_git_link(
                    pool,
                    item.id,
                    item.project_id,
                    crate::tracker::git_link::GitLinkType::Commit.as_str(),
                    commit_hash,
                    Some(commit_id),
                    "auto_scan",
                    None,
                    false,
                )
                .await
            }
            result => result,
        };
        match linked {
            Ok((_, created)) => {
                if created {
                    stats
                        .git_items_auto_linked
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
            Err(e) => {
                debug!(public_id, error = %e, "auto-link: insert_git_link failed");
                continue;
            }
        }

        // Agent-grade auto-transition (NEVER verified). next_auto_status only
        // proposes Agent-legal, non-judgment targets; set_work_item_status
        // re-checks via check_transition, so a refused/illegal move is a no-op.
        let from = match crate::tracker::status::WorkItemStatus::parse(&item.status) {
            Some(s) => s,
            None => continue,
        };
        let Some(to) = crate::tracker::auto_transition::next_auto_status(from, is_closing) else {
            continue; // no advancement for this state
        };
        let reason = if is_closing {
            "git: closing-verb commit reference"
        } else {
            "git: commit reference"
        };
        if let Err(e) = crate::db::queries::set_work_item_status(
            pool,
            item.id,
            to,
            crate::tracker::transition::Actor::Agent,
            Some("git-indexer"),
            Some(reason),
            None,
            None,
        )
        .await
        {
            // A refused transition (e.g. a concurrent change moved the item) is
            // expected and benign — the link is already recorded.
            debug!(public_id, from = ?from, to = ?to, error = ?e, "auto-link: transition not applied");
        }
    }
}

/// Extract files changed in a commit using `git diff-tree` and store them.
async fn index_commit_files(
    db: &dyn DbClient,
    repo_path: &Path,
    commit_db_id: i64,
    commit_hash: &str,
) -> Result<(), crate::error::PgmcpError> {
    let output = Command::new("git")
        .args([
            "diff-tree",
            "--no-commit-id",
            "--name-status",
            "-r",
            commit_hash,
        ])
        .current_dir(repo_path)
        .output()
        .map_err(|e| {
            crate::error::PgmcpError::Other(format!(
                "Failed to run git diff-tree for {}: {}",
                commit_hash, e
            ))
        })?;

    if !output.status.success() {
        return Ok(());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Format: "M\tsrc/foo.rs" or "R100\told\tnew" (rename with score)
        let parts: Vec<&str> = line.splitn(2, '\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let change_type = parts[0].chars().next().unwrap_or('M');
        let file_path = if change_type == 'R' || change_type == 'C' {
            // For renames/copies, the new path is the second tab-delimited field
            parts[1].split('\t').next_back().unwrap_or(parts[1])
        } else {
            parts[1]
        };

        if let Err(e) = db
            .insert_commit_file(commit_db_id, file_path, change_type)
            .await
        {
            debug!(
                commit_hash,
                file_path,
                error = %e,
                "Failed to insert commit file"
            );
        }
    }

    Ok(())
}

/// Backfill `git_commit_files` for commits that were indexed before file tracking was added.
async fn backfill_commit_files(db: &dyn DbClient, repo_path: &Path, project_id: i32) {
    let missing = match db.get_commits_missing_files(project_id).await {
        Ok(rows) => rows,
        Err(e) => {
            debug!(project_id, error = %e, "Failed to query commits missing files");
            return;
        }
    };

    if missing.is_empty() {
        return;
    }

    info!(
        project_id,
        count = missing.len(),
        "Backfilling git_commit_files for previously indexed commits"
    );

    for (commit_db_id, commit_hash) in &missing {
        if let Err(e) = index_commit_files(db, repo_path, *commit_db_id, commit_hash).await {
            debug!(commit_hash, error = %e, "Failed to backfill commit files");
        }
    }
}

// ============================================================================
// Internal helpers
// ============================================================================

#[derive(Debug)]
struct ParsedCommit {
    hash: String,
    author: String,
    date: String,
    subject: String,
    body: String,
}

fn parse_git_log(output: &str) -> Vec<ParsedCommit> {
    let mut commits = Vec::new();

    for record in output.split(COMMIT_SEP) {
        let record = record.trim();
        if record.is_empty() {
            continue;
        }

        let fields: Vec<&str> = record.split(FIELD_SEP).collect();
        if fields.len() < 5 {
            continue;
        }

        commits.push(ParsedCommit {
            hash: fields[0].trim().to_string(),
            author: fields[1].trim().to_string(),
            date: fields[2].trim().to_string(),
            subject: fields[3].trim().to_string(),
            body: fields[4].trim().to_string(),
        });
    }

    commits
}

fn get_commit_diff(project_root: &Path, sha: &str) -> Option<String> {
    let output = Command::new("git")
        .current_dir(project_root)
        .arg("show")
        .arg(sha)
        .arg("--format=")
        .arg("-p")
        .arg("--diff-filter=AMCR") // Added, Modified, Copied, Renamed (skip deleted)
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let diff = String::from_utf8_lossy(&output.stdout).into_owned();
    if diff.trim().is_empty() {
        None
    } else {
        Some(diff)
    }
}

#[derive(Debug)]
struct BlameEntry {
    commit_hash: String,
    author: String,
    date: DateTime<Utc>,
    start_line: i32,
    end_line: i32,
}

fn parse_blame_porcelain(output: &str) -> Vec<BlameEntry> {
    let mut entries = Vec::new();
    let mut current_hash = String::new();
    let mut current_author = String::new();
    let mut current_timestamp: i64 = 0;
    let mut current_line: i32 = 0;
    let mut current_num_lines: i32 = 1;

    for line in output.lines() {
        if line.len() >= 40 && line.chars().take(40).all(|c| c.is_ascii_hexdigit()) {
            // Commit line: <hash> <orig-line> <final-line> [<num-lines>]
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                current_hash = parts[0].to_string();
                current_line = parts[2].parse().unwrap_or(0);
                current_num_lines = if parts.len() >= 4 {
                    parts[3].parse().unwrap_or(1)
                } else {
                    1
                };
            }
        } else if let Some(author) = line.strip_prefix("author ") {
            current_author = author.to_string();
        } else if let Some(ts) = line.strip_prefix("author-time ") {
            current_timestamp = ts.parse().unwrap_or(0);
        } else if line.starts_with('\t') {
            // Content line — this marks the end of a blame block
            if !current_hash.is_empty() && current_line > 0 {
                let date = DateTime::from_timestamp(current_timestamp, 0).unwrap_or_else(Utc::now);
                entries.push(BlameEntry {
                    commit_hash: current_hash.clone(),
                    author: current_author.clone(),
                    date,
                    start_line: current_line,
                    end_line: current_line + current_num_lines - 1,
                });
            }
        }
    }

    // Merge consecutive entries with the same commit
    entries.sort_by_key(|e| e.start_line);
    let mut merged: Vec<BlameEntry> = Vec::new();
    for entry in entries {
        if let Some(last) = merged.last_mut()
            && last.commit_hash == entry.commit_hash
            && last.end_line + 1 >= entry.start_line
        {
            last.end_line = last.end_line.max(entry.end_line);
            continue;
        }
        merged.push(entry);
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_git_log() {
        let output = format!(
            "{sep}abc123{fs}Alice{fs}2024-01-15T10:00:00+00:00{fs}Fix bug{fs}Detailed body{fs}",
            sep = COMMIT_SEP,
            fs = FIELD_SEP,
        );
        let commits = parse_git_log(&output);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].hash, "abc123");
        assert_eq!(commits[0].author, "Alice");
        assert_eq!(commits[0].subject, "Fix bug");
        assert_eq!(commits[0].body, "Detailed body");
    }

    #[test]
    fn test_parse_git_log_empty() {
        assert!(parse_git_log("").is_empty());
        assert!(parse_git_log("  \n  ").is_empty());
    }

    #[test]
    fn unborn_repository_is_an_expected_noop() {
        assert!(is_unborn_repository_error(
            "fatal: your current branch 'master' does not have any commits yet"
        ));
        assert!(!is_unborn_repository_error("fatal: bad object HEAD"));
    }

    #[test]
    fn test_parse_git_log_multiple() {
        let output = format!(
            "{sep}aaa{fs}Alice{fs}2024-01-01{fs}First{fs}{fs}\
             {sep}bbb{fs}Bob{fs}2024-01-02{fs}Second{fs}body{fs}",
            sep = COMMIT_SEP,
            fs = FIELD_SEP,
        );
        let commits = parse_git_log(&output);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].hash, "aaa");
        assert_eq!(commits[1].hash, "bbb");
    }

    #[test]
    fn test_parse_blame_porcelain() {
        let blame = "\
abc123def4567890123456789012345678901234 1 1 3\n\
author Alice\n\
author-mail <alice@example.com>\n\
author-time 1700000000\n\
author-tz +0000\n\
committer Alice\n\
committer-mail <alice@example.com>\n\
committer-time 1700000000\n\
committer-tz +0000\n\
summary Fix something\n\
filename src/main.rs\n\
\tlet x = 1;\n\
abc123def4567890123456789012345678901234 1 2\n\
author Alice\n\
author-time 1700000000\n\
\tlet y = 2;\n";

        let entries = parse_blame_porcelain(blame);
        // Should merge into one entry since same commit and consecutive lines
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].start_line, 1);
        assert!(entries[0].end_line >= 2);
        assert_eq!(entries[0].author, "Alice");
    }

    #[test]
    fn test_is_git_history_enabled_default() {
        // Non-existent path should return false
        assert!(!is_git_history_enabled(Path::new("/nonexistent")));
    }
}
