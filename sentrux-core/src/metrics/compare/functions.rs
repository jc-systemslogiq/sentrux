//! Matching of function findings: same file and qualified name, then same file
//! and bare name, then the same bare name in another file.

use super::{canon_path, ComparedFinding, FindingStatus};
use crate::metrics::advisor::{Finding, FindingKind};
use crate::metrics::rules::Severity;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Strip `#<digits>` ordinal suffixes produced for sibling anonymous callbacks
/// (e.g. `Main > useEffect#2` -> `Main > useEffect`,
/// `Main > useEffect#2 > map#3` -> `Main > useEffect > map`).
fn strip_anon_ordinals(symbol: &str) -> String {
    symbol
        .split(" > ")
        .map(|part| match part.rsplit_once('#') {
            Some((head, tail)) if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) => {
                head
            }
            _ => part,
        })
        .collect::<Vec<_>>()
        .join(" > ")
}

fn bare_symbol(qualified: &str) -> String {
    let after_scope = qualified.rsplit("::").next().unwrap_or(qualified);
    strip_anon_ordinals(after_scope)
}

pub(super) type ComplexityKey = (String, String, Option<u32>, Option<u32>);
pub(super) type ComplexityMap = BTreeMap<ComplexityKey, (Option<usize>, Option<usize>)>;

pub(super) struct FuncContext<'a> {
    pub(super) renames: &'a BTreeMap<String, String>,
    pub(super) base_cx: &'a ComplexityMap,
    pub(super) head_cx: &'a ComplexityMap,
}

fn complexity_key(f: &Finding) -> ComplexityKey {
    (
        f.file.clone(),
        f.qualified_symbol.clone().unwrap_or_default(),
        f.start_line,
        f.end_line,
    )
}

pub(super) fn build_complexity_index(findings: &[Finding]) -> ComplexityMap {
    let mut map: ComplexityMap = BTreeMap::new();
    for f in findings {
        match f.kind {
            FindingKind::ComplexFunction => {
                map.entry(complexity_key(f)).or_default().0 = Some(f.value);
            }
            FindingKind::CogComplexFunction => {
                map.entry(complexity_key(f)).or_default().1 = Some(f.value);
            }
            _ => {}
        }
    }
    map
}

/// Whether a pair with this status fails the comparison.
type IsFailing<'f> = &'f dyn Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool;
/// The reason to print for a failing pair.
type FailureReason<'f> = &'f dyn Fn(Option<&Finding>, &Finding) -> Option<String>;

#[derive(Clone)]
struct FuncItem<'a> {
    finding: &'a Finding,
    canon_file: String,
    symbol: String,
    cc: Option<usize>,
    cog: Option<usize>,
}

pub(super) fn compare_function_findings(
    kind: FindingKind,
    fail_on_new_or_worse: bool,
    base: &[&Finding],
    head: &[&Finding],
    ctx: &FuncContext<'_>,
    out: &mut Vec<ComparedFinding>,
) {
    compare_function_group(
        kind,
        base,
        head,
        ctx,
        |status, _b, _h| {
            fail_on_new_or_worse && matches!(status, FindingStatus::Introduced | FindingStatus::Worse)
        },
        |_b, h| {
            if fail_on_new_or_worse {
                Some(format!(
                    "complex function (cc={}, threshold={})",
                    h.value, h.threshold
                ))
            } else {
                None
            }
        },
        out,
    );
}

fn sort_func_items(items: &mut [FuncItem<'_>]) {
    items.sort_by(|a, b| {
        b.finding
            .value
            .cmp(&a.finding.value)
            .then_with(|| b.cog.cmp(&a.cog))
            .then_with(|| b.cc.cmp(&a.cc))
            .then_with(|| a.finding.file.cmp(&b.finding.file))
            .then_with(|| a.symbol.cmp(&b.symbol))
            .then_with(|| a.finding.start_line.cmp(&b.finding.start_line))
    });
}

fn group_func_items<'a>(
    findings: &[&'a Finding],
    renames: Option<&BTreeMap<String, String>>,
    cx: &ComplexityMap,
) -> BTreeMap<(String, String), Vec<FuncItem<'a>>> {
    let mut groups: BTreeMap<(String, String), Vec<FuncItem<'a>>> = BTreeMap::new();
    for &f in findings {
        let file = match renames {
            Some(r) => canon_path(&f.file, r).to_string(),
            None => f.file.clone(),
        };
        let sym = f.qualified_symbol.clone().unwrap_or_default();
        // Sibling callbacks differing only in `#n` share one group before exact-name matching.
        let group_sym = strip_anon_ordinals(&sym);
        // Reports without measured scores only tell those above the threshold.
        let (cx_cc, cx_cog) = cx.get(&complexity_key(f)).copied().unwrap_or((None, None));
        let (cc, cog) = (f.cc.or(cx_cc), f.cog.or(cx_cog));
        groups
            .entry((file.clone(), group_sym))
            .or_default()
            .push(FuncItem { finding: f, canon_file: file, symbol: sym, cc, cog });
    }
    groups
}

impl FuncItem<'_> {
    /// Both measured scores, or `None` when either is unknown.
    fn known_scores(&self) -> Option<(usize, usize)> {
        Some((self.cc?, self.cog?))
    }
}

fn emit_pair(
    kind: FindingKind,
    b: &Finding,
    h: &Finding,
    is_failing: IsFailing<'_>,
    failure_reason: FailureReason<'_>,
    out: &mut Vec<ComparedFinding>,
) {
    let status = match h.value.cmp(&b.value) {
        std::cmp::Ordering::Greater => FindingStatus::Worse,
        std::cmp::Ordering::Less => FindingStatus::Better,
        std::cmp::Ordering::Equal => resolve_unchanged_status(b, h),
    };
    let failing = is_failing(status, Some(b), Some(h));
    let reason = failing.then(|| failure_reason(Some(b), h)).flatten();
    out.push(make_func_compared(kind, status, failing, Some(b), Some(h), reason));
}

/// Move pairs with an equal key from the two sorted lists into `pairs`.
/// Items whose key is `None` stay.
fn take_equal<'a, K: Ord>(
    b_items: &mut Vec<FuncItem<'a>>,
    h_items: &mut Vec<FuncItem<'a>>,
    key: impl Fn(&FuncItem<'a>) -> Option<K>,
    pairs: &mut Vec<(FuncItem<'a>, FuncItem<'a>)>,
) {
    let mut h_by_key: BTreeMap<K, VecDeque<usize>> = BTreeMap::new();
    for (idx, item) in h_items.iter().enumerate() {
        if let Some(k) = key(item) {
            h_by_key.entry(k).or_default().push_back(idx);
        }
    }
    let mut h_slots: Vec<Option<FuncItem<'a>>> = h_items.drain(..).map(Some).collect();
    let mut b_rem = Vec::new();
    for b_item in b_items.drain(..) {
        let matched = key(&b_item)
            .and_then(|k| h_by_key.get_mut(&k)?.pop_front())
            .and_then(|idx| h_slots[idx].take());
        match matched {
            Some(h_item) => pairs.push((b_item, h_item)),
            None => b_rem.push(b_item),
        }
    }
    *b_items = b_rem;
    h_items.extend(h_slots.into_iter().flatten());
}

/// Pair the items of one key group and return the unmatched surplus of each side.
///
/// Identical `(value, (cc, cog))` pairs cancel first; an unknown score never
/// counts as equal, and equal `value` alone is never enough to cancel when
/// `(cc, cog)` differs or is unknown. For non-complexity findings (such as
/// function length) with no base surplus to release downstream, equal `(cc, cog)`
/// pairs next so swapped lengths report one worse and one better rather than
/// cancelling high-to-low. The rest pairs from high to low.
fn pair_in_place<'a>(
    kind: FindingKind,
    mut b_items: Vec<FuncItem<'a>>,
    mut h_items: Vec<FuncItem<'a>>,
    is_failing: IsFailing<'_>,
    failure_reason: FailureReason<'_>,
    out: &mut Vec<ComparedFinding>,
) -> (Vec<FuncItem<'a>>, Vec<FuncItem<'a>>) {
    sort_func_items(&mut b_items);
    sort_func_items(&mut h_items);

    let mut pairs = Vec::new();
    take_equal(
        &mut b_items,
        &mut h_items,
        |i| i.known_scores().map(|scores| (i.finding.value, scores)),
        &mut pairs,
    );
    if b_items.len() <= h_items.len()
        && !matches!(kind, FindingKind::ComplexFunction | FindingKind::CogComplexFunction)
    {
        take_equal(&mut b_items, &mut h_items, FuncItem::known_scores, &mut pairs);
    }

    let rest = b_items.len().min(h_items.len());
    let b_surplus = b_items.split_off(rest);
    let h_surplus = h_items.split_off(rest);
    pairs.extend(b_items.into_iter().zip(h_items));
    for (b_item, h_item) in &pairs {
        emit_pair(kind, b_item.finding, h_item.finding, is_failing, failure_reason, out);
    }
    (b_surplus, h_surplus)
}

/// Step 3: per bare symbol across other files, pair surplus left and arrived descending.
fn pair_moved_across_files<'a>(
    kind: FindingKind,
    mut left: Vec<FuncItem<'a>>,
    mut arrived: Vec<FuncItem<'a>>,
    is_failing: IsFailing<'_>,
    failure_reason: FailureReason<'_>,
    out: &mut Vec<ComparedFinding>,
) {
    sort_func_items(&mut left);
    sort_func_items(&mut arrived);
    let emit_intro = |out: &mut Vec<ComparedFinding>, h: &Finding| {
        let failing = is_failing(FindingStatus::Introduced, None, Some(h));
        let reason = failing.then(|| failure_reason(None, h)).flatten();
        out.push(make_func_compared(kind, FindingStatus::Introduced, failing, None, Some(h), reason));
    };

    let paired = left.len().min(arrived.len());
    for idx in 0..paired {
        let (b_item, h_item) = (&left[idx], &arrived[idx]);
        if b_item.finding.value >= h_item.finding.value {
            let failing = is_failing(FindingStatus::Moved, Some(b_item.finding), Some(h_item.finding));
            let reason = failing.then(|| failure_reason(Some(b_item.finding), h_item.finding)).flatten();
            out.push(make_func_compared(kind, FindingStatus::Moved, failing, Some(b_item.finding), Some(h_item.finding), reason));
        } else {
            emit_intro(out, h_item.finding);
            out.push(make_func_compared(kind, FindingStatus::Resolved, false, Some(b_item.finding), None, None));
        }
    }
    for h_item in &arrived[paired..] {
        emit_intro(out, h_item.finding);
    }
    for b_item in &left[paired..] {
        out.push(make_func_compared(kind, FindingStatus::Resolved, false, Some(b_item.finding), None, None));
    }
}

/// Pair a private `#name` method with a named `name` function that moved to
/// another file, leaving same-file `#name`/`name` pairs distinct.
fn pair_moved_private_across_files<'a>(
    kind: FindingKind,
    left: Vec<FuncItem<'a>>,
    arrived: Vec<FuncItem<'a>>,
    is_failing: IsFailing<'_>,
    failure_reason: FailureReason<'_>,
    out: &mut Vec<ComparedFinding>,
) {
    let mut left = left;
    let mut arrived = arrived;
    sort_func_items(&mut left);
    sort_func_items(&mut arrived);
    let emit_intro = |out: &mut Vec<ComparedFinding>, h: &Finding| {
        let failing = is_failing(FindingStatus::Introduced, None, Some(h));
        let reason = failing.then(|| failure_reason(None, h)).flatten();
        out.push(make_func_compared(kind, FindingStatus::Introduced, failing, None, Some(h), reason));
    };

    let mut used_arrived = vec![false; arrived.len()];
    for b_item in left {
        let Some(pos) = arrived.iter().enumerate().position(|(idx, h_item)| {
            !used_arrived[idx] && h_item.canon_file != b_item.canon_file
        }) else {
            out.push(make_func_compared(kind, FindingStatus::Resolved, false, Some(b_item.finding), None, None));
            continue;
        };
        used_arrived[pos] = true;
        let h_item = &arrived[pos];
        if b_item.finding.value >= h_item.finding.value {
            let failing = is_failing(FindingStatus::Moved, Some(b_item.finding), Some(h_item.finding));
            let reason = failing.then(|| failure_reason(Some(b_item.finding), h_item.finding)).flatten();
            out.push(make_func_compared(kind, FindingStatus::Moved, failing, Some(b_item.finding), Some(h_item.finding), reason));
        } else {
            emit_intro(out, h_item.finding);
            out.push(make_func_compared(kind, FindingStatus::Resolved, false, Some(b_item.finding), None, None));
        }
    }
    for (idx, h_item) in arrived.iter().enumerate() {
        if !used_arrived[idx] {
            emit_intro(out, h_item.finding);
        }
    }
}

/// Run `pair_in_place` on each key group, returning surplus grouped by `next_key`.
fn run_in_place_pass<'a, K: Ord + Clone>(
    kind: FindingKind,
    mut base_groups: BTreeMap<(String, String), Vec<FuncItem<'a>>>,
    mut head_groups: BTreeMap<(String, String), Vec<FuncItem<'a>>>,
    is_failing: IsFailing<'_>,
    failure_reason: FailureReason<'_>,
    next_key: impl Fn(&str, &FuncItem<'a>) -> K,
    out: &mut Vec<ComparedFinding>,
) -> (BTreeMap<K, Vec<FuncItem<'a>>>, BTreeMap<K, Vec<FuncItem<'a>>>) {
    let all_keys: BTreeSet<(String, String)> = base_groups
        .keys()
        .chain(head_groups.keys())
        .cloned()
        .collect();
    let mut base_next: BTreeMap<K, Vec<FuncItem<'a>>> = BTreeMap::new();
    let mut head_next: BTreeMap<K, Vec<FuncItem<'a>>> = BTreeMap::new();

    for key in all_keys {
        let canon_file = key.0.clone();
        let b_items = base_groups.remove(&key).unwrap_or_default();
        let h_items = head_groups.remove(&key).unwrap_or_default();
        let (b_surplus, h_surplus) = pair_in_place(kind, b_items, h_items, is_failing, failure_reason, out);
        for item in b_surplus {
            base_next.entry(next_key(&canon_file, &item)).or_default().push(item);
        }
        for item in h_surplus {
            head_next.entry(next_key(&canon_file, &item)).or_default().push(item);
        }
    }
    (base_next, head_next)
}

pub(super) fn compare_function_group(
    kind: FindingKind,
    base: &[&Finding],
    head: &[&Finding],
    ctx: &FuncContext<'_>,
    is_failing: impl Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool,
    failure_reason: impl Fn(Option<&Finding>, &Finding) -> Option<String>,
    out: &mut Vec<ComparedFinding>,
) {
    // Step 1: same canonical file and same qualified name (ignoring `#n` callback ordinals).
    let base_by_qual = group_func_items(base, Some(ctx.renames), ctx.base_cx);
    let head_by_qual = group_func_items(head, None, ctx.head_cx);
    let (base_by_file_bare, head_by_file_bare) = run_in_place_pass(
        kind,
        base_by_qual,
        head_by_qual,
        &is_failing,
        &failure_reason,
        |canon_file, item| (canon_file.to_string(), bare_symbol(&item.symbol)),
        out,
    );

    // Step 2: for what is left, same canonical file and same bare name (e.g. enclosing class rename
    // or renumbered anonymous callback `Main > useEffect#2`).
    let (mut left_by_bare, mut arrived_by_bare) = run_in_place_pass(
        kind,
        base_by_file_bare,
        head_by_file_bare,
        &is_failing,
        &failure_reason,
        |_canon_file, item| bare_symbol(&item.symbol),
        out,
    );

    // Step 3: only then, functions that left another file with the same bare name.
    // Single-sided bare names are held for step 4 so a private `#name` can still
    // match a named `name` across files.
    let all_bare: BTreeSet<String> = left_by_bare
        .keys()
        .chain(arrived_by_bare.keys())
        .cloned()
        .collect();
    let mut deferred_left: BTreeMap<String, Vec<FuncItem<'_>>> = BTreeMap::new();
    let mut deferred_arrived: BTreeMap<String, Vec<FuncItem<'_>>> = BTreeMap::new();
    for bare in all_bare {
        let left = left_by_bare.remove(&bare).unwrap_or_default();
        let arrived = arrived_by_bare.remove(&bare).unwrap_or_default();
        if !left.is_empty() && !arrived.is_empty() {
            pair_moved_across_files(kind, left, arrived, &is_failing, &failure_reason, out);
        } else {
            let key = bare.strip_prefix('#').unwrap_or(&bare).to_string();
            if !left.is_empty() {
                deferred_left.entry(key.clone()).or_default().extend(left);
            }
            if !arrived.is_empty() {
                deferred_arrived.entry(key).or_default().extend(arrived);
            }
        }
    }

    // Step 4: a private `#name` moved to or from a named `name` in another file.
    // Only different files pair so `#x` and public `x` in one file stay distinct.
    let all_move_keys: BTreeSet<String> = deferred_left
        .keys()
        .chain(deferred_arrived.keys())
        .cloned()
        .collect();
    for key in all_move_keys {
        let left = deferred_left.remove(&key).unwrap_or_default();
        let arrived = deferred_arrived.remove(&key).unwrap_or_default();
        pair_moved_private_across_files(kind, left, arrived, &is_failing, &failure_reason, out);
    }
}

fn resolve_unchanged_status(base: &Finding, head: &Finding) -> FindingStatus {
    if let (Some(br), Some(hr)) = (&base.rule_violation, &head.rule_violation) {
        if br.severity == Severity::Warning && hr.severity == Severity::Error {
            return FindingStatus::Worse;
        }
        if br.severity == Severity::Error && hr.severity == Severity::Warning {
            return FindingStatus::Better;
        }
    }
    FindingStatus::Unchanged
}

fn make_func_compared(
    kind: FindingKind,
    status: FindingStatus,
    failing: bool,
    base: Option<&Finding>,
    head: Option<&Finding>,
    reason: Option<String>,
) -> ComparedFinding {
    match (base, head) {
        (Some(b), Some(h)) => ComparedFinding {
            kind,
            status,
            failing,
            file: h.file.clone(),
            base_file: (b.file != h.file).then(|| b.file.clone()),
            qualified_symbol: h.qualified_symbol.clone(),
            base_symbol: (b.qualified_symbol != h.qualified_symbol)
                .then(|| b.qualified_symbol.clone())
                .flatten(),
            start_line: h.start_line,
            end_line: h.end_line,
            base_value: Some(b.value),
            head_value: Some(h.value),
            threshold: h.threshold,
            cycle: None,
            new_cycle_edges: Vec::new(),
            accepted: None,
            rule_violation: h.rule_violation.clone(),
            reason,
        },
        (None, Some(h)) => ComparedFinding {
            kind,
            status,
            failing,
            file: h.file.clone(),
            base_file: None,
            qualified_symbol: h.qualified_symbol.clone(),
            base_symbol: None,
            start_line: h.start_line,
            end_line: h.end_line,
            base_value: None,
            head_value: Some(h.value),
            threshold: h.threshold,
            cycle: None,
            new_cycle_edges: Vec::new(),
            accepted: None,
            rule_violation: h.rule_violation.clone(),
            reason,
        },
        (Some(b), None) => ComparedFinding {
            kind,
            status,
            failing,
            file: b.file.clone(),
            base_file: None,
            qualified_symbol: b.qualified_symbol.clone(),
            base_symbol: None,
            start_line: b.start_line,
            end_line: b.end_line,
            base_value: Some(b.value),
            head_value: None,
            threshold: b.threshold,
            cycle: None,
            new_cycle_edges: Vec::new(),
            accepted: None,
            rule_violation: b.rule_violation.clone(),
            reason,
        },
        (None, None) => unreachable!("at least one side must be present"),
    }
}
