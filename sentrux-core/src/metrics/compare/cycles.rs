//! Matching of import cycles by group membership and internal edges.

use super::{canon_path, ComparedFinding, FindingStatus};
use crate::metrics::advisor::{Finding, FindingKind};
use crate::metrics::cycles::{CycleDetail, CycleEdge};
use std::collections::{BTreeMap, BTreeSet};

struct CanonCycle<'a> {
    finding: &'a Finding,
    members: BTreeSet<String>,
    edges: BTreeSet<CycleEdge>,
}

fn extract_cycle_edges(detail: &CycleDetail) -> Vec<CycleEdge> {
    if !detail.edges.is_empty() {
        return detail.edges.clone();
    }
    // Fallback for synthetic reports omitting `edges`: reconstruct from `path` and `cut_edges`.
    let mut set = BTreeSet::new();
    for pair in detail.path.windows(2) {
        if pair[0] != pair[1] {
            set.insert(CycleEdge {
                from: pair[0].clone(),
                to: pair[1].clone(),
            });
        }
    }
    for ce in &detail.cut_edges {
        set.insert(ce.clone());
    }
    set.into_iter().collect()
}

fn canonicalize_cycle<'a>(
    finding: &'a Finding,
    renames: &BTreeMap<String, String>,
) -> CanonCycle<'a> {
    let mut members = BTreeSet::new();
    let mut edges = BTreeSet::new();
    if let Some(ref detail) = finding.cycle {
        for m in &detail.members {
            members.insert(canon_path(m, renames).to_string());
        }
        for e in extract_cycle_edges(detail) {
            let from = canon_path(&e.from, renames).to_string();
            let to = canon_path(&e.to, renames).to_string();
            if from != to {
                edges.insert(CycleEdge { from, to });
            }
        }
    } else if !finding.file.is_empty() {
        members.insert(canon_path(&finding.file, renames).to_string());
    }
    CanonCycle {
        finding,
        members,
        edges,
    }
}

fn make_cycle_compared(
    status: FindingStatus,
    failing: bool,
    finding: &Finding,
    base_file: Option<String>,
    base_value: Option<usize>,
    head_value: Option<usize>,
    new_cycle_edges: Vec<CycleEdge>,
    reason: Option<String>,
) -> ComparedFinding {
    ComparedFinding {
        kind: FindingKind::Cycle,
        status,
        failing,
        file: finding.file.clone(),
        base_file,
        qualified_symbol: None,
        base_symbol: None,
        start_line: None,
        end_line: None,
        base_value,
        head_value,
        threshold: 0,
        cycle: finding.cycle.clone(),
        new_cycle_edges,
        accepted: None,
        rule_violation: None,
        reason,
    }
}

fn added_cycle_members(
    hc: &CanonCycle<'_>,
    base_cycles: &[CanonCycle<'_>],
    overlapping: &[usize],
) -> Vec<String> {
    let best_bi = overlapping
        .iter()
        .copied()
        .max_by_key(|&bi| {
            let shared = hc.members.intersection(&base_cycles[bi].members).count();
            (shared, base_cycles[bi].members.len())
        })
        .unwrap_or(overlapping[0]);
    hc.members
        .difference(&base_cycles[best_bi].members)
        .cloned()
        .collect()
}

fn evaluate_head_cycle(
    hc: &CanonCycle<'_>,
    base_cycles: &[CanonCycle<'_>],
    overlapping: &[usize],
) -> ComparedFinding {
    if overlapping.is_empty() {
        let new_edges: Vec<CycleEdge> = hc.edges.iter().cloned().collect();
        let path_desc = hc
            .finding
            .cycle
            .as_ref()
            .map(|c| c.path.join(" -> "))
            .unwrap_or_else(|| hc.finding.file.clone());
        return make_cycle_compared(
            FindingStatus::Introduced,
            true,
            hc.finding,
            None,
            None,
            Some(hc.members.len()),
            new_edges,
            Some(format!("new import cycle: {path_desc}")),
        );
    }

    let mut base_union_edges: BTreeSet<&CycleEdge> = BTreeSet::new();
    let mut base_member_count = 0usize;
    for &bi in overlapping {
        base_member_count += base_cycles[bi].members.len();
        base_union_edges.extend(base_cycles[bi].edges.iter());
    }
    let new_edges: Vec<CycleEdge> = hc
        .edges
        .iter()
        .filter(|e| !base_union_edges.contains(e))
        .cloned()
        .collect();

    // Fails if an existing cycle group gained at least one file (including merging two SCCs).
    let contained_in_single_base =
        overlapping.len() == 1 && hc.members.is_subset(&base_cycles[overlapping[0]].members);
    if !contained_in_single_base {
        let added = added_cycle_members(hc, base_cycles, overlapping);
        return make_cycle_compared(
            FindingStatus::Worse,
            true,
            hc.finding,
            None,
            Some(base_member_count),
            Some(hc.members.len()),
            new_edges,
            Some(format!("existing cycle group gained file(s): {}", added.join(", "))),
        );
    }

    let bc = &base_cycles[overlapping[0]];
    let base_file = (bc.finding.file != hc.finding.file).then(|| bc.finding.file.clone());

    // A new edge between files already in the same cycle group is reported without failing.
    if !new_edges.is_empty() {
        return make_cycle_compared(
            FindingStatus::Worse,
            false,
            hc.finding,
            base_file,
            Some(bc.members.len()),
            Some(hc.members.len()),
            new_edges,
            None,
        );
    }

    if bc.members == hc.members && bc.edges == hc.edges {
        return make_cycle_compared(
            FindingStatus::Unchanged,
            false,
            hc.finding,
            base_file,
            Some(bc.members.len()),
            Some(hc.members.len()),
            Vec::new(),
            None,
        );
    }

    make_cycle_compared(
        FindingStatus::Better,
        false,
        hc.finding,
        base_file,
        Some(bc.members.len()),
        Some(hc.members.len()),
        Vec::new(),
        None,
    )
}

pub(super) fn compare_cycles(
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    let empty_renames = BTreeMap::new();
    let base_cycles: Vec<CanonCycle<'_>> = base.iter().map(|f| canonicalize_cycle(f, renames)).collect();
    let head_cycles: Vec<CanonCycle<'_>> = head
        .iter()
        .map(|f| canonicalize_cycle(f, &empty_renames))
        .collect();

    let mut base_matched = vec![false; base_cycles.len()];
    for hc in &head_cycles {
        let mut overlapping = Vec::new();
        for (bi, bc) in base_cycles.iter().enumerate() {
            if !bc.members.is_disjoint(&hc.members) {
                overlapping.push(bi);
                base_matched[bi] = true;
            }
        }
        out.push(evaluate_head_cycle(hc, &base_cycles, &overlapping));
    }

    for (bi, bc) in base_cycles.iter().enumerate() {
        if !base_matched[bi] {
            out.push(make_cycle_compared(
                FindingStatus::Resolved,
                false,
                bc.finding,
                None,
                Some(bc.members.len()),
                None,
                Vec::new(),
                None,
            ));
        }
    }
}
