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
//! - A removed `.sentrux/rules.toml`, since then no boundary or threshold rule ran
//!
//! Everything else is reported without failing the comparison.
//!
//! Known limitations:
//! - Because reports only contain above-threshold functions, a same-bare-named
//!   swap where one function drops below threshold while another crosses above
//!   it matches the crossing function against the departing one.
//! - Sibling anonymous callbacks differing only in `#n` have no stable identity
//!   when callbacks are added or removed above them, so within one file they are
//!   grouped without `#n`, matched on equal measured `(cc, cog)` first, and then
//!   paired from high to low (e.g. base 20 & 25 vs target 1, 23 & 20 passes because
//!   the highest fell from 25 to 23). Reports from before both scores were recorded
//!   omit a score below its threshold; such callbacks are only paired high to low.

mod accept;
mod cycles;
mod files;
mod format;
mod functions;
mod rules;
#[cfg(test)]
mod tests;

pub use self::accept::{parse_acceptances, Acceptance};
pub use self::format::format_compare_text;
pub use crate::analysis::compare_git::{run_git_compare, GitCompareRequest};

use self::cycles::compare_cycles;
use self::files::{compare_file_findings, compare_god_files};
use self::functions::{build_complexity_index, compare_function_findings, FuncContext};
use self::rules::{compare_rule_violations, rules_file_loss};
use super::advisor::{AdviceReport, AdviceSummary, Finding, FindingKind, RuleViolationDetail};
use super::cycles::{CycleDetail, CycleEdge};
use crate::analysis::scanner::common::{canonicalize_excludes, ScanCoverage};
use crate::REPORT_SCHEMA_VERSION;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    /// Whether the tree had a `.sentrux/rules.toml`. `None` in older reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_rules_toml: Option<bool>,
    /// Whether that file checks anything; `None` if unknown, missing or unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_active_rules: Option<bool>,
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
            has_rules_toml: report.has_rules_toml,
            has_active_rules: report.has_active_rules,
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
    /// A partial clone lacks file contents that could not be fetched.
    PartialCloneMissingBlobs { detail: String },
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
            CompareError::PartialCloneMissingBlobs { detail } => write!(
                f,
                "this repository is a partial clone (`git clone --filter`) and promisor blobs of the compared commits are missing: {detail}; check the access to the remote, or fetch all file contents with `git fetch --refetch --no-filter`"
            ),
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

    // 5. A removed or emptied rules.toml fails: no boundary or threshold rule ran.
    findings.extend(rules_file_loss(base, head));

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
