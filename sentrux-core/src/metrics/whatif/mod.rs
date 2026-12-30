//! What-if simulator — predict architectural impact of hypothetical changes.
//!
//! "What if I move this file?" / "What if I add this dependency?" / "What if I break this cycle?"
//! → Simulates the change on a cloned graph, recomputes metrics, shows before/after diff.
//!
//! The metrics use the same edges as `compute_health` and `compute_arch`: module
//! declarations and type-only imports do not count. The layer and boundary rules see
//! every import.
//!
//! Zero side effects: operates on cloned data only.

use super::arch;
use super::cycles::{detect_cycles_detailed, is_cycle_edge, CycleEdge};
use super::rules::{check_edge_rules, RuleViolation, RulesConfig, Severity};
use super::stability::{compute_coupling_score, compute_stable_modules};
use super::types::is_mod_declaration_edge;
use crate::core::snapshot::{flatten_files_ref, Snapshot};
use crate::core::types::{EntryPoint, ImportEdge, ImportKind};
use std::collections::{HashMap, HashSet};

// ── Public types ──

/// A hypothetical change to simulate against the dependency graph.
/// Each variant describes a single atomic graph mutation.
#[derive(Debug, Clone)]
pub enum WhatIfAction {
    /// Move/rename a file: rewrites all edges referencing old_path → new_path.
    /// Simulates refactoring a file to a different module without changing behavior.
    MoveFile { old_path: String, new_path: String },

    /// Add a new import edge between two files.
    /// Simulates adding a dependency (e.g., importing a utility module).
    AddEdge { from: String, to: String },

    /// Remove an import edge between two files.
    /// Simulates decoupling (removing an import statement).
    RemoveEdge { from: String, to: String },

    /// Remove a file entirely along with all its incoming and outgoing edges.
    /// Simulates deleting a file from the codebase.
    RemoveFile { path: String },

    /// Break a specific cycle by removing the weakest edge in the cycle:
    /// the import of the file that the fewest other files import.
    BreakCycle { files: Vec<String> },

    /// Remove the cut edges of every runtime import cycle at once.
    CutCycles,
}

/// Result of a what-if simulation — before/after comparison of architecture metrics.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WhatIfResult {
    /// Human-readable description of the simulated action
    pub action_description: String,

    // ── Before state ──
    /// Architecture score before the simulated change
    pub score_before: f64,
    /// Maximum dependency depth before
    pub max_level_before: u32,
    /// Upward dependency violation count before
    pub upward_violations_before: usize,
    /// Maximum blast radius before
    pub max_blast_before: u32,
    /// Runtime import cycle count before
    pub cycles_before: usize,
    /// Module coupling score before
    pub coupling_before: f64,
    /// Runtime imports that cross a module boundary before
    pub cross_module_edges_before: usize,
    /// Layer and boundary violations before; `None` without a `rules.toml`
    pub boundary_violations_before: Option<usize>,

    // ── After state ──
    /// Architecture score after the simulated change
    pub score_after: f64,
    /// Maximum dependency depth after
    pub max_level_after: u32,
    /// Upward dependency violation count after
    pub upward_violations_after: usize,
    /// Maximum blast radius after
    pub max_blast_after: u32,
    /// Runtime import cycle count after
    pub cycles_after: usize,
    /// Module coupling score after
    pub coupling_after: f64,
    /// Runtime imports that cross a module boundary after
    pub cross_module_edges_after: usize,
    /// Layer and boundary violations after; `None` without a `rules.toml`
    pub boundary_violations_after: Option<usize>,

    // ── Delta ──
    /// Whether the change makes something better and nothing worse
    pub improved: bool,
    /// Human-readable change descriptions
    pub changes: Vec<String>,

    /// Per-file level changes (only files whose level changed)
    pub level_changes: Vec<LevelChange>,

    /// Layer and boundary violations that the change adds
    pub added_boundary_violations: Vec<String>,
    /// Layer and boundary violations that the change resolves
    pub resolved_boundary_violations: Vec<String>,
    /// Imports removed to break cycles (`BreakCycle` and `CutCycles`)
    pub cut_edges: Vec<CycleEdge>,
    /// Why the simulated action may not do what was meant, e.g. an unknown file
    pub warnings: Vec<String>,
}

/// A single file's level change from a what-if simulation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LevelChange {
    /// File path that changed level
    pub file: String,
    /// Dependency level before the simulated action
    pub level_before: u32,
    /// Dependency level after the simulated action
    pub level_after: u32,
}

// ── Public API ──

/// Refuse a move of a file that was not scanned, or onto a file that exists.
pub fn validate_action(action: &WhatIfAction, snapshot: &Snapshot) -> Result<(), String> {
    let WhatIfAction::MoveFile { old_path, new_path } = action else {
        return Ok(());
    };
    let files = flatten_files_ref(&snapshot.root);
    let scanned = |path: &str| files.iter().any(|f| f.path == path);
    if !scanned(old_path) {
        return Err(format!("move-file: {old_path} is not among the scanned files"));
    }
    if scanned(new_path) {
        return Err(format!("move-file: {new_path} already exists"));
    }
    Ok(())
}

/// Run a what-if simulation: apply action to a cloned graph, compare before/after.
/// Does not check `.sentrux/rules.toml`; see `simulate_with_rules`.
pub fn simulate(
    edges: &[ImportEdge],
    entry_points: &[EntryPoint],
    action: &WhatIfAction,
) -> WhatIfResult {
    simulate_with_rules(edges, entry_points, action, None)
}

/// Like `simulate`, and also check the layer and boundary rules before and after.
pub fn simulate_with_rules(
    edges: &[ImportEdge],
    _entry_points: &[EntryPoint],
    action: &WhatIfAction,
    rules: Option<&RulesConfig>,
) -> WhatIfResult {
    run_actions(edges, std::slice::from_ref(action), rules)
}

#[allow(dead_code)] // Available for compound what-if from MCP
pub fn simulate_sequence(
    edges: &[ImportEdge],
    _entry_points: &[EntryPoint],
    actions: &[WhatIfAction],
) -> WhatIfResult {
    run_actions(edges, actions, None)
}

fn run_actions(edges: &[ImportEdge], actions: &[WhatIfAction], rules: Option<&RulesConfig>) -> WhatIfResult {
    let before = compute_arch_snapshot(edges, rules);
    let mut current = edges.to_vec();
    let mut descriptions = Vec::new();
    let mut cut_edges = Vec::new();
    let mut warnings = Vec::new();
    for action in actions {
        let applied = apply_action(&current, action);
        current = applied.edges;
        descriptions.push(applied.description);
        cut_edges.extend(applied.cut_edges);
        warnings.extend(applied.warnings);
    }
    let after = compute_arch_snapshot(&current, rules);
    let description = if descriptions.is_empty() {
        "(no changes)".to_string()
    } else {
        descriptions.join(" \u{2192} ")
    };

    let mut result = build_whatif_result(description, &before, &after);
    (result.added_boundary_violations, result.resolved_boundary_violations) =
        diff_edge_violations(&before, &after, actions);
    result.cut_edges = cut_edges;
    result.warnings = warnings;
    result
}

/// Snapshot of architecture metrics at a single point in time.
struct ArchMetricSnapshot {
    levels: HashMap<String, u32>,
    max_level: u32,
    violation_count: usize,
    max_blast: u32,
    score: f64,
    cycles: usize,
    coupling: f64,
    cross_module_edges: usize,
    /// Runtime imports, without module declarations.
    edge_count: usize,
    /// Layer and boundary violations, each with the number of its rule.
    edge_violations: Option<Vec<(usize, RuleViolation)>>,
}

/// Compute all architecture metrics for a set of edges.
fn compute_arch_snapshot(edges: &[ImportEdge], rules: Option<&RulesConfig>) -> ArchMetricSnapshot {
    let runtime_edges: Vec<ImportEdge> = edges.iter().filter(|e| is_cycle_edge(e)).cloned().collect();

    let (levels, max_level) = arch::compute_levels(&runtime_edges);
    let violations = arch::find_upward_violations(&runtime_edges, &levels);
    let blast = arch::compute_blast_radius(&runtime_edges);
    let max_blast = blast.values().copied().max().unwrap_or(0);
    let ratio = if runtime_edges.is_empty() {
        0.0
    } else {
        violations.len() as f64 / runtime_edges.len() as f64
    };
    let (coupling, cross_module_edges, _) =
        compute_coupling_score(&runtime_edges, &compute_stable_modules(&runtime_edges));
    ArchMetricSnapshot {
        levels,
        max_level,
        violation_count: violations.len(),
        max_blast,
        score: score_from_ratio(ratio),
        cycles: detect_cycles_detailed(&runtime_edges).len(),
        coupling,
        cross_module_edges,
        edge_count: runtime_edges.len(),
        edge_violations: rules.map(|cfg| check_edge_rules(cfg, edges)),
    }
}

impl ArchMetricSnapshot {
    fn boundary_count(&self) -> Option<usize> {
        self.edge_violations.as_ref().map(Vec::len)
    }
}

/// Whether the change makes something better and nothing worse.
///
/// Coupling and score are ratios to the number of imports. Removing a healthy
/// import raises them and adding one lowers them, so they only count as worse or
/// better when the number of imports does not explain the difference.
fn is_improvement(before: &ArchMetricSnapshot, after: &ArchMetricSnapshot) -> bool {
    let fewer_edges = after.edge_count < before.edge_count;
    let more_edges = after.edge_count > before.edge_count;
    let counts = |s: &ArchMetricSnapshot| {
        [s.violation_count, s.cycles, s.boundary_count().unwrap_or(0), s.max_blast as usize]
    };
    let (b, a) = (counts(before), counts(after));

    let worse = a.iter().zip(&b).any(|(a, b)| a > b)
        || (!fewer_edges
            && (after.coupling > before.coupling + f64::EPSILON
                || after.score < before.score - f64::EPSILON));
    let better = a.iter().zip(&b).any(|(a, b)| a < b)
        || after.max_level < before.max_level
        || fewer_edges
        || (!more_edges
            && (after.coupling < before.coupling - f64::EPSILON
                || after.score > before.score + f64::EPSILON));
    better && !worse
}

/// Build a WhatIfResult from before/after snapshots.
fn build_whatif_result(
    description: String,
    before: &ArchMetricSnapshot,
    after: &ArchMetricSnapshot,
) -> WhatIfResult {
    let mut changes = Vec::new();
    compare_metric(&mut changes, "Max level", before.max_level as usize, after.max_level as usize);
    compare_metric(&mut changes, "Upward violations", before.violation_count, after.violation_count);
    compare_metric(&mut changes, "Max blast radius", before.max_blast as usize, after.max_blast as usize);
    compare_metric(&mut changes, "Import cycles", before.cycles, after.cycles);
    if (after.coupling - before.coupling).abs() >= 0.0005 {
        let arrow = if after.coupling < before.coupling { "↓" } else { "↑" };
        changes.push(format!("Coupling: {:.3} → {:.3} {arrow}", before.coupling, after.coupling));
    }
    compare_metric(&mut changes, "Cross-module edges", before.cross_module_edges, after.cross_module_edges);
    if let (Some(b), Some(a)) = (before.boundary_count(), after.boundary_count()) {
        compare_metric(&mut changes, "Boundary violations", b, a);
    }
    compare_metric(&mut changes, "Runtime edges", before.edge_count, after.edge_count);

    WhatIfResult {
        action_description: description,
        score_before: before.score,
        max_level_before: before.max_level,
        upward_violations_before: before.violation_count,
        max_blast_before: before.max_blast,
        cycles_before: before.cycles,
        coupling_before: before.coupling,
        cross_module_edges_before: before.cross_module_edges,
        boundary_violations_before: before.boundary_count(),
        score_after: after.score,
        max_level_after: after.max_level,
        upward_violations_after: after.violation_count,
        max_blast_after: after.max_blast,
        cycles_after: after.cycles,
        coupling_after: after.coupling,
        cross_module_edges_after: after.cross_module_edges,
        boundary_violations_after: after.boundary_count(),
        improved: is_improvement(before, after),
        changes,
        level_changes: compute_level_changes(&before.levels, &after.levels),
        added_boundary_violations: Vec::new(),
        resolved_boundary_violations: Vec::new(),
        cut_edges: Vec::new(),
        warnings: Vec::new(),
    }
}

/// The violations that the actions add and resolve. A violation of the same rule
/// by the same import stays the same one when a file in it moves.
fn diff_edge_violations(
    before: &ArchMetricSnapshot,
    after: &ArchMetricSnapshot,
    actions: &[WhatIfAction],
) -> (Vec<String>, Vec<String>) {
    let (Some(before), Some(after)) = (&before.edge_violations, &after.edge_violations) else {
        return (Vec::new(), Vec::new());
    };
    let moved = |file: &str| {
        actions.iter().fold(file.to_string(), |file, action| match action {
            WhatIfAction::MoveFile { old_path, new_path } if *old_path == file => new_path.clone(),
            _ => file,
        })
    };
    type Key = (usize, bool, Vec<String>);
    let key = |rule: usize, v: &RuleViolation, files: Vec<String>| -> Key {
        (rule, v.severity == Severity::Error, files)
    };
    let before_keys: Vec<Key> = before
        .iter()
        .map(|(rule, v)| key(*rule, v, v.files.iter().map(|f| moved(f)).collect()))
        .collect();
    let after_keys: Vec<Key> = after.iter().map(|(rule, v)| key(*rule, v, v.files.clone())).collect();

    let not_in = |items: &[(usize, RuleViolation)], keys: &[Key], other: &[Key]| -> Vec<String> {
        let other: HashSet<&Key> = other.iter().collect();
        items
            .iter()
            .zip(keys)
            .filter(|(_, key)| !other.contains(key))
            .map(|((_, v), _)| match v.severity {
                Severity::Error => v.message.clone(),
                Severity::Warning => format!("{} (warning)", v.message),
            })
            .collect()
    };
    (
        not_in(after, &after_keys, &before_keys),
        not_in(before, &before_keys, &after_keys),
    )
}

/// Find the best edge to remove from a cycle to minimize architectural impact.
/// Uses fan-in heuristic: remove the edge whose target has the lowest fan-in
/// (least depended-on file), breaking the cycle with minimal disruption.
/// Only runtime imports that are part of a cycle among `cycle_files` qualify.
pub fn find_best_cycle_break(
    edges: &[ImportEdge],
    cycle_files: &[String],
) -> Option<(String, String)> {
    let cycle_set: HashSet<&str> = cycle_files.iter().map(|s| s.as_str()).collect();
    let among_files: Vec<ImportEdge> = edges
        .iter()
        .filter(|e| cycle_set.contains(e.from_file.as_str()) && cycle_set.contains(e.to_file.as_str()))
        .cloned()
        .collect();

    // Build fan-in counts for cycle files — edge with lowest target fan-in
    // is the weakest link (fewest other files depend on that import).
    let mut fan_in: HashMap<&str, u32> = HashMap::new();
    for e in edges.iter().filter(|e| is_cycle_edge(e)) {
        *fan_in.entry(e.to_file.as_str()).or_default() += 1;
    }

    detect_cycles_detailed(&among_files)
        .into_iter()
        .flat_map(|cycle| cycle.edges)
        .min_by_key(|e| (fan_in.get(e.to.as_str()).copied().unwrap_or(0), e.clone()))
        .map(|e| (e.from, e.to))
}

// ── Internal helpers ──

/// The graph after one action, and what to tell the user about it.
#[derive(Default)]
struct AppliedAction {
    edges: Vec<ImportEdge>,
    description: String,
    cut_edges: Vec<CycleEdge>,
    warnings: Vec<String>,
}

fn apply_action(edges: &[ImportEdge], action: &WhatIfAction) -> AppliedAction {
    match action {
        WhatIfAction::MoveFile { old_path, new_path } => apply_move(edges, old_path, new_path),
        WhatIfAction::AddEdge { from, to } => apply_add_edge(edges, from, to),
        WhatIfAction::RemoveEdge { from, to } => apply_remove_edge(edges, from, to),
        WhatIfAction::RemoveFile { path } => apply_remove_file(edges, path),
        WhatIfAction::BreakCycle { files } => apply_break_cycle(edges, files),
        WhatIfAction::CutCycles => apply_cut_cycles(edges),
    }
}

fn in_graph(edges: &[ImportEdge], file: &str) -> bool {
    edges.iter().any(|e| e.from_file == file || e.to_file == file)
}

fn without_edges(edges: &[ImportEdge], removed: &[CycleEdge]) -> Vec<ImportEdge> {
    let removed: HashSet<(&str, &str)> = removed.iter().map(|e| (e.from.as_str(), e.to.as_str())).collect();
    edges
        .iter()
        .filter(|e| !removed.contains(&(e.from_file.as_str(), e.to_file.as_str())))
        .cloned()
        .collect()
}

fn apply_move(edges: &[ImportEdge], old_path: &str, new_path: &str) -> AppliedAction {
    let mut warnings = Vec::new();
    if !in_graph(edges, old_path) {
        warnings.push(format!("{old_path} has no imports in the graph, so moving it changes nothing"));
    } else if in_graph(edges, new_path) {
        warnings.push(format!("{new_path} already exists; the imports of both files are merged"));
    }

    let rename = |file: &str| if file == old_path { new_path.to_string() } else { file.to_string() };
    let mut new_edges = Vec::with_capacity(edges.len());
    let mut dropped_declarations = 0usize;
    for e in edges {
        let moved = ImportEdge { from_file: rename(&e.from_file), to_file: rename(&e.to_file), kind: e.kind };
        // A declaration such as Rust `mod x;` moves to the new parent; it does not
        // turn into an import across directories.
        if is_mod_declaration_edge(e) && !is_mod_declaration_edge(&moved) {
            dropped_declarations += 1;
        } else if moved.from_file != moved.to_file || e.from_file == e.to_file {
            new_edges.push(moved);
        }
    }
    if dropped_declarations > 0 {
        warnings.push(format!(
            "{dropped_declarations} module declaration(s) of {old_path} left out: they have to move with the file"
        ));
    }
    AppliedAction {
        edges: new_edges,
        description: format!("Move {old_path} \u{2192} {new_path}"),
        warnings,
        ..Default::default()
    }
}

fn apply_add_edge(edges: &[ImportEdge], from: &str, to: &str) -> AppliedAction {
    let mut warnings: Vec<String> = [from, to]
        .iter()
        .filter(|file| !in_graph(edges, file))
        .map(|file| format!("{file} is not in the import graph yet"))
        .collect();
    let mut new_edges = edges.to_vec();
    match new_edges.iter_mut().find(|e| e.from_file == from && e.to_file == to) {
        Some(existing) if existing.kind == ImportKind::Runtime => {
            warnings.push(format!("{from} already imports {to}"));
        }
        // A type-only import that also becomes a value import is one runtime edge.
        Some(existing) => existing.kind = ImportKind::Runtime,
        None => new_edges.push(ImportEdge {
            from_file: from.to_string(),
            to_file: to.to_string(),
            kind: ImportKind::Runtime,
        }),
    }
    AppliedAction {
        edges: new_edges,
        description: format!("Add edge {from} \u{2192} {to}"),
        warnings,
        ..Default::default()
    }
}

fn apply_remove_edge(edges: &[ImportEdge], from: &str, to: &str) -> AppliedAction {
    let new_edges = without_edges(edges, &[CycleEdge { from: from.to_string(), to: to.to_string() }]);
    let warnings = if new_edges.len() == edges.len() {
        vec![format!("{from} does not import {to}, so nothing changes")]
    } else {
        Vec::new()
    };
    AppliedAction {
        edges: new_edges,
        description: format!("Remove edge {from} \u{2192} {to}"),
        warnings,
        ..Default::default()
    }
}

fn apply_remove_file(edges: &[ImportEdge], path: &str) -> AppliedAction {
    let new_edges: Vec<ImportEdge> = edges
        .iter()
        .filter(|e| e.from_file != path && e.to_file != path)
        .cloned()
        .collect();
    let warnings = if new_edges.len() == edges.len() {
        vec![format!("{path} has no imports in the graph, so removing it changes nothing")]
    } else {
        Vec::new()
    };
    AppliedAction {
        edges: new_edges,
        description: format!("Remove file {path}"),
        warnings,
        ..Default::default()
    }
}

fn apply_break_cycle(edges: &[ImportEdge], files: &[String]) -> AppliedAction {
    let Some((from, to)) = find_best_cycle_break(edges, files) else {
        return AppliedAction {
            edges: edges.to_vec(),
            description: "No cycle edge found to break".to_string(),
            warnings: vec![format!("no runtime import cycle among {}", files.join(", "))],
            ..Default::default()
        };
    };
    let description = format!("Break cycle: remove {from} \u{2192} {to}");
    let cut_edges = vec![CycleEdge { from, to }];
    AppliedAction {
        edges: without_edges(edges, &cut_edges),
        description,
        cut_edges,
        ..Default::default()
    }
}

fn apply_cut_cycles(edges: &[ImportEdge]) -> AppliedAction {
    let cycles = detect_cycles_detailed(edges);
    let description = if cycles.is_empty() {
        "No import cycles to cut".to_string()
    } else {
        format!("Cut {} import cycle(s)", cycles.len())
    };
    let cut_edges: Vec<CycleEdge> = cycles.into_iter().flat_map(|c| c.cut_edges).collect();
    AppliedAction {
        edges: without_edges(edges, &cut_edges),
        description,
        cut_edges,
        ..Default::default()
    }
}

fn compare_metric(changes: &mut Vec<String>, name: &str, before: usize, after: usize) {
    if before != after {
        let arrow = if after < before { "↓" } else { "↑" };
        changes.push(format!("{name}: {before} → {after} {arrow}"));
    }
}

fn compute_level_changes(
    before: &HashMap<String, u32>,
    after: &HashMap<String, u32>,
) -> Vec<LevelChange> {
    let mut changes = Vec::new();

    // Check all files in either map
    let mut all_files: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for k in before.keys() {
        all_files.insert(k.as_str());
    }
    for k in after.keys() {
        all_files.insert(k.as_str());
    }

    for file in all_files {
        let lb = before.get(file).copied().unwrap_or(0);
        let la = after.get(file).copied().unwrap_or(0);
        if lb != la {
            changes.push(LevelChange {
                file: file.to_string(),
                level_before: lb,
                level_after: la,
            });
        }
    }

    // Sort by absolute delta descending (largest changes first)
    changes.sort_by(|a, b| {
        let a_delta = (a.level_before as i64 - a.level_after as i64).abs();
        let b_delta = (b.level_before as i64 - b.level_after as i64).abs();
        b_delta.cmp(&a_delta).then_with(|| a.file.cmp(&b.file))
    });

    changes
}

/// Delegate to arch::score_levelization to keep thresholds in a single place.
fn score_from_ratio(upward_ratio: f64) -> f64 {
    crate::metrics::arch::score_levelization(upward_ratio)
}

#[cfg(test)]
mod tests;
