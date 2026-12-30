//! Git log walking and commit parsing for evolution metrics.
//!
//! Extracts per-commit records from a repository using `git2` —
//! no shell-out to `git`. Designed for efficient sequential walking
//! with early cutoff by date.

use crate::analysis::git_diff::{open_repository, resolve_workdir_and_subprefix};
use crate::analysis::scanner::common::normalize_path;
use git2::{ErrorCode, Oid, Repository, Sort};
use std::collections::HashSet;
use std::path::Path;

/// Maximum files per commit to consider (skip mega-merges that add noise).
const MAX_FILES_PER_COMMIT: usize = 50;

/// What to tell the user about the history of a shallow clone.
pub(crate) const SHALLOW_NOTICE: &str =
    "this is a shallow clone: changes before its oldest commit are missing";

// ── Public types ──

/// Per-commit record: which files changed, who authored it, when.
pub(crate) struct CommitRecord {
    pub author: String,
    pub epoch: i64,
    pub files: Vec<CommitFile>,
}

pub(crate) struct CommitFile {
    pub path: String,
    pub added: u32,
    pub removed: u32,
}

// ── Public API ──

/// Walk the git log from HEAD back `lookback_days` days, collecting per-commit records.
///
/// Skips merge commits and mega-commits (> 50 files). Returns records in
/// reverse chronological order, and none for a repository without commits.
pub(crate) fn walk_git_log(root: &Path, lookback_days: u32) -> Result<Vec<CommitRecord>, String> {
    let repo = open_repository(root)?;
    let (Some(_), prefix) = resolve_workdir_and_subprefix(&repo, root) else {
        return Err("Bare repository — no working directory".to_string());
    };

    let cutoff = epoch_now() - (lookback_days as i64 * 86400);

    let head = match repo.head().and_then(|head| head.peel_to_commit()) {
        Ok(commit) => commit.id(),
        Err(e) if e.code() == ErrorCode::UnbornBranch => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read the checked-out commit: {e}")),
    };
    walk_history(&repo, head, cutoff, &prefix)
}

/// Like `walk_git_log`, from the commit `start` back to the time `cutoff` (Unix seconds).
/// `prefix` is the scanned directory within the repository, or empty.
pub(crate) fn walk_history(
    repo: &Repository,
    start: Oid,
    cutoff: i64,
    prefix: &str,
) -> Result<Vec<CommitRecord>, String> {
    let mut revwalk = repo.revwalk().map_err(|e| format!("Revwalk failed: {e}"))?;
    revwalk.set_sorting(Sort::TIME).map_err(|e| format!("Sort failed: {e}"))?;
    revwalk.push(start).map_err(|e| format!("Cannot walk from {start}: {e}"))?;

    let (records, skip_counts) = collect_commits(repo, revwalk, cutoff, prefix);

    let total_skipped = skip_counts.oid + skip_counts.commit + skip_counts.parse;
    if total_skipped > 0 {
        // Merge commits are among them, so this is no reason to warn.
        crate::debug_log!(
            "[evolution] walked {} commits, skipped {} (oid_err={}, commit_err={}, unparseable={})",
            records.len() + total_skipped as usize, total_skipped,
            skip_counts.oid, skip_counts.commit, skip_counts.parse
        );
    }

    Ok(records)
}

/// Counts of skipped commits by reason.
struct SkipCounts {
    oid: u32,
    commit: u32,
    parse: u32,
}

/// Walk the revwalk iterator, collecting commit records and counting skips.
fn collect_commits(
    repo: &Repository,
    revwalk: git2::Revwalk<'_>,
    cutoff: i64,
    prefix: &str,
) -> (Vec<CommitRecord>, SkipCounts) {
    let mut records = Vec::new();
    let mut skips = SkipCounts { oid: 0, commit: 0, parse: 0 };
    let boundary = shallow_boundary(repo);

    for oid_result in revwalk {
        let oid = match oid_result {
            Ok(o) => o,
            Err(_) => { skips.oid += 1; continue; }
        };
        let commit = match repo.find_commit(oid) {
            Ok(c) => c,
            Err(_) => { skips.commit += 1; continue; }
        };
        if commit.time().seconds() < cutoff {
            break;
        }
        if boundary.contains(&oid) {
            skips.parse += 1;
            continue;
        }
        match parse_commit(repo, &commit, prefix) {
            Some(record) => records.push(record),
            None => { skips.parse += 1; }
        }
    }

    (records, skips)
}

// ── Internal helpers ──

pub(crate) fn epoch_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The oldest commits of a shallow clone. libgit2 shows them without a parent, like a
/// first commit, so a diff would take every file for a change.
fn shallow_boundary(repo: &Repository) -> HashSet<Oid> {
    std::fs::read_to_string(repo.commondir().join("shallow"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| Oid::from_str(line.trim()).ok())
        .collect()
}

/// Parse a single commit into a CommitRecord, returning None for merge commits,
/// mega-commits, commits whose parent is missing, or commits that produce no relevant files.
fn parse_commit(
    repo: &Repository,
    commit: &git2::Commit<'_>,
    prefix: &str,
) -> Option<CommitRecord> {
    // Skip merge commits — they double-count changes.
    if commit.parent_count() > 1 {
        return None;
    }

    let author = commit.author().name().unwrap_or("unknown").to_string();
    let tree = match commit.tree() {
        Ok(t) => t,
        Err(e) => {
            crate::debug_log!("[evolution] commit {}: tree() failed: {}", commit.id(), e);
            return None;
        }
    };
    // Only a first commit adds all its files; a parent that cannot be read is no reason to.
    let parent_tree = match commit.parent_count() {
        0 => None,
        _ => Some(commit.parent(0).and_then(|parent| parent.tree()).ok()?),
    };
    let diff = match repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None) {
        Ok(d) => d,
        Err(e) => {
            crate::debug_log!("[evolution] commit {}: diff failed: {}", commit.id(), e);
            return None;
        }
    };

    let num_deltas = diff.deltas().len();
    if num_deltas > MAX_FILES_PER_COMMIT {
        return None;
    }

    let files = collect_diff_files(&diff, prefix);
    if files.is_empty() {
        return None;
    }

    Some(CommitRecord {
        author,
        epoch: commit.time().seconds(),
        files,
    })
}

/// Collect changed files from a diff, filtering to the scan root prefix.
fn collect_diff_files(diff: &git2::Diff<'_>, prefix: &str) -> Vec<CommitFile> {
    let mut files = Vec::new();
    for (i, delta) in diff.deltas().enumerate() {
        let path = delta
            .new_file()
            .path()
            .or_else(|| delta.old_file().path())
            .map(|p| normalize_path(p.to_string_lossy()));
        let path = match path {
            Some(p) => p,
            None => continue,
        };
        let rel_path = if prefix.is_empty() {
            path
        } else if let Some(stripped) = path.strip_prefix(&format!("{prefix}/")) {
            stripped.to_string()
        } else {
            continue;
        };
        let (added, removed) = get_patch_stats(diff, i);
        files.push(CommitFile { path: rel_path, added, removed });
    }
    files
}

/// Extract added/removed line counts from a diff patch for a specific delta index.
/// Both are 0 if a partial clone lacks the file contents.
fn get_patch_stats(diff: &git2::Diff, delta_idx: usize) -> (u32, u32) {
    let mut added = 0u32;
    let mut removed = 0u32;

    if let Ok(Some(patch)) = git2::Patch::from_diff(diff, delta_idx) {
        let (_, a, r) = patch.line_stats().unwrap_or((0, 0, 0));
        added = a as u32;
        removed = r as u32;
    }

    (added, removed)
}
