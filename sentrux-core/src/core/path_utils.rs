//! Path utilities for module boundary detection.
//!
//! Provides adaptive module name extraction from file paths using directory
//! depth heuristics. Handles depth-2 and depth-3 boundaries, dominant
//! directories (src/, lib/) at the root or inside a package, and extension removal. Used throughout
//! the metrics and analysis layers to assign files to logical modules.
//! Public functions: `module_of`, `is_same_module`.

/// Adaptive module boundary detection.
///
/// Extract module name from a path using directory depth:
///   - Depth-3 when ≥3 directory levels exist (fine-grained sub-modules)
///   - Depth-2 when exactly 2 directory levels exist
///   - Parent directory for files under non-dominant dirs
///   - File stem for root-level files or files under dominant dirs (src, lib)
///
/// In a monorepo, the depth counts from the dominant dir of the package, and the
/// package prefix stays part of the name: "web/src/features/orders/list.ts" is
/// in "web/src/features/orders", just as "src/features/orders/list.ts" is in
/// "src/features/orders".
///
/// This works regardless of scan root:
///   Scanned from project root:
///     "src/analysis/scanner.rs"       → "src/analysis"
///     "src/analysis/parser/mod.rs"    → "src/analysis/parser"
///     "src/settings.rs"               → "src/settings"
///   Scanned from src/:
///     "analysis/scanner.rs"           → "analysis"
///     "analysis/parser/mod.rs"        → "analysis/parser"
///     "settings.rs"                   → "settings"
///
/// Full examples:
///   "src/layout/types.rs"             → "src/layout"
///   "src/layout/algo/squarify.rs"     → "src/layout/algo"  (depth-3)
///   "src/metrics/arch/graph.rs"       → "src/metrics/arch"  (depth-3)
///   "analysis/scanner.rs"             → "analysis"
///   "frontend/components/btn.js"      → "frontend/components"
///   "frontend/components/atoms/x.js"  → "frontend/components/atoms" (depth-3)
///   "frontend/index.js"               → "frontend"
///   "src/settings.rs"                 → "src/settings"
///   "db.rs"                           → "db"
///   "web/src/main.ts"                 → "web/src/main"
///   "packages/web/src/ui/btn.tsx"     → "packages/web/src/ui"
/// Strip extension from a path, returning the stem.
/// Ensures the dot is after the last '/' to avoid stripping directory dots.
fn strip_extension(path: &str) -> &str {
    let last_sep = path.rfind('/').map_or(0, |i| i + 1);
    match path[last_sep..].rfind('.') {
        Some(dot) => &path[..last_sep + dot],
        None => path,
    }
}

/// Handle root-level files (no directory component).
fn module_of_root_file(path: &str) -> &str {
    strip_extension(path)
}

/// Handle files at >=2 directory levels.
/// Returns depth-3 module if 3+ levels, depth-2 module if exactly 2 levels.
fn module_of_deep(path: &str, _first_slash: usize, depth2_end: usize) -> &str {
    let after_depth2 = &path[depth2_end + 1..];
    match after_depth2.find('/') {
        Some(j) => &path[..depth2_end + 1 + j],
        None => &path[..depth2_end],
    }
}

/// Source dirs aggregated from all plugins. Cached at first access.
static SOURCE_DIRS: std::sync::LazyLock<std::collections::HashSet<String>> =
    std::sync::LazyLock::new(|| {
        crate::analysis::lang_registry::all_source_dirs()
            .into_iter()
            .map(|s| s.to_string())
            .collect()
    });

/// Directories that are "dominant" — flat files underneath get per-file modules.
/// Reads from plugin.toml [semantics.project] source_dirs across all plugins.
fn is_dominant_dir(parent: &str) -> bool {
    SOURCE_DIRS.contains(parent)
}

/// Handle files directly under one directory level.
fn module_of_single_dir(path: &str, first_slash: usize) -> &str {
    let parent = &path[..first_slash];
    if is_dominant_dir(parent) {
        // "src/app.rs" → "src/app"
        match path.rfind('.') {
            Some(dot) if dot > first_slash => &path[..dot],
            _ => path,
        }
    } else {
        // "analysis/scanner.rs" → "analysis"
        parent
    }
}

/// Dominant dirs that hold whole packages, each with a source dir of its own.
/// They are part of a package prefix, never the source root of one.
const PACKAGE_CONTAINERS: &[&str] = &["packages"];

/// Byte offset of the source dir of a package (`src` in `web/src/a/b.ts`), or
/// `None` when the path has no package prefix. A source dir at the root wins, so
/// a deeper one such as `src/orders/lib/` stays an ordinary directory. The name of
/// a package in a container is never its source dir, as in `packages/lib/src/`.
fn package_source_dir(path: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(len) = path[start..].find('/') {
        let dir = &path[start..start + len];
        start += len + 1;
        if PACKAGE_CONTAINERS.contains(&dir) {
            start += package_name_len(&path[start..])?;
        } else if is_dominant_dir(dir) {
            let dir_start = start - len - 1;
            return (dir_start > 0).then_some(dir_start);
        }
    }
    None
}

/// Length of the package name at the start of `path`, with its final `/`. The name
/// has two segments when it is scoped (`@scope/web/`).
fn package_name_len(path: &str) -> Option<usize> {
    let first = path.find('/')? + 1;
    if path.starts_with('@') {
        return Some(first + path[first..].find('/')? + 1);
    }
    Some(first)
}

/// Extract the module name from a file path using adaptive directory depth,
/// counted from the source dir of the package if the path has one.
pub fn module_of(path: &str) -> &str {
    let start = package_source_dir(path).unwrap_or(0);
    &path[..start + module_within_root(&path[start..]).len()]
}

/// Module name of a path relative to its project or package root.
fn module_within_root(path: &str) -> &str {
    let first_slash = match path.find('/') {
        Some(i) => i,
        None => return module_of_root_file(path),
    };

    let rest = &path[first_slash + 1..];
    match rest.find('/') {
        Some(i) => module_of_deep(path, first_slash, first_slash + 1 + i),
        None => module_of_single_dir(path, first_slash),
    }
}

/// Check if two file paths belong to the same module boundary.
#[allow(dead_code)] // Used by stability module for module boundary checks
pub fn is_same_module(path_a: &str, path_b: &str) -> bool {
    module_of(path_a) == module_of(path_b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_2_grouping() {
        // Files at exactly 2 dir levels still group at depth-2
        assert_eq!(module_of("src/layout/types.rs"), "src/layout");
        assert_eq!(module_of("frontend/components/btn.js"), "frontend/components");
    }

    #[test]
    fn depth_3_grouping() {
        // Files at ≥3 dir levels get finer-grained depth-3 modules
        assert_eq!(module_of("src/layout/algo/squarify.rs"), "src/layout/algo");
        assert_eq!(module_of("src/metrics/arch/graph.rs"), "src/metrics/arch");
        assert_eq!(module_of("src/metrics/arch/tests.rs"), "src/metrics/arch");
        assert_eq!(module_of("frontend/components/atoms/btn.js"), "frontend/components/atoms");
        // Deeper nesting still caps at depth-3
        assert_eq!(module_of("a/b/c/d/e.rs"), "a/b/c");
    }

    #[test]
    fn depth_3_same_module() {
        // Files in the same depth-3 directory are the same module
        assert_eq!(
            module_of("src/metrics/arch/mod.rs"),
            module_of("src/metrics/arch/graph.rs")
        );
        assert_ne!(
            module_of("src/metrics/arch/graph.rs"),
            module_of("src/metrics/evo/evolution.rs")
        );
    }

    #[test]
    fn depth_2_and_3_are_different_modules() {
        // Flat files at depth-2 vs files in subdirs are different modules
        assert_ne!(
            module_of("src/metrics/types.rs"),       // "src/metrics"
            module_of("src/metrics/arch/graph.rs")   // "src/metrics/arch"
        );
    }

    #[test]
    fn dominant_dir_flat_files() {
        // Under dominant dirs, flat files get their own module
        assert_eq!(module_of("src/app.rs"), "src/app");
        assert_eq!(module_of("src/settings.rs"), "src/settings");
        assert_eq!(module_of("lib/utils.rs"), "lib/utils");
    }

    #[test]
    fn non_dominant_dir_groups_by_parent() {
        // Under non-dominant dirs, files group by parent directory
        assert_eq!(module_of("analysis/scanner.rs"), "analysis");
        assert_eq!(module_of("analysis/parser.rs"), "analysis");
        assert_eq!(module_of("metrics/arch.rs"), "metrics");
        assert_eq!(module_of("metrics/mod.rs"), "metrics");
        assert_eq!(module_of("core/types.rs"), "core");
        assert_eq!(module_of("app/mod.rs"), "app");
        assert_eq!(module_of("app/state.rs"), "app");
        assert_eq!(module_of("app/canvas.rs"), "app");
    }

    #[test]
    fn root_level_files() {
        assert_eq!(module_of("db.rs"), "db");
        assert_eq!(module_of("main.rs"), "main");
    }

    #[test]
    fn scan_from_project_root() {
        // When scanned from project root, src/ is dominant → depth-2 for flat files
        assert_eq!(module_of("src/analysis/scanner.rs"), "src/analysis");
        assert_eq!(module_of("src/analysis/parser.rs"), "src/analysis");
        assert_eq!(module_of("src/metrics/arch.rs"), "src/metrics");
        assert_eq!(module_of("src/app/state.rs"), "src/app");
        // Depth-3 subdirs get their own module
        assert_eq!(module_of("src/metrics/arch/graph.rs"), "src/metrics/arch");
        assert_eq!(module_of("src/analysis/parser/mod.rs"), "src/analysis/parser");
    }

    #[test]
    fn symmetry() {
        // Same module regardless of file
        assert_eq!(module_of("analysis/scanner.rs"), module_of("analysis/parser.rs"));
        assert_eq!(module_of("src/layout/types.rs"), module_of("src/layout/routing.rs"));
        // Different modules
        assert_ne!(module_of("analysis/scanner.rs"), module_of("metrics/arch.rs"));
        assert_ne!(module_of("src/app.rs"), module_of("src/settings.rs"));
    }

    #[test]
    fn package_source_dir_starts_the_depth_count() {
        for (path, module) in [
            ("frontend/src/features/orders/list.ts", "frontend/src/features/orders"),
            ("frontend/src/features/users/edit.ts", "frontend/src/features/users"),
            ("frontend/src/features/orders/sub/item.ts", "frontend/src/features/orders"),
            ("api-next/src/modules/billing/service.ts", "api-next/src/modules/billing"),
            ("packages/web/src/components/atoms/btn.tsx", "packages/web/src/components/atoms"),
            ("frontend/src/utils/format.ts", "frontend/src/utils"),
            // Flat files directly in the source dir are their own module.
            ("frontend/src/main.ts", "frontend/src/main"),
            ("packages/web/src/index.ts", "packages/web/src/index"),
            ("frontend/src/Makefile", "frontend/src/Makefile"),
        ] {
            assert_eq!(module_of(path), module, "{path}");
        }
    }

    #[test]
    fn packages_with_the_same_layout_stay_distinct() {
        assert_ne!(
            module_of("frontend/src/features/orders/list.ts"),
            module_of("admin/src/features/orders/list.ts")
        );
    }

    #[test]
    fn a_package_named_like_a_source_dir_is_not_the_root() {
        for (path, module) in [
            ("packages/lib/src/features/orders/list.ts", "packages/lib/src/features/orders"),
            ("packages/lib/src/features/users/edit.ts", "packages/lib/src/features/users"),
            ("packages/@shop/lib/src/features/orders/list.ts", "packages/@shop/lib/src/features/orders"),
            ("frontend/packages/lib/src/features/orders/list.ts", "frontend/packages/lib/src/features/orders"),
            ("packages/lib/index.ts", "packages/lib"),
        ] {
            assert_eq!(module_of(path), module, "{path}");
        }
    }

    #[test]
    fn first_source_dir_is_the_root() {
        // A `lib` below the source dir is an ordinary directory.
        assert_eq!(module_of("src/features/orders/lib/format.ts"), "src/features/orders");
        assert_eq!(module_of("web/src/features/lib/format.ts"), "web/src/features/lib");
        assert_eq!(module_of("web/src/features/orders/lib/format.ts"), "web/src/features/orders");
        // Without a source dir in the package, nothing changes.
        assert_eq!(module_of("packages/web/components/atoms/btn.tsx"), "packages/web/components");
        assert_eq!(module_of("packages/index.ts"), "packages/index");
    }
}
