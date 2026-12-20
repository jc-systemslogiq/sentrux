//! Tree-sitter capture classification and processing helpers.
//!
//! Extracted from parser.rs to keep that module under 500 lines.
//! Contains the two-pass capture classification logic, entry-tag detection,
//! and per-match-kind processing (func def, class def, import, call).

use super::imports::{
    count_complexity_ast, count_cognitive_complexity_ast, count_own_lines,
    count_parameters, hash_body,
    extract_base_classes,
    lang_uses_dot_separator, normalize_module_path,
};
use crate::core::types::{ClassInfo, FuncInfo, ImportKind, ImportSite};
use std::collections::{HashMap, HashSet};

/// Match classification for two-pass capture processing.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum MatchKind {
    FuncDef,
    ClassDef,
    Import,
    Call,
}

pub(super) struct CaptureResult<'a> {
    pub(super) match_type: Option<MatchKind>,
    pub(super) match_node: Option<tree_sitter::Node<'a>>,
    pub(super) name_text: Option<String>,
    pub(super) name_node: Option<tree_sitter::Node<'a>>,
    pub(super) is_method_capture: bool,
    pub(super) class_kind: Option<&'a str>,
    pub(super) import_module_text: Option<String>,
    pub(super) import_node: Option<tree_sitter::Node<'a>>,
    pub(super) import_kind: Option<ImportKind>,
    pub(super) import_line: u32,
    pub(super) call_start_byte: usize,
    pub(super) call_end_byte: usize,
}

/// Mutable sink for extracted import specifiers, their 1-based source lines, and kinds.
pub(super) struct ImportSink<'a> {
    pub imports: &'a mut Vec<String>,
    pub import_set: &'a mut HashSet<String>,
    pub import_sites: &'a mut Vec<ImportSite>,
    pub import_site_set: &'a mut HashSet<(String, u32, ImportKind)>,
}

impl<'a> ImportSink<'a> {
    pub(super) fn push(&mut self, module: String, line: u32, kind: ImportKind) {
        if module.is_empty() {
            return;
        }
        if self.import_site_set.insert((module.clone(), line, kind)) {
            self.import_sites.push(ImportSite {
                module: module.clone(),
                line,
                kind,
            });
        }
        if self.import_set.insert(module.clone()) {
            self.imports.push(module);
        }
    }
}

/// Set the result to a class definition with the given kind.
fn set_class_def<'a>(r: &mut CaptureResult<'a>, node: tree_sitter::Node<'a>, kind: &'static str) {
    r.match_type = Some(MatchKind::ClassDef);
    r.match_node = Some(node);
    r.class_kind = Some(kind);
}

/// Process a scoped call path, extracting the module portion as an import.
fn process_scoped_path(
    node: tree_sitter::Node,
    content: &[u8],
    sink: &mut ImportSink<'_>,
) {
    if let Ok(path_text) = node.utf8_text(content) {
        if let Some(last_sep) = path_text.rfind("::") {
            let module_part = &path_text[..last_sep];
            // Scoped paths (Rust ::) always use false for dots, empty namespace_sep
            let normalized = normalize_module_path(module_part, false, "");
            let line = node.start_position().row as u32 + 1;
            sink.push(normalized, line, ImportKind::Runtime);
        }
    }
}

/// Handle definition and reference captures (func/class/call/name).
fn handle_definition_capture<'a>(
    cname: &str,
    cap: &tree_sitter::QueryCapture<'a>,
    content: &[u8],
    r: &mut CaptureResult<'a>,
) -> bool {
    match cname {
        "definition.function" | "definition.method" | "func.def" => {
            r.match_type = Some(MatchKind::FuncDef);
            r.match_node = Some(cap.node);
            if cname == "definition.method" {
                r.is_method_capture = true;
            }
            true
        }
        "definition.class" => { set_class_def(r, cap.node, "class"); true }
        "definition.interface" => { set_class_def(r, cap.node, "interface"); true }
        "definition.adt" => { set_class_def(r, cap.node, "adt"); true }
        "definition.type" => { set_class_def(r, cap.node, "type"); true }
        "class.def" => {
            r.match_type = Some(MatchKind::ClassDef);
            r.match_node = Some(cap.node);
            if r.class_kind.is_none() { r.class_kind = Some("class"); }
            true
        }
        "reference.call" | "reference.class" | "reference.send" | "call" => {
            if r.match_type.is_none() {
                r.match_type = Some(MatchKind::Call);
                r.call_start_byte = cap.node.start_byte();
                r.call_end_byte = cap.node.end_byte();
            }
            true
        }
        // Type references (`reference.type`) are not runtime calls.
        "reference.type" => true,
        "name" | "func.name" | "class.name" | "call.name" | "mod.name" => {
            r.name_text = cap.node.utf8_text(content).ok().map(|s| s.to_string());
            r.name_node = Some(cap.node);
            true
        }
        _ => false,
    }
}

/// Handle import, scoped path, and entry-point captures.
fn handle_import_capture<'a>(
    cname: &str,
    cap: &tree_sitter::QueryCapture<'a>,
    content: &[u8],
    lang: &str,
    r: &mut CaptureResult<'a>,
    sink: &mut ImportSink<'_>,
    tags: &mut Vec<String>,
    tag_set: &mut HashSet<String>,
) {
    match cname {
        "import" | "import.runtime" | "import.type_only" | "import.dynamic" | "import.re_export" => {
            if !is_test_mod(cap.node, content, lang) {
                r.match_type = Some(MatchKind::Import);
                r.import_node = Some(cap.node);
                r.import_kind = match cname {
                    "import.runtime" => Some(ImportKind::Runtime),
                    "import.type_only" => Some(ImportKind::TypeOnly),
                    "import.dynamic" => Some(ImportKind::Dynamic),
                    "import.re_export" => Some(ImportKind::ReExport),
                    _ => r.import_kind,
                };
                if r.import_line == 0 {
                    r.import_line = cap.node.start_position().row as u32 + 1;
                }
            }
        }
        "import.module" => {
            r.import_module_text = cap.node.utf8_text(content).ok().map(|s| {
                s.trim_matches(|c: char| c == '"' || c == '\'').to_string()
            });
            r.import_line = cap.node.start_position().row as u32 + 1;
        }
        "call.scoped_path" => {
            process_scoped_path(cap.node, content, sink);
        }
        "entry" | "entry.point" => {
            classify_entry_tag(cap.node, content, lang, tags, tag_set);
        }
        _ => {}
    }
}

/// Process a single capture, updating the result accordingly.
fn process_single_capture<'a>(
    cname: &str,
    cap: &tree_sitter::QueryCapture<'a>,
    content: &[u8],
    lang: &str,
    r: &mut CaptureResult<'a>,
    sink: &mut ImportSink<'_>,
    tags: &mut Vec<String>,
    tag_set: &mut HashSet<String>,
) {
    if handle_definition_capture(cname, cap, content, r) {
        return;
    }
    handle_import_capture(cname, cap, content, lang, r, sink, tags, tag_set);
}

pub(super) fn classify_captures<'a>(
    captures: &'a [tree_sitter::QueryCapture<'a>],
    capture_names: &[&str],
    content: &[u8],
    lang: &str,
    sink: &mut ImportSink<'_>,
    tags: &mut Vec<String>,
    tag_set: &mut HashSet<String>,
) -> CaptureResult<'a> {
    let mut r = CaptureResult {
        match_type: None,
        match_node: None,
        name_text: None,
        name_node: None,
        is_method_capture: false,
        class_kind: None,
        import_module_text: None,
        import_node: None,
        import_kind: None,
        import_line: 0,
        call_start_byte: 0,
        call_end_byte: 0,
    };

    for cap in captures {
        let cname = capture_names[cap.index as usize];
        process_single_capture(cname, cap, content, lang, &mut r, sink, tags, tag_set);
    }
    r
}

/// Check if an attribute node matches all test attribute patterns.
/// Generic: patterns come from plugin TOML `test_attribute_patterns`.
fn is_test_attribute(sib: tree_sitter::Node, content: &[u8], patterns: &[String]) -> bool {
    if patterns.is_empty() { return false; }
    if let Ok(text) = sib.utf8_text(content) {
        patterns.iter().all(|p| text.contains(p.as_str()))
    } else {
        false
    }
}

/// Check if a tree-sitter node is a test module declaration preceded by a test attribute.
/// Configured via test_module_kind and test_attribute_kind in plugin TOML.
/// Test modules are not production dependencies -- including them creates
/// false mutual edges that inflate upward violations.
fn is_test_mod(node: tree_sitter::Node, content: &[u8], lang: &str) -> bool {
    let profile = crate::analysis::lang_registry::profile(lang);
    let sem = &profile.semantics;
    if sem.test_module_kind.is_empty() || sem.test_attribute_kind.is_empty() {
        return false;
    }
    if node.kind() != sem.test_module_kind {
        return false;
    }
    let mut sibling = node.prev_sibling();
    while let Some(sib) = sibling {
        if sib.kind() != sem.test_attribute_kind {
            break;
        }
        if is_test_attribute(sib, content, &sem.test_attribute_patterns) {
            return true;
        }
        sibling = sib.prev_sibling();
    }
    false
}

/// Map an entry-point tag line to its canonical label.
/// Checks against entry_point_patterns from the language's plugin TOML.
/// Falls back to a universal "@main" label if any configured pattern matches.
fn entry_tag_label(tag: &str, lang: &str) -> Option<String> {
    let profile = crate::analysis::lang_registry::profile(lang);
    let patterns = &profile.semantics.entry_point_patterns;
    if patterns.is_empty() {
        return None;
    }
    for pattern in patterns {
        if tag.contains(pattern.as_str()) {
            // Use pattern as label, or "@main" for common patterns
            if pattern.contains("main") {
                return Some("@main".to_string());
            }
            return Some(pattern.clone());
        }
    }
    None
}

fn classify_entry_tag(
    node: tree_sitter::Node,
    content: &[u8],
    lang: &str,
    tags: &mut Vec<String>,
    tag_set: &mut HashSet<String>,
) {
    let text = match node.utf8_text(content) {
        Ok(t) => t,
        Err(_) => return,
    };
    let tag = text.lines().next().unwrap_or(text).trim();
    if let Some(label) = entry_tag_label(tag, lang) {
        if tag_set.insert(label.clone()) {
            tags.push(label);
        }
    }
}

/// Shared context for parsing a single file — bundles the file content and
/// language that every process_func_def / process_class_def call needs.
pub(super) struct ParseContext<'a> {
    pub content: &'a [u8],
    pub lang: &'a str,
}

/// Compute cyclomatic + cognitive complexity for a function node's own body
/// (excluding nested extracted functions listed in `skip_ids`).
fn compute_complexity(
    node: tree_sitter::Node,
    content: &[u8],
    profile: &crate::analysis::plugin::profile::LanguageProfile,
    skip_ids: &HashSet<usize>,
) -> (u32, u32) {
    if profile.semantics.complexity.is_configured() {
        let cc = count_complexity_ast(node, content, profile, skip_ids);
        let cog = count_cognitive_complexity_ast(node, content, profile, skip_ids);
        (cc, cog)
    } else {
        (1u32, 0u32)
    }
}

/// Check whether `text` starts with `kw` followed by a non-identifier boundary.
fn starts_with_keyword(text: &str, kw: &str) -> bool {
    let Some(rest) = text.strip_prefix(kw) else {
        return false;
    };
    rest.is_empty()
        || !rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Collect identifiers exported at module top level via `export { foo }`,
/// `export { foo as bar }`, `export default foo`, or `export = foo`.
pub(super) fn collect_exported_names(root: tree_sitter::Node, content: &[u8]) -> HashSet<String> {
    let mut exported = HashSet::new();
    for i in 0..root.named_child_count() {
        let Some(child) = root.named_child(i) else {
            continue;
        };
        if child.kind() != "export_statement" {
            continue;
        }
        // Re-exports (`export { x } from './other'`) do not export local functions.
        if child.child_by_field_name("source").is_some() {
            continue;
        }
        if let Some(val) = child.child_by_field_name("value") {
            let inner = unwrap_transparent_expr(val);
            if inner.kind() == "identifier" {
                if let Ok(name) = inner.utf8_text(content) {
                    exported.insert(name.trim().to_string());
                }
            }
        }
        for j in 0..child.named_child_count() {
            let Some(sub) = child.named_child(j) else {
                continue;
            };
            match sub.kind() {
                "export_clause" => {
                    for k in 0..sub.named_child_count() {
                        if let Some(spec) = sub.named_child(k) {
                            if spec.kind() == "export_specifier" {
                                let name_node = spec
                                    .child_by_field_name("name")
                                    .or_else(|| spec.named_child(0));
                                if let Some(nn) = name_node {
                                    if let Ok(name) = nn.utf8_text(content) {
                                        exported.insert(name.trim().to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                "identifier" => {
                    if let Ok(name) = sub.utf8_text(content) {
                        exported.insert(name.trim().to_string());
                    }
                }
                _ => {}
            }
        }
    }
    exported
}

fn first_non_comment_named_child<'a>(node: tree_sitter::Node<'a>) -> Option<tree_sitter::Node<'a>> {
    (0..node.named_child_count())
        .filter_map(|i| node.named_child(i))
        .find(|n| n.kind() != "comment")
}

fn unwrap_transparent_expr<'a>(mut node: tree_sitter::Node<'a>) -> tree_sitter::Node<'a> {
    loop {
        match node.kind() {
            "parenthesized_expression"
            | "non_null_expression"
            | "as_expression"
            | "satisfies_expression" => {
                if let Some(inner) = first_non_comment_named_child(node) {
                    node = inner;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    node
}

/// Detect whether a function is a class/impl/object method.
/// Stops at any intervening function boundary so nested helpers inside a method
/// are not misclassified as methods.
fn detect_is_method(
    node: tree_sitter::Node,
    is_method_capture: bool,
    profile: &crate::analysis::plugin::profile::LanguageProfile,
) -> bool {
    if is_method_capture {
        return true;
    }
    if profile.semantics.method_parent_kinds.is_empty() {
        return false;
    }
    let mut ancestor = node.parent();
    while let Some(parent) = ancestor {
        if profile
            .semantics
            .method_parent_kinds
            .iter()
            .any(|k| k == parent.kind())
        {
            return true;
        }
        if is_function_ast_kind(parent.kind()) {
            break;
        }
        ancestor = parent.parent();
    }
    false
}

/// Export status discovered by walking up transparent expression/call wrappers
/// from a function node without crossing any enclosing function or block boundary.
enum ExportBinding {
    /// Directly behind `export`, `export default`, or CommonJS `exports`/`module.exports`.
    Direct,
    /// Bound to a top-level variable name that may be exported via deferred `export { Name }`.
    TopLevelBinding(String),
}

/// Inspect ancestors above `node` (stopping at any block or enclosing function)
/// to see whether the function is directly exported or bound to a top-level
/// variable (including through call wrappers like `memo(...)` / `forwardRef(...)`).
fn enclosing_export_binding(
    node: tree_sitter::Node,
    raw_node: tree_sitter::Node,
    content: &[u8],
) -> Option<ExportBinding> {
    if raw_node.kind() == "assignment_expression" {
        if let Some(left) = raw_node.child_by_field_name("left") {
            if let Ok(text) = left.utf8_text(content) {
                let t = text.trim();
                if t == "module.exports"
                    || t.starts_with("module.exports.")
                    || t.starts_with("exports.")
                {
                    return Some(ExportBinding::Direct);
                }
            }
        }
    }
    let mut top_level_var: Option<String> = None;
    let mut prev = node;
    let mut cur = node.parent();
    while let Some(parent) = cur {
        match parent.kind() {
            "export_statement" => return Some(ExportBinding::Direct),
            "arguments" => {
                // Only continue upward when `arguments` belongs to a wrapper `call_expression`
                // (e.g. `export const Panel = UI.React.memo(function PanelImpl() {})`).
                if parent
                    .parent()
                    .is_some_and(|gp| is_function_wrapper_call(gp, content))
                {
                    prev = parent;
                    cur = parent.parent();
                } else {
                    break;
                }
            }
            "call_expression" => {
                // Use the exact same wrapper decision as capture: walk out through a call
                // only when we came from its `arguments` and `unwrap_exported_call_func`
                // resolves this call to `node`.
                if parent
                    .child_by_field_name("arguments")
                    .is_some_and(|args| args.id() == prev.id())
                    && unwrap_exported_call_func(parent, content)
                        .is_some_and(|found| found.id() == node.id())
                {
                    prev = parent;
                    cur = parent.parent();
                } else {
                    break;
                }
            }
            "variable_declarator" => {
                if top_level_var.is_none() {
                    if let Some(name_node) = parent.child_by_field_name("name") {
                        if let Ok(text) = name_node.utf8_text(content) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                top_level_var = Some(trimmed.to_string());
                            }
                        }
                    }
                }
                prev = parent;
                cur = parent.parent();
            }
            "lexical_declaration" | "variable_declaration" => {
                if parent.parent().is_some_and(|gp| gp.kind() == "program") {
                    return top_level_var.map(ExportBinding::TopLevelBinding);
                }
                prev = parent;
                cur = parent.parent();
            }
            "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "type_assertion"
            | "non_null_expression" => {
                prev = parent;
                cur = parent.parent();
            }
            "pair" => {
                // `export default { fn: () => {} }`
                if let Some(obj) = parent.parent() {
                    if obj.kind() == "object"
                        && obj
                            .parent()
                            .is_some_and(|gp| gp.kind() == "export_statement")
                    {
                        return Some(ExportBinding::Direct);
                    }
                }
                break;
            }
            _ => break,
        }
    }
    None
}

/// Detect whether a function is publicly visible or exported.
#[allow(clippy::too_many_arguments)]
fn detect_visibility(
    node: tree_sitter::Node,
    raw_node: tree_sitter::Node,
    body: &str,
    name: &str,
    is_top_level: bool,
    exported_names: &HashSet<String>,
    content: &[u8],
    profile: &crate::analysis::plugin::profile::LanguageProfile,
) -> bool {
    let keywords = &profile.semantics.public_keywords;
    if !keywords.is_empty() {
        let text = body.trim_start();
        if keywords
            .iter()
            .any(|kw: &String| starts_with_keyword(text, kw.as_str()))
        {
            return true;
        }
    }
    match enclosing_export_binding(node, raw_node, content) {
        Some(ExportBinding::Direct) => return true,
        Some(ExportBinding::TopLevelBinding(var_name)) => {
            if exported_names.contains(&var_name) {
                return true;
            }
        }
        None => {}
    }
    is_top_level
        && matches!(
            node.parent().map(|p| p.kind()),
            Some("program" | "ambient_declaration")
        )
        && exported_names.contains(name)
}

/// Detect whether a function has test decorators (body text or preceding sibling).
fn detect_is_test(
    node: tree_sitter::Node,
    body: &str,
    content: &[u8],
    profile: &crate::analysis::plugin::profile::LanguageProfile,
) -> bool {
    if profile.semantics.test_decorators.is_empty() {
        return false;
    }
    let mut found = profile.semantics.test_decorators.iter()
        .any(|d: &String| body.contains(d.as_str()));
    if !found {
        if let Some(prev) = node.prev_sibling() {
            if let Ok(prev_text) = prev.utf8_text(content) {
                found = profile.semantics.test_decorators.iter()
                    .any(|d: &String| prev_text.contains(d.as_str()));
            }
        }
    }
    found
}

fn node_clean_ident(node: tree_sitter::Node<'_>, content: &[u8]) -> Option<String> {
    let text = node.utf8_text(content).ok()?.trim();
    let trimmed = text.trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if trimmed.is_empty() || trimmed.contains('\n') {
        return None;
    }
    Some(trimmed.to_string())
}

fn extract_type_base_name(node: tree_sitter::Node<'_>, content: &[u8]) -> Option<String> {
    match node.kind() {
        "generic_type" => node
            .child_by_field_name("type")
            .and_then(|inner| extract_type_base_name(inner, content)),
        "reference_type" | "pointer_type" => (0..node.named_child_count())
            .filter_map(|i| node.named_child(i))
            .find_map(|child| extract_type_base_name(child, content)),
        "scoped_type_identifier" => node
            .child_by_field_name("name")
            .and_then(|inner| node_clean_ident(inner, content))
            .or_else(|| node_clean_ident(node, content)),
        _ => node_clean_ident(node, content),
    }
}

fn extract_go_receiver_type(node: tree_sitter::Node<'_>, content: &[u8]) -> Option<String> {
    let receiver = node.child_by_field_name("receiver")?;
    let mut stack = vec![receiver];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "type_identifier" {
            return node_clean_ident(cur, content);
        }
        for i in (0..cur.named_child_count()).rev() {
            if let Some(child) = cur.named_child(i) {
                stack.push(child);
            }
        }
    }
    None
}

fn container_scope_name(anc: tree_sitter::Node<'_>, content: &[u8]) -> Option<String> {
    match anc.kind() {
        "impl_item" => {
            let ty = anc
                .child_by_field_name("type")
                .and_then(|n| extract_type_base_name(n, content))?;
            if let Some(tr) = anc
                .child_by_field_name("trait")
                .and_then(|n| extract_type_base_name(n, content))
            {
                Some(format!("{ty}::{tr}"))
            } else {
                Some(ty)
            }
        }
        "pair" => anc
            .child_by_field_name("key")
            .and_then(|n| node_clean_ident(n, content)),
        "variable_declarator" => {
            let val = anc.child_by_field_name("value")?;
            match val.kind() {
                "arrow_function"
                | "function_expression"
                | "function"
                | "generator_function"
                | "class"
                | "object"
                | "call_expression" => anc
                    .child_by_field_name("name")
                    .and_then(|n| node_clean_ident(n, content)),
                _ => None,
            }
        }
        "class_declaration"
        | "abstract_class_declaration"
        | "class_definition"
        | "class"
        | "class_specifier"
        | "struct_item"
        | "struct_specifier"
        | "enum_item"
        | "enum_declaration"
        | "trait_item"
        | "interface_declaration"
        | "protocol_declaration"
        | "extension_declaration"
        | "mod_item"
        | "module"
        | "internal_module"
        | "namespace_definition"
        | "namespace_declaration"
        | "object_declaration"
        | "function_item"
        | "function_declaration"
        | "function_definition"
        | "function_expression"
        | "generator_function_declaration"
        | "generator_function"
        | "method_definition"
        | "method_declaration" => anc
            .child_by_field_name("name")
            .and_then(|n| node_clean_ident(n, content)),
        _ => None,
    }
}

fn extract_qualified_name(
    node: tree_sitter::Node<'_>,
    name: &str,
    content: &[u8],
) -> Option<String> {
    let mut scopes: Vec<String> = Vec::new();
    if node.kind() == "method_declaration" {
        if let Some(recv) = extract_go_receiver_type(node, content) {
            scopes.push(recv);
        }
    }

    let mut cur = node.parent();
    let mut direct_parent = true;
    while let Some(anc) = cur {
        match anc.kind() {
            "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "type_assertion"
            | "non_null_expression" => {
                cur = anc.parent();
                continue;
            }
            "arguments"
                if anc
                    .parent()
                    .is_some_and(|gp| is_function_wrapper_call(gp, content)) =>
            {
                cur = anc.parent();
                continue;
            }
            "call_expression" if is_function_wrapper_call(anc, content) => {
                cur = anc.parent();
                continue;
            }
            _ => {}
        }
        if let Some(scope) = container_scope_name(anc, content) {
            let is_own_wrapper = direct_parent
                && matches!(anc.kind(), "variable_declarator" | "pair")
                && scope == name;
            if !is_own_wrapper {
                scopes.push(scope);
            }
        }
        direct_parent = false;
        cur = anc.parent();
    }

    if scopes.is_empty() {
        None
    } else {
        scopes.reverse();
        scopes.push(name.to_string());
        Some(scopes.join("::"))
    }
}

pub(super) fn is_function_ast_kind(kind: &str) -> bool {
    matches!(
        kind,
        "arrow_function"
            | "function_expression"
            | "function"
            | "function_declaration"
            | "function_definition"
            | "generator_function"
            | "generator_function_declaration"
            | "method_definition"
            | "method_declaration"
            | "function_item"
            | "function_signature"
            | "method_signature"
            | "abstract_method_signature"
    )
}

fn unwrap_parens<'a>(mut node: tree_sitter::Node<'a>) -> tree_sitter::Node<'a> {
    while node.kind() == "parenthesized_expression" {
        if let Some(inner) = node.named_child(0) {
            node = inner;
        } else {
            break;
        }
    }
    node
}

/// Resolve the underlying function AST node for a function capture so that
/// multiple query patterns matching the same function (e.g. a `variable_declarator`
/// wrapping a named `function_expression`, or C `function_declarator` inside a
/// `function_definition`) share the exact same node identity.
pub(super) fn canonical_func_node<'a>(
    node: tree_sitter::Node<'a>,
    name_node: Option<tree_sitter::Node<'a>>,
) -> tree_sitter::Node<'a> {
    match node.kind() {
        "variable_declarator" | "pair" | "public_field_definition" | "field_definition" => {
            if let Some(val) = node.child_by_field_name("value") {
                let unwrapped = unwrap_parens(val);
                if is_function_ast_kind(unwrapped.kind()) {
                    return unwrapped;
                }
            }
            node
        }
        "assignment_expression" => {
            if let Some(rhs) = node.child_by_field_name("right") {
                let unwrapped = unwrap_parens(rhs);
                if is_function_ast_kind(unwrapped.kind()) {
                    return unwrapped;
                }
            }
            node
        }
        "function_declarator" => {
            let mut cur = node.parent();
            while let Some(p) = cur {
                match p.kind() {
                    "pointer_declarator" | "reference_declarator" | "parenthesized_declarator" => {
                        cur = p.parent();
                    }
                    "function_definition" => return p,
                    _ => break,
                }
            }
            node
        }
        "template_declaration" => {
            for i in 0..node.named_child_count() {
                if let Some(child) = node.named_child(i) {
                    if child.kind() == "function_definition" {
                        return child;
                    }
                }
            }
            node
        }
        "table_constructor" => {
            if let Some(nn) = name_node {
                if let Some(field) = nn.parent() {
                    if field.kind() == "field" {
                        if let Some(val) = field.child_by_field_name("value") {
                            if is_function_ast_kind(val.kind()) {
                                return val;
                            }
                        }
                    }
                }
            }
            node
        }
        "assignment_statement" => {
            for i in 0..node.named_child_count() {
                if let Some(child) = node.named_child(i) {
                    if child.kind() == "expression_list" {
                        if let Some(val) = child.named_child(0) {
                            if is_function_ast_kind(val.kind()) {
                                return val;
                            }
                        }
                    }
                }
            }
            node
        }
        _ => node,
    }
}

/// Deduplicated function definition collected during pass 1 of query extraction,
/// finalized in pass 2 once all nested function node IDs in the file are known.
pub(super) struct PendingFunc<'a> {
    pub name: String,
    pub node: tree_sitter::Node<'a>,
    pub raw_node: tree_sitter::Node<'a>,
    pub is_method_capture: bool,
    pub is_anonymous: bool,
}

pub(super) fn collect_func_def<'a>(
    name: String,
    match_node: Option<tree_sitter::Node<'a>>,
    name_node: Option<tree_sitter::Node<'a>>,
    is_method_capture: bool,
    fallback_node: tree_sitter::Node<'a>,
    pending: &mut Vec<PendingFunc<'a>>,
    func_nodes: &mut HashMap<usize, usize>,
) {
    let raw_node = match_node.unwrap_or(fallback_node);
    let node = canonical_func_node(raw_node, name_node);
    let node_id = node.id();
    if let Some(&existing_idx) = func_nodes.get(&node_id) {
        if is_method_capture {
            pending[existing_idx].is_method_capture = true;
        }
        return;
    }
    let idx = pending.len();
    func_nodes.insert(node_id, idx);
    pending.push(PendingFunc {
        name,
        node,
        raw_node,
        is_method_capture,
        is_anonymous: false,
    });
}

/// Walk the AST of a TS/JS/TSX file in deterministic pre-order and collect all
/// remaining anonymous functions/callbacks (`arrow_function`, `function_expression`,
/// `generator_function`) that were not already captured as named or exported functions.
pub(super) fn collect_anonymous_js_ts_functions<'a>(
    root: tree_sitter::Node<'a>,
    lang: &str,
    pending: &mut Vec<PendingFunc<'a>>,
    func_nodes: &mut HashMap<usize, usize>,
) {
    if !matches!(lang, "typescript" | "javascript" | "tsx") {
        return;
    }
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if is_anonymous_js_func_kind(node.kind()) && !func_nodes.contains_key(&node.id()) {
            let idx = pending.len();
            func_nodes.insert(node.id(), idx);
            pending.push(PendingFunc {
                name: String::new(),
                node,
                raw_node: node,
                is_method_capture: false,
                is_anonymous: true,
            });
        }
        if cursor.goto_first_child() {
            continue;
        }
        if cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

/// Extract the stable label for an anonymous callback from its immediate syntactic
/// site: callee identifier/property when passed to a call or `new`, JSX attribute name
/// when passed as a JSX callback prop, or `<anonymous>` otherwise.
fn anonymous_callback_label(node: tree_sitter::Node<'_>, content: &[u8]) -> String {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "type_assertion"
            | "non_null_expression" => {
                cur = parent;
            }
            "arguments" => {
                if let Some(gp) = parent.parent() {
                    let target = match gp.kind() {
                        "call_expression" => gp.child_by_field_name("function"),
                        "new_expression" => gp.child_by_field_name("constructor"),
                        _ => None,
                    };
                    if let Some(callee) = target {
                        let callee = unwrap_transparent_expr(callee);
                        match callee.kind() {
                            "identifier" | "super" => {
                                if let Some(ident) = node_clean_ident(callee, content) {
                                    return ident;
                                }
                            }
                            "member_expression" => {
                                if let Some(prop) = callee
                                    .child_by_field_name("property")
                                    .and_then(|p| node_clean_ident(p, content))
                                {
                                    return prop;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                break;
            }
            "jsx_expression" => {
                if let Some(gp) = parent.parent() {
                    if gp.kind() == "jsx_attribute" {
                        if let Some(attr) = gp.named_child(0).and_then(|n| node_clean_ident(n, content)) {
                            return attr;
                        }
                    }
                }
                break;
            }
            _ => break,
        }
    }
    "<anonymous>".to_string()
}

pub(super) fn finalize_functions(
    mut pending: Vec<PendingFunc<'_>>,
    pctx: &ParseContext<'_>,
    exported_names: &HashSet<String>,
) -> (Vec<FuncInfo>, Vec<(usize, usize)>) {
    // Deterministic AST pre-order (outer functions before nested inner functions).
    pending.sort_by(|a, b| {
        a.node
            .start_byte()
            .cmp(&b.node.start_byte())
            .then_with(|| b.node.end_byte().cmp(&a.node.end_byte()))
    });

    // Exclude ALL nested functions (including anonymous callbacks) from CC and COG.
    let all_func_ids: HashSet<usize> = pending.iter().map(|pf| pf.node.id()).collect();
    let profile = crate::analysis::lang_registry::profile(pctx.lang);

    // Precompute complexity & filter trivial 1-line no-branch anonymous callbacks.
    let mut precomputed: Vec<(PendingFunc<'_>, u32, u32, u32, u32)> =
        Vec::with_capacity(pending.len());
    let mut kept_func_ids: HashSet<usize> = HashSet::with_capacity(pending.len());

    for pf in pending {
        let sl = pf.node.start_position().row as u32 + 1;
        let el = pf.node.end_position().row as u32 + 1;
        let (cc, cog) = compute_complexity(pf.node, pctx.content, profile, &all_func_ids);
        let is_trivial_anonymous = pf.is_anonymous && sl == el && cc <= 1;
        if is_trivial_anonymous {
            continue;
        }
        kept_func_ids.insert(pf.node.id());
        precomputed.push((pf, sl, el, cc, cog));
    }

    let mut functions = Vec::with_capacity(precomputed.len());
    let mut func_spans = Vec::with_capacity(precomputed.len());
    let mut final_names_by_node_id: HashMap<usize, String> = HashMap::with_capacity(precomputed.len());
    let mut anon_name_counts: HashMap<String, usize> = HashMap::new();

    for (pf, sl, el, cc, cog) in precomputed {
        let ln = count_own_lines(pf.node, pctx.content, &kept_func_ids);
        let span = (pf.node.start_byte(), pf.node.end_byte());
        let body = pf.node.utf8_text(pctx.content).unwrap_or("");
        let pc = count_parameters(pf.node, pctx.content, pctx.lang);

        if pf.is_anonymous {
            let mut enclosing: Option<&str> = None;
            let mut anc = pf.node.parent();
            while let Some(a) = anc {
                if let Some(scope_name) = final_names_by_node_id.get(&a.id()) {
                    enclosing = Some(scope_name.as_str());
                    break;
                }
                anc = a.parent();
            }
            let scope = enclosing.unwrap_or("<module>");
            let label = anonymous_callback_label(pf.node, pctx.content);
            let base = format!("{scope} > {label}");
            let count = anon_name_counts
                .entry(base.clone())
                .and_modify(|c| *c += 1)
                .or_insert(1);
            let final_name = if *count == 1 {
                base
            } else {
                format!("{base}#{count}")
            };
            final_names_by_node_id.insert(pf.node.id(), final_name.clone());
            func_spans.push(span);
            functions.push(FuncInfo {
                n: final_name.clone(),
                qn: Some(final_name),
                sl,
                el,
                ln,
                cc: Some(cc),
                cog: Some(cog),
                pc: Some(pc),
                bh: None,
                d: None,
                co: None,
                is_public: false,
                is_method: false,
                is_anonymous: true,
            });
            continue;
        }

        let bh = hash_body(body, pctx.lang);
        let qn = extract_qualified_name(pf.node, &pf.name, pctx.content);
        let scope_name = qn.clone().unwrap_or_else(|| pf.name.clone());
        final_names_by_node_id.insert(pf.node.id(), scope_name);
        let is_method = detect_is_method(pf.node, pf.is_method_capture, profile);
        let is_top_level = qn.is_none() && !is_method;
        let is_public = detect_visibility(
            pf.node,
            pf.raw_node,
            body,
            &pf.name,
            is_top_level,
            exported_names,
            pctx.content,
            profile,
        );
        let is_test = detect_is_test(pf.raw_node, body, pctx.content, profile);
        func_spans.push(span);
        functions.push(FuncInfo {
            n: pf.name,
            qn,
            sl,
            el,
            ln,
            cc: Some(cc),
            cog: Some(cog),
            pc: Some(pc),
            bh: if bh != 0 { Some(bh) } else { None },
            d: None,
            co: None,
            is_public: is_public || is_test,
            is_method,
            is_anonymous: false,
        });
    }

    (functions, func_spans)
}

pub(super) fn process_class_def(
    name_text: Option<String>,
    match_node: Option<tree_sitter::Node>,
    class_kind: Option<&str>,
    pctx: &ParseContext<'_>,
    classes: &mut Vec<ClassInfo>,
) {
    let name = name_text.unwrap_or_else(|| {
        match_node.map(|n| n.kind().to_string()).unwrap_or_default()
    });
    if !name.is_empty() {
        let bases = match_node.and_then(|node| extract_base_classes(node, pctx.content, pctx.lang));
        classes.push(ClassInfo {
            n: name, m: None, b: bases,
            k: class_kind.map(|s| s.to_string()),
        });
    }
}

/// Apply module name transform from plugin profile (e.g., Elixir PascalCase→snake_case).
fn apply_module_transform(module: &str, transform: &str) -> String {
    match transform {
        "pascal_to_snake" => super::lang_extractors::pascal_to_snake_path(module),
        _ => module.to_string(),
    }
}

/// Check whether `node` has a direct unnamed child token equal to `token`.
fn has_direct_unnamed_child(node: tree_sitter::Node, token: &str) -> bool {
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            if !child.is_named() && child.kind() == token {
                return true;
            }
        }
    }
    false
}

fn is_member_path(node: tree_sitter::Node) -> bool {
    let node = unwrap_transparent_expr(node);
    match node.kind() {
        "identifier" | "this" | "super" => true,
        "member_expression" => node
            .child_by_field_name("object")
            .is_some_and(is_member_path),
        _ => false,
    }
}

fn wrapper_callee_last_segment<'a>(
    callee: tree_sitter::Node<'a>,
    content: &'a [u8],
) -> Option<&'a str> {
    let callee = unwrap_transparent_expr(callee);
    match callee.kind() {
        "identifier" => callee.utf8_text(content).ok().map(str::trim),
        "member_expression" => {
            if !callee
                .child_by_field_name("object")
                .is_some_and(is_member_path)
            {
                return None;
            }
            callee
                .child_by_field_name("property")
                .and_then(|p| p.utf8_text(content).ok())
                .map(str::trim)
        }
        _ => None,
    }
}

/// Single source of truth for whether a call wraps a function/component definition
/// (used for both capture and export visibility).
///
/// Matches when the last segment of the callee name (across any depth of member access,
/// e.g. `UI.React.memo`) is `memo`, `forwardRef`, `observer`, or `lazy`, or starts with
/// `define`, `create`, or `with`. Every other call takes a callback.
fn is_function_wrapper_call(call_node: tree_sitter::Node, content: &[u8]) -> bool {
    if call_node.kind() != "call_expression" {
        return false;
    }
    let Some(callee) = call_node.child_by_field_name("function") else {
        return false;
    };
    let Some(last_name) = wrapper_callee_last_segment(callee, content) else {
        return false;
    };
    matches!(last_name, "memo" | "forwardRef" | "observer" | "lazy")
        || last_name.starts_with("define")
        || last_name.starts_with("create")
        || last_name.starts_with("with")
}

fn is_anonymous_js_func_kind(kind: &str) -> bool {
    matches!(kind, "arrow_function" | "function_expression" | "generator_function")
}

/// Unwrap an exported call wrapper (such as `UI.React.memo(() => ...)` or
/// `memo(forwardRef((p, r) => ...))` or `defineStore('id', () => ...)`) to find
/// its primary wrapped function AST node, skipping comments between arguments.
fn unwrap_exported_call_func<'a>(
    expr: tree_sitter::Node<'a>,
    content: &[u8],
) -> Option<tree_sitter::Node<'a>> {
    let inner = unwrap_transparent_expr(expr);
    if is_anonymous_js_func_kind(inner.kind()) {
        return Some(inner);
    }
    if !is_function_wrapper_call(inner, content) {
        return None;
    }
    let args = inner.child_by_field_name("arguments")?;
    for i in 0..args.named_child_count() {
        let Some(arg) = args.named_child(i) else {
            continue;
        };
        if arg.kind() == "comment" {
            continue;
        }
        let unwrapped = unwrap_transparent_expr(arg);
        if is_anonymous_js_func_kind(unwrapped.kind()) {
            return Some(unwrapped);
        }
        if unwrapped.kind() == "call_expression" {
            if let Some(found) = unwrap_exported_call_func(unwrapped, content) {
                return Some(found);
            }
            return None;
        }
        // Allow leading string/literal config args (e.g. `defineStore('id', () => ...)`),
        // but stop before an identifier/component ref (e.g. `memo(Existing, areEqual)`).
        if !matches!(
            unwrapped.kind(),
            "string" | "template_string" | "number" | "true" | "false" | "object"
        ) {
            return None;
        }
    }
    None
}

/// Collect exported anonymous default functions (`export default () => ...`,
/// `export default function() {}`) and anonymous functions wrapped inside exported
/// calls (`export const Panel = memo(() => ...)`, `forwardRef(...)`,
/// `export default memo(() => ...)`, or deferred `const Panel = memo(() => ...); export { Panel }`).
pub(super) fn collect_exported_js_ts_functions<'a>(
    root: tree_sitter::Node<'a>,
    content: &[u8],
    lang: &str,
    exported_names: &HashSet<String>,
    pending: &mut Vec<PendingFunc<'a>>,
    func_nodes: &mut HashMap<usize, usize>,
) {
    if !matches!(lang, "typescript" | "javascript" | "tsx") {
        return;
    }
    for i in 0..root.named_child_count() {
        let Some(child) = root.named_child(i) else {
            continue;
        };
        match child.kind() {
            "export_statement" => {
                if child.child_by_field_name("source").is_some() {
                    continue;
                }
                if has_direct_unnamed_child(child, "default") {
                    let val = child.child_by_field_name("value").or_else(|| {
                        (0..child.named_child_count())
                            .filter_map(|j| child.named_child(j))
                            .find(|n| n.kind() != "decorator" && n.kind() != "comment")
                    });
                    if let Some(expr) = val {
                        if let Some(fn_node) = unwrap_exported_call_func(expr, content) {
                            if !func_nodes.contains_key(&fn_node.id()) {
                                collect_func_def(
                                    "default".to_string(),
                                    Some(fn_node),
                                    None,
                                    false,
                                    child,
                                    pending,
                                    func_nodes,
                                );
                            }
                        }
                    }
                } else {
                    for j in 0..child.named_child_count() {
                        let Some(decl) = child.named_child(j) else {
                            continue;
                        };
                        if matches!(decl.kind(), "lexical_declaration" | "variable_declaration") {
                            collect_wrapped_declarators(
                                decl,
                                content,
                                None,
                                pending,
                                func_nodes,
                            );
                        }
                    }
                }
            }
            "lexical_declaration" | "variable_declaration" => {
                if !exported_names.is_empty() {
                    collect_wrapped_declarators(
                        child,
                        content,
                        Some(exported_names),
                        pending,
                        func_nodes,
                    );
                }
            }
            _ => {}
        }
    }
}

fn collect_wrapped_declarators<'a>(
    decl: tree_sitter::Node<'a>,
    content: &[u8],
    required_exports: Option<&HashSet<String>>,
    pending: &mut Vec<PendingFunc<'a>>,
    func_nodes: &mut HashMap<usize, usize>,
) {
    for i in 0..decl.named_child_count() {
        let Some(var_decl) = decl.named_child(i) else {
            continue;
        };
        if var_decl.kind() != "variable_declarator" {
            continue;
        }
        let Some(name_node) = var_decl.child_by_field_name("name") else {
            continue;
        };
        if name_node.kind() != "identifier" {
            continue;
        }
        let Ok(name) = name_node.utf8_text(content) else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if let Some(exports) = required_exports {
            if !exports.contains(name) {
                continue;
            }
        }
        let Some(val) = var_decl.child_by_field_name("value") else {
            continue;
        };
        let unwrapped = unwrap_transparent_expr(val);
        // Direct arrow/function declarators are already captured by tags.scm;
        // only inspect call-wrapped functions (or parenthesized/casted anonymous functions).
        if unwrapped.kind() == "call_expression" {
            if let Some(fn_node) = unwrap_exported_call_func(unwrapped, content) {
                if !func_nodes.contains_key(&fn_node.id()) {
                    collect_func_def(
                        name.to_string(),
                        Some(fn_node),
                        Some(name_node),
                        false,
                        var_decl,
                        pending,
                        func_nodes,
                    );
                }
            }
        }
    }
}

/// Check whether a `call_expression` (`import('./x')`) appears in a TypeScript
/// type position (e.g., `type T = import('./x').Foo`, `typeof import('./x')`,
/// `x as import('./x').Bar`, parameter/return type annotations, interface extends).
fn is_in_type_position(node: tree_sitter::Node) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "type_annotation"
            | "opting_type_annotation"
            | "omitting_type_annotation"
            | "adding_type_annotation"
            | "type_alias_declaration"
            | "type_arguments"
            | "type_parameters"
            | "type_parameter"
            | "type_predicate"
            | "type_predicate_annotation"
            | "type_query"
            | "index_type_query"
            | "extends_type_clause"
            | "implements_clause"
            | "interface_declaration"
            | "generic_type"
            | "nested_type_identifier"
            | "lookup_type"
            | "index_type"
            | "array_type"
            | "tuple_type"
            | "union_type"
            | "intersection_type"
            | "conditional_type"
            | "parenthesized_type"
            | "object_type"
            | "function_type"
            | "constructor_type"
            | "readonly_type"
            | "optional_type"
            | "rest_type"
            | "infer_type"
            | "mapped_type_clause"
            | "default_type"
            | "flow_maybe_type"
            | "return_type" => return true,
            "as_expression" | "satisfies_expression" => {
                if parent.named_child(0).is_some_and(|lhs| lhs.id() != cur.id()) {
                    return true;
                }
            }
            "type_assertion" => {
                if parent.named_child(0).is_some_and(|ty| ty.id() == cur.id()) {
                    return true;
                }
            }
            "statement_block" | "program" => return false,
            _ => {}
        }
        cur = parent;
    }
    false
}

/// Classify an import AST node into `Runtime`, `TypeOnly`, `Dynamic`, or `ReExport`.
///
/// For TypeScript inline `type` modifiers (`import { type A } from './a'` without
/// a statement-level `import type`), this follows TypeScript's `verbatimModuleSyntax`:
/// - `import type ...`, `export type ... from '...'`, and `import('./x').T` in a type
///   position are completely erased -> `TypeOnly`.
/// - `import { type A }` (and `import { type A, b }`) still emit `import {} from '...'`
///   / `import { b } from '...'` at runtime -> `Runtime`.
/// - `export { type A } from './a'` still emits `export {} from './a'` -> `ReExport`.
fn classify_import_kind(
    node: Option<tree_sitter::Node>,
    content: &[u8],
    explicit: Option<ImportKind>,
) -> ImportKind {
    if let Some(kind) = explicit {
        return kind;
    }
    let Some(node) = node else {
        return ImportKind::Runtime;
    };
    match node.kind() {
        "import_statement" => {
            if has_direct_unnamed_child(node, "type") || has_direct_unnamed_child(node, "typeof") {
                ImportKind::TypeOnly
            } else {
                ImportKind::Runtime
            }
        }
        "export_statement" => {
            if has_direct_unnamed_child(node, "type")
                || has_direct_unnamed_child(node, "typeof")
                || has_export_type_prefix(node, content)
            {
                ImportKind::TypeOnly
            } else {
                ImportKind::ReExport
            }
        }
        "call_expression" => {
            if node
                .child_by_field_name("function")
                .is_some_and(|f| f.kind() == "import")
            {
                if is_in_type_position(node) {
                    ImportKind::TypeOnly
                } else {
                    ImportKind::Dynamic
                }
            } else {
                ImportKind::Runtime
            }
        }
        _ => ImportKind::Runtime,
    }
}

/// Fallback for `export type * from '...'` / `export type * as ns from '...'`
/// where tree-sitter-typescript may place the `type` token inside an error child
/// between `export` and `*`.
fn has_export_type_prefix(node: tree_sitter::Node, content: &[u8]) -> bool {
    let Ok(text) = node.utf8_text(content) else {
        return false;
    };
    let Some(after_export) = text.trim_start().strip_prefix("export") else {
        return false;
    };
    let trimmed = after_export.trim_start();
    after_export.len() != trimmed.len()
        && (starts_with_keyword(trimmed, "type") || starts_with_keyword(trimmed, "typeof"))
}

/// Insert a normalized module path into imports if non-empty and not seen.
fn insert_normalized(
    raw: &str,
    line: u32,
    kind: ImportKind,
    dots_are_seps: bool,
    namespace_sep: &str,
    sink: &mut ImportSink<'_>,
) {
    let module = normalize_module_path(raw, dots_are_seps, namespace_sep);
    sink.push(module, line, kind);
}

/// Context for processing a single import match — groups the captured fields
/// from classify_captures that are forwarded to process_import.
pub(super) struct ImportContext<'a> {
    pub import_module_text: Option<String>,
    pub name_text: Option<String>,
    pub import_node: Option<tree_sitter::Node<'a>>,
    pub match_node: Option<tree_sitter::Node<'a>>,
    pub import_kind: Option<ImportKind>,
    pub import_line: u32,
}

/// Try brace expansion and AST-based extraction from an import node.
#[allow(clippy::too_many_arguments)]
fn resolve_import_from_node(
    node: tree_sitter::Node,
    line: u32,
    kind: ImportKind,
    content: &[u8],
    profile: &crate::analysis::plugin::profile::LanguageProfile,
    transform: &str,
    dots_are_seps: bool,
    namespace_sep: &str,
    sink: &mut ImportSink<'_>,
) {
    let strategy = &profile.semantics.import_ast.strategy;
    if strategy != "scoped_path" {
        if let Ok(text) = node.utf8_text(content) {
            let expanded = super::imports::expand_braces(text);
            if !expanded.is_empty() {
                for raw in &expanded {
                    let module = apply_module_transform(raw, transform);
                    insert_normalized(&module, line, kind, dots_are_seps, namespace_sep, sink);
                }
                return;
            }
        }
    }
    if profile.semantics.import_ast.is_configured() {
        let paths = super::ast_import_walker::extract_imports_from_ast(
            node, content, &profile.semantics.import_ast,
        );
        for raw in paths {
            insert_normalized(&raw, line, kind, dots_are_seps, namespace_sep, sink);
        }
    }
}

pub(super) fn process_import(
    ictx: &ImportContext<'_>,
    lang: &str,
    content: &[u8],
    sink: &mut ImportSink<'_>,
) {
    let profile = crate::analysis::lang_registry::profile(lang);
    let dots_are_seps = lang_uses_dot_separator(lang);
    let namespace_sep = profile.semantics.resolver.namespace_separator.as_str();
    let transform = &profile.semantics.import_ast.module_name_transform;
    let node = ictx.import_node.or(ictx.match_node);
    let kind = classify_import_kind(node, content, ictx.import_kind);
    let line = if ictx.import_line > 0 {
        ictx.import_line
    } else {
        node.map_or(0, |n| n.start_position().row as u32 + 1)
    };
    if let Some(module) = &ictx.import_module_text {
        let module = apply_module_transform(module, transform);
        insert_normalized(&module, line, kind, dots_are_seps, namespace_sep, sink);
    } else if let Some(module) = &ictx.name_text {
        let module = apply_module_transform(module, transform);
        insert_normalized(&module, line, kind, dots_are_seps, namespace_sep, sink);
    } else if let Some(node) = node {
        resolve_import_from_node(node, line, kind, content, profile, transform, dots_are_seps, namespace_sep, sink);
    }
}
