//! Pure comparison of two complete Sentrux JSON reports (`compare-reports`).
//!
//! Takes two reports with complete `findings`, validates compatibility
//! (`schema_version`, `analyzer_commit`, `excludes`, and optional `coverage`),
//! applies an optional git rename map, and classifies every finding into
//! `introduced`, `worse`, `better`, `moved`, `resolved`, or `unchanged`.
//!
//! Failure criteria:
//! - A new (`introduced`) or worse (`worse`) `complex_function`
//! - A new (`introduced`) import `cycle`
//! - A new edge inside an existing cycle group (`cycle` with `worse` / non-empty `new_cycle_edges`)
//! - A new (`introduced`) `god_file`
//! - A new (`introduced`, or severity upgraded warning -> error) error-severity `rule_violation`
//!
//! Everything else is reported without failing the comparison.

use super::advisor::{AdviceReport, AdviceSummary, Finding, FindingKind, RuleViolationDetail};
use super::cycles::{CycleDetail, CycleEdge};
use super::rules::Severity;
use crate::analysis::scanner::common::{canonicalize_excludes, ScanCoverage};
use crate::REPORT_SCHEMA_VERSION;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Serializable input report accepted by `sentrux compare-reports`.
/// Matches the JSON shape emitted by `sentrux debt --format json` and
/// `sentrux diagnostics --format json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparableReport {
    pub schema_version: u32,
    pub analyzer_commit: String,
    pub excludes: Vec<String>,
    pub summary: AdviceSummary,
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub coverage: Option<ScanCoverage>,
}

impl ComparableReport {
    /// Construct a `ComparableReport` directly from an in-memory `AdviceReport` and `ScanCoverage`.
    pub fn from_advice(report: AdviceReport, coverage: Option<ScanCoverage>) -> Self {
        Self {
            schema_version: report.schema_version,
            analyzer_commit: report.analyzer_commit,
            excludes: report.excludes,
            summary: report.summary,
            findings: report.findings,
            coverage,
        }
    }
}

/// Error returned when two reports cannot be compared (CLI exit code 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareError {
    SchemaVersionMismatch { base: u32, head: u32 },
    UnsupportedSchemaVersion { version: u32, supported: u32 },
    AnalyzerCommitMismatch { base: String, head: String },
    ExcludeListMismatch { base: Vec<String>, head: Vec<String> },
    IncompleteCoverage { side: String, detail: String },
    InvalidRenames(String),
    InvalidReport { side: String, detail: String },
}

impl fmt::Display for CompareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CompareError::SchemaVersionMismatch { base, head } => write!(
                f,
                "cannot compare reports with different schema versions (base={base}, head={head})"
            ),
            CompareError::UnsupportedSchemaVersion { version, supported } => write!(
                f,
                "unsupported report schema version {version} (expected {supported})"
            ),
            CompareError::AnalyzerCommitMismatch { base, head } => write!(
                f,
                "cannot compare reports built from different analyzer commits (base={base}, head={head})"
            ),
            CompareError::ExcludeListMismatch { base, head } => write!(
                f,
                "cannot compare reports with different exclude lists (base={base:?}, head={head:?})"
            ),
            CompareError::IncompleteCoverage { side, detail } => {
                write!(f, "incomplete scan coverage on {side}: {detail}")
            }
            CompareError::InvalidRenames(msg) => write!(f, "invalid rename map: {msg}"),
            CompareError::InvalidReport { side, detail } => {
                write!(f, "invalid {side} report: {detail}")
            }
        }
    }
}

impl std::error::Error for CompareError {}

/// Classification of a single finding across base and head reports.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum FindingStatus {
    Introduced,
    Worse,
    Better,
    Moved,
    Resolved,
    Unchanged,
}

impl FindingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingStatus::Introduced => "introduced",
            FindingStatus::Worse => "worse",
            FindingStatus::Better => "better",
            FindingStatus::Moved => "moved",
            FindingStatus::Resolved => "resolved",
            FindingStatus::Unchanged => "unchanged",
        }
    }
}

/// Record of a generated tsconfig copied from the working tree into a temporary commit copy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct CopiedTsConfig {
    pub side: String,
    pub path: String,
}

/// Counts of findings by comparison status.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompareStatusCounts {
    pub introduced: usize,
    pub worse: usize,
    pub better: usize,
    pub moved: usize,
    pub resolved: usize,
    pub unchanged: usize,
}

/// One classified finding in a comparison report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComparedFinding {
    pub kind: FindingKind,
    pub status: FindingStatus,
    pub failing: bool,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_value: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_value: Option<usize>,
    pub threshold: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle: Option<CycleDetail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_cycle_edges: Vec<CycleEdge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_violation: Option<RuleViolationDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Complete comparison result returned by `compare_reports` and `sentrux compare`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub schema_version: u32,
    pub analyzer_commit: String,
    pub excludes: Vec<String>,
    pub passed: bool,
    pub base_label: String,
    pub head_label: String,
    pub base_summary: AdviceSummary,
    pub head_summary: AdviceSummary,
    pub counts: CompareStatusCounts,
    pub failure_count: usize,
    pub failures: Vec<ComparedFinding>,
    pub findings: Vec<ComparedFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub working_tree_tsconfigs: Vec<CopiedTsConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

/// Normalize a repo-relative path to forward slashes with no leading `./`.
fn normalize_rel_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    s
}

/// Parse a rename map file supporting either:
/// - `git diff -M --name-status` text lines (`R100\told/path\tnew/path`), or
/// - a JSON object `{ "old/path": "new/path" }`.
pub fn parse_renames_text(text: &str) -> Result<BTreeMap<String, String>, CompareError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(BTreeMap::new());
    }
    if trimmed.starts_with('{') {
        let raw: BTreeMap<String, String> = serde_json::from_str(trimmed)
            .map_err(|e| CompareError::InvalidRenames(format!("invalid JSON rename map: {e}")))?;
        let mut normalized = BTreeMap::new();
        for (old, new) in raw {
            normalized.insert(normalize_rel_path(&old), normalize_rel_path(&new));
        }
        return Ok(normalized);
    }

    let mut renames = BTreeMap::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts[0].starts_with('R') {
            if parts.len() != 3 || parts[1].is_empty() || parts[2].is_empty() {
                return Err(CompareError::InvalidRenames(format!(
                    "line {}: malformed git rename line {:?}",
                    idx + 1,
                    raw_line
                )));
            }
            renames.insert(normalize_rel_path(parts[1]), normalize_rel_path(parts[2]));
        }
    }
    Ok(renames)
}

fn canon_path<'a>(path: &'a str, renames: &'a BTreeMap<String, String>) -> &'a str {
    renames.get(path).map(String::as_str).unwrap_or(path)
}

fn bare_symbol(qualified: &str) -> &str {
    qualified.rsplit("::").next().unwrap_or(qualified)
}

/// Pure function comparing two complete reports with an optional rename map.
pub fn compare_reports(
    base: &ComparableReport,
    head: &ComparableReport,
    renames: &BTreeMap<String, String>,
    base_label: &str,
    head_label: &str,
) -> Result<CompareReport, CompareError> {
    validate_compatibility(base, head, base_label, head_label)?;

    let mut findings = Vec::new();

    // 1. Cycles (new cycle or new edge inside an existing cycle group fails)
    compare_cycles(
        &filter_findings(&base.findings, FindingKind::Cycle),
        &filter_findings(&head.findings, FindingKind::Cycle),
        renames,
        &mut findings,
    );

    // 2. File findings (new god file fails; hotspots and large files are advisory)
    for (kind, fail_on_introduced) in [
        (FindingKind::GodFile, true),
        (FindingKind::Hotspot, false),
        (FindingKind::LargeFile, false),
    ] {
        compare_file_findings(
            kind,
            fail_on_introduced,
            &filter_findings(&base.findings, kind),
            &filter_findings(&head.findings, kind),
            renames,
            &mut findings,
        );
    }

    // 3. Function findings (3-step matching; new or worse complex function fails)
    for (kind, fail_on_new_or_worse) in [
        (FindingKind::ComplexFunction, true),
        (FindingKind::LongFunction, false),
        (FindingKind::CogComplexFunction, false),
        (FindingKind::HighParamFunction, false),
    ] {
        compare_function_findings(
            kind,
            fail_on_new_or_worse,
            &filter_findings(&base.findings, kind),
            &filter_findings(&head.findings, kind),
            renames,
            &mut findings,
        );
    }

    // 4. rules.toml violations (new error-severity violation fails)
    compare_rule_violations(
        &filter_findings(&base.findings, FindingKind::RuleViolation),
        &filter_findings(&head.findings, FindingKind::RuleViolation),
        renames,
        &mut findings,
    );

    sort_compared_findings(&mut findings);

    let mut counts = CompareStatusCounts::default();
    let mut failures = Vec::new();
    for item in &findings {
        match item.status {
            FindingStatus::Introduced => counts.introduced += 1,
            FindingStatus::Worse => counts.worse += 1,
            FindingStatus::Better => counts.better += 1,
            FindingStatus::Moved => counts.moved += 1,
            FindingStatus::Resolved => counts.resolved += 1,
            FindingStatus::Unchanged => counts.unchanged += 1,
        }
        if item.failing {
            failures.push(item.clone());
        }
    }

    let excludes = canonicalize_excludes(head.excludes.clone());
    Ok(CompareReport {
        schema_version: head.schema_version,
        analyzer_commit: head.analyzer_commit.clone(),
        excludes,
        passed: failures.is_empty(),
        base_label: base_label.to_string(),
        head_label: head_label.to_string(),
        base_summary: base.summary.clone(),
        head_summary: head.summary.clone(),
        counts,
        failure_count: failures.len(),
        failures,
        findings,
        working_tree_tsconfigs: Vec::new(),
        notices: Vec::new(),
    })
}

fn validate_compatibility(
    base: &ComparableReport,
    head: &ComparableReport,
    base_label: &str,
    head_label: &str,
) -> Result<(), CompareError> {
    if base.schema_version != head.schema_version {
        return Err(CompareError::SchemaVersionMismatch {
            base: base.schema_version,
            head: head.schema_version,
        });
    }
    if base.schema_version != REPORT_SCHEMA_VERSION {
        return Err(CompareError::UnsupportedSchemaVersion {
            version: base.schema_version,
            supported: REPORT_SCHEMA_VERSION,
        });
    }
    if base.analyzer_commit != head.analyzer_commit {
        return Err(CompareError::AnalyzerCommitMismatch {
            base: base.analyzer_commit.clone(),
            head: head.analyzer_commit.clone(),
        });
    }
    let base_excludes = canonicalize_excludes(base.excludes.clone());
    let head_excludes = canonicalize_excludes(head.excludes.clone());
    if base_excludes != head_excludes {
        return Err(CompareError::ExcludeListMismatch {
            base: base_excludes,
            head: head_excludes,
        });
    }
    if let Some(ref cov) = base.coverage {
        if let Err(err) = cov.validate_gate(base_label) {
            return Err(CompareError::IncompleteCoverage {
                side: base_label.to_string(),
                detail: err.to_string(),
            });
        }
    }
    if let Some(ref cov) = head.coverage {
        if let Err(err) = cov.validate_gate(head_label) {
            return Err(CompareError::IncompleteCoverage {
                side: head_label.to_string(),
                detail: err.to_string(),
            });
        }
    }
    Ok(())
}

fn filter_findings(findings: &[Finding], kind: FindingKind) -> Vec<&Finding> {
    findings.iter().filter(|f| f.kind == kind).collect()
}

// ── File findings (GodFile, Hotspot, LargeFile) ──

fn compare_file_findings(
    kind: FindingKind,
    fail_on_introduced: bool,
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    let mut base_by_canon: BTreeMap<String, &Finding> = BTreeMap::new();
    for f in base {
        let canon = canon_path(&f.file, renames).to_string();
        base_by_canon
            .entry(canon)
            .and_modify(|existing| {
                if f.value > existing.value {
                    *existing = *f;
                }
            })
            .or_insert(*f);
    }

    let mut head_by_file: BTreeMap<String, &Finding> = BTreeMap::new();
    for f in head {
        head_by_file
            .entry(f.file.clone())
            .and_modify(|existing| {
                if f.value > existing.value {
                    *existing = *f;
                }
            })
            .or_insert(*f);
    }

    let all_keys: BTreeSet<String> = base_by_canon
        .keys()
        .chain(head_by_file.keys())
        .cloned()
        .collect();

    for key in all_keys {
        match (base_by_canon.get(&key), head_by_file.get(&key)) {
            (None, Some(h)) => {
                out.push(ComparedFinding {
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
                    rule_violation: None,
                    reason: fail_on_introduced.then(|| format!("new god file (fan-out={})", h.value)),
                });
            }
            (Some(b), None) => {
                out.push(ComparedFinding {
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
                    rule_violation: None,
                    reason: None,
                });
            }
            (Some(b), Some(h)) => {
                let status = if h.value == b.value {
                    FindingStatus::Unchanged
                } else if h.value > b.value {
                    FindingStatus::Worse
                } else {
                    FindingStatus::Better
                };
                out.push(ComparedFinding {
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
                    rule_violation: None,
                    reason: None,
                });
            }
            (None, None) => {}
        }
    }
}

// ── Function findings (exact 3-step algorithm matching sentrux-compare.py) ──

#[derive(Clone)]
struct FuncItem<'a> {
    finding: &'a Finding,
    symbol: String,
}

fn compare_function_findings(
    kind: FindingKind,
    fail_on_new_or_worse: bool,
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    compare_function_group(
        kind,
        base,
        head,
        renames,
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

fn compare_function_group(
    kind: FindingKind,
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    is_failing: impl Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool,
    failure_reason: impl Fn(Option<&Finding>, &Finding) -> Option<String>,
    out: &mut Vec<ComparedFinding>,
) {
    // Group by (canon_file, qualified_symbol) for Steps 1 and 2.
    let mut base_groups: BTreeMap<(String, String), Vec<FuncItem<'_>>> = BTreeMap::new();
    for f in base {
        let canon = canon_path(&f.file, renames).to_string();
        let sym = f.qualified_symbol.clone().unwrap_or_default();
        base_groups.entry((canon, sym.clone())).or_default().push(FuncItem {
            finding: *f,
            symbol: sym,
        });
    }

    let mut head_groups: BTreeMap<(String, String), Vec<FuncItem<'_>>> = BTreeMap::new();
    for f in head {
        let sym = f.qualified_symbol.clone().unwrap_or_default();
        head_groups
            .entry((f.file.clone(), sym.clone()))
            .or_default()
            .push(FuncItem {
                finding: *f,
                symbol: sym,
            });
    }

    let all_keys: BTreeSet<(String, String)> = base_groups
        .keys()
        .chain(head_groups.keys())
        .cloned()
        .collect();

    let mut left_by_bare: BTreeMap<String, Vec<FuncItem<'_>>> = BTreeMap::new();
    let mut arrived_by_bare: BTreeMap<String, Vec<FuncItem<'_>>> = BTreeMap::new();

    for key in all_keys {
        let mut b_items = base_groups.remove(&key).unwrap_or_default();
        let mut h_items = head_groups.remove(&key).unwrap_or_default();

        // Deterministic sort before Step 1
        b_items.sort_by(|a, b| {
            b.finding
                .value
                .cmp(&a.finding.value)
                .then_with(|| a.finding.file.cmp(&b.finding.file))
                .then_with(|| a.finding.start_line.cmp(&b.finding.start_line))
        });
        h_items.sort_by(|a, b| {
            b.finding
                .value
                .cmp(&a.finding.value)
                .then_with(|| a.finding.start_line.cmp(&b.finding.start_line))
        });

        // Step 1: cancel equal values in place (multiset intersection).
        let mut h_by_val: BTreeMap<usize, Vec<FuncItem<'_>>> = BTreeMap::new();
        for item in h_items {
            h_by_val.entry(item.finding.value).or_default().push(item);
        }

        let mut b_rem = Vec::new();
        for b_item in b_items {
            let matched_h = h_by_val
                .get_mut(&b_item.finding.value)
                .and_then(|v| if v.is_empty() { None } else { Some(v.remove(0)) });
            if let Some(h_item) = matched_h {
                let status = resolve_unchanged_status(b_item.finding, h_item.finding);
                let failing = is_failing(status, Some(b_item.finding), Some(h_item.finding));
                out.push(make_func_compared(
                    kind,
                    status,
                    failing,
                    Some(b_item.finding),
                    Some(h_item.finding),
                    if failing { failure_reason(Some(b_item.finding), h_item.finding) } else { None },
                ));
            } else {
                b_rem.push(b_item);
            }
        }

        let mut h_rem: Vec<FuncItem<'_>> = Vec::new();
        for (_, mut items) in h_by_val.into_iter().rev() {
            h_rem.append(&mut items);
        }

        // Step 2: pair remaining items in place, descending by value.
        b_rem.sort_by(|a, b| {
            b.finding
                .value
                .cmp(&a.finding.value)
                .then_with(|| a.finding.file.cmp(&b.finding.file))
                .then_with(|| a.finding.start_line.cmp(&b.finding.start_line))
        });
        h_rem.sort_by(|a, b| {
            b.finding
                .value
                .cmp(&a.finding.value)
                .then_with(|| a.finding.start_line.cmp(&b.finding.start_line))
        });

        let paired = b_rem.len().min(h_rem.len());
        for idx in 0..paired {
            let b_item = &b_rem[idx];
            let h_item = &h_rem[idx];
            let status = if h_item.finding.value > b_item.finding.value {
                FindingStatus::Worse
            } else {
                FindingStatus::Better
            };
            let failing = is_failing(status, Some(b_item.finding), Some(h_item.finding));
            out.push(make_func_compared(
                kind,
                status,
                failing,
                Some(b_item.finding),
                Some(h_item.finding),
                if failing { failure_reason(Some(b_item.finding), h_item.finding) } else { None },
            ));
        }

        for b_item in b_rem.into_iter().skip(paired) {
            let bare = bare_symbol(&b_item.symbol).to_string();
            left_by_bare.entry(bare).or_default().push(b_item);
        }
        for h_item in h_rem.into_iter().skip(paired) {
            let bare = bare_symbol(&h_item.symbol).to_string();
            arrived_by_bare.entry(bare).or_default().push(h_item);
        }
    }

    // Step 3: per bare symbol across all files, pair surplus left and arrived descending.
    let all_bare: BTreeSet<String> = left_by_bare
        .keys()
        .chain(arrived_by_bare.keys())
        .cloned()
        .collect();

    for bare in all_bare {
        let mut left = left_by_bare.remove(&bare).unwrap_or_default();
        let mut arrived = arrived_by_bare.remove(&bare).unwrap_or_default();

        left.sort_by(|a, b| {
            b.finding
                .value
                .cmp(&a.finding.value)
                .then_with(|| a.finding.file.cmp(&b.finding.file))
                .then_with(|| a.symbol.cmp(&b.symbol))
                .then_with(|| a.finding.start_line.cmp(&b.finding.start_line))
        });
        arrived.sort_by(|a, b| {
            b.finding
                .value
                .cmp(&a.finding.value)
                .then_with(|| a.finding.file.cmp(&b.finding.file))
                .then_with(|| a.symbol.cmp(&b.symbol))
                .then_with(|| a.finding.start_line.cmp(&b.finding.start_line))
        });

        let paired = left.len().min(arrived.len());
        for idx in 0..paired {
            let b_item = &left[idx];
            let h_item = &arrived[idx];
            if b_item.finding.value >= h_item.finding.value {
                let status = FindingStatus::Moved;
                let failing = is_failing(status, Some(b_item.finding), Some(h_item.finding));
                out.push(make_func_compared(
                    kind,
                    status,
                    failing,
                    Some(b_item.finding),
                    Some(h_item.finding),
                    if failing { failure_reason(Some(b_item.finding), h_item.finding) } else { None },
                ));
            } else {
                // Left value too low to cover arrived value: arrived is introduced, left is resolved.
                let failing = is_failing(FindingStatus::Introduced, None, Some(h_item.finding));
                out.push(make_func_compared(
                    kind,
                    FindingStatus::Introduced,
                    failing,
                    None,
                    Some(h_item.finding),
                    if failing { failure_reason(None, h_item.finding) } else { None },
                ));
                out.push(make_func_compared(
                    kind,
                    FindingStatus::Resolved,
                    false,
                    Some(b_item.finding),
                    None,
                    None,
                ));
            }
        }

        for h_item in arrived.into_iter().skip(paired) {
            let failing = is_failing(FindingStatus::Introduced, None, Some(h_item.finding));
            out.push(make_func_compared(
                kind,
                FindingStatus::Introduced,
                failing,
                None,
                Some(h_item.finding),
                if failing { failure_reason(None, h_item.finding) } else { None },
            ));
        }
        for b_item in left.into_iter().skip(paired) {
            out.push(make_func_compared(
                kind,
                FindingStatus::Resolved,
                false,
                Some(b_item.finding),
                None,
                None,
            ));
        }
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
            rule_violation: b.rule_violation.clone(),
            reason,
        },
        (None, None) => unreachable!("at least one side must be present"),
    }
}

// ── Cycle findings (SCC membership + internal edges) ──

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

fn compare_cycles(
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    let empty_renames = BTreeMap::new();
    let base_cycles: Vec<CanonCycle<'_>> = base
        .iter()
        .map(|f| canonicalize_cycle(f, renames))
        .collect();
    let head_cycles: Vec<CanonCycle<'_>> = head
        .iter()
        .map(|f| canonicalize_cycle(f, &empty_renames))
        .collect();

    let mut base_matched = vec![false; base_cycles.len()];

    for hc in &head_cycles {
        let mut overlapping_indices = Vec::new();
        for (bi, bc) in base_cycles.iter().enumerate() {
            if !bc.members.is_disjoint(&hc.members) {
                overlapping_indices.push(bi);
                base_matched[bi] = true;
            }
        }

        if overlapping_indices.is_empty() {
            let new_edges: Vec<CycleEdge> = hc.edges.iter().cloned().collect();
            let path_desc = hc
                .finding
                .cycle
                .as_ref()
                .map(|c| c.path.join(" -> "))
                .unwrap_or_else(|| hc.finding.file.clone());
            out.push(ComparedFinding {
                kind: FindingKind::Cycle,
                status: FindingStatus::Introduced,
                failing: true,
                file: hc.finding.file.clone(),
                base_file: None,
                qualified_symbol: None,
                base_symbol: None,
                start_line: None,
                end_line: None,
                base_value: None,
                head_value: Some(hc.members.len()),
                threshold: 0,
                cycle: hc.finding.cycle.clone(),
                new_cycle_edges: new_edges,
                rule_violation: None,
                reason: Some(format!("new import cycle: {path_desc}")),
            });
            continue;
        }

        let mut base_union_edges: BTreeSet<&CycleEdge> = BTreeSet::new();
        let mut base_member_count = 0usize;
        for &bi in &overlapping_indices {
            base_member_count += base_cycles[bi].members.len();
            for e in &base_cycles[bi].edges {
                base_union_edges.insert(e);
            }
        }

        let new_edges: Vec<CycleEdge> = hc
            .edges
            .iter()
            .filter(|e| !base_union_edges.contains(e))
            .cloned()
            .collect();

        if !new_edges.is_empty() {
            let edge_desc: Vec<String> = new_edges
                .iter()
                .map(|e| format!("{} -> {}", e.from, e.to))
                .collect();
            out.push(ComparedFinding {
                kind: FindingKind::Cycle,
                status: FindingStatus::Worse,
                failing: true,
                file: hc.finding.file.clone(),
                base_file: None,
                qualified_symbol: None,
                base_symbol: None,
                start_line: None,
                end_line: None,
                base_value: Some(base_member_count),
                head_value: Some(hc.members.len()),
                threshold: 0,
                cycle: hc.finding.cycle.clone(),
                new_cycle_edges: new_edges,
                rule_violation: None,
                reason: Some(format!(
                    "new edge(s) inside existing cycle group: {}",
                    edge_desc.join(", ")
                )),
            });
        } else if overlapping_indices.len() == 1
            && base_cycles[overlapping_indices[0]].members == hc.members
            && base_cycles[overlapping_indices[0]].edges == hc.edges
        {
            let bc = &base_cycles[overlapping_indices[0]];
            out.push(ComparedFinding {
                kind: FindingKind::Cycle,
                status: FindingStatus::Unchanged,
                failing: false,
                file: hc.finding.file.clone(),
                base_file: (bc.finding.file != hc.finding.file).then(|| bc.finding.file.clone()),
                qualified_symbol: None,
                base_symbol: None,
                start_line: None,
                end_line: None,
                base_value: Some(bc.members.len()),
                head_value: Some(hc.members.len()),
                threshold: 0,
                cycle: hc.finding.cycle.clone(),
                new_cycle_edges: Vec::new(),
                rule_violation: None,
                reason: None,
            });
        } else {
            out.push(ComparedFinding {
                kind: FindingKind::Cycle,
                status: FindingStatus::Better,
                failing: false,
                file: hc.finding.file.clone(),
                base_file: None,
                qualified_symbol: None,
                base_symbol: None,
                start_line: None,
                end_line: None,
                base_value: Some(base_member_count),
                head_value: Some(hc.members.len()),
                threshold: 0,
                cycle: hc.finding.cycle.clone(),
                new_cycle_edges: Vec::new(),
                rule_violation: None,
                reason: None,
            });
        }
    }

    for (bi, bc) in base_cycles.iter().enumerate() {
        if !base_matched[bi] {
            out.push(ComparedFinding {
                kind: FindingKind::Cycle,
                status: FindingStatus::Resolved,
                failing: false,
                file: bc.finding.file.clone(),
                base_file: None,
                qualified_symbol: None,
                base_symbol: None,
                start_line: None,
                end_line: None,
                base_value: Some(bc.members.len()),
                head_value: None,
                threshold: 0,
                cycle: bc.finding.cycle.clone(),
                new_cycle_edges: Vec::new(),
                rule_violation: None,
                reason: None,
            });
        }
    }
}

// ── rules.toml violation findings ──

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

fn compare_rule_violations(
    base: &[&Finding],
    head: &[&Finding],
    renames: &BTreeMap<String, String>,
    out: &mut Vec<ComparedFinding>,
) {
    let mut base_edges = Vec::new();
    let mut head_edges = Vec::new();
    let mut base_funcs: BTreeMap<String, Vec<&Finding>> = BTreeMap::new();
    let mut head_funcs: BTreeMap<String, Vec<&Finding>> = BTreeMap::new();
    let mut base_files = Vec::new();
    let mut head_files = Vec::new();
    let mut base_repo = Vec::new();
    let mut head_repo = Vec::new();

    for &f in base {
        match rule_shape(f) {
            RuleShape::Edge => base_edges.push(f),
            RuleShape::Function => base_funcs.entry(rule_name(f).to_string()).or_default().push(f),
            RuleShape::File => base_files.push(f),
            RuleShape::Repo => base_repo.push(f),
        }
    }
    for &f in head {
        match rule_shape(f) {
            RuleShape::Edge => head_edges.push(f),
            RuleShape::Function => head_funcs.entry(rule_name(f).to_string()).or_default().push(f),
            RuleShape::File => head_files.push(f),
            RuleShape::Repo => head_repo.push(f),
        }
    }

    // 1. Edge rules (boundary, layer_direction)
    compare_keyed_rule_violations(
        &base_edges,
        &head_edges,
        |f, r| {
            let rv = f.rule_violation.as_ref();
            let target = rv
                .and_then(|d| d.target_file.as_deref())
                .map(|t| canon_path(t, r).to_string())
                .unwrap_or_default();
            let reason = rv.and_then(|d| d.reason.clone()).unwrap_or_default();
            (
                rule_name(f).to_string(),
                canon_path(&f.file, r).to_string(),
                target,
                reason,
            )
        },
        renames,
        false,
        out,
    );

    // 2. Per-function rules (max_cc, max_cog, max_fn_lines, language.*.max_*)
    let func_rules: BTreeSet<String> = base_funcs
        .keys()
        .chain(head_funcs.keys())
        .cloned()
        .collect();
    for rule in func_rules {
        let bf = base_funcs.remove(&rule).unwrap_or_default();
        let hf = head_funcs.remove(&rule).unwrap_or_default();
        compare_function_group(
            FindingKind::RuleViolation,
            &bf,
            &hf,
            renames,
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

    // 3. Per-file rules (max_file_lines, no_god_files, language.*.*)
    compare_keyed_rule_violations(
        &base_files,
        &head_files,
        |f, r| {
            (
                rule_name(f).to_string(),
                canon_path(&f.file, r).to_string(),
                String::new(),
                String::new(),
            )
        },
        renames,
        true,
        out,
    );

    // 4. Repo-wide scalar rules (min_*, max_coupling_score, max_cycles, max_upward_violations)
    compare_keyed_rule_violations(
        &base_repo,
        &head_repo,
        |f, _| {
            (
                rule_name(f).to_string(),
                String::new(),
                String::new(),
                String::new(),
            )
        },
        renames,
        true,
        out,
    );
}

type RuleKey = (String, String, String, String);

fn compare_keyed_rule_violations(
    base: &[&Finding],
    head: &[&Finding],
    key_fn: impl Fn(&Finding, &BTreeMap<String, String>) -> RuleKey,
    renames: &BTreeMap<String, String>,
    compare_values: bool,
    out: &mut Vec<ComparedFinding>,
) {
    let empty_renames = BTreeMap::new();
    let mut base_map: BTreeMap<RuleKey, &Finding> = BTreeMap::new();
    for &f in base {
        base_map.insert(key_fn(f, renames), f);
    }
    let mut head_map: BTreeMap<RuleKey, &Finding> = BTreeMap::new();
    for &f in head {
        head_map.insert(key_fn(f, &empty_renames), f);
    }

    let all_keys: BTreeSet<RuleKey> = base_map.keys().chain(head_map.keys()).cloned().collect();
    for key in all_keys {
        match (base_map.get(&key), head_map.get(&key)) {
            (None, Some(&h)) => {
                let failing = rule_severity(h) == Severity::Error;
                let reason = h.rule_violation.as_ref().map(|rv| {
                    if failing {
                        format!("new rules.toml violation [{}]: {}", rv.rule, rv.message)
                    } else {
                        format!("new rules.toml warning [{}]: {}", rv.rule, rv.message)
                    }
                });
                out.push(ComparedFinding {
                    kind: FindingKind::RuleViolation,
                    status: FindingStatus::Introduced,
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
                    rule_violation: h.rule_violation.clone(),
                    reason,
                });
            }
            (Some(&b), None) => {
                out.push(ComparedFinding {
                    kind: FindingKind::RuleViolation,
                    status: FindingStatus::Resolved,
                    failing: false,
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
                    rule_violation: b.rule_violation.clone(),
                    reason: None,
                });
            }
            (Some(&b), Some(&h)) => {
                let sev_upgraded =
                    rule_severity(b) == Severity::Warning && rule_severity(h) == Severity::Error;
                let sev_downgraded =
                    rule_severity(b) == Severity::Error && rule_severity(h) == Severity::Warning;
                let status = if sev_upgraded {
                    FindingStatus::Worse
                } else if sev_downgraded {
                    FindingStatus::Better
                } else if compare_values && h.value != b.value {
                    let higher_is_better = rule_name(h).starts_with("min_");
                    let got_worse = if higher_is_better {
                        h.value < b.value
                    } else {
                        h.value > b.value
                    };
                    if got_worse {
                        FindingStatus::Worse
                    } else {
                        FindingStatus::Better
                    }
                } else {
                    FindingStatus::Unchanged
                };
                let failing = sev_upgraded;
                let reason = if failing {
                    h.rule_violation.as_ref().map(|rv| {
                        format!(
                            "rules.toml violation upgraded to error [{}]: {}",
                            rv.rule, rv.message
                        )
                    })
                } else {
                    None
                };
                out.push(ComparedFinding {
                    kind: FindingKind::RuleViolation,
                    status,
                    failing,
                    file: h.file.clone(),
                    base_file: (b.file != h.file).then(|| b.file.clone()),
                    qualified_symbol: h.qualified_symbol.clone(),
                    base_symbol: None,
                    start_line: h.start_line,
                    end_line: h.end_line,
                    base_value: Some(b.value),
                    head_value: Some(h.value),
                    threshold: h.threshold,
                    cycle: None,
                    new_cycle_edges: Vec::new(),
                    rule_violation: h.rule_violation.clone(),
                    reason,
                });
            }
            (None, None) => {}
        }
    }
}

fn sort_compared_findings(findings: &mut [ComparedFinding]) {
    findings.sort_by(|a, b| {
        a.status
            .cmp(&b.status)
            .then_with(|| b.failing.cmp(&a.failing))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.qualified_symbol.cmp(&b.qualified_symbol))
            .then_with(|| b.head_value.cmp(&a.head_value))
            .then_with(|| b.base_value.cmp(&a.base_value))
            .then_with(|| a.base_file.cmp(&b.base_file))
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.rule_violation.cmp(&b.rule_violation))
            .then_with(|| a.new_cycle_edges.cmp(&b.new_cycle_edges))
    });
}

// ── Human-readable text formatting ──

fn fmt_int_delta(before: usize, after: usize) -> String {
    let diff = after as isize - before as isize;
    if diff == 0 {
        "0".to_string()
    } else {
        format!("{diff:+}")
    }
}

fn fmt_u32_delta(before: u32, after: u32) -> String {
    let diff = after as i64 - before as i64;
    if diff == 0 {
        "0".to_string()
    } else {
        format!("{diff:+}")
    }
}

fn fmt_float_delta(before: f64, after: f64) -> String {
    let diff = after - before;
    if diff.abs() < 0.005 {
        "0.00".to_string()
    } else {
        format!("{diff:+.2}")
    }
}

fn format_finding_line(item: &ComparedFinding) -> String {
    match item.kind {
        FindingKind::Cycle => {
            if !item.new_cycle_edges.is_empty() && item.status == FindingStatus::Worse {
                let edges: Vec<String> = item
                    .new_cycle_edges
                    .iter()
                    .map(|e| format!("{} -> {}", e.from, e.to))
                    .collect();
                format!(
                    "cycle ({}): new edge(s) inside cycle group: {}",
                    item.status.as_str(),
                    edges.join(", ")
                )
            } else {
                let path = item
                    .cycle
                    .as_ref()
                    .map(|c| c.path.join(" -> "))
                    .unwrap_or_else(|| item.file.clone());
                format!("cycle ({}): {}", item.status.as_str(), path)
            }
        }
        FindingKind::RuleViolation => {
            if let Some(ref rv) = item.rule_violation {
                format!(
                    "rule [{}] ({}, {:?}): {}",
                    rv.rule,
                    item.status.as_str(),
                    rv.severity,
                    rv.message
                )
            } else {
                format!("rule ({}): {}", item.status.as_str(), item.file)
            }
        }
        FindingKind::GodFile | FindingKind::Hotspot | FindingKind::LargeFile => {
            let label = match item.kind {
                FindingKind::GodFile => "god_file",
                FindingKind::Hotspot => "hotspot",
                FindingKind::LargeFile => "large_file",
                _ => "file",
            };
            match (item.base_value, item.head_value) {
                (None, Some(hv)) => format!("{label} ({}): {} ({})", item.status.as_str(), item.file, hv),
                (Some(bv), None) => format!("{label} ({}): {} (was {})", item.status.as_str(), item.file, bv),
                (Some(bv), Some(hv)) => {
                    format!("{label} ({}): {} ({} -> {})", item.status.as_str(), item.file, bv, hv)
                }
                (None, None) => format!("{label} ({}): {}", item.status.as_str(), item.file),
            }
        }
        FindingKind::ComplexFunction
        | FindingKind::LongFunction
        | FindingKind::CogComplexFunction
        | FindingKind::HighParamFunction => {
            let (kind_label, metric) = match item.kind {
                FindingKind::ComplexFunction => ("complex_function", "cc"),
                FindingKind::LongFunction => ("long_function", "lines"),
                FindingKind::CogComplexFunction => ("cog_complex_function", "cog"),
                FindingKind::HighParamFunction => ("high_param_function", "params"),
                _ => ("function", "val"),
            };
            let sym = item.qualified_symbol.as_deref().unwrap_or("<anon>");
            match (item.status, item.base_value, item.head_value) {
                (FindingStatus::Moved, Some(bv), Some(hv)) => {
                    let from_file = item.base_file.as_deref().unwrap_or(&item.file);
                    let from_sym = item.base_symbol.as_deref().unwrap_or(sym);
                    format!(
                        "{kind_label} (moved): {from_file}::{from_sym} ({metric}={bv}) -> {}::{sym} ({metric}={hv})",
                        item.file
                    )
                }
                (_, None, Some(hv)) => format!(
                    "{kind_label} ({}): {}::{sym} ({metric}={hv}, threshold={})",
                    item.status.as_str(),
                    item.file,
                    item.threshold
                ),
                (_, Some(bv), None) => format!(
                    "{kind_label} ({}): {}::{sym} (was {metric}={bv})",
                    item.status.as_str(),
                    item.file
                ),
                (_, Some(bv), Some(hv)) => format!(
                    "{kind_label} ({}): {}::{sym} ({metric}={bv} -> {hv})",
                    item.status.as_str(),
                    item.file
                ),
                (_, None, None) => {
                    format!("{kind_label} ({}): {}::{sym}", item.status.as_str(), item.file)
                }
            }
        }
    }
}

/// Format a `CompareReport` as concise human-readable text.
pub fn format_compare_text(report: &CompareReport) -> String {
    let mut lines = Vec::new();
    for notice in &report.notices {
        lines.push(format!("Note: {notice}"));
    }
    if !report.notices.is_empty() {
        lines.push(String::new());
    }

    let verdict = if report.passed { "PASS" } else { "FAIL" };
    lines.push(format!("sentrux compare: {verdict}"));
    lines.push(format!(
        "Comparing {} -> {}",
        report.base_label, report.head_label
    ));
    lines.push(String::new());

    let b = &report.base_summary;
    let h = &report.head_summary;
    lines.push(format!(
        "Complex fns:  {} -> {} ({})",
        b.complex_function_count,
        h.complex_function_count,
        fmt_int_delta(b.complex_function_count, h.complex_function_count)
    ));
    lines.push(format!(
        "Cog fns:      {} -> {} ({})",
        b.cog_complex_function_count,
        h.cog_complex_function_count,
        fmt_int_delta(b.cog_complex_function_count, h.cog_complex_function_count)
    ));
    lines.push(format!(
        "Long fns:     {} -> {} ({})",
        b.long_function_count,
        h.long_function_count,
        fmt_int_delta(b.long_function_count, h.long_function_count)
    ));
    lines.push(format!(
        "God files:    {} -> {} ({})",
        b.god_file_count,
        h.god_file_count,
        fmt_int_delta(b.god_file_count, h.god_file_count)
    ));
    lines.push(format!(
        "Cycles:       {} -> {} ({})",
        b.cycle_count,
        h.cycle_count,
        fmt_int_delta(b.cycle_count, h.cycle_count)
    ));
    lines.push(format!(
        "Hotspots:     {} -> {} ({})",
        b.hotspot_count,
        h.hotspot_count,
        fmt_int_delta(b.hotspot_count, h.hotspot_count)
    ));
    lines.push(format!(
        "Quality:      {} -> {} ({})",
        b.quality_signal,
        h.quality_signal,
        fmt_u32_delta(b.quality_signal, h.quality_signal)
    ));
    lines.push(format!(
        "Coupling:     {:.2} -> {:.2} ({})",
        b.coupling_score,
        h.coupling_score,
        fmt_float_delta(b.coupling_score, h.coupling_score)
    ));

    if !report.failures.is_empty() {
        lines.push(String::new());
        lines.push(format!("Failures ({}):", report.failures.len()));
        for item in &report.failures {
            lines.push(format!("  - {}", format_finding_line(item)));
        }
    }

    let advisory_changes: Vec<&ComparedFinding> = report
        .findings
        .iter()
        .filter(|f| !f.failing && f.status != FindingStatus::Unchanged)
        .collect();
    if !advisory_changes.is_empty() {
        lines.push(String::new());
        lines.push(format!("Other changes ({}):", advisory_changes.len()));
        for item in advisory_changes {
            lines.push(format!("  - {}", format_finding_line(item)));
        }
    }

    lines.push(String::new());
    lines.push(format!(
        "Findings: {} introduced, {} worse, {} better, {} moved, {} resolved, {} unchanged",
        report.counts.introduced,
        report.counts.worse,
        report.counts.better,
        report.counts.moved,
        report.counts.resolved,
        report.counts.unchanged
    ));
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_summary() -> AdviceSummary {
        AdviceSummary {
            quality_signal: 5000,
            coupling_score: 0.2,
            cycle_count: 0,
            god_file_count: 0,
            hotspot_count: 0,
            complex_function_count: 0,
            cog_complex_function_count: 0,
            long_function_count: 0,
            max_depth: 5,
            main_sequence_distance: None,
        }
    }

    fn report(findings: Vec<Finding>) -> ComparableReport {
        ComparableReport {
            schema_version: REPORT_SCHEMA_VERSION,
            analyzer_commit: "abc1234".into(),
            excludes: vec!["dist/".into()],
            summary: empty_summary(),
            findings,
            coverage: None,
        }
    }

    fn complex_fn(file: &str, sym: &str, cc: usize) -> Finding {
        Finding {
            kind: FindingKind::ComplexFunction,
            file: file.into(),
            qualified_symbol: Some(sym.into()),
            start_line: Some(10),
            end_line: Some(50),
            value: cc,
            threshold: 15,
            cycle: None,
            rule_violation: None,
        }
    }

    fn god_file(file: &str, fan_out: usize) -> Finding {
        Finding {
            kind: FindingKind::GodFile,
            file: file.into(),
            qualified_symbol: None,
            start_line: None,
            end_line: None,
            value: fan_out,
            threshold: 15,
            cycle: None,
            rule_violation: None,
        }
    }

    fn cycle_finding(members: &[&str], edges: &[(&str, &str)]) -> Finding {
        let mut m: Vec<String> = members.iter().map(|s| (*s).to_string()).collect();
        m.sort();
        let mut e: Vec<CycleEdge> = edges
            .iter()
            .map(|(f, t)| CycleEdge {
                from: (*f).to_string(),
                to: (*t).to_string(),
            })
            .collect();
        e.sort();
        let mut path = m.clone();
        if let Some(first) = path.first().cloned() {
            path.push(first);
        }
        Finding {
            kind: FindingKind::Cycle,
            file: m.first().cloned().unwrap_or_default(),
            qualified_symbol: None,
            start_line: None,
            end_line: None,
            value: m.len(),
            threshold: 0,
            cycle: Some(CycleDetail {
                path,
                members: m,
                cut_edges: e.first().cloned().into_iter().collect(),
                edges: e,
            }),
            rule_violation: None,
        }
    }

    fn boundary_violation(from: &str, to: &str, severity: Severity) -> Finding {
        Finding {
            kind: FindingKind::RuleViolation,
            file: from.into(),
            qualified_symbol: None,
            start_line: None,
            end_line: None,
            value: 1,
            threshold: 0,
            cycle: None,
            rule_violation: Some(RuleViolationDetail {
                rule: "boundary".into(),
                severity,
                message: format!("Boundary violation: {from} imports {to}"),
                target_file: Some(to.into()),
                reason: Some("no cross-layer import".into()),
            }),
        }
    }

    #[test]
    fn refuses_mismatched_schema_commit_or_excludes() {
        let base = report(vec![]);
        let mut head = report(vec![]);
        head.schema_version = 99;
        assert!(matches!(
            compare_reports(&base, &head, &BTreeMap::new(), "base", "head"),
            Err(CompareError::SchemaVersionMismatch { base: 1, head: 99 })
        ));

        let mut head = report(vec![]);
        head.analyzer_commit = "def5678".into();
        assert!(matches!(
            compare_reports(&base, &head, &BTreeMap::new(), "base", "head"),
            Err(CompareError::AnalyzerCommitMismatch { .. })
        ));

        let mut head = report(vec![]);
        head.excludes = vec!["dist/".into(), "extra/".into()];
        assert!(matches!(
            compare_reports(&base, &head, &BTreeMap::new(), "base", "head"),
            Err(CompareError::ExcludeListMismatch { .. })
        ));
    }

    #[test]
    fn complex_function_in_place_worsening_cannot_be_excused_by_another_file() {
        // a.ts::work gets worse (18 -> 22) while b.ts::work (25) is removed.
        // Step 2 catches a.ts::work in place and MUST fail.
        let base = report(vec![
            complex_fn("src/a.ts", "work", 18),
            complex_fn("src/b.ts", "work", 25),
        ]);
        let head = report(vec![complex_fn("src/a.ts", "work", 22)]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed);
        assert_eq!(comp.failures.len(), 1);
        assert_eq!(comp.failures[0].status, FindingStatus::Worse);
        assert_eq!(comp.failures[0].file, "src/a.ts");
        assert_eq!(comp.failures[0].base_value, Some(18));
        assert_eq!(comp.failures[0].head_value, Some(22));
    }

    #[test]
    fn complex_function_moved_to_another_file_same_or_lower_cc_passes() {
        let base = report(vec![complex_fn("src/old.ts", "process", 22)]);
        let head = report(vec![complex_fn("src/new.ts", "process", 20)]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(comp.passed, "moved & simpler function must pass: {:?}", comp.failures);
        assert_eq!(comp.counts.moved, 1);
        assert_eq!(comp.findings[0].status, FindingStatus::Moved);
        assert_eq!(comp.findings[0].base_file.as_deref(), Some("src/old.ts"));
        assert_eq!(comp.findings[0].file, "src/new.ts");
    }

    #[test]
    fn complex_function_moved_with_higher_cc_fails_as_introduced() {
        let base = report(vec![complex_fn("src/old.ts", "process", 18)]);
        let head = report(vec![complex_fn("src/new.ts", "process", 21)]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed);
        assert_eq!(comp.failures.len(), 1);
        assert_eq!(comp.failures[0].status, FindingStatus::Introduced);
        assert_eq!(comp.failures[0].file, "src/new.ts");
        assert_eq!(comp.counts.resolved, 1);
    }

    #[test]
    fn git_rename_map_tracks_function_and_god_file_and_boundary_across_rename() {
        let base = report(vec![
            complex_fn("src/old.ts", "handle", 19),
            god_file("src/old.ts", 18),
            boundary_violation("src/old.ts", "src/secret.ts", Severity::Error),
        ]);
        let head = report(vec![
            complex_fn("src/renamed.ts", "handle", 19),
            god_file("src/renamed.ts", 20), // existing god file grew fan-out -> worse, does not fail
            boundary_violation("src/renamed.ts", "src/secret.ts", Severity::Error),
        ]);
        let renames = parse_renames_text("R100\tsrc/old.ts\tsrc/renamed.ts\n").unwrap();

        let comp = compare_reports(&base, &head, &renames, "T", "M").unwrap();
        assert!(comp.passed, "renames must not trigger false failures: {:?}", comp.failures);
        assert_eq!(comp.counts.unchanged, 2);
        assert_eq!(comp.counts.worse, 1); // god file fan-out 18 -> 20, non-failing
    }

    #[test]
    fn cycle_new_edge_inside_existing_scc_fails() {
        let base = report(vec![cycle_finding(
            &["src/a.ts", "src/b.ts", "src/c.ts"],
            &[
                ("src/a.ts", "src/b.ts"),
                ("src/b.ts", "src/c.ts"),
                ("src/c.ts", "src/a.ts"),
            ],
        )]);
        // Same 3-file SCC, but new internal edge a -> c added!
        let head = report(vec![cycle_finding(
            &["src/a.ts", "src/b.ts", "src/c.ts"],
            &[
                ("src/a.ts", "src/b.ts"),
                ("src/a.ts", "src/c.ts"),
                ("src/b.ts", "src/c.ts"),
                ("src/c.ts", "src/a.ts"),
            ],
        )]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed);
        assert_eq!(comp.failures.len(), 1);
        assert_eq!(comp.failures[0].kind, FindingKind::Cycle);
        assert_eq!(comp.failures[0].status, FindingStatus::Worse);
        assert_eq!(
            comp.failures[0].new_cycle_edges,
            vec![CycleEdge {
                from: "src/a.ts".into(),
                to: "src/c.ts".into(),
            }]
        );
    }

    #[test]
    fn new_cycle_and_new_god_file_and_new_rule_violation_each_fail() {
        let base = report(vec![]);
        let head = report(vec![
            cycle_finding(&["src/x.ts", "src/y.ts"], &[("src/x.ts", "src/y.ts"), ("src/y.ts", "src/x.ts")]),
            god_file("src/hub.ts", 20),
            boundary_violation("src/ui/a.ts", "src/db/b.ts", Severity::Error),
            boundary_violation("src/ui/w.ts", "src/db/b.ts", Severity::Warning),
            Finding {
                kind: FindingKind::LongFunction,
                file: "src/long.ts".into(),
                qualified_symbol: Some("longFn".into()),
                start_line: Some(1),
                end_line: Some(90),
                value: 90,
                threshold: 50,
                cycle: None,
                rule_violation: None,
            },
        ]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed);
        // Only Cycle, GodFile, and Error RuleViolation fail; Warning and LongFunction are reported without failing.
        assert_eq!(comp.failures.len(), 3);
        assert_eq!(comp.counts.introduced, 5);
    }

    #[test]
    fn parse_renames_supports_git_and_json_and_rejects_malformed() {
        let git_map = parse_renames_text("M\tsrc/a.ts\nR095\tsrc/old.ts\tsrc/new.ts\n").unwrap();
        assert_eq!(git_map.get("src/old.ts").map(String::as_str), Some("src/new.ts"));
        assert_eq!(git_map.len(), 1);

        let json_map = parse_renames_text(r#"{"./a/b.ts": "c/d.ts"}"#).unwrap();
        assert_eq!(json_map.get("a/b.ts").map(String::as_str), Some("c/d.ts"));

        assert!(parse_renames_text("R100\tonly_one_path\n").is_err());
    }
}
