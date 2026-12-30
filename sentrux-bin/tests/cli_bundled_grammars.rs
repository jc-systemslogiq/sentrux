//! Builds with the `bundled-grammars` feature must work with no plugins directory, a
//! read-only home directory and no network.
#![cfg(feature = "bundled-grammars")]

use sentrux_core::analysis::plugin::{self, PluginManifest, PluginSource};
use sentrux_core::analysis::{lang_registry, scanner};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const LANGUAGES: [&str; 15] = [
    "bash", "c", "css", "html", "java", "javascript", "lua", "powershell", "python", "rust",
    "scss", "swift", "tsx", "typescript", "vue",
];

struct Expected {
    lang: &'static str,
    file: &'static str,
    /// A function in the file. None for languages without functions.
    function: Option<&'static str>,
    /// Raw import and the file its edge points to. None if the plugin extracts no imports.
    import: Option<(&'static str, &'static str)>,
}

const fn expect(
    lang: &'static str,
    file: &'static str,
    function: Option<&'static str>,
    import: Option<(&'static str, &'static str)>,
) -> Expected {
    Expected { lang, file, function, import }
}

const EXPECTED: [Expected; 15] = [
    expect("typescript", "ts/main.ts", Some("tsMain"), Some(("./util", "ts/util.ts"))),
    expect("tsx", "tsx/App.tsx", Some("App"), Some(("./Button", "tsx/Button.tsx"))),
    expect("javascript", "js/run.js", Some("run"), Some(("./add.js", "js/add.js"))),
    expect("vue", "vue/Parent.vue", Some("greet"), Some(("./Child.vue", "vue/Child.vue"))),
    expect("python", "py/main.py", Some("py_main"), Some(("py/util", "py/util.py"))),
    expect("rust", "rs/src/lib.rs", Some("entry"), Some(("util", "rs/src/util.rs"))),
    expect("bash", "sh/start.sh", Some("start"), Some(("./common.sh", "sh/common.sh"))),
    // Files of one Swift module see each other without imports, so the edge is a call.
    expect(
        "swift",
        "Sources/App/Main.swift",
        Some("launch"),
        Some(("Foundation", "Sources/App/Greeter.swift")),
    ),
    expect("c", "c/main.c", Some("c_main"), Some(("util.h", "c/util.h"))),
    expect("css", "web/site.css", None, Some(("./base.css", "web/base.css"))),
    expect("html", "web/index.html", None, Some(("site.css", "web/site.css"))),
    expect("scss", "scss/app.scss", None, Some(("./theme.scss", "scss/theme.scss"))),
    expect(
        "java",
        "java/src/main/java/com/example/Main.java",
        Some("launchJava"),
        Some(("com/example/util/Greeter", "java/src/main/java/com/example/util/Greeter.java")),
    ),
    expect("lua", "lua/main.lua", Some("lua_main"), Some(("lua/util", "lua/util.lua"))),
    expect("powershell", "ps/Deploy.ps1", Some("Start-Deploy"), None),
];

const SOURCES: [(&str, &str); 31] = [
    ("ts/main.ts", "import { helper } from './util';\nexport function tsMain() { return helper(); }\n"),
    ("ts/util.ts", "export function helper() { return 1; }\n"),
    ("tsx/App.tsx", "import { Button } from './Button';\nexport function App() { return <Button />; }\n"),
    ("tsx/Button.tsx", "export function Button() { return <button />; }\n"),
    ("js/run.js", "import { add } from './add.js';\nexport function run() { return add(1, 2); }\n"),
    ("js/add.js", "export function add(a, b) { return a + b; }\n"),
    (
        "vue/Parent.vue",
        "<template><Child /></template>\n<script setup lang=\"ts\">\nimport Child from './Child.vue';\nfunction greet() { return 1; }\n</script>\n",
    ),
    ("vue/Child.vue", "<template><p /></template>\n<script>\nfunction label() { return 'x'; }\n</script>\n"),
    ("py/main.py", "from py.util import helper\n\ndef py_main():\n    return helper()\n"),
    ("py/util.py", "def helper():\n    return 1\n"),
    ("rs/src/lib.rs", "mod util;\npub fn entry() -> u32 { util::value() }\n"),
    ("rs/src/util.rs", "pub fn value() -> u32 { 1 }\n"),
    ("sh/start.sh", "#!/bin/bash\nsource ./common.sh\nstart() { log hi; }\n"),
    ("sh/common.sh", "log() { echo \"$1\"; }\n"),
    ("Sources/App/Main.swift", "import Foundation\nfunc launch() -> Int { return makeGreeting() }\n"),
    ("Sources/App/Greeter.swift", "func makeGreeting() -> Int { return 1 }\n"),
    ("c/main.c", "#include <stdio.h>\n#include \"util.h\"\nint c_main(void) { return c_util(); }\n"),
    ("c/util.h", "int c_util(void);\n"),
    ("web/index.html", "<!DOCTYPE html>\n<html><head><link rel=\"stylesheet\" href=\"site.css\"></head><body><p>Hi</p></body></html>\n"),
    ("web/site.css", "@import \"./base.css\";\nbody { color: red; }\n"),
    ("web/base.css", "p { margin: 0; }\n"),
    ("scss/app.scss", "@import \"./theme.scss\";\n.card { color: $accent; &:hover { @include lift; } }\n"),
    ("scss/theme.scss", "$accent: #333;\n@mixin lift { top: 1px; }\n"),
    (
        "java/src/main/java/com/example/Main.java",
        "package com.example;\nimport com.example.util.Greeter;\npublic class Main { int launchJava() { return Greeter.greet(); } }\n",
    ),
    (
        "java/src/main/java/com/example/util/Greeter.java",
        "package com.example.util;\npublic class Greeter { public static int greet() { return 1; } }\n",
    ),
    ("lua/main.lua", "local util = require(\"lua/util\")\nfunction lua_main() return util.value() end\n"),
    ("lua/util.lua", "local M = {}\nfunction M.value() return 1 end\nreturn M\n"),
    ("ps/Deploy.ps1", ". ./Common.ps1\nfunction Start-Deploy { param([string]$Name) if ($Name) { Write-Log $Name } }\n"),
    ("ps/Common.ps1", "function Write-Log($Text) { Write-Output $Text }\nclass LogEntry { [string]$Text }\n"),
    ("ps/Module.psd1", "@{ ModuleVersion = '1.0' }\n"),
    // Not a git repository, so language ignore lists apply. None of them may drop lib/.
    ("lib/shared.ts", "export function shared() { return 1; }\n"),
];

/// Temp directory holding a project, a read-only home and the path of a missing plugins dir.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "sentrux_bundled_{label}_{}_{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let sandbox = Self { root };
        for (rel, content) in SOURCES {
            sandbox.write(&format!("project/{rel}"), content);
        }
        sandbox.write("project/.sentrux/rules.toml", "[constraints]\nmax_cycles = 0\n");
        fs::create_dir_all(sandbox.home()).unwrap();
        sandbox.set_home_read_only(true);
        sandbox
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn project(&self) -> PathBuf {
        self.root.join("project")
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn missing_plugins(&self) -> PathBuf {
        self.root.join("no-such-plugins")
    }

    fn set_home_read_only(&self, read_only: bool) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if read_only { 0o555 } else { 0o755 };
            fs::set_permissions(self.home(), fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = read_only;
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_sentrux"));
        cmd.args(args)
            .current_dir(self.project())
            .env("HOME", self.home())
            .env("SENTRUX_PLUGINS_DIR", self.missing_plugins())
            .env_remove("SENTRUX_DEBUG");
        cmd
    }

    fn commit_project(&self) {
        for args in [&["init", "-q"][..], &["add", "-A"], &["commit", "-q", "-m", "initial"]] {
            let status = Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .current_dir(self.project())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
    }

    fn run_ok(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{args:?} failed\nstdout: {stdout}\nstderr: {stderr}");
        assert_eq!(stderr, "", "{args:?} must not warn");
        stdout
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        self.set_home_read_only(false);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The only test that loads the registry in this process, so it alone sets the variable.
#[test]
fn every_bundled_language_compiles_its_query_and_yields_functions_imports_and_edges() {
    let sandbox = Sandbox::new("scan");
    std::env::set_var("SENTRUX_PLUGINS_DIR", sandbox.missing_plugins());

    let (plugins, errors) = plugin::load_all_plugins();
    assert!(errors.is_empty(), "{errors:?}");
    let mut names: Vec<&str> = plugins.iter().map(|p| p.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, LANGUAGES);
    for p in &plugins {
        assert_eq!(p.source, PluginSource::Bundled);
        tree_sitter::Query::new(&p.grammar, &p.query_src)
            .unwrap_or_else(|e| panic!("{}: tags.scm does not compile: {e:?}", p.name));
    }
    assert!(lang_registry::failed_plugins().is_empty());

    let limits = scanner::common::ScanLimits {
        max_file_size_kb: 1024,
        max_parse_size_kb: 1024,
        max_call_targets: 5,
    };
    let result =
        scanner::scan_directory(sandbox.project().to_str().unwrap(), None, None, &limits, None)
            .unwrap();
    assert_eq!(result.coverage.files_parsed, SOURCES.len());

    let files = sentrux_core::core::snapshot::flatten_files_ref(&result.snapshot.root);
    for Expected { lang, file: path, function, import } in EXPECTED {
        let file = files.iter().find(|f| f.path == path).unwrap_or_else(|| panic!("no {path}"));
        assert_eq!(file.lang, lang);
        let sa = file.sa.as_ref().unwrap_or_else(|| panic!("{path} was not parsed"));
        if let Some(function) = function {
            let functions = sa.functions.as_deref().unwrap_or_default();
            assert!(functions.iter().any(|f| f.n == function), "{path}: {functions:?}");
        }
        let Some((import, target)) = import else { continue };
        let imports = sa.imp.as_deref().unwrap_or_default();
        assert!(imports.iter().any(|i| i == import), "{path}: {imports:?}");
        let has_edge = if lang == "swift" {
            result.snapshot.call_graph.iter().any(|e| e.from_file == path && e.to_file == target)
        } else {
            result.snapshot.import_graph.iter().any(|e| e.from_file == path && e.to_file == target)
        };
        assert!(has_edge, "{lang}: no edge {path} -> {target}");
    }
}

#[test]
fn cli_works_without_a_plugins_directory_and_writes_none() {
    let sandbox = Sandbox::new("cli");

    let list = sandbox.run_ok(&["plugin", "list"]);
    for lang in LANGUAGES {
        let line = list.lines().find(|l| l.trim_start().starts_with(&format!("{lang} v")));
        assert!(line.is_some_and(|l| l.ends_with("(bundled)")), "{lang}: {list}");
    }
    assert!(!list.contains("(error)"), "{list}");

    sandbox.run_ok(&["check", "."]);
    sandbox.run_ok(&["gate", "--save", "."]);
    sandbox.run_ok(&["gate", "."]);
    sandbox.run_ok(&["debt", "--format", "json", "."]);
    sandbox.run_ok(&["diagnostics", "."]);

    let report = sandbox.run_ok(&["check", "--format", "json", "."]);
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    let scanned = report["coverage"]["languages"].as_object().unwrap();
    assert_eq!(scanned.keys().collect::<Vec<_>>(), LANGUAGES);
    for (lang, coverage) in scanned {
        assert_eq!(coverage["grammar_loaded"], true, "{lang}: {coverage}");
        assert_eq!(coverage["parsed"], coverage["found"], "{lang}: {coverage}");
    }

    sandbox.commit_project();
    sandbox.run_ok(&["compare", "--base", "HEAD"]);

    // Same commands with the default plugins location, below the read-only home.
    for args in [&["plugin", "list"][..], &["check", "."][..]] {
        let out = sandbox.command(args).env_remove("SENTRUX_PLUGINS_DIR").output().unwrap();
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{args:?}: {stdout}{stderr}");
    }

    assert!(!sandbox.missing_plugins().exists());
    assert_eq!(fs::read_dir(sandbox.home()).unwrap().count(), 0, "home must stay empty");
}

#[test]
fn a_writable_home_gets_no_plugins_directory() {
    let sandbox = Sandbox::new("writable_home");
    sandbox.set_home_read_only(false);
    for args in [&["plugin", "list"][..], &["check", "."][..]] {
        let out = sandbox.command(args).env_remove("SENTRUX_PLUGINS_DIR").output().unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", text(&out));
    }
    assert!(!sandbox.home().join(".sentrux").exists());
}

#[test]
fn a_language_that_is_not_bundled_still_fails_closed() {
    let sandbox = Sandbox::new("unbundled");
    sandbox.write("project/go/main.go", "package main\nfunc main() {}\n");
    let out = sandbox.command(&["check", "."]).output().unwrap();
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(stderr.contains("missing grammar(s)") && stderr.contains("go"), "{stderr}");
}

/// Run a command against `plugins`; returns its exit status, stdout and stderr.
fn run_with_plugins(sandbox: &Sandbox, plugins: &Path, args: &[&str]) -> (bool, String, String) {
    let out = sandbox.command(args).env("SENTRUX_PLUGINS_DIR", plugins).output().unwrap();
    let (stdout, stderr) = text(&out);
    (out.status.success(), stdout, stderr)
}

fn grammar_path(plugins: &Path, lang: &str) -> PathBuf {
    let dir = plugins.join(lang).join("grammars");
    fs::create_dir_all(&dir).unwrap();
    dir.join(PluginManifest::grammar_filename())
}

#[test]
fn a_config_without_a_grammar_binary_keeps_the_bundled_grammar() {
    let sandbox = Sandbox::new("config_only");
    let plugins = sandbox.root.join("plugins");
    let (synced, _, stderr) = run_with_plugins(&sandbox, &plugins, &["plugin", "sync"]);
    assert!(synced, "{stderr}");
    assert!(plugins.join("rust/plugin.toml").is_file());

    let (_, list, _) = run_with_plugins(&sandbox, &plugins, &["plugin", "list"]);
    for lang in LANGUAGES {
        let line = list.lines().find(|l| l.trim_start().starts_with(&format!("{lang} v")));
        assert!(line.is_some_and(|l| l.ends_with("(bundled)")), "{lang}: {list}");
    }
    let (passed, _, stderr) = run_with_plugins(&sandbox, &plugins, &["check", "."]);
    assert!(passed && stderr.is_empty(), "{stderr}");
}

/// `gate` and `compare` need a baseline and a commit, so create both before breaking the plugin.
fn assert_strict_commands_fail_closed_for_rust(label: &str, install: impl Fn(&Path)) {
    let sandbox = Sandbox::new(label);
    let plugins = sandbox.root.join("plugins");
    sandbox.run_ok(&["gate", "--save", "."]);
    sandbox.commit_project();
    sandbox.run_ok(&["gate", "."]);
    sandbox.run_ok(&["compare", "--base", "HEAD"]);

    install(&grammar_path(&plugins, "rust"));
    for args in [
        &["check", "."][..],
        &["gate", "."],
        &["gate", "--save", "."],
        &["compare", "--base", "HEAD"],
        &["debt", "--format", "json", "."],
    ] {
        let (passed, stdout, stderr) = run_with_plugins(&sandbox, &plugins, args);
        assert!(!passed, "{label} {args:?} must fail\n{stdout}");
        assert!(stderr.contains("rust"), "{label} {args:?}: {stderr}");
    }

    let (_, report, _) = run_with_plugins(&sandbox, &plugins, &["check", "--format", "json", "."]);
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["passed"], false);
    let missing = report["coverage"]["missing_grammars"].as_array().unwrap();
    assert_eq!(missing.len(), 1, "{label}: {report}");
    assert_eq!(missing[0]["language"], "rust");
    assert_eq!(report["coverage"]["languages"]["python"]["parsed"], 2);

    let (_, list, _) = run_with_plugins(&sandbox, &plugins, &["plugin", "list"]);
    assert!(list.contains("(error)") && !list.contains("rust v"), "{label}: {list}");
}

#[test]
fn a_corrupt_override_fails_closed() {
    assert_strict_commands_fail_closed_for_rust("corrupt", |grammar| {
        fs::write(grammar, b"not-a-shared-library").unwrap();
    });
}

#[cfg(unix)]
#[test]
fn a_dangling_override_symlink_fails_closed() {
    assert_strict_commands_fail_closed_for_rust("dangling", |grammar| {
        std::os::unix::fs::symlink("/nonexistent/grammar", grammar).unwrap();
    });
}

#[test]
fn a_broken_override_declared_display_only_still_fails_closed() {
    assert_strict_commands_fail_closed_for_rust("display_only", |grammar| {
        fs::write(grammar, b"not-a-shared-library").unwrap();
        let dir = grammar.parent().unwrap().parent().unwrap();
        fs::create_dir_all(dir.join("queries")).unwrap();
        fs::write(dir.join("queries/tags.scm"), "").unwrap();
        fs::write(
            dir.join("plugin.toml"),
            "[plugin]\nname = \"rust\"\ndisplay_name = \"Rust\"\nversion = \"9.9.9\"\nextensions = [\"rs\"]\n\
             [grammar]\nsource = \"\"\nref = \"\"\nabi_version = 14\n[queries]\ncapabilities = []\n",
        )
        .unwrap();
    });
}

/// Compile the vendored Vue grammar as a shared library, to install it as a plugin.
#[cfg(unix)]
fn build_vue_grammar(dest: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sentrux-core/vendor/tree-sitter-vue/src");
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-w", "-I"])
        .arg(&src)
        .args([src.join("parser.c"), src.join("scanner.c")])
        .arg("-o")
        .arg(dest)
        .status()
        .expect("a C compiler is needed to build this crate");
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn an_installed_plugin_uses_its_own_config_and_falls_back_to_the_embedded_one() {
    let sandbox = Sandbox::new("own_config");
    let plugins = sandbox.root.join("plugins");
    build_vue_grammar(&grammar_path(&plugins, "vue"));

    // Only a grammar binary: the embedded config is used.
    let (_, list, _) = run_with_plugins(&sandbox, &plugins, &["plugin", "list"]);
    assert!(list.lines().any(|l| l == "  vue v0.2.0 [vue] — Vue"), "{list}");
    let (passed, _, stderr) = run_with_plugins(&sandbox, &plugins, &["check", "."]);
    assert!(passed, "{stderr}");

    // A plugin.toml on disk replaces the embedded one.
    let dir = plugins.join("vue");
    let (_, embedded, query) = plugin::embedded::EMBEDDED_PLUGINS
        .iter()
        .find(|(name, _, _)| *name == "vue")
        .unwrap();
    fs::write(dir.join("plugin.toml"), embedded.replace("0.2.0", "9.9.9")).unwrap();
    fs::create_dir_all(dir.join("queries")).unwrap();
    fs::write(dir.join("queries/tags.scm"), query).unwrap();
    let (_, list, _) = run_with_plugins(&sandbox, &plugins, &["plugin", "list"]);
    assert!(list.lines().any(|l| l == "  vue v9.9.9 [vue] — Vue"), "{list}");

    // So does a tags.scm: one that does not fit the grammar is reported, not replaced.
    fs::write(dir.join("queries/tags.scm"), "(no_such_node) @definition.module").unwrap();
    let (_, list, _) = run_with_plugins(&sandbox, &plugins, &["plugin", "list"]);
    assert!(list.contains("no_such_node"), "{list}");
    let (passed, _, stderr) = run_with_plugins(&sandbox, &plugins, &["check", "."]);
    assert!(!passed && stderr.contains("vue"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn stale_home_plugins_are_ignored_unless_env_var_is_set() {
    let sandbox = Sandbox::new("ignore_home_plugins");
    sandbox.set_home_read_only(false);
    let home_plugins = sandbox.home().join(".sentrux").join("plugins");

    // Populate ~/.sentrux/plugins with both a corrupt override (rust) and a compiled
    // stale plugin with altered metadata and broken queries (vue).
    fs::write(grammar_path(&home_plugins, "rust"), b"not-a-shared-library").unwrap();
    build_vue_grammar(&grammar_path(&home_plugins, "vue"));
    let vue_dir = home_plugins.join("vue");
    let (_, embedded, _) = plugin::embedded::EMBEDDED_PLUGINS
        .iter()
        .find(|(name, _, _)| *name == "vue")
        .unwrap();
    fs::write(vue_dir.join("plugin.toml"), embedded.replace("0.2.0", "9.9.9")).unwrap();
    fs::create_dir_all(vue_dir.join("queries")).unwrap();
    fs::write(vue_dir.join("queries/tags.scm"), "(no_such_node) @definition.module").unwrap();

    // Unset or blank SENTRUX_PLUGINS_DIR ignores ~/.sentrux/plugins completely.
    for env_val in [None, Some(""), Some("   ")] {
        let mut list_cmd = sandbox.command(&["plugin", "list"]);
        let mut check_cmd = sandbox.command(&["check", "."]);
        match env_val {
            None => {
                list_cmd.env_remove("SENTRUX_PLUGINS_DIR");
                check_cmd.env_remove("SENTRUX_PLUGINS_DIR");
            }
            Some(v) => {
                list_cmd.env("SENTRUX_PLUGINS_DIR", v);
                check_cmd.env("SENTRUX_PLUGINS_DIR", v);
            }
        }
        let list_out = list_cmd.output().unwrap();
        let (list_stdout, list_stderr) = text(&list_out);
        assert!(list_out.status.success(), "{env_val:?}: {list_stdout}{list_stderr}");
        assert!(list_stdout.contains("Plugin directory: (none)"), "{list_stdout}");
        assert!(!list_stdout.contains("(error)") && !list_stdout.contains("9.9.9"), "{list_stdout}");
        for lang in LANGUAGES {
            let line = list_stdout.lines().find(|l| l.trim_start().starts_with(&format!("{lang} v")));
            assert!(line.is_some_and(|l| l.ends_with("(bundled)")), "{lang}: {list_stdout}");
        }

        let check_out = check_cmd.output().unwrap();
        let (check_stdout, check_stderr) = text(&check_out);
        assert!(check_out.status.success(), "{env_val:?}: {check_stdout}{check_stderr}");
        assert_eq!(check_stderr, "", "{env_val:?}: unexpected stderr");
    }

    // Explicitly setting SENTRUX_PLUGINS_DIR still loads that directory and fails closed.
    let (passed, _, stderr) = run_with_plugins(&sandbox, &home_plugins, &["check", "."]);
    assert!(!passed && stderr.contains("rust") && stderr.contains("vue"), "{stderr}");
}

#[cfg(not(feature = "gui"))]
#[test]
fn opening_the_gui_reports_missing_support_and_exits_2() {
    let sandbox = Sandbox::new("no_gui");
    for args in [&[][..], &["scan", "."][..]] {
        let out = sandbox.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let (_, stderr) = text(&out);
        assert!(stderr.contains("built without GUI support"), "{args:?}: {stderr}");
    }
}
