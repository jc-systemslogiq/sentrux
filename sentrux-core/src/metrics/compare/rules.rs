//! Matching of `.sentrux/rules.toml` violations.

use super::files::{index_file_findings_by_path, sort_file_findings};
use super::functions::{compare_function_group, FuncContext};
use super::{canon_path, ComparableReport, ComparedFinding, FindingStatus};
use crate::metrics::advisor::{Finding, FindingKind, RuleViolationDetail};
use crate::metrics::rules::Severity;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleShape {
    Edge,
    Function,
    File,
    Repo,
}

fn rule_shape(f: &Finding) -> RuleShape {
    if f.rule_violation
        .as_ref()
        .is_some_and(|rv| rv.target_file.is_some())
    {
        RuleShape::Edge
    } else if f.qualified_symbol.is_some() {
        RuleShape::Function
    } else if !f.file.is_empty() {
        RuleShape::File
    } else {
        RuleShape::Repo
    }
}

fn rule_name(f: &Finding) -> &str {
    f.rule_violation
        .as_ref()
        .map(|rv| rv.rule.as_str())
        .unwrap_or("")
}

fn rule_severity(f: &Finding) -> Severity {
    f.rule_violation
        .as_ref()
        .map(|rv| rv.severity)
        .unwrap_or(Severity::Error)
}

#[derive(Default)]
struct PartitionedRules<'a> {
    edges: Vec<&'a Finding>,
    funcs: BTreeMap<String, Vec<&'a Finding>>,
    god_files: BTreeMap<String, Vec<&'a Finding>>,
    files: Vec<&'a Finding>,
    repo: Vec<&'a Finding>,
}

fn is_god_file_rule(rule: &str) -> bool {
    rule == "no_god_files" || rule.ends_with(".no_god_files")
}

fn partition_rule_violations<'a>(items: &[&'a Finding]) -> PartitionedRules<'a> {
    let mut part = PartitionedRules::default();
    for &f in items {
        match rule_shape(f) {
            RuleShape::Edge => part.edges.push(f),
            RuleShape::Function => part.funcs.entry(rule_name(f).to_string()).or_default().push(f),
            RuleShape::File if is_god_file_rule(rule_name(f)) => {
                part.god_files.entry(rule_name(f).to_string()).or_default().push(f);
            }
            RuleShape::File => part.files.push(f),
            RuleShape::Repo => part.repo.push(f),
        }
    }
    part
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RuleKey {
    rule: String,
    file: String,
    target: String,
    from_pattern: String,
    to_pattern: String,
    reason: String,
}

fn edge_rule_key(f: &Finding, renames: &BTreeMap<String, String>) -> RuleKey {
    let rv = f.rule_violation.as_ref();
    let target = rv
        .and_then(|d| d.target_file.as_deref())
        .map(|t| canon_path(t, renames).to_string())
        .unwrap_or_default();
    RuleKey {
        rule: rule_name(f).to_string(),
        file: canon_path(&f.file, renames).to_string(),
        target,
        from_pattern: rv.and_then(|d| d.from_pattern.clone()).unwrap_or_default(),
        to_pattern: rv.and_then(|d| d.to_pattern.clone()).unwrap_or_default(),
        reason: rv.and_then(|d| d.reason.clone()).unwrap_or_default(),
    }
}

fn file_rule_key(f: &Finding, renames: &BTreeMap<String, String>) -> RuleKey {
    RuleKey {
        rule: rule_name(f).to_string(),
        file: canon_path(&f.file, renames).to_string(),
        target: String::new(),
        from_pattern: String::new(),
        to_pattern: String::new(),
        reason: String::new(),
    }
}

fn repo_rule_key(f: &Finding, _renames: &BTreeMap<String, String>) -> RuleKey {
    RuleKey {
        rule: rule_name(f).to_string(),
        file: String::new(),
        target: String::new(),
        from_pattern: String::new(),
        to_pattern: String::new(),
        reason: String::new(),
    }
}

fn compare_god_file_rule_violations(
    base_map: &mut BTreeMap<String, Vec<&Finding>>,
    head_map: &mut BTreeMap<String, Vec<&Finding>>,
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    let rules: BTreeSet<String> = base_map.keys().chain(head_map.keys()).cloned().collect();
    for rule in rules {
        let bf = base_map.remove(&rule).unwrap_or_default();
        let hf = head_map.remove(&rule).unwrap_or_default();
        let base_by_canon = index_file_findings_by_path(&bf, Some(renames));
        let head_by_file = index_file_findings_by_path(&hf, None);
        let all_paths: BTreeSet<String> = base_by_canon
            .keys()
            .chain(head_by_file.keys())
            .cloned()
            .collect();

        let mut left = Vec::new();
        let mut arrived = Vec::new();
        for path in all_paths {
            match (base_by_canon.get(&path).copied(), head_by_file.get(&path).copied()) {
                (Some(b), Some(h)) => {
                    let (status, failing) = classify_existing_rule_pair(b, h, true);
                    let reason = failing
                        .then(|| h.rule_violation.as_ref().map(|rv| format!("rules.toml violation upgraded to error [{}]: {}", rv.rule, rv.message)))
                        .flatten();
                    out.push(make_rule_compared(
                        status,
                        failing,
                        h,
                        (b.file != h.file).then(|| b.file.clone()),
                        Some(b.value),
                        Some(h.value),
                        reason,
                    ));
                }
                (Some(b), None) => left.push(b),
                (None, Some(h)) => arrived.push(h),
                (None, None) => {}
            }
        }
        pair_god_file_rule_moves(left, arrived, out);
    }
}

fn pair_god_file_rule_moves(
    mut left: Vec<&Finding>,
    mut arrived: Vec<&Finding>,
    out: &mut Vec<ComparedFinding>,
) {
    sort_file_findings(&mut left);
    sort_file_findings(&mut arrived);
    for h in arrived {
        if let Some(idx) = left.iter().rposition(|b| b.value >= h.value) {
            let b = left.remove(idx);
            let sev_upgraded =
                rule_severity(b) == Severity::Warning && rule_severity(h) == Severity::Error;
            let reason = sev_upgraded
                .then(|| h.rule_violation.as_ref().map(|rv| format!("rules.toml violation upgraded to error [{}]: {}", rv.rule, rv.message)))
                .flatten();
            out.push(make_rule_compared(
                FindingStatus::Moved,
                sev_upgraded,
                h,
                Some(b.file.clone()),
                Some(b.value),
                Some(h.value),
                reason,
            ));
        } else {
            let failing = rule_severity(h) == Severity::Error;
            let tag = if failing { "violation" } else { "warning" };
            let reason = h.rule_violation.as_ref().map(|rv| format!("new rules.toml {tag} [{}]: {}", rv.rule, rv.message));
            out.push(make_rule_compared(FindingStatus::Introduced, failing, h, None, None, Some(h.value), reason));
        }
    }
    for b in left {
        out.push(make_rule_compared(FindingStatus::Resolved, false, b, None, Some(b.value), None, None));
    }
}

fn compare_func_rule_violations(
    base_funcs: &mut BTreeMap<String, Vec<&Finding>>,
    head_funcs: &mut BTreeMap<String, Vec<&Finding>>,
    ctx: &FuncContext<'_>,
    out: &mut Vec<ComparedFinding>,
) {
    let func_rules: BTreeSet<String> = base_funcs.keys().chain(head_funcs.keys()).cloned().collect();
    for rule in func_rules {
        let bf = base_funcs.remove(&rule).unwrap_or_default();
        let hf = head_funcs.remove(&rule).unwrap_or_default();
        compare_function_group(
            FindingKind::RuleViolation,
            &bf,
            &hf,
            ctx,
            |status, b_opt, h_opt| match (status, b_opt, h_opt) {
                (FindingStatus::Introduced, _, Some(h)) => rule_severity(h) == Severity::Error,
                (_, Some(b), Some(h)) => {
                    rule_severity(b) == Severity::Warning && rule_severity(h) == Severity::Error
                }
                _ => false,
            },
            |_b, h| {
                h.rule_violation
                    .as_ref()
                    .map(|rv| format!("new rules.toml violation [{}]: {}", rv.rule, rv.message))
            },
            out,
        );
    }
}

pub(super) fn compare_rule_violations(
    base: &[&Finding],
    head: &[&Finding],
    ctx: &FuncContext<'_>,
    out: &mut Vec<ComparedFinding>,
) {
    let mut b = partition_rule_violations(base);
    let mut h = partition_rule_violations(head);

    compare_keyed_rule_violations(&b.edges, &h.edges, edge_rule_key, ctx.renames, false, out);
    compare_func_rule_violations(&mut b.funcs, &mut h.funcs, ctx, out);
    compare_god_file_rule_violations(&mut b.god_files, &mut h.god_files, ctx.renames, out);
    compare_keyed_rule_violations(&b.files, &h.files, file_rule_key, ctx.renames, true, out);
    compare_keyed_rule_violations(&b.repo, &h.repo, repo_rule_key, ctx.renames, true, out);
}

fn index_rule_map<'a>(
    items: &[&'a Finding],
    key_fn: &impl Fn(&Finding, &BTreeMap<String, String>) -> RuleKey,
    renames: &BTreeMap<String, String>,
) -> BTreeMap<RuleKey, &'a Finding> {
    let mut map: BTreeMap<RuleKey, &'a Finding> = BTreeMap::new();
    for &f in items {
        let key = key_fn(f, renames);
        map.entry(key)
            .and_modify(|existing| {
                if rule_severity(f) == Severity::Error && rule_severity(existing) != Severity::Error {
                    *existing = f;
                }
            })
            .or_insert(f);
    }
    map
}

fn classify_existing_rule_pair(b: &Finding, h: &Finding, compare_values: bool) -> (FindingStatus, bool) {
    let sev_upgraded = rule_severity(b) == Severity::Warning && rule_severity(h) == Severity::Error;
    let sev_downgraded = rule_severity(b) == Severity::Error && rule_severity(h) == Severity::Warning;
    if sev_upgraded {
        return (FindingStatus::Worse, true);
    }
    if sev_downgraded {
        return (FindingStatus::Better, false);
    }
    if compare_values && h.value != b.value {
        let higher_is_better = rule_name(h).starts_with("min_");
        let got_worse = if higher_is_better { h.value < b.value } else { h.value > b.value };
        return (if got_worse { FindingStatus::Worse } else { FindingStatus::Better }, false);
    }
    (FindingStatus::Unchanged, false)
}

fn make_rule_compared(
    status: FindingStatus,
    failing: bool,
    primary: &Finding,
    base_file: Option<String>,
    base_value: Option<usize>,
    head_value: Option<usize>,
    reason: Option<String>,
) -> ComparedFinding {
    ComparedFinding {
        kind: FindingKind::RuleViolation,
        status,
        failing,
        file: primary.file.clone(),
        base_file,
        qualified_symbol: primary.qualified_symbol.clone(),
        base_symbol: None,
        start_line: primary.start_line,
        end_line: primary.end_line,
        base_value,
        head_value,
        threshold: primary.threshold,
        cycle: None,
        new_cycle_edges: Vec::new(),
        accepted: None,
        rule_violation: primary.rule_violation.clone(),
        reason,
    }
}

fn compare_keyed_rule_violations(
    base: &[&Finding],
    head: &[&Finding],
    key_fn: impl Fn(&Finding, &BTreeMap<String, String>) -> RuleKey,
    renames: &BTreeMap<String, String>,
    compare_values: bool,
    out: &mut Vec<ComparedFinding>,
) {
    let empty = BTreeMap::new();
    let base_map = index_rule_map(base, &key_fn, renames);
    let head_map = index_rule_map(head, &key_fn, &empty);
    let all_keys: BTreeSet<RuleKey> = base_map.keys().chain(head_map.keys()).cloned().collect();

    for key in all_keys {
        match (base_map.get(&key), head_map.get(&key)) {
            (None, Some(&h)) => {
                let failing = rule_severity(h) == Severity::Error;
                let tag = if failing { "violation" } else { "warning" };
                let reason = h.rule_violation.as_ref().map(|rv| format!("new rules.toml {tag} [{}]: {}", rv.rule, rv.message));
                out.push(make_rule_compared(FindingStatus::Introduced, failing, h, None, None, Some(h.value), reason));
            }
            (Some(&b), None) => {
                out.push(make_rule_compared(FindingStatus::Resolved, false, b, None, Some(b.value), None, None));
            }
            (Some(&b), Some(&h)) => {
                let (status, failing) = classify_existing_rule_pair(b, h, compare_values);
                let reason = failing
                    .then(|| h.rule_violation.as_ref().map(|rv| format!("rules.toml violation upgraded to error [{}]: {}", rv.rule, rv.message)))
                    .flatten();
                out.push(make_rule_compared(
                    status,
                    failing,
                    h,
                    (b.file != h.file).then(|| b.file.clone()),
                    Some(b.value),
                    Some(h.value),
                    reason,
                ));
            }
            (None, None) => {}
        }
    }
}

const RULES_FILE: &str = ".sentrux/rules.toml";

/// The failure for a head that lacks the `.sentrux/rules.toml` of base, or whose
/// file lost every rule.
pub(super) fn rules_file_loss(base: &ComparableReport, head: &ComparableReport) -> Option<ComparedFinding> {
    let lost = |before: Option<bool>, after| before == Some(true) && after == Some(false);
    if lost(base.has_rules_toml, head.has_rules_toml) {
        let what = "was removed, so boundary and threshold rules did not run";
        Some(rules_file_failure("rules_file_removed", what))
    } else if lost(base.has_active_rules, head.has_active_rules) {
        let what = "has no rules any more, so no boundary or threshold was checked";
        Some(rules_file_failure("rules_file_emptied", what))
    } else {
        None
    }
}

fn rules_file_failure(rule: &str, what: &str) -> ComparedFinding {
    let message = format!("{RULES_FILE} {what}");
    ComparedFinding {
        kind: FindingKind::RuleViolation,
        status: FindingStatus::Introduced,
        failing: true,
        file: RULES_FILE.to_string(),
        base_file: None,
        qualified_symbol: None,
        base_symbol: None,
        start_line: None,
        end_line: None,
        base_value: None,
        head_value: None,
        threshold: 0,
        cycle: None,
        new_cycle_edges: Vec::new(),
        accepted: None,
        rule_violation: Some(RuleViolationDetail {
            rule: rule.to_string(),
            severity: Severity::Error,
            message: message.clone(),
            target_file: None,
            reason: None,
            from_pattern: None,
            to_pattern: None,
        }),
        reason: Some(message),
    }
}
