//! Individual rule-check helpers for the architecture rules engine.
//!
//! Extracted from rules.rs to keep each file under 500 lines.
//! Each function checks one constraint and returns violations (if any).

use crate::metrics::arch::ArchReport;
use crate::metrics::types::{FileMetric, FuncMetric, HealthReport};
use serde::{Deserialize, Serialize};

/// Structural constraints parsed from `.sentrux/rules.toml`.
/// Each field is optional — only set constraints are checked.
///
/// Two levels of gating:
///   1. Root cause gates — minimum per-dimension scores (0.0-1.0)
///   2. Specific limits — hard engineering constraints on individual metrics
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Constraints {
    // ── Root cause gates (minimum scores, 0.0-1.0) ──
    /// Required minimum quality signal (geometric mean of 5 root causes)
    pub min_quality: Option<f64>,
    /// Required minimum modularity score (Newman's Q normalized)
    pub min_modularity: Option<f64>,
    /// Required minimum acyclicity score (1.0 = zero cycles)
    pub min_acyclicity: Option<f64>,
    /// Required minimum depth score (1.0 = shallow)
    pub min_depth: Option<f64>,
    /// Required minimum equality score (1.0 = evenly distributed complexity)
    pub min_equality: Option<f64>,
    /// Required minimum redundancy score (1.0 = no dead/duplicate code)
    pub min_redundancy: Option<f64>,

    // ── Specific engineering limits ──
    /// Required maximum coupling score (e.g., 0.35)
    pub max_coupling_score: Option<f64>,
    /// Maximum allowed circular dependency cycles
    pub max_cycles: Option<usize>,
    /// Maximum cyclomatic complexity per function
    pub max_cc: Option<u32>,
    /// Maximum cognitive complexity per function
    pub max_cog: Option<u32>,
    /// Maximum lines per file
    pub max_file_lines: Option<u32>,
    /// Maximum lines per function
    pub max_fn_lines: Option<u32>,
    /// Whether god files (fan-out > threshold) are forbidden
    #[serde(default)]
    pub no_god_files: bool,
    /// Maximum allowed upward dependency violations
    pub max_upward_violations: Option<usize>,

    /// Severity for constraint violations ("error" or "warning", default "error").
    #[serde(default)]
    pub severity: Severity,
}

/// Per-language constraint overrides parsed from `[language.<name>.constraints]`.
///
/// Only file- and function-scoped limits are supported per language;
/// repository-wide graph and root-cause thresholds belong in `[constraints]`.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct LanguageConstraintOverrides {
    /// Maximum cyclomatic complexity per function in this language
    pub max_cc: Option<u32>,
    /// Maximum cognitive complexity per function in this language
    pub max_cog: Option<u32>,
    /// Maximum lines per file in this language
    pub max_file_lines: Option<u32>,
    /// Maximum lines per function in this language
    pub max_fn_lines: Option<u32>,
    /// Override whether god files are forbidden in this language
    pub no_god_files: Option<bool>,
    /// Optional severity override for this language's constraint violations
    pub severity: Option<Severity>,
}

impl Constraints {
    /// Count how many constraint thresholds are actively set.
    pub fn count_active(&self) -> usize {
        let mut n = 0;
        if self.min_quality.is_some() { n += 1; }
        if self.min_modularity.is_some() { n += 1; }
        if self.min_acyclicity.is_some() { n += 1; }
        if self.min_depth.is_some() { n += 1; }
        if self.min_equality.is_some() { n += 1; }
        if self.min_redundancy.is_some() { n += 1; }
        if self.max_coupling_score.is_some() { n += 1; }
        if self.max_cycles.is_some() { n += 1; }
        if self.max_cc.is_some() { n += 1; }
        if self.max_cog.is_some() { n += 1; }
        if self.max_file_lines.is_some() { n += 1; }
        if self.max_fn_lines.is_some() { n += 1; }
        if self.no_god_files { n += 1; }
        if self.max_upward_violations.is_some() { n += 1; }
        n
    }

    /// Merge another full constraint set into this constraint set.
    pub fn merge(&self, override_with: &Constraints) -> Constraints {
        Constraints {
            min_quality: override_with.min_quality.or(self.min_quality),
            min_modularity: override_with.min_modularity.or(self.min_modularity),
            min_acyclicity: override_with.min_acyclicity.or(self.min_acyclicity),
            min_depth: override_with.min_depth.or(self.min_depth),
            min_equality: override_with.min_equality.or(self.min_equality),
            min_redundancy: override_with.min_redundancy.or(self.min_redundancy),
            max_coupling_score: override_with.max_coupling_score.or(self.max_coupling_score),
            max_cycles: override_with.max_cycles.or(self.max_cycles),
            max_cc: override_with.max_cc.or(self.max_cc),
            max_cog: override_with.max_cog.or(self.max_cog),
            max_file_lines: override_with.max_file_lines.or(self.max_file_lines),
            max_fn_lines: override_with.max_fn_lines.or(self.max_fn_lines),
            no_god_files: override_with.no_god_files || self.no_god_files,
            max_upward_violations: override_with.max_upward_violations.or(self.max_upward_violations),
            severity: override_with.severity,
        }
    }

    /// Merge language-specific per-file/per-function overrides into this constraint set.
    pub fn merge_language_overrides(&self, override_with: &LanguageConstraintOverrides) -> Constraints {
        Constraints {
            min_quality: self.min_quality,
            min_modularity: self.min_modularity,
            min_acyclicity: self.min_acyclicity,
            min_depth: self.min_depth,
            min_equality: self.min_equality,
            min_redundancy: self.min_redundancy,
            max_coupling_score: self.max_coupling_score,
            max_cycles: self.max_cycles,
            max_cc: override_with.max_cc.or(self.max_cc),
            max_cog: override_with.max_cog.or(self.max_cog),
            max_file_lines: override_with.max_file_lines.or(self.max_file_lines),
            max_fn_lines: override_with.max_fn_lines.or(self.max_fn_lines),
            no_god_files: override_with.no_god_files.unwrap_or(self.no_god_files),
            max_upward_violations: self.max_upward_violations,
            severity: override_with.severity.unwrap_or(self.severity),
        }
    }
}

/// Result of running all architecture rules against a codebase.
#[derive(Debug, Clone)]
pub struct RuleCheckResult {
    /// Whether all checked rules passed (no `Severity::Error` violations)
    pub passed: bool,
    /// List of rule violations found (errors and warnings)
    pub violations: Vec<RuleViolation>,
    /// Number of rules that were checked
    pub rules_checked: usize,
}

/// A single rule violation with context about what failed.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RuleViolation {
    /// Rule name (e.g., "max_cycles", "no_god_files", "boundary")
    pub rule: String,
    /// Severity level (error or warning)
    pub severity: Severity,
    /// Human-readable violation description
    pub message: String,
    /// Files involved in the violation
    pub files: Vec<String>,
}

/// Severity level for rule violations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// Hard failure — the gate should reject
    #[default]
    Error,
    /// Soft failure — informational, does not block the gate
    Warning,
}

/// Check minimum quality signal.
pub fn check_min_quality(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    let min_quality = c.min_quality?;
    if health.quality_signal < min_quality {
        Some(RuleViolation {
            rule: "min_quality".into(),
            severity: c.severity,
            message: format!("Quality signal {:.2} below minimum required {:.2}", health.quality_signal, min_quality),
            files: vec![],
        })
    } else {
        None
    }
}

/// Check maximum coupling score.
pub fn check_max_coupling(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    let max_coupling = c.max_coupling_score?;
    if health.coupling_score > max_coupling {
        Some(RuleViolation {
            rule: "max_coupling_score".into(),
            severity: c.severity,
            message: format!("Coupling score {:.2} exceeds maximum allowed {:.2}", health.coupling_score, max_coupling),
            files: vec![],
        })
    } else {
        None
    }
}

/// Check circular dependency count.
pub fn check_max_cycles(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    let max_cycles = c.max_cycles?;
    if health.circular_dep_count > max_cycles {
        let mut files: Vec<String> = health.circular_dep_files.iter().flatten().cloned().collect();
        files.sort();
        files.dedup();
        Some(RuleViolation {
            rule: "max_cycles".into(),
            severity: c.severity,
            message: format!("Found {} circular dependencies, maximum allowed is {}", health.circular_dep_count, max_cycles),
            files,
        })
    } else {
        None
    }
}

/// Check maximum cyclomatic complexity per function.
/// Uses `all_function_ccs` (unfiltered) so user thresholds stricter than the
/// hardcoded CC_THRESHOLD_HIGH (15) are correctly enforced.
pub fn check_max_cc(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    let max_cc = c.max_cc?;
    check_max_cc_filtered("max_cc", None, max_cc, c.severity, &health.all_function_ccs, |_| true)
}

/// Check maximum cyclomatic complexity for a filtered subset of functions.
pub(crate) fn check_max_cc_filtered(
    rule: &str,
    lang_label: Option<&str>,
    max_cc: u32,
    severity: Severity,
    funcs: &[FuncMetric],
    mut include: impl FnMut(&FuncMetric) -> bool,
) -> Option<RuleViolation> {
    let mut over: Vec<_> = funcs
        .iter()
        .filter(|f| include(f) && f.value > max_cc)
        .collect();
    if !over.is_empty() {
        over.sort_by(|a, b| {
            b.value
                .cmp(&a.value)
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.func.cmp(&b.func))
        });
        let subject = match lang_label {
            Some(lang) => format!("{lang} function(s)"),
            None => "function(s)".to_string(),
        };
        Some(RuleViolation {
            rule: rule.into(),
            severity,
            message: format!("{} {subject} exceed max cyclomatic complexity of {}", over.len(), max_cc),
            files: over.iter().map(|f| format!("{}:{} (cc={})", f.file, f.func, f.value)).collect(),
        })
    } else {
        None
    }
}

/// Check maximum cognitive complexity per function.
/// Uses `all_function_cogs` (unfiltered) so user thresholds stricter than the
/// default cog threshold (15) are correctly enforced.
pub fn check_max_cog(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    let max_cog = c.max_cog?;
    check_max_cog_filtered("max_cog", None, max_cog, c.severity, &health.all_function_cogs, |_| true)
}

/// Check maximum cognitive complexity for a filtered subset of functions.
pub(crate) fn check_max_cog_filtered(
    rule: &str,
    lang_label: Option<&str>,
    max_cog: u32,
    severity: Severity,
    funcs: &[FuncMetric],
    mut include: impl FnMut(&FuncMetric) -> bool,
) -> Option<RuleViolation> {
    let mut over: Vec<_> = funcs
        .iter()
        .filter(|f| include(f) && f.value > max_cog)
        .collect();
    if !over.is_empty() {
        over.sort_by(|a, b| {
            b.value
                .cmp(&a.value)
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.func.cmp(&b.func))
        });
        let subject = match lang_label {
            Some(lang) => format!("{lang} function(s)"),
            None => "function(s)".to_string(),
        };
        Some(RuleViolation {
            rule: rule.into(),
            severity,
            message: format!("{} {subject} exceed max cognitive complexity of {}", over.len(), max_cog),
            files: over.iter().map(|f| format!("{}:{} (cog={})", f.file, f.func, f.value)).collect(),
        })
    } else {
        None
    }
}

/// Check maximum file length in lines.
/// Uses `all_file_lines` (unfiltered) so user thresholds stricter than the
/// hardcoded LARGE_FILE_THRESHOLD (500) are correctly enforced.
pub fn check_max_file_lines(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    let max_file_lines = c.max_file_lines?;
    check_max_file_lines_filtered(
        "max_file_lines",
        None,
        max_file_lines,
        c.severity,
        &health.all_file_lines,
        |_| true,
    )
}

/// Check maximum file length for a filtered subset of files.
pub(crate) fn check_max_file_lines_filtered(
    rule: &str,
    lang_label: Option<&str>,
    max_file_lines: u32,
    severity: Severity,
    files: &[FileMetric],
    mut include: impl FnMut(&FileMetric) -> bool,
) -> Option<RuleViolation> {
    let mut over: Vec<_> = files
        .iter()
        .filter(|f| include(f) && f.value > max_file_lines as usize)
        .collect();
    if !over.is_empty() {
        over.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.path.cmp(&b.path)));
        let subject = match lang_label {
            Some(lang) => format!("{lang} file(s)"),
            None => "file(s)".to_string(),
        };
        Some(RuleViolation {
            rule: rule.into(),
            severity,
            message: format!("{} {subject} exceed max length of {} lines", over.len(), max_file_lines),
            files: over.iter().map(|f| format!("{} ({} lines)", f.path, f.value)).collect(),
        })
    } else {
        None
    }
}

/// Check maximum function length in lines.
/// Uses `all_function_lines` (unfiltered) so user thresholds stricter than the
/// hardcoded FUNC_LENGTH_THRESHOLD (50) are correctly enforced.
pub fn check_max_fn_lines(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    let max_fn_lines = c.max_fn_lines?;
    check_max_fn_lines_filtered(
        "max_fn_lines",
        None,
        max_fn_lines,
        c.severity,
        &health.all_function_lines,
        |_| true,
    )
}

/// Check maximum function length for a filtered subset of functions.
pub(crate) fn check_max_fn_lines_filtered(
    rule: &str,
    lang_label: Option<&str>,
    max_fn_lines: u32,
    severity: Severity,
    funcs: &[FuncMetric],
    mut include: impl FnMut(&FuncMetric) -> bool,
) -> Option<RuleViolation> {
    let mut over: Vec<_> = funcs
        .iter()
        .filter(|f| include(f) && f.value > max_fn_lines)
        .collect();
    if !over.is_empty() {
        over.sort_by(|a, b| {
            b.value
                .cmp(&a.value)
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.func.cmp(&b.func))
        });
        let subject = match lang_label {
            Some(lang) => format!("{lang} function(s)"),
            None => "function(s)".to_string(),
        };
        Some(RuleViolation {
            rule: rule.into(),
            severity,
            message: format!("{} {subject} exceed max length of {} lines", over.len(), max_fn_lines),
            files: over.iter().map(|f| format!("{}:{} ({} lines)", f.file, f.func, f.value)).collect(),
        })
    } else {
        None
    }
}

/// Check for god files (high fan-out).
pub fn check_no_god_files(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    if !c.no_god_files {
        return None;
    }
    check_no_god_files_filtered("no_god_files", None, c.severity, &health.god_files, |_| true)
}

/// Check for god files within a filtered subset of files.
pub(crate) fn check_no_god_files_filtered(
    rule: &str,
    lang_label: Option<&str>,
    severity: Severity,
    god_files: &[FileMetric],
    mut include: impl FnMut(&FileMetric) -> bool,
) -> Option<RuleViolation> {
    let mut over: Vec<_> = god_files.iter().filter(|f| include(f)).collect();
    if !over.is_empty() {
        over.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.path.cmp(&b.path)));
        let subject = match lang_label {
            Some(lang) => format!("{lang} god file(s)"),
            None => "god file(s)".to_string(),
        };
        Some(RuleViolation {
            rule: rule.into(),
            severity,
            message: format!("{} {subject} found (fan-out > 15)", over.len()),
            files: over.iter().map(|f| format!("{} (fan-out={})", f.path, f.value)).collect(),
        })
    } else {
        None
    }
}

// ── Root cause gates ──

fn check_root_cause(
    name: &str,
    score: f64,
    min: Option<f64>,
    severity: Severity,
) -> Option<RuleViolation> {
    let min = min?;
    if score < min {
        Some(RuleViolation {
            rule: format!("min_{}", name),
            severity,
            message: format!("{} score {:.4} below minimum required {:.4}", name, score, min),
            files: vec![],
        })
    } else {
        None
    }
}

/// Check minimum modularity score.
pub fn check_min_modularity(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    check_root_cause("modularity", health.root_cause_scores.modularity, c.min_modularity, c.severity)
}

/// Check minimum acyclicity score.
pub fn check_min_acyclicity(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    check_root_cause("acyclicity", health.root_cause_scores.acyclicity, c.min_acyclicity, c.severity)
}

/// Check minimum depth score.
pub fn check_min_depth(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    check_root_cause("depth", health.root_cause_scores.depth, c.min_depth, c.severity)
}

/// Check minimum equality score.
pub fn check_min_equality(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    check_root_cause("equality", health.root_cause_scores.equality, c.min_equality, c.severity)
}

/// Check minimum redundancy score.
pub fn check_min_redundancy(c: &Constraints, health: &HealthReport) -> Option<RuleViolation> {
    check_root_cause("redundancy", health.root_cause_scores.redundancy, c.min_redundancy, c.severity)
}

/// Check maximum upward dependency violations.
pub fn check_max_upward(c: &Constraints, arch: &ArchReport) -> Option<RuleViolation> {
    let max_upward = c.max_upward_violations?;
    if arch.upward_violations.len() > max_upward {
        let mut sorted: Vec<_> = arch.upward_violations.iter().collect();
        sorted.sort_by(|a, b| {
            let a_diff = a.to_level.abs_diff(a.from_level);
            let b_diff = b.to_level.abs_diff(b.from_level);
            b_diff
                .cmp(&a_diff)
                .then_with(|| a.from_file.cmp(&b.from_file))
                .then_with(|| a.to_file.cmp(&b.to_file))
        });
        Some(RuleViolation {
            rule: "max_upward_violations".into(),
            severity: c.severity,
            message: format!("{} upward dependency violations, maximum allowed is {}", arch.upward_violations.len(), max_upward),
            files: sorted
                .iter()
                .map(|v| format!("{} (L{}) \u{2192} {} (L{})", v.from_file, v.from_level, v.to_file, v.to_level))
                .collect(),
        })
    } else {
        None
    }
}
