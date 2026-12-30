//! Git-backed comparison (`sentrux compare --base <ref> [head]` and `<refA>..<refB>`).
//!
//! Uses `git2` read-only APIs — never modifies the user's checkout, index, or
//! branches. In a partial clone, `git fetch` first adds the missing file contents
//! to the object store, as git itself does on demand. Materialized trees live in a
//! private temporary directory protected by an RAII guard that removes all temporary
//! files even after errors.
//!
//! Both sides are evaluated with head's `.sentrux/rules.toml` and base's exclude
//! list, so a change cannot hide its own files: an edit to the list counts from
//! the next comparison on. A base without `.sentrux/` takes head's list.
//! When a materialized commit copy is missing a generated `tsconfig.json` that a
//! config extends, it is copied from the working tree when present there and
//! reported in the output.
//!
//! A change that restores an earlier state passes even when it makes findings
//! worse, so a rollback is never blocked: see `find_restored_commit`.

use crate::analysis::resolver::tsconfig::TsJsResolver;
use crate::analysis::scanner::common::{
    is_project_excluded, load_project_excludes_canonical, normalize_path, ScanLimits, ScanOptions,
};
use crate::analysis::scanner::scan_directory_with_options;
use crate::metrics;
use crate::metrics::compare::{
    compare_reports, parse_acceptances, Acceptance, ComparableReport, CompareError, CompareReport,
    CopiedTsConfig,
};
use crate::metrics::rules::{RulesConfig, RulesLoadError};
use git2::{
    Commit, DiffFindOptions, DiffOptions, ErrorCode, ObjectType, OdbLookupFlags, Oid, Repository, Tree,
    TreeWalkMode, TreeWalkResult,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

/// How far back from base a restored state may lie.
const RESTORE_WINDOW_SECS: i64 = 30 * 24 * 60 * 60;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// RAII temporary directory guard that deletes its directory tree on Drop.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn create(prefix: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = base.join(format!("{prefix}-{pid}-{seq}-{nanos}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "could not create temporary directory {}: {e}",
                        candidate.display()
                    ))
                }
            }
        }
        Err("could not allocate a unique temporary directory".to_string())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Options for running a git-backed comparison.
#[derive(Debug, Clone)]
pub struct GitCompareRequest {
    /// Path to the repository (or subdirectory inside it).
    pub repo_path: PathBuf,
    /// Base git ref (commit, branch, tag, tree-ish).
    pub base_ref: String,
    /// Optional head git ref; `None` compares against the working tree (with untracked files).
    pub head_ref: Option<String>,
    /// When comparing against the working tree, whether to ignore untracked files.
    pub tracked_only: bool,
    /// Scanner resource limits.
    pub limits: ScanLimits,
}

struct ResolvedGitTargets<'repo> {
    worktree_scan_root: Option<PathBuf>,
    base_full_tree: Tree<'repo>,
    base_subtree: Tree<'repo>,
    base_commit: Option<Commit<'repo>>,
    base_label: String,
    head_full_tree: Option<Tree<'repo>>,
    head_subtree: Option<Tree<'repo>>,
    head_commit: Option<Commit<'repo>>,
    head_label: String,
    subprefix: String,
}

fn resolve_git_targets<'repo>(
    repo: &'repo Repository,
    req: &GitCompareRequest,
) -> Result<ResolvedGitTargets<'repo>, String> {
    let (worktree_scan_root, subprefix) = resolve_workdir_and_subprefix(repo, &req.repo_path)?;
    if req.head_ref.is_none() && worktree_scan_root.is_none() {
        return Err("cannot compare against the working tree in a bare repository".to_string());
    }

    let base_obj = repo
        .revparse_single(&req.base_ref)
        .map_err(|e| format!("cannot resolve base ref '{}': {e}", req.base_ref))?;
    let base_full_tree = base_obj
        .peel_to_tree()
        .map_err(|e| format!("base ref '{}' does not point to a git tree: {e}", req.base_ref))?;
    let base_subtree = subtree_at_prefix(repo, &base_full_tree, &subprefix, &req.base_ref)?;
    let base_label = format_ref_label(repo, &base_obj, &req.base_ref);

    let (head_full_tree, head_subtree, head_commit, head_label) = match &req.head_ref {
        Some(h_ref) => {
            let head_obj = repo
                .revparse_single(h_ref)
                .map_err(|e| format!("cannot resolve head ref '{h_ref}': {e}"))?;
            let full = head_obj
                .peel_to_tree()
                .map_err(|e| format!("head ref '{h_ref}' does not point to a git tree: {e}"))?;
            let sub = subtree_at_prefix(repo, &full, &subprefix, h_ref)?;
            let label = format_ref_label(repo, &head_obj, h_ref);
            (Some(full), Some(sub), head_obj.peel_to_commit().ok(), label)
        }
        None => (
            None,
            None,
            repo.head().ok().and_then(|h| h.peel_to_commit().ok()),
            "working-tree".to_string(),
        ),
    };

    Ok(ResolvedGitTargets {
        worktree_scan_root,
        base_full_tree,
        base_subtree,
        base_commit: base_obj.peel_to_commit().ok(),
        base_label,
        head_full_tree,
        head_subtree,
        head_commit,
        head_label,
        subprefix,
    })
}

fn copy_missing_tsconfigs_for_side(
    side: &str,
    label: &str,
    temp_dir: &Path,
    wt_root: &Path,
    files: &[String],
    excludes: &[String],
    copied_out: &mut Vec<CopiedTsConfig>,
    notices_out: &mut Vec<String>,
) {
    let active: Vec<String> = files
        .iter()
        .filter(|rel| !is_project_excluded(rel, excludes))
        .cloned()
        .collect();
    for rel in TsJsResolver::copy_missing_extends_from_workdir(temp_dir, wt_root, &active) {
        notices_out.push(format!(
            "copied missing generated tsconfig from working tree for {side} ({label}): {rel}"
        ));
        copied_out.push(CopiedTsConfig {
            side: side.into(),
            path: rel,
        });
    }
}

/// Compare two versions of a git repository (`base_ref` vs `head_ref` or working tree).
///
/// Returns `Ok(CompareReport)` when the comparison completed (inspect `report.passed`
/// for exit code 0 vs 1), or `Err(message)` when comparison could not be performed
/// (exit code 2). Temporary directories are always removed before returning.
pub fn run_git_compare(req: &GitCompareRequest) -> Result<CompareReport, String> {
    if !req.repo_path.is_dir() {
        return Err(format!("not a directory: {}", req.repo_path.display()));
    }
    allow_partial_clones();
    let repo = Repository::discover(&req.repo_path)
        .map_err(|e| format!("not a git repository at {}: {e}", req.repo_path.display()))?;
    let targets = resolve_git_targets(&repo, req)?;
    let compared_trees: Vec<&Tree<'_>> =
        std::iter::once(&targets.base_subtree).chain(&targets.head_subtree).collect();
    fetch_missing_blobs(&repo, &compared_trees).map_err(|e| e.to_string())?;

    let renames = detect_renames(
        &repo,
        &targets.base_full_tree,
        targets.head_full_tree.as_ref(),
        &targets.subprefix,
        req.tracked_only,
    )?;

    let temp_guard = TempDirGuard::create("sentrux-compare")?;
    let base_dir = temp_guard.path().join("base");
    fs::create_dir_all(&base_dir)
        .map_err(|e| format!("failed to create temp base directory: {e}"))?;
    let base_files = materialize_tree(&repo, &targets.base_subtree, &base_dir)?;

    let (head_dir, head_files_opt) = match targets.head_subtree {
        Some(ref ht) => {
            let dir = temp_guard.path().join("head");
            fs::create_dir_all(&dir)
                .map_err(|e| format!("failed to create temp head directory: {e}"))?;
            let files = materialize_tree(&repo, ht, &dir)?;
            (dir, Some(files))
        }
        None => (targets.worktree_scan_root.clone().unwrap(), None),
    };

    let head_rules = load_head_rules(&head_dir, &targets.head_label)?;
    let mut working_tree_tsconfigs = Vec::new();
    let mut notices = Vec::new();
    let excludes = comparison_excludes(&base_dir, &head_dir, &targets, &mut notices)?;
    if let Some(ref wt_root) = targets.worktree_scan_root {
        copy_missing_tsconfigs_for_side(
            "base", &targets.base_label, &base_dir, wt_root, &base_files, &excludes,
            &mut working_tree_tsconfigs, &mut notices,
        );
        if let Some(ref head_files) = head_files_opt {
            copy_missing_tsconfigs_for_side(
                "head", &targets.head_label, &head_dir, wt_root, head_files, &excludes,
                &mut working_tree_tsconfigs, &mut notices,
            );
        }
    }

    let base_report = scan_and_build_report(
        &base_dir,
        &targets.base_label,
        &req.limits,
        &ScanOptions {
            tracked_only: false,
            exclude_overrides: Some(excludes.clone()),
            explicit_files: Some(base_files),
        },
        head_rules.as_ref(),
    )?;
    let head_scan_opts = ScanOptions {
        tracked_only: head_files_opt.is_none() && req.tracked_only,
        exclude_overrides: Some(excludes),
        explicit_files: head_files_opt,
    };
    let head_report = scan_and_build_report(
        &head_dir,
        &targets.head_label,
        &req.limits,
        &head_scan_opts,
        head_rules.as_ref(),
    )?;

    let mut result = compare_reports(
        &base_report,
        &head_report,
        &renames,
        &targets.base_label,
        &targets.head_label,
    )
    .map_err(|e| e.to_string())?;
    result.working_tree_tsconfigs = working_tree_tsconfigs;
    result.notices = notices;
    note_base_not_in_head(&repo, &targets, &mut result.notices);
    let acceptances = read_acceptances(&repo, &targets, &mut result.notices)?;
    if !acceptances.is_empty() {
        result.apply_acceptances(&acceptances);
    }
    if !result.passed {
        result.restores = find_restored_commit(&repo, &targets, &mut result.notices)?;
        result.passed = result.restores.is_some();
    }
    Ok(result)
}

fn load_head_rules(head_dir: &Path, label: &str) -> Result<Option<RulesConfig>, String> {
    refuse_sentrux_symlinks(head_dir, label)?;
    match RulesConfig::load_from_root(head_dir) {
        Ok(cfg) => Ok(Some(cfg)),
        Err(RulesLoadError::NotFound(_)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Say so when base has commits that head lacks: their effect looks like a change
/// of head in the other direction.
fn note_base_not_in_head(repo: &Repository, targets: &ResolvedGitTargets, notices: &mut Vec<String>) {
    let (Some(base), Some(head)) = (&targets.base_commit, &targets.head_commit) else {
        return;
    };
    if let Ok(common) = repo.merge_base(base.id(), head.id()) {
        if common != base.id() {
            notices.push(format!(
                "{base} has commits that {head} lacks, so their changes count against {head}; rebase first, or compare with the common commit {common}",
                base = targets.base_label,
                head = targets.head_label,
                common = &common.to_string()[..10],
            ));
        }
    }
}

/// The `Sentrux-Accept` lines of the commits that head has and base has not. A
/// working tree counts as the checked-out commit.
fn read_acceptances(
    repo: &Repository,
    targets: &ResolvedGitTargets,
    notices: &mut Vec<String>,
) -> Result<Vec<Acceptance>, String> {
    let (Some(base), Some(head)) = (&targets.base_commit, &targets.head_commit) else {
        return Ok(Vec::new());
    };
    let walk_error = |e: git2::Error| format!("failed to read the compared commits: {e}");
    let mut walk = repo.revwalk().map_err(walk_error)?;
    walk.push(head.id()).map_err(walk_error)?;
    walk.hide(base.id()).map_err(walk_error)?;
    let mut found = Vec::new();
    for oid in walk {
        let commit = repo.find_commit(oid.map_err(walk_error)?).map_err(walk_error)?;
        let message = String::from_utf8_lossy(commit.message_bytes());
        for entry in parse_acceptances(&message, &short_id(commit.as_object())) {
            match entry {
                Ok(acceptance) => found.push(acceptance),
                Err(notice) => notices.push(notice),
            }
        }
    }
    Ok(found)
}

/// The earlier commit that head restores: every file that differs between base
/// and head is in head exactly as it was in that one commit. Only the first-parent
/// history of base within `RESTORE_WINDOW_SECS` counts.
fn find_restored_commit(
    repo: &Repository,
    targets: &ResolvedGitTargets,
    notices: &mut Vec<String>,
) -> Result<Option<String>, String> {
    let Some(base) = &targets.base_commit else {
        return Ok(None);
    };
    let Some(head_tree) = &targets.head_subtree else {
        notices.push("commit the change first to have an exact restore recognised".to_string());
        return Ok(None);
    };
    let changed = changed_entries(repo, &targets.base_subtree, head_tree)?;
    if changed.is_empty() {
        return Ok(None);
    }
    let oldest = base.time().seconds() - RESTORE_WINDOW_SECS;
    let mut commit = base.clone();
    while let Ok(parent) = commit.parent(0) {
        commit = parent;
        if commit.time().seconds() < oldest {
            return Ok(None);
        }
        let full = commit
            .tree()
            .map_err(|e| format!("failed to read the tree of {}: {e}", commit.id()))?;
        let Ok(tree) = subtree_at_prefix(repo, &full, &targets.subprefix, "history") else {
            continue;
        };
        if changed.iter().all(|(path, entry)| tree_entry(&tree, path) == *entry) {
            return Ok(Some(short_id(commit.as_object())));
        }
    }
    if repo.is_shallow() {
        notices.push(format!(
            "the git history ends at {}: an exact restore of an older commit is not recognised",
            short_id(commit.as_object())
        ));
    }
    Ok(None)
}

type EntryId = Option<(Oid, i32)>;

fn tree_entry(tree: &Tree<'_>, path: &Path) -> EntryId {
    tree.get_path(path).ok().map(|e| (e.id(), e.filemode()))
}

/// Each path that differs between the two trees, with its entry in `head`.
fn changed_entries(
    repo: &Repository,
    base: &Tree<'_>,
    head: &Tree<'_>,
) -> Result<Vec<(PathBuf, EntryId)>, String> {
    let diff = repo
        .diff_tree_to_tree(Some(base), Some(head), None)
        .map_err(|e| format!("git diff failed: {e}"))?;
    Ok(diff
        .deltas()
        .filter_map(|d| d.new_file().path().or_else(|| d.old_file().path()).map(Path::to_path_buf))
        .map(|path| {
            let entry = tree_entry(head, &path);
            (path, entry)
        })
        .collect())
}

/// The exclude list for both sides: base's, or head's when base has no `.sentrux/`.
fn comparison_excludes(
    base_dir: &Path,
    head_dir: &Path,
    targets: &ResolvedGitTargets,
    notices: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    refuse_sentrux_symlinks(base_dir, &targets.base_label)?;
    let head = load_project_excludes_canonical(head_dir);
    if !base_dir.join(".sentrux").is_dir() {
        return Ok(head);
    }
    let base = load_project_excludes_canonical(base_dir);
    if base != head {
        notices.push(format!(
            "the exclude list differs between {base} and {head}: the list of {base} applies to both",
            base = targets.base_label,
            head = targets.head_label,
        ));
    }
    Ok(base)
}

fn scan_and_build_report(
    root: &Path,
    label: &str,
    limits: &ScanLimits,
    options: &ScanOptions,
    rules_cfg: Option<&RulesConfig>,
) -> Result<ComparableReport, String> {
    let root_str = root
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 path: {}", root.display()))?;
    let scan = scan_directory_with_options(root_str, None, None, limits, options, None)
        .map_err(|e| format!("scan failed on {label}: {e}"))?;
    if let Err(err) = scan.coverage.validate_gate(label) {
        return Err(format!("incomplete scan on {label}: {err}"));
    }

    let health = metrics::compute_health_with_rules(&scan.snapshot, rules_cfg);
    let arch_report = metrics::arch::compute_arch(&scan.snapshot);
    let rule_findings = rules_cfg
        .map(|cfg| {
            metrics::rules::build_rule_violation_findings(
                cfg,
                &health,
                &arch_report,
                &scan.snapshot.import_graph,
            )
        })
        .unwrap_or_default();

    let advice = metrics::advisor::build_advice_report_with_rules(
        &health,
        &arch_report,
        10,
        scan.excludes,
        rule_findings,
    );
    let mut report = ComparableReport::from_advice(advice, Some(scan.coverage));
    report.has_rules_toml = Some(root.join(".sentrux/rules.toml").is_file());
    Ok(report)
}

fn resolve_workdir_and_subprefix(
    repo: &Repository,
    scan_path: &Path,
) -> Result<(Option<PathBuf>, String), String> {
    let Some(workdir) = repo.workdir() else {
        return Ok((None, String::new()));
    };
    let workdir_canon = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    let scan_canon = scan_path
        .canonicalize()
        .unwrap_or_else(|_| scan_path.to_path_buf());
    let subprefix = match scan_canon.strip_prefix(&workdir_canon) {
        Ok(rel) if !rel.as_os_str().is_empty() => normalize_path(rel.to_string_lossy()),
        _ => String::new(),
    };
    Ok((Some(scan_canon), subprefix))
}

fn subtree_at_prefix<'repo>(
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

fn short_id(obj: &git2::Object<'_>) -> String {
    obj.short_id()
        .ok()
        .and_then(|buf| buf.as_str().map(String::from))
        .unwrap_or_else(|| obj.id().to_string().chars().take(7).collect())
}

fn format_ref_label(repo: &Repository, obj: &git2::Object<'_>, raw_ref: &str) -> String {
    let short = short_id(obj);
    let _ = repo;
    if raw_ref == short || raw_ref.starts_with(&short) {
        short
    } else {
        format!("{raw_ref} ({short})")
    }
}

fn detect_renames(
    repo: &Repository,
    base_tree: &Tree<'_>,
    head_tree: Option<&Tree<'_>>,
    subprefix: &str,
    tracked_only: bool,
) -> Result<BTreeMap<String, String>, String> {
    let mut diff_opts = DiffOptions::new();
    if !subprefix.is_empty() {
        diff_opts.pathspec(subprefix);
    }

    let mut diff = match head_tree {
        Some(ht) => repo
            .diff_tree_to_tree(Some(base_tree), Some(ht), Some(&mut diff_opts))
            .map_err(|e| format!("git diff failed: {e}"))?,
        None => {
            if !tracked_only {
                diff_opts
                    .include_untracked(true)
                    .recurse_untracked_dirs(true)
                    .show_untracked_content(true);
            }
            repo.diff_tree_to_workdir_with_index(Some(base_tree), Some(&mut diff_opts))
                .map_err(|e| format!("git diff against working tree failed: {e}"))?
        }
    };

    let mut find_opts = DiffFindOptions::new();
    find_opts.renames(true).rename_limit(2000);
    if head_tree.is_none() && !tracked_only {
        find_opts.for_untracked(true);
    }
    diff.find_similar(Some(&mut find_opts))
        .map_err(|e| format!("git rename detection failed: {e}"))?;

    let prefix_slash = if subprefix.is_empty() {
        String::new()
    } else {
        format!("{}/", subprefix.trim_end_matches('/'))
    };

    let mut renames = BTreeMap::new();
    for delta in diff.deltas() {
        if delta.status() != git2::Delta::Renamed {
            continue;
        }
        let (Some(old_p), Some(new_p)) = (delta.old_file().path(), delta.new_file().path()) else {
            continue;
        };
        let old_norm = normalize_path(old_p.to_string_lossy());
        let new_norm = normalize_path(new_p.to_string_lossy());
        let (old_rel, new_rel) = if prefix_slash.is_empty() {
            (old_norm, new_norm)
        } else {
            let (Some(o), Some(n)) = (
                old_norm.strip_prefix(&prefix_slash),
                new_norm.strip_prefix(&prefix_slash),
            ) else {
                continue;
            };
            (o.to_string(), n.to_string())
        };
        renames.insert(old_rel, new_rel);
    }
    Ok(renames)
}

fn is_sensitive_sentrux_rel(rel: &str) -> bool {
    matches!(
        rel,
        ".sentrux" | ".sentrux/exclude" | ".sentrux/ignore" | ".sentrux/rules.toml"
    )
}

fn refuse_sentrux_symlinks(root: &Path, label: &str) -> Result<(), String> {
    for rel in [
        ".sentrux",
        ".sentrux/exclude",
        ".sentrux/ignore",
        ".sentrux/rules.toml",
    ] {
        let p = root.join(rel);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symbolic link at {rel} in {label}"));
            }
        }
    }
    Ok(())
}

fn is_safe_relative_path(rel: &str) -> bool {
    if rel.is_empty() || rel.starts_with('/') {
        return false;
    }
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(_) => {}
            _ => return false,
        }
    }
    true
}

/// libgit2 refuses to open a repository with an extension that it does not know,
/// and a partial clone sets `extensions.partialclone`.
fn allow_partial_clones() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: this changes a libgit2 global; `Once` runs it a single time,
        // before this module opens a repository. On an error the repository
        // reports the unsupported extension.
        let _ = unsafe { git2::opts::set_extensions(&["partialclone"]) };
    });
}

/// The remote that a partial clone gets its missing objects from.
fn promisor_remote(repo: &Repository) -> Option<String> {
    let config = repo.config().ok()?;
    if let Ok(name) = config.get_string("extensions.partialclone") {
        return Some(name);
    }
    let mut found = None;
    let entries = config.entries(Some("^remote\\..*\\.promisor$")).ok()?;
    let _ = entries.for_each(|entry| {
        let Some(key) = entry.name() else { return };
        if found.is_none() && config.get_bool(key).unwrap_or(false) {
            found = key
                .strip_prefix("remote.")
                .and_then(|k| k.strip_suffix(".promisor"))
                .map(String::from);
        }
    });
    found
}

/// The blobs of `trees` that the object store lacks.
fn missing_blobs(repo: &Repository, trees: &[&Tree<'_>]) -> Result<BTreeSet<Oid>, git2::Error> {
    let odb = repo.odb()?;
    let mut missing = BTreeSet::new();
    for tree in trees {
        tree.walk(TreeWalkMode::PreOrder, |_, entry| {
            if entry.kind() == Some(ObjectType::Blob)
                && !odb.exists_ext(entry.id(), OdbLookupFlags::NO_REFRESH)
            {
                missing.insert(entry.id());
            }
            TreeWalkResult::Ok
        })?;
    }
    Ok(missing)
}

/// In a partial clone, fetch all missing blobs of `trees` in one request. libgit2
/// does not fetch them on demand, and git would do it with one request per file.
fn fetch_missing_blobs(repo: &Repository, trees: &[&Tree<'_>]) -> Result<(), CompareError> {
    let Some(remote) = promisor_remote(repo) else {
        return Ok(());
    };
    let fail = |detail: String| CompareError::PartialCloneMissingBlobs { detail };
    let read_error = |e: git2::Error| fail(format!("the git trees could not be read: {e}"));
    let missing = missing_blobs(repo, trees).map_err(read_error)?;
    if missing.is_empty() {
        return Ok(());
    }
    let list: String = missing.iter().map(|oid| format!("{oid}\n")).collect();
    let summary = format!("{} missing, and `git fetch {remote}` failed", missing.len());

    // The same request that git makes for a missing object.
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(repo.path())
        .args(["-c", "fetch.negotiationAlgorithm=noop", "-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args(["fetch", "--no-tags", "--no-write-fetch-head", "--recurse-submodules=no"])
        .args(["--filter=blob:none", "--stdin", &remote])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| fail(format!("{summary}: could not run git: {e}")))?;
    // A write error means that git ended early; its exit status and message tell why.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(list.as_bytes());
    }
    let output = child
        .wait_with_output()
        .map_err(|e| fail(format!("{summary}: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(fail(format!("{summary}: {}", stderr.trim())));
    }
    Ok(())
}

fn read_blob<'repo>(repo: &'repo Repository, oid: Oid, rel: &str) -> Result<git2::Blob<'repo>, String> {
    repo.find_blob(oid).map_err(|e| {
        if e.code() == ErrorCode::NotFound && promisor_remote(repo).is_some() {
            CompareError::PartialCloneMissingBlobs { detail: format!("{rel} ({oid})") }.to_string()
        } else {
            format!("failed to read git blob for {rel}: {e}")
        }
    })
}

fn materialize_blob(repo: &Repository, oid: Oid, rel: &str, target_path: &Path) -> Result<(), String> {
    let blob = read_blob(repo, oid, rel)?;
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create parent directory for {rel}: {e}"))?;
    }
    fs::write(target_path, blob.content()).map_err(|e| format!("failed to write {rel}: {e}"))
}

fn materialize_symlink(
    repo: &Repository,
    oid: Oid,
    rel: &str,
    target_path: &Path,
) -> Result<bool, String> {
    if is_sensitive_sentrux_rel(rel) {
        return Err(format!("refusing symbolic link at {rel} in git tree"));
    }
    let blob = read_blob(repo, oid, rel)?;
    let Ok(link_target) = std::str::from_utf8(blob.content()) else {
        return Ok(false);
    };
    if let Some(parent) = target_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(link_target, target_path);
    }
    Ok(true)
}

/// Materialize a git tree into `dest` using `git2` read-only object lookups.
/// Returns the list of repo-relative file paths written (matching git tracked entries).
fn materialize_tree(
    repo: &Repository,
    tree: &Tree<'_>,
    dest: &Path,
) -> Result<Vec<String>, String> {
    let mut files: Vec<String> = Vec::new();
    let mut walk_error: Option<String> = None;

    let walk_res = tree.walk(TreeWalkMode::PreOrder, |root, entry| {
        let Some(name) = entry.name() else {
            return TreeWalkResult::Ok;
        };
        let rel = normalize_path(Cow::Owned(format!("{root}{name}")));
        if !is_safe_relative_path(&rel) {
            walk_error = Some(format!("refusing unsafe path in git tree: {rel}"));
            return TreeWalkResult::Abort;
        }
        let target_path = dest.join(&rel);
        let res = match entry.filemode() {
            0o040000 => fs::create_dir_all(&target_path)
                .map_err(|e| format!("failed to create directory {rel}: {e}")),
            0o100644 | 0o100755 => materialize_blob(repo, entry.id(), &rel, &target_path).map(|()| {
                files.push(rel);
            }),
            0o120000 => materialize_symlink(repo, entry.id(), &rel, &target_path).map(|created| {
                if created {
                    files.push(rel);
                }
            }),
            _ => Ok(()),
        };
        if let Err(err) = res {
            walk_error = Some(err);
            return TreeWalkResult::Abort;
        }
        TreeWalkResult::Ok
    });

    if let Some(err) = walk_error {
        return Err(err);
    }
    walk_res.map_err(|e| format!("failed to walk git tree: {e}"))?;

    let dest_canon = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
    files.retain(|rel| {
        let p = dest.join(rel);
        match fs::symlink_metadata(&p) {
            Ok(meta) if meta.file_type().is_symlink() => p
                .canonicalize()
                .ok()
                .is_some_and(|c| c.starts_with(&dest_canon) && c.is_file()),
            Ok(meta) => meta.is_file(),
            Err(_) => false,
        }
    });
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test Author", "-c", "user.email=author@example.com"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .output()
            .expect("git should run");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A remote with one file, and a clone of it without any file contents.
    fn partial_clone(root: &Path) -> (PathBuf, Repository) {
        let remote = root.join("remote");
        fs::create_dir_all(remote.join("src")).unwrap();
        fs::write(remote.join("src/a.ts"), "export const a = 1;\n").unwrap();
        git(&remote, &["init", "-q", "-b", "main"]);
        git(&remote, &["config", "uploadpack.allowFilter", "true"]);
        git(&remote, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
        git(&remote, &["add", "-A"]);
        git(&remote, &["commit", "-q", "-m", "initial"]);
        let url = format!("file://{}", remote.display());
        git(root, &["clone", "-q", "--no-checkout", "--filter=blob:none", &url, "clone"]);
        allow_partial_clones();
        (remote, Repository::open(root.join("clone")).unwrap())
    }

    fn head_tree(repo: &Repository) -> Tree<'_> {
        repo.head().unwrap().peel_to_tree().unwrap()
    }

    #[test]
    fn partial_clone_fetches_the_missing_blobs() {
        let temp = TempDirGuard::create("sentrux-partial-clone").unwrap();
        let (_remote, repo) = partial_clone(temp.path());
        let tree = head_tree(&repo);
        assert_eq!(missing_blobs(&repo, &[&tree]).unwrap().len(), 1);

        fetch_missing_blobs(&repo, &[&tree]).unwrap();
        let dest = temp.path().join("out");
        fs::create_dir_all(&dest).unwrap();
        assert_eq!(materialize_tree(&repo, &tree, &dest).unwrap(), vec!["src/a.ts"]);
        assert_eq!(fs::read_to_string(dest.join("src/a.ts")).unwrap(), "export const a = 1;\n");
    }

    #[test]
    fn partial_clone_without_its_remote_names_the_cause() {
        let temp = TempDirGuard::create("sentrux-partial-clone").unwrap();
        let (remote, repo) = partial_clone(temp.path());
        fs::remove_dir_all(remote).unwrap();
        let tree = head_tree(&repo);

        let error = fetch_missing_blobs(&repo, &[&tree]).unwrap_err();
        assert!(matches!(error, CompareError::PartialCloneMissingBlobs { .. }));
        let text = error.to_string();
        assert!(text.contains("partial clone") && text.contains("git fetch origin"), "{text}");

        let error = materialize_tree(&repo, &tree, &temp.path().join("out")).unwrap_err();
        assert!(error.contains("partial clone") && error.contains("src/a.ts"), "{error}");
    }
}
