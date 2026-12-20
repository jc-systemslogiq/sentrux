//! Shared types and utilities for scanner and scanner_rescan.
//!
//! Extracted to break the circular dependency between scanner.rs and scanner_rescan.rs.
//! Both modules import from here instead of from each other.

use crate::core::snapshot::Snapshot;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

pub(crate) const MAX_FILES: usize = 100_000;

fn is_zero(v: &usize) -> bool {
    *v == 0
}

/// Classification of an unresolved internal import specifier.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedImportKind {
    Relative,
    Alias,
    Workspace,
}

impl UnresolvedImportKind {
    pub fn as_str(self) -> &'static str {
        match self {
            UnresolvedImportKind::Relative => "relative",
            UnresolvedImportKind::Alias => "alias",
            UnresolvedImportKind::Workspace => "workspace",
        }
    }
}

/// An internal import (relative, alias, or workspace) that resolved to no file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnresolvedImport {
    pub file: String,
    pub line: u32,
    pub specifier: String,
    pub kind: UnresolvedImportKind,
}

/// Per-language parsing coverage summary.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LanguageCoverage {
    pub found: usize,
    pub parsed: usize,
    pub skipped: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failed: usize,
    pub grammar_loaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_grammar_path: Option<String>,
}

/// Details for an analyzable language found in a scan whose grammar is not loaded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MissingGrammar {
    pub language: String,
    pub file_count: usize,
    pub expected_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_error: Option<String>,
}

/// A file for which the tree-sitter parser returned no syntax tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailedParseFile {
    pub path: String,
    pub language: String,
}

/// A missing local or workspace `tsconfig.json` / `jsconfig.json` `extends` target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MissingTsConfigExtends {
    /// Expected repo-relative path to the missing parent config.
    pub missing_path: String,
    /// Repo-relative paths of config files that depend on this missing target.
    pub needed_by: Vec<String>,
    /// Number of bare imports from files governed by those configs that resolved to nothing.
    pub unresolved_bare_imports: usize,
}

/// Coverage metrics collected during a directory scan.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScanCoverage {
    /// Total files collected by the scanner (including files skipped for size limits).
    pub files_found: usize,
    /// Total analyzable source files successfully parsed into a syntax tree.
    pub files_parsed: usize,
    /// Total collected files not parsed (non-source/display-only, too large, or missing grammar).
    pub files_skipped: usize,
    /// Total analyzable source files for which the parser returned no syntax tree.
    pub files_failed: usize,
    /// Total collected files belonging to known analyzable languages.
    pub source_files_found: usize,
    /// Per-language breakdown for known analyzable languages.
    pub languages: BTreeMap<String, LanguageCoverage>,
    /// Analyzable languages found in the scan whose grammar is not loaded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_grammars: Vec<MissingGrammar>,
    /// Files where the tree-sitter parser returned no syntax tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_files: Vec<FailedParseFile>,
    /// Files skipped because they exceeded the file size or parse size limit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_large_files: Vec<String>,
    /// True when the scan hit the `MAX_FILES` (100,000) file cap.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub file_cap_reached: bool,
    /// Missing local or workspace `tsconfig.json` / `jsconfig.json` `extends` targets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_tsconfig_extends: Vec<MissingTsConfigExtends>,
}

/// Error returned when a CLI scan cannot be trusted to pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanCoverageError {
    MissingGrammars {
        missing: Vec<MissingGrammar>,
        failed_files: Vec<FailedParseFile>,
    },
    ParseFailures {
        failed_files: Vec<FailedParseFile>,
    },
    NoKnownSourceFiles {
        scan_path: String,
        non_source_files: usize,
    },
    NoFilesParsed {
        scan_path: String,
        source_files_found: usize,
        files_skipped: usize,
    },
    MissingTsConfigExtends {
        missing: Vec<MissingTsConfigExtends>,
    },
    FileCapReached {
        max_files: usize,
        files_found: usize,
    },
}

impl fmt::Display for ScanCoverageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScanCoverageError::MissingGrammars { missing, failed_files } => {
                writeln!(f, "Error: missing grammar(s) for detected language(s):")?;
                for m in missing {
                    let noun = if m.file_count == 1 { "file" } else { "files" };
                    write!(
                        f,
                        "  - {}: {} {} found, expected grammar at {}",
                        m.language, m.file_count, noun, m.expected_path
                    )?;
                    if let Some(err) = &m.load_error {
                        write!(f, " ({err})")?;
                    }
                    writeln!(f)?;
                }
                if !failed_files.is_empty() {
                    writeln!(
                        f,
                        "\nAdditionally, the parser returned no syntax tree for {} file(s):",
                        failed_files.len()
                    )?;
                    write_failed_files_sample(f, failed_files)?;
                }
                writeln!(f)?;
                writeln!(f, "How to resolve:")?;
                let install_cmd = if missing.len() == 1 {
                    format!("sentrux plugin add {}", missing[0].language)
                } else {
                    "sentrux plugin add <language>".to_string()
                };
                writeln!(
                    f,
                    "  1. Install the grammar (e.g. `{install_cmd}` or `sentrux plugin add-standard`, or place the compiled grammar at the expected path above), or"
                )?;
                write!(f, "  2. Exclude those files in `.sentrux/exclude`.")
            }
            ScanCoverageError::ParseFailures { failed_files } => {
                writeln!(
                    f,
                    "Error: parser returned no syntax tree for {} file(s):",
                    failed_files.len()
                )?;
                write_failed_files_sample(f, failed_files)
            }
            ScanCoverageError::NoKnownSourceFiles { scan_path, non_source_files } => {
                if *non_source_files == 0 {
                    write!(
                        f,
                        "Error: no source files of a known language were found in {scan_path} (no scannable files present)."
                    )
                } else {
                    write!(
                        f,
                        "Error: no source files of a known language were found in {scan_path} (found {non_source_files} non-source file(s))."
                    )
                }
            }
            ScanCoverageError::NoFilesParsed {
                scan_path,
                source_files_found,
                files_skipped,
            } => {
                write!(
                    f,
                    "Error: no files could be parsed in {scan_path} ({source_files_found} source file(s) found, {files_skipped} skipped)."
                )
            }
            ScanCoverageError::MissingTsConfigExtends { missing } => {
                writeln!(f, "Error: missing tsconfig extends target(s):")?;
                for item in missing {
                    let noun = if item.unresolved_bare_imports == 1 {
                        "bare import"
                    } else {
                        "bare imports"
                    };
                    writeln!(
                        f,
                        "  - {} (needed by {}; {} {} resolved to nothing)",
                        item.missing_path,
                        item.needed_by.join(", "),
                        item.unresolved_bare_imports,
                        noun
                    )?;
                }
                write!(
                    f,
                    "\nTo resolve: generate it or fix the path in the config(s) above."
                )
            }
            ScanCoverageError::FileCapReached { max_files, files_found } => {
                write!(
                    f,
                    "Error: file cap reached ({max_files} files; {files_found} found) — scan results are incomplete. Exclude generated or vendor directories in `.sentrux/exclude`."
                )
            }
        }
    }
}

fn write_failed_files_sample(f: &mut fmt::Formatter<'_>, failed_files: &[FailedParseFile]) -> fmt::Result {
    const MAX_SHOWN: usize = 20;
    for item in failed_files.iter().take(MAX_SHOWN) {
        writeln!(f, "  - {} ({})", item.path, item.language)?;
    }
    if failed_files.len() > MAX_SHOWN {
        writeln!(f, "  ... and {} more", failed_files.len() - MAX_SHOWN)?;
    }
    Ok(())
}

fn to_warning_message(err: &ScanCoverageError) -> String {
    let text = err.to_string();
    if let Some(rest) = text.strip_prefix("Error: ") {
        format!("Warning: {rest}")
    } else {
        format!("Warning: {text}")
    }
}

impl ScanCoverage {
    /// Validate that every detected analyzable language has a loaded grammar and
    /// files actually parsed cleanly (used by JSON reports and as the first stage of gates).
    pub fn validate_parse(&self, scan_path: &str) -> Result<(), ScanCoverageError> {
        if !self.missing_grammars.is_empty() {
            return Err(ScanCoverageError::MissingGrammars {
                missing: self.missing_grammars.clone(),
                failed_files: self.failed_files.clone(),
            });
        }
        if !self.failed_files.is_empty() {
            return Err(ScanCoverageError::ParseFailures {
                failed_files: self.failed_files.clone(),
            });
        }
        if self.source_files_found == 0 {
            return Err(ScanCoverageError::NoKnownSourceFiles {
                scan_path: scan_path.to_string(),
                non_source_files: self.files_found,
            });
        }
        if self.files_parsed == 0 {
            return Err(ScanCoverageError::NoFilesParsed {
                scan_path: scan_path.to_string(),
                source_files_found: self.source_files_found,
                files_skipped: self.files_skipped,
            });
        }
        Ok(())
    }

    /// Full gate validation for `check` and `gate`: parse coverage plus missing
    /// tsconfig `extends` targets and the 100,000-file cap.
    pub fn validate_gate(&self, scan_path: &str) -> Result<(), ScanCoverageError> {
        self.validate_parse(scan_path)?;
        if !self.missing_tsconfig_extends.is_empty() {
            return Err(ScanCoverageError::MissingTsConfigExtends {
                missing: self.missing_tsconfig_extends.clone(),
            });
        }
        if self.file_cap_reached {
            return Err(ScanCoverageError::FileCapReached {
                max_files: MAX_FILES,
                files_found: self.files_found,
            });
        }
        Ok(())
    }

    /// Validate that the scan can be trusted for `check`/`gate`.
    pub fn validate(&self, scan_path: &str) -> Result<(), ScanCoverageError> {
        self.validate_gate(scan_path)
    }

    /// Non-parse gate errors (missing tsconfig `extends` and file cap).
    pub fn gate_errors(&self) -> Vec<ScanCoverageError> {
        let mut out = Vec::new();
        if !self.missing_tsconfig_extends.is_empty() {
            out.push(ScanCoverageError::MissingTsConfigExtends {
                missing: self.missing_tsconfig_extends.clone(),
            });
        }
        if self.file_cap_reached {
            out.push(ScanCoverageError::FileCapReached {
                max_files: MAX_FILES,
                files_found: self.files_found,
            });
        }
        out
    }

    /// Non-parse gate warnings (missing tsconfig `extends` and file cap).
    pub fn gate_warnings(&self) -> Vec<String> {
        self.gate_errors()
            .iter()
            .map(to_warning_message)
            .collect()
    }

    /// All human-readable coverage warnings for advisory text commands.
    pub fn warnings(&self, scan_path: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Err(err) = self.validate_parse(scan_path) {
            out.push(to_warning_message(&err));
        }
        out.extend(self.gate_warnings());
        out
    }

    /// Format a compact single-line human-readable coverage summary.
    pub fn summary_line(&self) -> String {
        let mut langs: Vec<(&String, &LanguageCoverage)> = self.languages.iter().collect();
        langs.sort_by(|a, b| b.1.found.cmp(&a.1.found).then_with(|| a.0.cmp(b.0)));

        let lang_parts: Vec<String> = langs
            .into_iter()
            .map(|(lang, c)| {
                let mut notes = Vec::new();
                if !c.grammar_loaded {
                    notes.push("missing grammar".to_string());
                } else if c.skipped > 0 {
                    notes.push(format!("{} skipped", c.skipped));
                }
                if c.failed > 0 {
                    notes.push(format!("{} failed", c.failed));
                }
                if notes.is_empty() {
                    format!("{}: {}/{}", lang, c.parsed, c.found)
                } else {
                    format!("{}: {}/{} [{}]", lang, c.parsed, c.found, notes.join(", "))
                }
            })
            .collect();

        let failed_part = if self.files_failed > 0 {
            format!(", {} failed", self.files_failed)
        } else {
            String::new()
        };

        let mut line = if lang_parts.is_empty() {
            format!(
                "Coverage: {} found, {} parsed, {} skipped{}",
                self.files_found, self.files_parsed, self.files_skipped, failed_part
            )
        } else {
            format!(
                "Coverage: {} found, {} parsed, {} skipped{} ({})",
                self.files_found,
                self.files_parsed,
                self.files_skipped,
                failed_part,
                lang_parts.join(", ")
            )
        };

        if !self.skipped_large_files.is_empty() {
            const MAX_LISTED: usize = 5;
            let shown: Vec<&str> = self
                .skipped_large_files
                .iter()
                .take(MAX_LISTED)
                .map(|s| s.as_str())
                .collect();
            let extra = self.skipped_large_files.len().saturating_sub(MAX_LISTED);
            if extra > 0 {
                line.push_str(&format!(
                    "; {} skipped (size limit): {} (+{} more)",
                    self.skipped_large_files.len(),
                    shown.join(", "),
                    extra
                ));
            } else {
                line.push_str(&format!(
                    "; {} skipped (size limit): {}",
                    self.skipped_large_files.len(),
                    shown.join(", ")
                ));
            }
        }

        if !self.missing_tsconfig_extends.is_empty() {
            let parts: Vec<String> = self
                .missing_tsconfig_extends
                .iter()
                .map(|m| {
                    let noun = if m.unresolved_bare_imports == 1 {
                        "unresolved bare import"
                    } else {
                        "unresolved bare imports"
                    };
                    format!(
                        "{} (needed by {}, {} {})",
                        m.missing_path,
                        m.needed_by.join(", "),
                        m.unresolved_bare_imports,
                        noun
                    )
                })
                .collect();
            line.push_str(&format!("; missing tsconfig extends: {}", parts.join(", ")));
        }

        if self.file_cap_reached {
            line.push_str(&format!("; file cap reached ({MAX_FILES} files)"));
        }

        line
    }
}

/// Optional scan behavior flags.
#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// When true, only scan git-tracked files (`git ls-files -z`).
    /// When false (default), include untracked files not ignored by git.
    pub tracked_only: bool,
    /// Optional override for project exclude patterns (instead of reading `<root>/.sentrux/{exclude,ignore}`).
    pub exclude_overrides: Option<Vec<String>>,
    /// Optional explicit list of repo-relative file paths to scan (for materialized git trees).
    pub explicit_files: Option<Vec<String>>,
}

/// Normalize a path to forward slashes. Called at every entry point where
/// OS paths become string keys. All downstream code uses `/` only.
#[inline]
pub(crate) fn normalize_path(path: std::borrow::Cow<'_, str>) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    }
}

/// Interface for scanning a directory into a structured snapshot.
/// Enables alternative implementations for testing or cached scanning.
pub trait DirectoryScanner {
    /// Scan a directory and produce a snapshot of its structure and dependencies.
    fn scan(
        &self,
        root: &Path,
        max_file_size_kb: u64,
        max_parse_size_kb: u64,
    ) -> Result<ScanResult, crate::core::types::AppError>;
}

/// Return type that bundles the scan result.
pub struct ScanResult {
    /// The complete snapshot produced by the scan
    pub snapshot: Snapshot,
    /// Per-file and per-language parse coverage recorded during the scan
    pub coverage: ScanCoverage,
    /// Internal imports (relative, alias, workspace) that resolved to nothing
    pub unresolved_internal: Vec<UnresolvedImport>,
    /// Canonicalized project exclude patterns applied during this scan
    pub excludes: Vec<String>,
}

/// Resource limits for scanning — always passed together across scan functions.
#[derive(Debug, Clone, Copy)]
pub struct ScanLimits {
    /// Maximum file size in KB to include in scan
    pub max_file_size_kb: u64,
    /// Maximum file size in KB for structural parsing
    pub max_parse_size_kb: usize,
    /// Maximum call targets per call name before skipping
    pub max_call_targets: usize,
}

/// Detect language from file extension — delegates to lang_registry,
/// with fallback for non-parseable languages (display-only).
/// Also checks filename for extensionless files like Dockerfile.
pub(crate) fn detect_lang(path: &Path) -> String {
    // Check filename first for extensionless files (Dockerfile, Makefile, etc.)
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if let Some(lang) = crate::analysis::lang_registry::detect_lang_from_filename(name) {
            return lang.to_string();
        }
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => crate::analysis::lang_registry::detect_lang_from_ext(ext),
        None => "unknown".into(),
    }
}

/// Global ignored dirs (OS/tool artifacts, not language-specific).
/// Language-specific ignored dirs come from plugin.toml [semantics.project]
/// and are applied only to files of that language via `should_ignore_path_for_lang`.
const GLOBAL_IGNORED_DIRS: &[&str] = &[
    ".git",
    ".DS_Store",
    ".claude",
    ".cognitive",
    ".beemem",
    "lib64",
    "include",
];

/// Extensions to ignore
const IGNORED_EXTENSIONS: &[&str] = &[
    "pyc",
    "pyo",
    "swp",
    "swo",
    "tmp",
    "bak",
    "orig",
    "db",
    "sqlite",
    "sqlite3",
    "o",
    "so",
    "dylib",
    "a",
    "dll",
    "exe",
    "wasm",
    "class",
    "jar",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "ico",
    "svg",
    "mp3",
    "mp4",
    "wav",
    "webp",
    "zip",
    "tar",
    "gz",
    "bz2",
    "xz",
    "7z",
    "rar",
    "lock",
    "parquet",
    "csv",
    "tsv",
    "h5",
    "hdf5",
    "pkl",
    "pickle",
    "npy",
    "npz",
    "bin",
    "dat",
    "pack",
    "idx",
    "onnx",
    "pt",
    "pth",
    "safetensors",
    "gguf",
    "log",
    "pdf",
    "dmg",
];

/// Check if a directory name should always be ignored during scanning
/// (OS/VCS/tool directories only — never merged across language plugins).
pub(crate) fn should_ignore_dir(name: &str) -> bool {
    GLOBAL_IGNORED_DIRS.contains(&name)
}

/// Check if a repo-relative file path falls under an ignored directory declared
/// by its own language plugin. Only parent directory segments are checked, and
/// another language's `ignored_dirs` never hides this file.
pub(crate) fn should_ignore_path_for_lang(rel_path: &str, lang: &str) -> bool {
    if lang.is_empty() || lang == "unknown" {
        return false;
    }
    let ignored = crate::analysis::lang_registry::ignored_dirs_for_lang(lang);
    if ignored.is_empty() {
        return false;
    }
    let mut segments = rel_path.split('/').peekable();
    while let Some(seg) = segments.next() {
        if segments.peek().is_none() {
            break; // filename itself, not a directory
        }
        if !seg.is_empty() && ignored.contains(&seg) {
            return true;
        }
    }
    false
}

/// Check if a file should be ignored based on its extension.
pub(crate) fn should_ignore_file(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if IGNORED_EXTENSIONS.contains(&ext) {
            return true;
        }
    }
    false
}

/// Normalize, sort, and deduplicate a list of exclude patterns into canonical form.
pub fn canonicalize_excludes(patterns: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = patterns
        .into_iter()
        .map(|p| normalize_exclude_pattern(p.trim()))
        .filter(|p| !p.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Load and canonicalize project-local scan exclusions from `.sentrux/exclude` and `.sentrux/ignore`.
pub fn load_project_excludes_canonical(root: &Path) -> Vec<String> {
    canonicalize_excludes(load_project_excludes(root))
}

/// Load project-local scan exclusions.
///
/// Each line in `.sentrux/exclude` or `.sentrux/ignore` is a repo-relative path
/// or gitignore-style glob using `*`, `?`, and `**`.
/// Blank lines and comments are ignored. Directory entries should end in `/`;
/// entries without a trailing slash match either that exact path or its children.
pub(crate) fn load_project_excludes(root: &Path) -> Vec<String> {
    [".sentrux/exclude", ".sentrux/ignore"]
        .iter()
        .filter_map(|file| std::fs::read_to_string(root.join(file)).ok())
        .flat_map(|content| {
            content
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(|line| normalize_exclude_pattern(line))
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn normalize_exclude_pattern(pattern: &str) -> String {
    let mut normalized = pattern.replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    while let Some(stripped) = normalized.strip_prefix('/') {
        normalized = stripped.to_string();
    }
    if let Some(stripped) = normalized.strip_suffix("/**") {
        normalized = format!("{stripped}/");
    }
    normalized
}

/// Return true when a repo-relative path matches a single path or glob pattern.
///
/// Uses segment-wise glob matching (`*`, `?`, `**`) where `*` matches within a single
/// path segment and `**` matches zero or more path segments. Plain directory patterns
/// match on path-segment boundaries only.
pub(crate) fn matches_path_pattern(pattern: &str, rel_path: &str) -> bool {
    let normalized = normalize_exclude_pattern(pattern);
    if normalized.is_empty() {
        return false;
    }
    let rel = rel_path.trim_start_matches("./").trim_start_matches('/');
    matches_normalized_pattern(&normalized, rel)
}

fn matches_normalized_pattern(pattern: &str, rel: &str) -> bool {
    if contains_glob(pattern) {
        return glob_exclude_matches(pattern, rel);
    }
    if pattern.ends_with('/') {
        rel.starts_with(pattern)
    } else {
        rel == pattern || rel.starts_with(&format!("{pattern}/"))
    }
}

/// Return true when a normalized repo-relative path is excluded by project config.
pub(crate) fn is_project_excluded(rel_path: &str, excludes: &[String]) -> bool {
    let rel = rel_path.trim_start_matches("./").trim_start_matches('/');
    excludes
        .iter()
        .any(|pattern| matches_normalized_pattern(pattern.as_str(), rel))
}

fn contains_glob(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

fn glob_exclude_matches(pattern: &str, rel: &str) -> bool {
    let pattern = pattern.trim_start_matches("./").trim_start_matches('/');
    let rel = rel.trim_start_matches("./").trim_start_matches('/');
    let directory_prefix = pattern.ends_with('/');
    let pattern = pattern.trim_end_matches('/');
    let pattern_segments = split_path_segments(pattern);
    let rel_segments = split_path_segments(rel);

    if directory_prefix {
        glob_segments_match_prefix(&pattern_segments, &rel_segments)
    } else {
        glob_segments_match(&pattern_segments, &rel_segments)
    }
}

fn split_path_segments(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn glob_segments_match_prefix(pattern: &[&str], rel: &[&str]) -> bool {
    (0..=rel.len()).any(|end| glob_segments_match(pattern, &rel[..end]))
}

fn glob_segments_match(pattern: &[&str], rel: &[&str]) -> bool {
    match (pattern.split_first(), rel.split_first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some((&"**", rest)), _) => {
            glob_segments_match(rest, rel)
                || (!rel.is_empty() && glob_segments_match(pattern, &rel[1..]))
        }
        (Some((_, _)), None) => false,
        (Some((&segment_pattern, pattern_rest)), Some((&segment, rel_rest))) => {
            glob_segment_matches(segment_pattern, segment)
                && glob_segments_match(pattern_rest, rel_rest)
        }
    }
}

fn glob_segment_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.as_bytes();
    let text = text.as_bytes();
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut star_index = None;
    let mut star_text_index = 0;

    while text_index < text.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == b'?' || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star_index = Some(pattern_index);
            star_text_index = text_index;
            pattern_index += 1;
        } else if let Some(star) = star_index {
            pattern_index = star + 1;
            star_text_index += 1;
            text_index = star_text_index;
        } else {
            return false;
        }
    }

    pattern[pattern_index..].iter().all(|&byte| byte == b'*')
}

/// Line counts computed from raw file content (no external dependency).
pub(crate) struct LineCounts {
    pub total: u32,
    pub blanks: u32,
}

/// Count total lines and blank lines from raw bytes.
/// Single pass, zero allocation, O(N) in file size.
/// Replaces the entire tokei dependency.
pub(crate) fn count_lines_from_bytes(content: &[u8]) -> LineCounts {
    if content.is_empty() {
        return LineCounts {
            total: 0,
            blanks: 0,
        };
    }
    let mut total: u32 = 0;
    let mut blanks: u32 = 0;
    let mut line_has_non_ws = false;

    for &b in content {
        if b == b'\n' {
            total += 1;
            if !line_has_non_ws {
                blanks += 1;
            }
            line_has_non_ws = false;
        } else if b != b' ' && b != b'\t' && b != b'\r' {
            line_has_non_ws = true;
        }
    }
    // Handle last line without trailing newline
    if content.last() != Some(&b'\n') {
        total += 1;
        if !line_has_non_ws {
            blanks += 1;
        }
    }
    LineCounts { total, blanks }
}

#[cfg(test)]
mod tests {
    use super::{is_project_excluded, normalize_exclude_pattern};

    #[test]
    fn project_excludes_directory_without_matching_sibling_prefixes() {
        let excludes = vec!["api/".to_string()];

        assert!(is_project_excluded("api/src/index.js", &excludes));
        assert!(is_project_excluded("./api/package.json", &excludes));
        assert!(!is_project_excluded("api-next/src/app.ts", &excludes));
        assert!(!is_project_excluded(
            "packages/api-client/src/index.ts",
            &excludes
        ));
    }

    #[test]
    fn project_excludes_bare_entry_as_exact_path_or_directory() {
        let excludes = vec!["legacy".to_string()];

        assert!(is_project_excluded("legacy", &excludes));
        assert!(is_project_excluded("legacy/src/index.ts", &excludes));
        assert!(!is_project_excluded("legacy-next/src/index.ts", &excludes));
    }

    #[test]
    fn project_excludes_glob_patterns() {
        let excludes = vec![
            normalize_exclude_pattern("**/__tests__/**"),
            normalize_exclude_pattern("**/*.spec.ts"),
            normalize_exclude_pattern("**/*.test.ts"),
            normalize_exclude_pattern("frontend/amplify/**"),
        ];

        assert!(is_project_excluded(
            "frontend/src/pages/__tests__/UnifiedDiagramView.spec.ts",
            &excludes
        ));
        assert!(is_project_excluded(
            "api-next/src/modules/assistant/service.test.ts",
            &excludes
        ));
        assert!(is_project_excluded(
            "frontend/src/pages/UnifiedDiagramView.spec.ts",
            &excludes
        ));
        assert!(is_project_excluded(
            "frontend/amplify/auth/resource.ts",
            &excludes
        ));
        assert!(!is_project_excluded(
            "frontend/src/features/diagrams/runtime/useDiagramRuntimeSession.ts",
            &excludes
        ));
    }
}
