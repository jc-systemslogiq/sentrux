//! Oracle tests for the source-code parser (`analysis::parser`).
//!
//! Each test feeds known source code in a specific language (Python, Rust,
//! TypeScript, Go, Java, C/C++) to `parse_bytes` and asserts exact counts
//! of functions, classes, imports, and other structural elements. These
//! serve as regression guards for the tree-sitter extraction logic.
//! Key property: known input must always produce known output (oracle test).

#[cfg(test)]
mod tests {
    use crate::analysis::parser::parse_bytes;

    // ---- Oracle tests: known code -> expected counts ----

    #[test]
    fn oracle_python() {
        let code = br#"
import os
from collections import defaultdict

class Animal:
    def __init__(self, name):
        self.name = name
    def speak(self):
        pass

class Dog(Animal):
    def speak(self):
        return "Woof"

def greet(name):
    print(f"Hello {name}")

def main():
    dog = Dog("Rex")
    dog.speak()
    greet("World")
"#;
        let sa = parse_bytes(code, "python").expect("python parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // __init__, speak (Animal), speak (Dog), greet, main = 5
        assert_eq!(fns.len(), 5, "expected 5 functions, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no classes");
        assert_eq!(cls.len(), 2, "expected 2 classes, got {:?}", cls);
        let imp = sa.imp.as_ref().expect("no imports");
        assert!(imp.len() >= 1, "expected at least 1 import, got {:?}", imp);
        // Calls are distributed to their containing functions via func.co
        let func_call_count: usize = fns.iter()
            .map(|f| f.co.as_ref().map_or(0, |c| c.len()))
            .sum();
        let module_call_count = sa.co.as_ref().map_or(0, |c| c.len());
        assert!(func_call_count + module_call_count >= 2,
            "expected at least 2 calls total, got {} in funcs + {} module-level", func_call_count, module_call_count);
    }

    #[test]
    fn python_dotted_imports_normalized() {
        let code = br#"
from orderflow_ml.config import load_instrument_config
from orderflow_ml.utils.symbol_utils import extract_root_symbol
import os.path
"#;
        let sa = parse_bytes(code, "python").expect("python parse failed");
        let imp = sa.imp.as_ref().expect("no imports");
        // Parser now normalizes dots->slashes for Python (language-aware). [ref:daa66d13]
        assert!(imp.iter().any(|i| i == "orderflow_ml/config"),
            "expected 'orderflow_ml/config', got {:?}", imp);
        assert!(imp.iter().any(|i| i == "orderflow_ml/utils/symbol_utils"),
            "expected 'orderflow_ml/utils/symbol_utils', got {:?}", imp);
    }

    #[test]
    fn oracle_javascript() {
        let code = br#"
import React from 'react';

class Button {
    render() {
        return null;
    }
}

function handleClick(e) {
    console.log(e);
    fetch('/api');
}

function main() {
    handleClick(null);
}
"#;
        let sa = parse_bytes(code, "javascript").expect("js parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // render, handleClick, main = 3
        assert_eq!(fns.len(), 3, "expected 3 functions, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no classes");
        assert_eq!(cls.len(), 1, "expected 1 class");
        assert!(sa.imp.is_some(), "expected imports");
        // Calls are distributed to containing functions -- check func.co
        let func_call_count: usize = fns.iter()
            .map(|f| f.co.as_ref().map_or(0, |c| c.len()))
            .sum();
        let module_call_count = sa.co.as_ref().map_or(0, |c| c.len());
        assert!(func_call_count + module_call_count > 0,
            "expected at least 1 call, got {} in funcs + {} module-level", func_call_count, module_call_count);
    }

    #[test]
    fn oracle_rust() {
        let code = br#"
use std::collections::HashMap;

struct Config {
    name: String,
}

impl Config {
    fn new(name: &str) -> Self {
        Self { name: name.to_string() }
    }
    fn display(&self) {
        println!("{}", self.name);
    }
}

fn main() {
    let c = Config::new("test");
    c.display();
}
"#;
        let sa = parse_bytes(code, "rust").expect("rust parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // new, display, main = 3
        assert_eq!(fns.len(), 3, "expected 3 functions, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no classes");
        // struct Config = 1 (impl blocks are reference.implementation, not class defs)
        assert_eq!(cls.len(), 1, "expected 1 class-like item, got {:?}", cls);
        assert!(sa.imp.is_some(), "expected imports");
    }

    #[test]
    fn rust_mod_declarations_captured_as_imports() {
        let code = br#"
pub mod state;
pub mod channels;
mod helpers;
use crate::analysis::FileNode;

fn main() {}
"#;
        let sa = parse_bytes(code, "rust").expect("rust parse failed");
        let imports = sa.imp.expect("expected imports from mod declarations");
        eprintln!("mod imports captured: {:?}", imports);
        assert!(imports.iter().any(|i| i == "state"),
            "expected 'state' from `pub mod state;`, got {:?}", imports);
        assert!(imports.iter().any(|i| i == "channels"),
            "expected 'channels' from `pub mod channels;`, got {:?}", imports);
        assert!(imports.iter().any(|i| i == "helpers"),
            "expected 'helpers' from `mod helpers;`, got {:?}", imports);
    }

    #[test]
    fn rust_use_tree_braces() {
        // use crate::models::episode::{Episode, Injection} -> module path "crate::models::episode"
        // use crate::models::{episode, primitive}           -> two modules
        let code = br#"
use crate::models::episode::{Episode, Injection};
use crate::models::{episode, primitive};
use std::collections::HashMap;
use anyhow::{Context, Result};

fn main() {}
"#;
        let sa = parse_bytes(code, "rust").expect("rust parse failed");
        let imports = sa.imp.expect("expected imports");
        // After normalization (:: -> /), should contain:
        //   "crate/models/episode"  (from first use -- stripped {Episode, Injection})
        //   "crate/models/episode"  (from second use -- expanded submodule, deduped)
        //   "crate/models/primitive"(from second use -- expanded submodule)
        //   "std/collections/HashMap" (no braces)
        //   "anyhow"               (stripped {Context, Result})
        assert!(imports.contains(&"crate/models/episode".to_string()),
            "missing crate/models/episode, got {:?}", imports);
        assert!(imports.contains(&"crate/models/primitive".to_string()),
            "missing crate/models/primitive, got {:?}", imports);
        assert!(imports.contains(&"std/collections/HashMap".to_string()),
            "missing std/collections/HashMap, got {:?}", imports);
        assert!(imports.contains(&"anyhow".to_string()),
            "missing anyhow, got {:?}", imports);
        // Should NOT contain raw language syntax
        assert!(!imports.iter().any(|i| i.contains('{') || i.contains("::")),
            "imports should be normalized (no braces or ::), got {:?}", imports);
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn oracle_go() {
        let code = br#"
package main

import "fmt"

type Server struct {
    host string
}

func (s *Server) Start() {
    fmt.Println("starting", s.host)
}

func NewServer(host string) *Server {
    return &Server{host: host}
}

func main() {
    s := NewServer("localhost")
    s.Start()
}
"#;
        let sa = parse_bytes(code, "go").expect("go parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // Start (method), NewServer, main = 3
        assert_eq!(fns.len(), 3, "expected 3 functions, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no classes");
        assert_eq!(cls.len(), 1, "expected 1 type decl");
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn go_grouped_imports_extracted() {
        let code = br#"
package main

import (
    "context"
    "fmt"
    "net/http"

    "github.com/slush-dev/phonevault/internal/config"
    "github.com/slush-dev/phonevault/internal/handler"
)

func main() {}
"#;
        let sa = parse_bytes(code, "go").expect("go parse failed");
        let imports = sa.imp.expect("expected imports");
        assert!(imports.contains(&"context".to_string()), "missing context, got {:?}", imports);
        assert!(imports.contains(&"fmt".to_string()), "missing fmt, got {:?}", imports);
        assert!(imports.contains(&"net/http".to_string()), "missing net/http, got {:?}", imports);
        assert!(imports.contains(&"github.com/slush-dev/phonevault/internal/config".to_string()),
            "missing internal/config, got {:?}", imports);
        assert!(imports.contains(&"github.com/slush-dev/phonevault/internal/handler".to_string()),
            "missing internal/handler, got {:?}", imports);
        assert_eq!(imports.len(), 5, "expected 5 imports, got {:?}", imports);
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn go_aliased_imports_only_extract_paths() {
        let code = br#"
package main

import (
    "fmt"
    cfg "github.com/slush-dev/phonevault/internal/config"
    _ "github.com/lib/pq"
    . "github.com/onsi/gomega"
)

func main() {}
"#;
        let sa = parse_bytes(code, "go").expect("go parse failed");
        let imports = sa.imp.expect("expected imports");
        // Only quoted paths should be extracted — aliases (cfg, _, .) are skipped
        assert!(imports.contains(&"fmt".to_string()), "missing fmt");
        assert!(imports.contains(&"github.com/slush-dev/phonevault/internal/config".to_string()),
            "missing config path");
        assert!(imports.contains(&"github.com/lib/pq".to_string()), "missing pq");
        assert!(imports.contains(&"github.com/onsi/gomega".to_string()), "missing gomega");
        assert!(!imports.iter().any(|i| i == "cfg"), "alias 'cfg' should not be in imports");
        assert_eq!(imports.len(), 4, "expected 4 imports, got {:?}", imports);
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn oracle_java() {
        let code = br#"
import java.util.List;
import java.util.ArrayList;

public class App {
    public App() {}
    public void run() {
        List<String> items = new ArrayList<>();
        items.add("hello");
        System.out.println(items);
    }
    public static void main(String[] args) {
        App app = new App();
        app.run();
    }
}
"#;
        let sa = parse_bytes(code, "java").expect("java parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // App (constructor), run, main = 3
        assert_eq!(fns.len(), 3, "expected 3 methods, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no classes");
        assert_eq!(cls.len(), 1, "expected 1 class");
        assert!(sa.imp.is_some(), "expected imports");
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn oracle_c() {
        let code = br#"
#include <stdio.h>
#include "mylib.h"

struct Point {
    int x;
    int y;
};

void print_point(struct Point p) {
    printf("(%d, %d)\n", p.x, p.y);
}

int main() {
    struct Point p = {1, 2};
    print_point(p);
    return 0;
}
"#;
        let sa = parse_bytes(code, "c").expect("c parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // print_point, main = 2
        assert_eq!(fns.len(), 2, "expected 2 functions, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no structs");
        assert_eq!(cls.len(), 1, "expected 1 struct");
        let imp = sa.imp.as_ref().expect("no imports");
        assert_eq!(imp.len(), 2, "expected 2 includes, got {:?}", imp);
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn oracle_cpp() {
        let code = br#"
#include <iostream>
#include <string>

class Greeter {
public:
    void greet(const std::string& name) {
        std::cout << "Hello " << name << std::endl;
    }
};

int main() {
    Greeter g;
    g.greet("world");
    return 0;
}
"#;
        let sa = parse_bytes(code, "cpp").expect("cpp parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // greet, main = 2
        assert_eq!(fns.len(), 2, "expected 2 functions, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no classes");
        assert_eq!(cls.len(), 1, "expected 1 class");
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn oracle_csharp() {
        let code = br#"
using System;
using System.Collections.Generic;

public class Calculator {
    public Calculator() {}
    public int Add(int a, int b) {
        return a + b;
    }
    public static void Main(string[] args) {
        var calc = new Calculator();
        Console.WriteLine(calc.Add(1, 2));
    }
}
"#;
        let sa = parse_bytes(code, "csharp").expect("csharp parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        // Calculator (constructor), Add, Main = 3
        assert_eq!(fns.len(), 3, "expected 3 methods, got {:?}", fns);
        let cls = sa.cls.as_ref().expect("no classes");
        assert_eq!(cls.len(), 1, "expected 1 class");
        assert!(sa.imp.is_some(), "expected using directives");
    }

    #[test]
    fn oracle_bash() {
        let code = br#"
#!/bin/bash

greet() {
    echo "Hello $1"
}

cleanup() {
    rm -rf /tmp/test
}

greet "world"
cleanup
ls -la
"#;
        let sa = parse_bytes(code, "bash").expect("bash parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        assert_eq!(fns.len(), 2, "expected 2 functions, got {:?}", fns);
        let all_calls: Vec<String> = fns.iter()
            .flat_map(|f| f.co.iter().flat_map(|c| c.iter().cloned()))
            .chain(sa.co.iter().flat_map(|c| c.iter().cloned()))
            .collect();
        assert!(all_calls.len() >= 3, "expected at least 3 commands, got {:?}", all_calls);
    }

    #[test]
    fn bash_source_imports() {
        let code = br#"
#!/bin/bash

source ./lib/utils.sh
. ./config.sh
source '/path/to/helpers.sh'

# source ./commented_out.sh
echo "source ./not_real.sh"

# Variable paths are skipped (can't resolve statically)
source $DIR/dynamic.sh

greet() {
    echo "Hello"
}

greet
ls -la
"#;
        let sa = parse_bytes(code, "bash").expect("bash parse failed");
        let imports = sa.imp.as_ref().expect("no imports");
        // Should capture: ./lib/utils.sh, ./config.sh, /path/to/helpers.sh
        // Should NOT capture: commented_out.sh, not_real.sh, $DIR/dynamic.sh
        assert_eq!(imports.len(), 3, "expected 3 imports, got {:?}", imports);
        assert!(imports.contains(&"./lib/utils.sh".to_string()));
        assert!(imports.contains(&"./config.sh".to_string()));
        assert!(imports.contains(&"/path/to/helpers.sh".to_string()));

        // Functions and calls should still work
        let fns = sa.functions.as_ref().expect("no functions");
        assert_eq!(fns.len(), 1, "expected 1 function");
        assert_eq!(fns[0].n, "greet");
    }

    #[test]
    fn bash_install_sh_calls() {
        // Real-world: install.sh with internal function calls but no source imports
        let code = br#"
#!/usr/bin/env bash
set -euo pipefail

detect_platform() {
    echo "darwin-arm64"
}

build_from_source() {
    cargo build --release
}

install_binary() {
    local platform="$1"
    build_from_source
}

main() {
    local platform
    platform="$(detect_platform)"
    install_binary "$platform"
}

main "$@"
"#;
        let sa = parse_bytes(code, "bash").expect("bash parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        let fn_names: Vec<&str> = fns.iter().map(|f| f.n.as_str()).collect();
        assert_eq!(fns.len(), 4, "expected 4 functions, got {:?}", fn_names);

        // Calls inside functions go to func.co; module-level calls stay in sa.co
        let all_calls: Vec<String> = fns.iter()
            .flat_map(|f| f.co.iter().flat_map(|c| c.iter().cloned()))
            .chain(sa.co.iter().flat_map(|c| c.iter().cloned()))
            .collect();
        assert!(all_calls.contains(&"build_from_source".to_string()), "missing build_from_source call, got {:?}", all_calls);
        assert!(all_calls.contains(&"detect_platform".to_string()), "missing detect_platform call, got {:?}", all_calls);
        assert!(all_calls.contains(&"install_binary".to_string()), "missing install_binary call, got {:?}", all_calls);
        assert!(all_calls.contains(&"main".to_string()), "missing main call, got {:?}", all_calls);

        // No source/. imports
        assert!(sa.imp.is_none() || sa.imp.as_ref().unwrap().is_empty(), "should have no imports");
    }

    #[test]
    fn qualified_symbols_capture_enclosing_scopes() {
        // TypeScript: class methods + nested arrow helper + top-level function
        let ts_code = br#"
export class AlphaService {
    run() {
        const helper = () => 1;
        return helper();
    }
}
export class BetaService {
    run() {
        return 2;
    }
}
export function topLevel() {
    return 3;
}
"#;
        let ts_sa = parse_bytes(ts_code, "typescript").expect("ts parse failed");
        let ts_fns = ts_sa.functions.as_ref().expect("no ts functions");
        let ts_qns: Vec<(&str, Option<&str>)> = ts_fns
            .iter()
            .map(|f| (f.n.as_str(), f.qn.as_deref()))
            .collect();
        assert!(
            ts_qns.contains(&("run", Some("AlphaService::run"))),
            "missing AlphaService::run, got {:?}",
            ts_qns
        );
        assert!(
            ts_qns.contains(&("helper", Some("AlphaService::run::helper"))),
            "missing AlphaService::run::helper, got {:?}",
            ts_qns
        );
        assert!(
            ts_qns.contains(&("run", Some("BetaService::run"))),
            "missing BetaService::run, got {:?}",
            ts_qns
        );
        assert!(
            ts_qns.contains(&("topLevel", None)),
            "topLevel should not have enclosing qualifier, got {:?}",
            ts_qns
        );

        // Rust: impl methods, trait impl methods, and nested functions
        let rs_code = br#"
mod inner {
    struct Engine;
    impl Engine {
        fn start(&self) {
            fn step() {}
            step();
        }
    }
    impl Default for Engine {
        fn default() -> Self { Engine }
    }
}
"#;
        let rs_sa = parse_bytes(rs_code, "rust").expect("rust parse failed");
        let rs_fns = rs_sa.functions.as_ref().expect("no rust functions");
        let rs_qns: Vec<(&str, Option<&str>)> = rs_fns
            .iter()
            .map(|f| (f.n.as_str(), f.qn.as_deref()))
            .collect();
        assert!(
            rs_qns.contains(&("start", Some("inner::Engine::start"))),
            "missing inner::Engine::start, got {:?}",
            rs_qns
        );
        assert!(
            rs_qns.contains(&("step", Some("inner::Engine::start::step"))),
            "missing inner::Engine::start::step, got {:?}",
            rs_qns
        );
        assert!(
            rs_qns.contains(&("default", Some("inner::Engine::Default::default"))),
            "missing inner::Engine::Default::default, got {:?}",
            rs_qns
        );

        // Python: class method and nested function
        let py_code = br#"
class Worker:
    def process(self):
        def check():
            return True
        return check()
"#;
        let py_sa = parse_bytes(py_code, "python").expect("python parse failed");
        let py_fns = py_sa.functions.as_ref().expect("no python functions");
        let py_qns: Vec<(&str, Option<&str>)> = py_fns
            .iter()
            .map(|f| (f.n.as_str(), f.qn.as_deref()))
            .collect();
        assert!(
            py_qns.contains(&("process", Some("Worker::process"))),
            "missing Worker::process, got {:?}",
            py_qns
        );
        assert!(
            py_qns.contains(&("check", Some("Worker::process::check"))),
            "missing Worker::process::check, got {:?}",
            py_qns
        );
    }

    #[test]
    fn same_line_comma_separated_arrow_functions_keep_both() {
        let multi_code = b"const start = () => 1, stop = () => 2;\n";
        let multi_sa = parse_bytes(multi_code, "typescript").expect("ts parse failed");
        let multi_fns = multi_sa.functions.as_ref().expect("no ts functions");
        let multi_names: Vec<&str> = multi_fns.iter().map(|f| f.n.as_str()).collect();
        assert_eq!(multi_fns.len(), 2, "expected 2 functions, got {:?}", multi_names);
        assert!(multi_names.contains(&"start"), "got {:?}", multi_names);
        assert!(multi_names.contains(&"stop"), "got {:?}", multi_names);
    }

    #[test]
    fn same_line_named_function_expression_deduplicates_nested_span() {
        let named_expr = b"const run = function run() {};\n";
        let named_sa = parse_bytes(named_expr, "typescript").expect("ts parse failed");
        let named_fns = named_sa.functions.as_ref().expect("no ts functions");
        let named_names: Vec<&str> = named_fns.iter().map(|f| f.n.as_str()).collect();
        assert_eq!(named_fns.len(), 1, "expected 1 function, got {:?}", named_names);
        assert_eq!(named_names, vec!["run"]);
    }

    #[test]
    fn same_line_two_classes_with_same_method_name_keep_both() {
        let ts_code = b"class First { run() { return 1; } } class Second { run() { return 2; } }\n";
        let ts_sa = parse_bytes(ts_code, "typescript").expect("ts parse failed");
        let ts_fns = ts_sa.functions.as_ref().expect("no ts functions");
        let ts_qns: Vec<(&str, Option<&str>)> = ts_fns
            .iter()
            .map(|f| (f.n.as_str(), f.qn.as_deref()))
            .collect();
        assert_eq!(ts_fns.len(), 2, "expected both same-line methods, got {:?}", ts_qns);
        assert!(ts_qns.contains(&("run", Some("First::run"))), "got {:?}", ts_qns);
        assert!(ts_qns.contains(&("run", Some("Second::run"))), "got {:?}", ts_qns);

        let rs_code = b"mod a { fn f() {} } mod b { fn f() {} }\n";
        let rs_sa = parse_bytes(rs_code, "rust").expect("rust parse failed");
        let rs_fns = rs_sa.functions.as_ref().expect("no rust functions");
        let rs_qns: Vec<(&str, Option<&str>)> = rs_fns
            .iter()
            .map(|f| (f.n.as_str(), f.qn.as_deref()))
            .collect();
        assert_eq!(rs_fns.len(), 2, "expected both same-line rust fns, got {:?}", rs_qns);
        assert!(rs_qns.contains(&("f", Some("a::f"))), "got {:?}", rs_qns);
        assert!(rs_qns.contains(&("f", Some("b::f"))), "got {:?}", rs_qns);
    }

    #[test]
    #[cfg_attr(feature = "bundled-grammars", ignore = "needs an installed plugin")]
    fn lua_table_with_two_methods_keeps_both() {
        let lua_code = b"local M = {\n  first = function() return 1 end,\n  second = function() return 2 end,\n}\n";
        let lua_sa = parse_bytes(lua_code, "lua").expect("lua parse failed");
        let lua_fns = lua_sa.functions.as_ref().expect("no lua functions");
        let lua_names: Vec<&str> = lua_fns.iter().map(|f| f.n.as_str()).collect();
        assert_eq!(lua_fns.len(), 2, "expected 2 lua table methods, got {:?}", lua_names);
        assert!(lua_names.contains(&"first"), "got {:?}", lua_names);
        assert!(lua_names.contains(&"second"), "got {:?}", lua_names);
    }

    #[test]
    fn long_enclosing_name_over_120_bytes_is_preserved() {
        let long_class = format!("VeryLongServiceName{}", "Segment".repeat(20));
        assert!(long_class.len() > 120);
        let ts_code = format!("export class {long_class} {{\n  handle() {{ return 1; }}\n}}\n");
        let ts_sa = parse_bytes(ts_code.as_bytes(), "typescript").expect("ts parse failed");
        let ts_fns = ts_sa.functions.as_ref().expect("no ts functions");
        let expected = format!("{long_class}::handle");
        assert_eq!(
            ts_fns[0].qn.as_deref(),
            Some(expected.as_str()),
            "enclosing name longer than 120 bytes must not be dropped"
        );
    }

    #[test]
    fn same_line_nested_same_name_functions_keep_both() {
        let ts_code = b"function run() { function run() {} }\n";
        let ts_sa = parse_bytes(ts_code, "typescript").expect("ts parse failed");
        let ts_fns = ts_sa.functions.as_ref().expect("no ts functions");
        let qns: Vec<(&str, Option<&str>)> = ts_fns
            .iter()
            .map(|f| (f.n.as_str(), f.qn.as_deref()))
            .collect();
        assert_eq!(ts_fns.len(), 2, "expected outer and inner run, got {:?}", qns);
        assert!(qns.contains(&("run", None)), "missing outer run: {:?}", qns);
        assert!(qns.contains(&("run", Some("run::run"))), "missing inner run::run: {:?}", qns);
    }

    #[test]
    fn multiline_named_function_expression_counts_once() {
        let ts_code = b"const run =\n  function run() {};\n";
        let ts_sa = parse_bytes(ts_code, "typescript").expect("ts parse failed");
        let ts_fns = ts_sa.functions.as_ref().expect("no ts functions");
        assert_eq!(ts_fns.len(), 1, "expected 1 function, got {:?}", ts_fns);
        assert_eq!(ts_fns[0].n, "run");

        let obj_code = b"const box = {\n  run:\n    function run() {}\n};\n";
        let obj_sa = parse_bytes(obj_code, "typescript").expect("ts parse failed");
        let obj_fns = obj_sa.functions.as_ref().expect("no ts functions");
        assert_eq!(obj_fns.len(), 1, "expected 1 function for pair, got {:?}", obj_fns);
        assert_eq!(obj_fns[0].n, "run");
        assert_eq!(obj_fns[0].qn.as_deref(), Some("box::run"));

        let assign_code = b"let run: () => void;\nrun =\n  function run() {};\n";
        let assign_sa = parse_bytes(assign_code, "typescript").expect("ts parse failed");
        let assign_fns = assign_sa.functions.as_ref().expect("no ts functions");
        assert_eq!(assign_fns.len(), 1, "expected 1 function for assignment, got {:?}", assign_fns);
        assert_eq!(assign_fns[0].n, "run");
    }

    #[test]
    fn exported_functions_and_class_methods_recognized() {
        let code = br#"
export function alpha() {
    return 1;
}
export default function beta() {
    return 2;
}
export const gamma = () => 3;
export const delta = function() {
    return 4;
};
function epsilon() {
    return 5;
}
export { epsilon };
function zeta() {
    return 6;
}
export default zeta;

export class Worker {
    run() {
        const innerHelper = () => 11;
        return 7;
    }
    private step() {
        return 8;
    }
}

export function outer() {
    function unusedInner() {
        return 10;
    }
    return 1;
}

function privateUnused() {
    return 9;
}
"#;
        let sa = parse_bytes(code, "typescript").expect("ts parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        let by_name = |n: &str| fns.iter().find(|f| f.n == n).unwrap_or_else(|| panic!("missing {n}"));

        for name in ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "outer"] {
            let f = by_name(name);
            assert!(f.is_public, "{name} should be is_public=true: {f:?}");
            assert!(!f.is_method, "{name} should be is_method=false: {f:?}");
        }

        for name in ["run", "step"] {
            let f = by_name(name);
            assert!(f.is_method, "{name} should be is_method=true: {f:?}");
        }

        for name in ["privateUnused", "unusedInner", "innerHelper"] {
            let f = by_name(name);
            assert!(!f.is_public, "{name} should be is_public=false: {f:?}");
            assert!(!f.is_method, "{name} should be is_method=false: {f:?}");
        }

        // End-to-end health check: only non-exported, non-method, uncalled functions count as dead.
        let mut node = crate::metrics::test_helpers::file("src/module.ts");
        node.lang = "typescript".into();
        node.sa = Some(sa);
        let snap = crate::metrics::test_helpers::snap_with_edges(vec![], vec![node]);
        let health = crate::metrics::compute_health(&snap);
        let dead_names: Vec<&str> = health.dead_functions.iter().map(|f| f.func.as_str()).collect();
        assert!(
            !dead_names.iter().any(|n| ["alpha", "beta", "gamma", "delta", "epsilon", "zeta", "outer", "run", "step"].contains(n)),
            "exported functions and class methods must not be flagged as dead: {:?}",
            dead_names
        );
        assert!(
            dead_names.contains(&"privateUnused"),
            "truly unused private function should still be flagged as dead: {:?}",
            dead_names
        );
        assert!(
            health.root_cause_raw.redundancy_ratio < 0.3,
            "redundancy ratio should not count exported/method functions as unused, got {}",
            health.root_cause_raw.redundancy_ratio
        );
    }

    #[test]
    fn own_body_excludes_nested_functions_from_cc_cog_and_lines() {
        let code = br#"export function outer(x: number) {
  const first = x > 0 ? 1 : 0;

  function innerA(a: number, b: number) {
    if (a > 0) {
      if (b > 0) {
        return a && b ? 1 : 2;
      }
    }
    return 0;
  }

  const innerB = (v: number | null) => {
    if (v === null) {
      return 0;
    }
    return v ?? 1;
  };

  return first + innerA(x, 1) + innerB(null);
}
"#;
        let sa = parse_bytes(code, "typescript").expect("ts parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        let by_name = |n: &str| fns.iter().find(|f| f.n == n).unwrap_or_else(|| panic!("missing {n}"));

        let outer = by_name("outer");
        let inner_a = by_name("innerA");
        let inner_b = by_name("innerB");

        // outer has only 1 ternary (`x > 0 ? 1 : 0`) -> CC = 2, COG = 1
        assert_eq!(outer.cc, Some(2), "outer CC should exclude nested functions: {outer:?}");
        assert_eq!(outer.cog, Some(1), "outer COG should exclude nested functions: {outer:?}");
        // outer spans lines 1..=21 (21 lines); innerA spans 4..=11 (8 lines); innerB spans 13..=18 (6 lines)
        // own lines of outer = 21 - 8 - 6 = 7
        assert_eq!(outer.ln, 7, "outer own lines should exclude nested functions: {outer:?}");
        assert_eq!(inner_a.ln, 8, "innerA own lines: {inner_a:?}");
        assert_eq!(inner_b.ln, 6, "innerB own lines: {inner_b:?}");

        // innerA: 2 ifs + 1 ternary + 1 `&&` -> CC = 1 + 4 = 5
        // COG: outer if (1+0=1) + inner if (1+1=2) + ternary (1+2=3) + `&&` (1) = 7
        assert_eq!(inner_a.cc, Some(5), "innerA CC: {inner_a:?}");
        assert_eq!(inner_a.cog, Some(7), "innerA COG: {inner_a:?}");

        // innerB: 1 if + 1 `??` -> CC = 1 + 2 = 3; COG = 1 + 1 = 2
        assert_eq!(inner_b.cc, Some(3), "innerB CC: {inner_b:?}");
        assert_eq!(inner_b.cog, Some(2), "innerB COG: {inner_b:?}");
    }

    #[test]
    fn ts_and_js_count_switch_case_ternary_and_nullish_coalescing() {
        let code = br#"function classify(kind, fallback) {
  const base = fallback ?? 0;
  const tag = base > 0 ? 1 : 2;
  switch (kind) {
    case "a":
      return tag + 1;
    case "b":
      return tag + 2;
    case "c":
      return tag + 3;
    default:
      return tag;
  }
}
"#;
        for lang in ["typescript", "javascript"] {
            let sa = parse_bytes(code, lang).unwrap_or_else(|| panic!("{lang} parse failed"));
            let fns = sa.functions.as_ref().expect("no functions");
            let f = &fns[0];
            // 1 base + 1 (`??`) + 1 (`?:`) + 3 (`case`) = 6
            assert_eq!(f.cc, Some(6), "{lang}: expected CC=6 (base+??+ternary+3 cases), got {f:?}");
        }
    }

    #[test]
    fn own_body_handles_multi_level_nesting_and_same_line_floor() {
        let code = br#"function outer(x: number) {
  function middle(y: number) {
    function inner(z: number) {
      if (z > 0) {
        return 1;
      }
      return 0;
    }
    if (y > 0) {
      return inner(y);
    }
    return 0;
  }
  return middle(x);
}
"#;
        let sa = parse_bytes(code, "typescript").expect("ts parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        let by_name = |n: &str| fns.iter().find(|f| f.n == n).unwrap();

        let outer = by_name("outer");
        let middle = by_name("middle");
        let inner = by_name("inner");

        // Total lines = 15: outer own = 3 (lines 1, 14, 15), middle own = 6 (lines 2, 9..13), inner = 6 (lines 3..8)
        assert_eq!(outer.ln, 3, "outer: {outer:?}");
        assert_eq!(middle.ln, 6, "middle: {middle:?}");
        assert_eq!(inner.ln, 6, "inner: {inner:?}");
        assert_eq!(outer.ln + middle.ln + inner.ln, 15);

        assert_eq!(outer.cc, Some(1), "outer cc: {outer:?}");
        assert_eq!(middle.cc, Some(2), "middle cc: {middle:?}");
        assert_eq!(inner.cc, Some(2), "inner cc: {inner:?}");

        // Same-line nested functions both keep own line count >= 1
        let same_line = parse_bytes(b"function run() { function run() {} }\n", "typescript").unwrap();
        for f in same_line.functions.as_ref().unwrap() {
            assert_eq!(f.ln, 1, "same-line own line count must be at least 1: {f:?}");
        }
    }

    #[test]
    fn ts_import_kinds_and_verbatim_module_syntax() {
        use crate::core::types::ImportKind;
        let code = br#"
import { val } from './rt';
import type { A } from './ty-named';
import type DefaultType from './ty-default';
import type * as NsType from './ty-ns';
import { type OnlyInline } from './inline-only';
import { type InlineType, liveVal } from './mixed';
import req = require('./ts-req');
import type treq = require('./ts-req-type');
const cjs = require('./cjs');
async function load() {
  return import('./dyn');
}
export { x } from './reexp-named';
export * from './reexp-star';
export { type ReInline } from './reexp-inline';
export type { ReType } from './reexp-type';
export type * from './reexp-type-star';
"#;
        let sa = parse_bytes(code, "typescript").expect("ts parse failed");
        let kind_of = |m: &str| -> ImportKind {
            sa.imp_sites
                .iter()
                .find(|s| s.module == m)
                .unwrap_or_else(|| panic!("missing import site for {m}: {:?}", sa.imp_sites))
                .kind
        };

        assert_eq!(kind_of("./rt"), ImportKind::Runtime);
        assert_eq!(kind_of("./ty-named"), ImportKind::TypeOnly);
        assert_eq!(kind_of("./ty-default"), ImportKind::TypeOnly);
        assert_eq!(kind_of("./ty-ns"), ImportKind::TypeOnly);
        // Under TypeScript verbatimModuleSyntax, `import { type A }` emits `import {} from '...'` (runtime).
        assert_eq!(kind_of("./inline-only"), ImportKind::Runtime);
        assert_eq!(kind_of("./mixed"), ImportKind::Runtime);
        assert_eq!(kind_of("./ts-req"), ImportKind::Runtime);
        assert_eq!(kind_of("./ts-req-type"), ImportKind::TypeOnly);
        assert_eq!(kind_of("./cjs"), ImportKind::Runtime);
        assert_eq!(kind_of("./dyn"), ImportKind::Dynamic);
        assert_eq!(kind_of("./reexp-named"), ImportKind::ReExport);
        assert_eq!(kind_of("./reexp-star"), ImportKind::ReExport);
        // Under verbatimModuleSyntax, `export { type T } from '...'` emits `export {} from '...'` (re_export).
        assert_eq!(kind_of("./reexp-inline"), ImportKind::ReExport);
        assert_eq!(kind_of("./reexp-type"), ImportKind::TypeOnly);
        assert_eq!(kind_of("./reexp-type-star"), ImportKind::TypeOnly);
    }

    #[test]
    fn type_references_are_not_calls() {
        let code = br#"
import type { WidgetConfig, OutputModel } from './types';
export function process(input: WidgetConfig): OutputModel {
  const value: OutputModel = helper(input);
  return value;
}
"#;
        let sa = parse_bytes(code, "typescript").expect("ts parse failed");
        let fns = sa.functions.as_ref().expect("no functions");
        let process_fn = fns.iter().find(|f| f.n == "process").expect("missing process");
        let calls: Vec<&str> = process_fn
            .co
            .iter()
            .flatten()
            .chain(sa.co.iter().flatten())
            .map(String::as_str)
            .collect();
        assert!(calls.contains(&"helper"), "expected runtime call helper, got {:?}", calls);
        assert!(
            !calls.contains(&"WidgetConfig") && !calls.contains(&"OutputModel"),
            "type references must not be recorded as calls, got {:?}",
            calls
        );
    }

    #[test]
    fn tsx_and_jsx_parse_react_components_without_hook_false_positives() {
        assert_eq!(crate::analysis::lang_registry::detect_lang_from_ext("tsx"), "tsx");
        assert_eq!(crate::analysis::lang_registry::detect_lang_from_ext("jsx"), "tsx");

        let tsx_code = br#"
import { useCallback, useEffect, useMemo, useState } from 'react';
import type { Item } from './types';

function Badge({ label }: { label: string }) {
  return <span className="badge">{label}</span>;
}

export const Header = ({ title }: { title: string }) => (
  <header>
    <h1>{title}</h1>
  </header>
);

export function Panel({ active }: { active: boolean }) {
  return <section>{active ? <Badge label="ok" /> : null}</section>;
}

export default function App() {
  const [ready, setReady] = useState(false);
  const label = useMemo(() => (ready ? 'yes' : 'no'), [ready]);
  const toggle = useCallback(() => {
    setReady((prev) => !prev);
  }, []);

  useEffect(() => {
    if (ready) {
      console.log(label);
    }
  }, [ready, label]);

  return (
    <main>
      <Header title={label} />
      <Panel active={ready} />
      <button onClick={toggle}>Toggle</button>
    </main>
  );
}
"#;
        let sa = parse_bytes(tsx_code, "tsx").expect("tsx parse failed");
        let fns = sa.functions.as_ref().expect("no tsx functions");
        let fn_names: Vec<&str> = fns.iter().map(|f| f.n.as_str()).collect();

        for comp in ["Badge", "Header", "Panel", "App"] {
            assert!(fn_names.contains(&comp), "missing component {comp}, got {:?}", fn_names);
        }
        for hook in ["useState", "useMemo", "useCallback", "useEffect"] {
            assert!(
                !fn_names.contains(&hook),
                "hook call {hook} must not be detected as a function definition, got {:?}",
                fn_names
            );
        }
        let app = fns.iter().find(|f| f.n == "App").unwrap();
        assert!(app.is_public, "export default function App must be public");
        let panel = fns.iter().find(|f| f.n == "Panel").unwrap();
        let panel_calls = panel.co.as_deref().unwrap_or(&[]);
        assert!(
            panel_calls.iter().any(|c| c == "Badge"),
            "JSX component <Badge /> should be recorded as a call, got {:?}",
            panel_calls
        );
        assert!(
            !panel_calls.iter().any(|c| c == "section"),
            "HTML tag <section> must not be recorded as a call, got {:?}",
            panel_calls
        );

        let jsx_code = br#"
import React from 'react';
export function Card({ title }) {
  return <div className="card"><h2>{title}</h2></div>;
}
"#;
        let jsx_sa = parse_bytes(jsx_code, "tsx").expect("jsx parse failed");
        let jsx_fns = jsx_sa.functions.as_ref().expect("no jsx functions");
        assert_eq!(jsx_fns.len(), 1);
        assert_eq!(jsx_fns[0].n, "Card");
        assert!(jsx_fns[0].is_public);
    }

    #[test]
    fn vue_sfc_parses_script_and_script_setup_with_exact_lines_and_ignores_template_style() {
        use crate::core::types::ImportKind;

        let ts_sfc = br#"<template>
  <div class="box">
    <button @click="handleClick">{{ templateOnly() }}</button>
  </div>
</template>

<script setup lang="ts">
import { ref } from 'vue';
import type { Item } from './types';
import { compute } from './math';

function handleClick(item: Item | null) {
  const inner = (v: number) => {
    return v > 0 ? v : 0;
  };
  const base = item?.score ?? 0;
  if (base > 10) {
    return compute(inner(base));
  }
  return inner(base);
}
</script>

<style scoped>
.box { color: red; }
</style>
"#;
        let sa = parse_bytes(ts_sfc, "vue").expect("vue ts parse failed");
        let fns = sa.functions.as_ref().expect("expected vue functions");
        let handle = fns.iter().find(|f| f.n == "handleClick").expect("missing handleClick");
        let inner = fns.iter().find(|f| f.n == "inner").expect("missing inner");

        // Exact 1-based line numbers in the .vue file
        assert_eq!(handle.sl, 12, "handleClick start line: {handle:?}");
        assert_eq!(handle.el, 21, "handleClick end line: {handle:?}");
        assert_eq!(inner.sl, 13, "inner start line: {inner:?}");
        assert_eq!(inner.el, 15, "inner end line: {inner:?}");
        // Own-body metrics: handleClick has 1 `??` + 1 `if` -> CC = 3; lines = 10 - 3 = 7
        assert_eq!(handle.cc, Some(3), "handleClick own CC: {handle:?}");
        assert_eq!(handle.ln, 7, "handleClick own lines: {handle:?}");
        // inner has 1 ternary -> CC = 2; lines = 3
        assert_eq!(inner.cc, Some(2), "inner CC: {inner:?}");
        assert_eq!(inner.ln, 3, "inner lines: {inner:?}");

        // Exact import line numbers and kinds
        let site_for = |m: &str| {
            sa.imp_sites
                .iter()
                .find(|s| s.module == m)
                .unwrap_or_else(|| panic!("missing import {m}: {:?}", sa.imp_sites))
        };
        assert_eq!(site_for("vue").line, 8);
        assert_eq!(site_for("vue").kind, ImportKind::Runtime);
        assert_eq!(site_for("./types").line, 9);
        assert_eq!(site_for("./types").kind, ImportKind::TypeOnly);
        assert_eq!(site_for("./math").line, 10);
        assert_eq!(site_for("./math").kind, ImportKind::Runtime);

        // Template tags and expressions must stay out
        let all_calls: Vec<&str> = fns
            .iter()
            .flat_map(|f| f.co.iter().flatten())
            .chain(sa.co.iter().flatten())
            .map(String::as_str)
            .collect();
        assert!(!all_calls.contains(&"div"), "template tags must stay out: {:?}", all_calls);
        assert!(!all_calls.contains(&"button"), "template tags must stay out: {:?}", all_calls);
        assert!(!all_calls.contains(&"templateOnly"), "template calls must stay out: {:?}", all_calls);

        // Plain <script> (JS) Options API
        let js_sfc = br#"<template><p>Hi</p></template>
<script>
import { send } from './net';
export default {
  methods: {
    submit(flag) {
      return flag ? send() : null;
    }
  }
};
</script>
"#;
        let js_sa = parse_bytes(js_sfc, "vue").expect("vue js parse failed");
        let js_fns = js_sa.functions.as_ref().expect("expected js vue functions");
        let submit = js_fns.iter().find(|f| f.n == "submit").expect("missing submit");
        assert_eq!(submit.sl, 6);
        assert_eq!(submit.el, 8);
        assert_eq!(submit.cc, Some(2));
        assert!(submit.is_method, "Options API method should be is_method=true");
        assert_eq!(js_sa.imp_sites.len(), 1);
        assert_eq!(js_sa.imp_sites[0].module, "./net");
        assert_eq!(js_sa.imp_sites[0].line, 3);

        // Dual-script SFC: both <script lang="ts"> and <script setup lang="ts">
        let dual_sfc = br#"<script lang="ts">
import type { Shared } from './shared';
export function formatShared(s: Shared) {
  return s;
}
</script>

<script setup lang="ts">
import { useState } from './state';
function loadData() {
  return useState();
}
</script>
"#;
        let dual_sa = parse_bytes(dual_sfc, "vue").expect("dual-script vue parse failed");
        let dual_fns = dual_sa.functions.as_ref().expect("expected dual-script functions");
        let fmt_fn = dual_fns.iter().find(|f| f.n == "formatShared").expect("missing formatShared");
        let load_fn = dual_fns.iter().find(|f| f.n == "loadData").expect("missing loadData");
        assert_eq!(fmt_fn.sl, 3);
        assert!(fmt_fn.is_public);
        assert_eq!(load_fn.sl, 10);
        assert_eq!(dual_sa.imp_sites.len(), 2);
        assert!(dual_sa.imp_sites.iter().any(|s| s.module == "./shared" && s.line == 2 && s.kind == ImportKind::TypeOnly));
        assert!(dual_sa.imp_sites.iter().any(|s| s.module == "./state" && s.line == 9 && s.kind == ImportKind::Runtime));
    }

    #[test]
    fn type_position_import_expressions_are_type_only() {
        use crate::core::types::ImportKind;
        let code = br#"type Alias = import('./alias').Foo;
type Mod = typeof import('./mod-type');
type Generic = Array<import('./generic').Item>;
interface Ext {
  field: import('./field').FieldType;
}
function load(arg: import('./param').Param): Promise<import('./ret').Ret> {
  const casted: import('./var-type').VarType = (arg as unknown) as import('./cast').CastType;
  void casted;
  return import('./runtime-dynamic');
}
"#;
        for lang in ["typescript", "tsx"] {
            let sa = parse_bytes(code, lang).unwrap_or_else(|| panic!("{lang} parse failed"));
            let kind_of = |m: &str| {
                sa.imp_sites
                    .iter()
                    .find(|s| s.module == m)
                    .unwrap_or_else(|| panic!("{lang}: missing import {m}: {:?}", sa.imp_sites))
                    .kind
            };
            for m in [
                "./alias",
                "./mod-type",
                "./generic",
                "./field",
                "./param",
                "./ret",
                "./var-type",
                "./cast",
            ] {
                assert_eq!(
                    kind_of(m),
                    ImportKind::TypeOnly,
                    "{lang}: {m} in type position must be TypeOnly"
                );
            }
            assert_eq!(
                kind_of("./runtime-dynamic"),
                ImportKind::Dynamic,
                "{lang}: runtime import() must stay Dynamic"
            );
        }
    }

    #[test]
    fn exported_default_arrow_and_call_wrapped_components_are_exported() {
        let tsx_arrow = br#"export default () => {
  return <section>Hello</section>;
};
"#;
        let sa_default_arrow = parse_bytes(tsx_arrow, "tsx").expect("tsx parse failed");
        let fns_da = sa_default_arrow.functions.as_ref().expect("expected default arrow function");
        let def_fn = fns_da.iter().find(|f| f.n == "default").unwrap_or_else(|| panic!("missing default arrow: {fns_da:?}"));
        assert!(def_fn.is_public, "export default () => ... must be is_public=true: {def_fn:?}");

        let ts_default_fn = br#"export default function () {
  return 42;
}
"#;
        let sa_default_fn = parse_bytes(ts_default_fn, "typescript").expect("ts parse failed");
        let fns_df = sa_default_fn.functions.as_ref().expect("expected default function");
        let def_anon = fns_df.iter().find(|f| f.n == "default").unwrap_or_else(|| panic!("missing default function: {fns_df:?}"));
        assert!(def_anon.is_public, "export default function() must be is_public=true: {def_anon:?}");

        let wrapped = br#"import { memo, forwardRef } from 'react';

export const Panel = memo(function PanelImpl() {
  function internalHelper() {
    return 1;
  }
  return <div>{internalHelper()}</div>;
});

export const MemoArrow = memo(() => {
  return <span>ok</span>;
});

export const Input = forwardRef((props: { label: string }, ref: unknown) => {
  return <input aria-label={props.label} />;
});

export const Combined = memo(forwardRef((props: { id: string }, ref: unknown) => {
  return <div id={props.id} />;
}));

const DeferredArrow = memo(() => <em>hi</em>);
export { DeferredArrow };

const DeferredNamed = forwardRef(function DeferredImpl(props: { x: number }, ref: unknown) {
  return <b>{props.x}</b>;
});
export default DeferredNamed;

function trulyUnused() {
  return 99;
}
"#;
        let sa = parse_bytes(wrapped, "tsx").expect("tsx parse failed");
        let fns = sa.functions.as_ref().expect("expected functions");
        let by_name = |n: &str| {
            fns.iter()
                .find(|f| f.n == n)
                .unwrap_or_else(|| panic!("missing {n} in {fns:?}"))
        };

        for name in ["PanelImpl", "MemoArrow", "Input", "Combined", "DeferredArrow", "DeferredImpl"] {
            let f = by_name(name);
            assert!(f.is_public, "{name} wrapped in exported call must be is_public=true: {f:?}");
        }
        // Wrapped anonymous component must not double-prefix its own variable name (`MemoArrow::MemoArrow`).
        assert_eq!(by_name("MemoArrow").qn, None, "wrapped MemoArrow should not double-prefix qn");
        assert_eq!(by_name("Combined").qn, None, "wrapped Combined should not double-prefix qn");
        assert!(
            !by_name("internalHelper").is_public,
            "nested helper inside PanelImpl must remain private"
        );
        assert!(
            !by_name("trulyUnused").is_public,
            "unexported function must remain private"
        );

        let mut node = crate::metrics::test_helpers::file("src/Components.tsx");
        node.lang = "tsx".into();
        node.sa = Some(sa);
        let snap = crate::metrics::test_helpers::snap_with_edges(vec![], vec![node]);
        let health = crate::metrics::compute_health(&snap);
        let dead_names: Vec<&str> = health.dead_functions.iter().map(|f| f.func.as_str()).collect();
        for name in ["PanelImpl", "MemoArrow", "Input", "Combined", "DeferredArrow", "DeferredImpl"] {
            assert!(
                !dead_names.contains(&name),
                "exported wrapped component {name} must not be dead: {dead_names:?}"
            );
        }
        assert!(dead_names.contains(&"trulyUnused"));
    }

    #[test]
    fn anonymous_callbacks_measured_independently_with_stable_names_and_exclusions() {
        let base_tsx = r#"import { useEffect, useState } from 'react';

export function Main(items: number[], flag: boolean) {
  const [count, setCount] = useState(0);
  const doubled = items.map(x => x * 2);
  const filtered = items.filter(x => x > 0 && flag);

  useEffect(() => {
    if (flag) {
      setCount(count + 1);
    }
  }, [flag]);

  useEffect(() => {
    if (flag) {
      setCount(count + 1);
    }
  }, [flag]);

  return <div>{doubled.length + filtered.length}</div>;
}
"#;
        // Shifted version with extra blank lines & comments — names must stay identical.
        let shifted_tsx = format!("\n\n// leading comment\n\n{base_tsx}");

        let sa = parse_bytes(base_tsx.as_bytes(), "tsx").expect("tsx parse failed");
        let sa_shifted = parse_bytes(shifted_tsx.as_bytes(), "tsx").expect("shifted tsx parse failed");
        let fns = sa.functions.as_ref().expect("expected functions");
        let fns_shifted = sa_shifted.functions.as_ref().expect("expected shifted functions");

        let names: Vec<&str> = fns.iter().map(|f| f.n.as_str()).collect();
        let names_shifted: Vec<&str> = fns_shifted.iter().map(|f| f.n.as_str()).collect();
        assert_eq!(names, names_shifted, "anonymous callback names must stay stable when lines move");

        // Trivial 1-line no-branch callback (`items.map(x => x * 2)`) must NOT be listed.
        assert!(
            !names.iter().any(|n| n.contains("map")),
            "trivial 1-line no-branch callback should not be listed: {names:?}"
        );
        // Hook call with no callback (`useState`) must still NOT be a definition.
        assert!(
            !names.iter().any(|n| n == &"useState" || n == &"useEffect"),
            "hook call itself must not be a definition: {names:?}"
        );

        // Branched 1-line callback (`items.filter(x => x > 0 && flag)`) MUST be listed.
        let filter_cb = fns
            .iter()
            .find(|f| f.n == "Main > filter")
            .unwrap_or_else(|| panic!("expected `Main > filter`, got {names:?}"));
        assert_eq!(filter_cb.cc, Some(2));
        assert_eq!(filter_cb.ln, 1);

        // Two multi-line `useEffect` callbacks get stable disambiguated names (`#2` on the second).
        let eff1 = fns
            .iter()
            .find(|f| f.n == "Main > useEffect")
            .unwrap_or_else(|| panic!("expected `Main > useEffect`, got {names:?}"));
        let eff2 = fns
            .iter()
            .find(|f| f.n == "Main > useEffect#2")
            .unwrap_or_else(|| panic!("expected `Main > useEffect#2`, got {names:?}"));
        assert_eq!(eff1.cc, Some(2));
        assert_eq!(eff2.cc, Some(2));
        assert_eq!(eff1.ln, 5);
        assert_eq!(eff2.ln, 5);

        // Enclosing `Main` must exclude all nested callback branches and lines.
        let main_fn = fns.iter().find(|f| f.n == "Main").expect("missing Main");
        assert_eq!(main_fn.cc, Some(1), "Main own CC must exclude callbacks: {main_fn:?}");
        assert_eq!(main_fn.cog, Some(0), "Main own COG must exclude callbacks: {main_fn:?}");
        // Main spans lines 3..=21 (19 lines); only the 6 purely-nested interior lines of
        // eff1 (9..=11) and eff2 (15..=17) are excluded — shared lines (`filter`, `useEffect`,
        // `}, [flag]);`) also hold Main's code and stay in Main's line count: 19 - 6 = 13.
        assert_eq!(main_fn.ln, 13, "Main own lines must keep shared lines and exclude purely nested lines: {main_fn:?}");

        // Identical anonymous callbacks must NEVER count as dead code or duplicates.
        let mut node = crate::metrics::test_helpers::file("src/Main.tsx");
        node.lang = "tsx".into();
        node.sa = Some(sa);
        let snap = crate::metrics::test_helpers::snap_with_edges(vec![], vec![node]);
        let health = crate::metrics::compute_health(&snap);
        assert!(
            health.dead_functions.is_empty(),
            "anonymous callbacks must never count as dead code: {:?}",
            health.dead_functions
        );
        assert!(
            health.duplicate_groups.is_empty(),
            "identical anonymous callbacks must never count as duplicates: {:?}",
            health.duplicate_groups
        );

        // Works identically across TS, JS, and Vue scripts.
        let js_ts_code = br#"export function run(list) {
  const trivial = list.map(x => x + 1);
  list.forEach((item) => {
    if (item > 0) {
      console.log(item);
    }
  });
  return trivial;
}
"#;
        for lang in ["typescript", "javascript"] {
            let lsa = parse_bytes(js_ts_code, lang).unwrap_or_else(|| panic!("{lang} parse failed"));
            let lfns = lsa.functions.as_ref().expect("expected functions");
            let run_fn = lfns.iter().find(|f| f.n == "run").expect("missing run");
            let cb = lfns
                .iter()
                .find(|f| f.n == "run > forEach")
                .unwrap_or_else(|| panic!("{lang}: missing `run > forEach`, got {:?}", lfns));
            assert_eq!(run_fn.cc, Some(1));
            assert_eq!(cb.cc, Some(2));
            assert!(!lfns.iter().any(|f| f.n.contains("map")));
        }

        let vue_code = br#"<template><div /></template>
<script setup lang="ts">
import { watch } from 'vue';
function setup(src: any) {
  watch(src, () => {
    if (src.value) {
      console.log(src.value);
    }
  });
}
</script>
"#;
        let vsa = parse_bytes(vue_code, "vue").expect("vue parse failed");
        let vfns = vsa.functions.as_ref().expect("expected vue functions");
        let setup = vfns.iter().find(|f| f.n == "setup").expect("missing setup");
        let watch_cb = vfns
            .iter()
            .find(|f| f.n == "setup > watch")
            .unwrap_or_else(|| panic!("vue: missing `setup > watch`, got {:?}", vfns));
        assert_eq!(setup.cc, Some(1));
        assert_eq!(watch_cb.cc, Some(2));

        // A call never resolves to an anonymous function by name, even when the file is imported
        // and the caller explicitly references that exact symbol string.
        let callee_code = br#"watch(() => {
  if (true) {
    return 1;
  }
  return 0;
});
"#;
        let caller_code = br#"import './callee';
export function trigger() {
  watch();
}
"#;
        let tmp = std::env::temp_dir().join(format!("sentrux_anon_call_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(tmp.join("src/callee.ts"), callee_code).unwrap();
        std::fs::write(tmp.join("src/caller.ts"), caller_code).unwrap();

        let callee_sa = parse_bytes(callee_code, "typescript").unwrap();
        let anon_name = callee_sa
            .functions
            .as_ref()
            .and_then(|fs| fs.first())
            .expect("expected anonymous watch callback in callee")
            .n
            .clone();
        assert_eq!(anon_name, "<module> > watch");

        let mut callee = crate::metrics::test_helpers::file("src/callee.ts");
        callee.lang = "typescript".into();
        callee.sa = Some(callee_sa);

        let mut caller_sa = parse_bytes(caller_code, "typescript").unwrap();
        caller_sa
            .co
            .get_or_insert_with(Vec::new)
            .push(anon_name.clone());
        let mut caller = crate::metrics::test_helpers::file("src/caller.ts");
        caller.lang = "typescript".into();
        caller.sa = Some(caller_sa);

        let files = vec![&callee, &caller];
        let g = crate::analysis::graph::build_graphs(&files, Some(&tmp), 10);
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(g.import_edges.len(), 1, "caller must resolve runtime import to callee");
        assert!(
            g.call_edges.is_empty(),
            "call must never resolve to an anonymous callback by name: {:?}",
            g.call_edges
        );

        // Chained builder calls (e.g. `z.object({}).superRefine(...)`) stay anonymous callbacks,
        // and named helpers inside `describe`/`it` callbacks keep clean qualified names in metrics.
        let builder_and_suite = br#"export const Schema = builder.object({}).superRefine((val, ctx) => {
  if (val) {
    return ctx;
  }
});
describe('suite', () => {
  it('case', () => {
    function helper(a, b, c, d, e) {
      return a + b + c + d + e;
    }
    return helper(1, 2, 3, 4, 5);
  });
});
"#;
        let bsa = parse_bytes(builder_and_suite, "javascript").expect("js parse failed");
        let bfns = bsa.functions.as_ref().expect("expected functions");
        assert!(
            bfns.iter().any(|f| f.n == "<module> > superRefine" && f.is_anonymous),
            "chained builder callback must stay anonymous: {:?}",
            bfns
        );
        assert!(
            !bfns.iter().any(|f| f.n == "Schema"),
            "chained builder variable must not be treated as a wrapped component: {:?}",
            bfns
        );
        let mut bnode = crate::metrics::test_helpers::file("src/suite.js");
        bnode.lang = "javascript".into();
        bnode.sa = Some(bsa);
        let bhealth = crate::metrics::compute_health(&crate::metrics::test_helpers::snap_with_edges(vec![], vec![bnode]));
        let hp = bhealth
            .high_param_functions
            .iter()
            .find(|m| m.func == "helper")
            .expect("missing helper high_param metric");
        assert_eq!(
            hp.qualified_func, "helper",
            "named helper inside anonymous describe/it must not be prefixed by anonymous spans"
        );
    }

    #[test]
    fn wrapped_export_allowlist_governs_both_capture_and_visibility_with_deep_access_and_comments() {
        let code = br#"export const DeepMemo = UI.React.memo(/* wrapped */ () => {
  return <div />;
});

export const DeepNamed = UI.React.memo(
  /* outer comment */
  UI.React.forwardRef(
    /* inner comment */
    function DeepImpl(props: any, ref: any) {
      return <span />;
    }
  )
);

export const Store = ns.pinia.defineStore(
  'main',
  /* setup comment */
  () => {
    if (true) {
      return 1;
    }
    return 0;
  }
);

export const Selector = App.createSelector(/* c */ () => {
  if (true) {
    return 1;
  }
  return 0;
});

export const Guarded = UI.hoc.withAuth(/* c */ () => <section />);
export const Observed = mobx.observer(/* c */ () => <p />);
export const LazyView = UI.React.lazy(/* c */ () => {
  if (true) {
    return load();
  }
  return fallback();
});

export const PanelWithEq = UI.React.memo(
  function PanelBody() {
    return <div />;
  },
  function arePropsEqual(a: any, b: any) {
    return a === b;
  }
);

export const timerAnon = setInterval(() => {
  if (true) {
    poll();
  }
}, 1000);

export const timerNamed = setInterval(function tick() {
  return 1;
}, 1000);

const tickSelf = setInterval(function tickSelf() {
  return 1;
}, 1000);
export { tickSelf };

export const sortedAnon = items.sort((a: number, b: number) => {
  if (a > b) {
    return 1;
  }
  return -1;
});

export const sortedNamed = items.sort(function compareNums(a: number, b: number) {
  return a - b;
});

export const schemaAnon = z.object({}).superRefine((val: any, ctx: any) => {
  if (!val) {
    ctx.addIssue();
  }
});

export const schemaNamed = z.object({}).superRefine(function checkSchema(val: any, ctx: any) {
  return val;
});

export const registered = register(() => {
  if (true) {
    run();
  }
});
"#;
        let sa = parse_bytes(code, "tsx").expect("tsx parse failed");
        let fns = sa.functions.as_ref().expect("expected functions");
        let by_name = |n: &str| {
            fns.iter()
                .find(|f| f.n == n)
                .unwrap_or_else(|| panic!("missing {n} in {fns:?}"))
        };

        // Allowed wrapper calls (deep member access + comments between args) are captured & public.
        for name in [
            "DeepMemo",
            "DeepImpl",
            "Store",
            "Selector",
            "Guarded",
            "Observed",
            "LazyView",
            "PanelBody",
        ] {
            let f = by_name(name);
            assert!(f.is_public, "{name} must be public: {f:?}");
            assert!(!f.is_anonymous, "{name} must not be anonymous: {f:?}");
        }
        assert_eq!(by_name("DeepMemo").qn, None);
        assert_eq!(by_name("Store").qn, None);

        // Second argument comparator in memo() is not the wrapped component.
        assert!(
            !by_name("arePropsEqual").is_public,
            "memo comparator must not be public"
        );

        // Non-wrapper calls take callbacks: anonymous callbacks get anonymous names and are not public.
        for forbidden_binding in ["timerAnon", "sortedAnon", "schemaAnon", "registered"] {
            assert!(
                !fns.iter().any(|f| f.n == forbidden_binding),
                "non-wrapper binding {forbidden_binding} must not be captured as exported function: {fns:?}"
            );
        }
        for anon_name in [
            "<module> > setInterval",
            "<module> > sort",
            "<module> > superRefine",
            "<module> > register",
        ] {
            let f = by_name(anon_name);
            assert!(f.is_anonymous, "{anon_name} must be anonymous: {f:?}");
            assert!(!f.is_public, "{anon_name} must not be public: {f:?}");
        }

        // Named functions passed to non-wrapper calls are also NOT public.
        for private_cb in ["tick", "tickSelf", "compareNums", "checkSchema"] {
            let f = by_name(private_cb);
            assert!(
                !f.is_public,
                "named callback {private_cb} inside non-wrapper call must not be public: {f:?}"
            );
        }
    }

    #[test]
    fn shared_lines_stay_in_enclosing_count_and_calls_follow_source_span() {
        let code = br#"export function Main(items: number[], flag: boolean) {
  const filtered = items.filter(x => x > 0 && flag);
  useEffect(() => {
    if (flag) {
      innerEffectCall();
    }
  }, [flag]);
  const x = 1; function inlineFn() {
    return 2;
  } return afterFn(x) + inlineFn() + filtered.length;
}

export function pureWrapper() {
  useEffect(
    () => {
      if (true) {
        pureInner();
      }
    }
  );
}

export function oneLine(items: number[]) { function inner() { insideInner(); } const out = items.filter(x => x > 0 && insideFilter(x)); afterAll(); return out; }

const helper = () => insideHelper(); moduleAfter();
"#;
        let sa = parse_bytes(code, "tsx").expect("tsx parse failed");
        let fns = sa.functions.as_ref().expect("expected functions");
        let by_name = |n: &str| {
            fns.iter()
                .find(|f| f.n == n)
                .unwrap_or_else(|| panic!("missing {n} in {fns:?}"))
        };

        // Main spans lines 1..=11 (11 lines). Purely nested lines: 4, 5, 6 (useEffect body) + 9 (inlineFn body) = 4.
        // Shared lines 2, 3, 7, 8, 10 all hold Main's own code and stay in Main's line count: 11 - 4 = 7.
        let main_fn = by_name("Main");
        let main_filter = by_name("Main > filter");
        let main_effect = by_name("Main > useEffect");
        let inline_fn = by_name("inlineFn");
        assert_eq!(main_fn.ln, 7, "Main own lines must keep shared lines: {main_fn:?}");
        assert_eq!(main_filter.ln, 1);
        assert_eq!(main_effect.ln, 5);
        assert_eq!(inline_fn.ln, 3);

        // pureWrapper spans lines 13..=21 (9 lines); callback sits on its own lines 15..=19 (5 lines)
        // with no enclosing code on boundary lines -> 9 - 5 = 4.
        let pure_wrapper = by_name("pureWrapper");
        assert_eq!(pure_wrapper.ln, 4, "pureWrapper own lines: {pure_wrapper:?}");

        // Span-based call assignment in Main (not line-based):
        fn calls_of(f: &crate::core::types::FuncInfo) -> Vec<&str> {
            f.co.iter().flatten().map(String::as_str).collect()
        }
        let main_calls = calls_of(main_fn);
        let filter_calls = calls_of(main_filter);
        let effect_calls = calls_of(main_effect);
        let inline_calls = calls_of(inline_fn);

        assert!(main_calls.contains(&"filter"), "filter call must belong to Main: {main_calls:?}");
        assert!(main_calls.contains(&"useEffect"), "useEffect call must belong to Main: {main_calls:?}");
        assert!(main_calls.contains(&"afterFn"), "afterFn on inlineFn's closing line must belong to Main: {main_calls:?}");
        assert!(main_calls.contains(&"inlineFn"), "inlineFn call on its own closing line must belong to Main: {main_calls:?}");
        assert!(!main_calls.contains(&"innerEffectCall"), "innerEffectCall must not leak into Main: {main_calls:?}");

        assert!(!filter_calls.contains(&"filter"), "filter call must not be assigned to its callback: {filter_calls:?}");
        assert!(!effect_calls.contains(&"useEffect"), "useEffect call must not be assigned to its callback: {effect_calls:?}");
        assert!(effect_calls.contains(&"innerEffectCall"), "innerEffectCall must belong to Main > useEffect: {effect_calls:?}");
        assert!(!inline_calls.contains(&"afterFn"), "afterFn after inlineFn's closing brace must not belong to inlineFn: {inline_calls:?}");
        assert!(!inline_calls.contains(&"inlineFn"), "inlineFn call after closing brace must not belong to inlineFn: {inline_calls:?}");

        // Single-line nested function + callback + trailing call:
        let one_line = by_name("oneLine");
        let one_inner = by_name("inner");
        let one_filter = by_name("oneLine > filter");
        assert_eq!(one_line.ln, 1);
        assert!(calls_of(one_inner).contains(&"insideInner"));
        assert!(!calls_of(one_inner).contains(&"afterAll"));
        assert!(!calls_of(one_inner).contains(&"filter"));
        assert!(calls_of(one_filter).contains(&"insideFilter"));
        assert!(!calls_of(one_filter).contains(&"filter"));
        assert!(!calls_of(one_filter).contains(&"afterAll"));
        assert!(calls_of(one_line).contains(&"filter"));
        assert!(calls_of(one_line).contains(&"afterAll"));
        assert!(!calls_of(one_line).contains(&"insideInner"));
        assert!(!calls_of(one_line).contains(&"insideFilter"));

        // Module call on the same line after a top-level arrow function belongs to module, not the function:
        let helper = by_name("helper");
        let helper_calls = calls_of(helper);
        let mod_calls: Vec<&str> = sa.co.iter().flatten().map(String::as_str).collect();
        assert!(helper_calls.contains(&"insideHelper"), "insideHelper must belong to helper: {helper_calls:?}");
        assert!(!helper_calls.contains(&"moduleAfter"), "moduleAfter must not belong to helper: {helper_calls:?}");
        assert!(mod_calls.contains(&"moduleAfter"), "moduleAfter must belong to module: {mod_calls:?}");
    }

    #[test]
    fn vue_dual_script_blocks_share_callback_numbering_with_unique_qualified_names() {
        let dual_sfc = br#"<template><div /></template>

<script lang="ts">
watch(a, () => {
  if (a.value) {
    runA();
  }
});

watch(b, () => {
  if (b.value) {
    runB();
  }
});
</script>

<script setup lang="ts">
watch(c, () => {
  if (c.value) {
    items.filter(x => x > 0 && c.value);
  }
});

watch(d, () => {
  if (d.value) {
    runD();
  }
});
</script>
"#;
        let sa = parse_bytes(dual_sfc, "vue").expect("vue parse failed");
        let fns = sa.functions.as_ref().expect("expected functions");
        let qns: Vec<&str> = fns
            .iter()
            .map(|f| f.qn.as_deref().unwrap_or(&f.n))
            .collect();
        let unique: std::collections::HashSet<&str> = qns.iter().copied().collect();
        assert_eq!(
            unique.len(),
            qns.len(),
            "every qualified name in a dual-script .vue file must be unique, got: {qns:?}"
        );
        assert_eq!(
            qns,
            vec![
                "<module> > watch",
                "<module> > watch#2",
                "<module> > watch#3",
                "<module> > watch#3 > filter",
                "<module> > watch#4",
            ],
            "callbacks must be numbered once across both script blocks"
        );
    }

}
