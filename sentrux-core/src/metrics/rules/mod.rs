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

    /// File role exemptions (e.g. composition roots exempted from god-file detection only).
    #[serde(default)]
    pub roles: RolesConfig,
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
    #[serde(default)]
    roles: RolesConfig,
}

/// File role declarations in `.sentrux/rules.toml`.
///
/// ```toml
/// [roles]
/// composition_roots = ["src/wire.ts", "packages/*/src/bootstrap.ts"]
/// ```
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RolesConfig {
    /// Glob patterns for composition root files exempted from the god-file rule only.
    /// Boundaries, layers, cycles, and other rules still apply to these files.
    #[serde(default)]
    pub composition_roots: Vec<String>,
}

impl RolesConfig {
    /// Return true when `path` matches any configured `composition_roots` glob.
    pub fn is_composition_root(&self, path: &str) -> bool {
        self.composition_roots
            .iter()
            .any(|pattern| glob_match(pattern, path))
    }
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
            roles: raw.roles,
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

/// Candidate `[language.<key>]` sections for `path` in descending precedence:
/// `.tsx` checks `tsx` then `typescript`; `.jsx` checks `tsx` then `javascript`;
/// all other files check their detected language.
fn rule_lang_chain(path: &str) -> (String, Option<&'static str>) {
    let lang = detect_lang_for_rel_path(path);
    let fallback = if lang == "tsx" {
        Path::new(path)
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
            })
    } else {
        None
    };
    (lang, fallback)
}

fn resolve_scoped_field<'a, T: Copy>(
    config: &'a RulesConfig,
    primary: &str,
    fallback: Option<&str>,
    get: impl Fn(&LanguageConstraintOverrides) -> Option<T>,
    global: Option<T>,
) -> Option<(T, Option<&'a str>)> {
    if let Some((key, lc)) = config.language.get_key_value(primary) {
        if let Some(val) = get(&lc.constraints) {
            return Some((val, Some(key.as_str())));
        }
    }
    if let Some(fb) = fallback {
        if let Some((key, lc)) = config.language.get_key_value(fb) {
            if let Some(val) = get(&lc.constraints) {
                return Some((val, Some(key.as_str())));
            }
        }
    }
    global.map(|val| (val, None))
}

fn resolve_scoped_severity<'a>(
    config: &'a RulesConfig,
    primary: &str,
    fallback: Option<&str>,
) -> (Severity, Option<&'a str>) {
    resolve_scoped_field(
        config,
        primary,
        fallback,
        |o| o.severity,
        Some(config.constraints.severity),
    )
    .unwrap_or((config.constraints.severity, None))
}

fn most_specific_owner<'a>(
    primary: &str,
    limit_src: Option<&'a str>,
    sev_src: Option<&'a str>,
) -> Option<&'a str> {
    match (limit_src, sev_src) {
        (Some(a), Some(b)) => {
            if a == primary {
                Some(a)
            } else {
                Some(b)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Resolve limit and severity separately for `path`, each in descending order:
/// explicit `[language.tsx]` -> `[language.typescript]` / `[language.javascript]` -> global.
/// Any written field in a language section counts as explicit even when equal to global.
fn resolve_scoped_u32<'a>(
    config: &'a RulesConfig,
    path: &str,
    get: impl Fn(&LanguageConstraintOverrides) -> Option<u32>,
    global: Option<u32>,
) -> Option<(u32, Severity, Option<&'a str>)> {
    let (primary, fallback) = rule_lang_chain(path);
    let (limit, limit_src) = resolve_scoped_field(config, &primary, fallback, get, global)?;
    let (sev, sev_src) = resolve_scoped_severity(config, &primary, fallback);
    Some((limit, sev, most_specific_owner(&primary, limit_src, sev_src)))
}

fn resolve_scoped_no_god_files<'a>(
    config: &'a RulesConfig,
    path: &str,
) -> Option<(Severity, Option<&'a str>)> {
    let (primary, fallback) = rule_lang_chain(path);
    let (enabled, limit_src) = resolve_scoped_field(
        config,
        &primary,
        fallback,
        |o| o.no_god_files,
        Some(config.constraints.no_god_files),
    )?;
    if !enabled {
        return None;
    }
    let (sev, sev_src) = resolve_scoped_severity(config, &primary, fallback);
    Some((sev, most_specific_owner(&primary, limit_src, sev_src)))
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

fn scoped_rule_name(owner: Option<&str>, base: &str) -> String {
    match owner {
        Some(lang) => format!("language.{lang}.{base}"),
        None => base.to_string(),
    }
}

fn count_u32_scoped_rules(
    config: &RulesConfig,
    get: impl Fn(&LanguageConstraintOverrides) -> Option<u32>,
    global: Option<u32>,
) -> usize {
    let mut n = usize::from(global.is_some());
    for (lang, lc) in &config.language {
        let has_limit = get(&lc.constraints).is_some();
        let has_inherited = global.is_some()
            || (lang == "tsx"
                && ["typescript", "javascript"].iter().any(|fb| {
                    config
                        .language
                        .get(*fb)
                        .and_then(|fb_lc| get(&fb_lc.constraints))
                        .is_some()
                }));
        if has_limit || (lc.constraints.severity.is_some() && has_inherited) {
            n += 1;
        }
    }
    n
}

fn count_no_god_files_scoped_rules(config: &RulesConfig, global: bool) -> usize {
    let mut n = usize::from(global);
    for (lang, lc) in &config.language {
        let enabled = match lc.constraints.no_god_files {
            Some(v) => v,
            None => {
                lc.constraints.severity.is_some()
                    && (global
                        || (lang == "tsx"
                            && ["typescript", "javascript"].iter().any(|fb| {
                                config
                                    .language
                                    .get(*fb)
                                    .and_then(|fb_lc| fb_lc.constraints.no_god_files)
                                    == Some(true)
                            })))
            }
        };
        if enabled {
            n += 1;
        }
    }
    n
}

fn check_scoped_constraints(
    config: &RulesConfig,
    health: &HealthReport,
    rules_checked: &mut usize,
    violations: &mut Vec<RuleViolation>,
) {
    use self::checks::*;

    let c = &config.constraints;

    // max_cc
    *rules_checked += count_u32_scoped_rules(config, |o| o.max_cc, c.max_cc);
    let mut cc_groups: BTreeMap<(Option<&str>, u32, bool), Vec<usize>> = BTreeMap::new();
    for (idx, f) in health.all_function_ccs.iter().enumerate() {
        if let Some((limit, sev, owner)) =
            resolve_scoped_u32(config, &f.file, |o| o.max_cc, c.max_cc)
        {
            if f.value > limit {
                cc_groups
                    .entry((owner, limit, sev == Severity::Warning))
                    .or_default()
                    .push(idx);
            }
        }
    }
    for ((owner, limit, is_warn), indices) in cc_groups {
        let sev = if is_warn { Severity::Warning } else { Severity::Error };
        let rule = scoped_rule_name(owner, "max_cc");
        let subset: Vec<_> = indices
            .iter()
            .map(|&i| health.all_function_ccs[i].clone())
            .collect();
        if let Some(v) = check_max_cc_filtered(&rule, owner, limit, sev, &subset, |_| true) {
            violations.push(v);
        }
    }

    // max_cog
    *rules_checked += count_u32_scoped_rules(config, |o| o.max_cog, c.max_cog);
    let mut cog_groups: BTreeMap<(Option<&str>, u32, bool), Vec<usize>> = BTreeMap::new();
    for (idx, f) in health.all_function_cogs.iter().enumerate() {
        if let Some((limit, sev, owner)) =
            resolve_scoped_u32(config, &f.file, |o| o.max_cog, c.max_cog)
        {
            if f.value > limit {
                cog_groups
                    .entry((owner, limit, sev == Severity::Warning))
                    .or_default()
                    .push(idx);
            }
        }
    }
    for ((owner, limit, is_warn), indices) in cog_groups {
        let sev = if is_warn { Severity::Warning } else { Severity::Error };
        let rule = scoped_rule_name(owner, "max_cog");
        let subset: Vec<_> = indices
            .iter()
            .map(|&i| health.all_function_cogs[i].clone())
            .collect();
        if let Some(v) = check_max_cog_filtered(&rule, owner, limit, sev, &subset, |_| true) {
            violations.push(v);
        }
    }

    // max_file_lines
    *rules_checked += count_u32_scoped_rules(config, |o| o.max_file_lines, c.max_file_lines);
    let mut file_line_groups: BTreeMap<(Option<&str>, u32, bool), Vec<usize>> = BTreeMap::new();
    for (idx, f) in health.all_file_lines.iter().enumerate() {
        if let Some((limit, sev, owner)) =
            resolve_scoped_u32(config, &f.path, |o| o.max_file_lines, c.max_file_lines)
        {
            if f.value > limit as usize {
                file_line_groups
                    .entry((owner, limit, sev == Severity::Warning))
                    .or_default()
                    .push(idx);
            }
        }
    }
    for ((owner, limit, is_warn), indices) in file_line_groups {
        let sev = if is_warn { Severity::Warning } else { Severity::Error };
        let rule = scoped_rule_name(owner, "max_file_lines");
        let subset: Vec<_> = indices
            .iter()
            .map(|&i| health.all_file_lines[i].clone())
            .collect();
        if let Some(v) = check_max_file_lines_filtered(&rule, owner, limit, sev, &subset, |_| true)
        {
            violations.push(v);
        }
    }

    // max_fn_lines
    *rules_checked += count_u32_scoped_rules(config, |o| o.max_fn_lines, c.max_fn_lines);
    let mut fn_line_groups: BTreeMap<(Option<&str>, u32, bool), Vec<usize>> = BTreeMap::new();
    for (idx, f) in health.all_function_lines.iter().enumerate() {
        if let Some((limit, sev, owner)) =
            resolve_scoped_u32(config, &f.file, |o| o.max_fn_lines, c.max_fn_lines)
        {
            if f.value > limit {
                fn_line_groups
                    .entry((owner, limit, sev == Severity::Warning))
                    .or_default()
                    .push(idx);
            }
        }
    }
    for ((owner, limit, is_warn), indices) in fn_line_groups {
        let sev = if is_warn { Severity::Warning } else { Severity::Error };
        let rule = scoped_rule_name(owner, "max_fn_lines");
        let subset: Vec<_> = indices
            .iter()
            .map(|&i| health.all_function_lines[i].clone())
            .collect();
        if let Some(v) = check_max_fn_lines_filtered(&rule, owner, limit, sev, &subset, |_| true) {
            violations.push(v);
        }
    }

    // no_god_files
    *rules_checked += count_no_god_files_scoped_rules(config, c.no_god_files);
    let mut god_groups: BTreeMap<(Option<&str>, bool), Vec<usize>> = BTreeMap::new();
    for (idx, f) in health.god_files.iter().enumerate() {
        if config.roles.is_composition_root(&f.path) {
            continue;
        }
        if let Some((sev, owner)) = resolve_scoped_no_god_files(config, &f.path) {
            god_groups
                .entry((owner, sev == Severity::Warning))
                .or_default()
                .push(idx);
        }
    }
    for ((owner, is_warn), indices) in god_groups {
        let sev = if is_warn { Severity::Warning } else { Severity::Error };
        let rule = scoped_rule_name(owner, "no_god_files");
        let subset: Vec<_> = indices.iter().map(|&i| health.god_files[i].clone()).collect();
        if let Some(v) = check_no_god_files_filtered(&rule, owner, sev, &subset, |_| true) {
            violations.push(v);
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

// ── Atomic rule-violation findings (for complete JSON findings & compare-reports) ──

fn scaled_score(v: f64) -> usize {
    (v.max(0.0) * 10000.0).round() as usize
}

/// Emit atomic `FindingKind::RuleViolation` findings for every active `.sentrux/rules.toml` rule.
///
/// Edge rules (`boundary`, `layer_direction`) emit one finding per violating edge;
/// function constraints (`max_cc`, `max_cog`, `max_fn_lines`) emit one finding per function;
/// file constraints (`max_file_lines`, `no_god_files`) emit one finding per file;
/// repository-wide constraints emit one finding per violated constraint.
pub fn build_rule_violation_findings(
    config: &RulesConfig,
    health: &HealthReport,
    arch: &ArchReport,
    edges: &[ImportEdge],
) -> Vec<super::advisor::Finding> {
    use self::checks::*;
    use super::advisor::{Finding, FindingKind, RuleViolationDetail};

    let mut out = Vec::new();
    let c = &config.constraints;

    // 1. Repo-wide scalar constraints
    let push_repo = |out: &mut Vec<Finding>, v: Option<RuleViolation>, value: usize, threshold: usize| {
        if let Some(v) = v {
            out.push(Finding {
                kind: FindingKind::RuleViolation,
                file: String::new(),
                qualified_symbol: None,
                start_line: None,
                end_line: None,
                value,
                threshold,
                cycle: None,
                rule_violation: Some(RuleViolationDetail {
                    rule: v.rule,
                    severity: v.severity,
                    message: v.message,
                    target_file: None,
                    reason: None,
                }),
            });
        }
    };

    if let Some(min) = c.min_quality {
        push_repo(&mut out, check_min_quality(c, health), scaled_score(health.quality_signal), scaled_score(min));
    }
    if let Some(min) = c.min_modularity {
        push_repo(&mut out, check_min_modularity(c, health), scaled_score(health.root_cause_scores.modularity), scaled_score(min));
    }
    if let Some(min) = c.min_acyclicity {
        push_repo(&mut out, check_min_acyclicity(c, health), scaled_score(health.root_cause_scores.acyclicity), scaled_score(min));
    }
    if let Some(min) = c.min_depth {
        push_repo(&mut out, check_min_depth(c, health), scaled_score(health.root_cause_scores.depth), scaled_score(min));
    }
    if let Some(min) = c.min_equality {
        push_repo(&mut out, check_min_equality(c, health), scaled_score(health.root_cause_scores.equality), scaled_score(min));
    }
    if let Some(min) = c.min_redundancy {
        push_repo(&mut out, check_min_redundancy(c, health), scaled_score(health.root_cause_scores.redundancy), scaled_score(min));
    }
    if let Some(max) = c.max_coupling_score {
        push_repo(&mut out, check_max_coupling(c, health), scaled_score(health.coupling_score), scaled_score(max));
    }
    if let Some(max) = c.max_cycles {
        push_repo(&mut out, check_max_cycles(c, health), health.circular_dep_count, max);
    }
    if let Some(max) = c.max_upward_violations {
        push_repo(&mut out, check_max_upward(c, arch), arch.upward_violations.len(), max);
    }

    // 2. Scoped function constraints (max_cc, max_cog, max_fn_lines)
    let push_func_rule = |out: &mut Vec<Finding>,
                          rule: &str,
                          metric_label: &str,
                          limit: u32,
                          severity: Severity,
                          funcs: &[super::types::FuncMetric],
                          include: &dyn Fn(&super::types::FuncMetric) -> bool| {
        for f in funcs {
            if !include(f) || f.value <= limit {
                continue;
            }
            let sym = if f.qualified_func.is_empty() {
                f.func.clone()
            } else {
                f.qualified_func.clone()
            };
            out.push(Finding {
                kind: FindingKind::RuleViolation,
                file: f.file.clone(),
                qualified_symbol: Some(sym),
                start_line: (f.start_line > 0).then_some(f.start_line),
                end_line: (f.end_line > 0).then_some(f.end_line),
                value: f.value as usize,
                threshold: limit as usize,
                cycle: None,
                rule_violation: Some(RuleViolationDetail {
                    rule: rule.to_string(),
                    severity,
                    message: format!("{}:{} ({}={}; max={})", f.file, f.func, metric_label, f.value, limit),
                    target_file: None,
                    reason: None,
                }),
            });
        }
    };

    if let Some(limit) = c.max_cc {
        push_func_rule(&mut out, "max_cc", "cc", limit, c.severity, &health.all_function_ccs, &|f| {
            let lang = detect_lang_for_rel_path(&f.file);
            !config.language.get(&lang).is_some_and(|lc| {
                lang_customizes_u32(lc, lc.constraints.max_cc, c.max_cc, c.severity).is_some()
            })
        });
    }
    for (lang, lc) in &config.language {
        if let Some((limit, sev)) = lang_customizes_u32(lc, lc.constraints.max_cc, c.max_cc, c.severity) {
            let rule = format!("language.{lang}.max_cc");
            push_func_rule(&mut out, &rule, "cc", limit, sev, &health.all_function_ccs, &|f| {
                detect_lang_for_rel_path(&f.file) == *lang
            });
        }
    }

    if let Some(limit) = c.max_cog {
        push_func_rule(&mut out, "max_cog", "cog", limit, c.severity, &health.all_function_cogs, &|f| {
            let lang = detect_lang_for_rel_path(&f.file);
            !config.language.get(&lang).is_some_and(|lc| {
                lang_customizes_u32(lc, lc.constraints.max_cog, c.max_cog, c.severity).is_some()
            })
        });
    }
    for (lang, lc) in &config.language {
        if let Some((limit, sev)) = lang_customizes_u32(lc, lc.constraints.max_cog, c.max_cog, c.severity) {
            let rule = format!("language.{lang}.max_cog");
            push_func_rule(&mut out, &rule, "cog", limit, sev, &health.all_function_cogs, &|f| {
                detect_lang_for_rel_path(&f.file) == *lang
            });
        }
    }

    if let Some(limit) = c.max_fn_lines {
        push_func_rule(&mut out, "max_fn_lines", "lines", limit, c.severity, &health.all_function_lines, &|f| {
            let lang = detect_lang_for_rel_path(&f.file);
            !config.language.get(&lang).is_some_and(|lc| {
                lang_customizes_u32(lc, lc.constraints.max_fn_lines, c.max_fn_lines, c.severity).is_some()
            })
        });
    }
    for (lang, lc) in &config.language {
        if let Some((limit, sev)) = lang_customizes_u32(lc, lc.constraints.max_fn_lines, c.max_fn_lines, c.severity) {
            let rule = format!("language.{lang}.max_fn_lines");
            push_func_rule(&mut out, &rule, "lines", limit, sev, &health.all_function_lines, &|f| {
                detect_lang_for_rel_path(&f.file) == *lang
            });
        }
    }

    // 3. Scoped file constraints (max_file_lines, no_god_files)
    let push_file_lines = |out: &mut Vec<Finding>,
                           rule: &str,
                           limit: u32,
                           severity: Severity,
                           include: &dyn Fn(&super::types::FileMetric) -> bool| {
        for f in &health.all_file_lines {
            if !include(f) || f.value <= limit as usize {
                continue;
            }
            out.push(Finding {
                kind: FindingKind::RuleViolation,
                file: f.path.clone(),
                qualified_symbol: None,
                start_line: None,
                end_line: None,
                value: f.value,
                threshold: limit as usize,
                cycle: None,
                rule_violation: Some(RuleViolationDetail {
                    rule: rule.to_string(),
                    severity,
                    message: format!("{} ({} lines; max={})", f.path, f.value, limit),
                    target_file: None,
                    reason: None,
                }),
            });
        }
    };

    if let Some(limit) = c.max_file_lines {
        push_file_lines(&mut out, "max_file_lines", limit, c.severity, &|f| {
            let lang = detect_lang_for_rel_path(&f.path);
            !config.language.get(&lang).is_some_and(|lc| {
                lang_customizes_u32(lc, lc.constraints.max_file_lines, c.max_file_lines, c.severity).is_some()
            })
        });
    }
    for (lang, lc) in &config.language {
        if let Some((limit, sev)) = lang_customizes_u32(lc, lc.constraints.max_file_lines, c.max_file_lines, c.severity) {
            let rule = format!("language.{lang}.max_file_lines");
            push_file_lines(&mut out, &rule, limit, sev, &|f| {
                detect_lang_for_rel_path(&f.path) == *lang
            });
        }
    }

    let push_god_files = |out: &mut Vec<Finding>,
                          rule: &str,
                          severity: Severity,
                          include: &dyn Fn(&super::types::FileMetric) -> bool| {
        for f in &health.god_files {
            if config.roles.is_composition_root(&f.path) || !include(f) {
                continue;
            }
            out.push(Finding {
                kind: FindingKind::RuleViolation,
                file: f.path.clone(),
                qualified_symbol: None,
                start_line: None,
                end_line: None,
                value: f.value,
                threshold: f.threshold,
                cycle: None,
                rule_violation: Some(RuleViolationDetail {
                    rule: rule.to_string(),
                    severity,
                    message: format!("{} (fan-out={})", f.path, f.value),
                    target_file: None,
                    reason: None,
                }),
            });
        }
    };

    if c.no_god_files {
        push_god_files(&mut out, "no_god_files", c.severity, &|f| {
            let lang = detect_lang_for_rel_path(&f.path);
            !config.language.get(&lang).is_some_and(|lc| {
                lang_customizes_no_god_files(lc, c.no_god_files, c.severity).is_some()
            })
        });
    }
    for (lang, lc) in &config.language {
        if let Some((true, sev)) = lang_customizes_no_god_files(lc, c.no_god_files, c.severity) {
            let rule = format!("language.{lang}.no_god_files");
            push_god_files(&mut out, &rule, sev, &|f| {
                detect_lang_for_rel_path(&f.path) == *lang
            });
        }
    }

    // 4. Layer violations (one per violating edge)
    if config.layers.len() >= 2 {
        let layer_order: Vec<(usize, &LayerDef)> = config
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| (l.order.unwrap_or(i as u32) as usize, l))
            .collect();
        let mut seen_layers = std::collections::BTreeSet::new();
        for edge in edges {
            let from_layer = find_layer(&edge.from_file, &layer_order);
            let to_layer = find_layer(&edge.to_file, &layer_order);
            if let (Some((from_ord, from_def)), Some((to_ord, to_def))) = (from_layer, to_layer) {
                if from_ord > to_ord {
                    let severity = if from_def.severity == Severity::Warning
                        || to_def.severity == Severity::Warning
                    {
                        Severity::Warning
                    } else {
                        Severity::Error
                    };
                    let reason = format!("{} -> {}", from_def.name, to_def.name);
                    if seen_layers.insert((edge.from_file.clone(), edge.to_file.clone(), reason.clone())) {
                        out.push(Finding {
                            kind: FindingKind::RuleViolation,
                            file: edge.from_file.clone(),
                            qualified_symbol: None,
                            start_line: None,
                            end_line: None,
                            value: 1,
                            threshold: 0,
                            cycle: None,
                            rule_violation: Some(RuleViolationDetail {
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
                                target_file: Some(edge.to_file.clone()),
                                reason: Some(reason),
                            }),
                        });
                    }
                }
            }
        }
    }

    // 5. Boundary violations (one per violating edge per boundary rule)
    for boundary in &config.boundaries {
        let mut seen_edges = std::collections::BTreeSet::new();
        for edge in edges {
            let matches_from = glob_match(&boundary.from, &edge.from_file)
                && !boundary
                    .except_from
                    .iter()
                    .any(|ex| glob_match(ex, &edge.from_file));
            let matches_to = glob_match(&boundary.to, &edge.to_file)
                && !boundary
                    .except_to
                    .iter()
                    .any(|ex| glob_match(ex, &edge.to_file));
            if matches_from && matches_to && seen_edges.insert((edge.from_file.clone(), edge.to_file.clone())) {
                let message = format!(
                    "Boundary violation: {} imports {}{}",
                    edge.from_file,
                    edge.to_file,
                    if boundary.reason.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", boundary.reason)
                    }
                );
                out.push(Finding {
                    kind: FindingKind::RuleViolation,
                    file: edge.from_file.clone(),
                    qualified_symbol: None,
                    start_line: None,
                    end_line: None,
                    value: 1,
                    threshold: 0,
                    cycle: None,
                    rule_violation: Some(RuleViolationDetail {
                        rule: "boundary".into(),
                        severity: boundary.severity,
                        message,
                        target_file: Some(edge.to_file.clone()),
                        reason: (!boundary.reason.is_empty()).then_some(boundary.reason.clone()),
                    }),
                });
            }
        }
    }

    out
}
