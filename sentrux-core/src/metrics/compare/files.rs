//! Matching of file findings: god files, hotspots, and large files.

use super::{canon_path, ComparedFinding, FindingStatus};
use crate::metrics::advisor::{Finding, FindingKind};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn index_file_findings_by_path<'a>(
    findings: &[&'a Finding],
    renames: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, &'a Finding> {
    let mut map: BTreeMap<String, &'a Finding> = BTreeMap::new();
    for &f in findings {
        let key = match renames {
            Some(r) => canon_path(&f.file, r).to_string(),
            None => f.file.clone(),
        };
        map.entry(key)
            .and_modify(|existing| {
                if f.value > existing.value {
                    *existing = f;
                }
            })
            .or_insert(f);
    }
    map
}

fn classify_file_pair(
    kind: FindingKind,
    fail_on_introduced: bool,
    base: Option<&Finding>,
    head: Option<&Finding>,
) -> Option<ComparedFinding> {
    match (base, head) {
        (None, Some(h)) => Some(ComparedFinding {
            kind,
            status: FindingStatus::Introduced,
            failing: fail_on_introduced,
            file: h.file.clone(),
            base_file: None,
            qualified_symbol: None,
            base_symbol: None,
            start_line: None,
            end_line: None,
            base_value: None,
            head_value: Some(h.value),
            threshold: h.threshold,
            cycle: None,
            new_cycle_edges: Vec::new(),
            accepted: None,
            rule_violation: None,
            reason: fail_on_introduced.then(|| format!("new god file (fan-out={})", h.value)),
        }),
        (Some(b), None) => Some(ComparedFinding {
            kind,
            status: FindingStatus::Resolved,
            failing: false,
            file: b.file.clone(),
            base_file: None,
            qualified_symbol: None,
            base_symbol: None,
            start_line: None,
            end_line: None,
            base_value: Some(b.value),
            head_value: None,
            threshold: b.threshold,
            cycle: None,
            new_cycle_edges: Vec::new(),
            accepted: None,
            rule_violation: None,
            reason: None,
        }),
        (Some(b), Some(h)) => {
            let status = match h.value.cmp(&b.value) {
                std::cmp::Ordering::Equal => FindingStatus::Unchanged,
                std::cmp::Ordering::Greater => FindingStatus::Worse,
                std::cmp::Ordering::Less => FindingStatus::Better,
            };
            Some(ComparedFinding {
                kind,
                status,
                failing: false,
                file: h.file.clone(),
                base_file: (b.file != h.file).then(|| b.file.clone()),
                qualified_symbol: None,
                base_symbol: None,
                start_line: None,
                end_line: None,
                base_value: Some(b.value),
                head_value: Some(h.value),
                threshold: h.threshold,
                cycle: None,
                new_cycle_edges: Vec::new(),
                accepted: None,
                rule_violation: None,
                reason: None,
            })
        }
        (None, None) => None,
    }
}

pub(super) fn sort_file_findings(items: &mut [&Finding]) {
    items.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.file.cmp(&b.file)));
}

/// Pair arriving god files against departing god files with the same or higher fan-out.
/// Uses smallest-covering-donor matching (maximum cardinality on `base.value >= head.value`).
fn pair_god_file_moves(
    mut left: Vec<&Finding>,
    mut arrived: Vec<&Finding>,
    out: &mut Vec<ComparedFinding>,
) {
    sort_file_findings(&mut left);
    sort_file_findings(&mut arrived);

    for h in arrived {
        if let Some(idx) = left.iter().rposition(|b| b.value >= h.value) {
            let b = left.remove(idx);
            out.push(ComparedFinding {
                kind: FindingKind::GodFile,
                status: FindingStatus::Moved,
                failing: false,
                file: h.file.clone(),
                base_file: Some(b.file.clone()),
                qualified_symbol: None,
                base_symbol: None,
                start_line: None,
                end_line: None,
                base_value: Some(b.value),
                head_value: Some(h.value),
                threshold: h.threshold,
                cycle: None,
                new_cycle_edges: Vec::new(),
                accepted: None,
                rule_violation: None,
                reason: None,
            });
        } else if let Some(item) = classify_file_pair(FindingKind::GodFile, true, None, Some(h)) {
            out.push(item);
        }
    }

    for b in left {
        if let Some(item) = classify_file_pair(FindingKind::GodFile, false, Some(b), None) {
            out.push(item);
        }
    }
}

pub(super) fn compare_god_files(
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    let base_by_canon = index_file_findings_by_path(base, Some(renames));
    let head_by_file = index_file_findings_by_path(head, None);
    let all_keys: BTreeSet<String> = base_by_canon
        .keys()
        .chain(head_by_file.keys())
        .cloned()
        .collect();

    let mut left = Vec::new();
    let mut arrived = Vec::new();
    for key in all_keys {
        match (base_by_canon.get(&key).copied(), head_by_file.get(&key).copied()) {
            (Some(b), Some(h)) => {
                if let Some(item) = classify_file_pair(FindingKind::GodFile, false, Some(b), Some(h)) {
                    out.push(item);
                }
            }
            (Some(b), None) => left.push(b),
            (None, Some(h)) => arrived.push(h),
            (None, None) => {}
        }
    }
    pair_god_file_moves(left, arrived, out);
}

pub(super) fn compare_file_findings(
    kind: FindingKind,
    fail_on_introduced: bool,
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    let base_by_canon = index_file_findings_by_path(base, Some(renames));
    let head_by_file = index_file_findings_by_path(head, None);
    let all_keys: BTreeSet<String> = base_by_canon
        .keys()
        .chain(head_by_file.keys())
        .cloned()
        .collect();
    for key in all_keys {
        if let Some(item) = classify_file_pair(
            kind,
            fail_on_introduced,
            base_by_canon.get(&key).copied(),
            head_by_file.get(&key).copied(),
        ) {
            out.push(item);
        }
    }
}
