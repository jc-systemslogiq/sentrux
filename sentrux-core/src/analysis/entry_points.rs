//! Entry-point detection and execution depth computation.
//!
//! Detects application entry points (main functions, HTTP handlers, CLI commands)
//! by inspecting file names, function signatures, and language conventions.
//! Computes execution depth via BFS over the import graph from entry points.

use super::lang_registry;
use crate::core::types::{EntryPoint, FileNode, ImportEdge};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;

/// BFS from entry points over the import graph to compute execution depth.
/// Uses BTreeSet for deterministic BFS order.
pub(crate) fn compute_exec_depth(
    import_edges: &[ImportEdge],
    entry_points: &[EntryPoint],
) -> HashMap<String, u32> {
    let mut exec_depth: HashMap<String, u32> = HashMap::new();
    let import_adjacency: HashMap<String, Vec<String>> = {
        let mut adj: HashMap<String, Vec<String>> = HashMap::new();
        for edge in import_edges {
            adj.entry(edge.from_file.clone())
                .or_default()
                .push(edge.to_file.clone());
        }
        adj
    };

    let entry_files: BTreeSet<String> = entry_points.iter().map(|e| e.file.clone()).collect();
    let mut queue: VecDeque<(String, u32)> =
        entry_files.iter().map(|f| (f.clone(), 0)).collect();

    for f in &entry_files {
        exec_depth.insert(f.clone(), 0);
    }

    while let Some((file, depth)) = queue.pop_front() {
        if let Some(deps) = import_adjacency.get(&file) {
            for dep in deps {
                if !exec_depth.contains_key(dep) {
                    exec_depth.insert(dep.clone(), depth + 1);
                    queue.push_back((dep.clone(), depth + 1));
                }
            }
        }
    }

    exec_depth
}

/// Whether a language can contain executable entry points.
/// Reads `is_executable` from the language profile (Layer 2).
/// Non-executable languages (html, css, scss, markdown, etc.) return false.
/// Unknown languages are conservatively allowed (may have entry points).
fn can_have_entry_points(lang: &str) -> bool {
    lang == "tsx" || lang_registry::profile(lang).semantics.is_executable
}

/// Detect if a file is an entry point
pub(crate) fn detect_entry_points(file: &FileNode) -> Vec<EntryPoint> {
    detect_entry_points_with_root(file, None)
}

/// Detect if a file is an entry point, using `scan_root` when available to check
/// whether `<pkg>/src/index.ts` belongs to a package directory (has `package.json`).
pub(crate) fn detect_entry_points_with_root(
    file: &FileNode,
    scan_root: Option<&Path>,
) -> Vec<EntryPoint> {
    if is_non_production_path(&file.path) {
        return Vec::new();
    }

    // Skip files whose language cannot have entry points (CSS, HTML, etc.)
    if !can_have_entry_points(&file.lang) {
        return Vec::new();
    }

    let mut entries = Vec::new();

    if is_main_entry_by_name(file, scan_root) {
        entries.push(make_entry(file, "main"));
    }

    collect_sa_entry_points(file, &mut entries);

    entries
}

/// Returns true for test/example/benchmark/fixture/vendor directories.
fn is_non_production_path(path: &str) -> bool {
    let p = path.to_lowercase();
    const PREFIXES: &[&str] = &[
        "test/", "tests/", "test_",
        "example/", "examples/",
        "bench/", "benches/",
        "fixtures/", "vendor/",
    ];
    const INFIXES: &[&str] = &[
        "/test/", "/tests/",
        "/example/", "/examples/",
        "/bench/", "/benches/",
        "/fixtures/", "/vendor/",
    ];
    PREFIXES.iter().any(|pfx| p.starts_with(pfx))
        || INFIXES.iter().any(|inf| p.contains(inf))
}

/// Return true if `path` is a package's `src/index.ts` entry point:
/// either root `src/index.ts` or `<pkg>/src/index.ts` where `<pkg>/package.json` exists
/// (when `scan_root` is provided; otherwise any `<pkg>/src/index.ts` not already nested under `src/`).
fn is_package_src_index_ts(path: &str, scan_root: Option<&Path>) -> bool {
    if path == "src/index.ts" {
        return true;
    }
    let Some(pkg_dir) = path.strip_suffix("/src/index.ts") else {
        return false;
    };
    if pkg_dir.is_empty() {
        return true;
    }
    match scan_root {
        Some(root) => root.join(pkg_dir).join("package.json").is_file(),
        None => !pkg_dir.contains("/src/") && !pkg_dir.ends_with("/src") && pkg_dir != "src",
    }
}

/// Check if the file name matches a known main/app/server entry point pattern.
/// Uses `lang_registry::detect_lang_from_ext` for `main.*` files so that newly
/// registered languages (e.g., zig, elixir, haskell, scala) are automatically
/// recognized without maintaining a hardcoded extension list here.
fn is_main_entry_by_name(file: &FileNode, scan_root: Option<&Path>) -> bool {
    let name_lower = file.name.to_lowercase();
    let path_depth = file.path.matches('/').count();
    // Check if this is a package index file (index.ts, index.js, __init__.py, etc.)
    // near the project root — these are entry points at depth <= 1.
    let profile = lang_registry::profile(&file.lang);
    if profile.is_package_index_file(&file.path) && path_depth <= 1 {
        return true;
    }
    if is_package_src_index_ts(&file.path, scan_root) {
        return true;
    }
    if name_lower == "app.tsx" || name_lower == "main.tsx" {
        return true;
    }
    if name_lower.starts_with("main.") {
        // Use lang_registry to check if the extension belongs to a recognized
        // programming language, rather than maintaining a hardcoded list of every
        // `main.*` variant. This automatically supports new languages added to the
        // registry (e.g., main.zig, main.ex, main.hs, main.scala) without needing
        // to update this function.
        if let Some(ext) = name_lower.strip_prefix("main.") {
            let detected = lang_registry::detect_lang_from_ext(ext);
            return detected != "unknown" && can_have_entry_points(&detected);
        }
        return false;
    }
    // Check language profile for main filenames (from plugin.toml)
    let profile = lang_registry::profile(&file.lang);
    if !profile.semantics.main_filenames.is_empty() {
        return path_depth <= 2
            && profile.semantics.main_filenames.iter().any(|mf| name_lower == mf.to_lowercase());
    }
    false
}

/// Check if an entry point with the given func name already exists for this file.
fn has_entry(entries: &[EntryPoint], file_path: &str, func: &str) -> bool {
    entries.iter().any(|e| e.file == file_path && e.func == func)
}

/// Add entry point if not already present.
fn add_entry_if_new(file: &FileNode, func: &str, entries: &mut Vec<EntryPoint>) {
    if !has_entry(entries, &file.path, func) {
        entries.push(make_entry(file, func));
    }
}

/// Collect entry points from structural analysis tags and functions.
fn collect_sa_entry_points(file: &FileNode, entries: &mut Vec<EntryPoint>) {
    let sa = match &file.sa {
        Some(sa) => sa,
        None => return,
    };

    if let Some(sa_tags) = &sa.tags {
        for tag in sa_tags {
            add_entry_if_new(file, tag, entries);
        }
    }

    if let Some(fns) = &sa.functions {
        if fns.iter().any(|f| !f.is_anonymous && f.n == "main") {
            add_entry_if_new(file, "main", entries);
        }
    }
}

fn make_entry(file: &FileNode, func: &str) -> EntryPoint {
    EntryPoint {
        file: file.path.clone(),
        func: func.to_string(),
        lang: file.lang.clone(),
        confidence: "high".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts_file(path: &str) -> FileNode {
        FileNode {
            path: path.to_string(),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            is_dir: false,
            lines: 50,
            logic: 40,
            comments: 5,
            blanks: 5,
            funcs: 1,
            mtime: 0.0,
            gs: String::new(),
            lang: "typescript".to_string(),
            sa: None,
            children: None,
        }
    }

    #[test]
    fn app_tsx_main_tsx_and_package_src_index_ts_are_entry_points() {
        let tmp = std::env::temp_dir().join(format!(
            "sentrux-ep-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("packages/ui/src")).unwrap();
        std::fs::write(tmp.join("packages/ui/package.json"), r#"{"name":"ui"}"#).unwrap();
        std::fs::create_dir_all(tmp.join("apps/web/src/nested/src")).unwrap();

        assert!(!detect_entry_points_with_root(&ts_file("web/src/App.tsx"), Some(&tmp)).is_empty());
        assert!(!detect_entry_points_with_root(&ts_file("apps/mobile/App.tsx"), Some(&tmp)).is_empty());
        assert!(!detect_entry_points_with_root(&ts_file("apps/web/src/main.tsx"), Some(&tmp)).is_empty());
        assert!(!detect_entry_points_with_root(&ts_file("src/index.ts"), Some(&tmp)).is_empty());
        assert!(
            !detect_entry_points_with_root(&ts_file("packages/ui/src/index.ts"), Some(&tmp)).is_empty(),
            "package src/index.ts with sibling package.json must be an entry point"
        );
        assert!(
            detect_entry_points_with_root(&ts_file("apps/web/src/nested/src/index.ts"), Some(&tmp)).is_empty(),
            "non-package nested src/index.ts without package.json must not be an entry point"
        );
        assert!(
            detect_entry_points_with_root(&ts_file("tests/App.tsx"), Some(&tmp)).is_empty(),
            "test paths must still be excluded"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
