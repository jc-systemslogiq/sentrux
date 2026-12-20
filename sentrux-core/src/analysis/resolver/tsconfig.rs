//! Deterministic TypeScript and JavaScript import resolution.
//!
//! Resolves relative imports, `tsconfig.json`/`jsconfig.json` `paths` and `baseUrl`
//! (with JSONC comments/trailing commas, `extends` chains, and project `references`),
//! and workspace packages from `package.json`.
//!
//! Bare specifiers matching no alias, `baseUrl` file, or workspace package are treated
//! as external dependencies — never matched against local files by suffix or folder.

use crate::analysis::scanner::common::UnresolvedImportKind;
use crate::core::types::FileNode;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Fixed source extension order for TypeScript imports (never includes stylesheets).
const TS_SOURCE_EXTS: &[&str] = &["ts", "tsx", "mts", "cts", "d.ts", "js", "jsx", "mjs", "cjs"];
/// Fixed source extension order for JavaScript imports (never includes stylesheets).
const JS_SOURCE_EXTS: &[&str] = &["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "d.ts"];

/// Fixed directory index file order for TypeScript imports.
const TS_INDEX_FILES: &[&str] = &[
    "index.ts",
    "index.tsx",
    "index.mts",
    "index.cts",
    "index.d.ts",
    "index.js",
    "index.jsx",
    "index.mjs",
    "index.cjs",
];
/// Fixed directory index file order for JavaScript imports.
const JS_INDEX_FILES: &[&str] = &[
    "index.js",
    "index.jsx",
    "index.mjs",
    "index.cjs",
    "index.ts",
    "index.tsx",
    "index.mts",
    "index.cts",
    "index.d.ts",
];

/// Extension substitution candidates when a `.js`/`.jsx`/`.mjs`/`.cjs` import
/// does not exist literally (TypeScript ESM pattern). Never includes stylesheets.
fn js_esm_substitutions(ext: &str, is_ts: bool) -> Option<&'static [&'static str]> {
    match (ext, is_ts) {
        ("js", true) => Some(&["ts", "tsx", "mts", "cts", "d.ts", "jsx", "mjs", "cjs"]),
        ("js", false) => Some(&["jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "d.ts"]),
        ("jsx", true) => Some(&["tsx", "ts", "js"]),
        ("jsx", false) => Some(&["js", "tsx", "ts"]),
        ("mjs", true) => Some(&["mts", "ts", "d.mts", "js"]),
        ("mjs", false) => Some(&["js", "mts", "ts"]),
        ("cjs", true) => Some(&["cts", "ts", "d.cts", "js"]),
        ("cjs", false) => Some(&["js", "cts", "ts"]),
        _ => None,
    }
}

/// Outcome of resolving a single TypeScript or JavaScript import specifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TsJsResolution {
    Resolved(String),
    SelfImport,
    External,
    UnresolvedInternal(UnresolvedImportKind),
}

/// A workspace package discovered from a `package.json` in the scanned repository.
#[derive(Debug, Clone)]
pub(crate) struct WorkspacePackage {
    pub name: String,
    /// Repo-relative directory containing this package's `package.json` (`""` for root).
    pub dir: String,
    /// Optional entry point paths from `source`, `main`, `module` (relative to `dir`).
    pub entry_candidates: Vec<String>,
}

/// A single `compilerOptions.paths` entry with its declaration anchor.
#[derive(Debug, Clone)]
struct TsPathEntry {
    pattern: String,
    prefix: String,
    suffix: Option<String>, // None = exact match (no `*`); Some(sfx) = wildcard `prefix*sfx`
    replacements: Vec<String>,
    /// Base directory (repo-relative) used when no overriding `baseUrl` is in effect.
    anchor_dir: String,
    /// True if `anchor_dir` came from an explicit `baseUrl` in the declaring config.
    anchored_by_base_url: bool,
}

/// Resolved configuration from a governing `tsconfig.json` / `jsconfig.json`.
#[derive(Debug, Clone, Default)]
struct ResolvedTsConfig {
    /// Repo-relative directory of the governing config file (`${configDir}`).
    config_dir: String,
    /// Repo-relative resolved `baseUrl`, if explicitly configured.
    base_url: Option<String>,
    /// Merged `paths` entries (sorted: exact first, then longest prefix, then longest suffix).
    paths: Vec<TsPathEntry>,
    /// Raw `files`, `include`, `exclude` fields for solution-style `references` matching.
    files_list: Option<Vec<String>>,
    include_list: Option<Vec<String>>,
    exclude_list: Option<Vec<String>>,
    /// Referenced project config paths (`"references": [{ "path": "..." }]`).
    references: Vec<String>,
}

/// Immutable per-scan resolver state for TypeScript and JavaScript files.
pub(crate) struct TsJsResolver {
    workspace_packages: Vec<WorkspacePackage>,
    /// Map from canonical/normalized config path (relative to scan_root) -> ResolvedTsConfig.
    configs: HashMap<String, ResolvedTsConfig>,
    /// Map from repo-relative directory -> nearest governing config key in `configs`.
    dir_to_config: HashMap<String, Option<String>>,
}

impl TsJsResolver {
    /// Build a resolver for all TypeScript and JavaScript files in a scan.
    pub(crate) fn new(
        files: &[&FileNode],
        scan_root: &Path,
        project_map: &HashMap<String, String>,
    ) -> Self {
        let workspace_packages = discover_workspace_packages(files, scan_root, project_map);
        let mut configs: HashMap<String, ResolvedTsConfig> = HashMap::new();
        let mut dir_to_config: HashMap<String, Option<String>> = HashMap::new();

        // Collect all unique directories containing TS/JS files.
        let mut ts_js_dirs: Vec<String> = files
            .iter()
            .filter(|f| !f.is_dir && is_ts_js_lang(&f.lang))
            .map(|f| {
                Path::new(&f.path)
                    .parent()
                    .map(|p| normalize_slashes(&p.to_string_lossy()))
                    .unwrap_or_default()
            })
            .collect();
        ts_js_dirs.sort_unstable();
        ts_js_dirs.dedup();

        // Walk up from each directory to locate its nearest tsconfig.json / jsconfig.json.
        for dir in ts_js_dirs {
            if dir_to_config.contains_key(&dir) {
                continue;
            }
            let found = find_nearest_config_file(&dir, scan_root);
            if let Some(ref cfg_rel) = found {
                load_tsconfig_into_cache(
                    cfg_rel,
                    scan_root,
                    &workspace_packages,
                    &mut configs,
                );
            }
            dir_to_config.insert(dir, found);
        }

        // Also preload any configs referenced by solution-style tsconfigs.
        let ref_targets: Vec<(String, String)> = configs
            .values()
            .flat_map(|cfg| {
                cfg.references
                    .iter()
                    .map(move |r| (cfg.config_dir.clone(), r.clone()))
            })
            .collect();
        for (cfg_dir, ref_path) in ref_targets {
            if let Some(target_rel) = resolve_tsconfig_reference(&cfg_dir, &ref_path, scan_root) {
                load_tsconfig_into_cache(
                    &target_rel,
                    scan_root,
                    &workspace_packages,
                    &mut configs,
                );
            }
        }

        Self {
            workspace_packages,
            configs,
            dir_to_config,
        }
    }

    /// Resolve a single TS/JS import specifier deterministically.
    pub(crate) fn resolve(
        &self,
        specifier: &str,
        file: &FileNode,
        file_dir: &Path,
        known_files: &HashSet<&str>,
    ) -> TsJsResolution {
        if specifier.is_empty() || specifier.starts_with('<') {
            return TsJsResolution::External;
        }
        let is_ts = file.lang == "typescript";

        // 1. Relative imports: `./...`, `../...`, `.`, `..`
        if is_relative_specifier(specifier) {
            let dir_only = specifier == "." || specifier == ".." || specifier.ends_with('/');
            let Some(norm) = normalize_repo_relative(&file_dir.join(specifier)) else {
                return TsJsResolution::UnresolvedInternal(UnresolvedImportKind::Relative);
            };
            return match resolve_ts_js_path(&norm, known_files, is_ts, dir_only) {
                Some(target) if target == file.path => TsJsResolution::SelfImport,
                Some(target) => TsJsResolution::Resolved(target),
                None => TsJsResolution::UnresolvedInternal(UnresolvedImportKind::Relative),
            };
        }

        // 2. Governing tsconfig.json / jsconfig.json (`paths` then `baseUrl`)
        let dir_only = specifier.ends_with('/');
        if let Some(cfg) = self.governing_config_for_file(&file.path) {
            // 2a. `compilerOptions.paths`
            if let Some((entry, wildcard)) = match_best_path_entry(specifier, &cfg.paths) {
                for raw_replacement in &entry.replacements {
                    let substituted = match &wildcard {
                        Some(w) => raw_replacement.replacen('*', w, 1),
                        None => raw_replacement.clone(),
                    };
                    if let Some(norm) = resolve_path_replacement(
                        &substituted,
                        &cfg.config_dir,
                        cfg.base_url.as_deref(),
                        entry,
                    ) {
                        let repl_dir_only = dir_only || substituted.ends_with('/');
                        if let Some(target) =
                            resolve_ts_js_path(&norm, known_files, is_ts, repl_dir_only)
                        {
                            return if target == file.path {
                                TsJsResolution::SelfImport
                            } else {
                                TsJsResolution::Resolved(target)
                            };
                        }
                    }
                }

                // If `paths` matched a workspace package alias but missed (e.g. root vs src),
                // give workspace resolution a chance before reporting unresolved.
                if let Some(res) =
                    self.try_resolve_workspace(specifier, file, known_files, is_ts, dir_only)
                {
                    if matches!(res, TsJsResolution::Resolved(_) | TsJsResolution::SelfImport) {
                        return res;
                    }
                }

                // Catch-all `*` patterns or aliases pointing exclusively into `node_modules/`
                // should not turn ordinary third-party imports into unresolved internal errors.
                let is_catch_all =
                    entry.prefix.is_empty() && entry.suffix.as_deref() == Some("");
                let only_node_modules = !entry.replacements.is_empty()
                    && entry
                        .replacements
                        .iter()
                        .all(|r| points_into_node_modules(r));
                if !is_catch_all && !only_node_modules {
                    return TsJsResolution::UnresolvedInternal(UnresolvedImportKind::Alias);
                }
            }

            // 2b. `compilerOptions.baseUrl` (only when explicitly configured)
            if let Some(ref base_url) = cfg.base_url {
                let candidate = if base_url.is_empty() {
                    PathBuf::from(specifier)
                } else {
                    Path::new(base_url).join(specifier)
                };
                if let Some(norm) = normalize_repo_relative(&candidate) {
                    if let Some(target) = resolve_ts_js_path(&norm, known_files, is_ts, dir_only) {
                        return if target == file.path {
                            TsJsResolution::SelfImport
                        } else {
                            TsJsResolution::Resolved(target)
                        };
                    }
                }
            }
        }

        // 3. Workspace package imports (by `package.json` name)
        if let Some(res) =
            self.try_resolve_workspace(specifier, file, known_files, is_ts, dir_only)
        {
            return res;
        }

        // 4. Everything else is external — no suffix or same-folder guesses.
        TsJsResolution::External
    }

    fn try_resolve_workspace(
        &self,
        specifier: &str,
        file: &FileNode,
        known_files: &HashSet<&str>,
        is_ts: bool,
        dir_only: bool,
    ) -> Option<TsJsResolution> {
        for pkg in &self.workspace_packages {
            if specifier == pkg.name {
                // Exact workspace package import
                for entry in &pkg.entry_candidates {
                    let candidate = join_repo_dir(&pkg.dir, entry);
                    if let Some(norm) = normalize_repo_relative(&candidate) {
                        if let Some(target) = resolve_ts_js_path(&norm, known_files, is_ts, false)
                        {
                            return Some(if target == file.path {
                                TsJsResolution::SelfImport
                            } else {
                                TsJsResolution::Resolved(target)
                            });
                        }
                    }
                }
                for dir_candidate in [join_repo_dir(&pkg.dir, "src"), PathBuf::from(&pkg.dir)] {
                    if let Some(norm) = normalize_repo_relative(&dir_candidate) {
                        if let Some(target) = resolve_ts_js_path(&norm, known_files, is_ts, true) {
                            return Some(if target == file.path {
                                TsJsResolution::SelfImport
                            } else {
                                TsJsResolution::Resolved(target)
                            });
                        }
                    }
                }
                return Some(TsJsResolution::UnresolvedInternal(
                    UnresolvedImportKind::Workspace,
                ));
            }

            if let Some(subpath) = specifier
                .strip_prefix(pkg.name.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
            {
                if subpath.is_empty() {
                    continue;
                }
                // Try package root first, then `<pkg>/src/<subpath>`.
                let probes = [
                    join_repo_dir(&pkg.dir, subpath),
                    join_repo_dir(&pkg.dir, &format!("src/{subpath}")),
                ];
                for candidate in probes {
                    if let Some(norm) = normalize_repo_relative(&candidate) {
                        if let Some(target) =
                            resolve_ts_js_path(&norm, known_files, is_ts, dir_only)
                        {
                            return Some(if target == file.path {
                                TsJsResolution::SelfImport
                            } else {
                                TsJsResolution::Resolved(target)
                            });
                        }
                    }
                }
                return Some(TsJsResolution::UnresolvedInternal(
                    UnresolvedImportKind::Workspace,
                ));
            }
        }
        None
    }

    /// Find the governing `ResolvedTsConfig` for a repo-relative file path,
    /// following solution-style `references` when appropriate.
    fn governing_config_for_file(&self, file_rel: &str) -> Option<&ResolvedTsConfig> {
        let dir = Path::new(file_rel)
            .parent()
            .map(|p| normalize_slashes(&p.to_string_lossy()))
            .unwrap_or_default();
        let cfg_key = self.dir_to_config.get(&dir)?.as_deref()?;
        let cfg = self.configs.get(cfg_key)?;

        // Solution-style tsconfig (`"files": []` with `"references": [...]`, or
        // an umbrella config with no paths/baseUrl of its own): pick the matching
        // referenced tsconfig (e.g. `tsconfig.app.json` vs `tsconfig.node.json`).
        let is_solution_style = !cfg.references.is_empty()
            && (cfg.files_list.as_ref().is_some_and(|f| f.is_empty())
                || (cfg.paths.is_empty() && cfg.base_url.is_none()));
        if is_solution_style {
            for ref_path in &cfg.references {
                for candidate_key in reference_key_candidates(&cfg.config_dir, ref_path) {
                    if let Some(ref_cfg) = self.configs.get(&candidate_key) {
                        if tsconfig_covers_file(ref_cfg, file_rel) {
                            return Some(ref_cfg);
                        }
                    }
                }
            }
        }

        Some(cfg)
    }
}

pub(crate) fn is_ts_js_lang(lang: &str) -> bool {
    lang == "typescript" || lang == "javascript"
}

fn is_relative_specifier(specifier: &str) -> bool {
    specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
}

fn normalize_slashes(s: &str) -> String {
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.to_string()
    }
}

fn join_repo_dir(dir: &str, rel: &str) -> PathBuf {
    if dir.is_empty() {
        PathBuf::from(rel)
    } else {
        Path::new(dir).join(rel)
    }
}

/// Normalize a repo-relative path, returning `None` if `..` underflows past the
/// repository root or if the path is absolute.
pub(crate) fn normalize_repo_relative(path: &Path) -> Option<String> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(s) => parts.push(s),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let joined = parts
        .iter()
        .map(|s| s.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    Some(joined)
}

/// Resolve a normalized repo-relative target path for TypeScript or JavaScript
/// using a fixed, deterministic order of source extensions and directory index files.
/// Never resolves an extensionless or `.js` import to a stylesheet (`.css`, `.scss`).
pub(crate) fn resolve_ts_js_path(
    target_rel: &str,
    known_files: &HashSet<&str>,
    is_ts: bool,
    directory_only: bool,
) -> Option<String> {
    let source_exts = if is_ts { TS_SOURCE_EXTS } else { JS_SOURCE_EXTS };
    let index_files = if is_ts { TS_INDEX_FILES } else { JS_INDEX_FILES };

    if !directory_only && !target_rel.is_empty() {
        // 1. Exact match (handles explicit `.ts`, `.tsx`, `.js`, `.css`, `.vue`, `.json`, etc.)
        if known_files.contains(target_rel) {
            return Some(target_rel.to_string());
        }

        // 2. JS ESM extension substitution (`.js` -> `.ts`/`.tsx`/..., never `.css`)
        let filename = target_rel.rsplit('/').next().unwrap_or(target_rel);
        if let Some((_, ext)) = filename.rsplit_once('.') {
            if let Some(subs) = js_esm_substitutions(ext, is_ts) {
                let stem = &target_rel[..target_rel.len() - ext.len() - 1];
                for sub_ext in subs {
                    let candidate = format!("{stem}.{sub_ext}");
                    if known_files.contains(candidate.as_str()) {
                        return Some(candidate);
                    }
                }
                return None;
            }
        }

        // 3. Extensionless or dotted-stem source file (e.g. `./Panel`, `./user.service`)
        for ext in source_exts {
            let candidate = format!("{target_rel}.{ext}");
            if known_files.contains(candidate.as_str()) {
                return Some(candidate);
            }
        }
    }

    // 4. Directory index files in fixed language order
    for index_file in index_files {
        let candidate = if target_rel.is_empty() {
            (*index_file).to_string()
        } else {
            format!("{target_rel}/{index_file}")
        };
        if known_files.contains(candidate.as_str()) {
            return Some(candidate);
        }
    }

    None
}

// ── JSONC stripping (comments + trailing commas + BOM) ────────────────────

/// Strip UTF-8 BOM, `//` line comments, `/* ... */` block comments, and trailing
/// commas before `}` or `]`, while preserving string contents verbatim (including
/// `"@/*"` and URLs containing `//`).
pub(crate) fn strip_jsonc(input: &str) -> String {
    let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let no_comments = strip_jsonc_comments(input);
    strip_trailing_commas(&no_comments)
}

fn strip_jsonc_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i]);
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            // Line comment: skip until newline (keep newline for readability/offsets)
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            // Block comment: skip until `*/`, preserving newlines
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push(b'\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
        } else {
            out.push(b);
            i += 1;
        }
    }

    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i]);
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            i += 1;
        } else if b == b',' {
            // Look ahead past ASCII whitespace for closing `}` or `]`
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'}' || bytes[j] == b']') {
                // Drop trailing comma
                i += 1;
            } else {
                out.push(b);
                i += 1;
            }
        } else {
            out.push(b);
            i += 1;
        }
    }

    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

// ── tsconfig loading, extends, references, and path matching ──────────────

fn find_nearest_config_file(start_dir: &str, scan_root: &Path) -> Option<String> {
    let mut cur = start_dir.to_string();
    loop {
        for filename in ["tsconfig.json", "jsconfig.json"] {
            let candidate_rel = if cur.is_empty() {
                filename.to_string()
            } else {
                format!("{cur}/{filename}")
            };
            if scan_root.join(&candidate_rel).is_file() {
                return Some(candidate_rel);
            }
        }
        if cur.is_empty() {
            return None;
        }
        cur = match cur.rsplit_once('/') {
            Some((parent, _)) => parent.to_string(),
            None => String::new(),
        };
    }
}

fn load_tsconfig_into_cache(
    config_rel: &str,
    scan_root: &Path,
    workspace_packages: &[WorkspacePackage],
    cache: &mut HashMap<String, ResolvedTsConfig>,
) {
    if cache.contains_key(config_rel) {
        return;
    }
    let mut visiting = HashSet::new();
    if let Some(resolved) =
        load_tsconfig_recursive(config_rel, scan_root, workspace_packages, &mut visiting)
    {
        cache.insert(config_rel.to_string(), resolved);
    }
}

fn load_tsconfig_recursive(
    config_rel: &str,
    scan_root: &Path,
    workspace_packages: &[WorkspacePackage],
    visiting: &mut HashSet<String>,
) -> Option<ResolvedTsConfig> {
    if !visiting.insert(config_rel.to_string()) {
        return None; // cycle guard
    }

    let abs_path = scan_root.join(config_rel);
    let content = std::fs::read_to_string(&abs_path).ok()?;
    let stripped = strip_jsonc(&content);
    let json: serde_json::Value = serde_json::from_str(&stripped).ok()?;

    let config_dir = Path::new(config_rel)
        .parent()
        .map(|p| normalize_slashes(&p.to_string_lossy()))
        .unwrap_or_default();

    // 1. Follow `extends` (string or array of strings; later entries override earlier ones).
    let mut merged_base_url: Option<String> = None;
    let mut merged_paths_map: HashMap<String, TsPathEntry> = HashMap::new();

    for ext_target in parse_extends_list(&json) {
        if let Some(parent_rel) =
            resolve_extends_target(&config_dir, &ext_target, scan_root, workspace_packages)
        {
            if let Some(parent_cfg) =
                load_tsconfig_recursive(&parent_rel, scan_root, workspace_packages, visiting)
            {
                if parent_cfg.base_url.is_some() {
                    merged_base_url = parent_cfg.base_url;
                }
                for entry in parent_cfg.paths {
                    merged_paths_map.insert(entry.pattern.clone(), entry);
                }
            }
        }
    }

    // 2. Apply this config's own `compilerOptions.baseUrl` and `compilerOptions.paths`.
    let compiler_options = json.get("compilerOptions").and_then(|v| v.as_object());
    let own_base_url: Option<String> = compiler_options
        .and_then(|co| co.get("baseUrl"))
        .and_then(|v| v.as_str())
        .and_then(|raw| anchor_config_path(&config_dir, raw));

    if let Some(ref bu) = own_base_url {
        merged_base_url = Some(bu.clone());
    }

    let own_paths_obj = compiler_options
        .and_then(|co| co.get("paths"))
        .and_then(|v| v.as_object());

    if let Some(paths_obj) = own_paths_obj {
        let anchor_dir = own_base_url
            .clone()
            .or_else(|| merged_base_url.clone())
            .unwrap_or_else(|| config_dir.clone());
        let anchored_by_base_url = own_base_url.is_some() || merged_base_url.is_some();

        for (pattern, mapped) in paths_obj {
            let Some(arr) = mapped.as_array() else {
                continue;
            };
            let replacements: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if replacements.is_empty() {
                continue;
            }
            if let Some(entry) =
                build_path_entry(pattern, replacements, anchor_dir.clone(), anchored_by_base_url)
            {
                merged_paths_map.insert(entry.pattern.clone(), entry);
            }
        }
    } else if let Some(ref child_bu) = own_base_url {
        // Child set `baseUrl` without defining its own `paths`: re-anchor inherited
        // `paths` entries that did not already have an explicit `baseUrl`.
        for entry in merged_paths_map.values_mut() {
            if !entry.anchored_by_base_url {
                entry.anchor_dir = child_bu.clone();
                entry.anchored_by_base_url = true;
            }
        }
    }

    let mut paths: Vec<TsPathEntry> = merged_paths_map.into_values().collect();
    sort_path_entries(&mut paths);

    let files_list = parse_string_array(json.get("files"));
    let include_list = parse_string_array(json.get("include"));
    let exclude_list = parse_string_array(json.get("exclude"));
    let references = json
        .get("references")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("path").and_then(|p| p.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    visiting.remove(config_rel);

    Some(ResolvedTsConfig {
        config_dir,
        base_url: merged_base_url,
        paths,
        files_list,
        include_list,
        exclude_list,
        references,
    })
}

fn parse_extends_list(json: &serde_json::Value) -> Vec<String> {
    match json.get("extends") {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => vec![s.clone()],
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .filter(|s| !s.trim().is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_string_array(val: Option<&serde_json::Value>) -> Option<Vec<String>> {
    val.and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|item| item.as_str().map(|s| s.to_string()))
            .collect()
    })
}

fn anchor_config_path(config_dir: &str, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == "./" {
        return Some(config_dir.to_string());
    }
    normalize_repo_relative(&join_repo_dir(config_dir, trimmed))
}

fn build_path_entry(
    pattern: &str,
    replacements: Vec<String>,
    anchor_dir: String,
    anchored_by_base_url: bool,
) -> Option<TsPathEntry> {
    if pattern.is_empty() {
        return None;
    }
    let (prefix, suffix) = match pattern.find('*') {
        Some(idx) => {
            // TypeScript paths patterns allow at most one `*`.
            if pattern[idx + 1..].contains('*') {
                return None;
            }
            (
                pattern[..idx].to_string(),
                Some(pattern[idx + 1..].to_string()),
            )
        }
        None => (pattern.to_string(), None),
    };
    Some(TsPathEntry {
        pattern: pattern.to_string(),
        prefix,
        suffix,
        replacements,
        anchor_dir,
        anchored_by_base_url,
    })
}

fn sort_path_entries(entries: &mut [TsPathEntry]) {
    entries.sort_by(|a, b| {
        // Exact matches first, then longest prefix, then longest suffix, then lexical pattern.
        a.suffix
            .is_some()
            .cmp(&b.suffix.is_some())
            .then_with(|| b.prefix.len().cmp(&a.prefix.len()))
            .then_with(|| {
                b.suffix
                    .as_deref()
                    .map_or(0, str::len)
                    .cmp(&a.suffix.as_deref().map_or(0, str::len))
            })
            .then_with(|| a.pattern.cmp(&b.pattern))
    });
}

fn match_best_path_entry<'a>(
    specifier: &str,
    entries: &'a [TsPathEntry],
) -> Option<(&'a TsPathEntry, Option<String>)> {
    for entry in entries {
        match &entry.suffix {
            None => {
                if specifier == entry.pattern {
                    return Some((entry, None));
                }
            }
            Some(sfx) => {
                if specifier.len() >= entry.prefix.len() + sfx.len()
                    && specifier.starts_with(entry.prefix.as_str())
                    && specifier.ends_with(sfx.as_str())
                {
                    let matched =
                        &specifier[entry.prefix.len()..specifier.len() - sfx.len()];
                    return Some((entry, Some(matched.to_string())));
                }
            }
        }
    }
    None
}

fn resolve_path_replacement(
    substituted: &str,
    governing_dir: &str,
    _governing_base_url: Option<&str>,
    entry: &TsPathEntry,
) -> Option<String> {
    // TypeScript 5.5 `${configDir}` expands to the governing (child) config directory.
    if substituted.contains("${configDir}") {
        let expanded = if governing_dir.is_empty() {
            substituted
                .replace("${configDir}/", "")
                .replace("${configDir}", ".")
        } else {
            substituted.replace("${configDir}", governing_dir)
        };
        return normalize_repo_relative(Path::new(&expanded));
    }

    normalize_repo_relative(&join_repo_dir(&entry.anchor_dir, substituted))
}

fn points_into_node_modules(replacement: &str) -> bool {
    let normalized = replacement.replace('\\', "/");
    normalized == "node_modules"
        || normalized.starts_with("node_modules/")
        || normalized.starts_with("./node_modules/")
        || normalized.contains("/node_modules/")
}

fn resolve_extends_target(
    config_dir: &str,
    target: &str,
    scan_root: &Path,
    workspace_packages: &[WorkspacePackage],
) -> Option<String> {
    // Relative path (e.g. "./tsconfig.base", "../tsconfig.base.json")
    if is_relative_specifier(target) {
        return probe_tsconfig_file(&join_repo_dir(config_dir, target), scan_root);
    }

    // Workspace package (e.g. "@org/tsconfig/base", "@org/tsconfig/base.json", "@org/tsconfig")
    for pkg in workspace_packages {
        if target == pkg.name {
            for entry in &pkg.entry_candidates {
                if entry.ends_with(".json") {
                    if let Some(found) = probe_tsconfig_file(&join_repo_dir(&pkg.dir, entry), scan_root)
                    {
                        return Some(found);
                    }
                }
            }
            if let Some(found) =
                probe_tsconfig_file(&join_repo_dir(&pkg.dir, "tsconfig.json"), scan_root)
            {
                return Some(found);
            }
        } else if let Some(subpath) = target
            .strip_prefix(pkg.name.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
        {
            if let Some(found) = probe_tsconfig_file(&join_repo_dir(&pkg.dir, subpath), scan_root) {
                return Some(found);
            }
        }
    }

    None
}

fn probe_tsconfig_file(rel_candidate: &Path, scan_root: &Path) -> Option<String> {
    let norm = normalize_repo_relative(rel_candidate)?;
    if !norm.is_empty() {
        let exact = scan_root.join(&norm);
        if exact.is_file() {
            return Some(norm);
        }
        if !norm.ends_with(".json") {
            let with_json = format!("{norm}.json");
            if scan_root.join(&with_json).is_file() {
                return Some(with_json);
            }
        }
        if exact.is_dir() {
            let nested = format!("{norm}/tsconfig.json");
            if scan_root.join(&nested).is_file() {
                return Some(nested);
            }
        }
    } else if scan_root.join("tsconfig.json").is_file() {
        return Some("tsconfig.json".to_string());
    }
    None
}

fn resolve_tsconfig_reference(
    config_dir: &str,
    ref_path: &str,
    scan_root: &Path,
) -> Option<String> {
    probe_tsconfig_file(&join_repo_dir(config_dir, ref_path), scan_root)
}

fn reference_key_candidates(config_dir: &str, ref_path: &str) -> Vec<String> {
    let Some(norm) = normalize_repo_relative(&join_repo_dir(config_dir, ref_path)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if norm.is_empty() {
        out.push("tsconfig.json".to_string());
    } else {
        out.push(norm.clone());
        if !norm.ends_with(".json") {
            out.push(format!("{norm}.json"));
        }
        out.push(format!("{norm}/tsconfig.json"));
    }
    out
}

fn tsconfig_covers_file(cfg: &ResolvedTsConfig, file_rel: &str) -> bool {
    let rel_to_cfg = if cfg.config_dir.is_empty() {
        file_rel
    } else if let Some(rest) = file_rel
        .strip_prefix(cfg.config_dir.as_str())
        .and_then(|r| r.strip_prefix('/'))
    {
        rest
    } else {
        // Also support `../...` include entries relative to cfg.config_dir
        return false;
    };

    if let Some(ref files_list) = cfg.files_list {
        for f in files_list {
            let norm = f.trim_start_matches("./");
            if norm == rel_to_cfg {
                return true;
            }
        }
    }

    if let Some(ref include_list) = cfg.include_list {
        let excluded = cfg.exclude_list.as_ref().is_some_and(|excl| {
            excl.iter()
                .any(|pat| tsconfig_pattern_matches(pat, rel_to_cfg))
        });
        if excluded {
            return false;
        }
        return include_list
            .iter()
            .any(|pat| tsconfig_pattern_matches(pat, rel_to_cfg));
    }

    // No `include` and non-empty `files` didn't match; if neither `files` nor `include`
    // is specified, tsconfig covers everything in its directory (unless excluded).
    if cfg.files_list.is_none() {
        let excluded = cfg.exclude_list.as_ref().is_some_and(|excl| {
            excl.iter()
                .any(|pat| tsconfig_pattern_matches(pat, rel_to_cfg))
        });
        return !excluded;
    }

    false
}

fn tsconfig_pattern_matches(pattern: &str, rel_path: &str) -> bool {
    let pat = pattern.replace('\\', "/");
    let pat = pat.trim_start_matches("./").trim_end_matches('/');
    if pat.is_empty() {
        return false;
    }
    if !pat.contains('*') && !pat.contains('?') {
        return rel_path == pat || rel_path.starts_with(&format!("{pat}/"));
    }
    let pat_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    let rel_segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
    glob_segments_match(&pat_segs, &rel_segs)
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
        (Some((&p, prest)), Some((&s, srest))) => {
            glob_seg_match(p, s) && glob_segments_match(prest, srest)
        }
    }
}

fn glob_seg_match(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut star_t) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&b| b == b'*')
}

// ── Workspace package discovery ───────────────────────────────────────────

fn discover_workspace_packages(
    files: &[&FileNode],
    scan_root: &Path,
    project_map: &HashMap<String, String>,
) -> Vec<WorkspacePackage> {
    let mut candidate_dirs: HashSet<String> = HashSet::new();
    candidate_dirs.insert(String::new());

    // 1. All project roots discovered by `build_project_map`
    for root_dir in project_map.values() {
        candidate_dirs.insert(root_dir.clone());
    }

    // 2. Any `package.json` present in the scanned files (outside node_modules)
    for file in files {
        if !file.is_dir && file.name == "package.json" && !file.path.contains("node_modules/") {
            let dir = Path::new(&file.path)
                .parent()
                .map(|p| normalize_slashes(&p.to_string_lossy()))
                .unwrap_or_default();
            candidate_dirs.insert(dir);
        }
    }

    // 3. Expand workspace globs from root `package.json` and `pnpm-workspace.yaml`
    //    (covers config-only workspace packages like `@org/tsconfig` that may hold no `.ts` files).
    for dir in expand_root_workspace_dirs(scan_root) {
        candidate_dirs.insert(dir);
    }

    let mut packages: Vec<WorkspacePackage> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for dir in candidate_dirs {
        let pkg_json_path = if dir.is_empty() {
            scan_root.join("package.json")
        } else {
            scan_root.join(&dir).join("package.json")
        };
        let Ok(content) = std::fs::read_to_string(&pkg_json_path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
            continue;
        };
        let Some(name) = json
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        // Skip private workspace umbrella root packages with no entry fields when
        // they declare `"workspaces"` or have a `pnpm-workspace.yaml`, so an umbrella
        // repo name doesn't collide with an external npm package.
        let is_workspace_root = json.get("workspaces").is_some()
            || scan_root.join("pnpm-workspace.yaml").is_file();
        if dir.is_empty()
            && is_workspace_root
            && json.get("main").is_none()
            && json.get("module").is_none()
            && json.get("source").is_none()
        {
            continue;
        }

        let mut entry_candidates = Vec::new();
        for field in ["source", "main", "module"] {
            if let Some(val) = json.get(field).and_then(|v| v.as_str()) {
                let cleaned = val.trim();
                if !cleaned.is_empty() && !entry_candidates.iter().any(|e| e == cleaned) {
                    entry_candidates.push(cleaned.to_string());
                }
            }
        }

        if seen.insert((name.to_string(), dir.clone())) {
            packages.push(WorkspacePackage {
                name: name.to_string(),
                dir,
                entry_candidates,
            });
        }
    }

    // Longest package name first for unambiguous prefix matching; tie-break by dir.
    packages.sort_by(|a, b| {
        b.name
            .len()
            .cmp(&a.name.len())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.dir.cmp(&b.dir))
    });

    packages
}

fn expand_root_workspace_dirs(scan_root: &Path) -> Vec<String> {
    let mut patterns: Vec<String> = Vec::new();

    if let Ok(content) = std::fs::read_to_string(scan_root.join("package.json")) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
            match json.get("workspaces") {
                Some(serde_json::Value::Array(arr)) => {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            patterns.push(s.to_string());
                        }
                    }
                }
                Some(serde_json::Value::Object(obj)) => {
                    if let Some(arr) = obj.get("packages").and_then(|v| v.as_array()) {
                        for v in arr {
                            if let Some(s) = v.as_str() {
                                patterns.push(s.to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Ok(content) = std::fs::read_to_string(scan_root.join("pnpm-workspace.yaml")) {
        if let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&content) {
            if let Some(arr) = yaml.get("packages").and_then(|v| v.as_sequence()) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        patterns.push(s.to_string());
                    }
                }
            }
        }
    }

    let mut dirs = Vec::new();
    for raw in patterns {
        let pat = raw.trim().replace('\\', "/");
        if pat.is_empty() || pat.starts_with('!') {
            continue;
        }
        let pat = pat.trim_start_matches("./").trim_end_matches('/');
        if let Some(prefix) = pat.strip_suffix("/*") {
            let parent = if prefix.is_empty() {
                scan_root.to_path_buf()
            } else {
                scan_root.join(prefix)
            };
            if let Ok(entries) = std::fs::read_dir(&parent) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() && entry.path().join("package.json").is_file() {
                        if let Ok(rel) = entry.path().strip_prefix(scan_root) {
                            dirs.push(normalize_slashes(&rel.to_string_lossy()));
                        }
                    }
                }
            }
        } else if !pat.contains('*') && scan_root.join(pat).join("package.json").is_file() {
            dirs.push(pat.to_string());
        }
    }
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::graph::build_graphs_with_sites;
    use crate::analysis::scanner::common::UnresolvedImportKind;
    use crate::analysis::test_helpers::make_file;
    use crate::core::types::StructuralAnalysis;

    fn unique_tmp(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sentrux_ts_test_{}_{}",
            label,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ts_file(path: &str, imports: &[&str]) -> FileNode {
        let name = path.rsplit('/').next().unwrap_or(path);
        let lang = if path.ends_with(".js") || path.ends_with(".jsx") || path.ends_with(".mjs") || path.ends_with(".cjs") {
            "javascript"
        } else {
            "typescript"
        };
        make_file(
            name,
            path,
            lang,
            Some(StructuralAnalysis {
                functions: None,
                cls: None,
                imp: if imports.is_empty() {
                    None
                } else {
                    Some(imports.iter().map(|s| s.to_string()).collect())
                },
                co: None,
                tags: None,
                comment_lines: None,
            }),
        )
    }

    #[test]
    fn strip_jsonc_handles_comments_trailing_commas_and_wildcard_strings() {
        let raw = "\u{FEFF}{\n  // line comment\n  /* block\n     comment */\n  \"compilerOptions\": {\n    \"baseUrl\": \".\", // inline\n    \"paths\": {\n      \"@/*\": [\"./src/*\",],\n      \"@url/*\": [\"http://keep//slashes/*ok*/\"],\n    },\n  },\n}\n";
        let stripped = strip_jsonc(raw);
        let parsed: serde_json::Value = serde_json::from_str(&stripped).expect("valid JSON");
        assert_eq!(parsed["compilerOptions"]["paths"]["@/*"][0], "./src/*");
        assert_eq!(
            parsed["compilerOptions"]["paths"]["@url/*"][0],
            "http://keep//slashes/*ok*/"
        );
    }

    #[test]
    fn tsconfig_paths_anchor_to_config_dir_not_importing_file_dir() {
        let tmp = unique_tmp("anchor");
        std::fs::create_dir_all(tmp.join("apps/mobile/src/deep")).unwrap();
        std::fs::create_dir_all(tmp.join("packages/shared")).unwrap();
        std::fs::write(
            tmp.join("apps/mobile/tsconfig.json"),
            r#"{
              // JSONC comment and trailing comma
              "compilerOptions": {
                "paths": {
                  "@shared/*": ["../../packages/shared/*",],
                },
              },
            }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("apps/mobile/src/deep/caller.ts", &["@shared/auth.ts"]),
            ts_file("apps/mobile/src/deep/auth.ts", &[]), // same-dir decoy!
            ts_file("packages/shared/auth.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert_eq!(gr.import_edges.len(), 1, "edges: {:?}", gr.import_edges);
        assert_eq!(gr.import_edges[0].from_file, "apps/mobile/src/deep/caller.ts");
        assert_eq!(gr.import_edges[0].to_file, "packages/shared/auth.ts");
        assert!(gr.unresolved_internal.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_base_url_resolves_relative_to_config_dir() {
        let tmp = unique_tmp("baseurl");
        std::fs::create_dir_all(tmp.join("web/src/pages")).unwrap();
        std::fs::create_dir_all(tmp.join("web/src/utils")).unwrap();
        std::fs::write(
            tmp.join("web/tsconfig.json"),
            r#"{ "compilerOptions": { "baseUrl": "./src" } }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("web/src/pages/home.ts", &["utils/format", "external-lib"]),
            ts_file("web/src/utils/format.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert_eq!(gr.import_edges.len(), 1);
        assert_eq!(gr.import_edges[0].to_file, "web/src/utils/format.ts");
        assert!(gr.unresolved_internal.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_extends_string_list_and_workspace_package() {
        let tmp = unique_tmp("extends");
        std::fs::create_dir_all(tmp.join("packages/tsconfig")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/web/src")).unwrap();
        std::fs::create_dir_all(tmp.join("packages/shared/src")).unwrap();
        std::fs::create_dir_all(tmp.join("packages/override/src")).unwrap();

        std::fs::write(
            tmp.join("package.json"),
            r#"{ "name": "mono-root", "private": true, "workspaces": ["packages/*", "apps/*"] }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/tsconfig/package.json"),
            r#"{ "name": "@acme/tsconfig" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/tsconfig/base.json"),
            r#"{
              "compilerOptions": {
                "paths": {
                  "@ws/*": ["../shared/src/*"],
                  "@win/*": ["../shared/src/*"]
                }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/web/tsconfig.extra.json"),
            r#"{
              "compilerOptions": {
                "paths": {
                  "@win/*": ["../../packages/override/src/*"],
                  "@local/*": ["./src/*"]
                }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/web/tsconfig.json"),
            r#"{
              "extends": ["@acme/tsconfig/base", "./tsconfig.extra"],
              "compilerOptions": {
                "strict": true
              }
            }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("apps/web/src/main.ts", &["@ws/a", "@win/b", "@local/c"]),
            ts_file("packages/shared/src/a.ts", &[]),
            ts_file("packages/shared/src/b.ts", &[]),
            ts_file("packages/override/src/b.ts", &[]),
            ts_file("apps/web/src/c.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        let targets: HashSet<&str> = gr.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(targets.len(), 3, "got {:?}", targets);
        assert!(targets.contains("packages/shared/src/a.ts"));
        assert!(targets.contains("packages/override/src/b.ts"));
        assert!(targets.contains("apps/web/src/c.ts"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_tries_every_replacement_in_order() {
        let tmp = unique_tmp("multi_repl");
        std::fs::create_dir_all(tmp.join("src/first")).unwrap();
        std::fs::create_dir_all(tmp.join("src/second")).unwrap();
        std::fs::create_dir_all(tmp.join("src/third")).unwrap();
        std::fs::write(
            tmp.join("tsconfig.json"),
            r#"{
              "compilerOptions": {
                "paths": {
                  "@kit/*": ["./src/first/*", "./src/second/*", "./src/third/*"]
                }
              }
            }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("src/app.ts", &["@kit/widget"]),
            ts_file("src/second/widget.ts", &[]),
            ts_file("src/third/widget.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert_eq!(gr.import_edges.len(), 1);
        assert_eq!(gr.import_edges[0].to_file, "src/second/widget.ts");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_solution_style_references_govern_included_files() {
        let tmp = unique_tmp("refs");
        std::fs::create_dir_all(tmp.join("app/src/components")).unwrap();
        std::fs::write(
            tmp.join("app/tsconfig.json"),
            r#"{ "files": [], "references": [{ "path": "./tsconfig.app.json" }] }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("app/tsconfig.app.json"),
            r#"{
              "compilerOptions": {
                /* Bundler mode */
                "paths": { "@/*": ["./src/*"] }
              },
              "include": ["src"]
            }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("app/src/main.ts", &["@/components/Button"]),
            ts_file("app/src/components/Button.tsx", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert_eq!(gr.import_edges.len(), 1);
        assert_eq!(gr.import_edges[0].to_file, "app/src/components/Button.tsx");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn extensionless_and_js_imports_use_fixed_source_order_and_never_land_on_css() {
        let tmp = unique_tmp("ext_order");
        std::fs::create_dir_all(tmp.join("src")).unwrap();

        let files = vec![
            ts_file(
                "src/App.tsx",
                &[
                    "./Panel.js",
                    "./Panel",
                    "./OnlyStyle",
                    "./OnlyStyle.js",
                    "./OnlyStyle.css",
                    "./user.service",
                    "./user.service.js",
                    "./both",
                ],
            ),
            make_file("Panel.css", "src/Panel.css", "css", None),
            ts_file("src/Panel.tsx", &[]),
            make_file("OnlyStyle.css", "src/OnlyStyle.css", "css", None),
            ts_file("src/user.service.ts", &[]),
            ts_file("src/both.ts", &[]),
            ts_file("src/both.js", &[]),
            ts_file("src/js_caller.js", &["./both"]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        let app_targets: Vec<&str> = gr
            .import_edges
            .iter()
            .filter(|e| e.from_file == "src/App.tsx")
            .map(|e| e.to_file.as_str())
            .collect();
        assert!(app_targets.contains(&"src/Panel.tsx"), "got {:?}", app_targets);
        assert!(!app_targets.contains(&"src/Panel.css"), "must never land on Panel.css");
        assert!(app_targets.contains(&"src/OnlyStyle.css"), "explicit .css import should match");
        assert!(app_targets.contains(&"src/user.service.ts"));
        assert!(app_targets.contains(&"src/both.ts"), "TS prefers .ts over .js");
        assert!(!app_targets.contains(&"src/both.js"));

        let js_targets: Vec<&str> = gr
            .import_edges
            .iter()
            .filter(|e| e.from_file == "src/js_caller.js")
            .map(|e| e.to_file.as_str())
            .collect();
        assert_eq!(js_targets, vec!["src/both.js"], "JS prefers .js over .ts");

        // `./OnlyStyle` and `./OnlyStyle.js` must NOT land on OnlyStyle.css — they stay unresolved.
        let unresolved_specs: Vec<&str> = gr
            .unresolved_internal
            .iter()
            .map(|u| u.specifier.as_str())
            .collect();
        assert!(unresolved_specs.contains(&"./OnlyStyle"));
        assert!(unresolved_specs.contains(&"./OnlyStyle.js"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bare_external_specifier_never_hijacks_local_file_by_suffix_or_folder() {
        let tmp = unique_tmp("bare_external");
        std::fs::create_dir_all(tmp.join("src/boot")).unwrap();

        let files = vec![
            ts_file(
                "src/app.ts",
                &[
                    "@vendor/query-kit", // must NOT suffix-match src/boot/query-kit.ts
                    "helper",            // must NOT same-folder-match src/helper.ts
                    "lodash/merge",      // must NOT suffix-match src/boot/merge.ts
                ],
            ),
            ts_file("src/boot/query-kit.ts", &[]),
            ts_file("src/helper.ts", &[]),
            ts_file("src/boot/merge.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert!(
            gr.import_edges.is_empty(),
            "external bare specifiers must create 0 edges, got {:?}",
            gr.import_edges
        );
        assert!(
            gr.unresolved_internal.is_empty(),
            "external bare specifiers must not appear in unresolved_internal, got {:?}",
            gr.unresolved_internal
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn workspace_packages_resolve_and_unresolved_internal_reports_kind_and_line() {
        let tmp = unique_tmp("workspace_and_unresolved");
        std::fs::create_dir_all(tmp.join("packages/core/src")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/web/src")).unwrap();
        std::fs::write(
            tmp.join("package.json"),
            r#"{ "name": "mono", "private": true, "workspaces": ["packages/*", "apps/*"] }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/core/package.json"),
            r#"{ "name": "@acme/core" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/web/tsconfig.json"),
            r#"{ "compilerOptions": { "paths": { "@app/*": ["./src/*"] } } }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("apps/web/src/entry.ts", &[]),
            ts_file("apps/web/src/present.ts", &[]),
            ts_file("packages/core/src/index.ts", &[]),
            ts_file("packages/core/src/math.ts", &[]),
        ];
        let mut sites = HashMap::new();
        sites.insert(
            "apps/web/src/entry.ts".to_string(),
            vec![
                ("@acme/core".to_string(), 1),
                ("@acme/core/math".to_string(), 2),
                ("@app/present".to_string(), 3),
                ("./missing-rel".to_string(), 5),
                ("@app/missing-alias".to_string(), 8),
                ("@acme/core/missing-subpath".to_string(), 11),
                ("react".to_string(), 14),
            ],
        );

        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, Some(&sites));

        let targets: HashSet<&str> = gr.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(targets.len(), 3, "got {:?}", targets);
        assert!(targets.contains("packages/core/src/index.ts"));
        assert!(targets.contains("packages/core/src/math.ts"));
        assert!(targets.contains("apps/web/src/present.ts"));

        assert_eq!(gr.unresolved_internal.len(), 3, "got {:?}", gr.unresolved_internal);
        assert_eq!(gr.unresolved_internal[0].line, 5);
        assert_eq!(gr.unresolved_internal[0].specifier, "./missing-rel");
        assert_eq!(gr.unresolved_internal[0].kind, UnresolvedImportKind::Relative);

        assert_eq!(gr.unresolved_internal[1].line, 8);
        assert_eq!(gr.unresolved_internal[1].specifier, "@app/missing-alias");
        assert_eq!(gr.unresolved_internal[1].kind, UnresolvedImportKind::Alias);

        assert_eq!(gr.unresolved_internal[2].line, 11);
        assert_eq!(gr.unresolved_internal[2].specifier, "@acme/core/missing-subpath");
        assert_eq!(gr.unresolved_internal[2].kind, UnresolvedImportKind::Workspace);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_extends_cycle_does_not_infinite_loop() {
        let tmp = unique_tmp("cycle");
        std::fs::write(tmp.join("tsconfig.json"), r#"{ "extends": "./tsconfig.b.json" }"#).unwrap();
        std::fs::write(tmp.join("tsconfig.b.json"), r#"{ "extends": "./tsconfig.json" }"#).unwrap();

        let files = vec![ts_file("src/a.ts", &["external-pkg"])];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);
        assert!(gr.import_edges.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn directory_index_resolution_is_deterministic_by_language_order() {
        let tmp = unique_tmp("index_determinism");
        std::fs::create_dir_all(tmp.join("src/utils")).unwrap();

        let files = vec![
            ts_file("src/a.ts", &["./utils"]),
            ts_file("src/b.js", &["./utils"]),
            ts_file("src/utils/index.ts", &[]),
            ts_file("src/utils/index.js", &[]),
            make_file("index.css", "src/utils/index.css", "css", None),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();

        for _ in 0..10 {
            let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);
            let ts_edge = gr.import_edges.iter().find(|e| e.from_file == "src/a.ts").unwrap();
            let js_edge = gr.import_edges.iter().find(|e| e.from_file == "src/b.js").unwrap();
            assert_eq!(ts_edge.to_file, "src/utils/index.ts");
            assert_eq!(js_edge.to_file, "src/utils/index.js");
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_single_string_extends_and_config_dir_variable() {
        let tmp = unique_tmp("string_extends_configdir");
        std::fs::create_dir_all(tmp.join("apps/web/src")).unwrap();
        std::fs::write(
            tmp.join("tsconfig.base.json"),
            r#"{
              "compilerOptions": {
                "paths": {
                  "@/*": ["${configDir}/src/*"]
                }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/web/tsconfig.json"),
            r#"{ "extends": "../../tsconfig.base" }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("apps/web/src/main.ts", &["@/util"]),
            ts_file("apps/web/src/util.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert_eq!(gr.import_edges.len(), 1);
        assert_eq!(gr.import_edges[0].to_file, "apps/web/src/util.ts");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
