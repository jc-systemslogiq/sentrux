//! Tests for architectural rule enforcement (`metrics::rules`).
//!
//! Validates rule checking against snapshots: forbidden dependency detection,
//! layer violation checks, and rule pass/fail logic. Tests cover boundary
//! (no rules = all pass), oracle (known violations produce known failures),
//! and conservation (adding a rule never removes existing violations).
//! Uses synthetic snapshots with controlled import edges.

#[cfg(test)]
mod tests {
    use crate::metrics::rules::*;
    use crate::metrics::arch;
    use crate::metrics;
    use crate::core::types::ImportEdge;
    use crate::core::types::FileNode;
    use crate::core::snapshot::Snapshot;
    use std::collections::HashMap;
    use std::sync::Arc;

    use crate::metrics::test_helpers::{edge, file};

    fn make_snapshot(edges: Vec<ImportEdge>, files: Vec<FileNode>) -> Snapshot {
        Snapshot {
            root: Arc::new(FileNode {
                path: ".".into(),
                name: ".".into(),
                is_dir: true,
                lines: 0, logic: 0, comments: 0, blanks: 0, funcs: 0,
                mtime: 0.0, gs: String::new(), lang: String::new(),
                sa: None,
                children: Some(files),
            }),
            total_files: 0, total_lines: 0, total_dirs: 0,
            call_graph: vec![], import_graph: edges,
            inherit_graph: vec![], entry_points: vec![],
            exec_depth: HashMap::new(),
        }
    }

    // ── TOML parsing ──

    #[test]
    fn parse_minimal_rules() {
        let toml = r#"
[constraints]
max_cycles = 0
no_god_files = true
"#;
        let config: RulesConfig = toml::from_str(toml).unwrap();
        assert_eq!(config.constraints.max_cycles, Some(0));
        assert!(config.constraints.no_god_files);
        assert!(config.layers.is_empty());
        assert!(config.boundaries.is_empty());
    }

    #[test]
    fn parse_full_rules() {
        let toml = r#"
[constraints]
min_quality = 0.4
max_coupling_score = 0.35
max_cycles = 0
max_cc = 20
max_fn_lines = 80
no_god_files = true
max_upward_violations = 0

[[layers]]
name = "presentation"
paths = ["src/ui/*", "src/renderer/*"]
order = 0

[[layers]]
name = "domain"
paths = ["src/metrics.rs", "src/graph.rs", "src/arch.rs"]
order = 1

[[layers]]
name = "infrastructure"
paths = ["src/scanner.rs", "src/watcher.rs", "src/git.rs"]
order = 2

[[boundaries]]
from = "src/renderer/*"
to = "src/scanner.rs"
reason = "Renderer must not know about scanning"
"#;
        let config: RulesConfig = toml::from_str(toml).unwrap();
        assert!((config.constraints.min_quality.unwrap() - 0.4).abs() < 0.01);
        assert!((config.constraints.max_coupling_score.unwrap() - 0.35).abs() < 0.01);
        assert_eq!(config.layers.len(), 3);
        assert_eq!(config.layers[0].name, "presentation");
        assert_eq!(config.boundaries.len(), 1);
        assert_eq!(config.boundaries[0].reason, "Renderer must not know about scanning");
    }

    // ── Glob matching ──

    #[test]
    fn glob_star_matches_direct_children() {
        assert!(glob_match("src/ui/*", "src/ui/panel.rs"));
        assert!(!glob_match("src/ui/*", "src/ui/sub/deep.rs"));
        assert!(!glob_match("src/ui/*", "src/app.rs"));
    }

    #[test]
    fn glob_doublestar_matches_any_depth() {
        assert!(glob_match("src/ui/**", "src/ui/panel.rs"));
        assert!(glob_match("src/ui/**", "src/ui/sub/deep.rs"));
        assert!(!glob_match("src/ui/**", "src/app.rs"));
    }

    #[test]
    fn glob_exact_match() {
        assert!(glob_match("src/app.rs", "src/app.rs"));
        assert!(!glob_match("src/app.rs", "src/main.rs"));
    }

    #[test]
    fn glob_prefix_match() {
        assert!(glob_match("src/ui", "src/ui/panel.rs"));
        assert!(!glob_match("src/ui", "src/utils/helper.rs"));
    }

    #[test]
    fn glob_extension_match() {
        // Segment-wise matching: `*.rs` matches root-level only; `**/*.rs` matches any depth.
        assert!(glob_match("*.rs", "app.rs"));
        assert!(!glob_match("*.rs", "src/app.rs"));
        assert!(glob_match("**/*.rs", "app.rs"));
        assert!(glob_match("**/*.rs", "src/app.rs"));
        assert!(glob_match("**/*.rs", "deep/nested/file.rs"));
        assert!(!glob_match("**/*.rs", "src/app.ts"));
    }

    #[test]
    fn glob_segment_boundary_and_extensions() {
        assert!(glob_match("src/util/**", "src/util/a.ts"));
        assert!(glob_match("src/util/**", "src/util/sub/a.ts"));
        assert!(!glob_match("src/util/**", "src/utils/x.ts"));
        assert!(!glob_match("src/util/**/*", "src/utils/x.ts"));

        assert!(glob_match("dir/*.ts", "dir/a.ts"));
        assert!(!glob_match("dir/*.ts", "dir/sub/a.ts"));
        assert!(!glob_match("dir/*.ts", "dir/a.js"));

        assert!(glob_match("**/*.vue", "App.vue"));
        assert!(glob_match("**/*.vue", "src/App.vue"));
        assert!(glob_match("**/*.vue", "src/components/Button.vue"));
        assert!(!glob_match("**/*.vue", "src/App.ts"));

        assert!(glob_match("src/*/internal/*.ts", "src/mod/internal/a.ts"));
        assert!(!glob_match("src/*/internal/*.ts", "src/mod/public/a.ts"));
    }

    // ── Constraint checks ──

    #[test]
    fn constraint_max_cycles_catches_violations() {
        let config: RulesConfig = toml::from_str(r#"
[constraints]
max_cycles = 0
"#).unwrap();

        let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "a.rs")];
        let snap = make_snapshot(edges.clone(), vec![file("a.rs"), file("b.rs")]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed, "should fail: cycles exist but max_cycles=0");
        assert!(result.violations.iter().any(|v| v.rule == "max_cycles"));
    }

    #[test]
    fn constraint_passes_when_met() {
        let config: RulesConfig = toml::from_str(r#"
[constraints]
max_cycles = 5
"#).unwrap();

        let edges = vec![edge("a.rs", "b.rs")];
        let snap = make_snapshot(edges.clone(), vec![file("a.rs"), file("b.rs")]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(result.passed, "should pass: 0 cycles <= 5 max");
    }

    // ── Layer checks ──

    #[test]
    fn layer_violation_detected() {
        let config: RulesConfig = toml::from_str(r#"
[[layers]]
name = "presentation"
paths = ["src/ui/*"]
order = 0

[[layers]]
name = "infrastructure"
paths = ["src/scanner.rs"]
order = 2
"#).unwrap();

        // Infrastructure imports presentation = violation
        let edges = vec![edge("src/scanner.rs", "src/ui/panel.rs")];
        let snap = make_snapshot(edges.clone(), vec![
            file("src/scanner.rs"),
            file("src/ui/panel.rs"),
        ]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed);
        assert!(result.violations.iter().any(|v| v.rule == "layer_direction"));
    }

    #[test]
    fn layer_correct_direction_passes() {
        let config: RulesConfig = toml::from_str(r#"
[[layers]]
name = "presentation"
paths = ["src/ui/*"]
order = 0

[[layers]]
name = "infrastructure"
paths = ["src/scanner.rs"]
order = 2
"#).unwrap();

        // Presentation imports infrastructure = correct direction
        let edges = vec![edge("src/ui/panel.rs", "src/scanner.rs")];
        let snap = make_snapshot(edges.clone(), vec![
            file("src/ui/panel.rs"),
            file("src/scanner.rs"),
        ]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        let layer_violations: Vec<_> = result.violations.iter()
            .filter(|v| v.rule == "layer_direction")
            .collect();
        assert!(layer_violations.is_empty(), "correct direction should not violate");
    }

    // ── Boundary checks ──

    #[test]
    fn boundary_violation_detected() {
        let config: RulesConfig = toml::from_str(r#"
[[boundaries]]
from = "src/renderer/*"
to = "src/scanner.rs"
reason = "Renderer must not know about scanning"
"#).unwrap();

        let edges = vec![edge("src/renderer/edges.rs", "src/scanner.rs")];
        let snap = make_snapshot(edges.clone(), vec![
            file("src/renderer/edges.rs"),
            file("src/scanner.rs"),
        ]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed);
        assert!(result.violations.iter().any(|v|
            v.rule == "boundary" && v.message.contains("Renderer must not know")
        ));
    }

    #[test]
    fn boundary_non_matching_passes() {
        let config: RulesConfig = toml::from_str(r#"
[[boundaries]]
from = "src/renderer/*"
to = "src/scanner.rs"
"#).unwrap();

        // This edge doesn't match the boundary rule
        let edges = vec![edge("src/app.rs", "src/scanner.rs")];
        let snap = make_snapshot(edges.clone(), vec![
            file("src/app.rs"),
            file("src/scanner.rs"),
        ]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        let boundary_violations: Vec<_> = result.violations.iter()
            .filter(|v| v.rule == "boundary")
            .collect();
        assert!(boundary_violations.is_empty());
    }

    // ── Empty rules pass everything ──

    #[test]
    fn empty_rules_always_pass() {
        let config: RulesConfig = toml::from_str("[constraints]").unwrap();
        let edges = vec![edge("a.rs", "b.rs"), edge("b.rs", "a.rs")];
        let snap = make_snapshot(edges.clone(), vec![file("a.rs"), file("b.rs")]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(result.passed, "no rules = no violations");
        assert_eq!(result.rules_checked, 0);
    }

    // ── Strict TOML validation ──

    #[test]
    fn rejects_unknown_keys_with_key_and_line() {
        let cases = [
            ("top-level", "bogus_key = 1\n", "bogus_key", "line 1"),
            (
                "constraints",
                "[constraints]\nmax_cycles = 0\nmax_coupling = \"B\"\n",
                "max_coupling",
                "line 3",
            ),
            (
                "layers",
                "[[layers]]\nname = \"app\"\npaths = [\"src/app/**\"]\nordr = 0\n",
                "ordr",
                "line 4",
            ),
            (
                "boundaries",
                "[[boundaries]]\nfrom = \"src/a/**\"\nto = \"src/b/**\"\nexcept = [\"src/a/ok.ts\"]\n",
                "except",
                "line 4",
            ),
            (
                "language-unsupported-key",
                "[language.python.constraints]\nmax_cycles = 0\n",
                "max_cycles",
                "line 2",
            ),
            (
                "language-unknown-name",
                "[constraints]\nmax_cycles = 0\n\n[language.notalang.constraints]\nmax_cc = 10\n",
                "notalang",
                "line 4",
            ),
        ];

        for (label, input, expected_key, expected_line) in cases {
            let err = RulesConfig::parse(input)
                .expect_err(&format!("{label}: expected parse error"));
            assert!(
                err.contains(expected_key),
                "{label}: error should name key `{expected_key}`, got: {err}"
            );
            assert!(
                err.contains(expected_line),
                "{label}: error should include `{expected_line}`, got: {err}"
            );
        }
    }

    #[test]
    fn rejects_syntax_errors_with_line() {
        let err = RulesConfig::parse("[constraints]\nmax_cycles = [\n").unwrap_err();
        assert!(err.contains("line 2"), "expected line 2 in error: {err}");
    }

    #[test]
    fn load_from_root_distinguishes_missing_from_invalid() {
        let tmp = std::env::temp_dir().join(format!(
            "sentrux-rules-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Missing file => NotFound
        let missing = RulesConfig::load_from_root(&tmp).unwrap_err();
        assert!(matches!(missing, RulesLoadError::NotFound(_)));

        // Present but invalid => Invalid (never NotFound)
        std::fs::create_dir_all(tmp.join(".sentrux")).unwrap();
        std::fs::write(
            tmp.join(".sentrux").join("rules.toml"),
            "[constraints]\nunknown_flag = true\n",
        )
        .unwrap();
        let invalid = RulesConfig::load_from_root(&tmp).unwrap_err();
        match invalid {
            RulesLoadError::Invalid { message, .. } => {
                assert!(message.contains("unknown_flag"), "got: {message}");
                assert!(message.contains("line 2"), "got: {message}");
            }
            other => panic!("expected Invalid, got: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ── Boundary exceptions & segment-wise matching ──

    #[test]
    fn boundary_uses_segment_wise_matcher() {
        let config = RulesConfig::parse(r#"
[[boundaries]]
from = "src/util/**"
to = "src/core/**"
"#).unwrap();

        let edges = vec![
            edge("src/utils/helper.ts", "src/core/engine.ts"),
            edge("src/util/format.ts", "src/core/engine.ts"),
        ];
        let snap = make_snapshot(
            edges.clone(),
            vec![
                file("src/utils/helper.ts"),
                file("src/util/format.ts"),
                file("src/core/engine.ts"),
            ],
        );
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed);
        assert_eq!(result.violations.len(), 1);
        assert_eq!(result.violations[0].files[0], "src/util/format.ts");
    }

    #[test]
    fn boundary_except_from_and_except_to() {
        let config = RulesConfig::parse(r#"
[[boundaries]]
from = "web/src/**"
to = "daemon/**"
except_from = ["web/src/mock/**"]
except_to = ["daemon/src/public/*.ts"]
reason = "Web must talk to daemon through its API"
"#).unwrap();

        let edges = vec![
            // Exempt via except_from
            edge("web/src/mock/fake.ts", "daemon/src/internal/state.ts"),
            // Exempt via except_to
            edge("web/src/app.ts", "daemon/src/public/types.ts"),
            // NOT exempt: nested under public/sub/ does not match public/*.ts
            edge("web/src/app.ts", "daemon/src/public/sub/secret.ts"),
            // NOT exempt: normal violation
            edge("web/src/page.ts", "daemon/src/internal/state.ts"),
        ];
        let snap = make_snapshot(edges.clone(), vec![]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed);
        assert_eq!(result.violations.len(), 2);
        let pairs: Vec<_> = result.violations.iter().map(|v| v.files.clone()).collect();
        assert!(pairs.contains(&vec![
            "web/src/app.ts".to_string(),
            "daemon/src/public/sub/secret.ts".to_string()
        ]));
        assert!(pairs.contains(&vec![
            "web/src/page.ts".to_string(),
            "daemon/src/internal/state.ts".to_string()
        ]));
    }

    #[test]
    fn boundary_except_accepts_single_string() {
        let config = RulesConfig::parse(r#"
[[boundaries]]
from = "web/**"
to = "server/**"
except_from = "web/mock/**"
"#).unwrap();

        let edges = vec![edge("web/mock/stub.ts", "server/app.ts")];
        let snap = make_snapshot(edges.clone(), vec![]);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);
        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(result.passed);
    }

    // ── Per-language constraints ──

    #[test]
    fn language_constraints_override_global_and_apply_per_language() {
        use crate::core::types::{FuncInfo, StructuralAnalysis};

        let make_func_file = |path: &str, lang: &str, lines: u32, cc: u32, fn_lines: u32| FileNode {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            is_dir: false,
            lines,
            logic: lines,
            comments: 0,
            blanks: 0,
            funcs: 1,
            mtime: 0.0,
            gs: String::new(),
            lang: lang.into(),
            sa: Some(StructuralAnalysis {
                functions: Some(vec![FuncInfo {
                    n: "work".into(),
                    qn: None,
                    sl: 1,
                    el: fn_lines,
                    ln: fn_lines,
                    cc: Some(cc),
                    cog: None,
                    pc: None,
                    bh: None,
                    d: None,
                    co: None,
                    is_public: false,
                    is_method: false,
                }]),
                cls: None,
                imp: None,
                co: None,
                tags: None,
                comment_lines: None,
            }),
            children: None,
        };

        let config = RulesConfig::parse(r#"
[constraints]
max_cc = 20

[language.python.constraints]
max_cc = 10

[language.rust.constraints]
max_cc = 25
"#).unwrap();

        let files = vec![
            make_func_file("src/a.py", "python", 40, 12, 20),       // fails python max_cc=10
            make_func_file("src/b.rs", "rust", 40, 22, 20),         // passes rust max_cc=25 (even though > global 20)
            make_func_file("src/c.ts", "typescript", 40, 22, 20),   // fails global max_cc=20
        ];
        let snap = make_snapshot(vec![], files);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &[]);
        assert!(!result.passed);
        assert_eq!(result.violations.len(), 2);

        let global_v = result.violations.iter().find(|v| v.rule == "max_cc").unwrap();
        assert_eq!(global_v.files, vec!["src/c.ts:work (cc=22)"]);

        let py_v = result
            .violations
            .iter()
            .find(|v| v.rule == "language.python.max_cc")
            .unwrap();
        assert_eq!(py_v.files, vec!["src/a.py:work (cc=12)"]);
    }

    #[test]
    fn language_constraints_support_file_lines_fn_lines_and_god_files() {
        use crate::core::types::{FuncInfo, StructuralAnalysis};

        let mut py_file = FileNode {
            path: "src/big.py".into(),
            name: "big.py".into(),
            is_dir: false,
            lines: 250,
            logic: 200,
            comments: 20,
            blanks: 30,
            funcs: 1,
            mtime: 0.0,
            gs: String::new(),
            lang: "python".into(),
            sa: Some(StructuralAnalysis {
                functions: Some(vec![FuncInfo {
                    n: "long_py".into(),
                    qn: None,
                    sl: 1,
                    el: 60,
                    ln: 60,
                    cc: Some(3),
                    cog: None,
                    pc: None,
                    bh: None,
                    d: None,
                    co: None,
                    is_public: false,
                    is_method: false,
                }]),
                cls: None,
                imp: None,
                co: None,
                tags: None,
                comment_lines: None,
            }),
            children: None,
        };
        let mut rs_file = file("src/god.rs");
        rs_file.lines = 250;

        // Make both src/big.py and src/god.rs god files (> 15 fan-out).
        let mut edges = Vec::new();
        let mut files = vec![];
        for i in 0..17 {
            let dep = format!("src/dep{i}.rs");
            edges.push(edge("src/god.rs", &dep));
            edges.push(edge("src/big.py", &dep));
            files.push(file(&dep));
        }
        py_file.funcs = 1;
        files.push(py_file);
        files.push(rs_file);

        let config = RulesConfig::parse(r#"
[constraints]
no_god_files = true

[language.python.constraints]
max_file_lines = 200
max_fn_lines = 50
no_god_files = false
severity = "warning"
"#).unwrap();

        let snap = make_snapshot(edges.clone(), files);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed, "rust god file should fail global no_god_files");

        // Global no_god_files catches src/god.rs only (python explicitly exempted via false)
        let god_v = result.violations.iter().find(|v| v.rule == "no_god_files").unwrap();
        assert_eq!(god_v.severity, Severity::Error);
        assert_eq!(god_v.files.len(), 1);
        assert!(god_v.files[0].starts_with("src/god.rs"));

        // Python warnings for max_file_lines and max_fn_lines
        let py_file_v = result
            .violations
            .iter()
            .find(|v| v.rule == "language.python.max_file_lines")
            .unwrap();
        assert_eq!(py_file_v.severity, Severity::Warning);
        let py_fn_v = result
            .violations
            .iter()
            .find(|v| v.rule == "language.python.max_fn_lines")
            .unwrap();
        assert_eq!(py_fn_v.severity, Severity::Warning);
    }

    #[test]
    fn layer_warning_severity_does_not_fail() {
        let config = RulesConfig::parse(r#"
[[layers]]
name = "presentation"
paths = ["src/ui/**"]
order = 0
severity = "warning"

[[layers]]
name = "infrastructure"
paths = ["src/infra/**"]
order = 2
"#).unwrap();

        let edges = vec![edge("src/infra/db.rs", "src/ui/view.rs")];
        let snap = make_snapshot(
            edges.clone(),
            vec![file("src/infra/db.rs"), file("src/ui/view.rs")],
        );
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(result.passed, "layer with warning severity must not fail the run");
        assert_eq!(result.violations.len(), 1);
        assert_eq!(result.violations[0].severity, Severity::Warning);
    }

    // ── Severity warning ──

    #[test]
    fn warning_severity_reported_without_failing() {
        let config = RulesConfig::parse(r#"
[constraints]
max_cycles = 0
severity = "warning"

[[boundaries]]
from = "src/a/**"
to = "src/b/**"
severity = "warning"
reason = "soft boundary"
"#).unwrap();

        let edges = vec![
            edge("src/a/one.ts", "src/b/two.ts"),
            edge("src/b/two.ts", "src/a/one.ts"),
        ];
        let snap = make_snapshot(
            edges.clone(),
            vec![file("src/a/one.ts"), file("src/b/two.ts")],
        );
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(result.passed, "warnings alone must not fail the run");
        assert_eq!(result.violations.len(), 2);
        assert!(result.violations.iter().all(|v| v.severity == Severity::Warning));

        let json_report = build_check_report(&result, &health);
        assert_eq!(json_report.schema_version, crate::metrics::REPORT_SCHEMA_VERSION);
        assert!(json_report.passed);
        assert_eq!(json_report.error_count, 0);
        assert_eq!(json_report.warning_count, 2);
        let value = serde_json::to_value(&json_report).unwrap();
        assert_eq!(value["violations"][0]["severity"], "warning");
    }
}
