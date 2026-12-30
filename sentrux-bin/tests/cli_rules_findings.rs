use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempRepo {
    dir: PathBuf,
}

impl TempRepo {
    fn new(label: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sentrux-cli-test-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn init_git(&self) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&self.dir)
                .env("GIT_AUTHOR_NAME", "Test User")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test User")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["add", "-A"]);
        run(&["commit", "-m", "init"]);
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn sentrux_bin() -> PathBuf {
    std::env::var_os("SENTRUX_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_sentrux")))
}

fn run_sentrux(args: &[&str]) -> Output {
    Command::new(sentrux_bin())
        .args(args)
        .env("SENTRUX_SKIP_GRAMMAR_DOWNLOAD", "1")
        .output()
        .expect("failed to execute sentrux")
}

#[test]
fn check_rejects_unknown_key_with_exit_2_and_key_and_line() {
    let repo = TempRepo::new("unknown-key");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.write(
        ".sentrux/rules.toml",
        "[constraints]\nmax_cycles = 0\nmax_cycls = 0\n",
    );
    repo.init_git();

    let out = run_sentrux(&["check", repo.path().to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("max_cycls"), "stderr should name key: {stderr}");
    assert!(stderr.contains("line 3"), "stderr should name line 3: {stderr}");
    assert!(
        !stderr.contains("No .sentrux/rules.toml found"),
        "stderr must not say rules.toml is missing: {stderr}"
    );
}

#[test]
fn check_rejects_syntax_error_with_exit_2_and_line() {
    let repo = TempRepo::new("syntax-error");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.write(".sentrux/rules.toml", "[constraints]\nmax_cycles = [\n");
    repo.init_git();

    let out = run_sentrux(&["check", repo.path().to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("line 2"), "stderr should name line 2: {stderr}");
    assert!(
        !stderr.contains("No .sentrux/rules.toml found"),
        "stderr must not say rules.toml is missing: {stderr}"
    );
}

#[test]
fn check_reports_missing_rules_only_when_absent() {
    let repo = TempRepo::new("missing-rules");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.init_git();

    let out = run_sentrux(&["check", repo.path().to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("No .sentrux/rules.toml found"),
        "expected missing-file message, got: {stderr}"
    );
}

#[test]
fn check_segment_glob_and_boundary_exceptions_and_json_verdict() {
    let repo = TempRepo::new("glob-exceptions");
    repo.write("src/core/base.ts", "export const base = 1;\n");
    repo.write("src/core/public.ts", "export const pubVal = 2;\n");
    repo.write("src/util/a.ts", "import { base } from '../core/base';\nexport const a = base;\n");
    repo.write("src/util/exempt.ts", "import { base } from '../core/base';\nexport const ex = base;\n");
    repo.write("src/util/ok_target.ts", "import { pubVal } from '../core/public';\nexport const ok = pubVal;\n");
    // Sibling prefix `src/utils/` must NOT match `src/util/**`!
    repo.write("src/utils/x.ts", "import { base } from '../core/base';\nexport const x = base;\n");
    // `dir/*.ts` matches direct child only, not nested subdirectory.
    repo.write("dir/top.ts", "import { base } from '../src/core/base';\nexport const t = base;\n");
    repo.write("dir/sub/nested.ts", "import { base } from '../../src/core/base';\nexport const n = base;\n");
    // `**/*.vue` matches Vue file at any depth as import target.
    repo.write("views/Widget.vue", "<script>export default {}</script>\n");
    repo.write("src/service.ts", "import Widget from '../views/Widget.vue';\nexport const w = Widget;\n");

    repo.write(
        ".sentrux/rules.toml",
        r#"
[[boundaries]]
from = "src/util/**"
to = "src/core/**"
except_from = ["src/util/exempt.ts"]
except_to = ["src/core/public.ts"]
reason = "util must not import core internals"

[[boundaries]]
from = "dir/*.ts"
to = "src/core/**"
reason = "direct dir files must not import core"

[[boundaries]]
from = "src/**"
to = "**/*.vue"
reason = "src must not import vue views"
"#,
    );
    repo.init_git();

    let path = repo.path().to_str().unwrap();
    let text_out = run_sentrux(&["check", path]);
    assert_eq!(text_out.status.code(), Some(1));
    // The critical path may name any file; only the violations matter here.
    let text_stdout: String = String::from_utf8_lossy(&text_out.stdout)
        .lines()
        .filter(|line| !line.starts_with("Critical path"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert!(text_stdout.contains("src/util/a.ts"), "text missing src/util/a.ts:\n{text_stdout}");
    assert!(text_stdout.contains("dir/top.ts"), "text missing dir/top.ts:\n{text_stdout}");
    assert!(text_stdout.contains("views/Widget.vue"), "text missing views/Widget.vue:\n{text_stdout}");
    assert!(!text_stdout.contains("src/utils/x.ts"), "text falsely flagged src/utils/x.ts:\n{text_stdout}");
    assert!(!text_stdout.contains("src/util/exempt.ts"), "text ignored except_from:\n{text_stdout}");
    assert!(!text_stdout.contains("src/util/ok_target.ts"), "text ignored except_to:\n{text_stdout}");
    assert!(!text_stdout.contains("dir/sub/nested.ts"), "text matched subdir for dir/*.ts:\n{text_stdout}");

    let json_out = run_sentrux(&["check", path, "--format", "json"]);
    assert_eq!(json_out.status.code(), text_out.status.code());

    let parsed: Value = serde_json::from_slice(&json_out.stdout)
        .expect("check --format json must emit valid JSON");
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["passed"], false);
    assert_eq!(parsed["error_count"], 3);
    assert_eq!(parsed["warning_count"], 0);

    let pairs: Vec<(&str, &str)> = parsed["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            let files = v["files"].as_array().unwrap();
            (files[0].as_str().unwrap(), files[1].as_str().unwrap())
        })
        .collect();
    assert!(pairs.contains(&("src/util/a.ts", "src/core/base.ts")), "got {pairs:?}");
    assert!(pairs.contains(&("dir/top.ts", "src/core/base.ts")), "got {pairs:?}");
    assert!(pairs.contains(&("src/service.ts", "views/Widget.vue")), "got {pairs:?}");
    assert!(!pairs.iter().any(|(from, _)| *from == "src/utils/x.ts"), "src/utils/x.ts falsely matched: {pairs:?}");
    assert!(!pairs.iter().any(|(from, _)| *from == "src/util/exempt.ts"), "except_from failed: {pairs:?}");
    assert!(!pairs.iter().any(|(from, _)| *from == "src/util/ok_target.ts"), "except_to failed: {pairs:?}");
    assert!(!pairs.iter().any(|(from, _)| *from == "dir/sub/nested.ts"), "dir/*.ts matched subdir: {pairs:?}");
}

#[test]
fn check_warning_severity_reports_and_exits_zero_in_text_and_json() {
    let repo = TempRepo::new("warning-severity");
    repo.write("src/a.ts", "import { b } from './b';\nexport const a = b;\n");
    repo.write("src/b.ts", "export const b = 1;\n");
    repo.write(
        ".sentrux/rules.toml",
        r#"
[[boundaries]]
from = "src/a.ts"
to = "src/b.ts"
severity = "warning"
reason = "advisory boundary"
"#,
    );
    repo.init_git();

    let path = repo.path().to_str().unwrap();
    let text_out = run_sentrux(&["check", path]);
    let json_out = run_sentrux(&["check", path, "--format", "json"]);

    assert_eq!(text_out.status.code(), Some(0));
    assert_eq!(json_out.status.code(), Some(0));

    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(text_stdout.contains("Warning"), "text should report warning: {text_stdout}");
    assert!(text_stdout.contains("advisory boundary"), "text should include reason: {text_stdout}");

    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["passed"], true);
    assert_eq!(parsed["error_count"], 0);
    assert_eq!(parsed["warning_count"], 1);
    assert_eq!(parsed["violations"][0]["severity"], "warning");
}

#[test]
fn check_language_constraints_apply_only_to_matching_language() {
    let repo = TempRepo::new("lang-constraints");
    // Both Python and Rust functions have CC = 6 (5 `if` branches + base 1).
    repo.write(
        "src/check.py",
        r#"def branchy(x):
    if x == 1:
        return 1
    if x == 2:
        return 2
    if x == 3:
        return 3
    if x == 4:
        return 4
    if x == 5:
        return 5
    return 0
"#,
    );
    repo.write(
        "src/check.rs",
        r#"pub fn branchy(x: i32) -> i32 {
    if x == 1 { return 1; }
    if x == 2 { return 2; }
    if x == 3 { return 3; }
    if x == 4 { return 4; }
    if x == 5 { return 5; }
    0
}
"#,
    );
    repo.write(
        ".sentrux/rules.toml",
        r#"
[constraints]
max_cc = 10

[language.python.constraints]
max_cc = 4
"#,
    );
    repo.init_git();

    let path = repo.path().to_str().unwrap();
    let text_out = run_sentrux(&["check", path]);
    assert_eq!(text_out.status.code(), Some(1), "language constraint must fail text check too");
    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(text_stdout.contains("src/check.py"), "text missing python file:\n{text_stdout}");
    assert!(!text_stdout.contains("src/check.rs"), "text falsely flagged rust file:\n{text_stdout}");

    let json_out = run_sentrux(&["check", path, "--format", "json"]);
    assert_eq!(json_out.status.code(), Some(1));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let violations = parsed["violations"].as_array().unwrap();
    assert_eq!(violations.len(), 1, "expected only python violation: {violations:?}");
    assert_eq!(violations[0]["rule"], "language.python.max_cc");
    assert!(violations[0]["files"][0].as_str().unwrap().contains("src/check.py"));
}

#[test]
fn debt_and_diagnostics_emit_complete_deterministic_findings_and_real_cycles() {
    let repo = TempRepo::new("findings-cycles");
    // Real import cycle: a -> c -> b -> a (reverse of alphabetical order!).
    repo.write("src/a.ts", "import { c } from './c';\nexport const a = () => c();\n");
    repo.write("src/c.ts", "import { b } from './b';\nexport const c = () => b();\n");
    repo.write("src/b.ts", "import { a } from './a';\nexport const b = () => a();\n");

    // Two classes sharing method name `handle`; AlphaService::handle is both complex AND long.
    let mut mega_body = String::new();
    for i in 0..20 {
        mega_body.push_str(&format!("    if (x === {i}) {{\n      total += {i};\n    }}\n"));
    }
    let service_src = format!(
        r#"export class AlphaService {{
  handle(x: number): number {{
    let total = 0;
{mega_body}    return total;
  }}
}}

export class BetaService {{
  handle(x: number): number {{
    let total = 0;
{mega_body}    return total;
  }}
}}
"#
    );
    repo.write("src/service.ts", &service_src);
    repo.init_git();

    let path = repo.path().to_str().unwrap();
    let out1 = run_sentrux(&["debt", path, "--limit", "1", "--format", "json"]);
    let out2 = run_sentrux(&["debt", path, "--limit", "1", "--format", "json"]);
    let diag = run_sentrux(&["diagnostics", path, "--limit", "1", "--format", "json"]);
    let text = run_sentrux(&["debt", path]);

    assert_eq!(out1.status.code(), Some(0));
    assert_eq!(out2.status.code(), Some(0));
    assert_eq!(diag.status.code(), Some(0));
    assert_eq!(text.status.code(), Some(0));

    // Order must be identical on every run.
    assert_eq!(out1.stdout, out2.stdout, "JSON output must be deterministic");
    assert_eq!(out1.stdout, diag.stdout, "debt and diagnostics JSON share deterministic schema");

    let parsed: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(parsed["schema_version"], 1);
    assert_eq!(parsed["targets"].as_array().unwrap().len(), 1);
    assert_eq!(
        parsed["cycles"][0],
        serde_json::json!(["src/a.ts", "src/c.ts", "src/b.ts", "src/a.ts"])
    );

    let findings = parsed["findings"].as_array().unwrap();
    // Must not truncate or merge: both complex_function and long_function for AlphaService::handle
    // and BetaService::handle, plus the cycle finding.
    let alpha_complex = findings.iter().find(|f| {
        f["kind"] == "complex_function"
            && f["file"] == "src/service.ts"
            && f["qualified_symbol"] == "AlphaService::handle"
    });
    let alpha_long = findings.iter().find(|f| {
        f["kind"] == "long_function"
            && f["file"] == "src/service.ts"
            && f["qualified_symbol"] == "AlphaService::handle"
    });
    let beta_complex = findings.iter().find(|f| {
        f["kind"] == "complex_function"
            && f["file"] == "src/service.ts"
            && f["qualified_symbol"] == "BetaService::handle"
    });
    assert!(alpha_complex.is_some(), "missing AlphaService::handle complex_function: {findings:?}");
    assert!(alpha_long.is_some(), "missing AlphaService::handle long_function (collision?): {findings:?}");
    assert!(beta_complex.is_some(), "missing BetaService::handle complex_function: {findings:?}");

    let ac = alpha_complex.unwrap();
    let bc = beta_complex.unwrap();
    assert!(ac["start_line"].as_u64().unwrap() > 0);
    assert!(ac["end_line"].as_u64().unwrap() > ac["start_line"].as_u64().unwrap());
    assert!(bc["start_line"].as_u64().unwrap() > ac["end_line"].as_u64().unwrap());
    assert!(ac["value"].as_u64().unwrap() > ac["threshold"].as_u64().unwrap());

    let cycle_finding = findings
        .iter()
        .find(|f| f["kind"] == "cycle")
        .expect("cycle must be listed in findings");
    assert_eq!(
        cycle_finding["cycle"]["path"],
        serde_json::json!(["src/a.ts", "src/c.ts", "src/b.ts", "src/a.ts"])
    );
    assert_eq!(
        cycle_finding["cycle"]["members"],
        serde_json::json!(["src/a.ts", "src/b.ts", "src/c.ts"])
    );
    let cut_edges = cycle_finding["cycle"]["cut_edges"].as_array().unwrap();
    assert_eq!(cut_edges.len(), 1, "3-cycle should have a 1-edge cut: {cut_edges:?}");

    // Text output shows real cycle path, members, and "a cut" (never "minimum cut").
    let text_stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        text_stdout.contains("src/a.ts -> src/c.ts -> src/b.ts -> src/a.ts"),
        "expected real import direction in text output:\n{text_stdout}"
    );
    assert!(text_stdout.contains("members (3):"), "expected members line:\n{text_stdout}");
    assert!(text_stdout.contains("a cut (1):"), "expected 'a cut' line:\n{text_stdout}");
    assert!(
        !text_stdout.to_lowercase().contains("minimum cut"),
        "must say 'a cut', not 'minimum cut':\n{text_stdout}"
    );
}

#[test]
fn mcp_server_returns_computed_results_without_pro_upgrade_gate() {
    let repo = TempRepo::new("mcp-unlocked");
    repo.write("src/a.ts", "import { c } from './c';\nexport const a = () => c();\n");
    repo.write("src/c.ts", "import { b } from './b';\nexport const c = () => b();\n");
    repo.write("src/b.ts", "import { a } from './a';\nexport const b = () => a();\n");
    // Mutual dependency pair guarantees a non-empty DSM cluster.
    repo.write("src/x.ts", "import { y } from './y';\nexport const x = () => y();\n");
    repo.write("src/y.ts", "import { x } from './x';\nexport const y = () => x();\n");
    repo.write("src/untested.ts", "export function calc(x: number) { return x > 0 ? x : -x; }\n");
    repo.write("src/a.test.ts", "import { a } from './a';\nexport const t = a;\n");
    repo.init_git();

    let path = repo.path().to_str().unwrap();
    let requests = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "scan", "arguments": {"path": path}}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "health", "arguments": {}}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "git_stats", "arguments": {"days": 90}}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "dsm", "arguments": {"format": "text"}}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "test_gaps", "arguments": {"limit": 10}}}),
    ];

    let mut child = Command::new(sentrux_bin())
        .arg("mcp")
        .env("SENTRUX_SKIP_GRAMMAR_DOWNLOAD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn sentrux mcp");

    {
        let stdin = child.stdin.as_mut().unwrap();
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }

    let output = child.wait_with_output().expect("mcp wait failed");
    assert!(output.status.success(), "mcp exited with error: {}", String::from_utf8_lossy(&output.stderr));

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("Upgrade to Pro"),
        "MCP output must not contain Pro upgrade gate: {stdout}"
    );

    let responses: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid jsonrpc line"))
        .collect();
    assert_eq!(responses.len(), 6);

    let tool_payload = |id: u64| -> Value {
        let resp = responses.iter().find(|r| r["id"] == id).unwrap();
        assert_ne!(resp["result"]["isError"], true, "tool {id} errored: {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).expect("tool text must be JSON")
    };

    let health = tool_payload(3);
    assert!(health.get("upgrade").is_none(), "health must not return upgrade gate: {health}");
    assert!(health["diagnostics"]["acyclicity"]["cycles"].is_array(), "health missing diagnostics: {health}");
    assert_eq!(
        health["diagnostics"]["acyclicity"]["cycles"][0]["path"],
        serde_json::json!(["src/a.ts", "src/c.ts", "src/b.ts", "src/a.ts"])
    );

    let git_stats = tool_payload(4);
    assert!(git_stats["top_hotspots"].is_array(), "git_stats missing top_hotspots: {git_stats}");

    let dsm = tool_payload(5);
    assert!(dsm["matrix"].is_string(), "dsm missing text matrix: {dsm}");
    let clusters = dsm["clusters"].as_array().expect("dsm missing clusters");
    assert!(!clusters.is_empty(), "expected at least one DSM cluster from mutual pair: {dsm}");
    let first_cluster = &clusters[0];
    assert!(first_cluster["file_list"].is_array(), "dsm cluster missing file_list: {first_cluster}");
    assert_eq!(
        first_cluster["files_count"].as_u64(),
        first_cluster["files"].as_u64(),
        "dsm cluster must keep files_count alongside files and file_list: {first_cluster}"
    );
    assert!(first_cluster["files_count"].as_u64().unwrap() >= 2);

    let test_gaps = tool_payload(6);
    assert!(test_gaps["riskiest_untested"].is_array(), "test_gaps missing riskiest_untested: {test_gaps}");
    assert!(test_gaps["test_files_detail"].is_array(), "test_gaps missing test_files_detail: {test_gaps}");
}

#[test]
fn mcp_check_rules_reports_invalid_rules_instead_of_missing() {
    let repo = TempRepo::new("mcp-invalid-rules");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.write(".sentrux/rules.toml", "[constraints]\nunknown_opt = 1\n");
    repo.init_git();

    let path = repo.path().to_str().unwrap();
    let requests = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "scan", "arguments": {"path": path}}}),
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "check_rules", "arguments": {}}}),
    ];

    let mut child = Command::new(sentrux_bin())
        .arg("mcp")
        .env("SENTRUX_SKIP_GRAMMAR_DOWNLOAD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn sentrux mcp");

    {
        let stdin = child.stdin.as_mut().unwrap();
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }

    let output = child.wait_with_output().expect("mcp wait failed");
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let check_resp = responses.iter().find(|r| r["id"] == 3).unwrap();
    assert_eq!(check_resp["result"]["isError"], true);
    let msg = check_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(msg.contains("unknown_opt"), "expected key name in MCP error: {msg}");
    assert!(msg.contains("line 2"), "expected line 2 in MCP error: {msg}");
    assert!(!msg.contains("No rules file found"), "must not claim rules file missing: {msg}");
}

#[test]
fn check_json_lists_all_upward_violations_while_text_previews_five() {
    let repo = TempRepo::new("upward-all-json");
    // 7-node cycle creates 7 upward violations.
    for i in 0..7 {
        let next = (i + 1) % 7;
        repo.write(
            &format!("src/n{i}.ts"),
            &format!("import {{ v{next} }} from './n{next}';\nexport const v{i} = v{next};\n"),
        );
    }
    repo.write(
        ".sentrux/rules.toml",
        "[constraints]\nmax_upward_violations = 0\n",
    );
    repo.init_git();

    let path = repo.path().to_str().unwrap();
    let text_out = run_sentrux(&["check", path]);
    let json_out = run_sentrux(&["check", path, "--format", "json"]);
    assert_eq!(text_out.status.code(), Some(1));
    assert_eq!(json_out.status.code(), Some(1));

    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    let preview_lines: Vec<&str> = text_stdout
        .lines()
        .filter(|line| line.starts_with("    ") && line.contains('\u{2192}'))
        .collect();
    assert_eq!(
        preview_lines.len(),
        5,
        "text output must keep 5-line preview for upward violations:\n{text_stdout}"
    );

    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let upward = parsed["violations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["rule"] == "max_upward_violations")
        .unwrap();
    assert_eq!(
        upward["files"].as_array().unwrap().len(),
        7,
        "check --format json must list every upward violation: {upward}"
    );
}

#[test]
fn check_json_prints_report_with_coverage_and_exits_nonzero_when_coverage_fails() {
    // 1. Healthy scan includes schema_version and coverage with exit 0.
    let ok_repo = TempRepo::new("check-json-coverage-ok");
    ok_repo.write("src/a.ts", "export const a = 1;\n");
    ok_repo.write(".sentrux/rules.toml", "[constraints]\nmax_cycles = 0\n");
    ok_repo.init_git();

    let ok_out = run_sentrux(&["check", ok_repo.path().to_str().unwrap(), "--format", "json"]);
    assert_eq!(ok_out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&ok_out.stderr).trim().is_empty(),
        "healthy check --format json must have empty stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_json: Value = serde_json::from_slice(&ok_out.stdout).expect("valid JSON");
    assert_eq!(ok_json["schema_version"], sentrux_core::REPORT_SCHEMA_VERSION);
    assert_eq!(ok_json["passed"], true);
    assert_eq!(ok_json["coverage"]["files_parsed"], 1);
    assert_eq!(ok_json["coverage"]["languages"]["typescript"]["parsed"], 1);

    // 2. Missing tsconfig extends prints full JSON (including coverage) and exits non-zero.
    let ext_repo = TempRepo::new("check-json-missing-extends");
    ext_repo.write(".sentrux/rules.toml", "[constraints]\nmax_cycles = 0\n");
    ext_repo.write("tsconfig.json", r#"{ "extends": "./.generated/tsconfig.json" }"#);
    ext_repo.write("src/a.ts", "import { x } from 'missing/mod';\nexport const a = x;\n");
    ext_repo.init_git();

    let ext_out = run_sentrux(&["check", ext_repo.path().to_str().unwrap(), "--format", "json"]);
    assert_eq!(ext_out.status.code(), Some(1), "missing tsconfig extends must fail check --format json");
    let ext_stderr = String::from_utf8_lossy(&ext_out.stderr);
    assert!(ext_stderr.contains(".generated/tsconfig.json"), "stderr: {ext_stderr}");
    assert!(!ext_stderr.contains("Warning:"), "must not duplicate warning on stderr: {ext_stderr}");
    let ext_json: Value = serde_json::from_slice(&ext_out.stdout)
        .expect("check --format json must still emit valid JSON on missing tsconfig extends");
    assert_eq!(ext_json["schema_version"], sentrux_core::REPORT_SCHEMA_VERSION);
    assert_eq!(ext_json["passed"], false);
    assert_eq!(
        ext_json["coverage"]["missing_tsconfig_extends"][0]["missing_path"],
        ".generated/tsconfig.json"
    );

    // 3. Missing grammar also prints full JSON (including coverage) and exits non-zero.
    // Go is never compiled into the binary, so its grammar is missing in every build.
    let mg_repo = TempRepo::new("check-json-missing-grammar");
    mg_repo.write("src/a.go", "package src\n");
    mg_repo.write(".sentrux/rules.toml", "[constraints]\nmax_cycles = 0\n");
    mg_repo.init_git();
    let empty_plugins = TempRepo::new("check-json-empty-plugins");
    let mg_out = Command::new(sentrux_bin())
        .args(["check", mg_repo.path().to_str().unwrap(), "--format", "json"])
        .env("SENTRUX_PLUGINS_DIR", empty_plugins.path())
        .output()
        .expect("failed to run sentrux");
    assert_eq!(mg_out.status.code(), Some(1), "missing grammar must fail check --format json");
    let mg_stderr = String::from_utf8_lossy(&mg_out.stderr);
    assert!(mg_stderr.contains("- go: "), "stderr: {mg_stderr}");
    assert!(!mg_stderr.contains("Warning:"), "must not duplicate warning on stderr: {mg_stderr}");
    let mg_json: Value = serde_json::from_slice(&mg_out.stdout)
        .expect("check --format json must still emit valid JSON on missing grammar");
    assert_eq!(mg_json["schema_version"], sentrux_core::REPORT_SCHEMA_VERSION);
    assert_eq!(mg_json["passed"], false);
    assert_eq!(mg_json["coverage"]["missing_grammars"][0]["language"], "go");
}
