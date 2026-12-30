//! Refactoring targets weighted by git history (`sentrux debt --with-git`).
//!
//! A complex file that nobody touches costs little. The queue therefore ranks files by
//! `commits * own_cog * (fan_in + 1)`: how often a file changed within the window,
//! how hard its worst function is to follow, and how many files import it.

use super::evo::git_walker::{walk_git_log, CommitRecord, SHALLOW_NOTICE};
use super::evo::{compute_churn, compute_coupling_where};
use super::file_risk::{known_files, FileRisk, UntestedFile};
use crate::analysis::git_diff::open_repository;
use crate::core::path_utils::is_same_module;
use crate::core::snapshot::Snapshot;
use crate::core::types::ImportEdge;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// One file of the refactoring queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefactoringTarget {
    pub file: String,
    /// `commits * own_cog * (fan_in + 1)`
    pub priority_score: u64,
    /// Commits within the window that changed the file, without merge commits.
    pub commits: u32,
    /// Highest cognitive complexity of a single function in the file.
    pub own_cog: u32,
    /// Number of files that import this one at run time.
    pub fan_in: u32,
    /// Whether no test imports the file, directly or through other files.
    pub untested: bool,
}

/// Two source files of different modules that change together although neither
/// imports the other at run time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HiddenCoupling {
    pub file_a: String,
    pub file_b: String,
    pub module_a: String,
    pub module_b: String,
    /// Commits that changed both files.
    pub co_change_count: u32,
    /// `co_change_count` relative to the commits that changed at least one of the files.
    pub coupling_strength: f64,
}

/// The `git` part of the debt report. The lists are cut to the requested limit; each
/// `_total` counts all entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitDebtReport {
    pub lookback_days: u32,
    pub commits_analyzed: u32,
    pub refactoring_queue_total: usize,
    pub refactoring_queue: Vec<RefactoringTarget>,
    pub hidden_coupling_total: usize,
    pub hidden_coupling: Vec<HiddenCoupling>,
    pub untested_high_risk_total: usize,
    pub untested_high_risk: Vec<UntestedFile>,
    /// Why the history is incomplete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Weigh the scanned files with the git history of the last `lookback_days` days.
/// Fails if `root` is not in a git repository with a working tree.
pub fn build_git_debt_report(
    root: &Path,
    snapshot: &Snapshot,
    lookback_days: u32,
    limit: usize,
) -> Result<GitDebtReport, String> {
    let records = walk_git_log(root, lookback_days)?;
    let is_shallow = open_repository(root)?.is_shallow();
    let risk = FileRisk::new(snapshot);
    let mut sources = known_files(snapshot);
    sources.retain(|file| risk.is_source(file));

    let churn = compute_churn(&records, &sources);
    let commits = churn.iter().map(|(file, churn)| (file.as_str(), churn.commit_count));
    let mut refactoring_queue = rank_targets(commits, &risk);
    let mut hidden_coupling = find_hidden_coupling(&records, &sources, &snapshot.import_graph);
    let mut untested_high_risk = risk.all_untested();
    untested_high_risk.retain(|file| file.risk_score > 0);

    Ok(GitDebtReport {
        lookback_days,
        commits_analyzed: records.len() as u32,
        refactoring_queue_total: refactoring_queue.len(),
        refactoring_queue: cut(&mut refactoring_queue, limit),
        hidden_coupling_total: hidden_coupling.len(),
        hidden_coupling: cut(&mut hidden_coupling, limit),
        untested_high_risk_total: untested_high_risk.len(),
        untested_high_risk: cut(&mut untested_high_risk, limit),
        notice: is_shallow.then(|| SHALLOW_NOTICE.to_string()),
    })
}

fn cut<T>(items: &mut Vec<T>, limit: usize) -> Vec<T> {
    items.truncate(limit);
    std::mem::take(items)
}

/// The files with a priority above 0, highest first.
fn rank_targets<'a>(
    commits: impl Iterator<Item = (&'a str, u32)>,
    risk: &FileRisk<'_>,
) -> Vec<RefactoringTarget> {
    let mut targets: Vec<RefactoringTarget> = commits
        .map(|(file, commits)| {
            let (own_cog, fan_in) = (risk.max_cog(file), risk.fan_in(file));
            RefactoringTarget {
                file: file.to_string(),
                priority_score: priority_score(commits, own_cog, fan_in),
                commits,
                own_cog,
                fan_in,
                untested: risk.is_untested(file),
            }
        })
        .filter(|target| target.priority_score > 0)
        .collect();
    targets.sort_by(|a, b| {
        b.priority_score.cmp(&a.priority_score).then_with(|| a.file.cmp(&b.file))
    });
    targets
}

fn priority_score(commits: u32, own_cog: u32, fan_in: u32) -> u64 {
    u64::from(commits)
        .saturating_mul(u64::from(own_cog))
        .saturating_mul(u64::from(fan_in) + 1)
}

/// The pairs of `sources` across modules without an import between them, strongest first. An import
/// that only exists for types does not explain why two files change together.
fn find_hidden_coupling(
    records: &[CommitRecord],
    sources: &HashSet<String>,
    imports: &[ImportEdge],
) -> Vec<HiddenCoupling> {
    let imported: HashSet<(&str, &str)> = imports
        .iter()
        .filter(|e| !e.kind.is_type_only())
        .map(|e| (e.from_file.as_str(), e.to_file.as_str()))
        .collect();
    let is_hidden = |a: &str, b: &str| {
        !is_same_module(a, b) && !imported.contains(&(a, b)) && !imported.contains(&(b, a))
    };
    let mut hidden: Vec<HiddenCoupling> = compute_coupling_where(records, sources, is_hidden)
        .into_iter()
        .map(|pair| HiddenCoupling {
            module_a: module_name(&pair.file_a),
            module_b: module_name(&pair.file_b),
            file_a: pair.file_a,
            file_b: pair.file_b,
            co_change_count: pair.co_change_count,
            coupling_strength: pair.coupling_strength,
        })
        .collect();
    hidden.sort_by(|a, b| {
        b.coupling_strength
            .total_cmp(&a.coupling_strength)
            .then_with(|| b.co_change_count.cmp(&a.co_change_count))
            .then_with(|| (&a.file_a, &a.file_b).cmp(&(&b.file_a, &b.file_b)))
    });
    hidden
}

fn module_name(path: &str) -> String {
    crate::core::path_utils::module_of(path).to_string()
}

/// The sections that `--with-git` adds to the text output.
pub fn format_git_debt_text(report: &GitDebtReport) -> String {
    let mut lines = vec![
        String::new(),
        format!(
            "Git history: {} commits in the last {} days",
            report.commits_analyzed, report.lookback_days
        ),
    ];
    lines.extend(report.notice.iter().map(|notice| format!("  Note: {notice}")));
    push_section(
        &mut lines,
        "Refactoring queue by commits x cog x (fan-in + 1)",
        report.refactoring_queue_total,
        report.refactoring_queue.iter().map(|t| {
            format!(
                "{} (score={}, commits={}, cog={}, fan-in={}{})",
                t.file,
                t.priority_score,
                t.commits,
                t.own_cog,
                t.fan_in,
                if t.untested { ", untested" } else { "" }
            )
        }),
    );
    push_section(
        &mut lines,
        "Hidden coupling: files of different modules that change together without an import",
        report.hidden_coupling_total,
        report.hidden_coupling.iter().map(|p| {
            format!(
                "{} <-> {} ({} commits together, strength {:.2})",
                p.file_a, p.file_b, p.co_change_count, p.coupling_strength
            )
        }),
    );
    push_section(
        &mut lines,
        "Untested files by complexity x (fan-in + 1)",
        report.untested_high_risk_total,
        report.untested_high_risk.iter().map(|f| {
            format!("{} (risk={}, cc={}, fan-in={})", f.file, f.risk_score, f.max_complexity, f.fan_in)
        }),
    );
    lines.push(String::new());
    lines.join("\n")
}

fn push_section(
    lines: &mut Vec<String>,
    title: &str,
    total: usize,
    rows: impl ExactSizeIterator<Item = String>,
) {
    let more = total - rows.len();
    lines.push(String::new());
    lines.push(title.to_string());
    if total == 0 {
        lines.push("  none".to_string());
    }
    lines.extend(rows.map(|row| format!("  {row}")));
    if more > 0 {
        lines.push(format!("  ... {more} more"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::types::ImportKind;
    use crate::metrics::evo::git_walker::CommitFile;
    use crate::metrics::test_helpers::{edge, edge_with_kind};

    fn commits(count: usize, files: &[&str]) -> Vec<CommitRecord> {
        let commit = || CommitRecord {
            author: "Test Author".into(),
            epoch: 0,
            files: files
                .iter()
                .map(|path| CommitFile { path: path.to_string(), added: 1, removed: 0 })
                .collect(),
        };
        (0..count).map(|_| commit()).collect()
    }

    #[test]
    fn priority_multiplies_the_three_factors_without_overflow() {
        assert_eq!(priority_score(4, 10, 2), 120);
        assert_eq!(priority_score(4, 10, 0), 40, "a file that nothing imports still counts");
        assert_eq!(priority_score(4, 0, 9), 0);
        assert_eq!(priority_score(u32::MAX, u32::MAX, u32::MAX), u64::MAX);
    }

    #[test]
    fn coupling_is_hidden_only_across_modules_without_a_runtime_import() {
        let a = "src/orders/a.ts";
        let partners = [
            (9, "src/orders/b.ts"),
            (8, "src/users/imported.ts"),
            (8, "src/users/importer.ts"),
            (3, "src/users/types.ts"),
            (5, "src/billing/c.ts"),
        ];
        let records: Vec<CommitRecord> =
            partners.iter().flat_map(|(count, file)| commits(*count, &[a, file])).collect();
        let sources = partners.iter().map(|(_, file)| file.to_string()).chain([a.to_string()]).collect();
        let imports = [
            edge("src/orders/a.ts", "src/users/imported.ts"),
            edge("src/users/importer.ts", "src/orders/a.ts"),
            edge_with_kind("src/orders/a.ts", "src/users/types.ts", ImportKind::TypeOnly),
        ];
        let hidden = find_hidden_coupling(&records, &sources, &imports);
        let files: Vec<&str> = hidden.iter().map(|h| h.file_b.as_str()).collect();
        // Pairs are in alphabetical order, so `a.ts` comes second here.
        assert_eq!(files, ["src/orders/a.ts", "src/users/types.ts"]);
        assert_eq!(hidden[0].module_a, "src/billing");
        assert_eq!(hidden[0].module_b, "src/orders");
    }
}
