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
    if !sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript") {
        return;
    }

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
    if !sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript") {
        return;
    }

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
    if !sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript") {
        return;
    }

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
    let Some(real_plugins) = sentrux_core::analysis::plugin::plugins_dir() else {
        return;
    };
    let rust_plugin_src = real_plugins.join("rust");
    let grammar_file = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();
    if !rust_plugin_src.join("grammars").join(grammar_file).is_file() {
        return;
    }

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
    if !sentrux_core::analysis::lang_registry::is_grammar_loaded("typescript") {
        return;
    }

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
