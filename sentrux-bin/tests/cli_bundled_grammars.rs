//! Builds with the `bundled-grammars` feature must work with no plugins directory, a
//! read-only home directory and no network.
#![cfg(feature = "bundled-grammars")]

use sentrux_core::analysis::plugin::{self, PluginManifest, PluginSource};
use sentrux_core::analysis::{lang_registry, scanner};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

const LANGUAGES: [&str; 8] =
    ["bash", "javascript", "python", "rust", "swift", "tsx", "typescript", "vue"];

/// (language, importing file, function in it, raw import, file its edge points to)
const EXPECTED: [(&str, &str, &str, &str, &str); 8] = [
    ("typescript", "ts/main.ts", "tsMain", "./util", "ts/util.ts"),
    ("tsx", "tsx/App.tsx", "App", "./Button", "tsx/Button.tsx"),
    ("javascript", "js/run.js", "run", "./add.js", "js/add.js"),
    ("vue", "vue/Parent.vue", "greet", "./Child.vue", "vue/Child.vue"),
    ("python", "py/main.py", "py_main", "py/util", "py/util.py"),
    ("rust", "rs/src/lib.rs", "entry", "util", "rs/src/util.rs"),
    ("bash", "sh/start.sh", "start", "./common.sh", "sh/common.sh"),
    // Files of one Swift module see each other without imports, so the edge is a call.
    ("swift", "Sources/App/Main.swift", "launch", "Foundation", "Sources/App/Greeter.swift"),
];

const SOURCES: [(&str, &str); 17] = [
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
    for (lang, path, function, import, target) in EXPECTED {
        let file = files.iter().find(|f| f.path == path).unwrap_or_else(|| panic!("no {path}"));
        assert_eq!(file.lang, lang);
        let sa = file.sa.as_ref().unwrap_or_else(|| panic!("{path} was not parsed"));
        let functions = sa.functions.as_deref().unwrap_or_default();
        assert!(functions.iter().any(|f| f.n == function), "{path}: {functions:?}");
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
fn installed_plugin_configs_and_broken_overrides_fall_back_to_the_bundled_grammar() {
    let sandbox = Sandbox::new("override");
    let plugins = sandbox.root.join("plugins");
    let run = |args: &[&str]| {
        let out = sandbox.command(args).env("SENTRUX_PLUGINS_DIR", &plugins).output().unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", text(&out));
        text(&out)
    };

    // A config without a grammar binary, as written by `plugin sync`, overrides nothing.
    fs::create_dir_all(plugins.join("rust/grammars")).unwrap();
    let (list, _) = run(&["plugin", "list"]);
    assert!(list.contains("(bundled)") && !list.contains("(error)"), "{list}");
    assert_eq!(run(&["check", "."]).1, "");

    // A grammar that cannot be loaded is reported, and the bundled one is used.
    let grammar: &Path = &plugins.join("rust/grammars").join(PluginManifest::grammar_filename());
    fs::write(grammar, b"not-a-shared-library").unwrap();
    let (list, _) = run(&["plugin", "list"]);
    assert!(list.contains("(error)"), "{list}");
    let (_, warning) = run(&["check", "."]);
    assert!(warning.contains("using the bundled rust grammar"), "{warning}");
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
