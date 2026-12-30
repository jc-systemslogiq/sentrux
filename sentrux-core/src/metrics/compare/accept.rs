//! `Sentrux-Accept` lines: results that a commit message accepts on purpose.

use super::{tally_compared_findings, CompareReport, ComparedFinding};
use crate::metrics::advisor::FindingKind;
use serde::{Deserialize, Serialize};

/// A worse result accepted on purpose: `Sentrux-Accept: <target> because <reason>`.
///
/// The target is `file::function` as the report prints it, or a file for a god
/// file or for a cycle that it is part of. Boundary and layer rules and a removed
/// `rules.toml` cannot be accepted this way.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Acceptance {
    pub target: String,
    pub reason: String,
    pub commit: String,
}

pub(super) const ACCEPT_KEY: &str = "Sentrux-Accept:";

/// Read the `Sentrux-Accept` lines of a commit message. A long line may continue
/// on following lines that start with a space; the target may break after `/` or
/// `::`. Lines without a target or a reason come back as errors.
pub fn parse_acceptances(message: &str, commit: &str) -> Vec<Result<Acceptance, String>> {
    let mut entries: Vec<String> = Vec::new();
    let mut open = false;
    for line in message.lines() {
        if let Some(rest) = line.strip_prefix(ACCEPT_KEY) {
            entries.push(rest.trim().to_string());
            open = true;
        } else if open && line.starts_with([' ', '\t']) && !line.trim().is_empty() {
            if let Some(last) = entries.last_mut() {
                let next = line.trim();
                if !target_continues(last, next) {
                    last.push(' ');
                }
                last.push_str(next);
            }
        } else {
            open = false;
        }
    }
    entries
        .into_iter()
        .map(|entry| match entry.split_once(" because ") {
            Some((target, reason)) if !target.trim().is_empty() && !reason.trim().is_empty() => {
                Ok(Acceptance {
                    target: target.trim().to_string(),
                    reason: reason.trim().to_string(),
                    commit: commit.to_string(),
                })
            }
            _ => Err(format!(
                "{commit}: `{ACCEPT_KEY} {entry}` is ignored; write `{ACCEPT_KEY} <file>::<function> because <reason>`"
            )),
        })
        .collect()
}

/// Whether `next` continues a target that `entry` breaks after `/` or `::`.
/// Words of the reason, and the `because` before it, keep their space.
fn target_continues(entry: &str, next: &str) -> bool {
    let in_reason = entry.contains(" because ") || entry.ends_with(" because");
    let starts_reason = next.split_whitespace().next() == Some("because");
    !in_reason && !starts_reason && (entry.ends_with('/') || entry.ends_with("::"))
}

/// Whether a `Sentrux-Accept` line can name this finding at all.
pub(super) fn can_be_accepted(item: &ComparedFinding) -> bool {
    item.qualified_symbol.is_some() || matches!(item.kind, FindingKind::GodFile | FindingKind::Cycle)
}

fn acceptance_matches(target: &str, item: &ComparedFinding) -> bool {
    if let Some(symbol) = &item.qualified_symbol {
        return target == format!("{}::{symbol}", item.file);
    }
    match item.kind {
        FindingKind::GodFile => target == item.file,
        FindingKind::Cycle => {
            item.new_cycle_edges.iter().any(|e| e.from == target || e.to == target)
                || item.cycle.as_ref().is_some_and(|c| c.path.iter().any(|f| f == target))
        }
        _ => false,
    }
}

impl CompareReport {
    /// Let accepted findings pass. An entry that matches no failure is reported,
    /// since the name may be mistyped.
    pub fn apply_acceptances(&mut self, acceptances: &[Acceptance]) {
        for acceptance in acceptances {
            let mut used = false;
            for item in self.findings.iter_mut().filter(|f| f.failing || f.accepted.is_some()) {
                if acceptance_matches(&acceptance.target, item) {
                    item.failing = false;
                    item.accepted.get_or_insert_with(|| acceptance.clone());
                    used = true;
                }
            }
            if !used {
                self.notices.push(format!(
                    "{}: `{ACCEPT_KEY} {}` matches no failure",
                    acceptance.commit, acceptance.target
                ));
            }
        }
        let (counts, failures) = tally_compared_findings(&self.findings);
        self.counts = counts;
        self.failure_count = failures.len();
        self.passed = failures.is_empty();
        self.failures = failures;
    }
}
