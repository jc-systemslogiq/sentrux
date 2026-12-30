//! Read-only git plumbing shared by `compare`, `review` and the history metrics:
//! opening a repository, finding the scanned directory in it, and listing the files
//! that differ between two versions. Paths are relative to the scanned directory.

use crate::analysis::scanner::common::normalize_path;
use git2::{Delta, Diff, DiffFindOptions, DiffOptions, ObjectType, Repository, Tree};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Once;

/// How a file differs between two versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
}

/// One file that differs between two versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileChange {
    /// Path in the new version, or in the old one for a deleted file.
    pub path: String,
    pub status: ChangeStatus,
    /// Path in the old version of a renamed file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
}

/// Two versions to diff; without a `head` tree, the working tree is the new version.
pub(crate) struct DiffInput<'a> {
    pub repo: &'a Repository,
    pub base: &'a Tree<'a>,
    pub head: Option<&'a Tree<'a>>,
    /// Directory in the repository that the result is limited to; empty for all.
    pub subprefix: &'a str,
    /// Leave untracked files of the working tree out.
    pub tracked_only: bool,
}

impl DiffInput<'_> {
    /// Every changed file, with git's rename detection, sorted by path.
    pub fn changed_files(&self) -> Result<Vec<FileChange>, String> {
        let mut diff = self.diff()?;
        let mut find_opts = DiffFindOptions::new();
        find_opts.renames(true).rename_limit(2000);
        if self.head.is_none() && !self.tracked_only {
            find_opts.for_untracked(true);
        }
        diff.find_similar(Some(&mut find_opts))
            .map_err(|e| format!("git rename detection failed: {e}"))?;

        let mut changes: BTreeMap<String, FileChange> = BTreeMap::new();
        for change in diff.deltas().filter_map(|d| self.file_change(&d)) {
            changes
                .entry(change.path.clone())
                // A file that became a symbolic link is one deletion and one addition.
                .and_modify(|known| known.status = ChangeStatus::Modified)
                .or_insert(change);
        }
        Ok(changes.into_values().collect())
    }

    /// Every changed path, a renamed file with both its paths. Reads no file contents
    /// from the object store, so it also works in a partial clone.
    pub fn touched_paths(&self) -> Result<BTreeSet<String>, String> {
        let diff = self.diff()?;
        let paths = diff
            .deltas()
            .flat_map(|d| [self.relative(d.old_file().path()), self.relative(d.new_file().path())])
            .flatten()
            .collect();
        Ok(paths)
    }

    fn diff(&self) -> Result<Diff<'_>, String> {
        let mut options = DiffOptions::new();
        if !self.subprefix.is_empty() {
            options.pathspec(self.subprefix).disable_pathspec_match(true);
        }
        if self.head.is_some() {
            return self
                .repo
                .diff_tree_to_tree(Some(self.base), self.head, Some(&mut options))
                .map_err(|e| format!("git diff failed: {e}"));
        }
        if !self.tracked_only {
            options
                .include_untracked(true)
                .recurse_untracked_dirs(true)
                .show_untracked_content(true);
        }
        self.repo
            .diff_tree_to_workdir_with_index(Some(self.base), Some(&mut options))
            .map_err(|e| format!("git diff against working tree failed: {e}"))
    }

    fn file_change(&self, delta: &git2::DiffDelta<'_>) -> Option<FileChange> {
        let old = self.relative(delta.old_file().path());
        let new = self.relative(delta.new_file().path());
        let (path, status, old_path) = match delta.status() {
            Delta::Added | Delta::Untracked | Delta::Copied => (new?, ChangeStatus::Added, None),
            Delta::Deleted => (old?, ChangeStatus::Deleted, None),
            Delta::Renamed => (new?, ChangeStatus::Renamed, Some(old?)),
            Delta::Modified | Delta::Typechange | Delta::Conflicted => {
                (new.or(old)?, ChangeStatus::Modified, None)
            }
            _ => return None,
        };
        Some(FileChange { path, status, old_path })
    }

    fn relative(&self, path: Option<&Path>) -> Option<String> {
        let path = normalize_path(path?.to_string_lossy());
        if self.subprefix.is_empty() {
            return Some(path);
        }
        let rest = path.strip_prefix(self.subprefix.trim_end_matches('/'))?;
        rest.strip_prefix('/').map(String::from)
    }
}

/// The renames among `changes`, from the old path to the new one.
pub(crate) fn rename_map(changes: &[FileChange]) -> BTreeMap<String, String> {
    changes
        .iter()
        .filter_map(|c| c.old_path.clone().map(|old| (old, c.path.clone())))
        .collect()
}

/// Open the repository that contains `path`, also if it is a partial clone.
pub(crate) fn open_repository(path: &Path) -> Result<Repository, String> {
    allow_partial_clones();
    Repository::discover(path)
        .map_err(|e| format!("not a git repository at {}: {e}", path.display()))
}

/// libgit2 refuses to open a repository with an extension that it does not know,
/// and a partial clone sets `extensions.partialclone`.
pub(crate) fn allow_partial_clones() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: this changes a libgit2 global; `Once` runs it a single time,
        // before `open_repository` opens a repository. On an error the repository
        // reports the unsupported extension.
        let _ = unsafe { git2::opts::set_extensions(&["partialclone"]) };
    });
}

/// A native relative path as git writes it: `/` between the parts and none around them.
/// Only the separator is replaced: on Unix, a `\` is part of a name.
fn git_path(native: &str, separator: char) -> String {
    native.replace(separator, "/").trim_matches('/').to_string()
}

/// The directory to scan, if the repository has a working tree, and its path
/// within the repository.
pub(crate) fn resolve_workdir_and_subprefix(
    repo: &Repository,
    scan_path: &Path,
) -> (Option<PathBuf>, String) {
    let Some(workdir) = repo.workdir() else {
        return (None, String::new());
    };
    let workdir_canon = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let scan_canon = scan_path
        .canonicalize()
        .unwrap_or_else(|_| scan_path.to_path_buf());
    let subprefix = match scan_canon.strip_prefix(&workdir_canon) {
        Ok(rel) => git_path(&rel.to_string_lossy(), std::path::MAIN_SEPARATOR),
        Err(_) => String::new(),
    };
    (Some(scan_canon), subprefix)
}

pub(crate) fn subtree_at_prefix<'repo>(
    repo: &'repo Repository,
    full_tree: &Tree<'repo>,
    subprefix: &str,
    ref_name: &str,
) -> Result<Tree<'repo>, String> {
    if subprefix.is_empty() {
        return repo
            .find_tree(full_tree.id())
            .map_err(|e| format!("failed to read tree for '{ref_name}': {e}"));
    }
    let entry = full_tree.get_path(Path::new(subprefix)).map_err(|e| {
        format!("path '{subprefix}' not found in '{ref_name}': {e}")
    })?;
    if entry.kind() != Some(ObjectType::Tree) {
        return Err(format!("path '{subprefix}' in '{ref_name}' is not a directory"));
    }
    repo.find_tree(entry.id())
        .map_err(|e| format!("failed to read subtree '{subprefix}' in '{ref_name}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_paths_become_git_paths() {
        assert_eq!(git_path(r"packages\web\src", '\\'), "packages/web/src");
        assert_eq!(git_path(r"\packages\web\", '\\'), "packages/web");
        assert_eq!(git_path("packages/web/", '/'), "packages/web");
        assert_eq!(git_path(r"odd\name/web", '/'), r"odd\name/web");
        assert_eq!(git_path("", '/'), "");
    }
}
