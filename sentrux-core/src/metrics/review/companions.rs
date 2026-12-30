//! Files that usually change together with the changed ones, but did not this time.

use crate::analysis::compare_git::ResolvedGitTargets;
use crate::analysis::git_diff::FileChange;
use crate::core::snapshot::Snapshot;
use crate::metrics::evo::git_walker::{walk_history, CommitRecord};
use crate::metrics::evo::{compute_churn, compute_coupling, CouplingPair};
use crate::metrics::file_risk::known_files;
use git2::Repository;
use serde::Serialize;
use std::collections::HashSet;

const SECONDS_PER_DAY: i64 = 24 * 60 * 60;

/// An unchanged file that usually changes together with a changed one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Companion {
    pub file: String,
    /// The changed file with the strongest link, by its path in base.
    pub changes_with: String,
    /// Commits that changed both files.
    pub co_change_count: u32,
    /// Share of the commits to `changes_with` that also changed `file`.
    pub confidence: f64,
    /// Share of the commits to either file that changed both.
    pub coupling_strength: f64,
}

/// Forgotten files, the most likely first; the list is cut to the requested limit.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CoChangeReport {
    pub lookback_days: u32,
    /// Commits read, without merges and commits to more than 50 files.
    pub commits_analyzed: usize,
    pub companions_total: usize,
    pub companions: Vec<Companion>,
    /// Why the history could not be read; the review is complete without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Search the `lookback_days` days before the base commit, so the reviewed commits
/// themselves are no evidence and an old change is judged by the history of its time.
pub(super) fn find_companions(
    repo: &Repository,
    targets: &ResolvedGitTargets<'_>,
    base: &Snapshot,
    changes: &[FileChange],
    lookback_days: u32,
    limit: usize,
) -> CoChangeReport {
    let mut report = CoChangeReport { lookback_days, ..Default::default() };
    let Some(start) = &targets.base_commit else {
        report.notice = Some(format!("{} is not a commit, so it has no history", targets.base_label));
        return report;
    };
    let cutoff = start.time().seconds() - i64::from(lookback_days) * SECONDS_PER_DAY;
    let records = match walk_history(repo, start.id(), cutoff, &targets.subprefix) {
        Ok(records) => records,
        Err(e) => {
            report.notice = Some(format!("the git history could not be read: {e}"));
            return report;
        }
    };
    let changed: HashSet<&str> =
        changes.iter().map(|c| c.old_path.as_deref().unwrap_or(&c.path)).collect();
    let mut companions = rank_companions(&records, &known_files(base), &changed);
    report.commits_analyzed = records.len();
    report.companions_total = companions.len();
    companions.truncate(limit);
    report.companions = companions;
    if repo.is_shallow() {
        report.notice = Some("the git history is shallow, so companions may be missing".to_string());
    }
    report
}

/// The best link of each unchanged file to a changed one. All paths are those of base.
fn rank_companions(
    records: &[CommitRecord],
    known: &HashSet<String>,
    changed: &HashSet<&str>,
) -> Vec<Companion> {
    let churn = compute_churn(records, known);
    let commits = |file: &str| churn.get(file).map_or(0, |c| c.commit_count);
    let mut companions: Vec<Companion> = compute_coupling(records, known)
        .into_iter()
        .filter_map(|pair| companion_of_change(pair, changed, commits))
        .collect();
    companions.sort_by(by_likelihood);
    let mut seen = HashSet::new();
    companions.retain(|companion| seen.insert(companion.file.clone()));
    companions
}

/// The unchanged file of a pair, if the other one is changed.
fn companion_of_change(
    pair: CouplingPair,
    changed: &HashSet<&str>,
    commits: impl Fn(&str) -> u32,
) -> Option<Companion> {
    let is_changed = |file: &String| changed.contains(file.as_str());
    let (changes_with, file) = match (is_changed(&pair.file_a), is_changed(&pair.file_b)) {
        (true, false) => (pair.file_a, pair.file_b),
        (false, true) => (pair.file_b, pair.file_a),
        _ => return None,
    };
    let confidence = f64::from(pair.co_change_count) / f64::from(commits(&changes_with).max(1));
    Some(Companion {
        file,
        changes_with,
        co_change_count: pair.co_change_count,
        confidence,
        coupling_strength: pair.coupling_strength,
    })
}

fn by_likelihood(a: &Companion, b: &Companion) -> std::cmp::Ordering {
    b.confidence
        .total_cmp(&a.confidence)
        .then_with(|| b.co_change_count.cmp(&a.co_change_count))
        .then_with(|| b.coupling_strength.total_cmp(&a.coupling_strength))
        .then_with(|| a.file.cmp(&b.file))
        .then_with(|| a.changes_with.cmp(&b.changes_with))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::evo::git_walker::CommitFile;

    fn history(commits: &[(usize, &[&str])]) -> Vec<CommitRecord> {
        let commit = |files: &[&str]| CommitRecord {
            author: "Test Author".into(),
            epoch: 0,
            files: files
                .iter()
                .map(|path| CommitFile { path: path.to_string(), added: 1, removed: 0 })
                .collect(),
        };
        commits.iter().flat_map(|(n, files)| (0..*n).map(move |_| commit(files))).collect()
    }

    fn ranked(records: &[CommitRecord], known: &[&str], changed: &[&str]) -> Vec<Companion> {
        let known = known.iter().map(|s| s.to_string()).collect();
        rank_companions(records, &known, &changed.iter().copied().collect())
    }

    #[test]
    fn unchanged_partners_rank_by_confidence_then_count() {
        let records = history(&[
            (4, &["api.ts", "docs.md", "client.ts"]),
            (4, &["api.ts", "client.ts"]),
            (2, &["api.ts", "rare.ts"]),
        ]);
        let found = ranked(&records, &["api.ts", "docs.md", "client.ts", "rare.ts"], &["api.ts"]);
        let rows: Vec<(&str, u32)> =
            found.iter().map(|c| (c.file.as_str(), c.co_change_count)).collect();
        assert_eq!(rows, [("client.ts", 8), ("docs.md", 4)], "two commits are no pattern");
        assert!((found[0].confidence - 0.8).abs() < 1e-9);
    }

    #[test]
    fn a_companion_appears_once_with_its_strongest_link() {
        let records = history(&[(5, &["a.ts", "docs.md"]), (3, &["b.ts", "docs.md"]), (7, &["b.ts"])]);
        let found = ranked(&records, &["a.ts", "b.ts", "docs.md"], &["a.ts", "b.ts"]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].changes_with, "a.ts");
    }

    #[test]
    fn changed_and_unknown_files_are_no_companions() {
        let records = history(&[(5, &["a.ts", "b.ts", "deleted.ts"])]);
        assert!(ranked(&records, &["a.ts", "b.ts"], &["a.ts", "b.ts"]).is_empty());
    }

    #[test]
    fn a_link_beyond_the_fifty_strongest_pairs_is_found() {
        let noise: Vec<String> = (0..12).map(|i| format!("noise{i:02}.ts")).collect();
        let noise: Vec<&str> = noise.iter().map(String::as_str).collect();
        let records = history(&[(9, &noise), (3, &["z.ts", "zz.ts"]), (1, &["z.ts"])]);
        let mut known = noise.clone();
        known.extend(["z.ts", "zz.ts"]);
        let found = ranked(&records, &known, &["z.ts"]);
        assert_eq!(found.iter().map(|c| c.file.as_str()).collect::<Vec<_>>(), ["zz.ts"]);
    }
}
