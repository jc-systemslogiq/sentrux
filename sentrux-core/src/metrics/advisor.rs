//! Architecture advisor reports for CLI and agent consumption.

use super::arch::ArchReport;
use super::git_debt;
use super::rules::Severity;
use super::{CycleDetail, FileMetric, FuncMetric, HealthReport};
use crate::core::snapshot::{flatten_files_ref, Snapshot};
use crate::{GIT_COMMIT, REPORT_SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum AdviceCategory {
    GodFile,
    Hotspot,
    Cycle,
    ComplexFunction,
    LongFunction,
}

impl AdviceCategory {
    pub fn label(&self) -> &'static str {
        match self {
            AdviceCategory::GodFile => "god_file",
            AdviceCategory::Hotspot => "hotspot",
            AdviceCategory::Cycle => "cycle",
            AdviceCategory::ComplexFunction => "complex_function",
            AdviceCategory::LongFunction => "long_function",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    Cycle,
    GodFile,
    Hotspot,
    LargeFile,
    ComplexFunction,
    LongFunction,
    CogComplexFunction,
    HighParamFunction,
    RuleViolation,
}

/// Details for an atomic `.sentrux/rules.toml` violation finding.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuleViolationDetail {
    /// Rule identifier (e.g. `"boundary"`, `"layer_direction"`, `"max_cc"`, `"language.python.max_cog"`).
    pub rule: String,
    /// Configured severity (`"error"` or `"warning"`).
    pub severity: Severity,
    /// Human-readable description of the violation.
    pub message: String,
    /// Target file for directed edge violations (`boundary`, `layer_direction`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
    /// Optional rule reason or sub-identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Source glob pattern for `boundary` rules (part of the rule identity key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_pattern: Option<String>,
    /// Target glob pattern for `boundary` rules (part of the rule identity key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_pattern: Option<String>,
}

/// A single un-merged, un-truncated structural finding for machine comparison across runs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Finding {
    pub kind: FindingKind,
    pub file: String,
    pub qualified_symbol: Option<String>,
    pub start_line: Option<u32>,
    pub end_line: Option<u32>,
    pub value: usize,
    pub threshold: usize,
    /// Measured cyclomatic complexity of the function, also when it is below the
    /// reporting threshold. `None` for other findings and in older reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<usize>,
    /// Measured cognitive complexity of the function, like `cc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cog: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle: Option<CycleDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_violation: Option<RuleViolationDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdviceSummary {
    pub quality_signal: u32,
    pub coupling_score: f64,
    pub cycle_count: usize,
    pub god_file_count: usize,
    pub hotspot_count: usize,
    pub complex_function_count: usize,
    pub cog_complex_function_count: usize,
    pub long_function_count: usize,
    pub max_depth: u32,
    /// One longest dependency chain, from the highest file down to a leaf.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub max_depth_path: Vec<String>,
    pub main_sequence_distance: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdviceTarget {
    pub category: AdviceCategory,
    pub path: String,
    pub symbol: Option<String>,
    pub priority: f64,
    pub evidence: BTreeMap<String, serde_json::Value>,
    pub suggested_actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdviceReport {
    pub schema_version: u32,
    pub analyzer_commit: String,
    pub excludes: Vec<String>,
    pub summary: AdviceSummary,
    pub targets: Vec<AdviceTarget>,
    pub cycles: Vec<Vec<String>>,
    pub type_cycles: Vec<CycleDetail>,
    pub findings: Vec<Finding>,
    /// Whether the scanned tree had a `.sentrux/rules.toml`; `None` if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_rules_toml: Option<bool>,
    /// Whether that file checks anything; `None` if unknown, missing or unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_active_rules: Option<bool>,
    /// Targets weighted by git history; only with `sentrux debt --with-git`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<git_debt::GitDebtReport>,
}

impl AdviceReport {
    /// Add the targets weighted by the git history of the last `lookback_days` days.
    pub fn add_git_history(
        &mut self,
        root: &std::path::Path,
        snapshot: &Snapshot,
        lookback_days: u32,
        limit: usize,
    ) -> Result<(), String> {
        self.git = Some(git_debt::build_git_debt_report(root, snapshot, lookback_days, limit)?);
        Ok(())
    }

    /// The text of the part from `add_git_history`; empty without it.
    pub fn git_history_text(&self) -> String {
        self.git.as_ref().map(git_debt::format_git_debt_text).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionDetail {
    pub name: String,
    pub cyclomatic_complexity: Option<u32>,
    pub lines: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileDetailReport {
    pub path: String,
    pub found: bool,
    pub language: Option<String>,
    pub lines: Option<u32>,
    pub functions: Vec<FunctionDetail>,
    pub imports: Vec<String>,
    pub imported_by: Vec<String>,
    pub blast_radius: Option<u32>,
}

#[derive(Debug, Clone, Default)]
pub struct AdviceParts {
    pub quality_signal: f64,
    pub coupling_score: f64,
    pub cycle_count: usize,
    pub max_depth: u32,
    pub max_depth_path: Vec<String>,
    pub god_files: Vec<FileMetric>,
    pub hotspot_files: Vec<FileMetric>,
    pub long_files: Vec<FileMetric>,
    pub complex_functions: Vec<FuncMetric>,
    pub long_functions: Vec<FuncMetric>,
    pub cog_complex_functions: Vec<FuncMetric>,
    pub high_param_functions: Vec<FuncMetric>,
    pub cycles: Vec<Vec<String>>,
    pub cycle_details: Vec<CycleDetail>,
    pub type_cycles: Vec<CycleDetail>,
    pub rule_violations: Vec<Finding>,
    pub excludes: Vec<String>,
    pub limit: usize,
}

pub fn build_advice_report(
    health: &HealthReport,
    arch: &ArchReport,
    limit: usize,
) -> AdviceReport {
    build_advice_report_with_rules(health, arch, limit, Vec::new(), Vec::new())
}

pub fn build_advice_report_with_rules(
    health: &HealthReport,
    arch: &ArchReport,
    limit: usize,
    excludes: Vec<String>,
    rule_violations: Vec<Finding>,
) -> AdviceReport {
    let cycle_paths: Vec<Vec<String>> = if !health.cycles.is_empty() {
        health.cycles.iter().map(|c| c.path.clone()).collect()
    } else {
        health.circular_dep_files.clone()
    };

    let mut report = build_advice_report_from_parts(AdviceParts {
        quality_signal: health.quality_signal,
        coupling_score: health.coupling_score,
        cycle_count: health.circular_dep_count,
        max_depth: health.max_depth,
        max_depth_path: health.max_depth_path.clone(),
        god_files: health.god_files.clone(),
        hotspot_files: health.hotspot_files.clone(),
        long_files: health.long_files.clone(),
        complex_functions: health.complex_functions.clone(),
        long_functions: health.long_functions.clone(),
        cog_complex_functions: health.cog_complex_functions.clone(),
        high_param_functions: health.high_param_functions.clone(),
        cycles: cycle_paths,
        cycle_details: health.cycles.clone(),
        type_cycles: health.type_cycles.clone(),
        rule_violations,
        excludes,
        limit,
    })
    .with_main_sequence_distance(if arch.distance_metrics.is_empty() {
        None
    } else {
        Some(round2(arch.avg_distance))
    });
    fill_measured_scores(&mut report.findings, health);
    report
}

type FuncKey<'a> = (&'a str, &'a str, u32, u32);

/// Index a measured value per function. Functions that share file, name and
/// lines but not the value cannot be told apart and map to `None`.
fn index_func_values(items: &[FuncMetric]) -> HashMap<FuncKey<'_>, Option<usize>> {
    let mut map: HashMap<FuncKey<'_>, Option<usize>> = HashMap::new();
    for m in items {
        let value = Some(m.value as usize);
        map.entry((&m.file, func_symbol(m), m.start_line, m.end_line))
            .and_modify(|known| {
                if *known != value {
                    *known = None;
                }
            })
            .or_insert(value);
    }
    map
}

/// Add both measured complexity scores to every function finding, so that a
/// comparison knows the score that is below its reporting threshold.
fn fill_measured_scores(findings: &mut [Finding], health: &HealthReport) {
    let ccs = index_func_values(&health.all_function_ccs);
    let cogs = index_func_values(&health.all_function_cogs);
    for f in findings {
        let Some(symbol) = f.qualified_symbol.as_deref() else {
            continue;
        };
        let key = (
            f.file.as_str(),
            symbol,
            f.start_line.unwrap_or(0),
            f.end_line.unwrap_or(0),
        );
        let cc = ccs.get(&key).copied().flatten();
        let cog = cogs.get(&key).copied().flatten();
        f.cc = if f.kind == FindingKind::ComplexFunction { Some(f.value) } else { cc };
        f.cog = if f.kind == FindingKind::CogComplexFunction { Some(f.value) } else { cog };
    }
}

/// The qualified name of a function, or its plain name if it has none.
fn func_symbol(metric: &FuncMetric) -> &str {
    if metric.qualified_func.is_empty() {
        &metric.func
    } else {
        &metric.qualified_func
    }
}

pub fn build_advice_report_from_parts(parts: AdviceParts) -> AdviceReport {
    let limit = parts.limit.max(1);
    let mut index: HashMap<String, AdviceTarget> = HashMap::new();
    let complex_by_file = max_func_values(&parts.complex_functions);
    let long_by_file = max_func_values(&parts.long_functions);

    for metric in &parts.god_files {
        let mut evidence = BTreeMap::new();
        evidence.insert("fan_out".into(), serde_json::json!(metric.value));
        if let Some(cc) = complex_by_file.get(&metric.path) {
            evidence.insert("max_cyclomatic_complexity".into(), serde_json::json!(cc));
        }
        if let Some(lines) = long_by_file.get(&metric.path) {
            evidence.insert("max_function_lines".into(), serde_json::json!(lines));
        }
        upsert_target(&mut index, AdviceTarget {
            category: AdviceCategory::GodFile,
            path: metric.path.clone(),
            symbol: None,
            priority: metric.value as f64
                + complex_by_file.get(&metric.path).copied().unwrap_or(0) as f64 * 0.25,
            evidence,
            suggested_actions: vec![
                "Split orchestration from leaf behavior".into(),
                "Move stable interfaces into a smaller module".into(),
                "Add characterization tests before extracting code".into(),
            ],
        });
    }

    for metric in &parts.hotspot_files {
        let mut evidence = BTreeMap::new();
        evidence.insert("fan_in".into(), serde_json::json!(metric.value));
        upsert_target(&mut index, AdviceTarget {
            category: AdviceCategory::Hotspot,
            path: metric.path.clone(),
            symbol: None,
            priority: metric.value as f64 * 1.2,
            evidence,
            suggested_actions: vec![
                "Stabilize public API before changing internals".into(),
                "Prefer adapter seams over direct consumers".into(),
            ],
        });
    }

    for metric in &parts.complex_functions {
        let mut evidence = BTreeMap::new();
        evidence.insert("cyclomatic_complexity".into(), serde_json::json!(metric.value));
        upsert_target(&mut index, AdviceTarget {
            category: AdviceCategory::ComplexFunction,
            path: metric.file.clone(),
            symbol: Some(metric.func.clone()),
            priority: metric.value as f64,
            evidence,
            suggested_actions: vec![
                "Extract named decision branches".into(),
                "Separate IO, validation, and transformation logic".into(),
            ],
        });
    }

    for metric in &parts.long_functions {
        let mut evidence = BTreeMap::new();
        evidence.insert("function_lines".into(), serde_json::json!(metric.value));
        upsert_target(&mut index, AdviceTarget {
            category: AdviceCategory::LongFunction,
            path: metric.file.clone(),
            symbol: Some(metric.func.clone()),
            priority: metric.value as f64 / 10.0,
            evidence,
            suggested_actions: vec![
                "Extract cohesive helper functions".into(),
                "Move state setup away from command logic".into(),
            ],
        });
    }

    let mut targets: Vec<AdviceTarget> = index.into_values().collect();
    targets.sort_by(|a, b| {
        b.priority
            .partial_cmp(&a.priority)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.symbol.cmp(&b.symbol))
            .then_with(|| a.category.cmp(&b.category))
    });
    targets.truncate(limit);

    let findings = build_complete_findings(&parts);
    let cycles: Vec<Vec<String>> = if !parts.cycle_details.is_empty() {
        parts.cycle_details.iter().take(limit).map(|c| c.path.clone()).collect()
    } else {
        parts.cycles.into_iter().take(limit).collect()
    };

    AdviceReport {
        schema_version: REPORT_SCHEMA_VERSION,
        analyzer_commit: GIT_COMMIT.to_string(),
        excludes: parts.excludes,
        summary: AdviceSummary {
            quality_signal: score(parts.quality_signal),
            coupling_score: round2(parts.coupling_score),
            cycle_count: parts.cycle_count,
            god_file_count: parts.god_files.len(),
            hotspot_count: parts.hotspot_files.len(),
            complex_function_count: parts.complex_functions.len(),
            cog_complex_function_count: parts.cog_complex_functions.len(),
            long_function_count: parts.long_functions.len(),
            max_depth: parts.max_depth,
            max_depth_path: parts.max_depth_path,
            main_sequence_distance: None,
        },
        targets,
        cycles,
        type_cycles: parts.type_cycles,
        findings,
        has_rules_toml: None,
        has_active_rules: None,
        git: None,
    }
}

fn build_complete_findings(parts: &AdviceParts) -> Vec<Finding> {
    let mut findings = Vec::new();

    if !parts.cycle_details.is_empty() {
        for detail in &parts.cycle_details {
            let file = detail
                .path
                .first()
                .or_else(|| detail.members.first())
                .cloned()
                .unwrap_or_default();
            findings.push(Finding {
                kind: FindingKind::Cycle,
                file,
                qualified_symbol: None,
                start_line: None,
                end_line: None,
                value: detail.members.len(),
                threshold: 0,
                cc: None,
                cog: None,
                cycle: Some(detail.clone()),
                rule_violation: None,
            });
        }
    } else {
        for members in &parts.cycles {
            let mut sorted_members = members.clone();
            sorted_members.sort();
            sorted_members.dedup();
            let file = members
                .first()
                .or_else(|| sorted_members.first())
                .cloned()
                .unwrap_or_default();
            findings.push(Finding {
                kind: FindingKind::Cycle,
                file,
                qualified_symbol: None,
                start_line: None,
                end_line: None,
                value: sorted_members.len(),
                threshold: 0,
                cc: None,
                cog: None,
                cycle: Some(CycleDetail {
                    path: members.clone(),
                    members: sorted_members,
                    cut_edges: Vec::new(),
                    edges: Vec::new(),
                }),
                rule_violation: None,
            });
        }
    }

    push_file_findings(&mut findings, FindingKind::GodFile, &parts.god_files);
    push_file_findings(&mut findings, FindingKind::Hotspot, &parts.hotspot_files);
    push_file_findings(&mut findings, FindingKind::LargeFile, &parts.long_files);
    push_func_findings(&mut findings, FindingKind::ComplexFunction, &parts.complex_functions);
    push_func_findings(&mut findings, FindingKind::LongFunction, &parts.long_functions);
    push_func_findings(&mut findings, FindingKind::CogComplexFunction, &parts.cog_complex_functions);
    push_func_findings(&mut findings, FindingKind::HighParamFunction, &parts.high_param_functions);
    findings.extend(parts.rule_violations.iter().cloned());

    findings.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.qualified_symbol.cmp(&b.qualified_symbol))
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.end_line.cmp(&b.end_line))
            .then_with(|| b.value.cmp(&a.value))
            .then_with(|| a.threshold.cmp(&b.threshold))
            .then_with(|| {
                let ap = a.cycle.as_ref().map(|c| c.path.as_slice()).unwrap_or(&[]);
                let bp = b.cycle.as_ref().map(|c| c.path.as_slice()).unwrap_or(&[]);
                ap.cmp(bp)
            })
            .then_with(|| {
                let am = a.cycle.as_ref().map(|c| c.members.as_slice()).unwrap_or(&[]);
                let bm = b.cycle.as_ref().map(|c| c.members.as_slice()).unwrap_or(&[]);
                am.cmp(bm)
            })
            .then_with(|| a.rule_violation.cmp(&b.rule_violation))
    });

    findings
}

fn push_file_findings(out: &mut Vec<Finding>, kind: FindingKind, items: &[FileMetric]) {
    for metric in items {
        out.push(Finding {
            kind,
            file: metric.path.clone(),
            qualified_symbol: None,
            start_line: None,
            end_line: None,
            value: metric.value,
            threshold: metric.threshold,
            cc: None,
            cog: None,
            cycle: None,
            rule_violation: None,
        });
    }
}

fn push_func_findings(out: &mut Vec<Finding>, kind: FindingKind, items: &[FuncMetric]) {
    for metric in items {
        out.push(Finding {
            kind,
            file: metric.file.clone(),
            qualified_symbol: Some(func_symbol(metric).to_string()),
            start_line: (metric.start_line > 0).then_some(metric.start_line),
            end_line: (metric.end_line > 0).then_some(metric.end_line),
            value: metric.value as usize,
            threshold: metric.threshold as usize,
            cc: None,
            cog: None,
            cycle: None,
            rule_violation: None,
        });
    }
}

pub fn build_file_detail_report(
    snapshot: &Snapshot,
    import_graph: &[crate::core::types::ImportEdge],
    arch: Option<&ArchReport>,
    path: &str,
) -> FileDetailReport {
    let files = flatten_files_ref(&snapshot.root);
    let file = files.iter().find(|node| node.path == path);
    let functions = file
        .and_then(|node| node.sa.as_ref())
        .and_then(|analysis| analysis.functions.as_ref())
        .map(|functions| {
            let mut details: Vec<FunctionDetail> = functions
                .iter()
                .map(|function| FunctionDetail {
                    name: function.n.clone(),
                    cyclomatic_complexity: function.cc,
                    lines: function.ln,
                })
                .collect();
            details.sort_by(|a, b| {
                b.cyclomatic_complexity
                    .unwrap_or(0)
                    .cmp(&a.cyclomatic_complexity.unwrap_or(0))
                    .then_with(|| a.name.cmp(&b.name))
            });
            details
        })
        .unwrap_or_default();

    let mut imports: Vec<String> = import_graph
        .iter()
        .filter(|edge| edge.from_file == path)
        .map(|edge| edge.to_file.clone())
        .collect();
    imports.sort();

    let mut imported_by: Vec<String> = import_graph
        .iter()
        .filter(|edge| edge.to_file == path)
        .map(|edge| edge.from_file.clone())
        .collect();
    imported_by.sort();

    FileDetailReport {
        path: path.into(),
        found: file.is_some(),
        language: file.map(|node| node.lang.clone()),
        lines: file.map(|node| node.lines),
        functions,
        imports,
        imported_by,
        blast_radius: arch.and_then(|report| report.blast_radius.get(path).copied()),
    }
}

impl AdviceReport {
    fn with_main_sequence_distance(mut self, value: Option<f64>) -> Self {
        self.summary.main_sequence_distance = value;
        self
    }
}

fn upsert_target(index: &mut HashMap<String, AdviceTarget>, next: AdviceTarget) {
    let key = format!("{}::{}", next.path, next.symbol.clone().unwrap_or_default());
    match index.get_mut(&key) {
        Some(existing) if next.priority > existing.priority => *existing = next,
        Some(_) => {}
        None => {
            index.insert(key, next);
        }
    }
}

fn max_func_values(metrics: &[FuncMetric]) -> HashMap<String, u32> {
    let mut result = HashMap::new();
    for metric in metrics {
        let entry = result.entry(metric.file.clone()).or_insert(0);
        *entry = (*entry).max(metric.value);
    }
    result
}

fn score(value: f64) -> u32 {
    (value * 10000.0).round() as u32
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::CycleEdge;

    fn file_metric(path: &str, value: usize, threshold: usize) -> FileMetric {
        FileMetric {
            path: path.into(),
            value,
            threshold,
        }
    }

    fn func_metric(
        file: &str,
        func: &str,
        qualified: &str,
        sl: u32,
        el: u32,
        value: u32,
        threshold: u32,
    ) -> FuncMetric {
        FuncMetric {
            file: file.into(),
            func: func.into(),
            qualified_func: qualified.into(),
            start_line: sl,
            end_line: el,
            value,
            threshold,
        }
    }

    #[test]
    fn ranks_complex_god_file_above_plain_fan_out() {
        let report = build_advice_report_from_parts(AdviceParts {
            quality_signal: 0.42,
            coupling_score: 0.31,
            cycle_count: 1,
            max_depth: 8,
            god_files: vec![
                file_metric("src/plain.rs", 18, 15),
                file_metric("src/risky.rs", 16, 15),
            ],
            complex_functions: vec![
                func_metric("src/risky.rs", "run", "run", 10, 45, 91, 20),
            ],
            cycles: vec![vec!["src/a.rs".into(), "src/b.rs".into(), "src/a.rs".into()]],
            limit: 10,
            ..Default::default()
        });

        assert_eq!(report.targets[0].path, "src/risky.rs");
        assert_eq!(report.targets[0].category, AdviceCategory::ComplexFunction);
        assert_eq!(report.targets[0].symbol.as_deref(), Some("run"));
        assert!(report.targets.iter().any(|target| {
            target.path == "src/risky.rs" && target.category == AdviceCategory::GodFile
        }));
        assert!(report.targets[0].priority > report.targets[1].priority);
        assert_eq!(report.summary.quality_signal, 4200);
    }

    #[test]
    fn serializes_advice_report_shape_for_cli_json() {
        let report = build_advice_report_from_parts(AdviceParts {
            quality_signal: 0.42,
            coupling_score: 0.31,
            cycle_count: 1,
            max_depth: 8,
            god_files: vec![file_metric("src/risky.rs", 16, 15)],
            cycles: vec![vec!["src/a.rs".into(), "src/b.rs".into(), "src/a.rs".into()]],
            limit: 10,
            ..Default::default()
        });

        let value = serde_json::to_value(report).unwrap();
        assert_eq!(value["schema_version"], REPORT_SCHEMA_VERSION);
        assert_eq!(value["summary"]["quality_signal"], 4200);
        assert_eq!(value["targets"][0]["category"], "god_file");
        assert!(value["targets"][0]["evidence"]["fan_out"].is_number());
        assert!(value["cycles"].is_array());
        assert!(value["findings"].is_array());
    }

    #[test]
    fn findings_do_not_drop_or_merge_colliding_kinds_or_truncate() {
        let cycle = CycleDetail {
            path: vec!["src/a.ts".into(), "src/c.ts".into(), "src/b.ts".into(), "src/a.ts".into()],
            members: vec!["src/a.ts".into(), "src/b.ts".into(), "src/c.ts".into()],
            cut_edges: vec![CycleEdge {
                from: "src/b.ts".into(),
                to: "src/a.ts".into(),
            }],
            edges: vec![
                CycleEdge { from: "src/a.ts".into(), to: "src/c.ts".into() },
                CycleEdge { from: "src/b.ts".into(), to: "src/a.ts".into() },
                CycleEdge { from: "src/c.ts".into(), to: "src/b.ts".into() },
            ],
        };

        let report = build_advice_report_from_parts(AdviceParts {
            quality_signal: 0.5,
            coupling_score: 0.2,
            cycle_count: 1,
            max_depth: 4,
            god_files: vec![file_metric("src/hub.ts", 20, 15)],
            hotspot_files: vec![file_metric("src/hub.ts", 25, 20)],
            long_files: vec![file_metric("src/hub.ts", 650, 500)],
            complex_functions: vec![
                func_metric("src/service.ts", "handle", "OrderService::handle", 10, 95, 24, 15),
                func_metric("src/service.ts", "handle", "BillingService::handle", 100, 130, 18, 15),
            ],
            long_functions: vec![
                func_metric("src/service.ts", "handle", "OrderService::handle", 10, 95, 86, 50),
            ],
            cycle_details: vec![cycle.clone()],
            limit: 1, // Truncates targets/cycles, must NOT truncate findings
            ..Default::default()
        });

        assert_eq!(report.targets.len(), 1);
        assert_eq!(report.cycles, vec![cycle.path.clone()]);
        assert_eq!(report.findings.len(), 7, "no finding may be dropped, merged, or truncated");

        // Same function appears as both complex_function and long_function with lines and threshold.
        let complex = report
            .findings
            .iter()
            .find(|f| {
                f.kind == FindingKind::ComplexFunction
                    && f.qualified_symbol.as_deref() == Some("OrderService::handle")
            })
            .unwrap();
        assert_eq!(complex.start_line, Some(10));
        assert_eq!(complex.end_line, Some(95));
        assert_eq!(complex.value, 24);
        assert_eq!(complex.threshold, 15);

        let long_fn = report
            .findings
            .iter()
            .find(|f| {
                f.kind == FindingKind::LongFunction
                    && f.qualified_symbol.as_deref() == Some("OrderService::handle")
            })
            .unwrap();
        assert_eq!(long_fn.start_line, Some(10));
        assert_eq!(long_fn.end_line, Some(95));
        assert_eq!(long_fn.value, 86);
        assert_eq!(long_fn.threshold, 50);

        // Same-named function in another class stays distinct via qualified_symbol.
        assert!(report.findings.iter().any(|f| {
            f.kind == FindingKind::ComplexFunction
                && f.qualified_symbol.as_deref() == Some("BillingService::handle")
                && f.start_line == Some(100)
        }));

        // Same file as god_file, hotspot, and large_file produces three separate findings.
        assert!(report.findings.iter().any(|f| f.kind == FindingKind::GodFile && f.file == "src/hub.ts"));
        assert!(report.findings.iter().any(|f| f.kind == FindingKind::Hotspot && f.file == "src/hub.ts"));
        assert!(report.findings.iter().any(|f| f.kind == FindingKind::LargeFile && f.file == "src/hub.ts"));

        // Cycle finding carries real directed path, all members, and a cut.
        let cycle_finding = report
            .findings
            .iter()
            .find(|f| f.kind == FindingKind::Cycle)
            .unwrap();
        assert_eq!(cycle_finding.value, 3);
        assert_eq!(cycle_finding.threshold, 0);
        assert_eq!(cycle_finding.cycle.as_ref(), Some(&cycle));
    }

    #[test]
    fn findings_order_is_deterministic_across_input_permutations() {
        let f1 = func_metric("src/b.ts", "run", "Beta::run", 20, 80, 20, 15);
        let f2 = func_metric("src/a.ts", "run", "Alpha::run", 5, 70, 20, 15);
        let g1 = file_metric("src/z.ts", 18, 15);
        let g2 = file_metric("src/a.ts", 18, 15);

        let r1 = build_advice_report_from_parts(AdviceParts {
            god_files: vec![g1.clone(), g2.clone()],
            complex_functions: vec![f1.clone(), f2.clone()],
            limit: 10,
            ..Default::default()
        });
        let r2 = build_advice_report_from_parts(AdviceParts {
            god_files: vec![g2, g1],
            complex_functions: vec![f2, f1],
            limit: 10,
            ..Default::default()
        });

        assert_eq!(
            serde_json::to_string(&r1).unwrap(),
            serde_json::to_string(&r2).unwrap()
        );
    }

    #[test]
    fn file_detail_reports_missing_file() {
        let snapshot = crate::metrics::test_helpers::snap_with_edges(vec![], vec![]);
        let detail = build_file_detail_report(&snapshot, &[], None, "src/missing.rs");
        assert_eq!(detail.path, "src/missing.rs");
        assert!(!detail.found);
        assert!(detail.imports.is_empty());
        assert!(detail.imported_by.is_empty());
    }

    #[test]
    fn file_detail_reports_functions_edges_and_blast_radius() {
        let mut target = crate::metrics::test_helpers::file("src/target.rs");
        target.lines = 42;
        target.sa = Some(crate::core::types::StructuralAnalysis {
            functions: Some(vec![crate::core::types::FuncInfo {
                n: "run".into(),
                qn: None,
                sl: 1,
                el: 12,
                ln: 12,
                cc: Some(7),
                cog: None,
                pc: None,
                bh: None,
                d: None,
                co: None,
                is_public: false,
                is_method: false,
                is_anonymous: false,
            }]),
            cls: None,
            imp: None,
            co: None,
            tags: None,
            comment_lines: None, imp_sites: Vec::new(),
        });
        let edges = vec![
            crate::metrics::test_helpers::edge("src/target.rs", "src/dep.rs"),
            crate::metrics::test_helpers::edge("src/caller.rs", "src/target.rs"),
        ];
        let snapshot = crate::metrics::test_helpers::snap_with_edges(
            edges.clone(),
            vec![
                target,
                crate::metrics::test_helpers::file("src/dep.rs"),
                crate::metrics::test_helpers::file("src/caller.rs"),
            ],
        );
        let arch = crate::metrics::arch::compute_arch(&snapshot);

        let detail = build_file_detail_report(
            &snapshot,
            &snapshot.import_graph,
            Some(&arch),
            "src/target.rs",
        );

        assert!(detail.found);
        assert_eq!(detail.lines, Some(42));
        assert_eq!(detail.functions[0].name, "run");
        assert_eq!(detail.functions[0].cyclomatic_complexity, Some(7));
        assert_eq!(detail.functions[0].lines, 12);
        assert_eq!(detail.imports, vec!["src/dep.rs"]);
        assert_eq!(detail.imported_by, vec!["src/caller.rs"]);
        assert_eq!(detail.blast_radius, Some(1));
    }
}
