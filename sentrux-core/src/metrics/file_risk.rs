//! Per-file risk facts of a scan: complexity, runtime fan-in and whether a test
//! reaches the file. Shared by `sentrux review` and `sentrux debt --with-git`.

use super::cycles::is_cycle_edge;
use super::testgap::{compute_test_gaps, is_test_file};
use crate::analysis::lang_registry::is_analyzable_language;
use crate::core::snapshot::{flatten_files_ref, Snapshot};
use crate::core::types::{FileNode, FuncInfo, ImportEdge};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Analyzed languages whose files hold no logic to test.
const MARKUP_LANGUAGES: &[&str] = &["css", "scss", "html", "protobuf"];

/// A source file that no test imports, directly or through other files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntestedFile {
    pub file: String,
    /// Highest cyclomatic complexity of a function in the file; 0 without functions.
    pub max_complexity: u32,
    /// Number of files that import this one at run time.
    pub fan_in: u32,
    /// `max_complexity * (fan_in + 1)`
    pub risk_score: u64,
}

/// What the scan knows about each file.
pub(crate) struct FileRisk<'a> {
    files: HashMap<&'a str, &'a FileNode>,
    fan_in: HashMap<&'a str, u32>,
    untested: HashSet<String>,
}

impl<'a> FileRisk<'a> {
    pub fn new(snapshot: &'a Snapshot) -> Self {
        let mut fan_in: HashMap<&str, u32> = HashMap::new();
        for edge in runtime_edges(&snapshot.import_graph) {
            *fan_in.entry(edge.to_file.as_str()).or_default() += 1;
        }
        Self {
            files: flatten_files_ref(&snapshot.root).into_iter().map(|f| (f.path.as_str(), f)).collect(),
            fan_in,
            untested: compute_test_gaps(snapshot, &complexity_map(snapshot)).untested.into_iter().collect(),
        }
    }

    /// Whether the file was scanned and is written in a programming language.
    pub fn is_code(&self, file: &str) -> bool {
        self.files.get(file).is_some_and(|node| {
            is_analyzable_language(&node.lang) && !MARKUP_LANGUAGES.contains(&node.lang.as_str())
        })
    }

    /// Code that is not a test itself.
    pub fn is_source(&self, file: &str) -> bool {
        self.is_code(file) && !is_test_file(file)
    }

    pub fn is_untested(&self, file: &str) -> bool {
        self.untested.contains(file)
    }

    pub fn fan_in(&self, file: &str) -> u32 {
        self.fan_in.get(file).copied().unwrap_or(0)
    }

    /// Highest cognitive complexity of a function in the file.
    pub fn max_cog(&self, file: &str) -> u32 {
        self.files.get(file).and_then(|node| max_of(node, |f| f.cog)).unwrap_or(0)
    }

    /// The untested source files among `files`, the highest risk first.
    pub fn untested_among<'f>(&self, files: impl IntoIterator<Item = &'f str>) -> Vec<UntestedFile> {
        let mut found: Vec<UntestedFile> = files
            .into_iter()
            .filter(|file| self.is_source(file) && self.is_untested(file))
            .map(|file| self.untested_file(file))
            .collect();
        found.sort_by(|a, b| b.risk_score.cmp(&a.risk_score).then_with(|| a.file.cmp(&b.file)));
        found
    }

    /// All untested source files, the highest risk first.
    pub fn all_untested(&self) -> Vec<UntestedFile> {
        self.untested_among(self.untested.iter().map(String::as_str))
    }

    fn untested_file(&self, file: &str) -> UntestedFile {
        let max_complexity = self.files.get(file).and_then(|node| max_of(node, |f| f.cc)).unwrap_or(0);
        let fan_in = self.fan_in(file);
        UntestedFile {
            file: file.to_string(),
            max_complexity,
            fan_in,
            risk_score: u64::from(max_complexity) * (u64::from(fan_in) + 1),
        }
    }
}

/// The imports that exist at run time: no type-only imports, no module declarations.
pub(crate) fn runtime_edges(edges: &[ImportEdge]) -> impl Iterator<Item = &ImportEdge> {
    edges.iter().filter(|e| is_cycle_edge(e))
}

/// Paths of all scanned files.
pub(crate) fn known_files(snapshot: &Snapshot) -> HashSet<String> {
    flatten_files_ref(&snapshot.root).into_iter().map(|f| f.path.clone()).collect()
}

/// Highest cyclomatic complexity per file, for files whose functions were read.
pub(crate) fn complexity_map(snapshot: &Snapshot) -> HashMap<String, u32> {
    flatten_files_ref(&snapshot.root)
        .into_iter()
        .filter(|f| f.sa.as_ref().is_some_and(|sa| sa.functions.is_some()))
        .map(|f| (f.path.clone(), max_of(f, |func| func.cc).unwrap_or(1)))
        .collect()
}

fn max_of(node: &FileNode, value: impl Fn(&FuncInfo) -> Option<u32>) -> Option<u32> {
    node.sa.as_ref()?.functions.as_ref()?.iter().filter_map(value).max()
}
