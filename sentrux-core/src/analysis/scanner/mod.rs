//! Full directory scanner — walks filesystem, counts lines, parses structure, builds graphs.
//!
//! Uses `ignore` crate for gitignore-aware walking, `tokei` for line counting,
//! and `rayon` for parallel file processing. Produces a complete `Snapshot`.
//! Reports progress via callback for UI progress bars.

pub mod common;
pub mod rescan;
mod tree;

use self::common::{
    canonicalize_excludes, count_lines_from_bytes, detect_lang, is_project_excluded,
    load_project_excludes, normalize_path, should_ignore_dir, should_ignore_file,
    should_ignore_path_for_lang, ScanLimits, MAX_FILES,
};
use self::tree::build_tree;
use crate::analysis::lang_registry;
use crate::analysis::parser::ParseOutcome;
use crate::core::snapshot::{ScanProgress, Snapshot};
use crate::core::types::{AppError, FileNode, ImportSite};
use ignore::WalkBuilder;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

/// Collected file info from the filesystem walk phase.
/// Captures path and mtime to avoid redundant metadata calls.
struct CollectedFile {
    path: PathBuf,
    mtime: f64,
}

/// File skipped during collection because its size exceeded `max_file_size_kb`.
struct OversizedFile {
    rel_path: String,
    lang: String,
}

/// Result of file collection (git or filesystem walk).
struct CollectionOutput {
    files: Vec<CollectedFile>,
    oversized_files: Vec<OversizedFile>,
    file_cap_reached: bool,
}

/// Extract mtime as f64 seconds since UNIX_EPOCH from file metadata.
pub(crate) fn extract_mtime(meta: &fs::Metadata, path: &Path) -> f64 {
    meta.modified()
        .map(|t| {
            t.duration_since(UNIX_EPOCH)
                .unwrap_or_else(|e| {
                    crate::debug_log!("[scanner] mtime before epoch for {:?}: {}", path, e);
                    std::time::Duration::ZERO
                })
                .as_secs_f64()
        })
        .unwrap_or(0.0) // Filesystem doesn't support mtime (some network mounts)
}

/// Process a single walker entry: check filters, extract metadata, send to channel.
/// Returns Quit if the file limit was reached or the channel is disconnected.
#[allow(clippy::too_many_arguments)]
fn process_walk_entry(
    entry: &ignore::DirEntry,
    root: &Path,
    project_excludes: &[String],
    file_size_limit: u64,
    max_files: usize,
    count: &std::sync::atomic::AtomicUsize,
    cap_reached: &std::sync::atomic::AtomicBool,
    tx: &crossbeam_channel::Sender<CollectedFile>,
    oversized_tx: &crossbeam_channel::Sender<OversizedFile>,
) -> ignore::WalkState {
    use std::sync::atomic::Ordering;

    if !entry.file_type().is_some_and(|ft| ft.is_file()) {
        return ignore::WalkState::Continue;
    }
    let path = entry.path().to_path_buf();
    let rel = path
        .strip_prefix(root)
        .ok()
        .map(|rel| normalize_path(rel.to_string_lossy()));
    if rel
        .as_deref()
        .is_some_and(|rel| is_project_excluded(rel, project_excludes))
    {
        return ignore::WalkState::Continue;
    }
    if should_ignore_file(&path) {
        return ignore::WalkState::Continue;
    }
    let lang = detect_lang(&path);
    if let Some(ref rel_str) = rel {
        if should_ignore_path_for_lang(rel_str, &lang) {
            return ignore::WalkState::Continue;
        }
    }
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => return ignore::WalkState::Continue,
    };
    if meta.len() > file_size_limit {
        let rel_path = rel.unwrap_or_else(|| normalize_path(path.to_string_lossy()));
        let _ = oversized_tx.send(OversizedFile { rel_path, lang });
        return ignore::WalkState::Continue;
    }
    let prev = count.fetch_add(1, Ordering::AcqRel);
    if prev >= max_files {
        cap_reached.store(true, Ordering::Release);
        return ignore::WalkState::Quit;
    }
    if prev + 1 >= max_files {
        cap_reached.store(true, Ordering::Release);
    }
    let mtime = extract_mtime(&meta, &path);
    if tx.send(CollectedFile { path, mtime }).is_err() {
        return ignore::WalkState::Quit;
    }
    ignore::WalkState::Continue
}

/// Collect file paths using explicit file list (when provided), `git ls-files` for git repos,
/// or filesystem walk for non-git directories.
///
/// Returns `(collection_output, canonical_project_excludes)`.
fn collect_paths_with_cap(
    root: &Path,
    file_size_limit: u64,
    options: &ScanOptions,
    max_files: usize,
) -> (CollectionOutput, Vec<String>) {
    let project_excludes = match &options.exclude_overrides {
        Some(overrides) => canonicalize_excludes(overrides.clone()),
        None => canonicalize_excludes(load_project_excludes(root)),
    };
    if let Some(ref explicit) = options.explicit_files {
        let out = collect_paths_explicit(root, explicit, &project_excludes, file_size_limit, max_files);
        crate::debug_log!(
            "[scan] using explicit file list ({} files, {} oversized)",
            out.files.len(),
            out.oversized_files.len()
        );
        return (out, project_excludes);
    }
    let tracked_only = options.tracked_only;
    // Try git ls-files first for git repositories.
    if let Some((out, total_git)) =
        collect_paths_git(root, &project_excludes, file_size_limit, tracked_only, max_files)
    {
        if !out.files.is_empty()
            || !out.oversized_files.is_empty()
            || tracked_only
            || total_git > 0
            || root.join(".git").exists()
        {
            crate::debug_log!(
                "[scan] using git ls-files ({} files, {} oversized, tracked_only={})",
                out.files.len(),
                out.oversized_files.len(),
                tracked_only
            );
            return (out, project_excludes);
        }
    }
    // Fallback: filesystem walk for non-git directories
    crate::debug_log!("[scan] not a git repo, falling back to filesystem walk");
    let out = collect_paths_walk(root, &project_excludes, file_size_limit, max_files);
    (out, project_excludes)
}

/// Collect files from an explicit list of repo-relative paths using the same filtering
/// pipeline as `collect_paths_git`.
fn collect_paths_explicit(
    root: &Path,
    explicit_rel_paths: &[String],
    project_excludes: &[String],
    file_size_limit: u64,
    max_files: usize,
) -> CollectionOutput {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut files: Vec<CollectedFile> = Vec::new();
    let mut oversized_files: Vec<OversizedFile> = Vec::new();
    let mut file_cap_reached = false;

    for rel in explicit_rel_paths {
        if rel.is_empty() {
            continue;
        }
        let rel_norm = normalize_path(std::borrow::Cow::Borrowed(rel));
        if !seen.insert(rel_norm.clone()) {
            continue;
        }
        if is_project_excluded(&rel_norm, project_excludes) {
            continue;
        }
        let abs = root.join(&rel_norm);
        if should_ignore_file(&abs) {
            continue;
        }
        let meta = match fs::metadata(&abs) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > file_size_limit {
            oversized_files.push(OversizedFile {
                rel_path: rel_norm,
                lang: detect_lang(&abs),
            });
            continue;
        }
        if files.len() >= max_files {
            file_cap_reached = true;
            break;
        }
        let mtime = extract_mtime(&meta, &abs);
        files.push(CollectedFile { path: abs, mtime });
        if files.len() >= max_files {
            file_cap_reached = true;
            break;
        }
    }

    CollectionOutput {
        files,
        oversized_files,
        file_cap_reached,
    }
}

/// Collect files via `git ls-files` — returns None if not a git repo or git fails.
/// Deleted files still listed by git are skipped gracefully via metadata lookup.
fn collect_paths_git(
    root: &Path,
    project_excludes: &[String],
    file_size_limit: u64,
    tracked_only: bool,
    max_files: usize,
) -> Option<(CollectionOutput, usize)> {
    let mut cmd = std::process::Command::new("git");
    if tracked_only {
        cmd.args(["ls-files", "-z"]);
    } else {
        cmd.args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"]);
    }
    let output = cmd.current_dir(root).output().ok()?;

    if !output.status.success() {
        return None; // not a git repo or git not available
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut total_git = 0usize;
    let mut ignored_project = 0u32;
    let mut ignored_ext = 0u32;
    let mut meta_fail = 0u32;
    let mut files: Vec<CollectedFile> = Vec::new();
    let mut oversized_files: Vec<OversizedFile> = Vec::new();
    let mut file_cap_reached = false;

    for rel in stdout.split('\0').filter(|s| !s.is_empty()) {
        if !seen.insert(rel) {
            continue;
        }
        total_git += 1;
        let rel_norm = normalize_path(std::borrow::Cow::Borrowed(rel));
        if is_project_excluded(&rel_norm, project_excludes) {
            ignored_project += 1;
            continue;
        }
        let abs = root.join(rel);
        if should_ignore_file(&abs) {
            ignored_ext += 1;
            continue;
        }
        let meta = match fs::metadata(&abs) {
            Ok(m) => m,
            Err(_) => {
                // Deleted in working tree or broken symlink — skip cleanly.
                meta_fail += 1;
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > file_size_limit {
            oversized_files.push(OversizedFile {
                rel_path: rel_norm,
                lang: detect_lang(&abs),
            });
            continue;
        }
        if files.len() >= max_files {
            file_cap_reached = true;
            break;
        }
        let mtime = extract_mtime(&meta, &abs);
        files.push(CollectedFile { path: abs, mtime });
        if files.len() >= max_files {
            file_cap_reached = true;
            break;
        }
    }

    let dropped = total_git.saturating_sub(files.len());
    if dropped > 0 {
        crate::debug_log!(
            "[scan] git ls-files: {} total, {} kept, {} dropped (project:{}, ext:{}, meta:{}, big:{})",
            total_git,
            files.len(),
            dropped,
            ignored_project,
            ignored_ext,
            meta_fail,
            oversized_files.len()
        );
    }
    Some((
        CollectionOutput {
            files,
            oversized_files,
            file_cap_reached,
        },
        total_git,
    ))
}

/// Fallback: filesystem walk for non-git directories.
/// Uses `ignore` crate with hardcoded ignore list (only for non-git repos).
fn collect_paths_walk(
    root: &Path,
    project_excludes: &[String],
    file_size_limit: u64,
    max_files: usize,
) -> CollectionOutput {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let count = Arc::new(AtomicUsize::new(0));
    let cap_reached = Arc::new(AtomicBool::new(false));
    let root_buf = Arc::new(root.to_path_buf());
    let project_excludes = Arc::new(project_excludes.to_vec());
    // MUST be unbounded: run() blocks until all walker threads finish, and
    // rx.iter() only runs after run() returns. A bounded channel deadlocks
    // when walker threads fill it and block on send() — nobody is reading.
    let (tx, rx) = crossbeam_channel::unbounded::<CollectedFile>();
    let (oversized_tx, oversized_rx) = crossbeam_channel::unbounded::<OversizedFile>();

    let count_w = Arc::clone(&count);
    let cap_w = Arc::clone(&cap_reached);
    let filter_root = Arc::clone(&root_buf);
    let filter_excludes = Arc::clone(&project_excludes);
    WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .max_depth(Some(20))
        .threads(rayon::current_num_threads().min(8))
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            let rel = entry
                .path()
                .strip_prefix(filter_root.as_ref())
                .ok()
                .map(|rel| normalize_path(rel.to_string_lossy()));
            if rel
                .as_deref()
                .is_some_and(|rel| is_project_excluded(rel, filter_excludes.as_ref()))
            {
                return false;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                return !should_ignore_dir(&name);
            }
            true
        })
        .build_parallel()
        .run(|| {
            let tx = tx.clone();
            let oversized_tx = oversized_tx.clone();
            let count = Arc::clone(&count_w);
            let cap_reached = Arc::clone(&cap_w);
            let root = Arc::clone(&root_buf);
            let project_excludes = Arc::clone(&project_excludes);
            Box::new(move |result| {
                if count.load(Ordering::Acquire) >= max_files {
                    cap_reached.store(true, Ordering::Release);
                    return ignore::WalkState::Quit;
                }
                if let Ok(entry) = result {
                    return process_walk_entry(
                        &entry,
                        root.as_ref(),
                        project_excludes.as_ref(),
                        file_size_limit,
                        max_files,
                        &count,
                        &cap_reached,
                        &tx,
                        &oversized_tx,
                    );
                }
                ignore::WalkState::Continue
            })
        });
    drop(tx); // close sender so rx.iter() terminates
    drop(oversized_tx);

    let files: Vec<CollectedFile> = rx.iter().collect();
    let oversized_files: Vec<OversizedFile> = oversized_rx.iter().collect();
    let file_cap_reached = cap_reached.load(Ordering::Acquire) || files.len() >= max_files;
    CollectionOutput {
        files,
        oversized_files,
        file_cap_reached,
    }
}

/// Classification of what happened when scanning and parsing a single file.
enum FileCoverageKind {
    /// Non-source or display-only file (does not require a structural grammar).
    SkippedNonSource,
    /// Analyzable source file skipped because it exceeded `max_parse_size_kb`.
    SkippedTooLarge,
    /// Analyzable source file whose language (or delegated script language) has no loaded grammar.
    MissingGrammar(String),
    /// Analyzable source file successfully parsed into a tree-sitter tree.
    Parsed,
    /// Analyzable source file for which the parser returned no tree (or read failed).
    ParseFailed,
}

/// Output of scanning and parsing one file.
struct ScannedFile {
    node: FileNode,
    coverage_kind: FileCoverageKind,
    import_sites: Vec<ImportSite>,
}

/// Scan + parse a single file in one pass: read once, count lines, tree-sitter parse.
/// No tokei dependency — line counts computed from raw bytes + AST comment nodes.
/// Returns `None` if the file vanished (`NotFound`) before reading.
fn scan_and_parse_file(
    collected: &CollectedFile,
    root: &Path,
    max_parse_size_kb: usize,
) -> Option<ScannedFile> {
    let rel = collected.path.strip_prefix(root).unwrap_or(&collected.path);
    // Normalize to forward slashes — ONE place, ALL platforms.
    // Every downstream consumer (resolver, graph builder, treemap) uses `/`.
    let rel_str = common::normalize_path(rel.to_string_lossy());
    let name = collected
        .path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let lang = detect_lang(&collected.path);
    let is_analyzable = lang_registry::is_analyzable_language(&lang);

    // Read content ONCE — used for both line counting and tree-sitter parse
    let content = match fs::read(&collected.path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // File vanished (e.g. deleted in working tree) — skip cleanly.
            return None;
        }
        Err(_) => {
            let coverage_kind = if is_analyzable {
                FileCoverageKind::ParseFailed
            } else {
                FileCoverageKind::SkippedNonSource
            };
            return Some(ScannedFile {
                node: FileNode {
                    path: rel_str,
                    name,
                    is_dir: false,
                    lines: 0,
                    logic: 0,
                    comments: 0,
                    blanks: 0,
                    funcs: 0,
                    mtime: collected.mtime,
                    gs: String::new(),
                    lang,
                    sa: None,
                    children: None,
                },
                coverage_kind,
                import_sites: Vec::new(),
            });
        }
    };

    // Count total lines + blank lines from raw bytes (microseconds, zero alloc)
    let lc = count_lines_from_bytes(&content);

    // Tree-sitter parse (if language supported and file within parse size limit)
    let (sa, comment_count, import_sites, coverage_kind) = if is_analyzable {
        if content.len() > max_parse_size_kb * 1024 {
            (None, 0, Vec::new(), FileCoverageKind::SkippedTooLarge)
        } else {
            match crate::analysis::parser::parse_file_from_content_detailed(&content, &lang) {
                ParseOutcome::Parsed(detailed) => {
                    let cl = detailed.analysis.comment_lines.unwrap_or(0);
                    (Some(detailed.analysis), cl, detailed.import_sites, FileCoverageKind::Parsed)
                }
                ParseOutcome::MissingGrammar(missing_lang) => {
                    (None, 0, Vec::new(), FileCoverageKind::MissingGrammar(missing_lang))
                }
                ParseOutcome::ParseFailed => {
                    (None, 0, Vec::new(), FileCoverageKind::ParseFailed)
                }
            }
        }
    } else if !lang.is_empty() && lang != "unknown" && content.len() <= max_parse_size_kb * 1024 {
        // Display-only language (e.g. json/yaml/toml/sql/dockerfile): parse for comment
        // counts if its grammar happens to be loaded, but never require a grammar.
        match crate::analysis::parser::parse_file_from_content_detailed(&content, &lang) {
            ParseOutcome::Parsed(detailed) => {
                let cl = detailed.analysis.comment_lines.unwrap_or(0);
                (Some(detailed.analysis), cl, Vec::new(), FileCoverageKind::SkippedNonSource)
            }
            ParseOutcome::MissingGrammar(_) | ParseOutcome::ParseFailed => {
                (None, 0, Vec::new(), FileCoverageKind::SkippedNonSource)
            }
        }
    } else {
        (None, 0, Vec::new(), FileCoverageKind::SkippedNonSource)
    };

    let total = lc.total;
    let blanks = lc.blanks;
    let comments = comment_count;
    let logic = total.saturating_sub(comments).saturating_sub(blanks);
    let funcs = sa
        .as_ref()
        .and_then(|s| s.functions.as_ref())
        .map_or(0, |v| v.len() as u32);

    Some(ScannedFile {
        node: FileNode {
            path: rel_str,
            name,
            is_dir: false,
            lines: total,
            logic,
            comments,
            blanks,
            funcs,
            mtime: collected.mtime,
            gs: String::new(),
            lang,
            sa,
            children: None,
        },
        coverage_kind,
        import_sites,
    })
}

/// Aggregate per-file scan outcomes into a deterministic `ScanCoverage`.
fn build_scan_coverage(
    scanned: &[ScannedFile],
    oversized: &[OversizedFile],
    file_cap_reached: bool,
) -> ScanCoverage {
    let mut coverage = ScanCoverage::default();
    let mut languages: BTreeMap<String, LanguageCoverage> = BTreeMap::new();
    let mut delegated_missing_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut failed_files: Vec<FailedParseFile> = Vec::new();
    let mut skipped_large_files: Vec<String> = Vec::new();

    for item in scanned {
        coverage.files_found += 1;
        let lang = &item.node.lang;
        match &item.coverage_kind {
            FileCoverageKind::SkippedNonSource => {
                coverage.files_skipped += 1;
            }
            FileCoverageKind::SkippedTooLarge => {
                coverage.source_files_found += 1;
                coverage.files_skipped += 1;
                skipped_large_files.push(item.node.path.clone());
                let entry = languages.entry(lang.clone()).or_insert_with(|| LanguageCoverage {
                    grammar_loaded: lang_registry::is_grammar_loaded(lang),
                    ..Default::default()
                });
                entry.found += 1;
                entry.skipped += 1;
            }
            FileCoverageKind::MissingGrammar(missing_lang) => {
                coverage.source_files_found += 1;
                coverage.files_skipped += 1;
                if missing_lang == lang {
                    let expected = lang_registry::expected_grammar_path(lang)
                        .to_string_lossy()
                        .to_string();
                    let entry = languages.entry(lang.clone()).or_insert_with(|| LanguageCoverage {
                        grammar_loaded: false,
                        expected_grammar_path: Some(expected),
                        ..Default::default()
                    });
                    entry.found += 1;
                    entry.skipped += 1;
                    entry.grammar_loaded = false;
                } else {
                    let entry = languages.entry(lang.clone()).or_insert_with(|| LanguageCoverage {
                        grammar_loaded: lang_registry::is_grammar_loaded(lang),
                        ..Default::default()
                    });
                    entry.found += 1;
                    entry.skipped += 1;
                    *delegated_missing_counts.entry(missing_lang.clone()).or_default() += 1;
                }
            }
            FileCoverageKind::Parsed => {
                coverage.source_files_found += 1;
                coverage.files_parsed += 1;
                let entry = languages.entry(lang.clone()).or_insert_with(|| LanguageCoverage {
                    grammar_loaded: true,
                    ..Default::default()
                });
                entry.found += 1;
                entry.parsed += 1;
            }
            FileCoverageKind::ParseFailed => {
                coverage.source_files_found += 1;
                coverage.files_failed += 1;
                let entry = languages.entry(lang.clone()).or_insert_with(|| LanguageCoverage {
                    grammar_loaded: lang_registry::is_grammar_loaded(lang),
                    ..Default::default()
                });
                entry.found += 1;
                entry.failed += 1;
                failed_files.push(FailedParseFile {
                    path: item.node.path.clone(),
                    language: lang.clone(),
                });
            }
        }
    }

    for ov in oversized {
        coverage.files_found += 1;
        coverage.files_skipped += 1;
        skipped_large_files.push(ov.rel_path.clone());
        if lang_registry::is_analyzable_language(&ov.lang) {
            coverage.source_files_found += 1;
            let loaded = lang_registry::is_grammar_loaded(&ov.lang);
            let expected = if loaded {
                None
            } else {
                Some(
                    lang_registry::expected_grammar_path(&ov.lang)
                        .to_string_lossy()
                        .to_string(),
                )
            };
            let entry = languages
                .entry(ov.lang.clone())
                .or_insert_with(|| LanguageCoverage {
                    grammar_loaded: loaded,
                    expected_grammar_path: expected,
                    ..Default::default()
                });
            entry.found += 1;
            entry.skipped += 1;
            if !loaded {
                entry.grammar_loaded = false;
            }
        }
    }

    failed_files.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.language.cmp(&b.language)));
    skipped_large_files.sort();
    skipped_large_files.dedup();

    let mut missing_grammars = Vec::new();
    let mut recorded_missing: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (lang, cov) in &languages {
        if !cov.grammar_loaded && cov.found > 0 {
            let extra = delegated_missing_counts.get(lang).copied().unwrap_or(0);
            let expected_path = cov
                .expected_grammar_path
                .clone()
                .unwrap_or_else(|| lang_registry::expected_grammar_path(lang).to_string_lossy().to_string());
            missing_grammars.push(MissingGrammar {
                language: lang.clone(),
                file_count: cov.found + extra,
                expected_path,
                load_error: lang_registry::plugin_load_error(lang).map(|s| s.to_string()),
            });
            recorded_missing.insert(lang.clone());
        }
    }
    for (missing_lang, count) in delegated_missing_counts {
        if !recorded_missing.contains(&missing_lang) {
            missing_grammars.push(MissingGrammar {
                language: missing_lang.clone(),
                file_count: count,
                expected_path: lang_registry::expected_grammar_path(&missing_lang)
                    .to_string_lossy()
                    .to_string(),
                load_error: lang_registry::plugin_load_error(&missing_lang).map(|s| s.to_string()),
            });
        }
    }
    missing_grammars.sort_by(|a, b| a.language.cmp(&b.language));

    coverage.languages = languages;
    coverage.missing_grammars = missing_grammars;
    coverage.failed_files = failed_files;
    coverage.skipped_large_files = skipped_large_files;
    coverage.file_cap_reached = file_cap_reached;
    coverage
}

/// Collect files, scan + parse each in parallel. One read per file, cancellable.
/// Replaces the old three-phase approach (collect → tokei → scan → parse).
#[allow(clippy::too_many_arguments)]
fn walk_and_scan_files(
    root: &Path,
    max_file_size: u64,
    max_parse_size_kb: usize,
    options: &ScanOptions,
    max_files: usize,
    scan_t0: std::time::Instant,
    emit: &dyn Fn(&str, u8),
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> (Vec<FileNode>, ScanCoverage, HashMap<String, Vec<ImportSite>>, Vec<String>) {
    emit("Collecting files\u{2026}", 5);
    let (collected_out, project_excludes) =
        collect_paths_with_cap(root, max_file_size * 1024, options, max_files);
    let total_files = collected_out.files.len();
    crate::debug_log!(
        "[scan] collect_paths: {:.1}ms ({} files, {} oversized, cap_reached={})",
        scan_t0.elapsed().as_secs_f64() * 1000.0,
        total_files,
        collected_out.oversized_files.len(),
        collected_out.file_cap_reached
    );

    emit(&format!("Scanning & parsing ({total_files} files)"), 15);

    // Parallel scan + parse per file with cancel check.
    // Progress is reported via atomic counter — the emit callback runs on
    // the main scan thread after rayon completes, not inside rayon workers.
    let scanned: Vec<ScannedFile> = collected_out
        .files
        .par_iter()
        .filter_map(|c| {
            if let Some(ct) = cancel {
                if ct.load(std::sync::atomic::Ordering::Relaxed) {
                    return None;
                }
            }
            scan_and_parse_file(c, root, max_parse_size_kb)
        })
        .collect();

    let coverage = build_scan_coverage(
        &scanned,
        &collected_out.oversized_files,
        collected_out.file_cap_reached,
    );
    let mut files = Vec::with_capacity(scanned.len());
    let mut import_sites_by_file: HashMap<String, Vec<ImportSite>> = HashMap::new();
    for item in scanned {
        if !item.import_sites.is_empty() {
            import_sites_by_file.insert(item.node.path.clone(), item.import_sites);
        }
        files.push(item.node);
    }

    crate::debug_log!(
        "[scan] scan_and_parse: {:.1}ms ({} files)",
        scan_t0.elapsed().as_secs_f64() * 1000.0,
        files.len()
    );
    emit(&format!("Scanned {total_files} files"), 50);
    (files, coverage, import_sites_by_file, project_excludes)
}

/// Apply git statuses to file nodes in-place.
fn apply_git_statuses(
    files: &mut [FileNode],
    root_path: &str,
    scan_t0: std::time::Instant,
    emit: &dyn Fn(&str, u8),
) {
    let total_files = files.len();
    emit(&format!("Git status ({total_files} files)"), 40);
    let git_statuses = crate::analysis::git::get_statuses(root_path);
    for file in files.iter_mut() {
        if let Some(gs) = git_statuses.get(&file.path) {
            file.gs = gs.clone();
        }
    }
    crate::debug_log!(
        "[scan] git_status: {:.1}ms",
        scan_t0.elapsed().as_secs_f64() * 1000.0
    );
}

/// Poll parse progress until completion, emitting progress updates.
/// Accepts the parse thread handle to detect panics — if the thread dies
/// before all work is done, we break instead of spinning forever. [C2 fix]
/// Context for the tree-building and graph-building phase of a scan.
struct BuildContext<'a> {
    root: &'a Path,
    max_call_targets: usize,
    scan_t0: std::time::Instant,
    emit: &'a dyn Fn(&str, u8),
    on_tree_ready: Option<&'a dyn Fn(Snapshot)>,
}

/// Build the file tree and emit a tree-ready snapshot, then build graphs.
fn build_tree_and_graphs(
    files: Vec<FileNode>,
    mut coverage: ScanCoverage,
    import_sites: &HashMap<String, Vec<ImportSite>>,
    excludes: Vec<String>,
    bctx: &BuildContext<'_>,
) -> ScanResult {
    // Use u64 to prevent overflow when summing line counts across many files. [ref:4e8f1175]
    let total_lines: u32 = files
        .iter()
        .map(|f| f.lines as u64)
        .sum::<u64>()
        .min(u32::MAX as u64) as u32;
    let total_files = files.len() as u32;
    let root_name = bctx
        .root
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    (bctx.emit)(&format!("Building tree ({total_files} files)"), 65);
    let (tree, total_dirs) = build_tree(files, &root_name);
    let tree = Arc::new(tree);

    if let Some(cb) = bctx.on_tree_ready {
        cb(Snapshot {
            root: Arc::clone(&tree),
            total_files,
            total_lines,
            total_dirs,
            call_graph: Vec::new(),
            import_graph: Vec::new(),
            inherit_graph: Vec::new(),
            entry_points: Vec::new(),
            exec_depth: HashMap::new(),
        });
    }

    crate::debug_log!(
        "[scan] tree_ready sent at: {:.1}ms",
        bctx.scan_t0.elapsed().as_secs_f64() * 1000.0
    );
    (bctx.emit)(
        &format!("Building graphs ({total_files} files, {total_dirs} dirs)"),
        85,
    );
    let flat_files = crate::core::snapshot::flatten_files_ref(&tree);
    let gr = crate::analysis::graph::build_graphs_with_sites(
        &flat_files,
        Some(bctx.root),
        bctx.max_call_targets,
        Some(import_sites),
    );
    coverage.missing_tsconfig_extends = gr.missing_tsconfig_extends;

    crate::debug_log!(
        "[scan] build_graphs done at: {:.1}ms | {} import, {} call, {} inherit edges",
        bctx.scan_t0.elapsed().as_secs_f64() * 1000.0,
        gr.import_edges.len(),
        gr.call_edges.len(),
        gr.inherit_edges.len()
    );
    (bctx.emit)("Done", 100);

    ScanResult {
        snapshot: Snapshot {
            root: tree,
            total_files,
            total_lines,
            total_dirs,
            call_graph: gr.call_edges,
            import_graph: gr.import_edges,
            inherit_graph: gr.inherit_edges,
            entry_points: gr.entry_points,
            exec_depth: gr.exec_depth,
        },
        coverage,
        unresolved_internal: gr.unresolved_internal,
        excludes,
    }
}

/// Main scan function: collect files, scan + parse each in parallel, build tree + graphs.
/// Single read per file — no tokei dependency, immediate cancellation between files.
pub fn scan_directory(
    root_path: &str,
    on_progress: Option<&dyn Fn(ScanProgress)>,
    on_tree_ready: Option<&dyn Fn(Snapshot)>,
    limits: &ScanLimits,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScanResult, AppError> {
    scan_directory_with_options(
        root_path,
        on_progress,
        on_tree_ready,
        limits,
        &ScanOptions::default(),
        cancel,
    )
}

/// Scan a directory with explicit `ScanOptions` (e.g. `tracked_only`).
pub fn scan_directory_with_options(
    root_path: &str,
    on_progress: Option<&dyn Fn(ScanProgress)>,
    on_tree_ready: Option<&dyn Fn(Snapshot)>,
    limits: &ScanLimits,
    options: &ScanOptions,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScanResult, AppError> {
    scan_directory_with_cap(
        root_path,
        on_progress,
        on_tree_ready,
        limits,
        options,
        MAX_FILES,
        cancel,
    )
}

/// Internal entry point allowing an explicit `max_files` cap (defaults to `MAX_FILES` = 100,000).
pub(crate) fn scan_directory_with_cap(
    root_path: &str,
    on_progress: Option<&dyn Fn(ScanProgress)>,
    on_tree_ready: Option<&dyn Fn(Snapshot)>,
    limits: &ScanLimits,
    options: &ScanOptions,
    max_files: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScanResult, AppError> {
    let scan_t0 = std::time::Instant::now();
    let root = Path::new(root_path);
    if !root.exists() || !root.is_dir() {
        return Err(AppError::Path(format!(
            "Not a valid directory: {}",
            root_path
        )));
    }

    let emit = |step: &str, pct: u8| {
        if let Some(cb) = on_progress {
            cb(ScanProgress {
                step: step.into(),
                pct,
            });
        }
    };

    // Single pass: collect + scan + parse per file (no tokei, no separate parse phase)
    let (mut files, coverage, import_sites, excludes) = walk_and_scan_files(
        root,
        limits.max_file_size_kb,
        limits.max_parse_size_kb,
        options,
        max_files,
        scan_t0,
        &emit,
        cancel,
    );

    // Check cancel
    if let Some(ct) = cancel {
        if ct.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(AppError::Scan("Scan cancelled".into()));
        }
    }

    apply_git_statuses(&mut files, root_path, scan_t0, &emit);

    let bctx = BuildContext {
        root,
        max_call_targets: limits.max_call_targets,
        scan_t0,
        emit: &emit,
        on_tree_ready,
    };
    Ok(build_tree_and_graphs(files, coverage, &import_sites, excludes, &bctx))
}

/// Re-exports for convenient access.
pub use self::common::{
    FailedParseFile, LanguageCoverage, MissingGrammar, MissingTsConfigExtends, ScanCoverage,
    ScanCoverageError, ScanOptions, ScanResult, UnresolvedImport, UnresolvedImportKind,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::snapshot::flatten_files_ref;
    use std::process::Command;

    fn default_limits() -> ScanLimits {
        ScanLimits {
            max_file_size_kb: 2048,
            max_parse_size_kb: 512,
            max_call_targets: 5,
        }
    }

    fn unique_tmp(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sentrux_scan_test_{}_{}",
            label,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .expect("git command should run");
        assert!(status.success(), "git {:?} failed", args);
    }

    #[test]
    fn git_scan_includes_untracked_skips_ignored_and_handles_deleted_files() {
        let tmp = unique_tmp("git_untracked_deleted");
        fs::create_dir_all(tmp.join("src")).unwrap();
        fs::write(tmp.join(".gitignore"), "ignored.ts\n").unwrap();
        fs::write(tmp.join("src/tracked.ts"), "export function alpha() { return 1; }\n").unwrap();
        fs::write(tmp.join("src/deleted.ts"), "export function gone() { return 2; }\n").unwrap();

        git(&tmp, &["init", "-q"]);
        git(&tmp, &["add", "."]);
        git(&tmp, &["commit", "-q", "-m", "initial"]);

        // Add untracked file (not ignored), add gitignored file, and delete tracked file on disk.
        fs::write(
            tmp.join("src/untracked.ts"),
            "import { alpha } from './tracked';\nexport const beta = alpha();\n",
        )
        .unwrap();
        fs::write(tmp.join("ignored.ts"), "export const secret = 42;\n").unwrap();
        fs::remove_file(tmp.join("src/deleted.ts")).unwrap();

        // Default scan: includes tracked + untracked, excludes gitignored, survives deleted file.
        let default_res = scan_directory_with_options(
            tmp.to_str().unwrap(),
            None,
            None,
            &default_limits(),
            &ScanOptions { tracked_only: false, ..Default::default() },
            None,
        )
        .expect("default git scan succeeds");
        let default_paths: Vec<String> = flatten_files_ref(&default_res.snapshot.root)
            .into_iter()
            .map(|f| f.path.clone())
            .collect();
        assert!(default_paths.contains(&"src/tracked.ts".to_string()));
        assert!(default_paths.contains(&"src/untracked.ts".to_string()));
        assert!(!default_paths.contains(&"ignored.ts".to_string()));
        assert!(!default_paths.contains(&"src/deleted.ts".to_string()));

        // --tracked-only scan: excludes untracked, still survives deleted file.
        let tracked_res = scan_directory_with_options(
            tmp.to_str().unwrap(),
            None,
            None,
            &default_limits(),
            &ScanOptions { tracked_only: true, ..Default::default() },
            None,
        )
        .expect("tracked-only git scan succeeds");
        let tracked_paths: Vec<String> = flatten_files_ref(&tracked_res.snapshot.root)
            .into_iter()
            .map(|f| f.path.clone())
            .collect();
        assert!(tracked_paths.contains(&"src/tracked.ts".to_string()));
        assert!(!tracked_paths.contains(&"src/untracked.ts".to_string()));
        assert!(!tracked_paths.contains(&"src/deleted.ts".to_string()));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn non_git_scan_scopes_ignored_dirs_per_language_preserving_lib() {
        let tmp = unique_tmp("per_lang_ignored_dirs");
        fs::create_dir_all(tmp.join("web/src/lib")).unwrap();
        fs::create_dir_all(tmp.join("lib")).unwrap();
        fs::create_dir_all(tmp.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(tmp.join("dist")).unwrap();

        fs::write(tmp.join("web/src/lib/util.ts"), "export const x = 1;\n").unwrap();
        fs::write(tmp.join("lib/shard.cr"), "def shard_fn\n  1\nend\n").unwrap();
        fs::write(tmp.join("node_modules/pkg/index.ts"), "export const y = 2;\n").unwrap();
        fs::write(tmp.join("dist/bundle.js"), "export const z = 3;\n").unwrap();
        fs::write(tmp.join("dist/helper.py"), "def helper():\n    return 4\n").unwrap();

        let res = scan_directory(
            tmp.to_str().unwrap(),
            None,
            None,
            &default_limits(),
            None,
        )
        .expect("non-git scan succeeds");

        let paths: Vec<String> = flatten_files_ref(&res.snapshot.root)
            .into_iter()
            .map(|f| f.path.clone())
            .collect();

        // Crystal/Pascal ignoring `lib` must NOT hide TypeScript files under `web/src/lib/`.
        assert!(
            paths.contains(&"web/src/lib/util.ts".to_string()),
            "TS file under lib/ must be kept, got {:?}",
            paths
        );
        // JS ignoring `dist` must NOT hide Python files under `dist/`.
        assert!(
            paths.contains(&"dist/helper.py".to_string()),
            "Python file under dist/ must be kept, got {:?}",
            paths
        );
        // Each language's own ignored_dirs still applies to files of that language.
        assert!(!paths.contains(&"lib/shard.cr".to_string()));
        assert!(!paths.contains(&"node_modules/pkg/index.ts".to_string()));
        assert!(!paths.contains(&"dist/bundle.js".to_string()));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn coverage_validation_distinguishes_missing_grammar_parse_failure_and_empty_repo() {
        // 1. Missing grammar error names language, count, path, and both resolutions.
        let mut cov = ScanCoverage {
            files_found: 3,
            files_parsed: 0,
            files_skipped: 3,
            files_failed: 0,
            source_files_found: 3,
            languages: BTreeMap::new(),
            missing_grammars: vec![MissingGrammar {
                language: "typescript".into(),
                file_count: 3,
                expected_path: "/opt/plugins/typescript/grammars/linux-x86_64.so".into(),
                load_error: None,
            }],
            failed_files: vec![],
            skipped_large_files: vec![],
            file_cap_reached: false,
            missing_tsconfig_extends: vec![],
        };
        let err = cov.validate("/repo").unwrap_err().to_string();
        assert!(err.contains("typescript"), "{err}");
        assert!(err.contains("3 files"), "{err}");
        assert!(err.contains("/opt/plugins/typescript/grammars/linux-x86_64.so"), "{err}");
        assert!(err.contains("Install the grammar"), "{err}");
        assert!(err.contains("sentrux plugin add typescript"), "{err}");
        assert!(err.contains(".sentrux/exclude"), "{err}");

        // 2. Parser returning no tree is reported as a failure.
        cov.missing_grammars.clear();
        cov.files_failed = 1;
        cov.files_parsed = 2;
        cov.failed_files.push(FailedParseFile {
            path: "src/unparseable.ts".into(),
            language: "typescript".into(),
        });
        let err = cov.validate("/repo").unwrap_err().to_string();
        assert!(err.contains("no syntax tree"), "{err}");
        assert!(err.contains("src/unparseable.ts"), "{err}");

        // 3. No source files of a known language gets its own clear message.
        let empty = ScanCoverage {
            files_found: 2,
            files_parsed: 0,
            files_skipped: 2,
            files_failed: 0,
            source_files_found: 0,
            languages: BTreeMap::new(),
            missing_grammars: vec![],
            failed_files: vec![],
            skipped_large_files: vec![],
            file_cap_reached: false,
            missing_tsconfig_extends: vec![],
        };
        let err = empty.validate("/docs-only").unwrap_err().to_string();
        assert!(err.contains("no source files of a known language"), "{err}");

        // 4. Known source files found, grammars loaded, yet 0 parsed (e.g. all oversized).
        let none_parsed = ScanCoverage {
            files_found: 2,
            files_parsed: 0,
            files_skipped: 2,
            files_failed: 0,
            source_files_found: 2,
            languages: BTreeMap::new(),
            missing_grammars: vec![],
            failed_files: vec![],
            skipped_large_files: vec!["src/a.ts".into(), "src/b.ts".into()],
            file_cap_reached: false,
            missing_tsconfig_extends: vec![],
        };
        let err = none_parsed.validate("/huge").unwrap_err().to_string();
        assert!(err.contains("no files could be parsed"), "{err}");
    }

    #[test]
    fn syntax_error_file_that_produces_tree_is_not_a_parse_failure() {
        assert!(
            lang_registry::is_grammar_loaded("typescript"),
            "typescript grammar must be loaded for syntax error scan test"
        );
        let tmp = unique_tmp("syntax_err");
        fs::create_dir_all(tmp.join("src")).unwrap();
        // Deliberate syntax error — tree-sitter still produces a tree with ERROR nodes.
        fs::write(
            tmp.join("src/broken.ts"),
            "export function broken( {\n  return 1 + ;\n",
        )
        .unwrap();

        let res = scan_directory(
            tmp.to_str().unwrap(),
            None,
            None,
            &default_limits(),
            None,
        )
        .expect("scan succeeds");

        assert_eq!(res.coverage.files_parsed, 1);
        assert_eq!(res.coverage.files_failed, 0);
        assert!(res.coverage.validate(tmp.to_str().unwrap()).is_ok());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn oversized_files_are_counted_and_listed_as_skipped() {
        assert!(
            lang_registry::is_grammar_loaded("typescript"),
            "typescript grammar must be loaded for oversized file coverage test"
        );

        let limits = ScanLimits {
            max_file_size_kb: 4,
            max_parse_size_kb: 1,
            max_call_targets: 5,
        };

        for is_git in [false, true] {
            let tmp = unique_tmp(if is_git { "oversized_git" } else { "oversized_walk" });
            fs::create_dir_all(tmp.join("src")).unwrap();
            fs::write(tmp.join("src/small.ts"), "export const ok = 1;\n").unwrap();
            // > 1 KB (exceeds max_parse_size_kb) and <= 4 KB
            fs::write(
                tmp.join("src/medium_parse_skip.ts"),
                format!("export const m = '{}';\n", "a".repeat(2000)),
            )
            .unwrap();
            // > 4 KB (exceeds max_file_size_kb)
            fs::write(
                tmp.join("src/huge_file_skip.ts"),
                format!("export const h = '{}';\n", "b".repeat(6000)),
            )
            .unwrap();

            if is_git {
                git(&tmp, &["init", "-q"]);
                git(&tmp, &["add", "."]);
                git(&tmp, &["commit", "-q", "-m", "initial"]);
            }

            let res = scan_directory_with_options(
                tmp.to_str().unwrap(),
                None,
                None,
                &limits,
                &ScanOptions { tracked_only: false, ..Default::default() },
                None,
            )
            .expect("scan succeeds");

            assert_eq!(res.coverage.files_found, 3, "is_git={is_git} cov={:?}", res.coverage);
            assert_eq!(res.coverage.files_parsed, 1, "is_git={is_git} cov={:?}", res.coverage);
            assert_eq!(res.coverage.files_skipped, 2, "is_git={is_git} cov={:?}", res.coverage);
            assert_eq!(
                res.coverage.skipped_large_files,
                vec![
                    "src/huge_file_skip.ts".to_string(),
                    "src/medium_parse_skip.ts".to_string()
                ],
                "is_git={is_git}"
            );
            let ts_cov = res.coverage.languages.get("typescript").expect("typescript coverage");
            assert_eq!(ts_cov.found, 3);
            assert_eq!(ts_cov.parsed, 1);
            assert_eq!(ts_cov.skipped, 2);

            let line = res.coverage.summary_line();
            assert!(line.contains("2 skipped (size limit)"), "line={line}");
            assert!(line.contains("src/huge_file_skip.ts"), "line={line}");
            assert!(line.contains("src/medium_parse_skip.ts"), "line={line}");

            let _ = fs::remove_dir_all(&tmp);
        }
    }

    #[test]
    fn reaching_file_cap_marks_coverage_and_fails_gate() {
        assert!(
            lang_registry::is_grammar_loaded("typescript"),
            "typescript grammar must be loaded for file cap test"
        );

        for is_git in [false, true] {
            let tmp = unique_tmp(if is_git { "cap_git" } else { "cap_walk" });
            fs::create_dir_all(tmp.join("src")).unwrap();
            for i in 0..5 {
                fs::write(
                    tmp.join(format!("src/mod_{i}.ts")),
                    format!("export const v{i} = {i};\n"),
                )
                .unwrap();
            }

            if is_git {
                git(&tmp, &["init", "-q"]);
                git(&tmp, &["add", "."]);
                git(&tmp, &["commit", "-q", "-m", "initial"]);
            }

            let res = scan_directory_with_cap(
                tmp.to_str().unwrap(),
                None,
                None,
                &default_limits(),
                &ScanOptions { tracked_only: false, ..Default::default() },
                3,
                None,
            )
            .expect("scan succeeds");

            assert!(res.coverage.file_cap_reached, "is_git={is_git} should mark cap reached");
            assert!(res.coverage.summary_line().contains("file cap reached"));
            assert!(res.coverage.validate_parse(tmp.to_str().unwrap()).is_ok());
            let gate_err = res
                .coverage
                .validate_gate(tmp.to_str().unwrap())
                .unwrap_err()
                .to_string();
            assert!(gate_err.contains("file cap reached"), "gate_err={gate_err}");
            assert!(gate_err.contains("100000"), "gate_err={gate_err}");

            let _ = fs::remove_dir_all(&tmp);
        }
    }
}
