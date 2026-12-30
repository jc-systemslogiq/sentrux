//! Tests for the comparison of two reports.

use super::*;
use crate::metrics::rules::Severity;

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
