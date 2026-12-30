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
        // Like .gitignore, a rule pattern without a slash matches the file name at any depth.
        assert!(glob_match("*.rs", "app.rs"));
        assert!(glob_match("*.rs", "src/app.rs"));
        assert!(glob_match("*.rs", "deep/nested/file.rs"));
        assert!(!glob_match("*.rs", "src/app.ts"));
        assert!(glob_match("**/*.rs", "app.rs"));
        assert!(glob_match("**/*.rs", "src/app.rs"));
        assert!(glob_match("**/*.rs", "deep/nested/file.rs"));
        assert!(!glob_match("**/*.rs", "src/app.ts"));
    }

    #[test]
    fn glob_slashless_pattern_matches_filename_at_any_depth() {
        assert!(glob_match("*.ts", "top.ts"));
        assert!(glob_match("*.ts", "src/nested/file.ts"));
        assert!(!glob_match("*.ts", "src/nested/file.js"));

        assert!(glob_match("index.ts", "index.ts"));
        assert!(glob_match("index.ts", "src/feature/index.ts"));
        assert!(!glob_match("index.ts", "src/feature/other.ts"));

        // Leading slash anchors to repo root.
        assert!(glob_match("/top.ts", "top.ts"));
        assert!(!glob_match("/top.ts", "src/top.ts"));

        // .sentrux/exclude keeps its root-anchored behaviour unchanged.
        let excludes = vec!["*.ts".to_string()];
        assert!(crate::analysis::scanner::common::is_project_excluded("top.ts", &excludes));
        assert!(!crate::analysis::scanner::common::is_project_excluded("src/nested/file.ts", &excludes));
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
                    is_anonymous: false,
                }]),
                cls: None,
                imp: None,
                co: None,
                tags: None,
                comment_lines: None, imp_sites: Vec::new(),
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
            lines: 350,
            logic: 300,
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
                    is_anonymous: false,
                }]),
                cls: None,
                imp: None,
                co: None,
                tags: None,
                comment_lines: None, imp_sites: Vec::new(),
            }),
            children: None,
        };
        let mut rs_file = file("src/god.rs");
        rs_file.lines = 350;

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

    #[test]
    fn language_severity_only_override_applies_to_inherited_global_limits() {
        use crate::core::types::{FuncInfo, StructuralAnalysis};

        let make_heavy = |path: &str, lang: &str| FileNode {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            is_dir: false,
            lines: 250,
            logic: 200,
            comments: 20,
            blanks: 30,
            funcs: 1,
            mtime: 0.0,
            gs: String::new(),
            lang: lang.into(),
            sa: Some(StructuralAnalysis {
                functions: Some(vec![FuncInfo {
                    n: "heavy".into(),
                    qn: None,
                    sl: 1,
                    el: 60,
                    ln: 60,
                    cc: Some(25),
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
            }),
            children: None,
        };

        let mut edges = Vec::new();
        let mut files = vec![make_heavy("src/warn.py", "python")];
        for i in 0..17 {
            let dep = format!("src/dep{i}.py");
            edges.push(edge("src/warn.py", &dep));
            let mut dep_file = file(&dep);
            dep_file.lang = "python".into();
            dep_file.lines = 10;
            files.push(dep_file);
        }

        let config = RulesConfig::parse(r#"
[constraints]
max_cc = 20
max_file_lines = 200
max_fn_lines = 50
no_god_files = true

[language.python.constraints]
severity = "warning"
"#).unwrap();

        let snap = make_snapshot(edges.clone(), files);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(
            result.passed,
            "python-only violations under severity=\"warning\" override must not fail: {:?}",
            result.violations
        );
        for rule in [
            "language.python.max_cc",
            "language.python.max_file_lines",
            "language.python.max_fn_lines",
            "language.python.no_god_files",
        ] {
            let v = result
                .violations
                .iter()
                .find(|v| v.rule == rule)
                .unwrap_or_else(|| panic!("missing inherited warning violation {rule}: {:?}", result.violations));
            assert_eq!(v.severity, Severity::Warning, "{rule} should be warning");
        }
        assert!(
            !result.violations.iter().any(|v| v.severity == Severity::Error),
            "no global error violations expected for python-only files: {:?}",
            result.violations
        );
    }

    #[test]
    fn check_max_upward_lists_every_upward_violation() {
        // A 7-node directed cycle produces 7 intra-SCC upward violations.
        let names: Vec<String> = (0..7).map(|i| format!("src/n{i}.rs")).collect();
        let edges: Vec<ImportEdge> = (0..7)
            .map(|i| edge(&names[i], &names[(i + 1) % 7]))
            .collect();
        let files: Vec<FileNode> = names.iter().map(|n| file(n)).collect();

        let config = RulesConfig::parse(r#"
[constraints]
max_upward_violations = 0
"#).unwrap();

        let snap = make_snapshot(edges.clone(), files);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);
        assert_eq!(arch_report.upward_violations.len(), 7);

        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed);
        let upward = result
            .violations
            .iter()
            .find(|v| v.rule == "max_upward_violations")
            .unwrap();
        assert_eq!(
            upward.files.len(),
            7,
            "RuleViolation and JSON must list all 7 upward violations, not truncate to 5"
        );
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
        assert_eq!(json_report.schema_version, crate::REPORT_SCHEMA_VERSION);
        assert!(json_report.passed);
        assert_eq!(json_report.error_count, 0);
        assert_eq!(json_report.warning_count, 2);
        let value = serde_json::to_value(&json_report).unwrap();
        assert_eq!(value["violations"][0]["severity"], "warning");
    }

    #[test]
    fn tsx_and_jsx_inherit_typescript_and_javascript_language_rules_with_tsx_precedence() {
        use crate::core::types::{FuncInfo, StructuralAnalysis};

        let make_heavy = |path: &str, cc: u32, fn_lines: u32, file_lines: u32| FileNode {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            is_dir: false,
            lines: file_lines,
            logic: file_lines.saturating_sub(10),
            comments: 5,
            blanks: 5,
            funcs: 1,
            mtime: 0.0,
            gs: String::new(),
            lang: "tsx".into(),
            sa: Some(StructuralAnalysis {
                functions: Some(vec![FuncInfo {
                    n: "Render".into(),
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
                    is_public: true,
                    is_method: false,
                    is_anonymous: false,
                }]),
                cls: None,
                imp: None,
                co: None,
                tags: None,
                comment_lines: None,
                imp_sites: Vec::new(),
            }),
            children: None,
        };

        let mut edges = Vec::new();
        let mut files = vec![
            make_heavy("src/View.tsx", 12, 45, 320),
            make_heavy("src/Legacy.jsx", 14, 55, 360),
        ];
        for i in 0..17 {
            let dep = format!("src/dep{i}.ts");
            edges.push(edge("src/View.tsx", &dep));
            edges.push(edge("src/Legacy.jsx", &dep));
            let mut dep_file = file(&dep);
            dep_file.lang = "typescript".into();
            dep_file.lines = 10;
            files.push(dep_file);
        }

        let snap = make_snapshot(edges.clone(), files);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        // 1. Without [language.tsx], [language.typescript] governs .tsx and [language.javascript] governs .jsx
        // for all scoped checks (max_cc, max_file_lines, max_fn_lines, no_god_files) and severities.
        let inherited = RulesConfig::parse(r#"
[constraints]
max_cc = 20
max_file_lines = 500
max_fn_lines = 100
no_god_files = true

[language.typescript.constraints]
max_cc = 10
max_file_lines = 300
max_fn_lines = 40
severity = "warning"

[language.javascript.constraints]
max_cc = 12
max_file_lines = 350
max_fn_lines = 50
no_god_files = false
severity = "warning"
"#).unwrap();

        let res1 = check_rules(&inherited, &health, &arch_report, &edges);
        assert!(
            res1.passed,
            "all violations come from warning-severity ts/js overrides, so check must pass: {:?}",
            res1.violations
        );
        for rule in [
            "language.typescript.max_cc",
            "language.typescript.max_file_lines",
            "language.typescript.max_fn_lines",
            "language.typescript.no_god_files",
        ] {
            let v = res1
                .violations
                .iter()
                .find(|v| v.rule == rule)
                .unwrap_or_else(|| panic!("expected {rule} for View.tsx: {:?}", res1.violations));
            assert_eq!(v.severity, Severity::Warning);
            assert!(
                v.files.iter().all(|f| f.contains("View.tsx")),
                "{rule} should match only View.tsx: {:?}",
                v.files
            );
        }
        for rule in [
            "language.javascript.max_cc",
            "language.javascript.max_file_lines",
            "language.javascript.max_fn_lines",
        ] {
            let v = res1
                .violations
                .iter()
                .find(|v| v.rule == rule)
                .unwrap_or_else(|| panic!("expected {rule} for Legacy.jsx: {:?}", res1.violations));
            assert_eq!(v.severity, Severity::Warning);
            assert!(
                v.files.iter().all(|f| f.contains("Legacy.jsx")),
                "{rule} should match only Legacy.jsx: {:?}",
                v.files
            );
        }
        assert!(
            !res1.violations.iter().any(|v| v.rule == "no_god_files" || v.rule == "language.javascript.no_god_files"),
            "no_god_files=false in javascript and warning override in typescript must exclude both from global no_god_files: {:?}",
            res1.violations
        );

        // 2. An explicit [language.tsx] wins over both [language.typescript] and [language.javascript].
        let explicit_tsx = RulesConfig::parse(r#"
[constraints]
max_cc = 20
no_god_files = true

[language.typescript.constraints]
max_cc = 10
max_fn_lines = 40
severity = "warning"

[language.javascript.constraints]
max_cc = 12
max_fn_lines = 50
severity = "warning"

[language.tsx.constraints]
max_cc = 13
no_god_files = false
severity = "error"
"#).unwrap();

        let res2 = check_rules(&explicit_tsx, &health, &arch_report, &edges);
        assert!(!res2.passed, "explicit language.tsx.max_cc=13 error must fail on Legacy.jsx (cc=14)");
        let tsx_cc = res2
            .violations
            .iter()
            .find(|v| v.rule == "language.tsx.max_cc")
            .unwrap_or_else(|| panic!("expected language.tsx.max_cc: {:?}", res2.violations));
        assert_eq!(tsx_cc.severity, Severity::Error);
        assert_eq!(tsx_cc.files.len(), 1);
        assert!(tsx_cc.files[0].contains("Legacy.jsx"), "View.tsx (cc=12 <= 13) must pass under tsx override: {:?}", tsx_cc.files);
        assert!(
            !res2.violations.iter().any(|v| v.rule == "language.typescript.max_cc" || v.rule == "language.javascript.max_cc"),
            "explicit tsx max_cc must supersede both typescript and javascript max_cc: {:?}",
            res2.violations
        );
        assert!(
            !res2.violations.iter().any(|v| v.rule.contains("no_god_files")),
            "explicit tsx no_god_files=false must supersede global and typescript/javascript: {:?}",
            res2.violations
        );
        // Checks whose limits are not overridden in [language.tsx] inherit their limits from
        // typescript/javascript while still taking [language.tsx]'s explicit severity = "error".
        let tsx_fn_violations: Vec<_> = res2
            .violations
            .iter()
            .filter(|v| v.rule == "language.tsx.max_fn_lines")
            .collect();
        assert_eq!(
            tsx_fn_violations.len(),
            2,
            "View.tsx (limit 40 from typescript) and Legacy.jsx (limit 50 from javascript) must both fail with explicit tsx severity=error: {:?}",
            res2.violations
        );
        assert!(tsx_fn_violations.iter().all(|v| v.severity == Severity::Error));
        assert!(tsx_fn_violations.iter().any(|v| v.files.iter().any(|f| f.contains("View.tsx"))));
        assert!(tsx_fn_violations.iter().any(|v| v.files.iter().any(|f| f.contains("Legacy.jsx"))));
    }

    #[test]
    fn rule_lookup_resolves_limit_and_severity_separately_including_explicit_global_values() {
        use crate::core::types::{FuncInfo, StructuralAnalysis};

        let make_file = |path: &str, lang: &str, cc: u32, fn_lines: u32, file_lines: u32| FileNode {
            path: path.into(),
            name: path.rsplit('/').next().unwrap().into(),
            is_dir: false,
            lines: file_lines,
            logic: file_lines.saturating_sub(10),
            comments: 5,
            blanks: 5,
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
                    is_public: true,
                    is_method: false,
                    is_anonymous: false,
                }]),
                cls: None,
                imp: None,
                co: None,
                tags: None,
                comment_lines: None,
                imp_sites: Vec::new(),
            }),
            children: None,
        };

        let make_god_edges = |sources: &[&str]| {
            let mut edges = Vec::new();
            let mut deps = Vec::new();
            for i in 0..17 {
                let dep = format!("src/dep{i}.ts");
                for &src in sources {
                    edges.push(edge(src, &dep));
                }
                let mut dep_file = file(&dep);
                dep_file.lang = "typescript".into();
                dep_file.lines = 10;
                deps.push(dep_file);
            }
            (edges, deps)
        };

        // Case A: [language.tsx] explicitly sets severity = "error" (matching global default),
        // while [language.typescript] and [language.javascript] set limits + severity = "warning".
        // Limit must still come from typescript/javascript, and explicit tsx severity = "error" must win.
        let (edges_a, mut files_a) = make_god_edges(&["src/Plain.ts", "src/View.tsx", "src/Legacy.jsx"]);
        files_a.push(make_file("src/Plain.ts", "typescript", 12, 45, 320));
        files_a.push(make_file("src/View.tsx", "tsx", 12, 45, 320));
        files_a.push(make_file("src/Legacy.jsx", "tsx", 14, 55, 360));
        let snap_a = make_snapshot(edges_a.clone(), files_a);
        let health_a = metrics::compute_health(&snap_a);
        let arch_a = arch::compute_arch(&snap_a);

        let cfg_a = RulesConfig::parse(r#"
[constraints]
max_cc = 20
max_file_lines = 500
max_fn_lines = 100
no_god_files = true
severity = "error"

[language.typescript.constraints]
max_cc = 10
max_file_lines = 300
max_fn_lines = 40
severity = "warning"

[language.javascript.constraints]
max_cc = 12
max_file_lines = 350
max_fn_lines = 50
no_god_files = false
severity = "warning"

[language.tsx.constraints]
severity = "error"
"#).unwrap();

        let res_a = check_rules(&cfg_a, &health_a, &arch_a, &edges_a);
        assert!(!res_a.passed, "explicit tsx severity=error must fail check: {:?}", res_a.violations);
        fn find_for<'a>(res: &'a RuleCheckResult, suffix: &str, needle: &str) -> &'a RuleViolation {
            res.violations
                .iter()
                .find(|v| v.rule.ends_with(suffix) && v.files.iter().any(|f| f.contains(needle)))
                .unwrap_or_else(|| panic!("missing {suffix} violation for {needle}: {:?}", res.violations))
        }
        for suffix in ["max_cc", "max_file_lines", "max_fn_lines", "no_god_files"] {
            assert_eq!(find_for(&res_a, suffix, "Plain.ts").severity, Severity::Warning, "Plain.ts {suffix}");
            assert_eq!(find_for(&res_a, suffix, "View.tsx").severity, Severity::Error, "View.tsx {suffix}");
        }
        for suffix in ["max_cc", "max_file_lines", "max_fn_lines"] {
            assert_eq!(find_for(&res_a, suffix, "Legacy.jsx").severity, Severity::Error, "Legacy.jsx {suffix}");
        }
        assert!(
            !res_a.violations.iter().any(|v| v.rule.ends_with("no_god_files") && v.files.iter().any(|f| f.contains("Legacy.jsx"))),
            "Legacy.jsx inherits no_god_files=false from javascript: {:?}",
            res_a.violations
        );

        // Case B: [language.tsx] explicitly sets max_cc = 20 and no_god_files = true (both equal
        // to global values!) with NO severity. Limits must beat typescript/javascript, while
        // severity must still inherit independently from typescript (warning) vs global (error).
        let (edges_b, mut files_b) = make_god_edges(&["src/Plain.ts", "src/View.tsx", "src/Legacy.jsx"]);
        files_b.push(make_file("src/Plain.ts", "typescript", 15, 10, 320));
        files_b.push(make_file("src/View.tsx", "tsx", 15, 10, 320));
        files_b.push(make_file("src/Heavy.tsx", "tsx", 22, 10, 50));
        files_b.push(make_file("src/Legacy.jsx", "tsx", 22, 10, 320));
        let snap_b = make_snapshot(edges_b.clone(), files_b);
        let health_b = metrics::compute_health(&snap_b);
        let arch_b = arch::compute_arch(&snap_b);

        let cfg_b = RulesConfig::parse(r#"
[constraints]
max_cc = 20
no_god_files = true
severity = "error"

[language.typescript.constraints]
max_cc = 10
no_god_files = false
severity = "warning"

[language.javascript.constraints]
max_cc = 12
no_god_files = false

[language.tsx.constraints]
max_cc = 20
no_god_files = true
"#).unwrap();

        let res_b = check_rules(&cfg_b, &health_b, &arch_b, &edges_b);
        assert!(!res_b.passed, "Legacy.jsx must fail with global error severity: {:?}", res_b.violations);
        assert!(
            !res_b.violations.iter().any(|v| v.rule.ends_with("max_cc") && v.files.iter().any(|f| f.contains("View.tsx"))),
            "View.tsx (cc=15) must pass explicit tsx max_cc=20 even though 20==global: {:?}",
            res_b.violations
        );
        assert_eq!(find_for(&res_b, "max_cc", "Heavy.tsx").severity, Severity::Warning);
        assert_eq!(find_for(&res_b, "no_god_files", "View.tsx").severity, Severity::Warning);
        assert_eq!(find_for(&res_b, "max_cc", "Legacy.jsx").severity, Severity::Error);
        assert_eq!(find_for(&res_b, "no_god_files", "Legacy.jsx").severity, Severity::Error);
        assert_eq!(find_for(&res_b, "max_cc", "Plain.ts").severity, Severity::Warning);
        assert!(
            !res_b.violations.iter().any(|v| v.rule.ends_with("no_god_files") && v.files.iter().any(|f| f.contains("Plain.ts"))),
            "Plain.ts stays exempt via typescript no_god_files=false: {:?}",
            res_b.violations
        );

        // Case C: [language.tsx] sets only severity = "warning", [language.typescript] sets only
        // max_cc = 10 (no severity). App.tsx must get limit 10 (typescript) + warning (tsx),
        // while Legacy.jsx gets limit 20 (global) + warning (tsx), and Plain.ts gets 10 + error.
        let files_c = vec![
            make_file("src/Plain.ts", "typescript", 15, 10, 50),
            make_file("src/App.tsx", "tsx", 15, 10, 50),
            make_file("src/LegacyOk.jsx", "tsx", 15, 10, 50),
            make_file("src/LegacyOver.jsx", "tsx", 22, 10, 50),
        ];
        let snap_c = make_snapshot(vec![], files_c);
        let health_c = metrics::compute_health(&snap_c);
        let arch_c = arch::compute_arch(&snap_c);

        let cfg_c = RulesConfig::parse(r#"
[constraints]
max_cc = 20
severity = "error"

[language.typescript.constraints]
max_cc = 10

[language.tsx.constraints]
severity = "warning"
"#).unwrap();

        let res_c = check_rules(&cfg_c, &health_c, &arch_c, &[]);
        assert_eq!(find_for(&res_c, "max_cc", "Plain.ts").severity, Severity::Error);
        assert_eq!(find_for(&res_c, "max_cc", "App.tsx").severity, Severity::Warning);
        assert!(
            !res_c.violations.iter().any(|v| v.files.iter().any(|f| f.contains("LegacyOk.jsx"))),
            "LegacyOk.jsx (cc=15) must use global limit 20, not typescript's 10: {:?}",
            res_c.violations
        );
        assert_eq!(find_for(&res_c, "max_cc", "LegacyOver.jsx").severity, Severity::Warning);
    }

    #[test]
    fn max_cog_global_and_per_language_overrides() {
        let make_fn_file = |path: &str, lang: &str, name: &str, cog: u32| -> FileNode {
            FileNode {
                path: path.into(),
                name: path.rsplit('/').next().unwrap().into(),
                is_dir: false,
                lines: 40,
                logic: 30,
                comments: 5,
                blanks: 5,
                funcs: 1,
                mtime: 0.0,
                gs: String::new(),
                lang: lang.into(),
                sa: Some(crate::core::types::StructuralAnalysis {
                    functions: Some(vec![crate::core::types::FuncInfo {
                        n: name.into(),
                        qn: None,
                        sl: 1,
                        el: 40,
                        ln: 40,
                        cc: Some(5),
                        cog: Some(cog),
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
                    comment_lines: None,
                    imp_sites: Vec::new(),
                }),
                children: None,
            }
        };

        // Both functions have cog = 10 (below default cog_high = 15, testing unfiltered all_function_cogs).
        let files = vec![
            make_fn_file("src/a.py", "python", "py_fn", 10),
            make_fn_file("src/b.rs", "rust", "rs_fn", 10),
            make_fn_file("src/c.ts", "typescript", "ts_fn", 10),
        ];
        let snap = make_snapshot(vec![], files);
        let health = metrics::compute_health(&snap);
        let arch_report = arch::compute_arch(&snap);

        // Global max_cog = 8, rust relaxed to 12, python stricter at 6 (warning).
        let config = RulesConfig::parse(r#"
[constraints]
max_cog = 8

[language.rust.constraints]
max_cog = 12

[language.python.constraints]
max_cog = 6
severity = "warning"
"#).unwrap();

        let result = check_rules(&config, &health, &arch_report, &[]);
        assert!(!result.passed, "typescript function exceeding global max_cog = 8 should fail");

        let global_v = result.violations.iter().find(|v| v.rule == "max_cog").unwrap();
        assert_eq!(global_v.severity, Severity::Error);
        assert_eq!(global_v.files, vec!["src/c.ts:ts_fn (cog=10)"]);

        let py_v = result.violations.iter().find(|v| v.rule == "language.python.max_cog").unwrap();
        assert_eq!(py_v.severity, Severity::Warning);
        assert_eq!(py_v.files, vec!["src/a.py:py_fn (cog=10)"]);

        assert!(
            !result.violations.iter().any(|v| v.rule == "language.rust.max_cog"),
            "rust function with cog=10 must pass language.rust.max_cog=12"
        );
    }

    #[test]
    fn composition_roots_exempt_from_god_file_only_not_boundaries() {
        let mut root_wire = file("src/bootstrap/wire.ts");
        root_wire.lang = "typescript".into();
        root_wire.lines = 400;

        let mut other_god = file("src/feature/hub.ts");
        other_god.lang = "typescript".into();
        other_god.lines = 400;

        let mut edges = Vec::new();
        let mut files = vec![root_wire, other_god];
        for i in 0..17 {
            let dep = format!("src/internal/dep{i}.ts");
            edges.push(edge("src/bootstrap/wire.ts", &dep));
            edges.push(edge("src/feature/hub.ts", &dep));
            let mut dep_file = file(&dep);
            dep_file.lang = "typescript".into();
            files.push(dep_file);
        }

        let config = RulesConfig::parse(r#"
[constraints]
no_god_files = true

[roles]
composition_roots = ["src/bootstrap/**"]

[[boundaries]]
from = "src/bootstrap/**"
to = "src/internal/dep0.ts"
reason = "bootstrap must not reach dep0"
"#).unwrap();

        let snap = make_snapshot(edges.clone(), files);
        let health = metrics::compute_health_with_rules(&snap, Some(&config));
        assert_eq!(health.god_files.len(), 1);
        assert_eq!(health.god_files[0].path, "src/feature/hub.ts");

        let arch_report = arch::compute_arch(&snap);
        let result = check_rules(&config, &health, &arch_report, &edges);
        assert!(!result.passed);

        let god_v = result.violations.iter().find(|v| v.rule == "no_god_files").unwrap();
        assert_eq!(god_v.files.len(), 1);
        assert!(god_v.files[0].starts_with("src/feature/hub.ts"));

        // Boundary on the composition root MUST still fire!
        let boundary_v = result.violations.iter().find(|v| v.rule == "boundary").unwrap();
        assert_eq!(boundary_v.files, vec!["src/bootstrap/wire.ts", "src/internal/dep0.ts"]);

        // Also check when health was computed without rules: check_rules still honors roles.
        let raw_health = metrics::compute_health(&snap);
        assert_eq!(raw_health.god_files.len(), 2);
        let raw_result = check_rules(&config, &raw_health, &arch_report, &edges);
        let raw_god_v = raw_result.violations.iter().find(|v| v.rule == "no_god_files").unwrap();
        assert_eq!(raw_god_v.files.len(), 1);
        assert!(raw_god_v.files[0].starts_with("src/feature/hub.ts"));
    }

    #[test]
    fn roles_rejects_unknown_field() {
        let err = RulesConfig::parse("[roles]\ncomposition_root = [\"src/a.ts\"]\n").unwrap_err();
        assert!(err.contains("composition_root"), "unexpected error: {err}");
    }

    #[test]
    fn rule_violation_findings_match_check_rules_pass_fail() {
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

        let config = RulesConfig::parse(r#"
[constraints]
max_cycles = 0

[[boundaries]]
from = "src/a/**"
to = "src/b/**"
reason = "a must not import b"

[[boundaries]]
from = "src/b/**"
to = "src/a/**"
severity = "warning"
reason = "soft b->a"
"#).unwrap();

        let check = check_rules(&config, &health, &arch_report, &edges);
        let findings = build_rule_violation_findings(&config, &health, &arch_report, &edges);

        let error_findings = findings
            .iter()
            .filter(|f| {
                f.rule_violation
                    .as_ref()
                    .is_some_and(|rv| rv.severity == Severity::Error)
            })
            .count();
        let warning_findings = findings
            .iter()
            .filter(|f| {
                f.rule_violation
                    .as_ref()
                    .is_some_and(|rv| rv.severity == Severity::Warning)
            })
            .count();

        assert_eq!(!check.passed, error_findings > 0);
        assert_eq!(error_findings, 2); // max_cycles + error boundary
        assert_eq!(warning_findings, 1); // warning boundary
    }
}

#[test]
fn active_rules_are_the_ones_that_check_something() {
    let layer = "[[layers]]\nname = \"a\"\npaths = [\"src/a/**\"]\n";
    let boundary = "[[boundaries]]\nfrom = \"a/**\"\nto = \"b/**\"\n";
    for (toml, active) in [
        ("", false),
        ("# max_cc = 15\n[constraints]\n", false),
        ("[constraints]\nseverity = \"warning\"\nno_god_files = false\n", false),
        ("[roles]\ncomposition_roots = [\"src/wire.ts\"]\n", false),
        ("[language.python.constraints]\nno_god_files = false\n", false),
        (layer, false),
        (&layer.repeat(2), true),
        (boundary, true),
        ("[constraints]\nmax_cc = 15\n", true),
        ("[language.python.constraints]\nmax_cc = 15\n", true),
    ] {
        assert_eq!(crate::metrics::rules::RulesConfig::parse(toml).unwrap().has_active_rules(), active, "{toml}");
    }
}
