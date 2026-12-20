//! Deterministic TypeScript and JavaScript import resolution.
//!
//! Resolves relative imports, `tsconfig.json`/`jsconfig.json` `paths` and `baseUrl`
//! (with JSONC comments/trailing commas, `extends` chains, and project `references`),
//! and workspace packages from `package.json`.
//!
//! Bare specifiers matching no alias, `baseUrl` file, or workspace package are treated
//! as external dependencies — never matched against local files by suffix or folder.

use crate::analysis::scanner::common::{MissingTsConfigExtends, UnresolvedImportKind};
use crate::core::types::FileNode;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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

/// Condition preference order when reading `package.json` `"exports"` objects.
const EXPORT_CONDITION_ORDER: &[&str] = &[
    "source", "import", "default", "module", "require", "browser", "node", "types",
];

/// Extension candidate order when an import explicitly ends in `.js`/`.jsx`/`.mjs`/`.cjs`.
///
/// In TypeScript files:
/// - `./x.js` resolves only to `.ts`, `.tsx`, or literal `.js`;
/// - `./x.jsx` resolves only to `.tsx`, `.ts`, or literal `.jsx`;
/// - `./dual.mjs` resolves only to `.mts` or literal `.mjs`;
/// - `./dual.cjs` resolves only to `.cts` or literal `.cjs`.
/// In JavaScript files, only the literal JS extension resolves.
/// Never falls back to cross-module-format or stylesheet extensions.
fn js_esm_candidates(ext: &str, is_ts: bool) -> Option<&'static [&'static str]> {
    match (ext, is_ts) {
        ("js", true) => Some(&["ts", "tsx", "js"]),
        ("js", false) => Some(&["js"]),
        ("jsx", true) => Some(&["tsx", "ts", "jsx"]),
        ("jsx", false) => Some(&["jsx"]),
        ("mjs", true) => Some(&["mts", "mjs"]),
        ("mjs", false) => Some(&["mjs"]),
        ("cjs", true) => Some(&["cts", "cjs"]),
        ("cjs", false) => Some(&["cjs"]),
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

/// Parsed `package.json` `"exports"` field.
#[derive(Debug, Clone)]
pub(crate) struct PackageExports {
    entries: Vec<ExportEntry>,
}

#[derive(Debug, Clone)]
struct ExportEntry {
    key: String,
    prefix: String,
    /// `None` for an exact subpath key; `Some(suffix)` for a single-`*` pattern.
    suffix: Option<String>,
    /// Resolved target paths in condition priority order, or `None` when blocked by `null`.
    targets: Option<Vec<String>>,
}

/// A local package resolvable by package name: either a workspace member or a
/// `file:`/`link:`/`workspace:` dependency of an importing package.
#[derive(Debug, Clone)]
pub(crate) struct LocalPackage {
    pub name: String,
    /// Repo-relative directory containing this package (`""` for root).
    pub dir: String,
    /// Optional entry point paths from `source`, `main`, `module` (relative to `dir`).
    pub entry_candidates: Vec<String>,
    /// Parsed `package.json` `"exports"` map, if present.
    pub exports: Option<PackageExports>,
}

/// Raw `compilerOptions.paths` entry before anchor finalization.
#[derive(Debug, Clone)]
struct RawPathEntry {
    pattern: String,
    replacements: Vec<String>,
}

/// Intermediate tsconfig data collected recursively through `extends` chains before
/// anchoring `paths` to the final effective `baseUrl` (or declaring config dir).
#[derive(Debug, Clone)]
struct RawTsConfig {
    config_dir: String,
    /// `(raw_base_url, declaring_config_dir)`
    raw_base_url: Option<(String, String)>,
    /// `(raw_entries, declaring_config_dir)`; `Some` when any config in the chain declared `paths`.
    raw_paths: Option<(Vec<RawPathEntry>, String)>,
    files_list: Option<Vec<String>>,
    include_list: Option<Vec<String>>,
    exclude_list: Option<Vec<String>>,
    references: Vec<String>,
    /// `(missing_path, needed_by_config_rel)` pairs encountered while loading this config
    /// (deduplicated immediately during collection).
    missing_extends: BTreeSet<(String, String)>,
}

/// A single `compilerOptions.paths` entry with its finalized anchor directory.
#[derive(Debug, Clone)]
struct TsPathEntry {
    pattern: String,
    prefix: String,
    suffix: Option<String>, // None = exact match (no `*`); Some(sfx) = wildcard `prefix*sfx`
    replacements: Vec<String>,
    /// Base directory (repo-relative) for non-`${configDir}` replacements.
    anchor_dir: String,
}

/// Resolved configuration from a governing `tsconfig.json` / `jsconfig.json`.
#[derive(Debug, Clone, Default)]
struct ResolvedTsConfig {
    /// Repo-relative directory of the governing config file (`${configDir}`).
    config_dir: String,
    /// Repo-relative resolved `baseUrl`, if explicitly configured.
    base_url: Option<String>,
    /// Effective `paths` entries (sorted: exact first, then longest prefix, then longest suffix).
    paths: Vec<TsPathEntry>,
    /// Raw `files`, `include`, `exclude` fields for solution-style `references` matching.
    files_list: Option<Vec<String>>,
    include_list: Option<Vec<String>>,
    exclude_list: Option<Vec<String>>,
    /// Referenced project config paths (`"references": [{ "path": "..." }]`).
    references: Vec<String>,
    /// `(missing_path, needed_by_config_rel)` pairs for broken local/workspace `extends`.
    missing_extends: Vec<(String, String)>,
    /// Sorted unique missing `extends` paths affecting files governed by this config.
    missing_paths: Vec<String>,
}

/// Immutable per-scan resolver state for TypeScript and JavaScript files.
pub(crate) struct TsJsResolver {
    /// Packages matched by root `package.json` `workspaces` or `pnpm-workspace.yaml`.
    workspace_packages: Vec<LocalPackage>,
    /// Map from repo-relative directory -> nearest enclosing directory with a `package.json`.
    dir_to_pkg_dir: HashMap<String, Option<String>>,
    /// Map from importing package dir -> its `file:`/`link:`/`workspace:` local dependencies.
    pkg_local_deps: HashMap<String, Vec<LocalPackage>>,
    /// Map from normalized config path (relative to scan_root) -> ResolvedTsConfig.
    configs: HashMap<String, ResolvedTsConfig>,
    /// Map from repo-relative directory -> nearest governing config key in `configs`.
    dir_to_config: HashMap<String, Option<String>>,
}

impl TsJsResolver {
    /// Build a resolver for all TypeScript and JavaScript files in a scan.
    pub(crate) fn new(
        files: &[&FileNode],
        scan_root: &Path,
        _project_map: &HashMap<String, String>,
    ) -> Self {
        let workspace_packages = discover_workspace_packages(scan_root);
        let mut dir_to_pkg_dir: HashMap<String, Option<String>> = HashMap::new();
        let mut pkg_local_deps: HashMap<String, Vec<LocalPackage>> = HashMap::new();
        let mut configs: HashMap<String, ResolvedTsConfig> = HashMap::new();
        let mut raw_cache: HashMap<String, Option<RawTsConfig>> = HashMap::new();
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

        // Discover nearest enclosing package.json and its `file:`/`link:`/`workspace:` deps.
        for dir in &ts_js_dirs {
            let pkg_dir = find_nearest_package_dir(dir, scan_root, &mut dir_to_pkg_dir);
            if let Some(ref pdir) = pkg_dir {
                pkg_local_deps
                    .entry(pdir.clone())
                    .or_insert_with(|| load_package_local_deps(pdir, scan_root, &workspace_packages));
            }
        }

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
                    &mut dir_to_pkg_dir,
                    &mut pkg_local_deps,
                    &mut raw_cache,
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
                    &mut dir_to_pkg_dir,
                    &mut pkg_local_deps,
                    &mut raw_cache,
                    &mut configs,
                );
            }
        }

        Self {
            workspace_packages,
            dir_to_pkg_dir,
            pkg_local_deps,
            configs,
            dir_to_config,
        }
    }

    /// Return the missing local/workspace `extends` paths affecting the governing config
    /// of `file_rel` (empty when the governing config has no missing `extends`).
    pub(crate) fn missing_extends_paths_for_file(&self, file_rel: &str) -> &[String] {
        self.governing_config_for_file(file_rel)
            .map(|cfg| cfg.missing_paths.as_slice())
            .unwrap_or(&[])
    }

    /// Copy any generated `tsconfig.json` / `jsconfig.json` `extends` targets that are
    /// missing in `temp_root` (a materialized copy of a git commit) from `workdir` when
    /// present there. Loops to support chained generated configs (up to 16 rounds).
    /// Returns the sorted list of repo-relative paths copied from `workdir`.
    pub(crate) fn copy_missing_extends_from_workdir(
        temp_root: &Path,
        workdir: &Path,
        active_rel_paths: &[String],
    ) -> Vec<String> {
        let ts_js_dirs = collect_ts_js_dirs(active_rel_paths);
        if ts_js_dirs.is_empty() {
            return Vec::new();
        }
        let Ok(workdir_canon) = workdir.canonicalize() else {
            return Vec::new();
        };
        let Ok(temp_root_canon) = temp_root.canonicalize() else {
            return Vec::new();
        };

        let mut copied: BTreeSet<String> = BTreeSet::new();
        for _round in 0..16 {
            let missing_paths = collect_missing_extends_in_dir(temp_root, &ts_js_dirs);
            let mut copied_this_round = 0usize;
            for missing_path in missing_paths {
                if let Some(found) = try_copy_missing_extends_file(
                    temp_root,
                    &temp_root_canon,
                    workdir,
                    &workdir_canon,
                    &missing_path,
                ) {
                    copied.insert(found);
                    copied_this_round += 1;
                }
            }
            if copied_this_round == 0 {
                break;
            }
        }
        copied.into_iter().collect()
    }

    /// Aggregate all missing local/workspace `extends` targets across loaded configs,
    /// attaching the count of bare imports that resolved to nothing under each target.
    pub(crate) fn build_missing_tsconfig_extends(
        &self,
        unresolved_bare_counts: &HashMap<String, usize>,
    ) -> Vec<MissingTsConfigExtends> {
        let mut by_missing: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for cfg in self.configs.values() {
            for (missing_path, needed_by) in &cfg.missing_extends {
                by_missing
                    .entry(missing_path.clone())
                    .or_default()
                    .insert(needed_by.clone());
            }
        }

        by_missing
            .into_iter()
            .map(|(missing_path, needed_set)| MissingTsConfigExtends {
                unresolved_bare_imports: unresolved_bare_counts
                    .get(&missing_path)
                    .copied()
                    .unwrap_or(0),
                missing_path,
                needed_by: needed_set.into_iter().collect(),
            })
            .collect()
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
        let is_ts = matches!(file.lang.as_str(), "typescript" | "vue")
            || (file.lang == "tsx" && !file.path.ends_with(".jsx"));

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

                // If `paths` matched a local/workspace package alias but missed,
                // give local/workspace package resolution a chance before reporting unresolved.
                if let Some(res) =
                    self.try_resolve_local_package(specifier, file, known_files, is_ts, dir_only)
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

        // 3. Local package imports (importing package's `file:`/`link:`/`workspace:` deps,
        //    then workspace members declared by root `workspaces` / `pnpm-workspace.yaml`).
        if let Some(res) =
            self.try_resolve_local_package(specifier, file, known_files, is_ts, dir_only)
        {
            return res;
        }

        // 4. Everything else is external — no suffix or same-folder guesses.
        TsJsResolution::External
    }

    fn local_deps_for_file(&self, file_rel: &str) -> &[LocalPackage] {
        let dir = Path::new(file_rel)
            .parent()
            .map(|p| normalize_slashes(&p.to_string_lossy()))
            .unwrap_or_default();
        let Some(Some(pkg_dir)) = self.dir_to_pkg_dir.get(&dir) else {
            return &[];
        };
        self.pkg_local_deps
            .get(pkg_dir)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    fn try_resolve_local_package(
        &self,
        specifier: &str,
        file: &FileNode,
        known_files: &HashSet<&str>,
        is_ts: bool,
        dir_only: bool,
    ) -> Option<TsJsResolution> {
        let local_deps = self.local_deps_for_file(&file.path);

        // Prefer the importing package's explicit `file:`/`link:`/`workspace:` dependencies
        // before repo-wide workspace members (handles local aliases cleanly).
        if let Some((pkg, subpath)) = match_package_specifier(specifier, local_deps)
            .or_else(|| match_package_specifier(specifier, &self.workspace_packages))
        {
            return Some(resolve_within_local_package(
                pkg,
                subpath,
                file,
                known_files,
                is_ts,
                dir_only,
            ));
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
    matches!(lang, "typescript" | "javascript" | "tsx" | "vue")
}

pub(crate) fn is_relative_specifier(specifier: &str) -> bool {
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
///
/// For TypeScript files, explicit `.js`/`.jsx`/`.mjs`/`.cjs` specifiers prefer the
/// corresponding TypeScript source file (e.g. `.ts`/`.tsx`/`.mts`/`.cts`) over a sibling
/// `.js`/`.mjs`/`.cjs` file. Never resolves an extensionless or JS-extension import to
/// a stylesheet (`.css`, `.scss`).
pub(crate) fn resolve_ts_js_path(
    target_rel: &str,
    known_files: &HashSet<&str>,
    is_ts: bool,
    directory_only: bool,
) -> Option<String> {
    let source_exts = if is_ts { TS_SOURCE_EXTS } else { JS_SOURCE_EXTS };
    let index_files = if is_ts { TS_INDEX_FILES } else { JS_INDEX_FILES };

    if !directory_only && !target_rel.is_empty() {
        // 1. JS ESM explicit extensions (`.js`, `.jsx`, `.mjs`, `.cjs`):
        //    In TS files, try TS source extensions BEFORE the literal JS file.
        //    In JS files, try the literal JS extension first, then fallbacks.
        let filename = target_rel.rsplit('/').next().unwrap_or(target_rel);
        if let Some((_, ext)) = filename.rsplit_once('.') {
            if let Some(candidates) = js_esm_candidates(ext, is_ts) {
                let stem = &target_rel[..target_rel.len() - ext.len() - 1];
                for cand_ext in candidates {
                    let candidate = format!("{stem}.{cand_ext}");
                    if known_files.contains(candidate.as_str()) {
                        return Some(candidate);
                    }
                }
                return None;
            }
        }

        // 2. Exact match (handles explicit `.ts`, `.tsx`, `.css`, `.vue`, `.json`, etc.)
        if known_files.contains(target_rel) {
            return Some(target_rel.to_string());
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

#[allow(clippy::too_many_arguments)]
fn load_tsconfig_into_cache(
    config_rel: &str,
    scan_root: &Path,
    workspace_packages: &[LocalPackage],
    dir_to_pkg_dir: &mut HashMap<String, Option<String>>,
    pkg_local_deps: &mut HashMap<String, Vec<LocalPackage>>,
    raw_cache: &mut HashMap<String, Option<RawTsConfig>>,
    cache: &mut HashMap<String, ResolvedTsConfig>,
) {
    if cache.contains_key(config_rel) {
        return;
    }
    let mut visiting = HashSet::new();
    if let Some(raw) = load_tsconfig_recursive(
        config_rel,
        scan_root,
        workspace_packages,
        dir_to_pkg_dir,
        pkg_local_deps,
        raw_cache,
        &mut visiting,
    ) {
        cache.insert(config_rel.to_string(), finalize_tsconfig(raw));
    }
}

fn finalize_tsconfig(raw: RawTsConfig) -> ResolvedTsConfig {
    let base_url = raw
        .raw_base_url
        .as_ref()
        .and_then(|(raw_bu, decl_dir)| resolve_config_dir_path(raw_bu, decl_dir, &raw.config_dir));

    let mut paths = Vec::new();
    if let Some((raw_entries, paths_decl_dir)) = raw.raw_paths {
        // TypeScript: when `baseUrl` is in effect anywhere in the merged config,
        // `paths` resolves relative to that effective `baseUrl`; otherwise relative
        // to the directory of the tsconfig that declared `paths`.
        let anchor_dir = base_url.clone().unwrap_or(paths_decl_dir);
        for item in raw_entries {
            if let Some(entry) = build_path_entry(&item.pattern, item.replacements, anchor_dir.clone())
            {
                paths.push(entry);
            }
        }
        sort_path_entries(&mut paths);
    }

    let missing_extends: Vec<(String, String)> = raw.missing_extends.into_iter().collect();
    let missing_paths: Vec<String> = missing_extends
        .iter()
        .map(|(mp, _)| mp.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    ResolvedTsConfig {
        config_dir: raw.config_dir,
        base_url,
        paths,
        files_list: raw.files_list,
        include_list: raw.include_list,
        exclude_list: raw.exclude_list,
        references: raw.references,
        missing_extends,
        missing_paths,
    }
}

enum ExtendsResolution {
    Found(String),
    MissingLocal(String),
    External,
}

#[allow(clippy::too_many_arguments)]
fn load_tsconfig_recursive(
    config_rel: &str,
    scan_root: &Path,
    workspace_packages: &[LocalPackage],
    dir_to_pkg_dir: &mut HashMap<String, Option<String>>,
    pkg_local_deps: &mut HashMap<String, Vec<LocalPackage>>,
    raw_cache: &mut HashMap<String, Option<RawTsConfig>>,
    visiting: &mut HashSet<String>,
) -> Option<RawTsConfig> {
    if visiting.contains(config_rel) {
        return None; // cycle guard
    }
    if let Some(cached) = raw_cache.get(config_rel) {
        return cached.clone();
    }
    visiting.insert(config_rel.to_string());

    let abs_path = scan_root.join(config_rel);
    let content = match std::fs::read_to_string(&abs_path) {
        Ok(c) => c,
        Err(_) => {
            visiting.remove(config_rel);
            raw_cache.insert(config_rel.to_string(), None);
            return None;
        }
    };
    let stripped = strip_jsonc(&content);
    let json: serde_json::Value = match serde_json::from_str(&stripped) {
        Ok(v) => v,
        Err(_) => {
            visiting.remove(config_rel);
            raw_cache.insert(config_rel.to_string(), None);
            return None;
        }
    };

    let config_dir = Path::new(config_rel)
        .parent()
        .map(|p| normalize_slashes(&p.to_string_lossy()))
        .unwrap_or_default();

    let enclosing_pkg_dir = find_nearest_package_dir(&config_dir, scan_root, dir_to_pkg_dir);
    let local_deps: Vec<LocalPackage> = match enclosing_pkg_dir {
        Some(ref pdir) => pkg_local_deps
            .entry(pdir.clone())
            .or_insert_with(|| load_package_local_deps(pdir, scan_root, workspace_packages))
            .clone(),
        None => Vec::new(),
    };

    // 1. Follow `extends` (string or array of strings; left to right).
    //    TypeScript replaces `compilerOptions.paths` as a whole whenever a later parent
    //    or child defines `paths`, and moves the anchor whenever a later config sets `baseUrl`.
    //    Missing-config records are deduplicated as they are collected in a BTreeSet.
    let mut inherited_base_url: Option<(String, String)> = None;
    let mut inherited_paths: Option<(Vec<RawPathEntry>, String)> = None;
    let mut missing_extends: BTreeSet<(String, String)> = BTreeSet::new();

    for ext_target in parse_extends_list(&json) {
        match resolve_extends_target(
            &config_dir,
            &ext_target,
            scan_root,
            workspace_packages,
            &local_deps,
        ) {
            ExtendsResolution::Found(parent_rel) => {
                if let Some(parent_cfg) = load_tsconfig_recursive(
                    &parent_rel,
                    scan_root,
                    workspace_packages,
                    dir_to_pkg_dir,
                    pkg_local_deps,
                    raw_cache,
                    visiting,
                ) {
                    if parent_cfg.raw_base_url.is_some() {
                        inherited_base_url = parent_cfg.raw_base_url;
                    }
                    if parent_cfg.raw_paths.is_some() {
                        inherited_paths = parent_cfg.raw_paths;
                    }
                    for (mp, nb) in parent_cfg.missing_extends {
                        missing_extends.insert((mp.clone(), nb));
                        missing_extends.insert((mp, config_rel.to_string()));
                    }
                }
            }
            ExtendsResolution::MissingLocal(missing_path) => {
                missing_extends.insert((missing_path, config_rel.to_string()));
            }
            ExtendsResolution::External => {}
        }
    }

    // 2. Apply this config's own `compilerOptions.baseUrl` and `compilerOptions.paths`.
    let compiler_options = json.get("compilerOptions").and_then(|v| v.as_object());
    if let Some(raw_bu) = compiler_options
        .and_then(|co| co.get("baseUrl"))
        .and_then(|v| v.as_str())
    {
        inherited_base_url = Some((raw_bu.to_string(), config_dir.clone()));
    }

    if let Some(paths_obj) = compiler_options
        .and_then(|co| co.get("paths"))
        .and_then(|v| v.as_object())
    {
        let mut own_entries = Vec::new();
        for (pattern, mapped) in paths_obj {
            let Some(arr) = mapped.as_array() else {
                continue;
            };
            let replacements: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if !replacements.is_empty() {
                own_entries.push(RawPathEntry {
                    pattern: pattern.clone(),
                    replacements,
                });
            }
        }
        // Defining `paths` replaces the entire inherited `paths` object (even if empty).
        inherited_paths = Some((own_entries, config_dir.clone()));
    }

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

    let result = RawTsConfig {
        config_dir,
        raw_base_url: inherited_base_url,
        raw_paths: inherited_paths,
        files_list,
        include_list,
        exclude_list,
        references,
        missing_extends,
    };
    raw_cache.insert(config_rel.to_string(), Some(result.clone()));
    Some(result)
}

fn collect_ts_js_dirs(active_rel_paths: &[String]) -> Vec<String> {
    let mut dirs: Vec<String> = active_rel_paths
        .iter()
        .filter(|rel| {
            let lang = crate::analysis::scanner::common::detect_lang(Path::new(rel));
            is_ts_js_lang(&lang)
        })
        .map(|rel| {
            Path::new(rel)
                .parent()
                .map(|p| normalize_slashes(&p.to_string_lossy()))
                .unwrap_or_default()
        })
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

fn collect_missing_extends_in_dir(temp_root: &Path, ts_js_dirs: &[String]) -> BTreeSet<String> {
    let workspace_packages = discover_workspace_packages(temp_root);
    let mut dir_to_pkg_dir: HashMap<String, Option<String>> = HashMap::new();
    let mut pkg_local_deps: HashMap<String, Vec<LocalPackage>> = HashMap::new();
    let mut configs: HashMap<String, ResolvedTsConfig> = HashMap::new();
    let mut raw_cache: HashMap<String, Option<RawTsConfig>> = HashMap::new();

    for dir in ts_js_dirs {
        let pkg_dir = find_nearest_package_dir(dir, temp_root, &mut dir_to_pkg_dir);
        if let Some(ref pdir) = pkg_dir {
            pkg_local_deps
                .entry(pdir.clone())
                .or_insert_with(|| load_package_local_deps(pdir, temp_root, &workspace_packages));
        }
        if let Some(cfg_rel) = find_nearest_config_file(dir, temp_root) {
            load_tsconfig_into_cache(
                &cfg_rel,
                temp_root,
                &workspace_packages,
                &mut dir_to_pkg_dir,
                &mut pkg_local_deps,
                &mut raw_cache,
                &mut configs,
            );
        }
    }

    let ref_targets: Vec<(String, String)> = configs
        .values()
        .flat_map(|cfg| {
            cfg.references
                .iter()
                .map(move |r| (cfg.config_dir.clone(), r.clone()))
        })
        .collect();
    for (cfg_dir, ref_path) in ref_targets {
        if let Some(target_rel) = resolve_tsconfig_reference(&cfg_dir, &ref_path, temp_root) {
            load_tsconfig_into_cache(
                &target_rel,
                temp_root,
                &workspace_packages,
                &mut dir_to_pkg_dir,
                &mut pkg_local_deps,
                &mut raw_cache,
                &mut configs,
            );
        }
    }

    configs
        .values()
        .flat_map(|cfg| cfg.missing_paths.iter().cloned())
        .collect()
}

/// Create missing parent directories under `temp_root`, allowing a symlinked
/// config directory only when its canonical real path stays inside
/// `temp_root_canon`, and verify the destination file does not already exist
/// (including as a dangling symlink).
fn ensure_safe_temp_destination(
    _temp_root: &Path,
    temp_root_canon: &Path,
    safe_rel: &str,
) -> Option<PathBuf> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in Path::new(safe_rel).components() {
        match comp {
            std::path::Component::Normal(seg) => parts.push(seg),
            _ => return None,
        }
    }
    let (&file_name, parent_dirs) = parts.split_last()?;

    let mut cur = temp_root_canon.to_path_buf();
    for dir_seg in parent_dirs {
        cur.push(dir_seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let resolved = cur.canonicalize().ok()?;
                if !resolved.starts_with(temp_root_canon) || !resolved.is_dir() {
                    return None;
                }
                cur = resolved;
            }
            Ok(meta) => {
                if !meta.is_dir() {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&cur).ok()?;
            }
            Err(_) => return None,
        }
    }

    let parent_canon = cur.canonicalize().ok()?;
    if !parent_canon.starts_with(temp_root_canon) {
        return None;
    }

    let dst = parent_canon.join(file_name);
    if std::fs::symlink_metadata(&dst).is_ok() {
        return None;
    }
    Some(dst)
}

fn try_copy_missing_extends_file(
    temp_root: &Path,
    temp_root_canon: &Path,
    workdir: &Path,
    workdir_canon: &Path,
    missing_path: &str,
) -> Option<String> {
    let safe_missing = normalize_repo_relative(Path::new(missing_path))?;
    let found_rel = probe_tsconfig_file(Path::new(&safe_missing), workdir)?;
    let safe_found = normalize_repo_relative(Path::new(&found_rel))?;
    let src = workdir.join(&safe_found);
    if !src.is_file() {
        return None;
    }
    let src_canon = src.canonicalize().ok()?;
    if !src_canon.starts_with(workdir_canon) || !src_canon.is_file() {
        return None;
    }

    let dst = ensure_safe_temp_destination(temp_root, temp_root_canon, &safe_found)?;
    let mut src_file = std::fs::File::open(&src_canon).ok()?;
    let mut dst_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dst)
        .ok()?;
    if std::io::copy(&mut src_file, &mut dst_file).is_err() {
        let _ = std::fs::remove_file(&dst);
        return None;
    }
    Some(safe_found)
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

fn resolve_config_dir_path(raw: &str, declaring_dir: &str, governing_dir: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.contains("${configDir}") {
        let expanded = if governing_dir.is_empty() {
            trimmed
                .replace("${configDir}/", "")
                .replace("${configDir}", ".")
        } else {
            trimmed.replace("${configDir}", governing_dir)
        };
        return normalize_repo_relative(Path::new(&expanded));
    }
    anchor_config_path(declaring_dir, trimmed)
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
    workspace_packages: &[LocalPackage],
    local_deps: &[LocalPackage],
) -> ExtendsResolution {
    // Relative path (e.g. "./.generated/tsconfig.json", "./tsconfig.base", "../tsconfig.base.json")
    if is_relative_specifier(target) || target.starts_with('/') {
        let candidate = join_repo_dir(config_dir, target);
        if let Some(found) = probe_tsconfig_file(&candidate, scan_root) {
            return ExtendsResolution::Found(found);
        }
        let missing = normalize_repo_relative(&candidate).unwrap_or_else(|| {
            if config_dir.is_empty() {
                target.to_string()
            } else {
                format!("{config_dir}/{target}")
            }
        });
        return ExtendsResolution::MissingLocal(missing);
    }

    // Local dependency or workspace package (e.g. "@acme/tsconfig/base", "@acme/tsconfig")
    if let Some((pkg, subpath)) = match_package_specifier(target, local_deps)
        .or_else(|| match_package_specifier(target, workspace_packages))
    {
        return resolve_package_tsconfig_extends(pkg, subpath, target, scan_root);
    }

    // External npm package preset (e.g. "some-preset/tsconfig.base")
    ExtendsResolution::External
}

fn resolve_package_tsconfig_extends(
    pkg: &LocalPackage,
    subpath: Option<&str>,
    raw_target: &str,
    scan_root: &Path,
) -> ExtendsResolution {
    if let Some(ref exports) = pkg.exports {
        let export_key = match subpath {
            Some(sub) => format!("./{sub}"),
            None => ".".to_string(),
        };
        let Some((entry, wildcard)) = match_export_entry(&export_key, &exports.entries) else {
            // Undeclared export key: no fallback to any file on disk.
            return ExtendsResolution::MissingLocal(raw_target.to_string());
        };
        let Some(ref raw_targets) = entry.targets else {
            // Explicitly blocked by `null`: no fallback.
            return ExtendsResolution::MissingLocal(raw_target.to_string());
        };
        let mut first_declared: Option<String> = None;
        for raw in raw_targets {
            let sub = match &wildcard {
                Some(w) => raw.replace('*', w),
                None => raw.clone(),
            };
            let candidate = join_repo_dir(&pkg.dir, &sub);
            if first_declared.is_none() {
                first_declared = Some(
                    normalize_repo_relative(&candidate).unwrap_or_else(|| sub.clone()),
                );
            }
            if let Some(found) = probe_tsconfig_file(&candidate, scan_root) {
                return ExtendsResolution::Found(found);
            }
        }
        // Report the declared export target — never fall back to another file in `pkg.dir`.
        return ExtendsResolution::MissingLocal(
            first_declared.unwrap_or_else(|| raw_target.to_string()),
        );
    }

    let found = match subpath {
        None => {
            let mut hit = None;
            for entry in &pkg.entry_candidates {
                if entry.ends_with(".json") {
                    if let Some(f) =
                        probe_tsconfig_file(&join_repo_dir(&pkg.dir, entry), scan_root)
                    {
                        hit = Some(f);
                        break;
                    }
                }
            }
            hit.or_else(|| {
                probe_tsconfig_file(&join_repo_dir(&pkg.dir, "tsconfig.json"), scan_root)
            })
        }
        Some(sub) => probe_tsconfig_file(&join_repo_dir(&pkg.dir, sub), scan_root),
    };
    if let Some(found) = found {
        return ExtendsResolution::Found(found);
    }
    let expected_rel = match subpath {
        Some(sub) => join_repo_dir(&pkg.dir, sub),
        None => join_repo_dir(&pkg.dir, "tsconfig.json"),
    };
    let missing = normalize_repo_relative(&expected_rel)
        .unwrap_or_else(|| raw_target.to_string());
    ExtendsResolution::MissingLocal(missing)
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

// ── Workspace members, local dependencies (`file:`/`link:`/`workspace:`), and `exports` ──

fn match_package_specifier<'a>(
    specifier: &'a str,
    packages: &'a [LocalPackage],
) -> Option<(&'a LocalPackage, Option<&'a str>)> {
    for pkg in packages {
        if specifier == pkg.name {
            return Some((pkg, None));
        }
        if let Some(subpath) = specifier
            .strip_prefix(pkg.name.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
        {
            if !subpath.is_empty() {
                return Some((pkg, Some(subpath)));
            }
        }
    }
    None
}

fn resolve_within_local_package(
    pkg: &LocalPackage,
    subpath: Option<&str>,
    file: &FileNode,
    known_files: &HashSet<&str>,
    is_ts: bool,
    dir_only: bool,
) -> TsJsResolution {
    if let Some(ref exports) = pkg.exports {
        let export_key = match subpath {
            None => ".".to_string(),
            Some(sub) => format!("./{sub}"),
        };
        let Some((entry, wildcard)) = match_export_entry(&export_key, &exports.entries) else {
            // Undeclared subpath (or missing "." root export) is unresolved.
            return TsJsResolution::UnresolvedInternal(UnresolvedImportKind::Workspace);
        };
        let Some(ref raw_targets) = entry.targets else {
            // Explicitly blocked by `"./key": null`.
            return TsJsResolution::UnresolvedInternal(UnresolvedImportKind::Workspace);
        };

        // 1. Try each declared export target (with dist/build/out/lib -> src source mapping).
        for raw_target in raw_targets {
            let substituted = match &wildcard {
                Some(w) => raw_target.replace('*', w),
                None => raw_target.clone(),
            };
            if let Some(target) = resolve_package_target_path(
                &pkg.dir,
                &substituted,
                known_files,
                is_ts,
                dir_only,
            ) {
                return if target == file.path {
                    TsJsResolution::SelfImport
                } else {
                    TsJsResolution::Resolved(target)
                };
            }
        }

        // 2. Declared in `exports`: keep source lookup fallback (e.g. `./ops` -> `src/ops/index.ts`).
        if let Some(res) = resolve_package_source_fallback(
            pkg,
            subpath,
            file,
            known_files,
            is_ts,
            dir_only,
        ) {
            return res;
        }

        return TsJsResolution::UnresolvedInternal(UnresolvedImportKind::Workspace);
    }

    // Package without `exports`: resolve via `source`/`main`/`module` and source directories.
    resolve_package_source_fallback(pkg, subpath, file, known_files, is_ts, dir_only)
        .unwrap_or(TsJsResolution::UnresolvedInternal(UnresolvedImportKind::Workspace))
}

fn resolve_package_source_fallback(
    pkg: &LocalPackage,
    subpath: Option<&str>,
    file: &FileNode,
    known_files: &HashSet<&str>,
    is_ts: bool,
    dir_only: bool,
) -> Option<TsJsResolution> {
    match subpath {
        None => {
            for entry in &pkg.entry_candidates {
                if let Some(target) =
                    resolve_package_target_path(&pkg.dir, entry, known_files, is_ts, false)
                {
                    return Some(if target == file.path {
                        TsJsResolution::SelfImport
                    } else {
                        TsJsResolution::Resolved(target)
                    });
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
            None
        }
        Some(sub) => {
            let probes = [
                join_repo_dir(&pkg.dir, sub),
                join_repo_dir(&pkg.dir, &format!("src/{sub}")),
            ];
            for candidate in probes {
                if let Some(norm) = normalize_repo_relative(&candidate) {
                    if let Some(target) = resolve_ts_js_path(&norm, known_files, is_ts, dir_only) {
                        return Some(if target == file.path {
                            TsJsResolution::SelfImport
                        } else {
                            TsJsResolution::Resolved(target)
                        });
                    }
                }
            }
            None
        }
    }
}

/// Resolve a package target path (from `exports`, `main`, `module`, `source`) relative to
/// `pkg_dir`, mapping compiled build outputs (`dist/`, `build/`, `out/`, `lib/`) to source
/// files under `src/` (or package root) so e.g. `./dist/ops/index.js` reaches `src/ops/index.ts`.
fn resolve_package_target_path(
    pkg_dir: &str,
    raw_target: &str,
    known_files: &HashSet<&str>,
    is_ts: bool,
    dir_only: bool,
) -> Option<String> {
    let cleaned = raw_target.trim().replace('\\', "/");
    let stripped = cleaned.trim_start_matches("./");

    // `(path, is_ts)`: the source of a build output is looked up as TypeScript first, also for a
    // JavaScript importer, because `dist/x.js` is compiled from `src/x.ts`.
    let mut probes: Vec<(String, bool)> = Vec::new();
    let build_rest = stripped
        .strip_prefix("dist/")
        .or_else(|| stripped.strip_prefix("build/"))
        .or_else(|| stripped.strip_prefix("out/"));
    if let Some(rest) = build_rest {
        // For compiled output dirs, prefer `src/` source before compiled output or root fallback.
        probes.push((format!("src/{rest}"), true));
        probes.push((stripped.to_string(), is_ts));
        probes.push((rest.to_string(), true));
    } else if let Some(rest) = stripped.strip_prefix("lib/") {
        probes.push((stripped.to_string(), is_ts));
        probes.push((format!("src/{rest}"), true));
        probes.push((rest.to_string(), true));
    } else {
        probes.push((stripped.to_string(), is_ts));
    }

    for (probe, is_ts) in probes {
        let candidate = join_repo_dir(pkg_dir, &probe);
        let Some(norm) = normalize_repo_relative(&candidate) else {
            continue;
        };
        // Declaration targets (`.d.ts`/`.d.mts`/`.d.cts`) map to source `.ts`/`.mts`/`.cts` first.
        for dts_suffix in [".d.ts", ".d.mts", ".d.cts"] {
            if let Some(stem) = norm.strip_suffix(dts_suffix) {
                if let Some(target) = resolve_ts_js_path(stem, known_files, true, false) {
                    return Some(target);
                }
            }
        }
        if let Some(target) = resolve_ts_js_path(&norm, known_files, is_ts, dir_only) {
            return Some(target);
        }
    }

    None
}

fn parse_package_exports(val: &serde_json::Value) -> Option<PackageExports> {
    match val {
        serde_json::Value::Null => Some(PackageExports {
            entries: Vec::new(),
        }),
        serde_json::Value::String(_) | serde_json::Value::Array(_) => {
            let targets = extract_export_targets(val);
            let entry = build_export_entry(".", Some(targets))?;
            Some(PackageExports {
                entries: vec![entry],
            })
        }
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                return Some(PackageExports {
                    entries: Vec::new(),
                });
            }
            let is_subpath_map = map.keys().any(|k| k.starts_with('.'));
            if !is_subpath_map {
                let targets = extract_export_targets(val);
                let entry = build_export_entry(".", Some(targets))?;
                return Some(PackageExports {
                    entries: vec![entry],
                });
            }
            let mut entries = Vec::new();
            for (key, target_val) in map {
                if !key.starts_with('.') {
                    continue;
                }
                let targets = if target_val.is_null() {
                    None
                } else {
                    Some(extract_export_targets(target_val))
                };
                if let Some(entry) = build_export_entry(key, targets) {
                    entries.push(entry);
                }
            }
            sort_export_entries(&mut entries);
            Some(PackageExports { entries })
        }
        _ => None,
    }
}

fn extract_export_targets(val: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    collect_export_targets(val, &mut out);
    let mut deduped = Vec::with_capacity(out.len());
    for item in out {
        if !deduped.contains(&item) {
            deduped.push(item);
        }
    }
    deduped
}

fn collect_export_targets(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_export_targets(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for &cond in EXPORT_CONDITION_ORDER {
                if let Some(v) = map.get(cond) {
                    collect_export_targets(v, out);
                }
            }
            let mut other_keys: Vec<&String> = map
                .keys()
                .filter(|k| !EXPORT_CONDITION_ORDER.contains(&k.as_str()))
                .collect();
            other_keys.sort();
            for k in other_keys {
                if let Some(v) = map.get(k) {
                    collect_export_targets(v, out);
                }
            }
        }
        _ => {}
    }
}

fn build_export_entry(key: &str, targets: Option<Vec<String>>) -> Option<ExportEntry> {
    if key.is_empty() {
        return None;
    }
    let (prefix, suffix) = match key.find('*') {
        Some(idx) => {
            if key[idx + 1..].contains('*') {
                return None;
            }
            (key[..idx].to_string(), Some(key[idx + 1..].to_string()))
        }
        None => (key.to_string(), None),
    };
    Some(ExportEntry {
        key: key.to_string(),
        prefix,
        suffix,
        targets,
    })
}

fn sort_export_entries(entries: &mut [ExportEntry]) {
    entries.sort_by(|a, b| {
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
            .then_with(|| a.key.cmp(&b.key))
    });
}

fn match_export_entry<'a>(
    export_key: &str,
    entries: &'a [ExportEntry],
) -> Option<(&'a ExportEntry, Option<String>)> {
    for entry in entries {
        match &entry.suffix {
            None => {
                if export_key == entry.key {
                    return Some((entry, None));
                }
            }
            Some(sfx) => {
                if export_key.len() >= entry.prefix.len() + sfx.len()
                    && export_key.starts_with(entry.prefix.as_str())
                    && export_key.ends_with(sfx.as_str())
                {
                    let matched =
                        &export_key[entry.prefix.len()..export_key.len() - sfx.len()];
                    return Some((entry, Some(matched.to_string())));
                }
            }
        }
    }
    None
}

fn load_local_package_from_dir(
    dir: &str,
    scan_root: &Path,
    override_name: Option<&str>,
) -> Option<LocalPackage> {
    let pkg_json_path = if dir.is_empty() {
        scan_root.join("package.json")
    } else {
        scan_root.join(dir).join("package.json")
    };
    let parsed_json = std::fs::read_to_string(&pkg_json_path)
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok());

    let name = match override_name {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ => parsed_json
            .as_ref()
            .and_then(|j| j.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string(),
    };

    let mut entry_candidates = Vec::new();
    let mut exports = None;
    if let Some(json) = parsed_json {
        for field in ["source", "main", "module"] {
            if let Some(val) = json.get(field).and_then(|v| v.as_str()) {
                let cleaned = val.trim();
                if !cleaned.is_empty() && !entry_candidates.iter().any(|e| e == cleaned) {
                    entry_candidates.push(cleaned.to_string());
                }
            }
        }
        if let Some(exp_val) = json.get("exports") {
            exports = parse_package_exports(exp_val);
        }
    }

    Some(LocalPackage {
        name,
        dir: dir.to_string(),
        entry_candidates,
        exports,
    })
}

fn find_nearest_package_dir(
    start_dir: &str,
    scan_root: &Path,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(cached) = cache.get(start_dir) {
        return cached.clone();
    }
    let mut visited: Vec<String> = Vec::new();
    let mut cur = start_dir.to_string();
    let found = loop {
        if let Some(cached) = cache.get(&cur) {
            break cached.clone();
        }
        let candidate = if cur.is_empty() {
            scan_root.join("package.json")
        } else {
            scan_root.join(&cur).join("package.json")
        };
        if candidate.is_file() {
            break Some(cur.clone());
        }
        visited.push(cur.clone());
        if cur.is_empty() {
            break None;
        }
        cur = match cur.rsplit_once('/') {
            Some((parent, _)) => parent.to_string(),
            None => String::new(),
        };
    };
    cache.insert(start_dir.to_string(), found.clone());
    for v in visited {
        cache.insert(v, found.clone());
    }
    found
}

/// Parse `file:`, `link:`, and `workspace:` dependencies declared in `pkg_dir/package.json`.
fn load_package_local_deps(
    pkg_dir: &str,
    scan_root: &Path,
    workspace_packages: &[LocalPackage],
) -> Vec<LocalPackage> {
    let pkg_json_path = if pkg_dir.is_empty() {
        scan_root.join("package.json")
    } else {
        scan_root.join(pkg_dir).join("package.json")
    };
    let Ok(content) = std::fs::read_to_string(&pkg_json_path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) else {
        return Vec::new();
    };

    let mut deps = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    for section in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        let Some(obj) = json.get(section).and_then(|v| v.as_object()) else {
            continue;
        };
        for (dep_name, val) in obj {
            let Some(raw_spec) = val.as_str() else {
                continue;
            };
            if seen_names.contains(dep_name) {
                continue;
            }
            let spec = raw_spec.trim();
            if let Some(rel) = spec
                .strip_prefix("file:")
                .or_else(|| spec.strip_prefix("link:"))
            {
                let rel = rel.trim();
                if let Some(target_dir) = normalize_repo_relative(&join_repo_dir(pkg_dir, rel)) {
                    if scan_root.join(&target_dir).is_dir() {
                        if let Some(pkg) =
                            load_local_package_from_dir(&target_dir, scan_root, Some(dep_name))
                        {
                            seen_names.insert(dep_name.clone());
                            deps.push(pkg);
                        }
                    }
                }
            } else if let Some(ws_spec) = spec.strip_prefix("workspace:") {
                let ws_spec = ws_spec.trim();
                if is_relative_specifier(ws_spec) {
                    if let Some(target_dir) =
                        normalize_repo_relative(&join_repo_dir(pkg_dir, ws_spec))
                    {
                        if scan_root.join(&target_dir).is_dir() {
                            if let Some(pkg) =
                                load_local_package_from_dir(&target_dir, scan_root, Some(dep_name))
                            {
                                seen_names.insert(dep_name.clone());
                                deps.push(pkg);
                            }
                        }
                    }
                } else {
                    // `workspace:*`, `workspace:^`, or aliased `workspace:@scope/real@*`
                    let target_pkg_name = ws_spec
                        .rfind('@')
                        .filter(|&idx| idx > 0)
                        .map(|idx| &ws_spec[..idx])
                        .unwrap_or(dep_name.as_str());
                    if let Some(ws_pkg) = workspace_packages
                        .iter()
                        .find(|p| p.name == target_pkg_name)
                    {
                        let mut cloned = ws_pkg.clone();
                        cloned.name = dep_name.clone();
                        seen_names.insert(dep_name.clone());
                        deps.push(cloned);
                    }
                }
            }
        }
    }

    sort_local_packages(&mut deps);
    deps
}

struct WorkspacePattern {
    negated: bool,
    segments: Vec<String>,
}

/// Discover ONLY packages that are members of the root workspace
/// (`pnpm-workspace.yaml` `packages` or root `package.json` `workspaces`),
/// respecting negative (`!`) patterns in order. Any stray `package.json` in
/// the tree is ignored.
fn discover_workspace_packages(scan_root: &Path) -> Vec<LocalPackage> {
    let raw_patterns = read_root_workspace_patterns(scan_root);
    if raw_patterns.is_empty() {
        return Vec::new();
    }

    let mut patterns: Vec<WorkspacePattern> = Vec::new();
    for raw in raw_patterns {
        let trimmed = raw.trim().replace('\\', "/");
        if trimmed.is_empty() {
            continue;
        }
        let (negated, rest) = match trimmed.strip_prefix('!') {
            Some(r) => (true, r),
            None => (false, trimmed.as_str()),
        };
        let cleaned = rest
            .trim()
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/')
            .trim_end_matches("/package.json");
        if cleaned.is_empty() && rest.trim() != "." && rest.trim() != "./" {
            continue;
        }
        let segments: Vec<String> = if cleaned == "." || cleaned.is_empty() {
            Vec::new()
        } else {
            cleaned
                .split('/')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        };
        patterns.push(WorkspacePattern { negated, segments });
    }

    // Collect candidate directories with `package.json` from positive patterns.
    let mut candidate_dirs: BTreeSet<String> = BTreeSet::new();
    for pat in patterns.iter().filter(|p| !p.negated) {
        collect_workspace_pattern_dirs(scan_root, &pat.segments, &mut candidate_dirs);
    }

    // Evaluate positive and negative patterns in declaration order.
    let mut packages = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for dir in candidate_dirs {
        let dir_segs: Vec<&str> = if dir.is_empty() {
            Vec::new()
        } else {
            dir.split('/').filter(|s| !s.is_empty()).collect()
        };
        let mut included = false;
        for pat in &patterns {
            let pat_refs: Vec<&str> = pat.segments.iter().map(|s| s.as_str()).collect();
            if glob_segments_match(&pat_refs, &dir_segs) {
                included = !pat.negated;
            }
        }
        if !included {
            continue;
        }
        if let Some(pkg) = load_local_package_from_dir(&dir, scan_root, None) {
            if seen.insert((pkg.name.clone(), pkg.dir.clone())) {
                packages.push(pkg);
            }
        }
    }

    // The workspace root itself counts as a workspace member when its package.json has a name
    // (unless explicitly negated with `!.`).
    let root_explicitly_negated = patterns
        .iter()
        .rfind(|p| p.segments.is_empty())
        .is_some_and(|p| p.negated);
    if !root_explicitly_negated {
        if let Some(root_pkg) = load_local_package_from_dir("", scan_root, None) {
            if seen.insert((root_pkg.name.clone(), root_pkg.dir.clone())) {
                packages.push(root_pkg);
            }
        }
    }

    sort_local_packages(&mut packages);
    packages
}

fn sort_local_packages(packages: &mut [LocalPackage]) {
    packages.sort_by(|a, b| {
        b.name
            .len()
            .cmp(&a.name.len())
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.dir.cmp(&b.dir))
    });
}

fn read_root_workspace_patterns(scan_root: &Path) -> Vec<String> {
    // pnpm-workspace.yaml takes precedence when it declares `packages`.
    if let Ok(content) = std::fs::read_to_string(scan_root.join("pnpm-workspace.yaml")) {
        if let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&content) {
            if let Some(arr) = yaml.get("packages").and_then(|v| v.as_sequence()) {
                let pats: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                if !pats.is_empty() {
                    return pats;
                }
            }
        }
    }

    let mut patterns = Vec::new();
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
    patterns
}

fn collect_workspace_pattern_dirs(
    scan_root: &Path,
    segments: &[String],
    out: &mut BTreeSet<String>,
) {
    if segments.is_empty() {
        if scan_root.join("package.json").is_file() {
            out.insert(String::new());
        }
        return;
    }

    let first_glob = segments
        .iter()
        .position(|s| s.contains('*') || s.contains('?'));

    let Some(glob_idx) = first_glob else {
        let exact = segments.join("/");
        if scan_root.join(&exact).join("package.json").is_file() {
            out.insert(exact);
        }
        return;
    };

    let prefix = segments[..glob_idx].join("/");
    let start_dir = if prefix.is_empty() {
        scan_root.to_path_buf()
    } else {
        scan_root.join(&prefix)
    };
    if !start_dir.is_dir() {
        return;
    }

    let has_globstar = segments[glob_idx..].iter().any(|s| s == "**");
    let max_depth = if has_globstar {
        12
    } else {
        segments.len() - glob_idx
    };

    walk_workspace_dirs(scan_root, &start_dir, max_depth, out);
}

fn walk_workspace_dirs(
    scan_root: &Path,
    dir: &Path,
    remaining_depth: usize,
    out: &mut BTreeSet<String>,
) {
    if dir != scan_root && dir.join("package.json").is_file() {
        if let Ok(rel) = dir.strip_prefix(scan_root) {
            out.insert(normalize_slashes(&rel.to_string_lossy()));
        }
    }
    if remaining_depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".git" || name_str == "node_modules" {
            continue;
        }
        walk_workspace_dirs(scan_root, &path, remaining_depth - 1, out);
    }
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
                comment_lines: None, imp_sites: Vec::new(),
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
        // TypeScript `extends` replaces `compilerOptions.paths` as a whole: `./tsconfig.extra`'s
        // `paths` completely replaces `@acme/tsconfig/base`'s `paths`, so `@ws/a` no longer maps.
        assert_eq!(targets.len(), 2, "got {:?}", targets);
        assert!(
            !targets.contains("packages/shared/src/a.ts"),
            "earlier parent's paths must be replaced, not merged"
        );
        assert!(targets.contains("packages/override/src/b.ts"));
        assert!(targets.contains("apps/web/src/c.ts"));
        assert!(gr.unresolved_internal.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_child_paths_replaces_parent_paths_and_new_baseurl_moves_anchor() {
        // Part A: child's `paths` replaces parent's entire `paths`.
        let tmp = unique_tmp("child_replaces_paths");
        std::fs::create_dir_all(tmp.join("apps/web/src")).unwrap();
        std::fs::create_dir_all(tmp.join("packages/shared/src")).unwrap();
        std::fs::write(
            tmp.join("tsconfig.base.json"),
            r#"{
              "compilerOptions": {
                "paths": {
                  "@parent/*": ["./packages/shared/src/*"]
                }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/web/tsconfig.json"),
            r#"{
              "extends": "../../tsconfig.base.json",
              "compilerOptions": {
                "paths": {
                  "@child/*": ["./src/*"]
                }
              }
            }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("apps/web/src/main.ts", &["@parent/a", "@child/b"]),
            ts_file("packages/shared/src/a.ts", &[]),
            ts_file("apps/web/src/b.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);
        let targets: Vec<&str> = gr.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(targets, vec!["apps/web/src/b.ts"], "child paths must replace parent paths");
        let _ = std::fs::remove_dir_all(&tmp);

        // Part B: child's new `baseUrl` moves the anchor of inherited `paths` (even when parent had its own `baseUrl`).
        let tmp2 = unique_tmp("new_baseurl_moves_anchor");
        std::fs::create_dir_all(tmp2.join("old_root/lib")).unwrap();
        std::fs::create_dir_all(tmp2.join("apps/web/new_root/lib")).unwrap();
        std::fs::write(
            tmp2.join("tsconfig.base.json"),
            r#"{
              "compilerOptions": {
                "baseUrl": "./old_root",
                "paths": {
                  "@kit/*": ["lib/*"]
                }
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp2.join("apps/web/tsconfig.json"),
            r#"{
              "extends": "../../tsconfig.base.json",
              "compilerOptions": {
                "baseUrl": "./new_root"
              }
            }"#,
        )
        .unwrap();

        let files2 = vec![
            ts_file("apps/web/src/entry.ts", &["@kit/helper"]),
            ts_file("old_root/lib/helper.ts", &[]),
            ts_file("apps/web/new_root/lib/helper.ts", &[]),
        ];
        let refs2: Vec<&FileNode> = files2.iter().collect();
        let gr2 = build_graphs_with_sites(&refs2, Some(&tmp2), 5, None);
        let targets2: Vec<&str> = gr2.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(
            targets2,
            vec!["apps/web/new_root/lib/helper.ts"],
            "new baseUrl must move anchor of inherited paths"
        );
        let _ = std::fs::remove_dir_all(&tmp2);

        // Part C: workspace-package `extends` still inherits `paths` when later parent omits `paths`.
        let tmp3 = unique_tmp("ws_extends_inherits_when_unreplaced");
        std::fs::create_dir_all(tmp3.join("packages/tsconfig")).unwrap();
        std::fs::create_dir_all(tmp3.join("packages/shared/src")).unwrap();
        std::fs::create_dir_all(tmp3.join("apps/web/src")).unwrap();
        std::fs::write(
            tmp3.join("package.json"),
            r#"{ "name": "mono", "private": true, "workspaces": ["packages/*", "apps/*"] }"#,
        )
        .unwrap();
        std::fs::write(
            tmp3.join("packages/tsconfig/package.json"),
            r#"{ "name": "@acme/tsconfig" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp3.join("packages/tsconfig/base.json"),
            r#"{ "compilerOptions": { "paths": { "@ws/*": ["../shared/src/*"] } } }"#,
        )
        .unwrap();
        std::fs::write(
            tmp3.join("apps/web/tsconfig.flags.json"),
            r#"{ "compilerOptions": { "strict": true } }"#,
        )
        .unwrap();
        std::fs::write(
            tmp3.join("apps/web/tsconfig.json"),
            r#"{ "extends": ["@acme/tsconfig/base", "./tsconfig.flags"] }"#,
        )
        .unwrap();

        let files3 = vec![
            ts_file("apps/web/src/main.ts", &["@ws/a"]),
            ts_file("packages/shared/src/a.ts", &[]),
        ];
        let refs3: Vec<&FileNode> = files3.iter().collect();
        let gr3 = build_graphs_with_sites(&refs3, Some(&tmp3), 5, None);
        let targets3: Vec<&str> = gr3.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(targets3, vec!["packages/shared/src/a.ts"]);
        let _ = std::fs::remove_dir_all(&tmp3);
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
                crate::core::types::ImportSite { module: "@acme/core".to_string(), line: 1, kind: crate::core::types::ImportKind::Runtime },
                crate::core::types::ImportSite { module: "@acme/core/math".to_string(), line: 2, kind: crate::core::types::ImportKind::Runtime },
                crate::core::types::ImportSite { module: "@app/present".to_string(), line: 3, kind: crate::core::types::ImportKind::Runtime },
                crate::core::types::ImportSite { module: "./missing-rel".to_string(), line: 5, kind: crate::core::types::ImportKind::Runtime },
                crate::core::types::ImportSite { module: "@app/missing-alias".to_string(), line: 8, kind: crate::core::types::ImportKind::Runtime },
                crate::core::types::ImportSite { module: "@acme/core/missing-subpath".to_string(), line: 11, kind: crate::core::types::ImportKind::Runtime },
                crate::core::types::ImportSite { module: "react".to_string(), line: 14, kind: crate::core::types::ImportKind::Runtime },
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

    #[test]
    fn stray_package_json_and_negated_workspace_register_nothing() {
        let tmp = unique_tmp("ws_negative_and_stray");
        std::fs::create_dir_all(tmp.join("packages/included/src")).unwrap();
        std::fs::create_dir_all(tmp.join("packages/excluded/src")).unwrap();
        std::fs::create_dir_all(tmp.join("extras/stray/src")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/web/src")).unwrap();

        std::fs::write(
            tmp.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n  - '!packages/excluded'\n  - 'apps/*'\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/included/package.json"),
            r#"{ "name": "@acme/included" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/excluded/package.json"),
            r#"{ "name": "@acme/excluded" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("extras/stray/package.json"),
            r#"{ "name": "@acme/stray" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/web/package.json"),
            r#"{ "name": "@acme/web" }"#,
        )
        .unwrap();

        let files = vec![
            ts_file(
                "apps/web/src/main.ts",
                &["@acme/included", "@acme/excluded", "@acme/stray"],
            ),
            ts_file("packages/included/src/index.ts", &[]),
            ts_file("packages/excluded/src/index.ts", &[]),
            ts_file("extras/stray/src/index.ts", &[]),
            make_file("package.json", "extras/stray/package.json", "json", None),
            make_file("package.json", "packages/excluded/package.json", "json", None),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        let targets: Vec<&str> = gr.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(targets, vec!["packages/included/src/index.ts"]);
        assert!(
            gr.unresolved_internal.is_empty(),
            "negated and stray packages must be treated as external, got {:?}",
            gr.unresolved_internal
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn file_link_and_workspace_dependencies_scope_to_importing_package() {
        let tmp = unique_tmp("local_deps_scoped");
        std::fs::create_dir_all(tmp.join("apps/consumer/src")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/bystander/src")).unwrap();
        std::fs::create_dir_all(tmp.join("libs/alpha/src")).unwrap();
        std::fs::create_dir_all(tmp.join("libs/beta/src")).unwrap();
        std::fs::create_dir_all(tmp.join("libs/gamma/src")).unwrap();

        // No root workspace file — only `apps/consumer/package.json` declares local deps.
        std::fs::write(
            tmp.join("apps/consumer/package.json"),
            r#"{
              "name": "consumer",
              "dependencies": {
                "@local/alpha": "file:../../libs/alpha",
                "@local/beta": "link:../../libs/beta"
              },
              "devDependencies": {
                "@local/gamma": "workspace:../../libs/gamma"
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/bystander/package.json"),
            r#"{ "name": "bystander" }"#,
        )
        .unwrap();
        std::fs::write(tmp.join("libs/alpha/package.json"), r#"{ "name": "alpha-pkg" }"#).unwrap();
        std::fs::write(tmp.join("libs/beta/package.json"), r#"{ "name": "beta-pkg" }"#).unwrap();
        std::fs::write(tmp.join("libs/gamma/package.json"), r#"{ "name": "gamma-pkg" }"#).unwrap();

        let files = vec![
            ts_file(
                "apps/consumer/src/index.ts",
                &["@local/alpha", "@local/beta", "@local/gamma"],
            ),
            ts_file(
                "apps/bystander/src/index.ts",
                &["@local/alpha", "@local/beta", "@local/gamma", "alpha-pkg"],
            ),
            ts_file("libs/alpha/src/index.ts", &[]),
            ts_file("libs/beta/src/index.ts", &[]),
            ts_file("libs/gamma/src/index.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        let consumer_targets: HashSet<&str> = gr
            .import_edges
            .iter()
            .filter(|e| e.from_file == "apps/consumer/src/index.ts")
            .map(|e| e.to_file.as_str())
            .collect();
        assert_eq!(consumer_targets.len(), 3, "got {:?}", consumer_targets);
        assert!(consumer_targets.contains("libs/alpha/src/index.ts"));
        assert!(consumer_targets.contains("libs/beta/src/index.ts"));
        assert!(consumer_targets.contains("libs/gamma/src/index.ts"));

        let bystander_edges: Vec<&str> = gr
            .import_edges
            .iter()
            .filter(|e| e.from_file == "apps/bystander/src/index.ts")
            .map(|e| e.to_file.as_str())
            .collect();
        assert!(
            bystander_edges.is_empty(),
            "bystander must not inherit consumer's file:/link:/workspace: deps: {:?}",
            bystander_edges
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn package_exports_gates_subpaths_and_maps_dist_to_src() {
        let tmp = unique_tmp("pkg_exports");
        std::fs::create_dir_all(tmp.join("packages/kit/src/ops")).unwrap();
        std::fs::create_dir_all(tmp.join("packages/kit/src/utils/private")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/web/src")).unwrap();

        std::fs::write(
            tmp.join("package.json"),
            r#"{ "name": "mono", "private": true, "workspaces": ["packages/*", "apps/*"] }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/kit/package.json"),
            r#"{
              "name": "@acme/kit",
              "exports": {
                ".": { "types": "./dist/index.d.ts", "import": "./dist/index.js" },
                "./ops": { "types": "./dist/ops/index.d.ts", "import": "./dist/ops/index.js" },
                "./utils/*": { "import": "./dist/utils/*.js" },
                "./tools/*": { "import": "./dist/utils/*.js" },
                "./utils/private/*": null
              }
            }"#,
        )
        .unwrap();

        let files = vec![
            ts_file(
                "apps/web/src/main.ts",
                &[
                    "@acme/kit",
                    "@acme/kit/ops",
                    "@acme/kit/utils/format",
                    "@acme/kit/utils/private/secret",
                    "@acme/kit/internal",
                ],
            ),
            ts_file("apps/web/scripts/check.mjs", &["@acme/kit/tools/format"]),
            ts_file("packages/kit/src/index.ts", &[]),
            ts_file("packages/kit/src/ops/index.ts", &[]),
            ts_file("packages/kit/src/utils/format.ts", &[]),
            ts_file("packages/kit/src/utils/private/secret.ts", &[]),
            ts_file("packages/kit/src/internal.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        let targets: HashSet<&str> = gr.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(targets.len(), 3, "got {:?}", targets);
        assert!(targets.contains("packages/kit/src/index.ts"));
        assert!(targets.contains("packages/kit/src/ops/index.ts"));
        assert!(targets.contains("packages/kit/src/utils/format.ts"));

        // A JavaScript importer reaches the TypeScript source of the build output too.
        assert!(gr.import_edges.iter().any(|e| e.from_file == "apps/web/scripts/check.mjs"
            && e.to_file == "packages/kit/src/utils/format.ts"));

        let unresolved_specs: HashSet<&str> = gr
            .unresolved_internal
            .iter()
            .map(|u| u.specifier.as_str())
            .collect();
        assert_eq!(unresolved_specs.len(), 2, "got {:?}", gr.unresolved_internal);
        assert!(unresolved_specs.contains("@acme/kit/internal"));
        assert!(unresolved_specs.contains("@acme/kit/utils/private/secret"));
        assert!(gr
            .unresolved_internal
            .iter()
            .all(|u| u.kind == UnresolvedImportKind::Workspace));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn typescript_js_mjs_cjs_imports_prefer_ts_sources_over_sibling_js() {
        let tmp = unique_tmp("ts_prefers_ts_over_sibling_js");
        std::fs::create_dir_all(tmp.join("src")).unwrap();

        let files = vec![
            ts_file(
                "src/ts_caller.ts",
                &[
                    "./panel.js",
                    "./widget.js",
                    "./x_mts.js",
                    "./x_cts.js",
                    "./x_dts.js",
                    "./dual.mjs",
                    "./esm_ts.mjs",
                    "./dual.cjs",
                    "./cjs_ts.cjs",
                    "./only_js.js",
                ],
            ),
            ts_file(
                "src/js_caller.js",
                &["./panel.js", "./dual.mjs", "./dual.cjs"],
            ),
            ts_file("src/panel.ts", &[]),
            ts_file("src/panel.js", &[]),
            ts_file("src/widget.tsx", &[]),
            ts_file("src/widget.js", &[]),
            ts_file("src/x_mts.mts", &[]),
            ts_file("src/x_mts.js", &[]),
            ts_file("src/x_cts.cts", &[]),
            ts_file("src/x_cts.js", &[]),
            ts_file("src/x_dts.d.ts", &[]),
            ts_file("src/x_dts.js", &[]),
            ts_file("src/dual.mts", &[]),
            ts_file("src/dual.mjs", &[]),
            ts_file("src/esm_ts.ts", &[]),
            ts_file("src/esm_ts.mjs", &[]),
            ts_file("src/dual.cts", &[]),
            ts_file("src/dual.cjs", &[]),
            ts_file("src/cjs_ts.ts", &[]),
            ts_file("src/cjs_ts.cjs", &[]),
            ts_file("src/only_js.js", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        let ts_targets: HashSet<&str> = gr
            .import_edges
            .iter()
            .filter(|e| e.from_file == "src/ts_caller.ts")
            .map(|e| e.to_file.as_str())
            .collect();
        assert_eq!(ts_targets.len(), 10, "got {:?}", ts_targets);
        // `./x.js` prefers only `.ts` or `.tsx`; otherwise literal `.js` wins.
        assert!(ts_targets.contains("src/panel.ts"));
        assert!(ts_targets.contains("src/widget.tsx"));
        assert!(ts_targets.contains("src/x_mts.js"), "literal .js must beat .mts");
        assert!(ts_targets.contains("src/x_cts.js"), "literal .js must beat .cts");
        assert!(ts_targets.contains("src/x_dts.js"), "literal .js must beat .d.ts");
        // `./dual.mjs` prefers only `.mts`; otherwise literal `.mjs` wins.
        assert!(ts_targets.contains("src/dual.mts"));
        assert!(ts_targets.contains("src/esm_ts.mjs"), "literal .mjs must beat .ts");
        // `./dual.cjs` prefers only `.cts`; otherwise literal `.cjs` wins.
        assert!(ts_targets.contains("src/dual.cts"));
        assert!(ts_targets.contains("src/cjs_ts.cjs"), "literal .cjs must beat .ts");
        assert!(ts_targets.contains("src/only_js.js"));

        let js_targets: HashSet<&str> = gr
            .import_edges
            .iter()
            .filter(|e| e.from_file == "src/js_caller.js")
            .map(|e| e.to_file.as_str())
            .collect();
        assert_eq!(js_targets.len(), 3, "got {:?}", js_targets);
        assert!(js_targets.contains("src/panel.js"));
        assert!(js_targets.contains("src/dual.mjs"));
        assert!(js_targets.contains("src/dual.cjs"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn js_mjs_cjs_never_resolve_disallowed_extensions_when_literal_absent() {
        let tmp = unique_tmp("js_esm_strict_when_literal_absent");
        std::fs::create_dir_all(tmp.join("src")).unwrap();

        let files = vec![
            ts_file(
                "src/ts_caller.ts",
                &[
                    "./dual.mjs",
                    "./dual.cjs",
                    "./only_mts.js",
                    "./only_cts.js",
                    "./only_dts.js",
                    "./only_js.jsx",
                ],
            ),
            ts_file(
                "src/js_caller.js",
                &["./only_ts.js", "./only_mts.mjs", "./only_cts.cjs"],
            ),
            ts_file("src/dual.ts", &[]),
            ts_file("src/only_mts.mts", &[]),
            ts_file("src/only_cts.cts", &[]),
            ts_file("src/only_dts.d.ts", &[]),
            ts_file("src/only_js.js", &[]),
            ts_file("src/only_ts.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert!(
            gr.import_edges.is_empty(),
            "disallowed JS/MJS/CJS substitutions must not resolve when literal file is absent: {:?}",
            gr.import_edges
        );
        assert_eq!(
            gr.unresolved_internal.len(),
            9,
            "all 9 disallowed imports should be reported as unresolved: {:?}",
            gr.unresolved_internal
        );
        assert!(gr
            .unresolved_internal
            .iter()
            .all(|u| u.kind == UnresolvedImportKind::Relative));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_local_extends_reported_with_bare_import_count_while_external_ignored() {
        let tmp = unique_tmp("missing_extends");
        std::fs::create_dir_all(tmp.join("apps/web/src/boot")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/mobile/src")).unwrap();

        std::fs::write(
            tmp.join("apps/web/tsconfig.json"),
            r#"{ "extends": "./.generated/tsconfig.json" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/mobile/tsconfig.json"),
            r#"{ "extends": "some-external-preset/tsconfig.base" }"#,
        )
        .unwrap();

        let files = vec![
            ts_file(
                "apps/web/src/main.ts",
                &["./local", "boot/api", "stores/auth", "vue"],
            ),
            ts_file("apps/web/src/local.ts", &[]),
            ts_file("apps/web/src/boot/api.ts", &[]), // must NOT be guessed by name!
            ts_file("apps/mobile/src/app.ts", &["react"]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        // Only the relative `./local` resolves; `boot/api` must NOT be name-guessed.
        let targets: Vec<&str> = gr.import_edges.iter().map(|e| e.to_file.as_str()).collect();
        assert_eq!(targets, vec!["apps/web/src/local.ts"]);

        // External preset `some-external-preset/tsconfig.base` is ignored; local missing file is reported.
        assert_eq!(gr.missing_tsconfig_extends.len(), 1, "got {:?}", gr.missing_tsconfig_extends);
        let item = &gr.missing_tsconfig_extends[0];
        assert_eq!(item.missing_path, "apps/web/.generated/tsconfig.json");
        assert_eq!(item.needed_by, vec!["apps/web/tsconfig.json".to_string()]);
        assert_eq!(item.unresolved_bare_imports, 3);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tsconfig_extends_package_with_exports_reports_declared_target_without_fallback() {
        let tmp = unique_tmp("extends_pkg_exports_no_fallback");
        std::fs::create_dir_all(tmp.join("packages/tsconfig/configs")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/a/src")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/b/src")).unwrap();
        std::fs::create_dir_all(tmp.join("apps/c/src")).unwrap();

        std::fs::write(
            tmp.join("package.json"),
            r#"{ "name": "mono", "private": true, "workspaces": ["packages/*", "apps/*"] }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/tsconfig/package.json"),
            r#"{
              "name": "@acme/tsconfig",
              "exports": {
                "./base": "./configs/base.json",
                "./blocked": null
              }
            }"#,
        )
        .unwrap();
        // Decoy files at package root that MUST NOT be fallen back to.
        std::fs::write(
            tmp.join("packages/tsconfig/base.json"),
            r#"{ "compilerOptions": { "paths": { "@wrong/*": ["../../apps/a/src/*"] } } }"#,
        )
        .unwrap();
        std::fs::write(tmp.join("packages/tsconfig/secret.json"), r#"{}"#).unwrap();
        std::fs::write(tmp.join("packages/tsconfig/blocked.json"), r#"{}"#).unwrap();

        std::fs::write(
            tmp.join("apps/a/tsconfig.json"),
            r#"{ "extends": "@acme/tsconfig/base" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/b/tsconfig.json"),
            r#"{ "extends": "@acme/tsconfig/secret" }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("apps/c/tsconfig.json"),
            r#"{ "extends": "@acme/tsconfig/blocked" }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("apps/a/src/main.ts", &["@wrong/util"]),
            ts_file("apps/a/src/util.ts", &[]),
            ts_file("apps/b/src/main.ts", &[]),
            ts_file("apps/c/src/main.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        // Must NOT fall back to decoy `packages/tsconfig/base.json`.
        assert!(gr.import_edges.is_empty(), "edges: {:?}", gr.import_edges);
        let by_path: HashMap<&str, &Vec<String>> = gr
            .missing_tsconfig_extends
            .iter()
            .map(|m| (m.missing_path.as_str(), &m.needed_by))
            .collect();
        assert_eq!(by_path.len(), 3, "got {:?}", gr.missing_tsconfig_extends);
        // Declared target `./configs/base.json` is reported, not `packages/tsconfig/base`.
        assert_eq!(
            by_path.get("packages/tsconfig/configs/base.json").copied(),
            Some(&vec!["apps/a/tsconfig.json".to_string()])
        );
        assert_eq!(
            by_path.get("@acme/tsconfig/secret").copied(),
            Some(&vec!["apps/b/tsconfig.json".to_string()])
        );
        assert_eq!(
            by_path.get("@acme/tsconfig/blocked").copied(),
            Some(&vec!["apps/c/tsconfig.json".to_string()])
        );

        // Now materialize the declared export target and verify `@acme/tsconfig/base` resolves.
        std::fs::write(
            tmp.join("packages/tsconfig/configs/base.json"),
            r#"{ "compilerOptions": { "paths": { "@wrong/*": ["../../../apps/a/src/*"] } } }"#,
        )
        .unwrap();
        let gr2 = build_graphs_with_sites(&refs, Some(&tmp), 5, None);
        assert_eq!(gr2.import_edges.len(), 1);
        assert_eq!(gr2.import_edges[0].to_file, "apps/a/src/util.ts");
        assert!(!gr2
            .missing_tsconfig_extends
            .iter()
            .any(|m| m.missing_path == "packages/tsconfig/configs/base.json"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_extends_bare_import_count_includes_alias_and_workspace_misses() {
        let tmp = unique_tmp("missing_extends_includes_alias_ws");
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
            r#"{
              "extends": "./.generated/tsconfig.json",
              "compilerOptions": {
                "paths": { "@app/*": ["./src/*"] }
              }
            }"#,
        )
        .unwrap();

        let files = vec![
            ts_file(
                "apps/web/src/main.ts",
                &[
                    "./missing-rel",          // relative miss — NOT a bare import
                    "external-lib",           // External bare miss -> +1
                    "@app/missing-alias",     // Alias bare miss -> +1
                    "@acme/core/missing-sub", // Workspace bare miss -> +1
                    "@acme/core",             // resolved workspace — NOT a miss
                ],
            ),
            ts_file("packages/core/src/index.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert_eq!(gr.import_edges.len(), 1);
        assert_eq!(gr.missing_tsconfig_extends.len(), 1);
        assert_eq!(
            gr.missing_tsconfig_extends[0].missing_path,
            "apps/web/.generated/tsconfig.json"
        );
        assert_eq!(gr.missing_tsconfig_extends[0].unresolved_bare_imports, 3);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_extends_deduplicated_during_diamond_recursion() {
        let tmp = unique_tmp("missing_extends_diamond");
        std::fs::create_dir_all(tmp.join("src")).unwrap();

        // 20-layer diamond DAG -> 2^20 = 1,048,576 paths to one missing leaf config.
        let depth = 20usize;
        std::fs::write(
            tmp.join("tsconfig.json"),
            r#"{ "extends": ["./d1a.json", "./d1b.json"] }"#,
        )
        .unwrap();
        for level in 1..depth {
            let next_a = format!("./d{}a.json", level + 1);
            let next_b = format!("./d{}b.json", level + 1);
            let body = format!(r#"{{ "extends": ["{next_a}", "{next_b}"] }}"#);
            std::fs::write(tmp.join(format!("d{level}a.json")), &body).unwrap();
            std::fs::write(tmp.join(format!("d{level}b.json")), &body).unwrap();
        }
        let leaf_body = r#"{ "extends": "./.missing-leaf.json" }"#;
        std::fs::write(tmp.join(format!("d{depth}a.json")), leaf_body).unwrap();
        std::fs::write(tmp.join(format!("d{depth}b.json")), leaf_body).unwrap();

        // Verify directly on `load_tsconfig_recursive` that duplicates are removed during collection.
        let mut dir_to_pkg = HashMap::new();
        let mut pkg_deps = HashMap::new();
        let mut raw_cache = HashMap::new();
        let mut visiting = HashSet::new();
        let raw = load_tsconfig_recursive(
            "tsconfig.json",
            &tmp,
            &[],
            &mut dir_to_pkg,
            &mut pkg_deps,
            &mut raw_cache,
            &mut visiting,
        )
        .expect("loads diamond tsconfig");
        let expected_configs = 1 + 2 * depth;
        assert_eq!(raw.missing_extends.len(), expected_configs);

        let files = vec![ts_file("src/a.ts", &["bare-mod"])];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);
        assert_eq!(gr.missing_tsconfig_extends.len(), 1);
        assert_eq!(gr.missing_tsconfig_extends[0].missing_path, ".missing-leaf.json");
        assert_eq!(gr.missing_tsconfig_extends[0].needed_by.len(), expected_configs);
        assert_eq!(gr.missing_tsconfig_extends[0].unresolved_bare_imports, 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn workspace_root_with_name_counts_as_workspace_member() {
        let tmp = unique_tmp("ws_root_member");
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::create_dir_all(tmp.join("packages/app/src")).unwrap();

        std::fs::write(
            tmp.join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/*'\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("package.json"),
            r#"{
              "name": "@acme/root",
              "private": true,
              "exports": {
                "./shared": "./src/shared.ts"
              }
            }"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("packages/app/package.json"),
            r#"{ "name": "@acme/app" }"#,
        )
        .unwrap();

        let files = vec![
            ts_file("packages/app/src/index.ts", &["@acme/root/shared"]),
            ts_file("src/shared.ts", &[]),
        ];
        let refs: Vec<&FileNode> = files.iter().collect();
        let gr = build_graphs_with_sites(&refs, Some(&tmp), 5, None);

        assert_eq!(gr.import_edges.len(), 1, "edges: {:?}", gr.import_edges);
        assert_eq!(gr.import_edges[0].to_file, "src/shared.ts");
        assert!(gr.unresolved_internal.is_empty());

        // Non-workspace repo with a named root package.json still does NOT register it.
        let tmp2 = unique_tmp("non_ws_root_ignored");
        std::fs::create_dir_all(tmp2.join("src")).unwrap();
        std::fs::write(
            tmp2.join("package.json"),
            r#"{ "name": "@acme/root" }"#,
        )
        .unwrap();
        let files2 = vec![
            ts_file("src/caller.ts", &["@acme/root/shared"]),
            ts_file("src/shared.ts", &[]),
        ];
        let refs2: Vec<&FileNode> = files2.iter().collect();
        let gr2 = build_graphs_with_sites(&refs2, Some(&tmp2), 5, None);
        assert!(gr2.import_edges.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&tmp2);
    }

    #[cfg(unix)]
    #[test]
    fn copy_missing_extends_refuses_symlink_dir_and_dangling_symlink_escape() {
        use std::os::unix::fs::symlink;

        let outside = unique_tmp("tsconfig_escape_outside");
        let workdir = unique_tmp("tsconfig_escape_workdir");
        let temp_root = unique_tmp("tsconfig_escape_temp");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(workdir.join("cfg")).unwrap();
        std::fs::create_dir_all(workdir.join(".generated")).unwrap();
        std::fs::create_dir_all(workdir.join("src")).unwrap();
        std::fs::create_dir_all(temp_root.join("src")).unwrap();
        std::fs::create_dir_all(temp_root.join(".generated")).unwrap();

        // Source configs exist legitimately in workdir.
        std::fs::write(
            workdir.join("cfg/base.json"),
            r#"{"compilerOptions":{"baseUrl":".."}}"#,
        )
        .unwrap();
        std::fs::write(
            workdir.join(".generated/base.json"),
            r#"{"compilerOptions":{"baseUrl":".."}}"#,
        )
        .unwrap();

        // Case 1: temp_root/cfg is a symlink pointing outside temp_root.
        symlink(&outside, temp_root.join("cfg")).unwrap();
        // Case 2: temp_root/.generated/base.json is a dangling symlink pointing outside temp_root.
        symlink(outside.join("dangling.json"), temp_root.join(".generated/base.json")).unwrap();

        std::fs::write(
            temp_root.join("tsconfig.json"),
            r#"{"extends":["./cfg/base.json","./.generated/base.json"]}"#,
        )
        .unwrap();
        std::fs::write(temp_root.join("src/index.ts"), "export const x = 1;\n").unwrap();

        let copied = TsJsResolver::copy_missing_extends_from_workdir(
            &temp_root,
            &workdir,
            &["src/index.ts".to_string()],
        );
        assert!(
            copied.is_empty(),
            "must refuse copying through symlinked dir or dangling symlink, got: {copied:?}"
        );
        assert!(
            !outside.join("base.json").exists(),
            "must never write through symlinked config directory outside temp_root"
        );
        assert!(
            !outside.join("dangling.json").exists(),
            "must never write through dangling symlink outside temp_root"
        );

        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&workdir);
        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[cfg(unix)]
    #[test]
    fn copy_missing_extends_allows_symlink_dir_staying_inside_temp_root() {
        use std::os::unix::fs::symlink;

        let workdir = unique_tmp("tsconfig_inside_link_workdir");
        let temp_root = unique_tmp("tsconfig_inside_link_temp");
        std::fs::create_dir_all(workdir.join("cfg")).unwrap();
        std::fs::create_dir_all(workdir.join("src")).unwrap();
        std::fs::create_dir_all(temp_root.join("internal_cfg")).unwrap();
        std::fs::create_dir_all(temp_root.join("src")).unwrap();

        std::fs::write(
            workdir.join("cfg/base.json"),
            r#"{"compilerOptions":{"baseUrl":".."}}"#,
        )
        .unwrap();
        // Relative symlink staying strictly inside temp_root.
        symlink("internal_cfg", temp_root.join("cfg")).unwrap();
        std::fs::write(
            temp_root.join("tsconfig.json"),
            r#"{"extends":"./cfg/base.json"}"#,
        )
        .unwrap();
        std::fs::write(temp_root.join("src/index.ts"), "export const x = 1;\n").unwrap();

        let copied = TsJsResolver::copy_missing_extends_from_workdir(
            &temp_root,
            &workdir,
            &["src/index.ts".to_string()],
        );
        assert_eq!(copied, vec!["cfg/base.json".to_string()]);
        assert!(temp_root.join("internal_cfg/base.json").is_file());

        let _ = std::fs::remove_dir_all(&workdir);
        let _ = std::fs::remove_dir_all(&temp_root);
    }
}
