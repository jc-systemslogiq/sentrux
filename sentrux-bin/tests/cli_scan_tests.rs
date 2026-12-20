use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_sentrux")
}

fn unique_dir(label: &str) -> PathBuf {
    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sentrux_cli_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_sentrux(args: &[&str], env_overrides: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    // Clear debug and plugin overrides by default so tests are isolated.
    cmd.env_remove("SENTRUX_DEBUG");
    cmd.env_remove("SENTRUX_PLUGINS_DIR");
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute sentrux binary")
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .expect("git failed to spawn");
    assert!(status.success(), "git {:?} failed", args);
}

#[test]
fn version_prints_crate_version_commit_and_schema() {
    let out = run_sentrux(&["--version"], &[]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")), "stdout: {stdout}");
    assert!(stdout.contains("commit "), "stdout: {stdout}");
    assert!(stdout.contains("schema 1"), "stdout: {stdout}");
    assert!(
        String::from_utf8_lossy(&out.stderr).trim().is_empty(),
        "stderr should be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn missing_grammar_fails_closed_across_commands_and_never_calls_curl() {
    let repo = unique_dir("missing_grammar_repo");
    let empty_plugins = unique_dir("empty_plugins");
    let fake_bin = unique_dir("fake_bin");
    let curl_marker = fake_bin.join("curl_was_called");

    // Create a fake `curl` earlier in PATH to prove startup/scan never touches the network.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_curl = fake_bin.join("curl");
        fs::write(
            &fake_curl,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", curl_marker.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_curl).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_curl, perms).unwrap();
    }

    fs::create_dir_all(repo.join(".sentrux")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join(".sentrux/rules.toml"), "[constraints]\nmax_cycles = 0\n").unwrap();
    fs::write(
        repo.join(".sentrux/baseline.json"),
        r#"{"quality_signal":1.0,"coupling":0.0,"cycles":0,"god_files":0,"hotspot_count":0,"max_depth":0}"#,
    )
    .unwrap();
    fs::write(repo.join("src/a.ts"), "export function a() { return 1; }\n").unwrap();
    fs::write(repo.join("src/b.ts"), "import { a } from './a';\nexport const b = a();\n").unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{}", fake_bin.display(), orig_path);
    let plugins_str = empty_plugins.to_string_lossy().to_string();
    let repo_str = repo.to_string_lossy().to_string();
    let env = [
        ("SENTRUX_PLUGINS_DIR", plugins_str.as_str()),
        ("PATH", new_path.as_str()),
    ];

    let cases: &[&[&str]] = &[
        &["check", &repo_str],
        &["gate", &repo_str],
        &["gate", "--save", &repo_str],
        &["debt", "--format", "json", &repo_str],
        &["diagnostics", "--format", "json", &repo_str],
        &["file-detail", "--format", "json", &repo_str, "src/a.ts"],
        &["what-if", "--format", "json", "--remove-file", "src/a.ts", &repo_str],
    ];

    for args in cases {
        let out = run_sentrux(args, &env);
        assert!(
            !out.status.success(),
            "command {:?} must fail when typescript grammar is missing; stdout={}",
            args,
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("typescript"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains("2 files"), "{:?} stderr: {stderr}", args);
        assert!(
            stderr.contains(&plugins_str),
            "{:?} stderr should name expected grammar path under {}: {stderr}",
            args,
            plugins_str
        );
        assert!(stderr.contains("Install the grammar"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains(".sentrux/exclude"), "{:?} stderr: {stderr}", args);
    }

    assert!(
        !curl_marker.exists(),
        "startup or scan invoked curl despite network downloads being removed"
    );

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&empty_plugins);
    let _ = fs::remove_dir_all(&fake_bin);
}

#[test]
fn repo_without_known_source_files_exits_nonzero_with_clear_message() {
    let repo = unique_dir("no_source_files");
    fs::write(repo.join("README.md"), "# Documentation only\n").unwrap();
    fs::write(repo.join("notes.txt"), "plain text\n").unwrap();
    fs::write(repo.join("config.json"), "{\"ok\": true}\n").unwrap();

    let repo_str = repo.to_string_lossy().to_string();
    let out = run_sentrux(&["debt", "--format", "json", &repo_str], &[]);
    assert!(!out.status.success(), "docs-only repo must fail closed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no source files of a known language"),
        "expected distinct empty-source message, got: {stderr}"
    );
    assert!(
        !stderr.contains("missing grammar"),
        "docs-only repo should not blame missing grammars: {stderr}"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn debug_output_on_stderr_appears_only_with_sentrux_debug_1() {
    assert!(
        sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript"),
        "typescript grammar must be loaded"
    );

    let repo = unique_dir("debug_stderr");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/a.ts"), "export const a = 1;\n").unwrap();
    let repo_str = repo.to_string_lossy().to_string();

    // Unset SENTRUX_DEBUG -> silent stderr
    let out_default = run_sentrux(&["debt", "--format", "json", &repo_str], &[]);
    assert!(out_default.status.success(), "stderr: {}", String::from_utf8_lossy(&out_default.stderr));
    assert!(
        String::from_utf8_lossy(&out_default.stderr).trim().is_empty(),
        "expected silent stderr without SENTRUX_DEBUG, got: {}",
        String::from_utf8_lossy(&out_default.stderr)
    );

    // SENTRUX_DEBUG=0 -> still silent stderr
    let out_zero = run_sentrux(&["debt", "--format", "json", &repo_str], &[("SENTRUX_DEBUG", "0")]);
    assert!(out_zero.status.success());
    assert!(
        String::from_utf8_lossy(&out_zero.stderr).trim().is_empty(),
        "expected silent stderr with SENTRUX_DEBUG=0, got: {}",
        String::from_utf8_lossy(&out_zero.stderr)
    );

    // SENTRUX_DEBUG=1 -> debug diagnostics on stderr
    let out_one = run_sentrux(&["debt", "--format", "json", &repo_str], &[("SENTRUX_DEBUG", "1")]);
    assert!(out_one.status.success());
    let stderr_one = String::from_utf8_lossy(&out_one.stderr);
    assert!(
        stderr_one.contains("[build_graphs]") && stderr_one.contains("Scanning "),
        "expected debug output with SENTRUX_DEBUG=1, got: {stderr_one}"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn coverage_line_and_versioned_json_and_unresolved_internal_cli_end_to_end() {
    assert!(
        sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript"),
        "typescript grammar must be loaded"
    );

    let repo = unique_dir("e2e_ts");
    fs::create_dir_all(repo.join(".sentrux")).unwrap();
    fs::create_dir_all(repo.join("packages/core/src")).unwrap();
    fs::create_dir_all(repo.join("apps/web/src")).unwrap();

    fs::write(repo.join(".sentrux/rules.toml"), "[constraints]\nmax_cycles = 0\n").unwrap();
    fs::write(
        repo.join("package.json"),
        r#"{ "name": "demo-mono", "private": true, "workspaces": ["packages/*", "apps/*"] }"#,
    )
    .unwrap();
    fs::write(
        repo.join("packages/core/package.json"),
        r#"{ "name": "@demo/core" }"#,
    )
    .unwrap();
    fs::write(
        repo.join("packages/core/src/index.ts"),
        "export const version = 1;\n",
    )
    .unwrap();
    fs::write(
        repo.join("apps/web/tsconfig.json"),
        r#"{
          // comment
          "compilerOptions": {
            "paths": {
              "@app/*": ["./src/*",],
            },
          },
        }"#,
    )
    .unwrap();
    fs::write(
        repo.join("apps/web/src/ok.ts"),
        "export function ok() { return true; }\n",
    )
    .unwrap();
    fs::write(
        repo.join("apps/web/src/entry.ts"),
        concat!(
            "import { version } from '@demo/core';\n",
            "import { ok } from '@app/ok';\n",
            "import { missingRel } from './nope';\n",
            "import { missingAlias } from '@app/missing';\n",
            "import { missingWs } from '@demo/core/nope';\n",
            "import externalPkg from 'some-npm-pkg';\n",
            "export const run = () => [version, ok(), missingRel, missingAlias, missingWs, externalPkg];\n",
        ),
    )
    .unwrap();
    fs::write(repo.join("README.md"), "# Demo\n").unwrap();

    let repo_str = repo.to_string_lossy().to_string();

    // 1. `check` prints coverage line and passes with 0 cycles
    let check_out = run_sentrux(&["check", &repo_str], &[]);
    assert!(
        check_out.status.success(),
        "check failed: stdout={} stderr={}",
        String::from_utf8_lossy(&check_out.stdout),
        String::from_utf8_lossy(&check_out.stderr)
    );
    let check_stdout = String::from_utf8_lossy(&check_out.stdout);
    assert!(check_stdout.contains("Coverage:"), "stdout: {check_stdout}");
    assert!(check_stdout.contains("typescript: 3/3"), "stdout: {check_stdout}");

    // 2. `debt --format json --unresolved-internal` includes schema_version, coverage, and unresolved_internal with lines
    let json_out = run_sentrux(
        &["debt", "--format", "json", "--unresolved-internal", &repo_str],
        &[],
    );
    assert!(
        json_out.status.success(),
        "debt json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid JSON output");
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["coverage"]["files_parsed"], 3);
    assert_eq!(json["coverage"]["languages"]["typescript"]["found"], 3);
    assert_eq!(json["coverage"]["languages"]["typescript"]["parsed"], 3);

    let unresolved = json["unresolved_internal"]
        .as_array()
        .expect("unresolved_internal array");
    assert_eq!(unresolved.len(), 3, "got {:?}", unresolved);
    assert_eq!(unresolved[0]["file"], "apps/web/src/entry.ts");
    assert_eq!(unresolved[0]["line"], 3);
    assert_eq!(unresolved[0]["specifier"], "./nope");
    assert_eq!(unresolved[0]["kind"], "relative");

    assert_eq!(unresolved[1]["file"], "apps/web/src/entry.ts");
    assert_eq!(unresolved[1]["line"], 4);
    assert_eq!(unresolved[1]["specifier"], "@app/missing");
    assert_eq!(unresolved[1]["kind"], "alias");

    assert_eq!(unresolved[2]["file"], "apps/web/src/entry.ts");
    assert_eq!(unresolved[2]["line"], 5);
    assert_eq!(unresolved[2]["specifier"], "@demo/core/nope");
    assert_eq!(unresolved[2]["kind"], "workspace");

    // 3. Standalone `--unresolved-internal <path>` prints file:line lines without opening GUI
    let standalone = run_sentrux(&["--unresolved-internal", &repo_str], &[]);
    assert!(
        standalone.status.success(),
        "standalone unresolved failed: {}",
        String::from_utf8_lossy(&standalone.stderr)
    );
    let standalone_out = String::from_utf8_lossy(&standalone.stdout);
    assert!(standalone_out.contains("apps/web/src/entry.ts:3  ./nope (relative)"), "{standalone_out}");
    assert!(standalone_out.contains("apps/web/src/entry.ts:4  @app/missing (alias)"), "{standalone_out}");
    assert!(standalone_out.contains("apps/web/src/entry.ts:5  @demo/core/nope (workspace)"), "{standalone_out}");
    assert!(!standalone_out.contains("some-npm-pkg"), "{standalone_out}");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn cli_tracked_only_toggles_untracked_git_files() {
    assert!(
        sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript"),
        "typescript grammar must be loaded"
    );

    let repo = unique_dir("cli_tracked_only");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/a.ts"), "export const a = 1;\n").unwrap();

    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

    // Add an untracked TS file
    fs::write(repo.join("src/new_module.ts"), "export const b = 2;\n").unwrap();
    let repo_str = repo.to_string_lossy().to_string();

    let default_out = run_sentrux(&["debt", "--format", "json", &repo_str], &[]);
    assert!(default_out.status.success());
    let default_json: serde_json::Value = serde_json::from_slice(&default_out.stdout).unwrap();
    assert_eq!(default_json["coverage"]["files_parsed"], 2);

    let tracked_out = run_sentrux(
        &["debt", "--format", "json", "--tracked-only", &repo_str],
        &[],
    );
    assert!(tracked_out.status.success());
    let tracked_json: serde_json::Value = serde_json::from_slice(&tracked_out.stdout).unwrap();
    assert_eq!(tracked_json["coverage"]["files_parsed"], 1);

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn excluding_missing_grammar_files_in_sentrux_exclude_allows_scan_to_pass() {
    let real_plugins = sentrux_core::analysis::plugin::plugins_dir()
        .expect("plugins_dir must resolve on test host");
    let rust_plugin_src = real_plugins.join("rust");
    let grammar_file = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();
    assert!(
        rust_plugin_src.join("grammars").join(grammar_file).is_file(),
        "rust grammar binary must be installed at {}",
        rust_plugin_src.join("grammars").join(grammar_file).display()
    );

    // Build an isolated plugins directory containing ONLY the rust grammar (no typescript).
    let partial_plugins = unique_dir("partial_plugins");
    let rust_grammars_dst = partial_plugins.join("rust").join("grammars");
    fs::create_dir_all(&rust_grammars_dst).unwrap();
    fs::copy(
        rust_plugin_src.join("grammars").join(grammar_file),
        rust_grammars_dst.join(grammar_file),
    )
    .unwrap();

    let repo = unique_dir("exclude_escape_hatch");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("extra")).unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();
    fs::write(repo.join("extra/widget.ts"), "export const w = 2;\n").unwrap();

    let repo_str = repo.to_string_lossy().to_string();
    let plugins_str = partial_plugins.to_string_lossy().to_string();
    let env = [("SENTRUX_PLUGINS_DIR", plugins_str.as_str())];

    // Before excluding extra/: fails because typescript grammar is missing.
    let before = run_sentrux(&["debt", "--format", "json", &repo_str], &env);
    assert!(!before.status.success());
    let before_err = String::from_utf8_lossy(&before.stderr);
    assert!(before_err.contains("typescript"), "{before_err}");
    assert!(before_err.contains("1 file"), "{before_err}");

    // Exclude extra/ in .sentrux/exclude: now only rust files remain and scan passes.
    fs::create_dir_all(repo.join(".sentrux")).unwrap();
    fs::write(repo.join(".sentrux/exclude"), "extra/\n").unwrap();

    let after = run_sentrux(&["debt", "--format", "json", &repo_str], &env);
    assert!(
        after.status.success(),
        "expected scan to pass after excluding missing-grammar language, stderr: {}",
        String::from_utf8_lossy(&after.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["coverage"]["files_parsed"], 1);
    assert_eq!(json["coverage"]["languages"]["rust"]["parsed"], 1);

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&partial_plugins);
}

#[test]
fn all_json_report_commands_include_schema_version_and_coverage() {
    assert!(
        sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript"),
        "typescript grammar must be loaded"
    );

    let repo = unique_dir("all_json_reports");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/a.ts"), "import { b } from './b';\nexport const a = b;\n").unwrap();
    fs::write(repo.join("src/b.ts"), "export const b = 1;\n").unwrap();
    // Include a file with syntax errors — tree-sitter still produces a tree so scan must pass.
    fs::write(repo.join("src/syntax_err.ts"), "export function broken( {\n  return 1 + ;\n").unwrap();
    let repo_str = repo.to_string_lossy().to_string();

    let commands: &[&[&str]] = &[
        &["debt", "--format", "json", &repo_str],
        &["diagnostics", "--format", "json", &repo_str],
        &["file-detail", "--format", "json", &repo_str, "src/a.ts"],
        &["what-if", "--format", "json", "--remove-edge", "src/a.ts:src/b.ts", &repo_str],
    ];

    for args in commands {
        let out = run_sentrux(args, &[]);
        assert!(
            out.status.success(),
            "{:?} failed: stderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{:?} invalid JSON: {e}", args));
        assert_eq!(json["schema_version"], 1, "{:?}: {json}", args);
        assert_eq!(json["coverage"]["files_parsed"], 3, "{:?}: {json}", args);
        assert_eq!(json["coverage"]["files_failed"], 0, "{:?}: {json}", args);
    }

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn advisory_text_commands_warn_and_output_while_gates_and_json_fail_closed() {
    let repo = unique_dir("advisory_warn_repo");
    let empty_plugins = unique_dir("advisory_empty_plugins");

    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/a.ts"), "import { b } from './b';\nexport const a = b;\n").unwrap();
    fs::write(repo.join("src/b.ts"), "export const b = 1;\n").unwrap();

    let plugins_str = empty_plugins.to_string_lossy().to_string();
    let repo_str = repo.to_string_lossy().to_string();
    let env = [("SENTRUX_PLUGINS_DIR", plugins_str.as_str())];

    let text_cases: &[(&[&str], &str)] = &[
        (&["debt", &repo_str], "sentrux debt"),
        (&["diagnostics", &repo_str], "sentrux diagnostics"),
        (&["file-detail", &repo_str, "src/a.ts"], "sentrux file-detail"),
        (&["what-if", "--remove-file", "src/a.ts", &repo_str], "sentrux what-if"),
        (&["--unresolved-internal", &repo_str], "Unresolved internal imports"),
    ];

    for (args, expected_stdout) in text_cases {
        let out = run_sentrux(args, &env);
        assert!(
            out.status.success(),
            "advisory text command {:?} should still succeed with warning; stderr={}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stdout.contains(expected_stdout),
            "{:?} stdout missing {:?}: {stdout}",
            args,
            expected_stdout
        );
        assert!(stdout.contains("Coverage:"), "{:?} stdout: {stdout}", args);
        assert!(stderr.contains("Warning:"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains("typescript"), "{:?} stderr: {stderr}", args);
    }

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&empty_plugins);
}

#[test]
fn custom_plugin_with_failed_grammar_still_fails_scan() {
    let real_plugins = sentrux_core::analysis::plugin::plugins_dir()
        .expect("plugins_dir must resolve on test host");
    let rust_plugin_src = real_plugins.join("rust");
    let grammar_file = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();
    assert!(
        rust_plugin_src.join("grammars").join(grammar_file).is_file(),
        "rust grammar binary must be installed"
    );

    let custom_plugins = unique_dir("custom_failed_plugins");
    // Copy a working rust grammar so the repo has at least one parsed language too.
    fs::create_dir_all(custom_plugins.join("rust/grammars")).unwrap();
    fs::copy(
        rust_plugin_src.join("grammars").join(grammar_file),
        custom_plugins.join("rust/grammars").join(grammar_file),
    )
    .unwrap();

    // Install a custom plugin whose grammar file is corrupt and fails to load.
    let toy_dir = custom_plugins.join("toyscript");
    fs::create_dir_all(toy_dir.join("grammars")).unwrap();
    fs::create_dir_all(toy_dir.join("queries")).unwrap();
    fs::write(
        toy_dir.join("plugin.toml"),
        r#"[plugin]
name = "toyscript"
display_name = "ToyScript"
version = "0.1.0"
extensions = ["toy"]
min_sentrux_version = "0.1.3"

[grammar]
source = "https://example.invalid/tree-sitter-toyscript"
ref = "main"
abi_version = 14

[queries]
capabilities = ["functions", "imports"]
"#,
    )
    .unwrap();
    fs::write(toy_dir.join("queries/tags.scm"), "").unwrap();
    fs::write(toy_dir.join("grammars").join(grammar_file), b"not-a-valid-shared-library").unwrap();

    let repo = unique_dir("custom_failed_repo");
    fs::create_dir_all(repo.join(".sentrux")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join(".sentrux/rules.toml"), "[constraints]\nmax_cycles = 0\n").unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn ok() -> u32 { 1 }\n").unwrap();
    fs::write(repo.join("src/demo.toy"), "fn demo() { 42 }\n").unwrap();

    let plugins_str = custom_plugins.to_string_lossy().to_string();
    let repo_str = repo.to_string_lossy().to_string();
    let env = [("SENTRUX_PLUGINS_DIR", plugins_str.as_str())];

    for args in [
        vec!["check", repo_str.as_str()],
        vec!["gate", "--save", repo_str.as_str()],
        vec!["debt", "--format", "json", repo_str.as_str()],
    ] {
        let out = run_sentrux(&args, &env);
        assert!(
            !out.status.success(),
            "{:?} must fail when custom plugin grammar fails to load; stdout={}",
            args,
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("toyscript"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains("1 file"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains(&plugins_str), "{:?} stderr: {stderr}", args);
    }

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&custom_plugins);
}

#[test]
fn missing_tsconfig_extends_fails_check_and_gate_and_reports_in_coverage_and_json() {
    assert!(
        sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript"),
        "typescript grammar must be loaded"
    );

    let repo = unique_dir("missing_extends_cli");
    fs::create_dir_all(repo.join(".sentrux")).unwrap();
    fs::create_dir_all(repo.join("frontend/src")).unwrap();
    fs::write(repo.join(".sentrux/rules.toml"), "[constraints]\nmax_cycles = 0\n").unwrap();
    fs::write(
        repo.join(".sentrux/baseline.json"),
        r#"{"quality_signal":1.0,"coupling":0.0,"cycles":0,"god_files":0,"hotspot_count":0,"max_depth":0}"#,
    )
    .unwrap();
    fs::write(
        repo.join("frontend/tsconfig.json"),
        r#"{ "extends": "./.generated/tsconfig.json" }"#,
    )
    .unwrap();
    fs::write(
        repo.join("frontend/src/local.ts"),
        "export const localVal = 1;\n",
    )
    .unwrap();
    fs::write(
        repo.join("frontend/src/main.ts"),
        "import { localVal } from './local';\nimport { api } from 'boot/api';\nimport { ref } from 'framework';\nexport const run = () => [localVal, api, ref];\n",
    )
    .unwrap();

    let repo_str = repo.to_string_lossy().to_string();

    // `check` and `gate` must fail with "generate it or fix the path" and name the missing file & config.
    for args in [
        vec!["check", repo_str.as_str()],
        vec!["gate", repo_str.as_str()],
        vec!["gate", "--save", repo_str.as_str()],
    ] {
        let out = run_sentrux(&args, &[]);
        assert!(
            !out.status.success(),
            "{:?} must fail on missing tsconfig extends; stdout={}",
            args,
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("frontend/.generated/tsconfig.json"), "{:?}: {stderr}", args);
        assert!(stderr.contains("frontend/tsconfig.json"), "{:?}: {stderr}", args);
        assert!(stderr.contains("2 bare imports"), "{:?}: {stderr}", args);
        assert!(stderr.contains("generate it or fix the path"), "{:?}: {stderr}", args);
    }

    // All four JSON reports must exit non-zero on missing tsconfig extends AND still print full JSON.
    let json_cases: &[(&[&str], &str)] = &[
        (&["debt", "--format", "json", &repo_str], "summary"),
        (&["diagnostics", "--format", "json", &repo_str], "targets"),
        (&["file-detail", "--format", "json", &repo_str, "frontend/src/main.ts"], "path"),
        (
            &["what-if", "--format", "json", "--remove-file", "frontend/src/main.ts", &repo_str],
            "action_description",
        ),
    ];

    for (args, expected_key) in json_cases {
        let json_out = run_sentrux(args, &[]);
        assert!(
            !json_out.status.success(),
            "{:?} must exit non-zero on missing tsconfig extends; stdout={}",
            args,
            String::from_utf8_lossy(&json_out.stdout)
        );
        let stderr = String::from_utf8_lossy(&json_out.stderr);
        assert!(stderr.contains("generate it or fix the path"), "{:?} stderr: {stderr}", args);
        let json: serde_json::Value = serde_json::from_slice(&json_out.stdout)
            .unwrap_or_else(|e| panic!("{:?} must still print valid full JSON: {e}", args));
        assert_eq!(json["schema_version"], 1, "{:?}: {json}", args);
        assert!(json.get(*expected_key).is_some(), "{:?} missing {expected_key}: {json}", args);
        let missing = json["coverage"]["missing_tsconfig_extends"]
            .as_array()
            .expect("missing_tsconfig_extends array");
        assert_eq!(missing.len(), 1, "{:?}: {json}", args);
        assert_eq!(missing[0]["missing_path"], "frontend/.generated/tsconfig.json");
        assert_eq!(missing[0]["needed_by"], serde_json::json!(["frontend/tsconfig.json"]));
        assert_eq!(missing[0]["unresolved_bare_imports"], 2);
    }

    // Text `debt` prints the missing extends in the coverage line and warns on stderr.
    let text_out = run_sentrux(&["debt", &repo_str], &[]);
    assert!(text_out.status.success());
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    let stderr = String::from_utf8_lossy(&text_out.stderr);
    assert!(stdout.contains("frontend/.generated/tsconfig.json"), "{stdout}");
    assert!(stdout.contains("frontend/tsconfig.json"), "{stdout}");
    assert!(stdout.contains("2 unresolved bare imports"), "{stdout}");
    assert!(stderr.contains("Warning:"), "{stderr}");
    assert!(stderr.contains("generate it or fix the path"), "{stderr}");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn plugin_add_succeeds_when_plugin_folder_already_exists_without_grammar() {
    let plugins_dir = unique_dir("plugin_add_existing");
    let archive_stage = unique_dir("plugin_add_stage");
    let fake_bin = unique_dir("plugin_add_fake_bin");
    let grammar_file = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();

    // Build a minimal valid plugin tarball containing `rust/grammars/<platform>`.
    fs::create_dir_all(archive_stage.join("rust/grammars")).unwrap();
    fs::write(
        archive_stage.join("rust/grammars").join(grammar_file),
        b"dummy-grammar-payload",
    )
    .unwrap();
    let fake_tarball = archive_stage.join("rust.tar.gz");
    let tar_status = Command::new("tar")
        .args(["czf"])
        .arg(&fake_tarball)
        .args(["-C"])
        .arg(&archive_stage)
        .arg("rust")
        .status()
        .expect("tar should run");
    assert!(tar_status.success());

    // Fake `curl` copies the local tarball to the `-o <dest>` argument.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_curl = fake_bin.join("curl");
        fs::write(
            &fake_curl,
            format!(
                "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then\n    out=\"$2\"\n    shift 2\n  else\n    shift\n  fi\ndone\ncp '{}' \"$out\"\n",
                fake_tarball.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_curl).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_curl, perms).unwrap();
    }

    let plugins_str = plugins_dir.to_string_lossy().to_string();
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{}", fake_bin.display(), orig_path);
    let env = [
        ("SENTRUX_PLUGINS_DIR", plugins_str.as_str()),
        ("PATH", new_path.as_str()),
    ];

    // 1. Pre-create plugin directories via `plugin sync` (exact state after first run / scan).
    let sync_out = run_sentrux(&["plugin", "sync"], &env);
    assert!(sync_out.status.success(), "stderr={}", String::from_utf8_lossy(&sync_out.stderr));
    assert!(plugins_dir.join("rust/plugin.toml").is_file());
    assert!(!plugins_dir.join("rust/grammars").join(grammar_file).is_file());

    // 2. `sentrux plugin add rust` MUST succeed even though `plugins_dir/rust/` already exists.
    let add_out = run_sentrux(&["plugin", "add", "rust"], &env);
    assert!(
        add_out.status.success(),
        "plugin add failed when plugin folder already existed: stdout={} stderr={}",
        String::from_utf8_lossy(&add_out.stdout),
        String::from_utf8_lossy(&add_out.stderr)
    );
    assert!(plugins_dir.join("rust/grammars").join(grammar_file).is_file());
    assert!(plugins_dir.join("rust/plugin.toml").is_file());

    // 3. Running `sentrux plugin add rust` again once grammar exists fails cleanly.
    let second_out = run_sentrux(&["plugin", "add", "rust"], &env);
    assert!(!second_out.status.success());
    assert!(
        String::from_utf8_lossy(&second_out.stderr).contains("already installed"),
        "stderr={}",
        String::from_utf8_lossy(&second_out.stderr)
    );

    let _ = fs::remove_dir_all(&plugins_dir);
    let _ = fs::remove_dir_all(&archive_stage);
    let _ = fs::remove_dir_all(&fake_bin);
}

#[test]
fn plugin_sync_writes_embedded_configs_without_network_and_version_does_not() {
    let version_plugins = unique_dir("version_no_sync");
    let sync_plugins = unique_dir("explicit_sync");
    let fake_bin = unique_dir("sync_fake_bin");
    let curl_marker = fake_bin.join("curl_called");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_curl = fake_bin.join("curl");
        fs::write(
            &fake_curl,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", curl_marker.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_curl).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_curl, perms).unwrap();
    }

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{}", fake_bin.display(), orig_path);

    // `--version` must not write plugin files.
    let v_str = version_plugins.to_string_lossy().to_string();
    let v_out = run_sentrux(
        &["--version"],
        &[("SENTRUX_PLUGINS_DIR", v_str.as_str()), ("PATH", new_path.as_str())],
    );
    assert!(v_out.status.success());
    assert!(!version_plugins.join("typescript/plugin.toml").exists());

    // `plugin sync` writes embedded configs without invoking curl.
    let s_str = sync_plugins.to_string_lossy().to_string();
    let s_out = run_sentrux(
        &["plugin", "sync"],
        &[("SENTRUX_PLUGINS_DIR", s_str.as_str()), ("PATH", new_path.as_str())],
    );
    assert!(
        s_out.status.success(),
        "plugin sync failed: {}",
        String::from_utf8_lossy(&s_out.stderr)
    );
    assert!(sync_plugins.join("typescript/plugin.toml").is_file());
    assert!(sync_plugins.join("typescript/queries/tags.scm").is_file());
    assert!(!curl_marker.exists(), "plugin sync must not call curl");

    let _ = fs::remove_dir_all(&version_plugins);
    let _ = fs::remove_dir_all(&sync_plugins);
    let _ = fs::remove_dir_all(&fake_bin);
}

#[test]
fn oversized_files_appear_in_cli_json_and_coverage_line() {
    assert!(
        sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript"),
        "typescript grammar must be loaded"
    );

    let repo = unique_dir("cli_oversized");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join("src/ok.ts"), "export const ok = 1;\n").unwrap();
    // > 512 KB (exceeds default max_parse_size_kb)
    fs::write(
        repo.join("src/large_parse.ts"),
        format!("export const s = '{}';\n", "x".repeat(550 * 1024)),
    )
    .unwrap();
    // > 2048 KB (exceeds default max_file_size_kb)
    fs::write(
        repo.join("src/huge_file.ts"),
        format!("export const h = '{}';\n", "y".repeat(2100 * 1024)),
    )
    .unwrap();

    let repo_str = repo.to_string_lossy().to_string();

    let json_out = run_sentrux(&["debt", "--format", "json", &repo_str], &[]);
    assert!(
        json_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("valid JSON");
    assert_eq!(json["coverage"]["files_found"], 3);
    assert_eq!(json["coverage"]["files_parsed"], 1);
    assert_eq!(json["coverage"]["files_skipped"], 2);
    assert_eq!(
        json["coverage"]["skipped_large_files"],
        serde_json::json!(["src/huge_file.ts", "src/large_parse.ts"])
    );

    let text_out = run_sentrux(&["debt", &repo_str], &[]);
    assert!(text_out.status.success());
    let stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(stdout.contains("2 skipped (size limit)"), "{stdout}");
    assert!(stdout.contains("src/huge_file.ts"), "{stdout}");
    assert!(stdout.contains("src/large_parse.ts"), "{stdout}");

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn plugin_sync_reports_write_error_and_exits_nonzero() {
    let base = unique_dir("sync_write_err");

    // Case 1: SENTRUX_PLUGINS_DIR points to a regular file (create_dir_all fails even as root).
    let file_blocker = base.join("not_a_dir");
    fs::write(&file_blocker, "blocked").unwrap();
    let blocker_str = file_blocker.to_string_lossy().to_string();
    let out1 = run_sentrux(
        &["plugin", "sync"],
        &[("SENTRUX_PLUGINS_DIR", blocker_str.as_str())],
    );
    assert!(
        !out1.status.success(),
        "plugin sync must exit non-zero when plugins dir cannot be created; stdout={}",
        String::from_utf8_lossy(&out1.stdout)
    );
    let err1 = String::from_utf8_lossy(&out1.stderr);
    assert!(err1.contains("failed to sync"), "stderr={err1}");
    assert!(err1.contains(&blocker_str), "stderr={err1}");

    // Case 2: target `plugin.toml` path is a directory (fs::write fails with EISDIR even as root).
    let dir_blocker = base.join("plugins_with_file_conflict");
    let toml_as_dir = dir_blocker.join("typescript/plugin.toml");
    fs::create_dir_all(&toml_as_dir).unwrap();
    let dir_str = dir_blocker.to_string_lossy().to_string();
    let out2 = run_sentrux(
        &["plugin", "sync"],
        &[("SENTRUX_PLUGINS_DIR", dir_str.as_str())],
    );
    assert!(
        !out2.status.success(),
        "plugin sync must exit non-zero when writing plugin.toml fails; stdout={}",
        String::from_utf8_lossy(&out2.stdout)
    );
    let err2 = String::from_utf8_lossy(&out2.stderr);
    assert!(err2.contains("Failed to write"), "stderr={err2}");
    assert!(err2.contains("plugin.toml"), "stderr={err2}");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn startup_plugin_sync_continues_after_write_error_while_explicit_sync_collects_all_errors() {
    let base = unique_dir("sync_continue_vs_explicit");

    // 1. Startup sync: block the first embedded plugin (`bash`) with a conflicting directory.
    //    Startup command must still succeed and still sync later plugins (e.g. `typescript`).
    let startup_plugins = base.join("startup_plugins");
    fs::create_dir_all(startup_plugins.join("bash/plugin.toml")).unwrap();
    let startup_str = startup_plugins.to_string_lossy().to_string();

    let list_out = run_sentrux(
        &["plugin", "list"],
        &[("SENTRUX_PLUGINS_DIR", startup_str.as_str())],
    );
    assert!(
        list_out.status.success(),
        "startup sync must not fail command on a single plugin write error: stderr={}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    assert!(
        startup_plugins.join("typescript/plugin.toml").is_file(),
        "startup sync must continue syncing subsequent plugins after a write error"
    );

    // 2. Explicit `plugin sync`: block two plugins (`bash` and `rust`).
    //    It must collect BOTH errors, report them, still sync other plugins, and exit non-zero.
    let explicit_plugins = base.join("explicit_plugins");
    fs::create_dir_all(explicit_plugins.join("bash/plugin.toml")).unwrap();
    fs::create_dir_all(explicit_plugins.join("rust/plugin.toml")).unwrap();
    let explicit_str = explicit_plugins.to_string_lossy().to_string();

    let sync_out = run_sentrux(
        &["plugin", "sync"],
        &[("SENTRUX_PLUGINS_DIR", explicit_str.as_str())],
    );
    assert!(
        !sync_out.status.success(),
        "explicit plugin sync must exit non-zero when write errors occur"
    );
    let stderr = String::from_utf8_lossy(&sync_out.stderr);
    assert!(stderr.contains("bash"), "stderr must report bash error: {stderr}");
    assert!(stderr.contains("rust"), "stderr must report rust error: {stderr}");
    assert!(
        explicit_plugins.join("typescript/plugin.toml").is_file(),
        "explicit plugin sync should still write unaffected plugins while collecting errors"
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn missing_tsx_grammar_reports_clear_error_even_with_ts_and_js_grammars_loaded() {
    let base = unique_dir("missing_tsx_grammar");
    let repo = base.join("repo");
    let plugins = base.join("plugins");
    fs::create_dir_all(repo.join(".sentrux")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&plugins).unwrap();

    // Copy only typescript and javascript grammars (NOT tsx) from the active plugin directory.
    let source_plugins = sentrux_core::analysis::plugin::plugins_dir()
        .expect("plugins_dir must resolve");
    let grammar_file = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();
    for lang in ["typescript", "javascript"] {
        let src_so = source_plugins.join(lang).join("grammars").join(grammar_file);
        assert!(src_so.is_file(), "expected test host grammar at {}", src_so.display());
        let dst_dir = plugins.join(lang).join("grammars");
        fs::create_dir_all(&dst_dir).unwrap();
        fs::copy(&src_so, dst_dir.join(grammar_file)).unwrap();
    }

    fs::write(repo.join(".sentrux/rules.toml"), "[constraints]\nmax_cycles = 0\n").unwrap();
    fs::write(
        repo.join("src/App.tsx"),
        "export default function App() { return <main>Hello</main>; }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/Widget.jsx"),
        "export function Widget() { return <div />; }\n",
    )
    .unwrap();

    let plugins_str = plugins.to_string_lossy().to_string();
    let repo_str = repo.to_string_lossy().to_string();

    for args in [
        vec!["check", repo_str.as_str()],
        vec!["debt", "--format", "json", repo_str.as_str()],
    ] {
        let out = run_sentrux(&args, &[("SENTRUX_PLUGINS_DIR", plugins_str.as_str())]);
        assert!(
            !out.status.success(),
            "command {:?} must fail closed when tsx grammar is missing; stdout={}",
            args,
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("missing grammar"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains("tsx"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains("2 files"), "{:?} stderr: {stderr}", args);
        assert!(stderr.contains(&plugins_str), "{:?} stderr: {stderr}", args);
    }

    // With tsx grammar loaded (default test HOME), scanning succeeds and finds components + imports.
    fs::write(
        repo.join("src/helper.ts"),
        "export function label() { return 'ok'; }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/App.tsx"),
        "import { label } from './helper';\nexport default function App() { return <main>{label()}</main>; }\n",
    )
    .unwrap();

    let detail = run_sentrux(&["file-detail", "--format", "json", &repo_str, "src/App.tsx"], &[]);
    assert!(
        detail.status.success(),
        "file-detail on App.tsx failed: stderr={}",
        String::from_utf8_lossy(&detail.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&detail.stdout).unwrap();
    assert_eq!(parsed["language"], "tsx");
    assert_eq!(parsed["functions"][0]["name"], "App");
    assert_eq!(parsed["imports"][0], "src/helper.ts");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn vue_sfc_imports_complexity_and_boundaries_work_end_to_end() {
    let repo = unique_dir("vue_sfc_e2e");
    fs::create_dir_all(repo.join(".sentrux")).unwrap();
    fs::create_dir_all(repo.join("src/pages")).unwrap();
    fs::create_dir_all(repo.join("src/lib")).unwrap();
    fs::create_dir_all(repo.join("src/forbidden")).unwrap();

    fs::write(
        repo.join("tsconfig.json"),
        r#"{
  "compilerOptions": {
    "baseUrl": ".",
    "paths": { "@/*": ["src/*"] }
  }
}
"#,
    )
    .unwrap();
    fs::write(
        repo.join(".sentrux/rules.toml"),
        r#"[constraints]
max_cycles = 0

[[boundaries]]
from = "src/pages/**"
to = "src/forbidden/**"
reason = "pages must not import forbidden layer"
"#,
    )
    .unwrap();
    fs::write(
        repo.join("src/lib/helper.ts"),
        "export function format(v: number) { return String(v); }\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/forbidden/secret.ts"),
        "export type Secret = { token: string };\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/pages/Child.vue"),
        "<template><span /></template>\n<script setup lang=\"ts\">\nfunction ping() { return 1; }\n</script>\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/pages/Demo.vue"),
        r#"<template>
  <div><Child /></div>
</template>

<script setup lang="ts">
import Child from './Child.vue';
import { format } from '@/lib/helper';
import type { Secret } from '@/forbidden/secret';

function renderValue(v: number | null, s: Secret | null) {
  const n = v ?? 0;
  return s ? format(n) : format(0);
}
</script>

<style scoped>
div { display: block; }
</style>
"#,
    )
    .unwrap();

    let repo_str = repo.to_string_lossy().to_string();

    let detail = run_sentrux(
        &["file-detail", "--format", "json", &repo_str, "src/pages/Demo.vue"],
        &[],
    );
    assert!(
        detail.status.success(),
        "file-detail on Demo.vue failed: stderr={}",
        String::from_utf8_lossy(&detail.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&detail.stdout).unwrap();
    assert_eq!(parsed["language"], "vue");
    assert_eq!(parsed["functions"][0]["name"], "renderValue");
    // 1 base + 1 (`??`) + 1 (`?:`) = 3
    assert_eq!(parsed["functions"][0]["cyclomatic_complexity"], 3);
    let imports: Vec<&str> = parsed["imports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(imports.contains(&"src/pages/Child.vue"), "imports: {imports:?}");
    assert!(imports.contains(&"src/lib/helper.ts"), "imports: {imports:?}");
    assert!(imports.contains(&"src/forbidden/secret.ts"), "imports: {imports:?}");

    // Boundary check must catch the type-only import from Demo.vue -> forbidden/secret.ts
    let check = run_sentrux(&["check", "--format", "json", &repo_str], &[]);
    assert!(!check.status.success(), "boundary violation in Demo.vue must fail check");
    let check_json: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(check_json["passed"], false);
    assert!(
        check_json["violations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["rule"] == "boundary" && v["message"].as_str().unwrap().contains("Demo.vue")),
        "expected boundary violation from Demo.vue: {check_json}"
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn install_tsx_grammar_script_is_wired_in_ci_and_noop_when_pinned() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let script_path = workspace_root.join("scripts/install-tsx-grammar.sh");
    assert!(script_path.is_file(), "missing {}", script_path.display());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&script_path).unwrap().permissions().mode();
        assert!(mode & 0o111 != 0, "install-tsx-grammar.sh must be executable");
    }

    let script_src = fs::read_to_string(&script_path).unwrap();
    let pin = script_src
        .lines()
        .find_map(|l| l.trim().strip_prefix("PIN_COMMIT=\""))
        .and_then(|rest| rest.split('"').next())
        .expect("PIN_COMMIT must be set in scripts/install-tsx-grammar.sh");
    assert_eq!(pin.len(), 40, "PIN_COMMIT should be a full 40-char git SHA: {pin}");

    // Verify ci.yml invokes the script inside "Install language grammars".
    let ci_yml = fs::read_to_string(workspace_root.join(".github/workflows/ci.yml")).unwrap();
    let install_idx = ci_yml
        .find("Install language grammars")
        .expect("ci.yml missing Install language grammars step");
    let after_install = &ci_yml[install_idx..];
    let next_step = after_install[1..]
        .find("\n      - name:")
        .map(|i| i + 1)
        .unwrap_or(after_install.len());
    let install_step = &after_install[..next_step];
    assert!(
        install_step.contains("scripts/install-tsx-grammar.sh"),
        "Install language grammars step must call scripts/install-tsx-grammar.sh:\n{install_step}"
    );

    // Prepare a fake PATH where git and cc fail immediately if invoked.
    let fake_bin = unique_dir("tsx_script_fake_bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for tool in ["git", "cc"] {
            let p = fake_bin.join(tool);
            fs::write(&p, "#!/bin/sh\necho unexpected call to tool >&2\nexit 99\n").unwrap();
            let mut perms = fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&p, perms).unwrap();
        }
    }
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let poisoned_path = format!("{}:{}", fake_bin.display(), orig_path);
    let grammar_file = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();

    // 1. Honours SENTRUX_PLUGINS_DIR and does nothing when grammar + pin match.
    let custom_plugins = unique_dir("tsx_script_plugins");
    let grammars_dir = custom_plugins.join("tsx/grammars");
    fs::create_dir_all(&grammars_dir).unwrap();
    let sentinel = b"pinned-sentinel-payload";
    fs::write(grammars_dir.join(grammar_file), sentinel).unwrap();
    fs::write(grammars_dir.join(format!("{grammar_file}.pin")), format!("{pin}\n")).unwrap();

    let out = Command::new(&script_path)
        .env("SENTRUX_PLUGINS_DIR", &custom_plugins)
        .env("PATH", &poisoned_path)
        .output()
        .expect("failed to execute install-tsx-grammar.sh");
    assert!(
        out.status.success(),
        "expected no-op success with SENTRUX_PLUGINS_DIR: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(grammars_dir.join(grammar_file)).unwrap(), sentinel);

    // 2. Falls back to $HOME/.sentrux/plugins when SENTRUX_PLUGINS_DIR is unset.
    let fake_home = unique_dir("tsx_script_home");
    let home_grammars = fake_home.join(".sentrux/plugins/tsx/grammars");
    fs::create_dir_all(&home_grammars).unwrap();
    fs::write(home_grammars.join(grammar_file), sentinel).unwrap();
    fs::write(home_grammars.join(format!("{grammar_file}.pin")), format!("{pin}\n")).unwrap();

    let out_home = Command::new(&script_path)
        .env_remove("SENTRUX_PLUGINS_DIR")
        .env("HOME", &fake_home)
        .env("PATH", &poisoned_path)
        .output()
        .expect("failed to execute install-tsx-grammar.sh with HOME");
    assert!(
        out_home.status.success(),
        "expected no-op success with HOME fallback: stderr={}",
        String::from_utf8_lossy(&out_home.stderr)
    );
    assert_eq!(fs::read(home_grammars.join(grammar_file)).unwrap(), sentinel);

    let _ = fs::remove_dir_all(&fake_bin);
    let _ = fs::remove_dir_all(&custom_plugins);
    let _ = fs::remove_dir_all(&fake_home);
}
