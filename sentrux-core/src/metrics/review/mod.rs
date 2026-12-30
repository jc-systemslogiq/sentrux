//! What a reviewer should know about a change (`sentrux review`).
//!
//! Wraps the comparison of `sentrux compare` and adds what its verdict does not say:
//! - new imports across module boundaries (`edges`)
//! - which files and tests depend on the change, and what is untested (`impact`)
//! - files that usually change together with the changed ones (`companions`)
//! - files and modules that other branches change as well (`contention`)

mod companions;
mod contention;
mod edges;
mod format;
mod impact;

pub use self::companions::{CoChangeReport, Companion};
pub use self::contention::{ContendedFile, ContendedModule, ContentionReport, ContentionRef};
pub use self::edges::{CrossModuleEdge, CrossModuleEdges};
pub use self::format::format_review_text;
pub use self::impact::{AffectedFile, BlastRadius};
pub use super::file_risk::UntestedFile;
pub use crate::analysis::git_diff::{ChangeStatus, FileChange};

use super::compare::{CompareReport, GitCompareRequest};
use super::file_risk::FileRisk;
use crate::analysis::compare_git::{
    compare_targets, open_compared_repository, resolve_git_targets, GitComparison, ResolvedGitTargets,
};
use crate::analysis::git_diff::rename_map;
use crate::analysis::scanner::common::ScanCoverage;
use git2::Repository;
use serde::Serialize;
use std::fmt;

/// What to review, and how much of it to show.
#[derive(Debug, Clone)]
pub struct ReviewRequest {
    pub compare: GitCompareRequest,
    /// History before the base commit that is searched for files that change together.
    pub lookback_days: u32,
    /// Other branches to check for changes to the same files.
    pub branches: Vec<String>,
    /// Longest list of affected files and of companions.
    pub limit: usize,
}

/// Why there is no review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewError {
    /// The request names something that is not there, such as an unknown ref.
    InvalidRequest(String),
    /// The review could not be completed.
    Failed(String),
}

impl fmt::Display for ReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ReviewError {}

/// Everything that `sentrux review` reports.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewReport {
    /// The verdict of `sentrux compare`.
    pub passed: bool,
    pub base_label: String,
    pub head_label: String,
    /// All changed files as git sees them, also those excluded from the scan.
    pub changed_files: Vec<FileChange>,
    /// The same report as `sentrux compare --format json`.
    pub compare: CompareReport,
    pub cross_module_edges: CrossModuleEdges,
    pub blast_radius: BlastRadius,
    /// Changed source files that no test imports, the highest risk first.
    pub untested_changed_files: Vec<UntestedFile>,
    pub co_change: CoChangeReport,
    /// Only with `--branches`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contention: Option<ContentionReport>,
    /// Parse coverage of the reviewed version.
    #[serde(skip)]
    pub coverage: ScanCoverage,
}

/// Review the change between two versions. Reads the repository only: the working
/// tree, the index and all refs stay as they are.
pub fn run_review(req: &ReviewRequest) -> Result<ReviewReport, ReviewError> {
    let repo = open_compared_repository(&req.compare.repo_path).map_err(ReviewError::Failed)?;
    let targets = resolve_git_targets(&repo, &req.compare).map_err(ReviewError::InvalidRequest)?;
    // Resolve the branches first, so that a typing error does not cost a scan.
    let branches = contention::resolve_branches(&repo, &targets, &req.branches)
        .map_err(ReviewError::InvalidRequest)?;
    let comparison = compare_targets(&repo, &req.compare, &targets).map_err(ReviewError::Failed)?;
    let contention = branches
        .map(|branches| contention::find_contention(&repo, &targets, req.compare.tracked_only, branches))
        .transpose()
        .map_err(ReviewError::Failed)?;
    Ok(build_report(&repo, &targets, req, comparison, contention))
}

fn build_report(
    repo: &Repository,
    targets: &ResolvedGitTargets<'_>,
    req: &ReviewRequest,
    comparison: GitComparison,
    contention: Option<ContentionReport>,
) -> ReviewReport {
    let GitComparison { report, base, head, changes, rules } = comparison;
    let limit = req.limit.max(1);
    let risk = FileRisk::new(&head.snapshot);
    let in_head = impact::changed_in_head(&changes);
    let affected = impact::affected_files(
        &base.snapshot.import_graph,
        &head.snapshot.import_graph,
        &changes,
    );
    ReviewReport {
        passed: report.passed,
        base_label: report.base_label.clone(),
        head_label: report.head_label.clone(),
        cross_module_edges: edges::new_cross_module_edges(
            &base.snapshot.import_graph,
            &head.snapshot.import_graph,
            &rename_map(&changes),
            rules.as_ref(),
        ),
        blast_radius: impact::blast_radius(affected, &risk, limit),
        untested_changed_files: risk.untested_among(in_head.iter().copied()),
        co_change: companions::find_companions(
            repo,
            targets,
            &base.snapshot,
            &changes,
            req.lookback_days,
            limit,
        ),
        contention,
        coverage: head.coverage,
        changed_files: changes,
        compare: report,
    }
}
