//! Pure comparison of two complete Sentrux JSON reports (`compare-reports`).
//!
//! Takes two reports with complete `findings`, validates compatibility
//! (`schema_version`, `analyzer_commit`, `excludes`, and optional `coverage`),
//! applies an optional git rename map, and classifies every finding into
//! `introduced`, `worse`, `better`, `moved`, `resolved`, or `unchanged`.
//!
//! Failure criteria:
//! - A new (`introduced`) or worse (`worse`) `complex_function`
//! - A new (`introduced`) runtime import `cycle` group, or an existing runtime
//!   cycle group that gains a file (`worse`). Type-only cycles and new edges
//!   between files already in the same cycle group are reported without failing.
//! - A new (`introduced`) `god_file` not covered by a departing god file with
//!   the same or higher fan-out (covered pairs are reported as `moved`).
//! - A new (`introduced`, or severity upgraded warning -> error) error-severity `rule_violation`
//!
//! Everything else is reported without failing the comparison.
//!
//! Known limitations:
//! - Because reports only contain above-threshold functions, a same-bare-named
//!   swap where one function drops below threshold while another crosses above
//!   it matches the crossing function against the departing one.
//! - Sibling anonymous callbacks differing only in `#n` have no stable identity
//!   when callbacks are added or removed above them, so within one file they are
//!   grouped without `#n`, matched on equal `(cc, cog)` first, and then paired
//!   from high to low (e.g. base 20 & 25 vs target 1, 23 & 20 passes because the
//!   highest fell from 25 to 23).

pub use crate::analysis::compare_git::{run_git_compare, GitCompareRequest};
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
    /// Set when a `Sentrux-Accept` line in a compared commit allows this result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<Acceptance>,
}

/// A worse result accepted on purpose: `Sentrux-Accept: <target> because <reason>`.
///
/// The target is `file::function` as the report prints it, or a file for a god
/// file or for a cycle that it is part of. Boundary and layer rules cannot
/// be accepted this way: `rules.toml` is the place to change them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Acceptance {
    pub target: String,
    pub reason: String,
    pub commit: String,
}

const ACCEPT_KEY: &str = "Sentrux-Accept:";

/// Read the `Sentrux-Accept` lines of a commit message. A long line may continue
/// on following lines that start with a space. Lines without a target or a
/// reason come back as errors.
pub fn parse_acceptances(message: &str, commit: &str) -> Vec<Result<Acceptance, String>> {
    let mut entries: Vec<String> = Vec::new();
    let mut open = false;
    for line in message.lines() {
        if let Some(rest) = line.strip_prefix(ACCEPT_KEY) {
            entries.push(rest.trim().to_string());
            open = true;
        } else if open && line.starts_with([' ', '\t']) && !line.trim().is_empty() {
            if let Some(last) = entries.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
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

/// Complete comparison result returned by `compare_reports` and `sentrux compare`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub schema_version: u32,
    pub analyzer_commit: String,
    pub excludes: Vec<String>,
    pub passed: bool,
    /// The earlier commit that head restores exactly. Such a change passes
    /// although `failures` is not empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restores: Option<String>,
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

    // 1. Cycles (new cycle group or existing group gaining a file fails;
    //    new edges between files already in the same cycle group are reported without failing)
    compare_cycles(
        &filter_findings(&base.findings, FindingKind::Cycle),
        &filter_findings(&head.findings, FindingKind::Cycle),
        renames,
        &mut findings,
    );

    // 2. File findings (new god file fails unless covered by a departing god file with
    //    same/higher fan-out; hotspots and large files are advisory)
    compare_god_files(
        &filter_findings(&base.findings, FindingKind::GodFile),
        &filter_findings(&head.findings, FindingKind::GodFile),
        renames,
        &mut findings,
    );
    for kind in [FindingKind::Hotspot, FindingKind::LargeFile] {
        compare_file_findings(
            kind,
            false,
            &filter_findings(&base.findings, kind),
            &filter_findings(&head.findings, kind),
            renames,
            &mut findings,
        );
    }

    let base_cx = build_complexity_index(&base.findings);
    let head_cx = build_complexity_index(&head.findings);
    let func_ctx = FuncContext {
        renames,
        base_cx: &base_cx,
        head_cx: &head_cx,
    };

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
            &func_ctx,
            &mut findings,
        );
    }

    // 4. rules.toml violations (new error-severity violation fails)
    compare_rule_violations(
        &filter_findings(&base.findings, FindingKind::RuleViolation),
        &filter_findings(&head.findings, FindingKind::RuleViolation),
        &func_ctx,
        &mut findings,
    );

    sort_compared_findings(&mut findings);
    let (counts, failures) = tally_compared_findings(&findings);

    let excludes = canonicalize_excludes(head.excludes.clone());
    Ok(CompareReport {
        schema_version: head.schema_version,
        analyzer_commit: head.analyzer_commit.clone(),
        excludes,
        passed: failures.is_empty(),
        restores: None,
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

fn tally_compared_findings(
    findings: &[ComparedFinding],
) -> (CompareStatusCounts, Vec<ComparedFinding>) {
    let mut counts = CompareStatusCounts::default();
    let mut failures = Vec::new();
    for item in findings {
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
    (counts, failures)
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

fn index_file_findings_by_path<'a>(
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

fn sort_file_findings(items: &mut [&Finding]) {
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

fn compare_god_files(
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

fn compare_file_findings(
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

// ── Function findings (3-step matching: same file+qualified without #n, same file+bare, other file+bare) ──

type ComplexityKey = (String, String, Option<u32>, Option<u32>);
type ComplexityMap = BTreeMap<ComplexityKey, (Option<usize>, Option<usize>)>;

struct FuncContext<'a> {
    renames: &'a BTreeMap<String, String>,
    base_cx: &'a ComplexityMap,
    head_cx: &'a ComplexityMap,
}

fn complexity_key(f: &Finding) -> ComplexityKey {
    (
        f.file.clone(),
        f.qualified_symbol.clone().unwrap_or_default(),
        f.start_line,
        f.end_line,
    )
}

fn build_complexity_index(findings: &[Finding]) -> ComplexityMap {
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

#[derive(Clone)]
struct FuncItem<'a> {
    finding: &'a Finding,
    symbol: String,
    cc: Option<usize>,
    cog: Option<usize>,
}

fn compare_function_findings(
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
        let (cc, cog) = cx.get(&complexity_key(f)).copied().unwrap_or((None, None));
        groups
            .entry((file, group_sym))
            .or_default()
            .push(FuncItem { finding: f, symbol: sym, cc, cog });
    }
    groups
}

/// Pair entries with equal primary value and equal `(cc, cog)` complexity first, returning remainders.
fn cancel_unchanged_in_place<'a>(
    kind: FindingKind,
    mut b_items: Vec<FuncItem<'a>>,
    mut h_items: Vec<FuncItem<'a>>,
    is_failing: &dyn Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool,
    failure_reason: &dyn Fn(Option<&Finding>, &Finding) -> Option<String>,
    out: &mut Vec<ComparedFinding>,
) -> (Vec<FuncItem<'a>>, Vec<FuncItem<'a>>) {
    sort_func_items(&mut b_items);
    sort_func_items(&mut h_items);
    let mut h_by_exact: BTreeMap<(usize, Option<usize>, Option<usize>), Vec<FuncItem<'a>>> =
        BTreeMap::new();
    for item in h_items {
        h_by_exact
            .entry((item.finding.value, item.cc, item.cog))
            .or_default()
            .push(item);
    }

    let mut b_rem = Vec::new();
    for b_item in b_items {
        let key = (b_item.finding.value, b_item.cc, b_item.cog);
        let matched = h_by_exact
            .get_mut(&key)
            .and_then(|v| if v.is_empty() { None } else { Some(v.remove(0)) });
        if let Some(h_item) = matched {
            let status = resolve_unchanged_status(b_item.finding, h_item.finding);
            let failing = is_failing(status, Some(b_item.finding), Some(h_item.finding));
            let reason = failing.then(|| failure_reason(Some(b_item.finding), h_item.finding)).flatten();
            out.push(make_func_compared(kind, status, failing, Some(b_item.finding), Some(h_item.finding), reason));
        } else {
            b_rem.push(b_item);
        }
    }

    let mut h_rem = Vec::new();
    for (_, mut items) in h_by_exact.into_iter().rev() {
        h_rem.append(&mut items);
    }
    (b_rem, h_rem)
}

/// Pair remaining items within one key group descending by value; return unmatched surplus.
fn pair_changed_in_place<'a>(
    kind: FindingKind,
    mut b_rem: Vec<FuncItem<'a>>,
    mut h_rem: Vec<FuncItem<'a>>,
    is_failing: &dyn Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool,
    failure_reason: &dyn Fn(Option<&Finding>, &Finding) -> Option<String>,
    out: &mut Vec<ComparedFinding>,
) -> (Vec<FuncItem<'a>>, Vec<FuncItem<'a>>) {
    sort_func_items(&mut b_rem);
    sort_func_items(&mut h_rem);
    let paired = b_rem.len().min(h_rem.len());
    for idx in 0..paired {
        let (b_item, h_item) = (&b_rem[idx], &h_rem[idx]);
        let status = match h_item.finding.value.cmp(&b_item.finding.value) {
            std::cmp::Ordering::Greater => FindingStatus::Worse,
            std::cmp::Ordering::Less => FindingStatus::Better,
            std::cmp::Ordering::Equal => resolve_unchanged_status(b_item.finding, h_item.finding),
        };
        let failing = is_failing(status, Some(b_item.finding), Some(h_item.finding));
        let reason = failing.then(|| failure_reason(Some(b_item.finding), h_item.finding)).flatten();
        out.push(make_func_compared(kind, status, failing, Some(b_item.finding), Some(h_item.finding), reason));
    }
    (
        b_rem.into_iter().skip(paired).collect(),
        h_rem.into_iter().skip(paired).collect(),
    )
}

/// Step 3: per bare symbol across other files, pair surplus left and arrived descending.
fn pair_moved_across_files<'a>(
    kind: FindingKind,
    mut left: Vec<FuncItem<'a>>,
    mut arrived: Vec<FuncItem<'a>>,
    is_failing: &dyn Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool,
    failure_reason: &dyn Fn(Option<&Finding>, &Finding) -> Option<String>,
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
    for h_item in arrived.into_iter().skip(paired) {
        emit_intro(out, h_item.finding);
    }
    for b_item in left.into_iter().skip(paired) {
        out.push(make_func_compared(kind, FindingStatus::Resolved, false, Some(b_item.finding), None, None));
    }
}

/// Pair a private `#name` method with a named `name` function that moved to
/// another file, leaving same-file `#name`/`name` pairs distinct.
fn pair_moved_private_across_files<'a>(
    kind: FindingKind,
    left: Vec<FuncItem<'a>>,
    arrived: Vec<FuncItem<'a>>,
    is_failing: &dyn Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool,
    failure_reason: &dyn Fn(Option<&Finding>, &Finding) -> Option<String>,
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
            !used_arrived[idx] && h_item.finding.file != b_item.finding.file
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

/// Run in-place cancel + descending value pairing across grouped keys, returning surplus grouped by `next_key`.
fn run_in_place_pass<'a, K: Ord + Clone>(
    kind: FindingKind,
    mut base_groups: BTreeMap<(String, String), Vec<FuncItem<'a>>>,
    mut head_groups: BTreeMap<(String, String), Vec<FuncItem<'a>>>,
    is_failing: &dyn Fn(FindingStatus, Option<&Finding>, Option<&Finding>) -> bool,
    failure_reason: &dyn Fn(Option<&Finding>, &Finding) -> Option<String>,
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
        let (b_rem, h_rem) = cancel_unchanged_in_place(kind, b_items, h_items, is_failing, failure_reason, out);
        let (b_surplus, h_surplus) = pair_changed_in_place(kind, b_rem, h_rem, is_failing, failure_reason, out);
        for item in b_surplus {
            base_next.entry(next_key(&canon_file, &item)).or_default().push(item);
        }
        for item in h_surplus {
            head_next.entry(next_key(&canon_file, &item)).or_default().push(item);
        }
    }
    (base_next, head_next)
}

fn compare_function_group(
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

fn compare_cycles(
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

fn compare_rule_violations(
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

fn format_cycle_line(item: &ComparedFinding) -> String {
    if item.failing {
        if let Some(ref reason) = item.reason {
            return format!("cycle ({}): {reason}", item.status.as_str());
        }
    }
    if !item.new_cycle_edges.is_empty() && item.status == FindingStatus::Worse {
        let edges: Vec<String> = item
            .new_cycle_edges
            .iter()
            .map(|e| format!("{} -> {}", e.from, e.to))
            .collect();
        return format!(
            "cycle ({}): new edge(s) inside cycle group: {}",
            item.status.as_str(),
            edges.join(", ")
        );
    }
    let path = item
        .cycle
        .as_ref()
        .map(|c| c.path.join(" -> "))
        .unwrap_or_else(|| item.file.clone());
    format!("cycle ({}): {}", item.status.as_str(), path)
}

fn format_file_line(item: &ComparedFinding) -> String {
    let label = match item.kind {
        FindingKind::GodFile => "god_file",
        FindingKind::Hotspot => "hotspot",
        _ => "large_file",
    };
    if item.status == FindingStatus::Moved {
        if let (Some(bf), Some(bv), Some(hv)) = (&item.base_file, item.base_value, item.head_value) {
            return format!("{label} (moved): {bf} ({bv}) -> {} ({hv})", item.file);
        }
    }
    match (item.base_value, item.head_value) {
        (None, Some(hv)) => format!("{label} ({}): {} ({hv})", item.status.as_str(), item.file),
        (Some(bv), None) => format!("{label} ({}): {} (was {bv})", item.status.as_str(), item.file),
        (Some(bv), Some(hv)) => format!("{label} ({}): {} ({bv} -> {hv})", item.status.as_str(), item.file),
        (None, None) => format!("{label} ({}): {}", item.status.as_str(), item.file),
    }
}

fn format_func_line(item: &ComparedFinding) -> String {
    let (kind_label, metric) = match item.kind {
        FindingKind::ComplexFunction => ("complex_function", "cc"),
        FindingKind::LongFunction => ("long_function", "lines"),
        FindingKind::CogComplexFunction => ("cog_complex_function", "cog"),
        _ => ("high_param_function", "params"),
    };
    let sym = item.qualified_symbol.as_deref().unwrap_or("<anon>");
    match (item.status, item.base_value, item.head_value) {
        (FindingStatus::Moved, Some(bv), Some(hv)) => {
            let from_file = item.base_file.as_deref().unwrap_or(&item.file);
            let from_sym = item.base_symbol.as_deref().unwrap_or(sym);
            format!("{kind_label} (moved): {from_file}::{from_sym} ({metric}={bv}) -> {}::{sym} ({metric}={hv})", item.file)
        }
        (_, None, Some(hv)) => format!("{kind_label} ({}): {}::{sym} ({metric}={hv}, threshold={})", item.status.as_str(), item.file, item.threshold),
        (_, Some(bv), None) => format!("{kind_label} ({}): {}::{sym} (was {metric}={bv})", item.status.as_str(), item.file),
        (_, Some(bv), Some(hv)) => match item.base_symbol.as_deref() {
            Some(bs) if bs != sym => format!("{kind_label} ({}): {}::{bs} -> {sym} ({metric}={bv} -> {hv})", item.status.as_str(), item.file),
            _ => format!("{kind_label} ({}): {}::{sym} ({metric}={bv} -> {hv})", item.status.as_str(), item.file),
        },
        (_, None, None) => format!("{kind_label} ({}): {}::{sym}", item.status.as_str(), item.file),
    }
}

fn format_finding_line(item: &ComparedFinding) -> String {
    match item.kind {
        FindingKind::Cycle => format_cycle_line(item),
        FindingKind::RuleViolation => match &item.rule_violation {
            Some(rv) => format!("rule [{}] ({}, {:?}): {}", rv.rule, item.status.as_str(), rv.severity, rv.message),
            None => format!("rule ({}): {}", item.status.as_str(), item.file),
        },
        FindingKind::GodFile | FindingKind::Hotspot | FindingKind::LargeFile => format_file_line(item),
        FindingKind::ComplexFunction
        | FindingKind::LongFunction
        | FindingKind::CogComplexFunction
        | FindingKind::HighParamFunction => format_func_line(item),
    }
}

fn push_compare_summary_lines(lines: &mut Vec<String>, b: &AdviceSummary, h: &AdviceSummary) {
    let rows = [
        ("Complex fns: ", b.complex_function_count, h.complex_function_count),
        ("Cog fns:     ", b.cog_complex_function_count, h.cog_complex_function_count),
        ("Long fns:    ", b.long_function_count, h.long_function_count),
        ("God files:   ", b.god_file_count, h.god_file_count),
        ("Cycles:      ", b.cycle_count, h.cycle_count),
        ("Hotspots:    ", b.hotspot_count, h.hotspot_count),
    ];
    for (label, bv, hv) in rows {
        lines.push(format!("{label} {bv} -> {hv} ({})", fmt_int_delta(bv, hv)));
    }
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
    lines.push(format!("Comparing {} -> {}", report.base_label, report.head_label));
    lines.push(String::new());
    push_compare_summary_lines(&mut lines, &report.base_summary, &report.head_summary);

    if !report.failures.is_empty() {
        lines.push(String::new());
        lines.push(match &report.restores {
            Some(commit) => format!(
                "Passes because it restores {commit} exactly. Worse again ({}):",
                report.failures.len()
            ),
            None => format!("Failures ({}):", report.failures.len()),
        });
        for item in &report.failures {
            lines.push(format!("  - {}", format_finding_line(item)));
        }
        if report.restores.is_none() {
            lines.push(String::new());
            lines.push("If this is on purpose and agreed, say so in a commit message of the change:".into());
            lines.push(format!("  {ACCEPT_KEY} <file>::<function> because <reason>"));
        }
    }

    let accepted: Vec<(&ComparedFinding, &Acceptance)> = report
        .findings
        .iter()
        .filter_map(|f| f.accepted.as_ref().map(|a| (f, a)))
        .collect();
    if !accepted.is_empty() {
        lines.push(String::new());
        lines.push(format!("Accepted on purpose ({}):", accepted.len()));
        for (item, a) in accepted {
            lines.push(format!("  - {}", format_finding_line(item)));
            lines.push(format!("    {}: {}", a.commit, a.reason));
        }
    }

    let advisory_changes: Vec<&ComparedFinding> = report
        .findings
        .iter()
        .filter(|f| !f.failing && f.accepted.is_none() && f.status != FindingStatus::Unchanged)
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
        boundary_violation_with_patterns(from, to, "src/ui/**", "src/db/**", Some("no cross-layer import"), severity)
    }

    fn boundary_violation_with_patterns(
        from: &str,
        to: &str,
        from_pattern: &str,
        to_pattern: &str,
        reason: Option<&str>,
        severity: Severity,
    ) -> Finding {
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
                reason: reason.map(String::from),
                from_pattern: Some(from_pattern.into()),
                to_pattern: Some(to_pattern.into()),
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
    fn private_method_moved_to_named_function_in_another_file_is_moved() {
        let base = report(vec![complex_fn("src/hub.ts", "Hub::#propose", 19)]);
        let head = report(vec![complex_fn("src/propose.ts", "propose", 19)]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(comp.passed, "unchanged private method moved out must pass: {:?}", comp.failures);
        assert_eq!(comp.counts.moved, 1);
        assert_eq!(comp.findings[0].status, FindingStatus::Moved);
        assert_eq!(comp.findings[0].base_file.as_deref(), Some("src/hub.ts"));
        assert_eq!(comp.findings[0].file, "src/propose.ts");
        assert_eq!(comp.findings[0].base_symbol.as_deref(), Some("Hub::#propose"));
        assert_eq!(comp.findings[0].qualified_symbol.as_deref(), Some("propose"));
        assert_eq!(comp.findings[0].base_value, Some(19));
        assert_eq!(comp.findings[0].head_value, Some(19));
    }

    #[test]
    fn private_method_and_public_same_name_in_one_file_stay_distinct() {
        let base = report(vec![complex_fn("src/hub.ts", "Hub::#propose", 19)]);
        let head = report(vec![complex_fn("src/hub.ts", "propose", 19)]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert_eq!(comp.counts.moved, 0, "same-file #name/name must not pair as moved");
        assert_eq!(comp.counts.resolved, 1);
        assert_eq!(comp.counts.introduced, 1);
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
    fn cycle_new_edge_inside_existing_scc_reports_without_failing() {
        let base = report(vec![cycle_finding(
            &["src/a.ts", "src/b.ts", "src/c.ts"],
            &[
                ("src/a.ts", "src/b.ts"),
                ("src/b.ts", "src/c.ts"),
                ("src/c.ts", "src/a.ts"),
            ],
        )]);
        // Same 3-file SCC, new internal edge a -> c added between files already in the group.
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
        assert!(comp.passed, "new edge inside same cycle group must not fail: {:?}", comp.failures);
        assert!(comp.failures.is_empty());
        assert_eq!(comp.findings.len(), 1);
        assert_eq!(comp.findings[0].kind, FindingKind::Cycle);
        assert_eq!(comp.findings[0].status, FindingStatus::Worse);
        assert!(!comp.findings[0].failing);
        assert_eq!(
            comp.findings[0].new_cycle_edges,
            vec![CycleEdge {
                from: "src/a.ts".into(),
                to: "src/c.ts".into(),
            }]
        );
    }

    #[test]
    fn cycle_existing_group_gaining_file_fails() {
        // Existing 2-file SCC {a, b} gains file c -> fails.
        let base = report(vec![cycle_finding(
            &["src/a.ts", "src/b.ts"],
            &[("src/a.ts", "src/b.ts"), ("src/b.ts", "src/a.ts")],
        )]);
        let head = report(vec![cycle_finding(
            &["src/a.ts", "src/b.ts", "src/c.ts"],
            &[
                ("src/a.ts", "src/b.ts"),
                ("src/b.ts", "src/c.ts"),
                ("src/c.ts", "src/a.ts"),
            ],
        )]);
        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed);
        assert_eq!(comp.failures.len(), 1);
        assert_eq!(comp.failures[0].kind, FindingKind::Cycle);
        assert_eq!(comp.failures[0].status, FindingStatus::Worse);
        assert!(comp.failures[0].reason.as_deref().unwrap().contains("src/c.ts"));
    }

    #[test]
    fn class_rename_with_rising_cc_fails_even_if_another_file_drops_higher_cc() {
        // OldSvc::handle (18) in svc.ts is renamed to NewSvc::handle (20) in svc.ts,
        // while Other::handle (25) leaves other.ts. Step 2 pairs same-file bare name
        // before Step 3 cross-file cover, so svc.ts MUST fail as worse (18 -> 20).
        let base = report(vec![
            complex_fn("src/svc.ts", "OldSvc::handle", 18),
            complex_fn("src/other.ts", "Other::handle", 25),
        ]);
        let head = report(vec![complex_fn("src/svc.ts", "NewSvc::handle", 20)]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed, "class rename with rising CC must fail");
        assert_eq!(comp.failures.len(), 1);
        assert_eq!(comp.failures[0].status, FindingStatus::Worse);
        assert_eq!(comp.failures[0].file, "src/svc.ts");
        assert_eq!(comp.failures[0].base_symbol.as_deref(), Some("OldSvc::handle"));
        assert_eq!(comp.failures[0].qualified_symbol.as_deref(), Some("NewSvc::handle"));
        assert_eq!(comp.failures[0].base_value, Some(18));
        assert_eq!(comp.failures[0].head_value, Some(20));
    }

    #[test]
    fn same_named_methods_swapping_values_in_same_file_are_told_apart() {
        let base = report(vec![
            complex_fn("src/svc.ts", "Alpha::run", 22),
            complex_fn("src/svc.ts", "Beta::run", 18),
        ]);
        let head = report(vec![
            complex_fn("src/svc.ts", "Alpha::run", 18),
            complex_fn("src/svc.ts", "Beta::run", 22),
        ]);

        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed, "swapped methods must still catch Beta::run worsening 18 -> 22");
        assert_eq!(comp.failures.len(), 1);
        assert_eq!(comp.failures[0].qualified_symbol.as_deref(), Some("Beta::run"));
        assert_eq!(comp.failures[0].status, FindingStatus::Worse);
        assert_eq!(comp.counts.better, 1);
    }

    #[test]
    fn boundary_rule_key_includes_from_to_patterns_so_error_not_hidden_by_warning() {
        // Existing warning rule `src/ui/** -> src/db/**` on edge admin.ts -> secret.ts;
        // head adds a stricter error rule `src/ui/admin/** -> src/db/secret.ts` on the
        // exact same edge with the same (empty) reason. Error MUST NOT be hidden!
        let warn_base = boundary_violation_with_patterns(
            "src/ui/admin.ts",
            "src/db/secret.ts",
            "src/ui/**",
            "src/db/**",
            None,
            Severity::Warning,
        );
        let warn_head = warn_base.clone();
        let err_head = boundary_violation_with_patterns(
            "src/ui/admin.ts",
            "src/db/secret.ts",
            "src/ui/admin*",
            "src/db/secret.ts",
            None,
            Severity::Error,
        );

        let base = report(vec![warn_base]);
        // Put error BEFORE warning to ensure order never lets warning overwrite error.
        let head = report(vec![err_head, warn_head]);
        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp.passed, "new error boundary rule on same edge as warning must fail");
        assert_eq!(comp.failures.len(), 1);
        assert_eq!(comp.failures[0].status, FindingStatus::Introduced);
        assert_eq!(
            comp.failures[0].rule_violation.as_ref().unwrap().from_pattern.as_deref(),
            Some("src/ui/admin*")
        );
    }

    #[test]
    fn god_file_covered_by_departing_equal_or_higher_fanout_moves_and_higher_fails() {
        // 1. Departing god file (fan-out=20) covers arriving god file (fan-out=18) -> moved, PASS.
        let base = report(vec![god_file("src/old_hub.ts", 20)]);
        let head = report(vec![god_file("src/new_hub.ts", 18)]);
        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(comp.passed, "covered god file move must pass: {:?}", comp.failures);
        assert_eq!(comp.counts.moved, 1);
        assert_eq!(comp.findings[0].status, FindingStatus::Moved);
        assert_eq!(comp.findings[0].base_file.as_deref(), Some("src/old_hub.ts"));
        assert_eq!(comp.findings[0].file, "src/new_hub.ts");
        assert_eq!(comp.findings[0].base_value, Some(20));
        assert_eq!(comp.findings[0].head_value, Some(18));

        // 2. Departing god file (fan-out=18) cannot cover arriving god file (fan-out=20) -> FAIL.
        let base2 = report(vec![god_file("src/old_hub.ts", 18)]);
        let head2 = report(vec![god_file("src/new_hub.ts", 20)]);
        let comp2 = compare_reports(&base2, &head2, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp2.passed, "arriving god file with higher fan-out than departing must fail");
        assert_eq!(comp2.failures.len(), 1);
        assert_eq!(comp2.failures[0].status, FindingStatus::Introduced);
        assert_eq!(comp2.failures[0].file, "src/new_hub.ts");
        assert_eq!(comp2.counts.resolved, 1);
    }

    #[test]
    fn only_new_rules_toml_errors_fail_not_inherited_errors() {
        let fn_rule = |file: &str, sym: &str, lines: usize| Finding {
            kind: FindingKind::RuleViolation,
            file: file.into(),
            qualified_symbol: Some(sym.into()),
            start_line: Some(1),
            end_line: Some(lines as u32),
            value: lines,
            threshold: 100,
            cycle: None,
            rule_violation: Some(RuleViolationDetail {
                rule: "max_fn_lines".into(),
                severity: Severity::Error,
                message: format!("{file}:{sym} (lines={lines}; max=100)"),
                target_file: None,
                reason: None,
                from_pattern: None,
                to_pattern: None,
            }),
        };
        let base = report(vec![
            boundary_violation("src/ui/a.ts", "src/db/b.ts", Severity::Error),
            fn_rule("src/big.ts", "work", 110),
        ]);
        let head = report(vec![
            boundary_violation("src/ui/a.ts", "src/db/b.ts", Severity::Error),
            fn_rule("src/big.ts", "work", 120),
        ]);
        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(comp.passed, "inherited rules.toml errors must not fail: {:?}", comp.failures);
    }

    #[test]
    fn anonymous_callback_ordinal_shift_does_not_fail_and_worsening_still_fails() {
        // Adding a simple callback above an existing complex callback shifts
        // `Main > useEffect` -> `Main > useEffect#2` (and nested `Main > useEffect > map`
        // -> `Main > useEffect#2 > map`). Step 2 strips `#n` so unchanged callbacks pass.
        let base = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect", 20),
            complex_fn("src/App.tsx", "Main > useEffect > map", 18),
        ]);
        let head = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect#2", 20),
            complex_fn("src/App.tsx", "Main > useEffect#2 > map", 18),
        ]);
        let comp = compare_reports(&base, &head, &BTreeMap::new(), "T", "M").unwrap();
        assert!(comp.passed, "renumbered anonymous callbacks must not fail: {:?}", comp.failures);
        assert_eq!(comp.counts.unchanged, 2);

        // If the shifted callback ALSO got more complex (20 -> 22), Step 2 catches it as worse!
        let head_worse = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect#2", 22),
            complex_fn("src/App.tsx", "Main > useEffect#2 > map", 18),
        ]);
        let comp_worse = compare_reports(&base, &head_worse, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!comp_worse.passed, "worsened renumbered anonymous callback must fail");
        assert_eq!(comp_worse.failures.len(), 1);
        assert_eq!(comp_worse.failures[0].status, FindingStatus::Worse);
        assert_eq!(comp_worse.failures[0].base_symbol.as_deref(), Some("Main > useEffect"));
        assert_eq!(comp_worse.failures[0].qualified_symbol.as_deref(), Some("Main > useEffect#2"));
        assert_eq!(comp_worse.failures[0].base_value, Some(20));
        assert_eq!(comp_worse.failures[0].head_value, Some(22));
    }

    #[test]
    fn sibling_callbacks_ignore_ordinal_numbers_in_group_matching() {
        let cog_fn = |file: &str, sym: &str, cog: usize| Finding {
            kind: FindingKind::CogComplexFunction,
            file: file.into(),
            qualified_symbol: Some(sym.into()),
            start_line: Some(10),
            end_line: Some(50),
            value: cog,
            threshold: 15,
            cycle: None,
            rule_violation: None,
        };
        let rule_cc = |file: &str, sym: &str, cc: usize| Finding {
            kind: FindingKind::RuleViolation,
            file: file.into(),
            qualified_symbol: Some(sym.into()),
            start_line: Some(10),
            end_line: Some(50),
            value: cc,
            threshold: 18,
            cycle: None,
            rule_violation: Some(RuleViolationDetail {
                rule: "max_cc".into(),
                severity: Severity::Error,
                message: format!("{file}:{sym} (cc={cc}; max=18)"),
                target_file: None,
                reason: None,
                from_pattern: None,
                to_pattern: None,
            }),
        };

        // Base has two callbacks: cc 20 (#1) and cc 25 (#2) plus max_cc rule findings.
        let base = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect", 20),
            cog_fn("src/App.tsx", "Main > useEffect", 18),
            rule_cc("src/App.tsx", "Main > useEffect", 20),
            complex_fn("src/App.tsx", "Main > useEffect#2", 25),
            cog_fn("src/App.tsx", "Main > useEffect#2", 30),
            rule_cc("src/App.tsx", "Main > useEffect#2", 25),
        ]);

        // Case 1: base 20 & 25, target 1 (below limit), 20 (#2) & 25 (#3) -> PASSES.
        let head_same = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect#2", 20),
            cog_fn("src/App.tsx", "Main > useEffect#2", 18),
            rule_cc("src/App.tsx", "Main > useEffect#2", 20),
            complex_fn("src/App.tsx", "Main > useEffect#3", 25),
            cog_fn("src/App.tsx", "Main > useEffect#3", 30),
            rule_cc("src/App.tsx", "Main > useEffect#3", 25),
        ]);
        let r1 = compare_reports(&base, &head_same, &BTreeMap::new(), "T", "M").unwrap();
        assert!(r1.passed, "base 20 & 25 vs target 1, 20 & 25 must pass: {:?}", r1.failures);
        assert_eq!(r1.counts.unchanged, 6);

        // Case 2: base 20 & 25, target 1, 20 (#2) & 27 (#3) -> FAILS as `worse` (25 -> 27).
        let head_worse = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect#2", 20),
            cog_fn("src/App.tsx", "Main > useEffect#2", 18),
            complex_fn("src/App.tsx", "Main > useEffect#3", 27),
            cog_fn("src/App.tsx", "Main > useEffect#3", 32),
        ]);
        let r2 = compare_reports(&base, &head_worse, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!r2.passed, "base 20 & 25 vs target 1, 20 & 27 must fail");
        assert_eq!(r2.failures.len(), 1);
        assert_eq!(r2.failures[0].status, FindingStatus::Worse);
        assert_eq!(r2.failures[0].base_value, Some(25));
        assert_eq!(r2.failures[0].head_value, Some(27));

        // Case 3: base 20 & 25, target 1, 23 (#2) & 20 (#3) -> PASSES (20 unchanged, 25 -> 23 better).
        let head_better = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect#2", 23),
            cog_fn("src/App.tsx", "Main > useEffect#2", 26),
            complex_fn("src/App.tsx", "Main > useEffect#3", 20),
            cog_fn("src/App.tsx", "Main > useEffect#3", 18),
        ]);
        let r3 = compare_reports(&base, &head_better, &BTreeMap::new(), "T", "M").unwrap();
        assert!(r3.passed, "base 20 & 25 vs target 1, 23 & 20 must pass: {:?}", r3.failures);
    }

    #[test]
    fn sibling_callbacks_tie_break_on_equal_cc_and_cog() {
        let cog_fn = |file: &str, sym: &str, cog: usize| Finding {
            kind: FindingKind::CogComplexFunction,
            file: file.into(),
            qualified_symbol: Some(sym.into()),
            start_line: Some(10),
            end_line: Some(50),
            value: cog,
            threshold: 15,
            cycle: None,
            rule_violation: None,
        };
        // Equal cc (20) tie-broken by equal (cc, cog) first:
        // base (20, cog=18) & (20, cog=30) vs target (20, cog=30) & (22, cog=20).
        let base_tie = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect", 20),
            cog_fn("src/App.tsx", "Main > useEffect", 18),
            complex_fn("src/App.tsx", "Main > useEffect#2", 20),
            cog_fn("src/App.tsx", "Main > useEffect#2", 30),
        ]);
        let head_tie = report(vec![
            complex_fn("src/App.tsx", "Main > useEffect#2", 20),
            cog_fn("src/App.tsx", "Main > useEffect#2", 30),
            complex_fn("src/App.tsx", "Main > useEffect#3", 22),
            cog_fn("src/App.tsx", "Main > useEffect#3", 20),
        ]);
        let r4 = compare_reports(&base_tie, &head_tie, &BTreeMap::new(), "T", "M").unwrap();
        assert!(!r4.passed);
        assert_eq!(r4.failures.len(), 1);
        assert_eq!(r4.failures[0].status, FindingStatus::Worse);
        assert_eq!(r4.failures[0].base_symbol.as_deref(), Some("Main > useEffect"));
        assert_eq!(r4.failures[0].qualified_symbol.as_deref(), Some("Main > useEffect#3"));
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
