//! Git-backed comparison (`sentrux compare --base <ref> [head]` and `<refA>..<refB>`).
//!
//! Uses `git2` read-only APIs exclusively — never modifies the user's checkout,
//! index, or branches. Materialized trees live in a private temporary directory
//! protected by an RAII guard that removes all temporary files even after errors.
//!
//! Both sides are evaluated with head's `.sentrux/rules.toml` and exclude list.
//! When a materialized commit copy is missing a generated `tsconfig.json` that a
//! config extends, it is copied from the working tree when present there and
//! reported in the output.

use crate::analysis::resolver::tsconfig::TsJsResolver;
use crate::analysis::scanner::common::{
    is_project_excluded, load_project_excludes_canonical, normalize_path, ScanLimits, ScanOptions,
};
use crate::analysis::scanner::scan_directory_with_options;
use crate::metrics;
use crate::metrics::compare::{
    compare_reports, ComparableReport, CompareReport, CopiedTsConfig,
};
use crate::metrics::rules::{RulesConfig, RulesLoadError};
use git2::{DiffFindOptions, DiffOptions, ObjectType, Repository, Tree, TreeWalkMode, TreeWalkResult};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Compare two versions of a git repository (`base_ref` vs `head_ref` or working tree).
///
/// Returns `Ok(CompareReport)` when the comparison completed (inspect `report.passed`
/// for exit code 0 vs 1), or `Err(message)` when comparison could not be performed
/// (exit code 2). Temporary directories are always removed before returning.
pub fn run_git_compare(req: &GitCompareRequest) -> Result<CompareReport, String> {
    if !req.repo_path.is_dir() {
        return Err(format!("not a directory: {}", req.repo_path.display()));
    }

    let repo = Repository::discover(&req.repo_path).map_err(|e| {
        format!(
            "not a git repository at {}: {e}",
            req.repo_path.display()
        )
    })?;

    let (worktree_scan_root, subprefix) = resolve_workdir_and_subprefix(&repo, &req.repo_path)?;
    if req.head_ref.is_none() && worktree_scan_root.is_none() {
        return Err("cannot compare against the working tree in a bare repository".to_string());
    }

    let base_obj = repo
        .revparse_single(&req.base_ref)
        .map_err(|e| format!("cannot resolve base ref '{}': {e}", req.base_ref))?;
    let base_full_tree = base_obj
        .peel_to_tree()
        .map_err(|e| format!("base ref '{}' does not point to a git tree: {e}", req.base_ref))?;
    let base_subtree = subtree_at_prefix(&repo, &base_full_tree, &subprefix, &req.base_ref)?;
    let base_label = format_ref_label(&repo, &base_obj, &req.base_ref);

    let (head_full_tree, head_subtree, head_label) = match &req.head_ref {
        Some(h_ref) => {
            let head_obj = repo
                .revparse_single(h_ref)
                .map_err(|e| format!("cannot resolve head ref '{h_ref}': {e}"))?;
            let full = head_obj
                .peel_to_tree()
                .map_err(|e| format!("head ref '{h_ref}' does not point to a git tree: {e}"))?;
            let sub = subtree_at_prefix(&repo, &full, &subprefix, h_ref)?;
            let label = format_ref_label(&repo, &head_obj, h_ref);
            (Some(full), Some(sub), label)
        }
        None => (None, None, "working-tree".to_string()),
    };

    // Detect git renames between base and head (read-only via git2).
    let renames = detect_renames(
        &repo,
        &base_full_tree,
        head_full_tree.as_ref(),
        &subprefix,
        req.tracked_only,
    )?;

    // Allocate RAII temp directory — guaranteed cleanup on every return path.
    let temp_guard = TempDirGuard::create("sentrux-compare")?;

    let base_dir = temp_guard.path().join("base");
    fs::create_dir_all(&base_dir)
        .map_err(|e| format!("failed to create temp base directory: {e}"))?;
    let base_files = materialize_tree(&repo, &base_subtree, &base_dir)?;

    let (head_dir, head_files_opt) = match head_subtree {
        Some(ref ht) => {
            let dir = temp_guard.path().join("head");
            fs::create_dir_all(&dir)
                .map_err(|e| format!("failed to create temp head directory: {e}"))?;
            let files = materialize_tree(&repo, ht, &dir)?;
            (dir, Some(files))
        }
        None => (
            worktree_scan_root
                .clone()
                .expect("checked working tree presence above"),
            None,
        ),
    };

    // Refuse symlinked .sentrux config files on head (working tree) as well as materialized trees.
    refuse_sentrux_symlinks(&head_dir, &head_label)?;

    // Both sides use head's rules.toml and exclude list.
    let head_rules = match RulesConfig::load_from_root(&head_dir) {
        Ok(cfg) => Some(cfg),
        Err(RulesLoadError::NotFound(_)) => None,
        Err(e) => return Err(e.to_string()),
    };
    let head_excludes = load_project_excludes_canonical(&head_dir);

    let mut working_tree_tsconfigs: Vec<CopiedTsConfig> = Vec::new();
    let mut notices: Vec<String> = Vec::new();

    // Fill missing generated tsconfig extends targets from the working tree when available.
    if let Some(ref wt_root) = worktree_scan_root {
        let active_base: Vec<String> = base_files
            .iter()
            .filter(|rel| !is_project_excluded(rel, &head_excludes))
            .cloned()
            .collect();
        for rel in TsJsResolver::copy_missing_extends_from_workdir(&base_dir, wt_root, &active_base)
        {
            notices.push(format!(
                "copied missing generated tsconfig from working tree for base ({base_label}): {rel}"
            ));
            working_tree_tsconfigs.push(CopiedTsConfig {
                side: "base".into(),
                path: rel,
            });
        }

        if let Some(ref head_files) = head_files_opt {
            let active_head: Vec<String> = head_files
                .iter()
                .filter(|rel| !is_project_excluded(rel, &head_excludes))
                .cloned()
                .collect();
            for rel in
                TsJsResolver::copy_missing_extends_from_workdir(&head_dir, wt_root, &active_head)
            {
                notices.push(format!(
                    "copied missing generated tsconfig from working tree for head ({head_label}): {rel}"
                ));
                working_tree_tsconfigs.push(CopiedTsConfig {
                    side: "head".into(),
                    path: rel,
                });
            }
        }
    }

    // Build complete comparable reports for both base and head.
    let base_report = scan_and_build_report(
        &base_dir,
        &base_label,
        &req.limits,
        &ScanOptions {
            tracked_only: false,
            exclude_overrides: Some(head_excludes.clone()),
            explicit_files: Some(base_files),
        },
        head_rules.as_ref(),
    )?;

    let head_scan_opts = match head_files_opt {
        Some(head_files) => ScanOptions {
            tracked_only: false,
            exclude_overrides: Some(head_excludes.clone()),
            explicit_files: Some(head_files),
        },
        None => ScanOptions {
            tracked_only: req.tracked_only,
            exclude_overrides: Some(head_excludes.clone()),
            explicit_files: None,
        },
    };
    let head_report = scan_and_build_report(
        &head_dir,
        &head_label,
        &req.limits,
        &head_scan_opts,
        head_rules.as_ref(),
    )?;

    let mut result = compare_reports(&base_report, &head_report, &renames, &base_label, &head_label)
        .map_err(|e| e.to_string())?;
    result.working_tree_tsconfigs = working_tree_tsconfigs;
    result.notices = notices;

    // `temp_guard` drops right here on function return, cleaning up all temp files.
    Ok(result)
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
    Ok(ComparableReport::from_advice(advice, Some(scan.coverage)))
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

fn format_ref_label(repo: &Repository, obj: &git2::Object<'_>, raw_ref: &str) -> String {
    let short = obj
        .short_id()
        .ok()
        .and_then(|buf| buf.as_str().map(String::from))
        .unwrap_or_else(|| {
            let full = obj.id().to_string();
            full.chars().take(7).collect()
        });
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
        let mode = entry.filemode();
        match mode {
            // Directory (subtree)
            0o040000 => {
                if let Err(e) = fs::create_dir_all(&target_path) {
                    walk_error = Some(format!("failed to create directory {rel}: {e}"));
                    return TreeWalkResult::Abort;
                }
            }
            // Regular or executable blob
            0o100644 | 0o100755 => {
                let blob = match repo.find_blob(entry.id()) {
                    Ok(b) => b,
                    Err(e) => {
                        walk_error = Some(format!("failed to read git blob for {rel}: {e}"));
                        return TreeWalkResult::Abort;
                    }
                };
                if let Some(parent) = target_path.parent() {
                    if let Err(e) = fs::create_dir_all(parent) {
                        walk_error = Some(format!("failed to create parent directory for {rel}: {e}"));
                        return TreeWalkResult::Abort;
                    }
                }
                if let Err(e) = fs::write(&target_path, blob.content()) {
                    walk_error = Some(format!("failed to write {rel}: {e}"));
                    return TreeWalkResult::Abort;
                }
                files.push(rel);
            }
            // Symbolic link
            0o120000 => {
                if is_sensitive_sentrux_rel(&rel) {
                    walk_error = Some(format!("refusing symbolic link at {rel} in git tree"));
                    return TreeWalkResult::Abort;
                }
                let blob = match repo.find_blob(entry.id()) {
                    Ok(b) => b,
                    Err(e) => {
                        walk_error = Some(format!("failed to read symlink blob for {rel}: {e}"));
                        return TreeWalkResult::Abort;
                    }
                };
                if let Ok(link_target) = std::str::from_utf8(blob.content()) {
                    if let Some(parent) = target_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    #[cfg(unix)]
                    {
                        let _ = std::os::unix::fs::symlink(link_target, &target_path);
                    }
                    files.push(rel);
                }
            }
            // Submodule (gitlink 0o160000) or other non-file entries — skip cleanly.
            _ => {}
        }

        TreeWalkResult::Ok
    });

    if let Some(err) = walk_error {
        return Err(err);
    }
    if let Err(e) = walk_res {
        return Err(format!("failed to walk git tree: {e}"));
    }

    // Filter out any symlinks whose resolved target escapes `dest` so scanning never reads outside.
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
