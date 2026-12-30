//! Files and tests that depend on the changed files.

use crate::analysis::git_diff::{ChangeStatus, FileChange};
use crate::core::types::ImportEdge;
use crate::metrics::file_risk::{runtime_edges, FileRisk};
use crate::metrics::testgap::is_test_file;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, VecDeque};

/// A file that the change can affect.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct AffectedFile {
    /// Number of imports from here to the nearest changed file; 0 for a changed test.
    pub distance: u32,
    pub file: String,
}

/// What depends on the changed files, directly or through other files. The nearest
/// files come first; the lists are cut to the requested limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlastRadius {
    pub affected_tests_total: usize,
    /// The tests to run, including changed ones.
    pub affected_tests: Vec<AffectedFile>,
    pub affected_sources_total: usize,
    /// Other files that depend on the change, without the changed files themselves.
    pub affected_sources: Vec<AffectedFile>,
}

/// The changed files that still exist, by their new path.
pub(super) fn changed_in_head(changes: &[FileChange]) -> Vec<&str> {
    changes
        .iter()
        .filter(|c| c.status != ChangeStatus::Deleted)
        .map(|c| c.path.as_str())
        .collect()
}

pub(super) fn blast_radius(
    imports: &[ImportEdge],
    changed: &[&str],
    risk: &FileRisk<'_>,
    limit: usize,
) -> BlastRadius {
    let (tests, sources): (Vec<AffectedFile>, Vec<AffectedFile>) =
        dependents(imports, changed)
            .into_iter()
            .map(|(file, distance)| AffectedFile { distance, file: file.to_string() })
            // A changed file is no news, unless it is a test that should run.
            .filter(|f| f.distance > 0 || (is_test_file(&f.file) && risk.is_code(&f.file)))
            .partition(|f| is_test_file(&f.file));
    let (affected_tests_total, affected_tests) = nearest(tests, limit);
    let (affected_sources_total, affected_sources) = nearest(sources, limit);
    BlastRadius { affected_tests_total, affected_tests, affected_sources_total, affected_sources }
}

/// The changed files at distance 0 and everything that imports them, with the length
/// of the shortest import chain.
fn dependents<'a>(imports: &'a [ImportEdge], changed: &[&'a str]) -> BTreeMap<&'a str, u32> {
    let mut importers: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in runtime_edges(imports) {
        importers.entry(edge.to_file.as_str()).or_default().push(edge.from_file.as_str());
    }
    let mut distances: BTreeMap<&str, u32> = changed.iter().map(|&file| (file, 0)).collect();
    let mut queue: VecDeque<(&str, u32)> = changed.iter().map(|&file| (file, 0)).collect();
    while let Some((file, distance)) = queue.pop_front() {
        for &importer in importers.get(file).into_iter().flatten() {
            distances.entry(importer).or_insert_with(|| {
                queue.push_back((importer, distance + 1));
                distance + 1
            });
        }
    }
    distances
}

fn nearest(mut files: Vec<AffectedFile>, limit: usize) -> (usize, Vec<AffectedFile>) {
    let total = files.len();
    files.sort();
    files.truncate(limit);
    (total, files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::ImportKind;
    use crate::metrics::test_helpers::{edge, edge_with_kind, file, snap_with_edges};

    fn radius(imports: &[ImportEdge], changed: &[&str], limit: usize) -> BlastRadius {
        let mut paths: Vec<&str> = changed.to_vec();
        paths.extend(imports.iter().flat_map(|e| [e.from_file.as_str(), e.to_file.as_str()]));
        paths.sort_unstable();
        paths.dedup();
        let files = paths.into_iter().map(file).collect();
        let snapshot = snap_with_edges(imports.to_vec(), files);
        blast_radius(imports, changed, &FileRisk::new(&snapshot), limit)
    }

    fn names(files: &[AffectedFile]) -> Vec<(&str, u32)> {
        files.iter().map(|f| (f.file.as_str(), f.distance)).collect()
    }

    #[test]
    fn dependents_split_into_tests_and_sources_nearest_first() {
        let imports = [
            edge("src/api/routes.rs", "src/orders/service.rs"),
            edge("src/bin/server.rs", "src/api/routes.rs"),
            edge("tests/orders_test.rs", "src/orders/service.rs"),
            edge("tests/a_server_test.rs", "src/bin/server.rs"),
            edge("src/orders/service.rs", "src/db/pool.rs"),
        ];
        let result = radius(&imports, &["src/orders/service.rs"], 10);
        assert_eq!(
            names(&result.affected_tests),
            [("tests/orders_test.rs", 1), ("tests/a_server_test.rs", 3)]
        );
        assert_eq!(names(&result.affected_sources), [("src/api/routes.rs", 1), ("src/bin/server.rs", 2)]);
    }

    #[test]
    fn a_limit_cuts_the_lists_but_not_the_totals() {
        let imports = [edge("src/a/x.rs", "src/c/z.rs"), edge("src/b/y.rs", "src/c/z.rs")];
        let result = radius(&imports, &["src/c/z.rs"], 1);
        assert_eq!(result.affected_sources_total, 2);
        assert_eq!(names(&result.affected_sources), [("src/a/x.rs", 1)]);
    }

    #[test]
    fn changed_files_count_only_as_tests_and_cycles_end() {
        let imports = [
            edge("src/a/x.rs", "src/b/y.rs"),
            edge("src/b/y.rs", "src/a/x.rs"),
            edge_with_kind("src/c/z.rs", "src/a/x.rs", ImportKind::TypeOnly),
        ];
        let result = radius(&imports, &["src/a/x.rs", "src/b/y.rs", "tests/x_test.rs"], 10);
        assert_eq!(result.affected_sources_total, 0);
        assert_eq!(names(&result.affected_tests), [("tests/x_test.rs", 0)]);
    }
}
