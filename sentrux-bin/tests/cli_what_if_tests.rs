//! End-to-end tests of `sentrux what-if` and of the critical path in text output.

use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

struct Project {
    dir: PathBuf,
}

impl Project {
    fn new(label: &str, files: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("sentrux-what-if-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (rel, content) in files {
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        Self { dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        let bin = std::env::var_os("SENTRUX_TEST_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_sentrux")));
        Command::new(bin)
            .args(args)
            .current_dir(&self.dir)
            .env("SENTRUX_SKIP_GRAMMAR_DOWNLOAD", "1")
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute sentrux")
    }

    fn what_if(&self, action: &[&str]) -> Value {
        let out = self.run(&[&["what-if", ".", "--format", "json"], action].concat());
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn text(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const RULES: &str = r#"
[[boundaries]]
from = "web/src/features/billing/**"
to = "web/src/features/orders/**"
reason = "use the shared module"
"#;
const PRICE: &str = "web/src/features/orders/price.ts";
const MOVED: &str = "web/src/features/billing/price.ts";

fn shop(label: &str) -> Project {
    Project::new(
        label,
        &[
            (".sentrux/rules.toml", RULES),
            (PRICE, "export const price = 1;\n"),
            (
                "web/src/features/billing/invoice.ts",
                "import { price } from '../orders/price';\nexport const invoice = price;\n",
            ),
        ],
    )
}

fn cyclic(label: &str) -> Project {
    Project::new(
        label,
        &[
            ("src/a.ts", "import { b } from './b';\nexport const a = () => b;\n"),
            ("src/b.ts", "import { a } from './a';\nexport const b = () => a;\n"),
            ("src/x.ts", "import { y } from './y';\nexport const x = () => y;\n"),
            ("src/y.ts", "import { z } from './z';\nexport const y = () => z;\n"),
            ("src/z.ts", "import { x } from './x';\nexport const z = () => x;\n"),
        ],
    )
}

#[test]
fn move_file_resolves_a_boundary_violation_and_changes_coupling() {
    let project = shop("move");
    let action = format!("{PRICE}:{MOVED}");
    let json = project.what_if(&["--move-file", &action]);
    assert_eq!((&json["boundary_violations_before"], &json["boundary_violations_after"]), (&1.into(), &0.into()));
    assert_eq!(json["resolved_boundary_violations"].as_array().unwrap().len(), 1);
    assert_eq!((&json["cross_module_edges_before"], &json["cross_module_edges_after"]), (&1.into(), &0.into()));
    assert!(json["coupling_after"].as_f64() < json["coupling_before"].as_f64());
    assert_eq!(json["improved"], true);

    let text = project.text(&["what-if", ".", "--move-file", &action]);
    assert!(text.contains("Boundary violations: 1 -> 0"), "{text}");
    assert!(text.contains("Resolved violations (1):"), "{text}");
    assert!(text.contains("improves architecture"), "{text}");
}

#[test]
fn move_file_refuses_an_unknown_source_and_an_existing_target() {
    let project = shop("move-refused");
    for (action, message) in [
        (format!("web/src/missing.ts:{MOVED}"), "is not among the scanned files"),
        (format!("{PRICE}:web/src/features/billing/invoice.ts"), "already exists"),
    ] {
        let out = project.run(&["what-if", ".", "--move-file", &action]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(message));
    }
}

#[test]
fn other_spellings_of_a_path_name_the_same_file() {
    let project = shop("spelling");
    // Not a source file, so the scan does not list it.
    fs::write(project.dir.join("web/src/features/billing/notes.xyz"), "notes\n").unwrap();
    for (flag, action, message) in [
        ("--move-file", format!("{PRICE}:./web/src/features/billing/invoice.ts"), "already exists"),
        ("--move-file", format!("{PRICE}:web/src/features/orders/../billing/invoice.ts"), "already exists"),
        ("--move-file", format!("{PRICE}:web/src/features/billing/notes.xyz"), "already exists"),
        ("--move-file", format!("{PRICE}:./{PRICE}"), "two different paths"),
        ("--move-file", format!("{PRICE}:../price.ts"), "outside the scan root"),
        ("--move-file", format!("{PRICE}:/price.ts"), "is absolute"),
        ("--add-edge", format!("{PRICE}:../price.ts"), "outside the scan root"),
        ("--remove-file", "../price.ts".to_string(), "outside the scan root"),
    ] {
        let out = project.run(&["what-if", ".", flag, &action]);
        assert_eq!(out.status.code(), Some(2), "{action}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(message), "{action}: {stderr}");
    }

    let json = project.what_if(&["--move-file", &format!("./{PRICE}:web//src/./features/billing/price.ts")]);
    assert_eq!(json["action_description"], format!("Move {PRICE} \u{2192} {MOVED}"));
    assert_eq!(json["improved"], true);
    // Only the case changes: on some file systems the old file is found there.
    project.what_if(&["--move-file", &format!("{PRICE}:web/src/features/orders/Price.ts")]);
}

#[test]
fn add_and_remove_edge_report_boundary_violations() {
    let project = shop("edges");
    let removed = project.what_if(&["--remove-edge", &format!("web/src/features/billing/invoice.ts:{PRICE}")]);
    assert_eq!(removed["boundary_violations_after"], 0);

    let added = project.what_if(&["--add-edge", &format!("{MOVED}:{PRICE}")]);
    assert_eq!((&added["boundary_violations_before"], &added["boundary_violations_after"]), (&1.into(), &2.into()));
    assert_eq!(added["added_boundary_violations"].as_array().unwrap().len(), 1);
    assert_eq!(added["improved"], false);
}

#[test]
fn cut_cycles_and_break_cycle_lower_the_cycle_count() {
    let project = cyclic("cycles");
    let cut = project.what_if(&["--cut-cycles"]);
    assert_eq!((&cut["cycles_before"], &cut["cycles_after"]), (&2.into(), &0.into()));
    assert_eq!(cut["cut_edges"].as_array().unwrap().len(), 2);
    assert_eq!(cut["improved"], true);
    // No rules.toml: the rules were not checked.
    assert!(cut["boundary_violations_before"].is_null());

    let text = project.text(&["what-if", ".", "--cut-cycles"]);
    assert!(text.contains("Cycles:   2 -> 0"), "{text}");
    assert!(text.contains("Cut edges (2):"), "{text}");

    let one = project.what_if(&["--break-cycle", "src/a.ts,src/b.ts"]);
    assert_eq!((&one["cycles_before"], &one["cycles_after"]), (&2.into(), &1.into()));
}

#[test]
fn check_and_diagnostics_print_the_critical_path() {
    let project = shop("critical-path");
    let expected = format!("Critical path (depth 1): web/src/features/billing/invoice.ts -> {PRICE}");
    let check = project.run(&["check", "."]);
    let check = String::from_utf8_lossy(&check.stdout);
    assert!(check.contains(&expected), "{check}");
    assert!(project.text(&["diagnostics", "."]).contains(&expected));

    let json: Value = serde_json::from_str(&project.text(&["diagnostics", ".", "--format", "json"])).unwrap();
    assert_eq!(json["summary"]["max_depth_path"].as_array().unwrap().len(), 2);
}
