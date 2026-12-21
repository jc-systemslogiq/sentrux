//! Tree-sitter structural parser — extracts functions, classes, imports, and calls.
//!
//! Parses source files using language-specific tree-sitter grammars and queries.
//! Results are cached (LRU, 2000 entries) by content hash to skip reparsing
//! unchanged files during incremental rescan. Thread-safe via Mutex + thread-local parsers.

mod ast_import_walker;
mod captures;
pub mod imports;
mod lang_extractors;
mod strings;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests2;
#[cfg(test)]
mod private_methods_tests;
#[cfg(test)]
mod ast_import_test;


use self::captures::{
    classify_captures, collect_anonymous_js_ts_functions, collect_exported_js_ts_functions,
    collect_exported_names, collect_func_def, finalize_functions, process_class_def,
    process_import, ImportContext, ImportSink, MatchKind, ParseContext, PendingFunc,
};
use crate::core::types::{FuncInfo, ImportKind, ImportSite, StructuralAnalysis};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Parser, Query, QueryCursor, Tree};

const CACHE_CAP: usize = 2000;

/// Parsed structural analysis together with 1-based import line numbers and kinds.
#[derive(Debug, Clone)]
pub(crate) struct DetailedParseResult {
    pub analysis: StructuralAnalysis,
    pub import_sites: Vec<ImportSite>,
}

/// Explicit outcome of attempting to parse a file with tree-sitter.
pub(crate) enum ParseOutcome {
    /// Tree-sitter returned a syntax tree (including trees containing syntax errors).
    Parsed(DetailedParseResult),
    /// No compiled grammar / query is loaded for the named language.
    MissingGrammar(String),
    /// Grammar is loaded, but `set_language` failed or `parser.parse` returned `None`.
    ParseFailed,
}

/// Unified parse cache: HashMap + insertion-order VecDeque under a single Mutex.
/// Previous design used DashMap + separate Mutex<VecDeque> which raced:
/// two threads could insert the same hash, creating duplicate CACHE_ORDER
/// entries while CACHE had only one. Eviction then removed ghost keys,
/// causing the cache to fill faster than intended. [ref:93cf32d4]
struct ParseCache {
    map: HashMap<String, DetailedParseResult>,
    order: VecDeque<String>,
}

impl ParseCache {
    fn new() -> Self {
        Self {
            map: HashMap::with_capacity(CACHE_CAP),
            order: VecDeque::with_capacity(CACHE_CAP),
        }
    }

    fn get(&self, key: &str) -> Option<&DetailedParseResult> {
        self.map.get(key)
    }

    fn insert(&mut self, key: String, value: DetailedParseResult) {
        // Only insert if not already present (dedup)
        if self.map.contains_key(&key) {
            return;
        }
        // Evict oldest 10% when full
        if self.map.len() >= CACHE_CAP {
            let evict_count = CACHE_CAP / 10;
            for _ in 0..evict_count {
                if let Some(k) = self.order.pop_front() {
                    self.map.remove(&k);
                } else {
                    break;
                }
            }
        }
        self.map.insert(key.clone(), value);
        self.order.push_back(key);
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

static CACHE: std::sync::LazyLock<Mutex<ParseCache>> =
    std::sync::LazyLock::new(|| Mutex::new(ParseCache::new()));

// Thread-local parser to avoid re-creating Parser on every call
thread_local! {
    static TL_PARSER: RefCell<Parser> = RefCell::new(Parser::new());
}

/// Clear the parser cache — called on directory switch to prevent monotonic
/// growth across scan sessions. [ref:93cf32d4]
pub fn clear_cache() {
    match CACHE.lock() {
        Ok(mut cache) => cache.clear(),
        Err(poisoned) => poisoned.into_inner().clear(),
    }
}

fn mark_comment_lines(node: tree_sitter::Node, row_offset: usize, is_comment: &mut [bool]) {
    let kind = node.kind();
    if kind == "comment" || kind == "line_comment" || kind == "block_comment" {
        let start = node.start_position().row + row_offset;
        let end = node.end_position().row + row_offset;
        if !is_comment.is_empty() && start < is_comment.len() {
            for line in start..=end.min(is_comment.len() - 1) {
                is_comment[line] = true;
            }
        }
        return;
    }
    for i in 0..node.child_count() {
        if let Some(child) = node.child(i) {
            mark_comment_lines(child, row_offset, is_comment);
        }
    }
}

/// Count lines covered by comment nodes in the tree-sitter AST.
/// Uses a bool-per-line array to handle overlapping/multi-line comments.
/// Recognizes "comment", "line_comment", "block_comment" node kinds
/// (covers all tree-sitter grammars).
pub(crate) fn count_comment_lines(tree: &tree_sitter::Tree) -> u32 {
    let root = tree.root_node();
    let total_lines = root.end_position().row + 1;
    if total_lines == 0 {
        return 0;
    }
    let mut is_comment = vec![false; total_lines];
    mark_comment_lines(root, 0, &mut is_comment);
    is_comment.iter().filter(|&&b| b).count() as u32
}

fn parse_with_grammar(content: &[u8], lang: &str, grammar: &tree_sitter::Language) -> Option<Tree> {
    TL_PARSER.with(|parser_cell| {
        let mut parser = parser_cell.borrow_mut();
        if let Err(e) = parser.set_language(grammar) {
            crate::debug_log!("[parser] set_language failed for {}: {}", lang, e);
            return None;
        }
        parser.parse(content, None)
    })
}

/// Determine the delegated script language (`"typescript"`, `"tsx"`, or `"javascript"`)
/// from a Vue `<script ...>` element's `lang` attribute.
fn vue_script_lang(script_elem: tree_sitter::Node, content: &[u8]) -> Option<&'static str> {
    let mut start_tag = None;
    for i in 0..script_elem.named_child_count() {
        if let Some(child) = script_elem.named_child(i) {
            if child.kind() == "start_tag" {
                start_tag = Some(child);
                break;
            }
        }
    }
    let Some(start_tag) = start_tag else {
        return Some("javascript");
    };
    for i in 0..start_tag.named_child_count() {
        let Some(attr) = start_tag.named_child(i) else {
            continue;
        };
        if attr.kind() != "attribute" {
            continue;
        }
        let mut attr_name: Option<&str> = None;
        let mut attr_val: Option<&str> = None;
        for j in 0..attr.named_child_count() {
            let Some(part) = attr.named_child(j) else {
                continue;
            };
            if part.kind() == "attribute_name" {
                attr_name = part.utf8_text(content).ok();
            } else if attr_val.is_none() {
                attr_val = part.utf8_text(content).ok();
            }
        }
        if attr_name.is_some_and(|n| n.trim().eq_ignore_ascii_case("lang")) {
            let raw = attr_val
                .unwrap_or("")
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .trim();
            return match raw.to_ascii_lowercase().as_str() {
                "" | "js" | "javascript" => Some("javascript"),
                "ts" | "typescript" => Some("typescript"),
                "tsx" | "jsx" => Some("tsx"),
                _ => None,
            };
        }
    }
    Some("javascript")
}

/// Parse a Vue SFC by extracting its `<script>` and `<script setup>` blocks and
/// delegating each block to the TypeScript, TSX, or JavaScript parser with
/// line numbers shifted to match the `.vue` file. `<template>` and `<style>` stay out.
fn extract_vue_sfc_detailed(tree: &Tree, content: &[u8]) -> ParseOutcome {
    let root = tree.root_node();
    let total_lines = root.end_position().row + 1;
    let mut is_comment = vec![false; total_lines];
    mark_comment_lines(root, 0, &mut is_comment);

    let mut functions: Vec<FuncInfo> = Vec::new();
    let mut anon_name_counts: HashMap<String, usize> = HashMap::new();
    let mut classes: Vec<crate::core::types::ClassInfo> = Vec::new();
    let mut imports: Vec<String> = Vec::new();
    let mut import_set: HashSet<String> = HashSet::new();
    let mut import_sites: Vec<ImportSite> = Vec::new();
    let mut import_site_set: HashSet<(String, u32, ImportKind)> = HashSet::new();
    let mut module_calls: Vec<String> = Vec::new();
    let mut module_call_set: HashSet<String> = HashSet::new();
    let mut tags: Vec<String> = Vec::new();
    let mut tag_set: HashSet<String> = HashSet::new();

    for i in 0..root.named_child_count() {
        let Some(child) = root.named_child(i) else {
            continue;
        };
        if child.kind() != "script_element" {
            continue;
        }
        let Some(script_lang) = vue_script_lang(child, content) else {
            continue;
        };
        let mut raw_text_node = None;
        for j in 0..child.named_child_count() {
            if let Some(sub) = child.named_child(j) {
                if sub.kind() == "raw_text" {
                    raw_text_node = Some(sub);
                    break;
                }
            }
        }
        let Some(raw_node) = raw_text_node else {
            continue;
        };
        let script_bytes = &content[raw_node.start_byte()..raw_node.end_byte()];
        if script_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }

        let Some((sub_grammar, sub_query)) = super::lang_registry::get_grammar_and_query(script_lang) else {
            return ParseOutcome::MissingGrammar(script_lang.to_string());
        };
        let Some(sub_tree) = parse_with_grammar(script_bytes, script_lang, sub_grammar) else {
            return ParseOutcome::ParseFailed;
        };

        let row_offset = raw_node.start_position().row;
        let line_offset = row_offset as u32;
        mark_comment_lines(sub_tree.root_node(), row_offset, &mut is_comment);

        let sub = extract_with_queries_detailed_with_counts(
            &sub_tree,
            script_bytes,
            sub_query,
            script_lang,
            &mut anon_name_counts,
        );

        if let Some(sub_fns) = sub.analysis.functions {
            for mut f in sub_fns {
                f.sl += line_offset;
                f.el += line_offset;
                functions.push(f);
            }
        }
        if let Some(sub_cls) = sub.analysis.cls {
            classes.extend(sub_cls);
        }
        for mut site in sub.import_sites {
            if site.line > 0 {
                site.line += line_offset;
            }
            if import_site_set.insert((site.module.clone(), site.line, site.kind)) {
                import_sites.push(site.clone());
            }
            if import_set.insert(site.module.clone()) {
                imports.push(site.module);
            }
        }
        if let Some(sub_co) = sub.analysis.co {
            for c in sub_co {
                if module_call_set.insert(c.clone()) {
                    module_calls.push(c);
                }
            }
        }
        if let Some(sub_tags) = sub.analysis.tags {
            for t in sub_tags {
                if tag_set.insert(t.clone()) {
                    tags.push(t);
                }
            }
        }
    }

    let comment_lines = is_comment.iter().filter(|&&b| b).count() as u32;
    let analysis = StructuralAnalysis {
        functions: if functions.is_empty() { None } else { Some(functions) },
        cls: if classes.is_empty() { None } else { Some(classes) },
        imp: if imports.is_empty() { None } else { Some(imports) },
        co: if module_calls.is_empty() { None } else { Some(module_calls) },
        tags: if tags.is_empty() { None } else { Some(tags) },
        comment_lines: Some(comment_lines),
        imp_sites: import_sites.clone(),
    };

    ParseOutcome::Parsed(DetailedParseResult {
        analysis,
        import_sites,
    })
}

/// Parse content without touching the parse cache (shared by cached scanner/rescan and tests).
fn parse_content_uncached(content: &[u8], lang: &str) -> ParseOutcome {
    let Some((grammar, query)) = super::lang_registry::get_grammar_and_query(lang) else {
        return ParseOutcome::MissingGrammar(lang.to_string());
    };

    let Some(tree) = parse_with_grammar(content, lang, grammar) else {
        return ParseOutcome::ParseFailed;
    };

    if lang == "vue" {
        return extract_vue_sfc_detailed(&tree, content);
    }

    let mut detailed = extract_with_queries_detailed(&tree, content, query, lang);
    detailed.analysis.comment_lines = Some(count_comment_lines(&tree));
    ParseOutcome::Parsed(detailed)
}

/// Parse pre-read content and return an explicit `ParseOutcome` so callers can
/// distinguish missing grammars from `parser.parse` returning `None`.
/// A file with syntax errors that still produces a tree returns `ParseOutcome::Parsed`.
pub(crate) fn parse_file_from_content_detailed(content: &[u8], lang: &str) -> ParseOutcome {
    let hash = content_hash_str(content, lang);

    // Check cache
    {
        let cache = match CACHE.lock() {
            Ok(c) => c,
            Err(p) => p.into_inner(),
        };
        if let Some(cached) = cache.get(&hash) {
            return ParseOutcome::Parsed(cached.clone());
        }
    }

    let outcome = parse_content_uncached(content, lang);
    if let ParseOutcome::Parsed(ref detailed) = outcome {
        let mut cache = match CACHE.lock() {
            Ok(c) => c,
            Err(p) => p.into_inner(),
        };
        cache.insert(hash, detailed.clone());
    }
    outcome
}

/// Parse pre-read content and return StructuralAnalysis with comment_lines populated.
/// Used by the scanner to avoid double-reading files (read once, parse + count lines).
#[allow(dead_code)]
pub(crate) fn parse_file_from_content(content: &[u8], lang: &str) -> Option<StructuralAnalysis> {
    match parse_file_from_content_detailed(content, lang) {
        ParseOutcome::Parsed(detailed) => Some(detailed.analysis),
        ParseOutcome::MissingGrammar(_) | ParseOutcome::ParseFailed => None,
    }
}

fn content_hash(content: &[u8], lang: &str) -> u64 {
    // Use fast non-cryptographic hash (SipHash via std's DefaultHasher).
    // We only need dedup within a session, not collision resistance.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    content.hash(&mut h);
    // Mix in length to reduce collisions for short content
    content.len().hash(&mut h);
    // Mix in language so identical content parsed with different grammars
    // (e.g., main.js vs main.ts) produces distinct cache keys. [C1 fix]
    lang.hash(&mut h);
    h.finish()
}

fn content_hash_str(content: &[u8], lang: &str) -> String {
    format!("{:016x}", content_hash(content, lang))
}

/// Accumulated state during query extraction.
struct ExtractionState<'a> {
    pending_funcs: Vec<PendingFunc<'a>>,
    func_nodes: HashMap<usize, usize>,
    classes: Vec<crate::core::types::ClassInfo>,
    imports: Vec<String>,
    import_set: HashSet<String>,
    import_sites: Vec<ImportSite>,
    import_site_set: HashSet<(String, u32, ImportKind)>,
    calls_raw: Vec<(String, usize, usize)>,
    tags: Vec<String>,
    tag_set: HashSet<String>,
}

impl<'a> ExtractionState<'a> {
    fn new() -> Self {
        Self {
            pending_funcs: Vec::new(),
            func_nodes: HashMap::new(),
            classes: Vec::new(),
            imports: Vec::new(),
            import_set: HashSet::new(),
            import_sites: Vec::new(),
            import_site_set: HashSet::new(),
            calls_raw: Vec::new(),
            tags: Vec::new(),
            tag_set: HashSet::new(),
        }
    }

    /// Dispatch a classified capture result to the appropriate handler.
    fn dispatch_match(
        &mut self,
        r: captures::CaptureResult<'a>,
        fallback_node: tree_sitter::Node<'a>,
        pctx: &ParseContext<'_>,
    ) {
        match r.match_type {
            Some(MatchKind::FuncDef) => {
                if let Some(name) = r.name_text {
                    collect_func_def(
                        name, r.match_node, r.name_node, r.is_method_capture, fallback_node,
                        &mut self.pending_funcs, &mut self.func_nodes,
                    );
                }
            }
            Some(MatchKind::ClassDef) => {
                process_class_def(
                    r.name_text, r.match_node, r.class_kind,
                    pctx, &mut self.classes,
                );
            }
            Some(MatchKind::Import) => {
                let ictx = ImportContext {
                    import_module_text: r.import_module_text,
                    name_text: r.name_text,
                    import_node: r.import_node,
                    match_node: r.match_node,
                    import_kind: r.import_kind,
                    import_line: r.import_line,
                };
                let mut sink = ImportSink {
                    imports: &mut self.imports,
                    import_set: &mut self.import_set,
                    import_sites: &mut self.import_sites,
                    import_site_set: &mut self.import_site_set,
                };
                process_import(&ictx, pctx.lang, pctx.content, &mut sink);
            }
            Some(MatchKind::Call) => {
                if let Some(name) = r.name_text {
                    self.calls_raw
                        .push((name, r.call_start_byte, r.call_end_byte));
                }
            }
            None => {}
        }
    }

    /// Post-processing for imports. No longer needed — all languages use
    /// @import/@import.module query captures or AST walker.
    fn post_process_imports(&mut self, _content: &[u8], _lang: &str) {
    }

    /// Convert into a DetailedParseResult, finalizing functions and distributing calls.
    fn into_detailed(
        self,
        pctx: &ParseContext<'_>,
        exported_names: &HashSet<String>,
        anon_name_counts: &mut HashMap<String, usize>,
    ) -> DetailedParseResult {
        let (mut functions, func_spans) =
            finalize_functions(self.pending_funcs, pctx, exported_names, anon_name_counts);
        let module_calls =
            distribute_calls_to_functions(&self.calls_raw, &func_spans, &mut functions);
        let analysis = StructuralAnalysis {
            functions: if functions.is_empty() { None } else { Some(functions) },
            cls: if self.classes.is_empty() { None } else { Some(self.classes) },
            imp: if self.imports.is_empty() { None } else { Some(self.imports) },
            co: if module_calls.is_empty() { None } else { Some(module_calls) },
            tags: if self.tags.is_empty() { None } else { Some(self.tags) },
            comment_lines: None, // Filled later by parse_file_from_content_detailed
            imp_sites: self.import_sites.clone(),
        };
        DetailedParseResult {
            analysis,
            import_sites: self.import_sites,
        }
    }
}

/// Extract structural analysis + import line numbers from a parsed syntax tree.
pub(crate) fn extract_with_queries_detailed(
    tree: &Tree,
    content: &[u8],
    query: &Query,
    lang: &str,
) -> DetailedParseResult {
    let mut anon_name_counts = HashMap::new();
    extract_with_queries_detailed_with_counts(tree, content, query, lang, &mut anon_name_counts)
}

fn extract_with_queries_detailed_with_counts(
    tree: &Tree,
    content: &[u8],
    query: &Query,
    lang: &str,
    anon_name_counts: &mut HashMap<String, usize>,
) -> DetailedParseResult {
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), content);
    let capture_names = query.capture_names();
    let mut state = ExtractionState::new();
    let pctx = ParseContext { content, lang };
    let exported_names = collect_exported_names(tree.root_node(), content);

    while let Some(m) = matches.next() {
        if m.captures.is_empty() {
            continue;
        }
        let r = {
            let mut sink = ImportSink {
                imports: &mut state.imports,
                import_set: &mut state.import_set,
                import_sites: &mut state.import_sites,
                import_site_set: &mut state.import_site_set,
            };
            classify_captures(
                m.captures, capture_names, content, lang,
                &mut sink, &mut state.tags, &mut state.tag_set,
            )
        };
        state.dispatch_match(r, m.captures[0].node, &pctx);
    }

    collect_exported_js_ts_functions(
        tree.root_node(),
        content,
        lang,
        &exported_names,
        &mut state.pending_funcs,
        &mut state.func_nodes,
    );
    collect_anonymous_js_ts_functions(
        tree.root_node(),
        lang,
        &mut state.pending_funcs,
        &mut state.func_nodes,
    );

    state.post_process_imports(content, lang);
    state.into_detailed(&pctx, &exported_names, anon_name_counts)
}

/// Extract structural analysis from a parsed syntax tree using language-specific queries.
#[allow(dead_code)]
pub(crate) fn extract_with_queries(
    tree: &Tree,
    content: &[u8],
    query: &Query,
    lang: &str,
) -> StructuralAnalysis {
    extract_with_queries_detailed(tree, content, query, lang).analysis
}


/// Distribute calls to their containing functions.
/// Each call is assigned to the innermost function whose source byte span
/// `[start_byte, end_byte]` contains the call's byte span. Calls outside any
/// function go to the file-level `co` (module-level code). Returns module-level calls.
/// Find the index of the innermost function containing `[call_start, call_end]`.
/// Uses binary search on a pre-sorted `(start_byte ASC, end_byte DESC)` slice for O(log F) lookup.
fn find_containing_function(
    sorted_spans: &[(usize, usize, usize)],
    call_start: usize,
    call_end: usize,
) -> Option<usize> {
    let pos = sorted_spans.partition_point(|&(start, _, _)| start <= call_start);
    if pos == 0 {
        return None;
    }
    // Walk backwards from pos-1: because AST function nodes are strictly nested
    // and sorted outer-before-inner on start_byte ties, the first span covering
    // [call_start, call_end] is the innermost function.
    for i in (0..pos).rev() {
        let (start, end, orig_idx) = sorted_spans[i];
        if call_start >= start && call_end <= end {
            return Some(orig_idx);
        }
    }
    None
}

/// Dedup call lists per function and assign to func.co.
fn assign_deduped_calls(functions: &mut [FuncInfo], func_calls: &mut [Vec<String>]) {
    for (i, func) in functions.iter_mut().enumerate() {
        if !func_calls[i].is_empty() {
            let mut seen = HashSet::new();
            func_calls[i].retain(|c| seen.insert(c.clone()));
            func.co = Some(std::mem::take(&mut func_calls[i]));
        }
    }
}

fn distribute_calls_to_functions(
    calls_raw: &[(String, usize, usize)],
    func_spans: &[(usize, usize)],
    functions: &mut [FuncInfo],
) -> Vec<String> {
    // Build sorted span index for O(log F) lookup per call site.
    let mut sorted_spans: Vec<(usize, usize, usize)> = func_spans
        .iter()
        .enumerate()
        .map(|(i, &(start, end))| (start, end, i))
        .collect();
    sorted_spans.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));

    let mut func_calls: Vec<Vec<String>> = vec![Vec::new(); functions.len()];
    let mut module_calls: Vec<String> = Vec::new();
    let mut module_call_set: HashSet<String> = HashSet::new();

    for &(ref call_name, call_start, call_end) in calls_raw {
        match find_containing_function(&sorted_spans, call_start, call_end) {
            Some(idx) => func_calls[idx].push(call_name.clone()),
            None => {
                if module_call_set.insert(call_name.clone()) {
                    module_calls.push(call_name.clone());
                }
            }
        }
    }

    assign_deduped_calls(functions, &mut func_calls);
    module_calls
}


/// Parse a file and extract structural analysis. Cached by content hash.
/// Uses thread-local Parser and registry-based query extraction.
/// Cache uses a single Mutex<ParseCache> — no CACHE/CACHE_ORDER split race. [ref:93cf32d4]
pub fn parse_file(path: &str, lang: &str, max_parse_size: usize) -> Option<StructuralAnalysis> {
    // Check file size BEFORE reading to prevent OOM on large binaries
    let file_size = std::fs::metadata(path).ok()?.len() as usize;
    if file_size > max_parse_size * 1024 {
        return None;
    }
    let content = std::fs::read(path).ok()?;
    parse_file_from_content(&content, lang)
}

/// Parse all files in parallel using rayon, returning (rel_path, analysis) pairs.
pub fn parse_files_batch(
    files: &[(String, String, String)], // (abs_path, rel_path, lang)
    max_parse_size: usize,
) -> Vec<(String, StructuralAnalysis)> {
    parse_files_batch_with_progress(files, max_parse_size, None)
}

/// Shared progress counter for parse_files_batch.
/// The scanner spawns the parse on a thread and polls this from the main scan thread.
pub struct ParseProgress {
    /// Number of files parsed so far (updated atomically by worker threads)
    pub done: std::sync::atomic::AtomicUsize,
    /// Total number of files to parse
    pub total: usize,
}

/// Parse all files in parallel via rayon, updating `progress` atomically if provided.
/// Each file is parsed independently and results are collected into a Vec.
pub fn parse_files_batch_with_progress(
    files: &[(String, String, String)],
    max_parse_size: usize,
    progress: Option<&ParseProgress>,
) -> Vec<(String, StructuralAnalysis)> {
    use rayon::prelude::*;

    let input_count = files.len();
    let failed = std::sync::atomic::AtomicUsize::new(0);
    let result: Vec<(String, StructuralAnalysis)> = files
        .par_iter()
        .filter_map(|(abs_path, rel_path, lang)| {
            let result = parse_file(abs_path, lang, max_parse_size)
                .map(|sa| (rel_path.clone(), sa));
            if result.is_none() {
                failed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(p) = progress {
                p.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            result
        })
        .collect();
    let fail_count = failed.load(std::sync::atomic::Ordering::Relaxed);
    if fail_count > 0 {
        crate::debug_log!("[parser] {}/{} files failed to parse (too large or binary)", fail_count, input_count);
    }
    result
}

/// Parse raw bytes without file I/O or cache. Used by tests in parser_tests.
#[cfg(test)]
pub(crate) fn parse_bytes(content: &[u8], lang: &str) -> Option<StructuralAnalysis> {
    match parse_content_uncached(content, lang) {
        ParseOutcome::Parsed(detailed) => Some(detailed.analysis),
        ParseOutcome::MissingGrammar(_) | ParseOutcome::ParseFailed => None,
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;
    use crate::analysis::lang_registry;

    #[test]
    fn parse_outcome_distinguishes_missing_grammar_and_syntax_error_tree() {
        assert!(matches!(
            parse_file_from_content_detailed(b"fn x() {}", "nonexistent_language_xyz"),
            ParseOutcome::MissingGrammar(ref l) if l == "nonexistent_language_xyz"
        ));

        assert!(
            lang_registry::is_grammar_loaded("typescript"),
            "typescript grammar must be loaded for parser outcome test"
        );
        let outcome = parse_file_from_content_detailed(
            b"export function broken( {\n  return 1 + ;\n",
            "typescript",
        );
        assert!(
            matches!(outcome, ParseOutcome::Parsed(_)),
            "syntax errors that still produce a tree must not be a ParseFailed outcome"
        );
    }

    #[test]
    fn parser_without_language_returns_none_representing_no_tree() {
        let mut parser = Parser::new();
        assert!(parser.parse(b"export const x = 1;", None).is_none());
    }
}
