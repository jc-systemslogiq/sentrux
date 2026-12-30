//! Files and modules that several branches change (`sentrux review --branches`).
//!
//! Each branch counts with its own changes only: the diff starts at the commit that it
//! has in common with base, so newer commits on base are not taken for its work.
//! Everything is read from git trees; nothing is checked out.

use crate::analysis::compare_git::ResolvedGitTargets;
use crate::analysis::git_diff::DiffInput;
use crate::core::path_utils::module_of;
use git2::{Commit, Repository, Tree};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// One side of the contention map: the reviewed version or a branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContentionRef {
    pub name: String,
    pub changed_files: usize,
}

/// A file that more than one ref changes. A renamed file counts under both paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContendedFile {
    pub file: String,
    pub refs: Vec<String>,
}

/// A module that more than one ref changes, maybe in different files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContendedModule {
    pub module: String,
    pub refs: Vec<String>,
    /// Number of files in the module that any of the refs changes.
    pub changed_files: usize,
}

/// Where the reviewed version and the named branches meet, the most refs first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ContentionReport {
    /// The reviewed version first, then the branches in the given order.
    pub refs: Vec<ContentionRef>,
    pub files: Vec<ContendedFile>,
    pub modules: Vec<ContendedModule>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

pub(super) struct Branch<'repo> {
    name: String,
    commit: Commit<'repo>,
    /// Later names of the same commit.
    aliases: Vec<String>,
}

impl Branch<'_> {
    fn add_alias(&mut self, name: &str) {
        if self.name != name && !self.aliases.iter().any(|alias| alias == name) {
            self.aliases.push(name.to_string());
        }
    }
}

/// Look up the named branches, or return `None` if there are no names. Names of the
/// same commit are one branch, which would otherwise contend with itself.
pub(super) fn resolve_branches<'repo>(
    repo: &'repo Repository,
    targets: &ResolvedGitTargets<'_>,
    names: &[String],
) -> Result<Option<Vec<Branch<'repo>>>, String> {
    let mut branches: Vec<Branch<'repo>> = Vec::new();
    for name in names.iter().map(|name| name.trim()).filter(|name| !name.is_empty()) {
        let commit = repo
            .revparse_single(name)
            .and_then(|object| object.peel_to_commit())
            .map_err(|e| format!("cannot resolve branch '{name}': {e}"))?;
        match branches.iter_mut().find(|known| known.commit.id() == commit.id()) {
            Some(known) => known.add_alias(name),
            None => branches.push(Branch { name: name.to_string(), commit, aliases: Vec::new() }),
        }
    }
    if branches.is_empty() {
        return if names.is_empty() { Ok(None) } else { Err("--branches names no branch".into()) };
    }
    if targets.base_commit.is_none() {
        return Err(format!("--branches needs a commit as base; {} is not one", targets.base_label));
    }
    Ok(Some(branches))
}

pub(super) fn find_contention(
    repo: &Repository,
    targets: &ResolvedGitTargets<'_>,
    tracked_only: bool,
    branches: Vec<Branch<'_>>,
) -> Result<ContentionReport, String> {
    let mut notices = Vec::new();
    let mut touched = |name: &str, commit: Option<&Commit<'_>>, head: Option<&Tree<'_>>| {
        let base = common_tree(repo, targets, name, commit, &mut notices)?;
        DiffInput { repo, base: &base, head, subprefix: &targets.subprefix, tracked_only }
            .touched_paths()
    };

    let reviewed = targets.head_label.clone();
    let paths = touched(&reviewed, targets.head_commit.as_ref(), targets.head_full_tree.as_ref())?;
    let mut sides = vec![(reviewed, paths)];
    let mut left_out = Vec::new();
    for Branch { name, commit, aliases } in branches {
        left_out.extend(
            aliases.iter().map(|alias| format!("{alias} is the same commit as {name} and is left out")),
        );
        if targets.head_commit.as_ref().is_some_and(|head| head.id() == commit.id()) {
            left_out.push(format!("{name} is the reviewed commit itself and is left out"));
            continue;
        }
        let tree = commit.tree().map_err(|e| format!("failed to read the tree of '{name}': {e}"))?;
        let paths = touched(&name, Some(&commit), Some(&tree))?;
        sides.push((name, paths));
    }
    notices.extend(left_out);
    Ok(ContentionReport { notices, ..overlap(&sides) })
}

/// The tree that the changes of `commit` start from.
fn common_tree<'repo>(
    repo: &'repo Repository,
    targets: &ResolvedGitTargets<'_>,
    name: &str,
    commit: Option<&Commit<'_>>,
    notices: &mut Vec<String>,
) -> Result<Tree<'repo>, String> {
    let common = match (&targets.base_commit, commit) {
        (Some(base), Some(commit)) => repo.merge_base(base.id(), commit.id()).ok(),
        _ => None,
    };
    let tree = match common {
        Some(id) => repo.find_commit(id).and_then(|commit| commit.tree()),
        None => {
            notices.push(format!(
                "{name} has no known commit in common with {base}, so all its differences from {base} count",
                base = targets.base_label
            ));
            repo.find_tree(targets.base_full_tree.id())
        }
    };
    tree.map_err(|e| format!("failed to read the base tree for '{name}': {e}"))
}

/// Collect what at least two sides touch.
fn overlap(sides: &[(String, BTreeSet<String>)]) -> ContentionReport {
    // The sides stay in their order: index by position, not by name.
    let mut files: BTreeMap<&str, BTreeSet<usize>> = BTreeMap::new();
    let mut modules: BTreeMap<&str, (BTreeSet<usize>, BTreeSet<&str>)> = BTreeMap::new();
    for (side, (_, paths)) in sides.iter().enumerate() {
        for path in paths {
            files.entry(path).or_default().insert(side);
            let (module_sides, module_files) = modules.entry(module_of(path)).or_default();
            module_sides.insert(side);
            module_files.insert(path);
        }
    }
    let names = |touching: &BTreeSet<usize>| -> Vec<String> {
        touching.iter().map(|&side| sides[side].0.clone()).collect()
    };

    let mut files: Vec<ContendedFile> = files
        .into_iter()
        .filter(|(_, touching)| touching.len() > 1)
        .map(|(file, touching)| ContendedFile { file: file.to_string(), refs: names(&touching) })
        .collect();
    let mut modules: Vec<ContendedModule> = modules
        .into_iter()
        .filter(|(_, (touching, _))| touching.len() > 1)
        .map(|(module, (touching, files))| ContendedModule {
            module: module.to_string(),
            refs: names(&touching),
            changed_files: files.len(),
        })
        .collect();
    // Stable sorts: ties stay in alphabetical order.
    files.sort_by_key(|f| std::cmp::Reverse(f.refs.len()));
    modules.sort_by_key(|m| std::cmp::Reverse(m.refs.len()));

    ContentionReport {
        refs: sides
            .iter()
            .map(|(name, paths)| ContentionRef { name: name.clone(), changed_files: paths.len() })
            .collect(),
        files,
        modules,
        notices: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(name: &str, paths: &[&str]) -> (String, BTreeSet<String>) {
        (name.to_string(), paths.iter().map(|p| p.to_string()).collect())
    }

    #[test]
    fn files_and_modules_with_two_refs_are_contended() {
        let report = overlap(&[
            side("review", &["src/orders/service.ts", "src/users/user.ts", "README.md"]),
            side("search", &["src/orders/service.ts", "src/orders/query.ts"]),
            side("export", &["src/orders/export.ts", "src/users/user.ts", "src/billing/tax.ts"]),
        ]);
        let files: Vec<(&str, usize)> =
            report.files.iter().map(|f| (f.file.as_str(), f.refs.len())).collect();
        assert_eq!(files, [("src/orders/service.ts", 2), ("src/users/user.ts", 2)]);
        assert_eq!(report.files[1].refs, ["review", "export"]);

        assert_eq!(report.modules.len(), 2);
        assert_eq!(report.modules[0].module, "src/orders");
        assert_eq!(report.modules[0].refs, ["review", "search", "export"]);
        assert_eq!(report.modules[0].changed_files, 3);
        assert_eq!(report.refs[2], ContentionRef { name: "export".into(), changed_files: 3 });
    }
}
