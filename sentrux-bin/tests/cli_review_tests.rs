//! `sentrux review` and `sentrux debt --with-git` on real git repositories.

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
        let dir = std::env::temp_dir()
            .join(format!("sentrux-review-cli-{label}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    /// A repository with `files` in its first commit on `main`.
    fn with_files(label: &str, files: &[(&str, &str)]) -> Self {
        let repo = Self::new(label);
        repo.git(&["init", "-q", "-b", "main"]);
        repo.commit("initial", files);
        repo
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn append(&self, rel: &str, content: &str) {
        let old = fs::read_to_string(self.dir.join(rel)).unwrap_or_default();
        self.write(rel, &format!("{old}{content}"));
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "Test Author")
            .env("GIT_COMMITTER_EMAIL", "author@example.com")
            .output()
            .expect("git command should run");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(&self, message: &str, files: &[(&str, &str)]) {
        for (rel, content) in files {
            self.write(rel, content);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
    }

    /// Commit a small edit to each of `files`, `times` times.
    fn touch(&self, times: usize, files: &[&str]) {
        for i in 0..times {
            for rel in files {
                self.append(rel, &format!("// edit {i}\n"));
            }
            self.commit("edit", &[]);
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        run_in(&self.dir, args)
    }

    fn json(&self, args: &[&str]) -> Value {
        let args = [args, &["--format", "json"]].concat();
        serde_json::from_str(&self.text(&args)).unwrap()
    }

    /// Standard output of a run that must succeed.
    fn text(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn run_in(dir: &Path, args: &[&str]) -> Output {
    let bin = std::env::var_os("SENTRUX_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_sentrux")));
    Command::new(bin)
        .args(args)
        .current_dir(dir)
        .env("SENTRUX_SKIP_GRAMMAR_DOWNLOAD", "1")
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute sentrux")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The string at `key` of every object in a JSON list.
fn column<'a>(list: &'a Value, key: &str) -> Vec<&'a str> {
    list.as_array().unwrap().iter().map(|item| item[key].as_str().unwrap()).collect()
}

/// A TypeScript function whose cognitive complexity is `depth * (depth + 1) / 2`.
fn nested(name: &str, depth: usize) -> String {
    let open: String = (0..depth).map(|i| format!("if (x > {i}) {{ ")).collect();
    format!("export function {name}(x: number) {{ {open}x += 1; {} return x; }}\n", "}".repeat(depth))
}

/// A service with an importer chain, one test, and files that nothing tests.
fn shop(label: &str) -> TempRepo {
    TempRepo::with_files(
        label,
        &[
            ("src/orders/service.ts", "import { find } from '../db/pool';\nexport const place = () => find();\n"),
            ("src/db/pool.ts", "export const find = () => 1;\n"),
            ("src/api/routes.ts", "import { place } from '../orders/service';\nexport const route = () => place();\n"),
            ("src/server/start.ts", "import { route } from '../api/routes';\nexport const start = () => route();\n"),
            ("src/billing/tax.ts", "export const tax = () => 2;\n"),
            ("tests/orders.test.ts", "import { place } from '../src/orders/service';\nplace();\n"),
            ("docs/orders.md", "# Orders\n"),
        ],
    )
}

// ---------------------------------------------------------------------------
// Range forms and exit codes
// ---------------------------------------------------------------------------

#[test]
fn review_accepts_every_range_form() {
    let repo = shop("ranges");
    repo.git(&["checkout", "-q", "-b", "topic"]);
    repo.commit("change", &[("src/billing/tax.ts", "export const tax = () => 3;\n")]);
    repo.write("src/billing/draft.ts", "export const draft = 1;\n");

    for args in [&["review", "main..topic"][..], &["review", "--base", "main", "--target", "topic"]] {
        let report = repo.json(args);
        assert_eq!(column(&report["changed_files"], "path"), ["src/billing/tax.ts"], "{args:?}");
    }
    for args in [&["review", "main.."][..], &["review", "main"], &["review", "--base", "main"]] {
        let report = repo.json(args);
        assert_eq!(report["head_label"], "working-tree", "{args:?}");
        assert_eq!(
            column(&report["changed_files"], "path"),
            ["src/billing/draft.ts", "src/billing/tax.ts"],
            "{args:?}"
        );
    }
    let tracked = repo.json(&["review", "main", "--tracked-only"]);
    assert_eq!(column(&tracked["changed_files"], "path"), ["src/billing/tax.ts"]);
}

#[test]
fn review_of_a_subdirectory_uses_paths_below_it() {
    let repo = TempRepo::with_files(
        "subdir",
        &[("web/src/ui/button.ts", "export const b = 1;\n"), ("api/main.ts", "export const m = 1;\n")],
    );
    repo.touch(4, &["web/src/ui/button.ts", "api/main.ts"]);
    repo.touch(1, &["web/src/ui/button.ts", "api/main.ts"]);
    let web = repo.dir.join("web");
    let web = web.to_str().unwrap();
    for args in [&["review", "HEAD~1..HEAD", web][..], &["review", web, "--base", "HEAD~1"]] {
        let report = repo.json(args);
        assert_eq!(column(&report["changed_files"], "path"), ["src/ui/button.ts"], "{args:?}");
        assert_eq!(report["co_change"]["companions_total"], 0, "{args:?}");
        assert_eq!(report["co_change"]["commits_analyzed"], 5, "{args:?}");
    }
}

#[test]
fn review_exits_2_for_wrong_requests_and_1_without_a_repository() {
    let repo = shop("errors");
    for args in [
        &["review"][..],
        &["review", "nope..HEAD"],
        &["review", "HEAD..nope"],
        &["review", "..HEAD"],
        &["review", "HEAD...HEAD"],
        &["review", "HEAD..HEAD", "--base", "HEAD"],
        &["review", "HEAD..HEAD", "--target", "HEAD"],
        &["review", "--target", "HEAD"],
        &["review", "HEAD", "--branches", "nope"],
        &["review", "HEAD", "--lookback-days", "0"],
    ] {
        let out = repo.run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {}", stderr(&out));
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(!stderr(&out).is_empty(), "{args:?}");
    }

    let plain = TempRepo::new("no-git");
    plain.write("src/a.ts", "export const a = 1;\n");
    let out = plain.run(&["review", "HEAD"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("not a git repository"), "{}", stderr(&out));
}

#[test]
fn review_reports_a_regression_like_compare_but_exits_0() {
    let repo = shop("regression");
    let branches: String = (0..20).map(|i| format!("  if (x === {i}) {{ x += 1; }}\n")).collect();
    repo.commit(
        "complex",
        &[("src/billing/tax.ts", &format!("export function tax(x: number) {{\n{branches}  return x;\n}}\n"))],
    );

    let compare = repo.run(&["compare", "HEAD~1..HEAD", "--format", "json"]);
    assert_eq!(compare.status.code(), Some(1));
    let compare: Value = serde_json::from_slice(&compare.stdout).unwrap();
    let report = repo.json(&["review", "HEAD~1..HEAD"]);
    assert_eq!(report["passed"], false);
    assert_eq!(report["compare"], compare);
    assert_eq!(report["schema_version"], compare["schema_version"]);
    assert_eq!(report["coverage"]["files_failed"], 0);
    assert!(report.get("contention").is_none());

    let compare_text = repo.run(&["compare", "HEAD~1..HEAD"]);
    let compare_text = String::from_utf8(compare_text.stdout).unwrap();
    let text = repo.text(&["review", "HEAD~1..HEAD"]);
    assert!(text.starts_with(compare_text.trim_end()), "{text}");
    assert!(text.contains("Changed files (1):\n  - modified  src/billing/tax.ts"), "{text}");
}

#[test]
fn review_leaves_the_repository_untouched() {
    let repo = shop("read-only");
    repo.git(&["branch", "other"]);
    repo.touch(1, &["src/billing/tax.ts"]);
    repo.append("src/db/pool.ts", "// staged\n");
    repo.git(&["add", "-A"]);
    repo.append("src/db/pool.ts", "// not staged\n");
    let state = || (repo.git(&["status", "--porcelain=v2", "--branch"]), repo.git(&["for-each-ref"]));
    let before = state();
    repo.text(&["review", "main~1", "--branches", "other"]);
    assert_eq!(state(), before);
}

// ---------------------------------------------------------------------------
// Edges, blast radius and tests
// ---------------------------------------------------------------------------

#[test]
fn review_lists_new_imports_across_modules_with_rules_and_cycles() {
    let repo = shop("edges");
    repo.commit(
        "rules",
        &[(
            ".sentrux/rules.toml",
            "[[boundaries]]\nfrom = \"src/billing/*\"\nto = \"src/db/*\"\nreason = \"use the orders API\"\n",
        )],
    );
    // The rename changes the path on one side of two imports, which are not new.
    repo.git(&["mv", "src/orders/service.ts", "src/orders/placing.ts"]);
    repo.commit(
        "rename and couple",
        &[
            ("src/api/routes.ts", "import { place } from '../orders/placing';\nexport const route = () => place();\n"),
            ("tests/orders.test.ts", "import { place } from '../src/orders/placing';\nplace();\n"),
            ("src/billing/tax.ts", "import { find } from '../db/pool';\nexport const tax = () => find();\n"),
            ("src/db/pool.ts", "import { start } from '../server/start';\nexport const find = () => start;\n"),
        ],
    );

    let report = repo.json(&["review", "HEAD~1..HEAD"]);
    let renamed: Vec<&Value> = report["changed_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "renamed")
        .collect();
    assert_eq!(renamed.len(), 1);
    assert_eq!(renamed[0]["old_path"], "src/orders/service.ts");
    assert_eq!(renamed[0]["path"], "src/orders/placing.ts");

    let found = &report["cross_module_edges"];
    assert_eq!(found["rules_checked"], true);
    assert_eq!(found["total"], 2);
    let edges = &found["edges"];
    assert_eq!(column(edges, "from"), ["src/billing/tax.ts", "src/db/pool.ts"]);
    assert_eq!(column(edges, "to_module"), ["src/db", "src/server"]);
    assert_eq!(edges[0]["in_cycle"], false);
    assert_eq!(edges[0]["violations"][0]["rule"], "boundary");
    assert_eq!(edges[1]["in_cycle"], true);
    assert_eq!(edges[1]["violations"], serde_json::json!([]));

    let text = repo.text(&["review", "HEAD~1..HEAD"]);
    assert!(text.contains("src/db/pool.ts -> src/server/start.ts [cycle]"), "{text}");
    assert!(text.contains("error: Boundary violation: src/billing/tax.ts"), "{text}");
}

#[test]
fn review_finds_affected_tests_dependents_and_untested_files() {
    let repo = shop("impact");
    repo.commit(
        "change",
        &[
            ("src/db/pool.ts", "export const find = () => 5;\n"),
            ("src/billing/tax.ts", &nested("tax", 3)),
            ("docs/orders.md", "# All orders\n"),
        ],
    );
    let report = repo.json(&["review", "HEAD~1..HEAD"]);
    let radius = &report["blast_radius"];
    assert_eq!(column(&radius["affected_tests"], "file"), ["tests/orders.test.ts"]);
    assert_eq!(radius["affected_tests"][0]["distance"], 2);
    assert_eq!(
        column(&radius["affected_sources"], "file"),
        ["src/orders/service.ts", "src/api/routes.ts", "src/server/start.ts"]
    );

    // The document is no source file, and the test reaches the pool through the service.
    let untested = &report["untested_changed_files"];
    assert_eq!(column(untested, "file"), ["src/billing/tax.ts"]);
    assert_eq!(untested[0]["max_complexity"], 4);
    assert_eq!(untested[0]["fan_in"], 0);

    let short = repo.json(&["review", "HEAD~1..HEAD", "--limit", "1"]);
    assert_eq!(short["blast_radius"]["affected_sources_total"], 3);
    assert_eq!(column(&short["blast_radius"]["affected_sources"], "file"), ["src/orders/service.ts"]);
    let text = repo.text(&["review", "HEAD~1..HEAD", "--limit", "1"]);
    assert!(
        text.contains("Affected source files (3):\n  - src/orders/service.ts (direct)\n  ... 2 more"),
        "{text}"
    );
}

#[test]
fn review_handles_deleted_and_changed_tests() {
    let repo = shop("deleted");
    fs::remove_file(repo.dir.join("src/billing/tax.ts")).unwrap();
    repo.touch(1, &["tests/orders.test.ts"]);
    let report = repo.json(&["review", "HEAD~1..HEAD"]);
    assert_eq!(column(&report["changed_files"], "status"), ["deleted", "modified"]);
    let tests = &report["blast_radius"]["affected_tests"];
    assert_eq!(column(tests, "file"), ["tests/orders.test.ts"]);
    assert_eq!(tests[0]["distance"], 0);
    assert_eq!(report["untested_changed_files"], serde_json::json!([]));
}

#[test]
fn review_finds_dependents_of_deleted_and_renamed_files() {
    let repo = shop("gone");
    let radius = |report: &Value, list: &str| -> Vec<(String, u64)> {
        let files = report["blast_radius"][list].as_array().unwrap();
        files
            .iter()
            .map(|f| (f["file"].as_str().unwrap().to_string(), f["distance"].as_u64().unwrap()))
            .collect()
    };
    let sources = [("src/orders/service.ts", 1), ("src/api/routes.ts", 2), ("src/server/start.ts", 3)]
        .map(|(file, distance)| (file.to_string(), distance));
    let tests = [("tests/orders.test.ts".to_string(), 2)];

    // Nothing else changes, so the import in the service is broken.
    repo.git(&["mv", "src/db/pool.ts", "src/db/connections.ts"]);
    repo.commit("rename", &[]);
    let renamed = repo.json(&["review", "HEAD~1..HEAD"]);
    assert_eq!(column(&renamed["changed_files"], "status"), ["renamed"]);
    assert_eq!(radius(&renamed, "affected_sources"), sources);
    assert_eq!(radius(&renamed, "affected_tests"), tests);

    repo.git(&["checkout", "-q", "HEAD~1"]);
    fs::remove_file(repo.dir.join("src/db/pool.ts")).unwrap();
    let deleted = repo.json(&["review", "HEAD"]);
    assert_eq!(column(&deleted["changed_files"], "status"), ["deleted"]);
    assert_eq!(radius(&deleted, "affected_sources"), sources);
    assert_eq!(radius(&deleted, "affected_tests"), tests);
}

// ---------------------------------------------------------------------------
// Companions
// ---------------------------------------------------------------------------

#[test]
fn review_names_files_that_usually_change_together() {
    let repo = shop("companions");
    repo.touch(4, &["src/orders/service.ts", "docs/orders.md"]);
    repo.touch(1, &["src/orders/service.ts"]);
    repo.touch(2, &["src/orders/service.ts", "src/billing/tax.ts"]);
    repo.touch(1, &["src/orders/service.ts"]);

    let co_change = &repo.json(&["review", "HEAD~1..HEAD"])["co_change"];
    assert_eq!(co_change["lookback_days"], 90);
    // The initial commit and all edits before the reviewed one.
    assert_eq!(co_change["commits_analyzed"], 8);
    assert_eq!(co_change["companions_total"], 2);
    let companions = &co_change["companions"];
    assert_eq!(column(companions, "file"), ["docs/orders.md", "src/billing/tax.ts"]);
    assert_eq!(column(companions, "changes_with"), ["src/orders/service.ts"; 2]);
    assert_eq!(companions[0]["co_change_count"], 5);
    assert_eq!(companions[0]["confidence"], 5.0 / 8.0);

    // Changed as well, so not forgotten.
    repo.write("docs/orders.md", "# Rewritten\n");
    let co_change = &repo.json(&["review", "HEAD~1"])["co_change"];
    assert_eq!(column(&co_change["companions"], "file"), ["src/billing/tax.ts"]);
}

#[test]
fn review_works_without_a_useful_history() {
    let repo = shop("short-history");
    repo.touch(1, &["src/orders/service.ts"]);
    let co_change = &repo.json(&["review", "HEAD~1..HEAD"])["co_change"];
    assert_eq!(co_change["companions"], serde_json::json!([]));
    assert_eq!(co_change["commits_analyzed"], 1);

    // A tree has no history at all.
    let co_change = &repo.json(&["review", "HEAD~1^{tree}..HEAD"])["co_change"];
    assert_eq!(co_change["companions"], serde_json::json!([]));
    assert!(co_change["notice"].as_str().unwrap().contains("not a commit"));

    // The oldest commit of a shallow clone has a parent that is not there.
    repo.touch(5, &["src/orders/service.ts", "docs/orders.md"]);
    let clone = TempRepo::new("shallow");
    let url = format!("file://{}", repo.dir.display());
    clone.git(&["clone", "-q", "--depth", "2", &url, "."]);
    let co_change = &clone.json(&["review", "HEAD~1..HEAD"])["co_change"];
    assert_eq!(co_change["companions"], serde_json::json!([]));
    assert!(co_change["notice"].as_str().unwrap().contains("shallow"));
}

#[test]
fn the_oldest_commit_of_a_shallow_clone_is_no_change() {
    let repo = shop("shallow-source");
    let pair = ["src/orders/service.ts", "docs/orders.md"];
    repo.append("src/orders/service.ts", &nested("check", 3));
    repo.append("src/billing/tax.ts", &nested("rate", 5));
    repo.commit("logic", &[]);
    repo.touch(4, &pair);
    repo.touch(1, &["src/orders/service.ts"]);
    let clone = TempRepo::new("shallow-boundary");
    let url = format!("file://{}", repo.dir.display());
    // The reviewed commit, two edits of the pair, and the boundary.
    clone.git(&["clone", "-q", "--depth", "4", &url, "."]);

    let git = &clone.json(&["debt", ".", "--with-git"])["git"];
    assert_eq!(git["commits_analyzed"], 3);
    // The boundary would add `tax.ts` and a fourth commit to the service.
    assert_eq!(column(&git["refactoring_queue"], "file"), ["src/orders/service.ts"]);
    assert_eq!(git["refactoring_queue"][0]["commits"], 3);
    assert!(git["notice"].as_str().unwrap().contains("shallow"));
    let text = clone.text(&["debt", ".", "--with-git"]);
    assert!(text.contains("Note: this is a shallow clone"), "{text}");

    // With the boundary, the pair would have the three common commits it needs.
    let co_change = &clone.json(&["review", "HEAD~1..HEAD"])["co_change"];
    assert_eq!(co_change["commits_analyzed"], 2);
    assert_eq!(co_change["companions"], serde_json::json!([]));

    let git = &repo.json(&["debt", ".", "--with-git"])["git"];
    assert!(git.get("notice").is_none());
}

// ---------------------------------------------------------------------------
// Branch contention
// ---------------------------------------------------------------------------

/// `topic`, `search` and `export` start at the first commit; `main` moves on.
fn branched(label: &str) -> TempRepo {
    let repo = shop(label);
    for (branch, files) in [
        ("search", &["src/orders/service.ts", "src/billing/tax.ts"][..]),
        ("export", &["src/orders/export.ts", "src/server/start.ts"]),
        ("topic", &["src/orders/service.ts", "src/api/routes.ts"]),
    ] {
        repo.git(&["checkout", "-q", "-b", branch, "main"]);
        repo.touch(1, files);
    }
    repo.git(&["checkout", "-q", "main"]);
    repo.touch(1, &["src/api/routes.ts", "src/db/pool.ts"]);
    repo.git(&["checkout", "-q", "topic"]);
    repo
}

#[test]
fn review_maps_files_and_modules_that_branches_share() {
    let repo = branched("contention");
    let args = ["review", "main..topic", "--branches", "search,export", "--branches", "topic,search"];
    let report = repo.json(&args);
    let contention = &report["contention"];
    let refs = column(&contention["refs"], "name");
    assert_eq!(refs.len(), 3, "{refs:?}");
    assert!(refs[0].starts_with("topic ("));
    assert_eq!(refs[1..], ["search", "export"]);

    // Only main itself changed the pool, so no branch is charged with it.
    assert_eq!(column(&contention["files"], "file"), ["src/orders/service.ts"]);
    assert_eq!(contention["files"][0]["refs"], serde_json::json!([refs[0], "search"]));
    assert_eq!(column(&contention["modules"], "module"), ["src/orders"]);
    assert_eq!(contention["modules"][0]["refs"], serde_json::json!(refs));
    assert_eq!(contention["modules"][0]["changed_files"], 2);
    assert!(contention["notices"][0].as_str().unwrap().contains("topic is the reviewed commit"));

    let text = repo.text(&args);
    assert!(text.contains("Files changed by several branches (1):\n  - src/orders/service.ts: topic ("), "{text}");
    assert!(text.contains("  - src/orders [2 files]: topic ("), "{text}");
}

#[test]
fn review_counts_two_names_of_a_branch_once() {
    let repo = branched("contention-alias");
    let args = ["review", "main..topic", "--branches", "export,refs/heads/export,refs/heads/topic"];
    let contention = &repo.json(&args)["contention"];
    let refs = column(&contention["refs"], "name");
    assert_eq!(refs[1..], ["export"]);
    assert_eq!(contention["files"], serde_json::json!([]));
    assert_eq!(column(&contention["modules"], "module"), ["src/orders"]);
    assert_eq!(contention["modules"][0]["refs"], serde_json::json!(refs));
    let notices: Vec<&str> =
        contention["notices"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
    assert_eq!(
        notices,
        [
            "refs/heads/export is the same commit as export and is left out",
            "refs/heads/topic is the reviewed commit itself and is left out",
        ]
    );
}

#[test]
fn review_contention_includes_uncommitted_work() {
    let repo = branched("contention-worktree");
    repo.append("src/server/start.ts", "// draft\n");
    let contention = &repo.json(&["review", "main", "--branches", "export"])["contention"];
    assert_eq!(contention["refs"][0]["name"], "working-tree");
    assert_eq!(column(&contention["files"], "file"), ["src/server/start.ts"]);
}

// ---------------------------------------------------------------------------
// debt --with-git
// ---------------------------------------------------------------------------

/// `calm` is the most complex file, but `busy` changes more often and has importers.
fn churned(label: &str) -> TempRepo {
    let repo = TempRepo::with_files(
        label,
        &[
            ("src/orders/busy.ts", &nested("busy", 4)),
            ("src/billing/calm.ts", &nested("calm", 6)),
            ("src/api/one.ts", "import { busy } from '../orders/busy';\nexport const one = () => busy(1);\n"),
            ("src/api/two.ts", "import { busy } from '../orders/busy';\nexport const two = () => busy(2);\n"),
            ("src/users/names.ts", &nested("names", 2)),
            ("tests/busy.test.ts", "import { busy } from '../src/orders/busy';\nbusy(1);\n"),
        ],
    );
    repo.touch(3, &["src/orders/busy.ts", "src/users/names.ts"]);
    repo.touch(3, &["src/orders/busy.ts", "src/api/one.ts"]);
    repo
}

#[test]
fn debt_with_git_ranks_by_churn_complexity_and_fan_in() {
    let repo = churned("debt-queue");
    let git = &repo.json(&["debt", ".", "--with-git"])["git"];
    assert_eq!(git["lookback_days"], 90);
    assert_eq!(git["commits_analyzed"], 7);

    let queue = &git["refactoring_queue"];
    assert_eq!(column(queue, "file"), ["src/orders/busy.ts", "src/billing/calm.ts", "src/users/names.ts"]);
    let busy = serde_json::json!({
        "file": "src/orders/busy.ts",
        "commits": 7, "own_cog": 10, "fan_in": 3, "priority_score": 7 * 10 * 4, "untested": false
    });
    assert_eq!(queue[0], busy);
    assert_eq!(queue[1]["priority_score"], 21);
    assert_eq!(queue[1]["untested"], true);
    assert_eq!(queue[2]["priority_score"], 4 * 3);

    // `api/one.ts` imports `busy.ts`, so only the other pair is hidden.
    assert_eq!(git["hidden_coupling_total"], 1);
    let pair = &git["hidden_coupling"][0];
    assert_eq!(pair["file_a"], "src/orders/busy.ts");
    assert_eq!(pair["file_b"], "src/users/names.ts");
    assert_eq!(pair["module_b"], "src/users");
    assert_eq!(pair["co_change_count"], 4);

    assert_eq!(column(&git["untested_high_risk"], "file")[0], "src/billing/calm.ts");
    assert!(!column(&git["untested_high_risk"], "file").contains(&"src/orders/busy.ts"));

    let short = &repo.json(&["debt", ".", "--with-git", "--limit", "1"])["git"];
    assert_eq!(short["refactoring_queue_total"], 3);
    assert_eq!(short["refactoring_queue"].as_array().unwrap().len(), 1);
}

#[test]
fn debt_without_git_flag_is_unchanged_and_the_flag_only_adds() {
    let repo = churned("debt-default");
    let plain = repo.json(&["debt", "."]);
    assert!(plain.get("git").is_none());
    let mut with_git = repo.json(&["debt", ".", "--with-git"]);
    assert!(with_git.as_object_mut().unwrap().remove("git").is_some());
    assert_eq!(with_git, plain);

    let plain = repo.text(&["debt", "."]);
    let with_git = repo.text(&["debt", ".", "--with-git"]);
    let added = with_git.strip_prefix(&plain).expect("the default text comes first");
    assert!(!plain.contains("Git history"));
    assert!(added.contains("Git history: 7 commits in the last 90 days"), "{added}");
    assert!(
        added.contains("src/orders/busy.ts (score=280, commits=7, cog=10, fan-in=3)"),
        "{added}"
    );
    assert!(added.contains("src/billing/calm.ts (score=21, commits=1, cog=21, fan-in=0, untested)"), "{added}");
    assert!(added.contains("src/orders/busy.ts <-> src/users/names.ts (4 commits together"), "{added}");
}

#[test]
fn debt_with_git_counts_only_the_lookback_window() {
    let repo = TempRepo::with_files("debt-window", &[("src/a/old.ts", &nested("old", 3))]);
    repo.git(&["commit", "-q", "--amend", "--no-edit", "--date", "2020-01-01T00:00:00Z"]);
    let old = Command::new("git")
        .args(["commit", "-q", "--amend", "--no-edit"])
        .current_dir(&repo.dir)
        .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
        .env("GIT_COMMITTER_NAME", "Test Author")
        .env("GIT_COMMITTER_EMAIL", "author@example.com")
        .status()
        .unwrap();
    assert!(old.success());
    repo.commit("recent", &[("src/b/new.ts", &nested("new", 3))]);

    let queue = |args: &[&str]| {
        let report = repo.json(args);
        column(&report["git"]["refactoring_queue"], "file").into_iter().map(String::from).collect::<Vec<_>>()
    };
    assert_eq!(queue(&["debt", ".", "--with-git"]), ["src/b/new.ts"]);
    assert_eq!(
        queue(&["debt", ".", "--with-git", "--lookback-days", "36500"]),
        ["src/a/old.ts", "src/b/new.ts"]
    );
}

#[test]
fn debt_with_git_needs_a_repository() {
    let plain = TempRepo::new("debt-no-git");
    plain.write("src/a.ts", "export const a = 1;\n");
    for format in ["text", "json"] {
        assert!(plain.run(&["debt", ".", "--format", format]).status.success());
        let out = plain.run(&["debt", ".", "--with-git", "--format", format]);
        assert_eq!(out.status.code(), Some(1), "{format}");
        assert!(out.stdout.is_empty(), "{format}");
        assert!(stderr(&out).contains("not a git repository"), "{}", stderr(&out));
        assert!(!stderr(&out).contains("panicked"));
    }

    let unused = plain.run(&["debt", ".", "--lookback-days", "30"]);
    assert_eq!(unused.status.code(), Some(2));
    assert!(stderr(&unused).contains("--with-git"), "{}", stderr(&unused));

    // A repository without commits has no history, which is no error.
    plain.git(&["init", "-q"]);
    let git = &plain.json(&["debt", ".", "--with-git"])["git"];
    assert_eq!(git["commits_analyzed"], 0);
}

// ---------------------------------------------------------------------------
// Partial clones and the headless binary
// ---------------------------------------------------------------------------

#[test]
fn partial_clones_have_their_history() {
    let repo = churned("partial");
    repo.git(&["config", "uploadpack.allowFilter", "true"]);
    repo.git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);
    let clone = TempRepo::new("partial-clone");
    let url = format!("file://{}", repo.dir.display());
    clone.git(&["clone", "-q", "--filter=blob:none", &url, "."]);

    let git = &clone.json(&["debt", ".", "--with-git"])["git"];
    assert_eq!(git["commits_analyzed"], 7);
    assert_eq!(git["refactoring_queue"][0]["commits"], 7);

    let co_change = &clone.json(&["review", "HEAD~1..HEAD"])["co_change"];
    assert_eq!(column(&co_change["companions"], "file"), ["src/users/names.ts"]);
}

#[test]
#[cfg(feature = "bundled-grammars")]
fn headless_binary_needs_no_home_directory_or_plugins() {
    let repo = branched("offline");
    let home = TempRepo::new("offline-home");
    for args in [
        &["review", "main..topic", "--branches", "search", "--format", "json"][..],
        &["debt", ".", "--with-git", "--format", "json"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_sentrux"))
            .args(args)
            .current_dir(&repo.dir)
            .env_clear()
            .env("HOME", &home.dir)
            // Without PATH, no `git` or `curl` can be started.
            .env("PATH", "")
            .env("TMPDIR", std::env::temp_dir())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
        assert_eq!(stderr(&out), "", "{args:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["coverage"]["languages"]["typescript"]["grammar_loaded"], true);
    }
    assert_eq!(fs::read_dir(&home.dir).unwrap().count(), 0, "nothing may be written to HOME");
}
