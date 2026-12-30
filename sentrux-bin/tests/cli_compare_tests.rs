use serde_json::Value;
use std::fs;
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
            "sentrux-compare-cli-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn remove(&self, rel: &str) {
        let path = self.dir.join(rel);
        if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }

    fn git(&self, args: &[&str]) -> Output {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "Test Author")
            .env("GIT_COMMITTER_EMAIL", "author@example.com")
            .output()
            .expect("git command should run");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn init_git(&self) {
        self.git(&["init", "-b", "main"]);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", "initial"]);
    }

    fn commit_all(&self, msg: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", msg]);
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn sentrux_bin() -> PathBuf {
    std::env::var_os("SENTRUX_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_sentrux")))
}

fn run_sentrux(args: &[&str], cwd: Option<&Path>, env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(sentrux_bin());
    cmd.args(args)
        .env("SENTRUX_SKIP_GRAMMAR_DOWNLOAD", "1")
        .stdin(Stdio::null());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to execute sentrux")
}

/// Generate a TypeScript function with exact cyclomatic complexity `branches + 1`.
fn ts_complex_func(name: &str, branches: usize) -> String {
    let mut out = format!("export function {name}(x: number): number {{\n  let total = 0;\n");
    for i in 0..branches {
        out.push_str(&format!("  if (x === {i}) {{ total += {i}; }}\n"));
    }
    out.push_str("  return total;\n}\n");
    out
}

/// Generate a TypeScript class with a private method whose body matches
/// `ts_complex_func(name, branches)`.
fn ts_private_complex_method(class_name: &str, name: &str, branches: usize) -> String {
    let mut out = format!(
        "export class {class_name} {{\n  #{name}(x: number): number {{\n    let total = 0;\n"
    );
    for i in 0..branches {
        out.push_str(&format!(
            "    if (x === {i}) {{ total += {i}; }}\n"
        ));
    }
    out.push_str("    return total;\n  }\n}\n");
    out
}

/// Generate a TypeScript function with high cognitive complexity via nested `if` blocks.
fn ts_nested_cog_func(name: &str) -> String {
    // 5 nested ifs -> cog = 1 + 2 + 3 + 4 + 5 = 15, plus 2 more nested -> cog > 15,
    // while CC is only 8 (well below cc_high = 15!).
    format!(
        r#"export function {name}(a: number, b: number, c: number, d: number, e: number, f: number): number {{
  let r = 0;
  if (a > 0) {{
    if (b > 0) {{
      if (c > 0) {{
        if (d > 0) {{
          if (e > 0) {{
            if (f > 0) {{
              r = 1;
            }}
          }}
        }}
      }}
    }}
  }}
  return r;
}}
"#
    )
}

fn write_fanout_deps(repo: &TempRepo, count: usize) -> String {
    let mut imports = String::new();
    for i in 0..count {
        repo.write(
            &format!("src/deps/d{i}.ts"),
            &format!("export const d{i} = {i};\n"),
        );
        imports.push_str(&format!("import {{ d{i} }} from './deps/d{i}';\n"));
    }
    imports
}

// ---------------------------------------------------------------------------
// 1. Cognitive complexity in `debt` and `rules.toml` (`max_cog`)
// ---------------------------------------------------------------------------

#[test]
fn debt_shows_cognitive_complexity_and_rules_enforce_max_cog_global_and_per_lang() {
    let repo = TempRepo::new("cog-complexity");
    // TS function has cog = 21 (6 nested ifs: 1+2+3+4+5+6=21), CC = 7 (below 15).
    repo.write("src/nested.ts", &ts_nested_cog_func("deepTs"));
    // Python function has cog = 10 (4 nested ifs: 1+2+3+4=10).
    repo.write(
        "src/nested.py",
        r#"def deep_py(a, b, c, d):
    if a:
        if b:
            if c:
                if d:
                    return 1
    return 0
"#,
    );
    repo.write(
        ".sentrux/rules.toml",
        r#"
[constraints]
max_cog = 12

[language.python.constraints]
max_cog = 8
"#,
    );
    repo.init_git();

    let path = repo.path().to_str().unwrap();

    // `debt` text output shows `Cog fns:` and cognitive complexity section.
    let debt_text = run_sentrux(&["debt", path], None, &[]);
    assert_eq!(debt_text.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&debt_text.stdout);
    assert!(stdout.contains("Cog fns:"), "debt text missing Cog fns header:\n{stdout}");
    assert!(
        stdout.contains("Functions by cognitive complexity"),
        "debt text missing cognitive section:\n{stdout}"
    );
    assert!(
        stdout.contains("src/nested.ts::deepTs (cog="),
        "debt text missing deepTs cog entry:\n{stdout}"
    );

    // `debt --format json` shows cog_complex_function_count and cog_complex_function findings.
    let debt_json_out = run_sentrux(&["debt", path, "--format", "json"], None, &[]);
    assert_eq!(debt_json_out.status.code(), Some(0));
    let debt_json: Value = serde_json::from_slice(&debt_json_out.stdout).unwrap();
    assert_eq!(debt_json["summary"]["cog_complex_function_count"], 1);
    assert!(debt_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == "cog_complex_function" && f["qualified_symbol"] == "deepTs"));

    // `check --format json` enforces both global max_cog and language.python.max_cog.
    let check_out = run_sentrux(&["check", path, "--format", "json"], None, &[]);
    assert_eq!(check_out.status.code(), Some(1));
    let check_json: Value = serde_json::from_slice(&check_out.stdout).unwrap();
    let rules: Vec<&str> = check_json["violations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["rule"].as_str().unwrap())
        .collect();
    assert!(rules.contains(&"max_cog"), "expected global max_cog violation: {rules:?}");
    assert!(
        rules.contains(&"language.python.max_cog"),
        "expected python max_cog violation: {rules:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Composite god files, entry points, and `[roles] composition_roots`
// ---------------------------------------------------------------------------

fn build_god_files_fixture(label: &str) -> TempRepo {
    let repo = TempRepo::new(label);
    let imports = write_fanout_deps(&repo, 18);
    let sum_expr = (0..18).map(|i| format!("d{i}")).collect::<Vec<_>>().join(" + ");

    // 1. Small & simple file with fan-out 18 (<= 300 lines, CC <= 15) -> NOT a god file.
    repo.write(
        "src/small_wire.ts",
        &format!("{imports}export const total = {sum_expr};\n"),
    );

    // 2. Large file (> 300 lines) with fan-out 18 -> IS a god file.
    let padding = "// filler line\n".repeat(310);
    repo.write(
        "src/large_hub.ts",
        &format!("{imports}{padding}export const largeTotal = {sum_expr};\n"),
    );

    // 3. Entry points: App.tsx, main.tsx, and package src/index.ts (all > 300 lines, fan-out 18) -> NOT god files.
    let nested_imports = (0..18)
        .map(|i| format!("import {{ d{i} }} from '../../src/deps/d{i}';\n"))
        .collect::<String>();
    let pkg_imports = (0..18)
        .map(|i| format!("import {{ d{i} }} from '../../../src/deps/d{i}';\n"))
        .collect::<String>();
    repo.write(
        "web/src/App.tsx",
        &format!("{nested_imports}{padding}export const App = () => {sum_expr};\n"),
    );
    repo.write(
        "web/src/main.tsx",
        &format!("{nested_imports}{padding}export const boot = () => {sum_expr};\n"),
    );
    repo.write("packages/core/package.json", r#"{"name":"@demo/core"}"#);
    repo.write(
        "packages/core/src/index.ts",
        &format!("{pkg_imports}{padding}export const coreTotal = {sum_expr};\n"),
    );

    // 4. Composition root (> 300 lines, fan-out 18) -> exempted from god-file rule ONLY,
    //    its boundary violation MUST still be reported.
    repo.write(
        "src/wire/bootstrap.ts",
        &format!(
            "{}import {{ d0 }} from '../deps/d0';\n{padding}export const wireTotal = d0 + {};\n",
            (1..18)
                .map(|i| format!("import {{ d{i} }} from '../deps/d{i}';\n"))
                .collect::<String>(),
            (1..18)
                .map(|i| format!("d{i}"))
                .collect::<Vec<_>>()
                .join(" + ")
        ),
    );

    repo.write(
        ".sentrux/rules.toml",
        r#"
[constraints]
no_god_files = true

[roles]
composition_roots = ["src/wire/**"]

[[boundaries]]
from = "src/wire/**"
to = "src/deps/d0.ts"
reason = "wire must not depend directly on d0"
"#,
    );
    repo.init_git();
    repo
}

#[test]
fn composite_god_file_entry_points_and_composition_roots() {
    let repo = build_god_files_fixture("god-files");
    let path = repo.path().to_str().unwrap();

    // Verify debt JSON sees ONLY src/large_hub.ts as a god file.
    let debt_out = run_sentrux(&["debt", path, "--format", "json"], None, &[]);
    assert_eq!(debt_out.status.code(), Some(0));
    let debt_json: Value = serde_json::from_slice(&debt_out.stdout).unwrap();
    let god_files: Vec<&str> = debt_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "god_file")
        .map(|f| f["file"].as_str().unwrap())
        .collect();
    assert_eq!(
        god_files,
        vec!["src/large_hub.ts"],
        "only src/large_hub.ts should be a god file; got {god_files:?}"
    );

    // Verify `check --format json` flags boundary on composition root while exempting it from no_god_files.
    let check_out = run_sentrux(&["check", path, "--format", "json"], None, &[]);
    assert_eq!(check_out.status.code(), Some(1));
    let check_json: Value = serde_json::from_slice(&check_out.stdout).unwrap();
    let violations = check_json["violations"].as_array().unwrap();

    let god_v = violations.iter().find(|v| v["rule"] == "no_god_files").unwrap();
    let god_v_files: Vec<&str> = god_v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert_eq!(god_v_files.len(), 1);
    assert!(god_v_files[0].starts_with("src/large_hub.ts"));

    let boundary_v = violations.iter().find(|v| v["rule"] == "boundary").unwrap();
    assert_eq!(
        boundary_v["files"],
        serde_json::json!(["src/wire/bootstrap.ts", "src/deps/d0.ts"])
    );
}

// ---------------------------------------------------------------------------
// 3. `sentrux compare-reports`: pure report diff, validation, renames, failures
// ---------------------------------------------------------------------------

fn build_compare_reports_pair() -> (TempRepo, PathBuf, PathBuf, PathBuf, Vec<u8>) {
    let base_repo = TempRepo::new("cr-base");
    base_repo.write("src/old_name.ts", &ts_complex_func("heavy", 18));
    base_repo.write("src/a.ts", "import { b } from './b';\nexport const a = () => b();\n");
    base_repo.write("src/b.ts", "import { c } from './c';\nexport const b = () => c();\n");
    base_repo.write("src/c.ts", "import { a } from './a';\nexport const c = () => a();\n");
    base_repo.init_git();

    let head_repo = TempRepo::new("cr-head");
    head_repo.write("src/new_name.ts", &ts_complex_func("heavy", 18));
    head_repo.write(
        "src/a.ts",
        "import { b } from './b';\nimport { c } from './c';\nexport const a = () => b() + c();\n",
    );
    head_repo.write("src/b.ts", "import { c } from './c';\nexport const b = () => c();\n");
    head_repo.write("src/c.ts", "import { a } from './a';\nexport const c = () => a();\n");
    head_repo.init_git();

    let base_json_out = run_sentrux(
        &["debt", base_repo.path().to_str().unwrap(), "--format", "json"],
        None,
        &[],
    );
    let head_json_out = run_sentrux(
        &["debt", head_repo.path().to_str().unwrap(), "--format", "json"],
        None,
        &[],
    );
    assert_eq!(base_json_out.status.code(), Some(0));
    assert_eq!(head_json_out.status.code(), Some(0));

    let scratch = TempRepo::new("cr-files");
    let base_file = scratch.path().join("base.json");
    let head_file = scratch.path().join("head.json");
    let renames_file = scratch.path().join("renames.txt");
    fs::write(&base_file, &base_json_out.stdout).unwrap();
    fs::write(&head_file, &head_json_out.stdout).unwrap();
    fs::write(&renames_file, "R100\tsrc/old_name.ts\tsrc/new_name.ts\n").unwrap();
    (scratch, base_file, head_file, renames_file, head_json_out.stdout)
}

#[test]
fn compare_reports_handles_renames_and_reports_intra_cycle_edge_without_failing() {
    let (_scratch, base_file, head_file, renames_file, _head_raw) = build_compare_reports_pair();

    // New edge a -> c between files already in the same 3-file cycle group is reported
    // without failing, and the renamed complex function passes as unchanged.
    let cmp_out = run_sentrux(
        &[
            "compare-reports",
            base_file.to_str().unwrap(),
            head_file.to_str().unwrap(),
            "--renames",
            renames_file.to_str().unwrap(),
            "--format",
            "json",
        ],
        None,
        &[],
    );
    assert_eq!(cmp_out.status.code(), Some(0));
    let cmp_json: Value = serde_json::from_slice(&cmp_out.stdout).unwrap();
    assert_eq!(cmp_json["passed"], true);
    assert_eq!(cmp_json["failure_count"], 0);
    let cyc = cmp_json["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["kind"] == "cycle")
        .unwrap();
    assert_eq!(cyc["status"], "worse");
    assert_eq!(cyc["failing"], false);
    assert_eq!(
        cyc["new_cycle_edges"],
        serde_json::json!([{"from": "src/a.ts", "to": "src/c.ts"}])
    );
}

#[test]
fn compare_reports_skips_plugin_sync_and_writes_nothing() {
    let (_scratch, base_file, head_file, renames_file, _head_raw) = build_compare_reports_pair();
    let empty_home = TempRepo::new("cr-readonly-home");
    let home_str = empty_home.path().to_str().unwrap();

    let cmp_out = run_sentrux(
        &[
            "compare-reports",
            base_file.to_str().unwrap(),
            head_file.to_str().unwrap(),
            "--renames",
            renames_file.to_str().unwrap(),
        ],
        None,
        &[("HOME", home_str)],
    );
    assert_eq!(cmp_out.status.code(), Some(0));
    assert!(
        !empty_home.path().join(".sentrux").exists(),
        "compare-reports must not run implicit plugin sync or write ~/.sentrux"
    );
}

#[test]
fn compare_reports_refuses_mismatched_metadata_with_exit_code_2() {
    let (scratch, base_file, _head_file, _renames_file, head_raw) = build_compare_reports_pair();

    let cases: [(&str, &str, Value, &str); 3] = [
        (
            "bad_commit.json",
            "analyzer_commit",
            Value::String("different-sha".into()),
            "analyzer commits",
        ),
        ("bad_schema.json", "schema_version", Value::from(99), "schema"),
        (
            "bad_excludes.json",
            "excludes",
            serde_json::json!(["vendor/"]),
            "exclude lists",
        ),
    ];

    for (filename, field, value, expected_err) in cases {
        let mut mutated: Value = serde_json::from_slice(&head_raw).unwrap();
        mutated[field] = value;
        let path = scratch.path().join(filename);
        fs::write(&path, serde_json::to_vec(&mutated).unwrap()).unwrap();

        let out = run_sentrux(
            &[
                "compare-reports",
                base_file.to_str().unwrap(),
                path.to_str().unwrap(),
            ],
            None,
            &[],
        );
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {field}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "expected `{expected_err}` in stderr for {field}: {stderr}"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. `sentrux compare`: working tree (untracked), `<refA>..<refB>`, head rules/excludes,
//    non-mutation of git state, temp cleanup on error, and generated tsconfig fallback
// ---------------------------------------------------------------------------

#[test]
fn compare_working_tree_includes_untracked_and_preserves_checkout_index_and_branches() {
    let repo = TempRepo::new("git-wt");
    repo.write("src/ok.ts", "export const ok = 1;\n");
    repo.write(
        ".sentrux/rules.toml",
        "[constraints]\nmax_cycles = 0\n\n[[boundaries]]\nfrom = \"src/ui/**\"\nto = \"src/db/**\"\nreason = \"ui cannot import db\"\n",
    );
    repo.write("src/db/store.ts", "export const store = 1;\n");
    repo.init_git();

    // Create a feature branch, modify a tracked file, stage a file, and add an untracked complex file.
    repo.git(&["checkout", "-b", "feat"]);
    repo.write("src/staged.ts", "export const staged = 1;\n");
    repo.git(&["add", "src/staged.ts"]);
    repo.write("src/ok.ts", "export const ok = 2;\n");
    repo.write("src/untracked_complex.ts", &ts_complex_func("newBad", 18));

    let status_before = repo.git(&["status", "--porcelain"]).stdout;
    let head_before = repo.git(&["rev-parse", "HEAD"]).stdout;
    let branch_before = repo.git(&["symbolic-ref", "HEAD"]).stdout;
    let index_before = fs::read(repo.path().join(".git/index")).unwrap();

    // Isolated TMPDIR so we can verify zero leaked temporary directories.
    let tmp_holder = TempRepo::new("wt-tmpdir");
    let tmp_env = [("TMPDIR", tmp_holder.path().to_str().unwrap())];

    let out = run_sentrux(&["compare", "--base", "main", "--format", "json"], Some(repo.path()), &tmp_env);
    assert_eq!(out.status.code(), Some(1), "untracked complex function must fail compare");
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["passed"], false);
    assert_eq!(parsed["failures"][0]["file"], "src/untracked_complex.ts");
    assert_eq!(parsed["failures"][0]["status"], "introduced");

    // Verify git checkout, index, branches, and working tree are completely untouched.
    assert_eq!(repo.git(&["status", "--porcelain"]).stdout, status_before);
    assert_eq!(repo.git(&["rev-parse", "HEAD"]).stdout, head_before);
    assert_eq!(repo.git(&["symbolic-ref", "HEAD"]).stdout, branch_before);
    assert_eq!(fs::read(repo.path().join(".git/index")).unwrap(), index_before);

    // Verify temporary directory was cleaned up completely.
    assert_eq!(
        fs::read_dir(tmp_holder.path()).unwrap().count(),
        0,
        "temp directory must be empty after compare"
    );
}

#[test]
fn compare_range_and_head_rules_excludes_and_temp_cleanup_on_error() {
    let repo = TempRepo::new("git-range-rules");
    // Base has a pre-existing boundary violation AND a complex function in excluded_dir.
    repo.write("src/db/store.ts", "export const store = 1;\n");
    repo.write(
        "src/ui/legacy.ts",
        "import { store } from '../db/store';\nexport const x = store;\n",
    );
    repo.write("generated/heavy.ts", &ts_complex_func("genFn", 20));
    repo.init_git();

    // Head adds rules.toml (which base ALSO violates on legacy.ts -> unchanged, NOT a failure!),
    // adds `.sentrux/exclude` for `generated/**`, and makes a clean code edit.
    repo.write(
        ".sentrux/rules.toml",
        "[[boundaries]]\nfrom = \"src/ui/**\"\nto = \"src/db/**\"\nreason = \"no ui->db\"\n",
    );
    repo.write(".sentrux/exclude", "generated/**\n");
    repo.write("src/clean.ts", "export const clean = 1;\n");
    repo.commit_all("head with rules and exclude");

    // Make working tree dirty with a failing file to prove `HEAD~1..HEAD` ignores working tree!
    repo.write("src/dirty_fail.ts", &ts_complex_func("dirtyFail", 20));

    let tmp_holder = TempRepo::new("range-tmpdir");
    let tmp_env = [("TMPDIR", tmp_holder.path().to_str().unwrap())];

    let out = run_sentrux(
        &["compare", "HEAD~1..HEAD", "--format", "json"],
        Some(repo.path()),
        &tmp_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "HEAD~1..HEAD must pass using head's rules & excludes on both sides and ignoring dirty worktree: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["passed"], true);
    assert_eq!(parsed["excludes"], serde_json::json!(["generated/"]));
    // Legacy boundary violation exists in both sides under head's rules -> unchanged!
    assert!(parsed["findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == "rule_violation"
            && f["status"] == "unchanged"
            && f["file"] == "src/ui/legacy.ts"));
    assert_eq!(fs::read_dir(tmp_holder.path()).unwrap().count(), 0);

    // Now break `.sentrux/rules.toml` in a new commit and assert exit 2 + temp dir cleanup after error!
    repo.remove("src/dirty_fail.ts");
    repo.write(".sentrux/rules.toml", "[constraints]\nunknown_bad_key = 1\n");
    repo.commit_all("broken rules");
    let err_out = run_sentrux(
        &["compare", "HEAD~1..HEAD"],
        Some(repo.path()),
        &tmp_env,
    );
    assert_eq!(err_out.status.code(), Some(2), "invalid rules.toml must exit 2");
    assert!(
        String::from_utf8_lossy(&err_out.stderr).contains("unknown_bad_key"),
        "stderr: {}",
        String::from_utf8_lossy(&err_out.stderr)
    );
    assert_eq!(
        fs::read_dir(tmp_holder.path()).unwrap().count(),
        0,
        "temp directory must be cleaned up even after an error"
    );
}

#[test]
fn compare_detects_committed_staged_and_unstaged_git_renames() {
    let repo = TempRepo::new("git-renames");
    repo.write("src/orig.ts", &ts_complex_func("complexTask", 18));
    repo.init_git();

    // 1. Unstaged plain `mv` in working tree -> git2 detects rename via untracked content.
    fs::rename(
        repo.path().join("src/orig.ts"),
        repo.path().join("src/moved_unstaged.ts"),
    )
    .unwrap();
    let unstaged = run_sentrux(&["compare", "--base", "main"], Some(repo.path()), &[]);
    assert_eq!(
        unstaged.status.code(),
        Some(0),
        "unstaged rename must pass:\n{}",
        String::from_utf8_lossy(&unstaged.stdout)
    );

    // 2. Staged rename (`git add -A`) -> passes.
    repo.git(&["add", "-A"]);
    let staged = run_sentrux(&["compare", "--base", "main"], Some(repo.path()), &[]);
    assert_eq!(
        staged.status.code(),
        Some(0),
        "staged rename must pass:\n{}",
        String::from_utf8_lossy(&staged.stdout)
    );

    // 3. Committed rename (`main..HEAD`) -> passes.
    repo.git(&["commit", "-m", "rename file"]);
    let committed = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    assert_eq!(
        committed.status.code(),
        Some(0),
        "committed rename must pass:\n{}",
        String::from_utf8_lossy(&committed.stdout)
    );
}

#[test]
fn compare_copies_missing_generated_tsconfig_from_working_tree_and_reports_it() {
    let repo = TempRepo::new("git-tsconfig-fallback");
    repo.write(".gitignore", ".generated/\n");
    repo.write(
        "tsconfig.json",
        r#"{
  "extends": "./.generated/tsconfig.json"
}
"#,
    );
    repo.write("src/lib/helper.ts", "export const helper = () => 1;\n");
    repo.write(
        "src/app.ts",
        "import { helper } from '@lib/helper';\nexport const run = () => helper();\n",
    );
    repo.init_git();

    repo.write("src/extra.ts", "export const extra = 2;\n");
    repo.commit_all("add extra");

    // 1. Without generated tsconfig in working tree -> cannot compare (exit 2).
    let missing_out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    assert_eq!(
        missing_out.status.code(),
        Some(2),
        "missing generated tsconfig absent from working tree must exit 2"
    );
    assert!(
        String::from_utf8_lossy(&missing_out.stderr).contains(".generated/tsconfig.json"),
        "stderr should name missing tsconfig: {}",
        String::from_utf8_lossy(&missing_out.stderr)
    );

    // 2. Create gitignored generated tsconfig in the working tree -> compare copies it for
    //    both materialized commits, succeeds (exit 0), and announces it in text and JSON!
    repo.write(
        ".generated/tsconfig.json",
        r#"{
  "compilerOptions": {
    "baseUrl": "..",
    "paths": {
      "@lib/*": ["src/lib/*"]
    }
  }
}
"#,
    );

    let text_out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    assert_eq!(
        text_out.status.code(),
        Some(0),
        "compare should succeed with working tree tsconfig fallback:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&text_out.stdout),
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text_stdout = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text_stdout.contains(".generated/tsconfig.json") && text_stdout.contains("working tree"),
        "text output must announce copied tsconfig:\n{text_stdout}"
    );

    let json_out = run_sentrux(
        &["compare", "HEAD~1..HEAD", "--format", "json"],
        Some(repo.path()),
        &[],
    );
    assert_eq!(json_out.status.code(), Some(0));
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["passed"], true);
    let copied = parsed["working_tree_tsconfigs"].as_array().unwrap();
    assert_eq!(copied.len(), 2, "expected base and head copies: {copied:?}");
    assert!(copied
        .iter()
        .all(|item| item["path"] == ".generated/tsconfig.json"));
}

#[test]
fn compare_exit_code_2_on_bad_ref_or_non_git_dir() {
    let non_git = TempRepo::new("non-git");
    non_git.write("src/a.ts", "export const a = 1;\n");
    let out = run_sentrux(
        &["compare", "--base", "main", "-C", non_git.path().to_str().unwrap()],
        None,
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("git repository"),
        "expected git repository error message, got: {stderr}"
    );

    let repo = TempRepo::new("bad-ref");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.init_git();
    let out = run_sentrux(&["compare", "--base", "nonexistent-ref"], Some(repo.path()), &[]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("nonexistent-ref"),
        "expected bad ref error message, got: {stderr}"
    );
}

#[test]
fn compare_fails_on_merged_cycles() {
    // Merging two 2-cycles into one 4-cycle reduces cycle_count (2 -> 1),
    // yet MUST fail because new bridging edges were added inside the cycle group.
    let cyc = TempRepo::new("merge-cycles");
    cyc.write("src/a.ts", "import { b } from './b';\nexport const a = () => b();\n");
    cyc.write("src/b.ts", "import { a } from './a';\nexport const b = () => a();\n");
    cyc.write("src/c.ts", "import { d } from './d';\nexport const c = () => d();\n");
    cyc.write("src/d.ts", "import { c } from './c';\nexport const d = () => c();\n");
    cyc.init_git();

    cyc.write(
        "src/b.ts",
        "import { a } from './a';\nimport { c } from './c';\nexport const b = () => a() + c();\n",
    );
    cyc.write(
        "src/d.ts",
        "import { c } from './c';\nimport { a } from './a';\nexport const d = () => c() + a();\n",
    );
    cyc.commit_all("merge two cycles into one");

    let cyc_out = run_sentrux(
        &["compare", "--base", "HEAD~1", "HEAD", "--format", "json"],
        Some(cyc.path()),
        &[],
    );
    assert_eq!(cyc_out.status.code(), Some(1), "merging two cycles into one must fail");
    let cyc_json: Value = serde_json::from_slice(&cyc_out.stdout).unwrap();
    assert_eq!(cyc_json["base_summary"]["cycle_count"], 2);
    assert_eq!(cyc_json["head_summary"]["cycle_count"], 1);
    assert_eq!(cyc_json["failures"][0]["kind"], "cycle");
    assert_eq!(cyc_json["failures"][0]["status"], "worse");
}

#[test]
fn compare_fails_when_existing_cycle_group_gains_a_file() {
    let cyc = TempRepo::new("cycle-gains-file");
    cyc.write("src/a.ts", "import { b } from './b';\nexport const a = () => b();\n");
    cyc.write("src/b.ts", "import { a } from './a';\nexport const b = () => a();\n");
    cyc.write("src/c.ts", "export const c = () => 1;\n");
    cyc.init_git();

    cyc.write("src/b.ts", "import { c } from './c';\nexport const b = () => c();\n");
    cyc.write("src/c.ts", "import { a } from './a';\nexport const c = () => a();\n");
    cyc.commit_all("grow 2-file cycle to 3 files");

    let out = run_sentrux(
        &["compare", "HEAD~1..HEAD", "--format", "json"],
        Some(cyc.path()),
        &[],
    );
    assert_eq!(out.status.code(), Some(1), "existing cycle group gaining a file must fail");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["failures"][0]["kind"], "cycle");
    assert_eq!(json["failures"][0]["status"], "worse");
}

#[test]
fn compare_god_file_replacement_moves_at_same_fanout_and_fails_at_higher_fanout() {
    let gf = TempRepo::new("god-replacement");
    let imports18 = write_fanout_deps(&gf, 18);
    let old_padding = (0..310)
        .map(|i| format!("const oldAlphaItem{i} = {i} * 2;\n"))
        .collect::<String>();
    let new_padding = (0..310)
        .map(|i| format!("let freshBetaEntry{i} = 'entry-{i}';\n"))
        .collect::<String>();
    let sum18 = (0..18).map(|i| format!("d{i}")).collect::<Vec<_>>().join(" + ");
    gf.write("src/old_god.ts", &format!("{imports18}{old_padding}export const x = {sum18};\n"));
    gf.init_git();

    // 1. Replace fan-out=18 god file with distinct fan-out=18 god file -> passes as moved.
    gf.remove("src/old_god.ts");
    gf.write("src/new_god.ts", &format!("{imports18}{new_padding}export const y = {sum18};\n"));
    gf.commit_all("replace god file at same fan-out");

    let same_out = run_sentrux(
        &["compare", "HEAD~1..HEAD", "--format", "json"],
        Some(gf.path()),
        &[],
    );
    assert_eq!(same_out.status.code(), Some(0), "same fan-out god file move must pass");
    let same_json: Value = serde_json::from_slice(&same_out.stdout).unwrap();
    assert!(same_json["findings"].as_array().unwrap().iter().any(|f| {
        f["kind"] == "god_file"
            && f["status"] == "moved"
            && f["base_file"] == "src/old_god.ts"
            && f["file"] == "src/new_god.ts"
    }));

    // 2. Replace fan-out=18 god file with fan-out=19 god file -> fails as introduced.
    gf.write("src/deps/d18.ts", "export const d18 = 18;\n");
    let imports19 = format!("{imports18}import {{ d18 }} from './deps/d18';\n");
    gf.remove("src/new_god.ts");
    gf.write(
        "src/bigger_god.ts",
        &format!("{imports19}{old_padding}export const z = {sum18} + d18;\n"),
    );
    gf.commit_all("replace god file at higher fan-out");

    let higher_out = run_sentrux(
        &["compare", "HEAD~1..HEAD", "--format", "json"],
        Some(gf.path()),
        &[],
    );
    assert_eq!(higher_out.status.code(), Some(1), "higher fan-out god file must fail");
    let higher_json: Value = serde_json::from_slice(&higher_out.stdout).unwrap();
    assert_eq!(higher_json["failures"][0]["kind"], "god_file");
    assert_eq!(higher_json["failures"][0]["file"], "src/bigger_god.ts");
    assert_eq!(higher_json["failures"][0]["status"], "introduced");
}

#[cfg(unix)]
#[test]
fn compare_never_writes_tsconfig_through_symlinked_config_dir() {
    use std::os::unix::fs::symlink;

    let outside = TempRepo::new("ts-symlink-outside");
    let repo = TempRepo::new("ts-symlink-repo");
    repo.write(
        "tsconfig.json",
        r#"{"extends":"./cfg/generated.json"}"#,
    );
    repo.write("src/app.ts", "import { x } from '@lib/x';\nexport const y = x;\n");
    symlink(outside.path(), repo.path().join("cfg")).unwrap();
    repo.init_git();

    repo.write("src/extra.ts", "export const e = 1;\n");
    repo.commit_all("second commit");

    // Replace working-tree symlink with a real directory containing generated.json,
    // while committed trees still contain the symlink `cfg -> outside`!
    fs::remove_file(repo.path().join("cfg")).unwrap();
    repo.write(
        "cfg/generated.json",
        r#"{"compilerOptions":{"baseUrl":"..","paths":{"@lib/*":["src/*"]}}}"#,
    );

    let out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "must refuse writing through symlinked cfg dir and exit 2"
    );
    assert!(
        !outside.path().join("generated.json").exists(),
        "must never write copied tsconfig outside temp directory through symlink"
    );
}

#[test]
fn compare_boundary_rule_patterns_do_not_hide_error_behind_warning() {
    let repo = TempRepo::new("boundary-warn-err");
    repo.write("src/db/secret.ts", "export const secret = 1;\n");
    repo.write("src/ui/admin.ts", "export const admin = 1;\n");
    // Put error rule BEFORE warning rule with identical (empty) reason on overlapping globs.
    repo.write(
        ".sentrux/rules.toml",
        r#"
[[boundaries]]
from = "src/ui/admin.ts"
to = "src/db/secret.ts"
severity = "error"

[[boundaries]]
from = "src/ui/**"
to = "src/db/**"
severity = "warning"
"#,
    );
    repo.init_git();

    repo.write(
        "src/ui/admin.ts",
        "import { secret } from '../db/secret';\nexport const admin = secret;\n",
    );
    repo.commit_all("add violating edge");

    let out = run_sentrux(
        &["compare", "HEAD~1..HEAD", "--format", "json"],
        Some(repo.path()),
        &[],
    );
    assert_eq!(out.status.code(), Some(1), "error boundary rule must not be hidden by warning rule");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["failure_count"], 1);
    assert_eq!(json["failures"][0]["rule_violation"]["from_pattern"], "src/ui/admin.ts");
    assert_eq!(json["failures"][0]["rule_violation"]["to_pattern"], "src/db/secret.ts");
}

#[test]
fn compare_class_rename_rising_cc_fails_and_swapped_methods_are_told_apart() {
    let make_class_method = |cls: &str, method: &str, branches: usize| {
        let mut s = format!("export class {cls} {{\n  {method}(x: number): number {{\n    let total = 0;\n");
        for i in 0..branches {
            s.push_str(&format!("    if (x === {i}) {{ total += {i}; }}\n"));
        }
        s.push_str("    return total;\n  }\n}\n");
        s
    };

    let repo = TempRepo::new("fn-3step");
    repo.write("src/svc.ts", &make_class_method("OldSvc", "handle", 17));
    repo.write("src/other.ts", &make_class_method("Other", "handle", 24));
    repo.write(
        "src/swap.ts",
        &format!(
            "{}\n{}",
            make_class_method("Alpha", "run", 20),
            make_class_method("Beta", "run", 16)
        ),
    );
    repo.init_git();

    // Commit 1: rename OldSvc -> NewSvc with rising CC (18 -> 20) while Other::handle (25) leaves.
    repo.write("src/svc.ts", &make_class_method("NewSvc", "handle", 19));
    repo.write("src/other.ts", "export const ok = 1;\n");
    repo.commit_all("class rename rising cc");

    let out1 = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(out1.status.code(), Some(1), "class rename with rising CC must fail");
    let j1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["failures"][0]["status"], "worse");
    assert_eq!(j1["failures"][0]["base_symbol"], "OldSvc::handle");
    assert_eq!(j1["failures"][0]["qualified_symbol"], "NewSvc::handle");

    // Commit 2: swap Alpha::run (21 -> 17) and Beta::run (17 -> 21) in swap.ts -> must fail on Beta::run!
    repo.write(
        "src/swap.ts",
        &format!(
            "{}\n{}",
            make_class_method("Alpha", "run", 16),
            make_class_method("Beta", "run", 20)
        ),
    );
    repo.commit_all("swap method complexities");

    let out2 = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(out2.status.code(), Some(1), "swapped methods must fail on Beta::run worsening");
    let j2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(j2["failures"][0]["qualified_symbol"], "Beta::run");
    assert_eq!(j2["failures"][0]["status"], "worse");
}

#[test]
fn compare_allows_moved_complex_fn_and_fails_on_new_rules_violations() {
    let mv = TempRepo::new("move-and-rules");
    mv.write("src/a.ts", &ts_complex_func("sharedWork", 18));
    mv.write("src/b.ts", &ts_complex_func("stayWork", 17));
    mv.write("src/db/store.ts", "export const store = 1;\n");
    mv.write("src/ui/view.ts", "export const view = 1;\n");
    mv.write(
        ".sentrux/rules.toml",
        "[constraints]\nmax_cog = 10\n\n[[boundaries]]\nfrom = \"src/ui/**\"\nto = \"src/db/**\"\nreason = \"no ui->db\"\n",
    );
    mv.init_git();

    // Move sharedWork from a.ts (cc=19) to c.ts (cc=18) -> passes!
    mv.write("src/a.ts", "export const a = 1;\n");
    mv.write("src/c.ts", &ts_complex_func("sharedWork", 17));
    mv.commit_all("move and simplify complex fn");

    let mv_ok = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(mv.path()), &[]);
    assert_eq!(
        mv_ok.status.code(),
        Some(0),
        "moving complex function to another file at lower CC must pass:\n{}",
        String::from_utf8_lossy(&mv_ok.stdout)
    );
    let mv_json: Value = serde_json::from_slice(&mv_ok.stdout).unwrap();
    assert!(
        mv_json["findings"].as_array().unwrap().iter().any(|f| {
            f["kind"] == "complex_function"
                && f["status"] == "moved"
                && f["base_file"] == "src/a.ts"
                && f["file"] == "src/c.ts"
        }),
        "expected moved complex_function from src/a.ts to src/c.ts: {mv_json}"
    );

    // Now add a new boundary violation + a new max_cog violation -> fails with 2 rule failures!
    mv.write(
        "src/ui/view.ts",
        "import { store } from '../db/store';\nexport const view = store;\n",
    );
    mv.write("src/cog_bad.ts", &ts_nested_cog_func("nestedBad"));
    mv.commit_all("introduce boundary and max_cog violations");

    let rule_fail = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(mv.path()), &[]);
    assert_eq!(rule_fail.status.code(), Some(1));
    let rf_json: Value = serde_json::from_slice(&rule_fail.stdout).unwrap();
    let failed_rules: Vec<&str> = rf_json["failures"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "rule_violation")
        .map(|f| f["rule_violation"]["rule"].as_str().unwrap())
        .collect();
    assert!(failed_rules.contains(&"boundary"), "expected boundary failure: {failed_rules:?}");
    assert!(failed_rules.contains(&"max_cog"), "expected max_cog failure: {failed_rules:?}");
}

#[test]
fn compare_private_method_moved_to_named_function_in_another_file_is_moved() {
    let repo = TempRepo::new("private-method-move");
    repo.write(
        "src/hub.ts",
        &ts_private_complex_method("Hub", "propose", 18),
    );
    repo.init_git();

    // Same body, same complexity: extracted from a class `#propose` method into
    // a top-level `propose` function in another file.
    repo.remove("src/hub.ts");
    repo.write("src/propose.ts", &ts_complex_func("propose", 18));
    repo.commit_all("extract private method");

    let out = run_sentrux(
        &["compare", "HEAD~1..HEAD", "--format", "json"],
        Some(repo.path()),
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "unchanged private method moved to a named function must pass:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        json["findings"].as_array().unwrap().iter().any(|f| {
            f["kind"] == "complex_function"
                && f["status"] == "moved"
                && f["base_file"] == "src/hub.ts"
                && f["file"] == "src/propose.ts"
                && f["base_symbol"] == "Hub::#propose"
                && f["qualified_symbol"] == "propose"
        }),
        "expected moved complex_function Hub::#propose -> propose: {json}"
    );
}

#[test]
fn compare_ignores_type_only_cycles_and_type_only_edges() {
    let repo = TempRepo::new("type-only-cycles");
    repo.write("src/a.ts", "export interface A { id: string; }\nexport const a = 1;\n");
    repo.write("src/b.ts", "export interface B { id: string; }\nexport const b = 2;\n");
    repo.init_git();

    // Introduce a pure type-only cycle: a.ts `import type` b.ts and b.ts `import type` a.ts.
    repo.write(
        "src/a.ts",
        "import type { B } from './b';\nexport interface A { b?: B; }\nexport const a = 1;\n",
    );
    repo.write(
        "src/b.ts",
        "import type { A } from './a';\nexport interface B { a?: A; }\nexport const b = 2;\n",
    );
    repo.commit_all("add type-only cycle");

    let out = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "type-only cycle must never fail compare:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["passed"], true);
    assert_eq!(json["head_summary"]["cycle_count"], 0);
}

#[test]
fn compare_renumbered_anonymous_callback_passes_and_worsened_fails() {
    let make_cb = |branches: usize| -> String {
        let mut body = String::from("  useEffect(() => {\n    let total = 0;\n");
        for i in 0..branches {
            body.push_str(&format!("    if (x === {i}) {{ total += {i}; }}\n"));
        }
        body.push_str("    return total;\n  });\n");
        body
    };

    let repo = TempRepo::new("anon-callbacks");
    repo.write(
        "src/Main.tsx",
        &format!(
            "function useEffect(fn: () => unknown) {{ return fn(); }}\nexport function Main(x: number) {{\n{}  return <div />;\n}}\n",
            make_cb(18)
        ),
    );
    repo.init_git();

    // Commit 1: add a simple useEffect ABOVE the complex one, shifting its name to `Main > useEffect#2`.
    repo.write(
        "src/Main.tsx",
        &format!(
            "function useEffect(fn: () => unknown) {{ return fn(); }}\nexport function Main(x: number) {{\n  useEffect(() => {{\n    const tag = 'init';\n    return tag;\n  }});\n{}  return <div />;\n}}\n",
            make_cb(18)
        ),
    );
    repo.commit_all("add simple callback above existing complex callback");

    let ok = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(
        ok.status.code(),
        Some(0),
        "adding a simple callback above an existing complex one must not fail:\n{}\n{}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    // Commit 2: add another branch inside `Main > useEffect#2` -> must fail as worse!
    repo.write(
        "src/Main.tsx",
        &format!(
            "function useEffect(fn: () => unknown) {{ return fn(); }}\nexport function Main(x: number) {{\n  useEffect(() => {{\n    const tag = 'init';\n    return tag;\n  }});\n{}  return <div />;\n}}\n",
            make_cb(20)
        ),
    );
    repo.commit_all("worsen renumbered callback");

    let fail = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(fail.status.code(), Some(1), "worsening renumbered callback must fail");
    let json: Value = serde_json::from_slice(&fail.stdout).unwrap();
    assert_eq!(json["failures"][0]["status"], "worse");
    assert_eq!(json["failures"][0]["qualified_symbol"], "Main > useEffect#2");
}

#[cfg(unix)]
#[test]
fn compare_allows_symlinked_config_dir_staying_inside_temp_root() {
    use std::os::unix::fs::symlink;

    let repo = TempRepo::new("ts-symlink-inside");
    repo.write(".gitignore", "internal_cfg/generated.json\n");
    repo.write("internal_cfg/.keep", "");
    repo.write("tsconfig.json", r#"{"extends":"./cfg/generated.json"}"#);
    repo.write("src/lib/util.ts", "export const util = () => 1;\n");
    repo.write("src/app.ts", "import { util } from '@lib/util';\nexport const run = () => util();\n");
    symlink("internal_cfg", repo.path().join("cfg")).unwrap();
    repo.init_git();

    repo.write("src/extra.ts", "export const e = 2;\n");
    repo.commit_all("second commit");

    // Generated tsconfig sits inside internal_cfg (gitignored) in the working tree.
    repo.write(
        "internal_cfg/generated.json",
        r#"{"compilerOptions":{"baseUrl":"..","paths":{"@lib/*":["src/lib/*"]}}}"#,
    );

    let out = run_sentrux(&["compare", "HEAD~1..HEAD", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "symlinked config dir whose real path stays inside temp_root must be allowed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["passed"], true);
    assert_eq!(json["working_tree_tsconfigs"].as_array().unwrap().len(), 2);
}

#[test]
fn compare_sibling_callbacks_shifted_by_new_callback_match_as_group() {
    let make_cb = |branches: usize| -> String {
        let mut body = String::from("  useEffect(() => {\n    let total = 0;\n");
        for i in 0..branches {
            body.push_str(&format!("    if (x === {i}) {{ total += {i}; }}\n"));
        }
        body.push_str("    return total;\n  });\n");
        body
    };
    let render_file = |callbacks: &[usize]| -> String {
        let cbs: String = callbacks.iter().map(|&b| make_cb(b)).collect();
        format!(
            "function useEffect(fn: () => unknown) {{ return fn(); }}\nexport function Main(x: number) {{\n{cbs}  return <div />;\n}}\n"
        )
    };

    let repo = TempRepo::new("sibling-callbacks");
    // Base: two complex callbacks with cc = 20 (19 branches) and cc = 25 (24 branches),
    // plus max_cc = 18 in rules.toml to verify function-scoped rule findings share grouping.
    repo.write(".sentrux/rules.toml", "[constraints]\nmax_cc = 18\n");
    repo.write("src/Main.tsx", &render_file(&[19, 24]));
    repo.init_git();

    // 1. Target: 1 (0 branches), 20, 25 -> PASSES (base 20 & 25 shifted to #2 & #3).
    repo.write("src/Main.tsx", &render_file(&[0, 19, 24]));
    let same = run_sentrux(&["compare", "--base", "main", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(
        same.status.code(),
        Some(0),
        "base 20 & 25 vs target 1, 20 & 25 must pass:\n{}",
        String::from_utf8_lossy(&same.stdout)
    );

    // 2. Target: 1, 20, 27 -> FAILS as worse (25 -> 27).
    repo.write("src/Main.tsx", &render_file(&[0, 19, 26]));
    let worse = run_sentrux(&["compare", "--base", "main", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(worse.status.code(), Some(1), "base 20 & 25 vs target 1, 20 & 27 must fail");
    let worse_json: Value = serde_json::from_slice(&worse.stdout).unwrap();
    assert_eq!(worse_json["failures"][0]["status"], "worse");
    assert_eq!(worse_json["failures"][0]["base_value"], 25);
    assert_eq!(worse_json["failures"][0]["head_value"], 27);

    // 3. Target: 1, 23, 20 -> PASSES (20 unchanged, highest 25 -> 23 better).
    repo.write("src/Main.tsx", &render_file(&[0, 22, 19]));
    let better = run_sentrux(&["compare", "--base", "main", "--format", "json"], Some(repo.path()), &[]);
    assert_eq!(
        better.status.code(),
        Some(0),
        "base 20 & 25 vs target 1, 23 & 20 must pass:\n{}",
        String::from_utf8_lossy(&better.stdout)
    );
}

#[test]
fn compare_applies_base_exclude_list_so_a_change_cannot_hide_its_own_file() {
    let repo = TempRepo::new("base-excludes");
    repo.write(".sentrux/exclude", "generated/\n");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.init_git();

    repo.write(".sentrux/exclude", "generated/\nsrc/hidden.ts\n");
    repo.write("src/hidden.ts", &ts_complex_func("hidden", 20));
    repo.commit_all("new complex file that excludes itself");

    let args = ["compare", "HEAD~1..HEAD", "--format", "json"];
    let out = run_sentrux(&args, Some(repo.path()), &[]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["excludes"], serde_json::json!(["generated/"]));
    let notices = parsed["notices"].to_string();
    assert!(notices.contains("exclude list differs"), "{notices}");

    // The edit counts from the next change on.
    repo.write("src/a.ts", "export const a = 2;\n");
    repo.commit_all("next change");
    let out = run_sentrux(&args, Some(repo.path()), &[]);
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["excludes"], serde_json::json!(["generated/", "src/hidden.ts"]));
}

#[test]
fn compare_passes_an_exact_restore_of_an_earlier_commit() {
    let repo = TempRepo::new("exact-restore");
    repo.write("src/a.ts", &ts_complex_func("a", 20));
    repo.write("src/b.ts", "export const b = 1;\n");
    repo.init_git();
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.write("src/new.ts", "export const added = 1;\n");
    repo.commit_all("simplify");
    repo.write("src/b.ts", "export const b = 2;\n");
    repo.commit_all("unrelated");
    let base = repo.git(&["rev-parse", "HEAD"]);
    let base = String::from_utf8(base.stdout).unwrap().trim().to_string();

    repo.write("src/a.ts", &ts_complex_func("a", 20));
    repo.remove("src/new.ts");
    let compare = |range: &str, repo: &TempRepo| {
        let out = run_sentrux(&["compare", range, "--format", "json"], Some(repo.path()), &[]);
        let json: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code(), json)
    };

    // Not committed yet: the change fails and the output says what to do.
    let out = run_sentrux(&["compare", "--base", &base], Some(repo.path()), &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("commit the change first"));

    repo.commit_all("roll back");
    let range = format!("{base}..HEAD");
    let (code, json) = compare(&range, &repo);
    assert_eq!(code, Some(0), "{json}");
    let first = repo.git(&["rev-parse", "HEAD~3"]);
    let first = String::from_utf8(first.stdout).unwrap();
    assert!(first.starts_with(json["restores"].as_str().unwrap()), "{json}");
    assert_eq!(json["failure_count"], 1);
    let text = run_sentrux(&["compare", &range], Some(repo.path()), &[]);
    let text = String::from_utf8_lossy(&text.stdout).to_string();
    assert!(text.contains("exactly. Worse again (1):"), "{text}");

    // One more edit in the same change: no longer a restore.
    repo.write("src/b.ts", "export const b = 3;\n");
    repo.commit_all("extra edit");
    let (code, json) = compare(&range, &repo);
    assert_eq!(code, Some(1), "{json}");
    assert!(json.get("restores").is_none());
}

#[test]
fn compare_does_not_accept_a_restore_older_than_30_days() {
    let repo = TempRepo::new("old-restore");
    let commit_at = |date: &str| {
        repo.git(&["add", "-A"]);
        let out = Command::new("git")
            .args(["-c", "user.name=Test Author", "-c", "user.email=author@example.com"])
            .args(["commit", "-q", "-m", "step", "--date", date])
            .env("GIT_COMMITTER_DATE", date)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    repo.write("src/a.ts", &ts_complex_func("a", 20));
    repo.git(&["init", "-b", "main"]);
    commit_at("2026-01-01T00:00:00Z");
    repo.write("src/a.ts", "export const a = 1;\n");
    commit_at("2026-02-15T00:00:00Z");
    repo.write("src/a.ts", &ts_complex_func("a", 20));
    commit_at("2026-02-16T00:00:00Z");
    let out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn compare_says_when_a_shallow_history_limits_the_restore_search() {
    let repo = TempRepo::new("shallow-origin");
    repo.write("src/a.ts", &ts_complex_func("a", 20));
    repo.init_git();
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.commit_all("simplify");
    repo.write("src/a.ts", &ts_complex_func("a", 20));
    repo.commit_all("roll back");
    let clone = TempRepo::new("shallow-clone");
    let url = format!("file://{}", repo.path().display());
    clone.git(&["clone", "-q", "--depth", "2", &url, "c"]);
    let dir = clone.path().join("c");
    let out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(&dir), &[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("the git history ends at"), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn compare_accepts_a_worse_result_named_in_a_commit_message() {
    let repo = TempRepo::new("accept");
    repo.write(".sentrux/rules.toml", "[constraints]\nmax_cc = 15\n");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.init_git();
    let compare = |message: &str, range: &str| {
        repo.git(&["commit", "--allow-empty", "--amend", "-m", message]);
        let out = run_sentrux(&["compare", range], Some(repo.path()), &[]);
        (out.status.code(), String::from_utf8_lossy(&out.stdout).to_string())
    };
    repo.write("src/big.ts", &ts_complex_func("big", 20));
    repo.commit_all("add big");

    let (code, text) = compare("add big", "HEAD~1..HEAD");
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("Sentrux-Accept: <file>::<function> because <reason>"), "{text}");

    // The function and the `max_cc` rule on it are one decision. The line may wrap.
    let accept = "add big\n\nSentrux-Accept: src/big.ts::big because the input format\n  has 20 cases";
    let (code, text) = compare(accept, "HEAD~1..HEAD");
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("Accepted on purpose (2):"), "{text}");
    assert!(text.contains("the input format has 20 cases"), "{text}");

    // A later commit of the same change keeps it, and so does the working tree.
    repo.write("src/a.ts", "export const a = 2;\n");
    let tree = run_sentrux(&["compare", "--base", "HEAD~1"], Some(repo.path()), &[]);
    assert_eq!(tree.status.code(), Some(0));
    repo.commit_all("next step");
    let range = run_sentrux(&["compare", "HEAD~2..HEAD"], Some(repo.path()), &[]);
    assert_eq!(range.status.code(), Some(0));
    repo.git(&["reset", "-q", "--hard", "HEAD~1"]);

    for (message, notice) in [
        ("add big\n\nSentrux-Accept: src/big.ts::big", "is ignored"),
        ("add big\n\nSentrux-Accept: src/big.ts::bag because typo", "matches no failure"),
        ("add big\n\nSentrux-Accept: src/big.ts because too broad", "matches no failure"),
    ] {
        let (code, text) = compare(message, "HEAD~1..HEAD");
        assert_eq!(code, Some(1), "{message}: {text}");
        assert!(text.contains(notice), "{message}: {text}");
    }
}

#[test]
fn compare_accepts_a_cycle_but_not_a_boundary_violation() {
    let repo = TempRepo::new("accept-cycle");
    repo.write(
        ".sentrux/rules.toml",
        "[[boundaries]]\nfrom = \"src/core/**\"\nto = \"src/ui/**\"\nreason = \"core stands alone\"\n",
    );
    repo.write("src/x.ts", "export const x = 1;\n");
    repo.write("src/y.ts", "import { x } from './x';\nexport const y = x;\n");
    repo.write("src/ui/view.ts", "export const view = 1;\n");
    repo.write("src/core/api.ts", "export const api = 1;\n");
    repo.init_git();
    repo.write("src/x.ts", "import { y } from './y';\nexport const x = () => y;\n");
    repo.commit_all("cycle\n\nSentrux-Accept: src/x.ts because both move next week");
    let out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{text}");

    repo.write("src/core/api.ts", "import { view } from '../ui/view';\nexport const api = view;\n");
    repo.commit_all("cross\n\nSentrux-Accept: src/core/api.ts because quicker");
    let out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("matches no failure"), "{text}");
}

#[test]
fn compare_notes_a_base_with_commits_that_head_lacks() {
    let repo = TempRepo::new("behind");
    repo.write("src/a.ts", &ts_complex_func("a", 20));
    repo.init_git();
    repo.git(&["checkout", "-q", "-b", "work"]);
    repo.write("src/b.ts", "export const b = 1;\n");
    repo.commit_all("work");
    let run = || {
        let out = run_sentrux(&["compare", "--base", "main"], Some(repo.path()), &[]);
        (out.status.code(), String::from_utf8_lossy(&out.stdout).to_string())
    };
    let (code, text) = run();
    assert_eq!(code, Some(0), "{text}");
    assert!(!text.contains("has commits that"), "{text}");

    repo.git(&["checkout", "-q", "main"]);
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.commit_all("simplify on main");
    repo.git(&["checkout", "-q", "work"]);
    let (code, text) = run();
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("rebase first, or compare with the common commit"), "{text}");
}

#[test]
fn compare_fails_when_rules_toml_is_removed_even_if_accepted() {
    let repo = TempRepo::new("rules-removed");
    repo.write(".sentrux/rules.toml", "[constraints]\nmax_cc = 15\n");
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.init_git();
    let debt = |name: &str| {
        let out = run_sentrux(&["debt", ".", "--format", "json"], Some(repo.path()), &[]);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        let file = std::env::temp_dir().join(format!("sentrux-{name}-{}.json", std::process::id()));
        fs::write(&file, &out.stdout).unwrap();
        file
    };
    let base_json = debt("rules-base");

    repo.remove(".sentrux/rules.toml");
    let tree = run_sentrux(&["compare", "--base", "main"], Some(repo.path()), &[]);
    let text = String::from_utf8_lossy(&tree.stdout);
    assert_eq!(tree.status.code(), Some(1), "{text}");
    assert!(text.contains(".sentrux/rules.toml was removed"), "{text}");
    assert!(!text.contains("say so in a commit message"), "{text}");

    // Two JSON reports tell the same.
    let head_json = debt("rules-head");
    let reports = run_sentrux(
        &["compare-reports", base_json.to_str().unwrap(), head_json.to_str().unwrap()],
        None,
        &[],
    );
    let _ = (fs::remove_file(&base_json), fs::remove_file(&head_json));
    assert_eq!(reports.status.code(), Some(1), "{}", String::from_utf8_lossy(&reports.stdout));

    repo.commit_all("no rules\n\nSentrux-Accept: .sentrux/rules.toml because not needed");
    let range = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(repo.path()), &[]);
    let text = String::from_utf8_lossy(&range.stdout);
    assert_eq!(range.status.code(), Some(1), "{text}");
    assert!(text.contains("matches no failure"), "{text}");

    // Adding the file is no failure.
    repo.write(".sentrux/rules.toml", "[constraints]\nmax_cc = 15\n");
    let added = run_sentrux(&["compare", "--base", "HEAD"], Some(repo.path()), &[]);
    assert_eq!(added.status.code(), Some(0), "{}", String::from_utf8_lossy(&added.stdout));
}

#[test]
fn compare_fails_when_rules_toml_is_emptied_unless_it_is_a_restore() {
    let repo = TempRepo::new("rules-emptied");
    let rules = "[constraints]\nmax_cc = 15\n";
    let empty = "# max_cc = 15\n[constraints]\n";
    repo.write(".sentrux/rules.toml", rules);
    repo.write("src/a.ts", "export const a = 1;\n");
    repo.init_git();
    repo.write(".sentrux/rules.toml", empty);
    repo.commit_all("no rules\n\nSentrux-Accept: .sentrux/rules.toml because not needed");
    let run = |range: &str| {
        let out = run_sentrux(&["compare", range], Some(repo.path()), &[]);
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let (code, text) = run("HEAD~1..HEAD");
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("has no rules any more"), "{text}");
    assert!(text.contains("matches no failure"), "{text}");

    // Rules come back, and then that change is reverted exactly.
    repo.write(".sentrux/rules.toml", rules);
    repo.commit_all("rules");
    assert_eq!(run("HEAD~1..HEAD").0, Some(0));
    repo.write(".sentrux/rules.toml", empty);
    repo.commit_all("revert");
    let (code, text) = run("HEAD~1..HEAD");
    assert_eq!(code, Some(0), "{text}");
}

#[test]
fn reports_carry_both_scores_of_a_function() {
    let repo = TempRepo::new("both-scores");
    // Cognitive complexity above its limit, cyclomatic complexity far below.
    repo.write("src/pick.ts", &ts_nested_cog_func("pick"));
    let out = run_sentrux(&["debt", ".", "--format", "json"], Some(repo.path()), &[]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = json["findings"].as_array().unwrap();
    let finding = findings.iter().find(|f| f["kind"] == "cog_complex_function").unwrap();
    assert_eq!(finding["cog"], finding["value"]);
    let cc = finding["cc"].as_u64().expect("cyclomatic score below its threshold");
    assert!(cc <= 15, "{finding}");
    assert!(findings.iter().all(|f| f["kind"] != "complex_function"));
}

#[test]
fn compare_reads_a_partial_clone() {
    let origin = TempRepo::new("partial-origin");
    origin.write("src/a.ts", "export const a = 1;\n");
    origin.init_git();
    origin.write("src/big.ts", &ts_complex_func("big", 20));
    origin.commit_all("add big");
    origin.git(&["config", "uploadpack.allowFilter", "true"]);
    origin.git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);

    let clone = TempRepo::new("partial-clone");
    let url = format!("file://{}", origin.path().display());
    clone.git(&["clone", "-q", "--no-checkout", "--filter=blob:none", &url, "."]);
    let out = run_sentrux(&["compare", "HEAD~1..HEAD"], Some(clone.path()), &[]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("src/big.ts::big"), "{text}");
}
