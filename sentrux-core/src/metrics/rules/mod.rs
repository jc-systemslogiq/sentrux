//! Architecture rules engine — `.sentrux/rules.toml` parser and checker.
//!
//! Externalizes architectural judgment into machine-readable constraints.
//! The cybernetic governor: human defines desired state, sentrux enforces it.
//!
//! Usage:
//!   1. Create `.sentrux/rules.toml` in project root
//!   2. Run `sentrux check` or call `sentrux.check_rules()` via MCP
//!   3. Exit code 0 = all rules pass (warnings allowed), 1 = error violations found,
//!      2 = invalid `.sentrux/rules.toml`

use super::arch::ArchReport;
use super::types::HealthReport;
use crate::core::types::ImportEdge;
use crate::REPORT_SCHEMA_VERSION;
pub mod checks;
#[cfg(test)]
mod tests;

pub use self::checks::{
    Constraints, LanguageConstraintOverrides, RuleCheckResult, RuleViolation, Severity,
};
use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

// ── Rule definitions (parsed from TOML) ──

/// Root config structure for `.sentrux/rules.toml`.
///
/// Supports per-language file/function constraint overrides via
/// `[language.<name>.constraints]`:
/// ```toml
/// [constraints]
/// max_cc = 20              # global default
///
/// [language.python.constraints]
/// max_cc = 10              # stricter for Python
///
/// [language.rust.constraints]
/// max_cc = 25              # more lenient for Rust match arms
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesConfig {
    /// Structural constraints (thresholds on existing metrics).
    #[serde(default)]
    pub constraints: Constraints,

    /// Per-language constraint overrides (highest priority in the cascade).
    /// Keys are language names (e.g., "python", "rust").
    #[serde(default)]
    pub language: BTreeMap<String, LanguageConstraints>,

    /// Layer definitions for dependency direction enforcement.
    #[serde(default)]
    pub layers: Vec<LayerDef>,

    /// Explicit deny rules between file patterns.
    #[serde(default)]
    pub boundaries: Vec<BoundaryRule>,
}

/// Internal deserialization mirror that captures source spans for `[language.<name>]` keys.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRulesConfig {
    #[serde(default)]
    constraints: Constraints,
    #[serde(default)]
    language: BTreeMap<toml::Spanned<String>, LanguageConstraints>,
    #[serde(default)]
    layers: Vec<LayerDef>,
    #[serde(default)]
    boundaries: Vec<BoundaryRule>,
}

/// Per-language section in rules.toml.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct LanguageConstraints {
    /// Language-specific constraint overrides.
    #[serde(default)]
    pub constraints: LanguageConstraintOverrides,
}

impl RulesConfig {
    /// Get effective constraints for a specific language.
    /// Merges: language-specific overrides > global constraints.
    pub fn effective_constraints(&self, lang: &str) -> Constraints {
        match self.language.get(lang) {
            Some(lc) => self.constraints.merge_language_overrides(&lc.constraints),
            None => self.constraints.clone(),
        }
    }
}

/// A named layer with glob patterns for file matching.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerDef {
    /// Layer name (e.g., "presentation", "domain", "infrastructure").
    pub name: String,
    /// Glob patterns matching files in this layer (e.g., "src/ui/*").
    pub paths: Vec<String>,
    /// Layer order (lower = higher-level / outer layer such as presentation;
    /// higher = more foundational layer such as infrastructure).
    /// A layer may only import layers with equal or higher `order` (`from.order <= to.order`);
    /// importing a lower-order layer (`from.order > to.order`) is a violation.
    /// If not specified, order defaults to the layer's 0-based position in `[[layers]]`.
    pub order: Option<u32>,
    /// Severity level for violations involving this layer ("error" or "warning", default "error").
    #[serde(default)]
    pub severity: Severity,
}

/// Deny rule: files matching `from` (and not `except_from`) must not import
/// files matching `to` (and not `except_to`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryRule {
    /// Glob pattern for source files.
    pub from: String,
    /// Glob pattern for target files.
    pub to: String,
    /// Optional glob pattern(s) exempted from matching `from`.
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub except_from: Vec<String>,
    /// Optional glob pattern(s) exempted from matching `to`.
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub except_to: Vec<String>,
    /// Human-readable reason for the rule.
    #[serde(default)]
    pub reason: String,
    /// Severity level for violations of this rule ("error" or "warning", default "error").
    #[serde(default)]
    pub severity: Severity,
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct StringOrVecVisitor;

    impl<'de> Visitor<'de> for StringOrVecVisitor {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a string or list of strings")
        }

        fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
        where
            E: de::Error,
        {
            Ok(vec![value.to_string()])
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut values = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                values.push(item);
            }
            Ok(values)
        }
    }

    deserializer.deserialize_any(StringOrVecVisitor)
}

/// Machine-readable JSON output for `sentrux check --format json`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CheckJsonReport {
    pub schema_version: u32,
    pub passed: bool,
    pub rules_checked: usize,
    pub quality_signal: u32,
    pub error_count: usize,
    pub warning_count: usize,
    pub violations: Vec<RuleViolation>,
}

/// Build the structured JSON report for `sentrux check --format json`.
pub fn build_check_report(check: &RuleCheckResult, health: &HealthReport) -> CheckJsonReport {
    let error_count = check
        .violations
        .iter()
        .filter(|v| v.severity == Severity::Error)
        .count();
    let warning_count = check
        .violations
        .iter()
        .filter(|v| v.severity == Severity::Warning)
        .count();
    CheckJsonReport {
        schema_version: REPORT_SCHEMA_VERSION,
        passed: check.passed,
        rules_checked: check.rules_checked,
        quality_signal: (health.quality_signal * 10000.0).round() as u32,
        error_count,
        warning_count,
        violations: check.violations.clone(),
    }
}

// ── Loading ──

/// Error returned when loading `.sentrux/rules.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulesLoadError {
    /// `.sentrux/rules.toml` does not exist.
    NotFound(PathBuf),
    /// `.sentrux/rules.toml` exists but could not be read.
    Io { path: PathBuf, message: String },
    /// `.sentrux/rules.toml` exists but contains syntax errors, unknown keys, or invalid values.
    Invalid { path: PathBuf, message: String },
}

impl fmt::Display for RulesLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RulesLoadError::NotFound(path) => {
                write!(f, "No rules file found at {}", path.display())
            }
            RulesLoadError::Io { path, message } => {
                write!(f, "Failed to read {}: {message}", path.display())
            }
            RulesLoadError::Invalid { path, message } => {
                write!(f, "Invalid rules file {}: {message}", path.display())
            }
        }
    }
}

impl std::error::Error for RulesLoadError {}

fn is_known_language(name: &str) -> bool {
    crate::analysis::plugin::embedded::EMBEDDED_PLUGINS
        .iter()
        .any(|&(plugin_name, _, _)| plugin_name == name)
        || crate::analysis::lang_registry::get(name).is_some()
}

fn line_number_at(content: &str, byte_offset: usize) -> usize {
    let end = byte_offset.min(content.len());
    content[..end].bytes().filter(|&b| b == b'\n').count() + 1
}

impl RulesConfig {
    /// Parse and validate rules TOML content strictly.
    /// Rejects syntax errors, unknown keys, and unknown language names with line numbers.
    pub fn parse(content: &str) -> Result<Self, String> {
        let raw: RawRulesConfig = toml::from_str(content).map_err(|e| e.to_string())?;
        let mut language = BTreeMap::new();
        for (spanned_name, lc) in raw.language {
            let span = spanned_name.span();
            let name = spanned_name.into_inner();
            if !is_known_language(&name) {
                let line = line_number_at(content, span.start);
                return Err(format!(
                    "line {line}: unknown language `{name}` in `[language.{name}.constraints]`"
                ));
            }
            language.insert(name, lc);
        }
        Ok(Self {
            constraints: raw.constraints,
            language,
            layers: raw.layers,
            boundaries: raw.boundaries,
        })
    }

    /// Load rules from a TOML file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        Self::parse(&content)
            .map_err(|e| format!("Failed to parse {}: {e}", path.display()))
    }

    /// Load `.sentrux/rules.toml` relative to a root directory, distinguishing
    /// missing files from I/O or validation errors.
    pub fn load_from_root(root: &Path) -> Result<Self, RulesLoadError> {
        let path = root.join(".sentrux").join("rules.toml");
        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(RulesLoadError::NotFound(path));
            }
            Err(e) => {
                return Err(RulesLoadError::Io {
                    path,
                    message: e.to_string(),
                });
            }
        };
        Self::parse(&content).map_err(|message| RulesLoadError::Invalid { path, message })
    }

    /// Try to load from `.sentrux/rules.toml` relative to a root directory.
    /// Returns None if the file doesn't exist (or logs a warning on parse error for GUI callers).
    pub fn try_load(root: &Path) -> Option<Self> {
        match Self::load_from_root(root) {
            Ok(config) => Some(config),
            Err(RulesLoadError::NotFound(_)) => None,
            Err(e) => {
                eprintln!("Warning: {e}");
                None
            }
        }
    }
}

// ── Checking ──

fn detect_lang_for_rel_path(path: &str) -> String {
    crate::analysis::scanner::common::detect_lang(Path::new(path))
}

/// Resolve the `[language.<key>]` section governing `path` for a scoped constraint.
/// An explicit `[language.tsx]` override wins for `.tsx`/`.jsx`; otherwise `.tsx`
/// falls back to `[language.typescript]` and `.jsx` falls back to `[language.javascript]`.
fn matching_rule_lang<'a>(
    config: &'a RulesConfig,
    path: &str,
    mut is_customized: impl FnMut(&LanguageConstraints) -> bool,
) -> Option<&'a str> {
    let lang = detect_lang_for_rel_path(path);
    if let Some((key, lc)) = config.language.get_key_value(&lang) {
        if is_customized(lc) {
            return Some(key.as_str());
        }
    }
    if lang == "tsx" {
        let fallback = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(|ext| {
                if ext.eq_ignore_ascii_case("tsx") {
                    Some("typescript")
                } else if ext.eq_ignore_ascii_case("jsx") {
                    Some("javascript")
                } else {
                    None
                }
            });
        if let Some(fb) = fallback {
            if let Some((key, lc)) = config.language.get_key_value(fb) {
                if is_customized(lc) {
                    return Some(key.as_str());
                }
            }
        }
    }
    None
}

/// Check all rules against current health and architecture reports.
/// Orchestrates per-rule helpers from `checks` module.
pub fn check_rules(
    config: &RulesConfig,
    health: &HealthReport,
    arch: &ArchReport,
    edges: &[ImportEdge],
) -> RuleCheckResult {
    use self::checks::*;

    let mut violations = Vec::new();
    let mut rules_checked = 0;
    let c = &config.constraints;

    // ── Repo-wide constraint checks ──
    let repo_checks: [(&dyn Fn() -> Option<RuleViolation>, bool); 9] = [
        // Root cause gates
        (&|| check_min_quality(c, health), c.min_quality.is_some()),
        (&|| check_min_modularity(c, health), c.min_modularity.is_some()),
        (&|| check_min_acyclicity(c, health), c.min_acyclicity.is_some()),
        (&|| check_min_depth(c, health), c.min_depth.is_some()),
        (&|| check_min_equality(c, health), c.min_equality.is_some()),
        (&|| check_min_redundancy(c, health), c.min_redundancy.is_some()),
        // Specific repo-wide limits
        (&|| check_max_coupling(c, health), c.max_coupling_score.is_some()),
        (&|| check_max_cycles(c, health), c.max_cycles.is_some()),
        (&|| check_max_upward(c, arch), c.max_upward_violations.is_some()),
    ];
    for (check_fn, active) in &repo_checks {
        if *active {
            rules_checked += 1;
            if let Some(v) = check_fn() {
                violations.push(v);
            }
        }
    }

    // ── Per-file / per-function constraint checks (global + [language.*.constraints]) ──
    check_scoped_constraints(config, health, &mut rules_checked, &mut violations);

    // ── Layer checks ──
    if config.layers.len() >= 2 {
        rules_checked += 1;
        violations.extend(check_layers(&config.layers, edges));
    }

    // ── Boundary checks ──
    for boundary in &config.boundaries {
        rules_checked += 1;
        violations.extend(check_boundary(boundary, edges));
    }

    let passed = violations.iter().all(|v| v.severity != Severity::Error);
    RuleCheckResult { passed, violations, rules_checked }
}

fn lang_customizes_u32(
    lc: &LanguageConstraints,
    lang_limit: Option<u32>,
    global_limit: Option<u32>,
    global_severity: Severity,
) -> Option<(u32, Severity)> {
    let severity_override = lc.constraints.severity.filter(|&s| s != global_severity);
    let effective_limit = match (lang_limit, severity_override) {
        (Some(limit), _) => limit,
        (None, Some(_)) => global_limit?,
        (None, None) => return None,
    };
    Some((effective_limit, lc.constraints.severity.unwrap_or(global_severity)))
}

fn lang_customizes_no_god_files(
    lc: &LanguageConstraints,
    global_enabled: bool,
    global_severity: Severity,
) -> Option<(bool, Severity)> {
    let severity_override = lc.constraints.severity.filter(|&s| s != global_severity);
    let effective_enabled = match (lc.constraints.no_god_files, severity_override) {
        (Some(enabled), _) => enabled,
        (None, Some(_)) if global_enabled => true,
        _ => return None,
    };
    Some((effective_enabled, lc.constraints.severity.unwrap_or(global_severity)))
}

fn check_scoped_constraints(
    config: &RulesConfig,
    health: &HealthReport,
    rules_checked: &mut usize,
    violations: &mut Vec<RuleViolation>,
) {
    use self::checks::*;

    let c = &config.constraints;

    // max_cc: global (excluding languages with a limit or severity override) + per-language rules
    let customizes_max_cc =
        |lc: &LanguageConstraints| lang_customizes_u32(lc, lc.constraints.max_cc, c.max_cc, c.severity).is_some();
    if let Some(limit) = c.max_cc {
        *rules_checked += 1;
        if let Some(v) = check_max_cc_filtered(
            "max_cc",
            None,
            limit,
            c.severity,
            &health.all_function_ccs,
            |f| matching_rule_lang(config, &f.file, customizes_max_cc).is_none(),
        ) {
            violations.push(v);
        }
    }
    for (lang, lc) in &config.language {
        if let Some((limit, sev)) =
            lang_customizes_u32(lc, lc.constraints.max_cc, c.max_cc, c.severity)
        {
            *rules_checked += 1;
            let rule = format!("language.{lang}.max_cc");
            if let Some(v) = check_max_cc_filtered(
                &rule,
                Some(lang),
                limit,
                sev,
                &health.all_function_ccs,
                |f| matching_rule_lang(config, &f.file, customizes_max_cc) == Some(lang.as_str()),
            ) {
                violations.push(v);
            }
        }
    }

    // max_file_lines
    let customizes_max_file_lines = |lc: &LanguageConstraints| {
        lang_customizes_u32(lc, lc.constraints.max_file_lines, c.max_file_lines, c.severity).is_some()
    };
    if let Some(limit) = c.max_file_lines {
        *rules_checked += 1;
        if let Some(v) = check_max_file_lines_filtered(
            "max_file_lines",
            None,
            limit,
            c.severity,
            &health.all_file_lines,
            |f| matching_rule_lang(config, &f.path, customizes_max_file_lines).is_none(),
        ) {
            violations.push(v);
        }
    }
    for (lang, lc) in &config.language {
        if let Some((limit, sev)) = lang_customizes_u32(
            lc,
            lc.constraints.max_file_lines,
            c.max_file_lines,
            c.severity,
        ) {
            *rules_checked += 1;
            let rule = format!("language.{lang}.max_file_lines");
            if let Some(v) = check_max_file_lines_filtered(
                &rule,
                Some(lang),
                limit,
                sev,
                &health.all_file_lines,
                |f| matching_rule_lang(config, &f.path, customizes_max_file_lines) == Some(lang.as_str()),
            ) {
                violations.push(v);
            }
        }
    }

    // max_fn_lines
    let customizes_max_fn_lines = |lc: &LanguageConstraints| {
        lang_customizes_u32(lc, lc.constraints.max_fn_lines, c.max_fn_lines, c.severity).is_some()
    };
    if let Some(limit) = c.max_fn_lines {
        *rules_checked += 1;
        if let Some(v) = check_max_fn_lines_filtered(
            "max_fn_lines",
            None,
            limit,
            c.severity,
            &health.all_function_lines,
            |f| matching_rule_lang(config, &f.file, customizes_max_fn_lines).is_none(),
        ) {
            violations.push(v);
        }
    }
    for (lang, lc) in &config.language {
        if let Some((limit, sev)) =
            lang_customizes_u32(lc, lc.constraints.max_fn_lines, c.max_fn_lines, c.severity)
        {
            *rules_checked += 1;
            let rule = format!("language.{lang}.max_fn_lines");
            if let Some(v) = check_max_fn_lines_filtered(
                &rule,
                Some(lang),
                limit,
                sev,
                &health.all_function_lines,
                |f| matching_rule_lang(config, &f.file, customizes_max_fn_lines) == Some(lang.as_str()),
            ) {
                violations.push(v);
            }
        }
    }

    // no_god_files
    let customizes_no_god_files = |lc: &LanguageConstraints| {
        lang_customizes_no_god_files(lc, c.no_god_files, c.severity).is_some()
    };
    if c.no_god_files {
        *rules_checked += 1;
        if let Some(v) = check_no_god_files_filtered(
            "no_god_files",
            None,
            c.severity,
            &health.god_files,
            |f| matching_rule_lang(config, &f.path, customizes_no_god_files).is_none(),
        ) {
            violations.push(v);
        }
    }
    for (lang, lc) in &config.language {
        if let Some((true, sev)) = lang_customizes_no_god_files(lc, c.no_god_files, c.severity) {
            *rules_checked += 1;
            let rule = format!("language.{lang}.no_god_files");
            if let Some(v) = check_no_god_files_filtered(
                &rule,
                Some(lang),
                sev,
                &health.god_files,
                |f| matching_rule_lang(config, &f.path, customizes_no_god_files) == Some(lang.as_str()),
            ) {
                violations.push(v);
            }
        }
    }
}

/// Check layer ordering: a layer may only import layers with equal or higher `order`.
/// Layers are ordered by their `order` field or array position (0 = top/presentation,
/// higher = more foundational/infrastructure).
fn check_layers(layers: &[LayerDef], edges: &[ImportEdge]) -> Vec<RuleViolation> {
    let mut violations = Vec::new();

    // Assign order to each layer (lower order = top-level, higher order = more foundational)
    let layer_order: Vec<(usize, &LayerDef)> = layers
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let order = l.order.unwrap_or(i as u32) as usize;
            (order, l)
        })
        .collect();

    // For each edge, check if it violates layer ordering
    for edge in edges {
        let from_layer = find_layer(&edge.from_file, &layer_order);
        let to_layer = find_layer(&edge.to_file, &layer_order);

        if let (Some((from_ord, from_def)), Some((to_ord, to_def))) = (from_layer, to_layer) {
            // Violation: a more foundational (higher-order) layer importing a higher-level
            // (lower-order) layer. For example, order=2 (infrastructure) importing order=0
            // (presentation) violates from_ord <= to_ord.
            if from_ord > to_ord {
                let severity = if from_def.severity == Severity::Warning
                    || to_def.severity == Severity::Warning
                {
                    Severity::Warning
                } else {
                    Severity::Error
                };
                violations.push(RuleViolation {
                    rule: "layer_direction".into(),
                    severity,
                    message: format!(
                        "Layer violation: {} ({}) imports {} ({}). {} must not depend on {}.",
                        edge.from_file,
                        from_def.name,
                        edge.to_file,
                        to_def.name,
                        from_def.name,
                        to_def.name
                    ),
                    files: vec![edge.from_file.clone(), edge.to_file.clone()],
                });
            }
        }
    }

    // Deduplicate deterministically by files + message to avoid noise
    violations.sort_by(|a, b| a.files.cmp(&b.files).then_with(|| a.message.cmp(&b.message)));
    violations.dedup_by(|a, b| a.files == b.files && a.message == b.message);

    violations
}

/// Find which layer a file belongs to based on glob patterns.
fn find_layer<'a>(
    file: &str,
    layers: &'a [(usize, &LayerDef)],
) -> Option<(usize, &'a LayerDef)> {
    for &(order, layer) in layers {
        for pattern in &layer.paths {
            if glob_match(pattern, file) {
                return Some((order, layer));
            }
        }
    }
    None
}

/// Match a file path against a rule pattern using the scanner's segment-wise matcher.
///
/// Like `.gitignore`, a rule pattern containing no `/` matches the file name at any depth
/// (for example `*.ts` matches both `a.ts` and `src/nested/a.ts`), while patterns with a `/`
/// are anchored to the repository root. Plain single-segment names also continue to match
/// root directory prefixes on segment boundaries.
pub(crate) fn glob_match(pattern: &str, path: &str) -> bool {
    let normalized = pattern.replace('\\', "/");
    if !normalized.is_empty() && !normalized.contains('/') && normalized != "**" {
        let any_depth = format!("**/{normalized}");
        if crate::analysis::scanner::common::matches_path_pattern(&any_depth, path) {
            return true;
        }
        if !normalized.contains('*') && !normalized.contains('?') {
            return crate::analysis::scanner::common::matches_path_pattern(&normalized, path);
        }
        return false;
    }
    crate::analysis::scanner::common::matches_path_pattern(&normalized, path)
}

/// Check a single boundary rule against all edges.
fn check_boundary(rule: &BoundaryRule, edges: &[ImportEdge]) -> Vec<RuleViolation> {
    let mut violations = Vec::new();

    for edge in edges {
        let matches_from = glob_match(&rule.from, &edge.from_file)
            && !rule
                .except_from
                .iter()
                .any(|ex| glob_match(ex, &edge.from_file));
        let matches_to = glob_match(&rule.to, &edge.to_file)
            && !rule.except_to.iter().any(|ex| glob_match(ex, &edge.to_file));

        if matches_from && matches_to {
            violations.push(RuleViolation {
                rule: "boundary".into(),
                severity: rule.severity,
                message: format!(
                    "Boundary violation: {} imports {}{}",
                    edge.from_file,
                    edge.to_file,
                    if rule.reason.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", rule.reason)
                    }
                ),
                files: vec![edge.from_file.clone(), edge.to_file.clone()],
            });
        }
    }

    violations.sort_by(|a, b| a.files.cmp(&b.files).then_with(|| a.message.cmp(&b.message)));
    violations.dedup_by(|a, b| a.files == b.files && a.message == b.message);

    violations
}
