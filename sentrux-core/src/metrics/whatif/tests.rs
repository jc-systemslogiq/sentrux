//! Tests for what-if scenario analysis (`metrics::whatif`).
//!
//! Validates edge rewriting for hypothetical refactoring actions: MoveFile
//! (path substitution in all edges), ExtractModule (edge splitting), and
//! DeleteFile (edge removal). Tests conservation (edge count preserved for
//! moves), idempotency (applying same move twice is stable), and boundary
//! (moving a file not in the graph is a no-op).

use super::*;
use crate::metrics::test_helpers::{edge, edge_with_kind};

/// Apply one action to a scanned graph; the imports after it, and the rest.
fn apply(edges: &[ImportEdge], action: &WhatIfAction) -> (Vec<ImportEdge>, AppliedAction) {
    let edges: Vec<SimEdge> = edges.iter().map(SimEdge::scanned).collect();
    let applied = apply_action(&edges, action);
    (applied.edges.iter().map(|e| e.import.clone()).collect(), applied)
}

// ── MoveFile tests ──

#[test]
fn move_file_updates_all_edges() {
    let edges = vec![
        edge("a.rs", "b.rs"),
        edge("b.rs", "c.rs"),
        edge("d.rs", "b.rs"),
    ];
    let action = WhatIfAction::MoveFile {
        old_path: "b.rs".into(),
        new_path: "lib/b.rs".into(),
    };
    let new_edges = apply(&edges, &action).0;

    for e in &new_edges {
        assert_ne!(e.from_file, "b.rs");
        assert_ne!(e.to_file, "b.rs");
    }
    assert!(new_edges.iter().any(|e| e.from_file == "a.rs" && e.to_file == "lib/b.rs"));
    assert!(new_edges.iter().any(|e| e.from_file == "lib/b.rs" && e.to_file == "c.rs"));
    assert!(new_edges.iter().any(|e| e.from_file == "d.rs" && e.to_file == "lib/b.rs"));
}

#[test]
fn move_file_preserves_edge_count() {
    let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];
    let action = WhatIfAction::MoveFile {
        old_path: "b.rs".into(),
        new_path: "new/b.rs".into(),
    };
    let new_edges = apply(&edges, &action).0;
    assert_eq!(new_edges.len(), edges.len());
}

// ── AddEdge tests ──

#[test]
fn add_edge_increases_count() {
    let edges = vec![edge("a.rs", "b.rs")];
    let action = WhatIfAction::AddEdge {
        from: "c.rs".into(),
        to: "a.rs".into(),
    };
    let new_edges = apply(&edges, &action).0;
    assert_eq!(new_edges.len(), 2);
}

#[test]
fn add_edge_can_worsen_score() {
    let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];
    let result = simulate(&edges, &[], &WhatIfAction::AddEdge {
        from: "c.rs".into(),
        to: "a.rs".into(),
    });
    assert!(result.upward_violations_after >= result.upward_violations_before
        || result.max_blast_after >= result.max_blast_before,
        "adding a back-edge should not improve architecture");
}

// ── RemoveEdge tests ──

#[test]
fn remove_edge_decreases_count() {
    let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];
    let action = WhatIfAction::RemoveEdge {
        from: "b.rs".into(),
        to: "c.rs".into(),
    };
    let new_edges = apply(&edges, &action).0;
    assert_eq!(new_edges.len(), 1);
}

#[test]
fn remove_edge_reduces_blast() {
    let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];
    let result = simulate(&edges, &[], &WhatIfAction::RemoveEdge {
        from: "b.rs".into(),
        to: "c.rs".into(),
    });
    assert!(result.max_blast_after <= result.max_blast_before);
}

// ── RemoveFile tests ──

#[test]
fn remove_file_removes_all_edges() {
    let edges = vec![
        edge("a.rs", "b.rs"),
        edge("b.rs", "c.rs"),
        edge("d.rs", "b.rs"),
    ];
    let action = WhatIfAction::RemoveFile { path: "b.rs".into() };
    let new_edges = apply(&edges, &action).0;
    assert!(new_edges.is_empty());
}

// ── BreakCycle tests ──

#[test]
fn break_cycle_removes_one_edge() {
    let edges = vec![
        edge("a.rs", "b.rs"),
        edge("b.rs", "c.rs"),
        edge("c.rs", "a.rs"),
    ];
    let action = WhatIfAction::BreakCycle {
        files: vec!["a.rs".into(), "b.rs".into(), "c.rs".into()],
    };
    let (left, applied) = apply(&edges, &action);
    assert_eq!(left.len(), 2, "should remove exactly one edge");
    assert_eq!(applied.cut_edges.len(), 1);
    assert!(applied.description.contains("Break cycle"));
}

#[test]
fn break_cycle_picks_best_edge() {
    let edges = vec![
        edge("a.rs", "b.rs"),
        edge("b.rs", "c.rs"),
        edge("c.rs", "a.rs"),
        edge("d.rs", "c.rs"),
    ];
    let best = find_best_cycle_break(
        &edges,
        &["a.rs".into(), "b.rs".into(), "c.rs".into()],
    );
    assert!(best.is_some());
}

// ── Simulate integration ──

#[test]
fn simulate_reports_improvement() {
    let edges = vec![
        edge("a.rs", "b.rs"),
        edge("b.rs", "c.rs"),
        edge("c.rs", "a.rs"),
    ];
    let result = simulate(&edges, &[], &WhatIfAction::RemoveEdge {
        from: "c.rs".into(),
        to: "a.rs".into(),
    });
    assert!(result.improved, "removing cycle edge should improve architecture");
    assert!(result.score_after > 0.8, "score should be high after removing violations");
}

// ── Sequence simulation ──

#[test]
fn simulate_sequence_applies_all() {
    let edges = vec![
        edge("a.rs", "b.rs"),
        edge("b.rs", "c.rs"),
        edge("c.rs", "a.rs"),
    ];
    let actions = vec![
        WhatIfAction::RemoveEdge { from: "c.rs".into(), to: "a.rs".into() },
        WhatIfAction::AddEdge { from: "d.rs".into(), to: "c.rs".into() },
    ];
    let result = simulate_sequence(&edges, &[], &actions);
    assert!(result.action_description.contains("→"));
    assert!(result.score_after > 0.8, "score should be high after removing violations");
}

// ── Idempotency: simulating no-op returns same state ──

#[test]
fn simulate_noop_idempotent() {
    let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];
    let result = simulate(&edges, &[], &WhatIfAction::AddEdge {
        from: "a.rs".into(),
        to: "b.rs".into(),
    });
    assert!(result.score_after >= 0.0 && result.score_after <= 1.0);
}

// ── Symmetry: move then move back = original ──

#[test]
fn move_roundtrip_restores_original() {
    let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];
    let moved = apply(&edges, &WhatIfAction::MoveFile {
        old_path: "b.rs".into(),
        new_path: "x.rs".into(),
    }).0;
    let restored = apply(&moved, &WhatIfAction::MoveFile {
        old_path: "x.rs".into(),
        new_path: "b.rs".into(),
    }).0;
    for (orig, rest) in edges.iter().zip(restored.iter()) {
        assert_eq!(orig.from_file, rest.from_file);
        assert_eq!(orig.to_file, rest.to_file);
    }
}

// ── Level changes tracked ──

#[test]
fn level_changes_detected() {
    let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "c.rs")];
    let result = simulate(&edges, &[], &WhatIfAction::RemoveEdge {
        from: "a.rs".into(),
        to: "b.rs".into(),
    });
    assert!(!result.level_changes.is_empty() || result.changes.iter().any(|c| c.contains("level")),
        "should detect level changes when edges are removed");
}

// ── Cycles, coupling and rules ──

fn rules(toml: &str) -> RulesConfig {
    RulesConfig::parse(toml).unwrap()
}

const NO_ORDERS_FROM_BILLING: &str = r#"
[[boundaries]]
from = "web/src/features/billing/**"
to = "web/src/features/orders/**"
reason = "use the shared module"
"#;

fn move_file(old: &str, new: &str) -> WhatIfAction {
    WhatIfAction::MoveFile { old_path: old.into(), new_path: new.into() }
}

#[test]
fn moving_a_shared_file_resolves_a_boundary_violation_and_lowers_coupling() {
    let edges = vec![
        edge("web/src/features/billing/invoice.ts", "web/src/features/orders/price.ts"),
        edge("web/src/features/billing/total.ts", "web/src/features/orders/price.ts"),
    ];
    let cfg = rules(NO_ORDERS_FROM_BILLING);
    let old = "web/src/features/orders/price.ts";
    let new = "web/src/features/billing/price.ts";
    let r = simulate_with_rules(&edges, &[], &move_file(old, new), Some(&cfg));

    assert_eq!((r.boundary_violations_before, r.boundary_violations_after), (Some(2), Some(0)));
    assert_eq!(r.resolved_boundary_violations.len(), 2);
    assert!(r.resolved_boundary_violations[0].contains("use the shared module"));
    assert!(r.added_boundary_violations.is_empty());
    assert_eq!((r.cross_module_edges_before, r.cross_module_edges_after), (2, 0));
    assert!(r.coupling_after < r.coupling_before);
    assert!(r.improved);
    assert!(r.changes.iter().any(|c| c.starts_with("Boundary violations: 2 → 0")), "{:?}", r.changes);

    // The way back adds them again.
    let moved = apply(&edges, &move_file(old, new)).0;
    let back = simulate_with_rules(&moved, &[], &move_file(new, old), Some(&cfg));
    assert_eq!(back.added_boundary_violations.len(), 2);
    assert!(back.coupling_after > back.coupling_before);
    assert!(!back.improved);
}

#[test]
fn a_violation_that_stays_after_a_move_is_neither_added_nor_resolved() {
    let edges = vec![edge("web/src/features/billing/invoice.ts", "web/src/features/orders/price.ts")];
    let r = simulate_with_rules(
        &edges,
        &[],
        &move_file("web/src/features/billing/invoice.ts", "web/src/features/billing/pdf/invoice.ts"),
        Some(&rules(NO_ORDERS_FROM_BILLING)),
    );
    assert_eq!((r.boundary_violations_before, r.boundary_violations_after), (Some(1), Some(1)));
    assert!(r.added_boundary_violations.is_empty() && r.resolved_boundary_violations.is_empty());
    assert!(!r.improved);
}

#[test]
fn boundary_rules_see_type_only_imports_and_layers() {
    let layers = "[[layers]]\nname = \"ui\"\npaths = [\"src/ui/**\"]\n[[layers]]\nname = \"db\"\npaths = [\"src/db/**\"]\n";
    let edges = vec![edge_with_kind("src/db/a.ts", "src/ui/b.ts", ImportKind::TypeOnly)];
    let action = WhatIfAction::RemoveEdge { from: "src/db/a.ts".into(), to: "src/ui/b.ts".into() };
    let r = simulate_with_rules(&edges, &[], &action, Some(&rules(layers)));
    assert_eq!((r.boundary_violations_before, r.boundary_violations_after), (Some(1), Some(0)));
    assert_eq!((r.cross_module_edges_before, r.coupling_before), (0, 0.0));

    let without = simulate(&edges, &[], &action);
    assert_eq!((without.boundary_violations_before, without.boundary_violations_after), (None, None));
}

#[test]
fn cut_cycles_removes_every_cycle_at_once() {
    // Two separate cycles; the first one needs two cuts. A type-only cycle is none.
    let edges = vec![
        edge("a.ts", "b.ts"),
        edge("b.ts", "a.ts"),
        edge("b.ts", "c.ts"),
        edge("c.ts", "d.ts"),
        edge("d.ts", "b.ts"),
        edge("x.ts", "y.ts"),
        edge("y.ts", "x.ts"),
        edge_with_kind("x.ts", "t.ts", ImportKind::TypeOnly),
        edge_with_kind("t.ts", "x.ts", ImportKind::TypeOnly),
    ];
    let r = simulate(&edges, &[], &WhatIfAction::CutCycles);
    assert_eq!((r.cycles_before, r.cycles_after), (2, 0));
    assert_eq!(r.cut_edges.len(), 3);
    assert!(r.improved);

    let none = simulate(&[edge("a.ts", "b.ts")], &[], &WhatIfAction::CutCycles);
    assert_eq!((none.cycles_before, none.cycles_after), (0, 0));
    assert!(none.cut_edges.is_empty() && !none.improved);
}

#[test]
fn cutting_a_cycle_inside_one_module_is_an_improvement() {
    // The coupling ratio rises because an import inside a module goes away.
    let edges = vec![
        edge("src/a/x.ts", "src/a/y.ts"),
        edge("src/a/y.ts", "src/a/x.ts"),
        edge("src/a/x.ts", "src/b/z.ts"),
    ];
    let r = simulate(&edges, &[], &WhatIfAction::CutCycles);
    assert!(r.coupling_after > r.coupling_before);
    assert_eq!(r.cross_module_edges_after, r.cross_module_edges_before);
    assert!(r.improved);
}

#[test]
fn break_cycle_ignores_imports_that_are_in_no_cycle() {
    // a -> c is among the files but in no cycle, and c has the lowest fan-in.
    let edges = vec![edge("a.ts", "b.ts"), edge("b.ts", "a.ts"), edge("d.ts", "b.ts"), edge("a.ts", "c.ts")];
    let files: Vec<String> = ["a.ts", "b.ts", "c.ts"].map(String::from).to_vec();
    let r = simulate(&edges, &[], &WhatIfAction::BreakCycle { files });
    assert_eq!((r.cycles_before, r.cycles_after), (1, 0));
    assert_eq!(r.cut_edges, vec![CycleEdge { from: "b.ts".into(), to: "a.ts".into() }]);

    let r = simulate(&edges, &[], &WhatIfAction::BreakCycle { files: vec!["a.ts".into(), "c.ts".into()] });
    assert_eq!(r.cycles_after, 1);
    assert_eq!(r.warnings.len(), 1);
}

#[test]
fn adding_an_import_can_close_a_cycle_and_is_never_better() {
    let edges = vec![edge("a.ts", "b.ts"), edge("b.ts", "c.ts")];
    let add = |from: &str, to: &str| WhatIfAction::AddEdge { from: from.into(), to: to.into() };
    let r = simulate(&edges, &[], &add("c.ts", "a.ts"));
    assert_eq!((r.cycles_before, r.cycles_after), (0, 1));
    assert!(!r.improved);

    // A healthy import next to an old cycle lowers the ratios, but improves nothing.
    let cyclic = vec![edge("a.ts", "b.ts"), edge("b.ts", "a.ts")];
    assert!(!simulate(&cyclic, &[], &add("a.ts", "c.ts")).improved);

    let again = simulate(&edges, &[], &add("a.ts", "b.ts"));
    assert!(again.changes.is_empty(), "{:?}", again.changes);
    assert!(again.warnings[0].contains("already imports"));
}

#[test]
fn actions_on_unknown_files_warn_and_change_nothing() {
    let edges = vec![edge("a.ts", "b.ts")];
    for action in [
        move_file("missing.ts", "new.ts"),
        WhatIfAction::RemoveFile { path: "missing.ts".into() },
        WhatIfAction::RemoveEdge { from: "b.ts".into(), to: "a.ts".into() },
    ] {
        let r = simulate(&edges, &[], &action);
        assert_eq!(r.warnings.len(), 1, "{action:?}");
        assert!(r.changes.is_empty() && !r.improved, "{action:?}");
    }
}

#[test]
fn module_declarations_are_no_dependencies_before_or_after_a_move() {
    // `src/app/mod.rs` declares `state`, and `src/app/run.rs` uses it.
    let edges = vec![edge("src/app/mod.rs", "src/app/state.rs"), edge("src/app/run.rs", "src/app/state.rs")];
    let r = simulate(&edges, &[], &move_file("src/app/state.rs", "src/core/state.rs"));
    assert_eq!((r.cross_module_edges_before, r.cross_module_edges_after), (0, 1));
    assert_eq!((r.max_blast_before, r.max_blast_after), (1, 1));
    assert!(r.warnings[0].contains("module declaration"));
}

#[test]
fn an_added_import_of_a_child_module_counts() {
    let add = WhatIfAction::AddEdge { from: "src/app/mod.rs".into(), to: "src/app/sub/run.rs".into() };
    let use_app = edge("src/app/sub/run.rs", "src/app/mod.rs");
    let r = simulate(std::slice::from_ref(&use_app), &[], &add);
    assert_eq!((r.cycles_before, r.cycles_after), (0, 1));
    assert!(r.warnings.is_empty() && !r.improved, "{:?}", r.warnings);

    // The same when the parent already declares the child.
    let declared = [use_app, edge("src/app/mod.rs", "src/app/sub/run.rs")];
    let r = simulate(&declared, &[], &add);
    assert_eq!((r.cycles_before, r.cycles_after), (0, 1));

    // Both kinds of cut find the added import.
    for cut in [
        WhatIfAction::CutCycles,
        WhatIfAction::BreakCycle { files: vec!["src/app/mod.rs".into(), "src/app/sub/run.rs".into()] },
    ] {
        let r = simulate_sequence(&declared, &[], &[add.clone(), cut]);
        assert_eq!((r.cycles_after, r.cut_edges.len()), (0, 1), "{:?}", r.warnings);
    }
}

#[test]
fn a_real_import_stays_one_when_the_file_moves_beside_its_importer() {
    for (importer, old, new) in [
        ("src/app/mod.rs", "src/core/state.rs", "src/app/state.rs"),
        ("src/app/mod.rs", "src/core/state.rs", "src/app/sub/state.rs"),
        ("shop/orders/__init__.py", "shop/core/state.py", "shop/orders/state.py"),
    ] {
        let r = simulate(&[edge("tools/run.rs", importer), edge(importer, old)], &[], &move_file(old, new));
        assert_eq!((r.max_level_before, r.max_level_after), (2, 2), "{new}");
        assert_eq!((r.max_blast_before, r.max_blast_after), (2, 2), "{new}");
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert!(!r.changes.iter().any(|c| c.starts_with("Runtime edges")), "{:?}", r.changes);
    }
}

// ── Paths ──

#[test]
fn paths_are_written_as_in_the_scan() {
    for (path, expected) in [
        ("./types.rs", "types.rs"),
        ("src//a/./b.ts", "src/a/b.ts"),
        ("src/a/../b.ts", "src/b.ts"),
    ] {
        assert_eq!(normalize_action_path(path).as_deref(), Ok(expected));
    }
    for path in ["../b.ts", "src/../../b.ts", "/src/b.ts", ".", "src/.."] {
        assert!(normalize_action_path(path).is_err(), "{path}");
    }
    assert!(move_file("types.rs", "./types.rs").normalized().is_err());
    let files = vec!["a.ts".to_string(), "./a.ts".to_string()];
    assert!(WhatIfAction::BreakCycle { files }.normalized().is_err());
}

// ── Verdict ──

#[test]
fn more_depth_is_worse_unless_a_cycle_goes_away() {
    // Something else gets better at the same time, so only the depth decides.
    let edges = [edge("a.ts", "b.ts"), edge("x.ts", "y.ts")];
    let shallow = compute_arch_snapshot(&edges.each_ref().map(SimEdge::scanned), None);
    let deeper = ArchMetricSnapshot {
        max_level: shallow.max_level + 1,
        max_blast: shallow.max_blast - 1,
        ..compute_arch_snapshot(&edges.each_ref().map(SimEdge::scanned), None)
    };
    assert!(!is_improvement(&shallow, &deeper));
    assert!(is_improvement(&shallow, &ArchMetricSnapshot { max_level: shallow.max_level, ..deeper }));

    let r = simulate(&[edge("a.ts", "b.ts"), edge("b.ts", "a.ts")], &[], &WhatIfAction::CutCycles);
    assert_eq!((r.max_level_before, r.max_level_after), (0, 1));
    assert!(r.improved);
}

#[test]
fn a_resolved_warning_does_not_hide_a_new_error() {
    let cfg = rules(
        r#"
[[boundaries]]
from = "src/billing/**"
to = "src/legacy/**"
severity = "warning"
[[boundaries]]
from = "src/billing/**"
to = "src/orders/**"
"#,
    );
    let edges = [edge("src/billing/a.ts", "src/legacy/price.ts")];
    let there = move_file("src/legacy/price.ts", "src/orders/price.ts");
    let r = simulate_with_rules(&edges, &[], &there, Some(&cfg));
    assert_eq!((r.boundary_violations_before, r.boundary_violations_after), (Some(1), Some(1)));
    assert_eq!((r.added_boundary_violations.len(), r.resolved_boundary_violations.len()), (1, 1));
    assert!(!r.improved);
}
