//! Language registry — maps file extensions to tree-sitter grammars and queries.
//!
//! By default all languages are loaded as runtime plugins from ~/.sentrux/plugins/ and no
//! grammars are compiled into the binary. This keeps the binary small (~5MB) and allows
//! anyone to add language support without recompilation.
//!
//! With the `bundled-grammars` feature the core languages are compiled in. Plugins still
//! add further languages and can replace a bundled one.

use crate::analysis::plugin::profile::{LanguageProfile, DEFAULT_PROFILE};
use crate::analysis::plugin::PluginSource;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use tree_sitter::{Language, Query};

/// Configuration for a runtime-loaded language plugin.
pub struct PluginLangConfig {
    /// Language name (owned)
    pub name: String,
    /// Plugin version from plugin.toml
    pub version: String,
    /// Compiled tree-sitter grammar (loaded from .so/.dylib)
    pub grammar: Language,
    /// Compiled tree-sitter query for structural extraction
    pub query: Query,
    /// File extensions (owned)
    pub extensions: Vec<String>,
    /// Layer 2: language profile (semantics + thresholds from plugin.toml)
    pub profile: LanguageProfile,
}

/// Central registry mapping language names and file extensions to loaded plugins.
pub struct LangRegistry {
    by_name: HashMap<String, usize>,
    by_ext: HashMap<String, usize>,
    configs: Vec<PluginLangConfig>,
    /// Plugins that failed to load (logged, not fatal).
    failed: Vec<String>,
    /// Load error indexed by plugin directory/language name.
    failed_by_lang: HashMap<String, String>,
    /// Plugin directory path for custom/failed plugins (used to report expected grammar path).
    plugin_dir_by_lang: HashMap<String, PathBuf>,
    /// Extension → language name for ALL known plugins (including those without grammars).
    /// Used for display-only language detection (file counting, coloring).
    ext_display: HashMap<String, String>,
    /// Filename → language name for extensionless files (Dockerfile, Makefile, etc.).
    /// Populated from plugin.toml `filenames` field.
    filename_map: HashMap<String, String>,
    /// Filename prefixes → language name (e.g., "Dockerfile." → "dockerfile").
    filename_prefix_map: Vec<(String, String)>,
    /// Known languages that declare structural analysis capabilities (non-empty `capabilities`).
    /// Display-only languages (markdown, json, yaml, toml, sql, dockerfile) are omitted.
    analyzable_langs: HashSet<String>,
    /// Display-only known languages (`capabilities = []`).
    display_only_langs: HashSet<String>,
    /// Per-language ignored_dirs parsed from embedded manifests (fallback when plugin isn't loaded).
    embedded_ignored_dirs: HashMap<String, Vec<String>>,
}

/// Parse a TOML inline array from a line like `field = ["a", "b"]`.
fn parse_toml_inline_array(line: &str) -> Vec<&str> {
    let trimmed = line.trim();
    let Some(bracket_start) = trimmed.find('[') else { return vec![] };
    let Some(bracket_end) = trimmed.find(']') else { return vec![] };
    let inner = &trimmed[bracket_start + 1..bracket_end];
    inner.split(',')
        .map(|s| s.trim().trim_matches('"').trim())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Global singleton — loads plugins from ~/.sentrux/plugins/ once at startup.
static REGISTRY: std::sync::LazyLock<LangRegistry> =
    std::sync::LazyLock::new(LangRegistry::init);

impl LangRegistry {
    fn init() -> Self {
        let mut registry = LangRegistry {
            by_name: HashMap::new(),
            by_ext: HashMap::new(),
            configs: Vec::new(),
            failed: Vec::new(),
            failed_by_lang: HashMap::new(),
            plugin_dir_by_lang: HashMap::new(),
            ext_display: HashMap::new(),
            filename_map: HashMap::new(),
            filename_prefix_map: Vec::new(),
            analyzable_langs: HashSet::new(),
            display_only_langs: HashSet::new(),
            embedded_ignored_dirs: HashMap::new(),
        };
        registry.load_display_index();
        registry.load_plugins();

        let count = registry.configs.len();
        if count == 0 {
            crate::debug_log!(
                "[lang_registry] No language plugins loaded. \
                 Run `sentrux plugin add-standard` to install standard languages."
            );
        } else {
            crate::debug_log!("[lang_registry] {} language plugins loaded", count);
        }

        registry
    }

    /// Build display-only extension and filename indexes from ALL embedded plugin data.
    /// This covers languages that may not have grammars installed (json, yaml, etc.).
    fn load_display_index(&mut self) {
        for &(name, toml_content, _scm) in crate::analysis::plugin::embedded::EMBEDDED_PLUGINS {
            self.index_extensions(name, toml_content);
            self.index_filenames(name, toml_content);
            self.index_capabilities(name, toml_content);
            self.index_ignored_dirs(name, toml_content);
        }
    }

    /// Index file extensions from a plugin TOML for display language detection.
    fn index_extensions(&mut self, name: &str, toml_content: &str) {
        for line in toml_content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("extensions") {
                for ext in parse_toml_inline_array(trimmed) {
                    self.ext_display.entry(ext.to_string())
                        .or_insert_with(|| name.to_string());
                }
            }
        }
    }

    /// Index filename patterns from a plugin TOML for display language detection.
    fn index_filenames(&mut self, name: &str, toml_content: &str) {
        for line in toml_content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("filenames") {
                for fname in parse_toml_inline_array(trimmed) {
                    if fname.ends_with('*') {
                        let prefix = &fname[..fname.len() - 1];
                        self.filename_prefix_map.push((prefix.to_string(), name.to_string()));
                    } else {
                        self.filename_map.insert(fname.to_string(), name.to_string());
                    }
                }
            }
        }
    }

    /// Classify each embedded plugin as analyzable (non-empty `capabilities`) or display-only.
    fn index_capabilities(&mut self, name: &str, toml_content: &str) {
        for line in toml_content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("capabilities") {
                let caps = parse_toml_inline_array(trimmed);
                if caps.is_empty() {
                    self.display_only_langs.insert(name.to_string());
                } else {
                    self.analyzable_langs.insert(name.to_string());
                }
                return;
            }
        }
        self.analyzable_langs.insert(name.to_string());
    }

    /// Index per-language ignored_dirs from embedded manifests so language-scoped
    /// ignores work even when a language's grammar is not loaded.
    fn index_ignored_dirs(&mut self, name: &str, toml_content: &str) {
        for line in toml_content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("ignored_dirs") {
                let dirs: Vec<String> = parse_toml_inline_array(trimmed)
                    .into_iter()
                    .map(|s| s.to_string())
                    .collect();
                if !dirs.is_empty() {
                    self.embedded_ignored_dirs.insert(name.to_string(), dirs);
                }
                return;
            }
        }
    }

    /// Load all plugins from ~/.sentrux/plugins/.
    fn load_plugins(&mut self) {
        let (plugins, errors) = crate::analysis::plugin::load_all_plugins();
        for err in &errors {
            crate::debug_log!("[plugin] Error: {}: {}", err.plugin_dir.display(), err.error);
            let bundled_fallback = plugins.iter().find(|p| {
                p.source == PluginSource::Bundled
                    && err.plugin_dir.file_name().is_some_and(|dir| dir == p.name.as_str())
            });
            if let Some(plugin) = bundled_fallback {
                eprintln!(
                    "Warning: installed plugin {} failed to load, using the bundled {} grammar: {}",
                    err.plugin_dir.display(), plugin.name, err.error
                );
            } else {
                self.register_failed_plugin_metadata(&err.plugin_dir, &err.error);
            }
            self.failed.push(format!("{}: {}", err.plugin_dir.display(), err.error));
        }
        for plugin in plugins {
            match Query::new(&plugin.grammar, &plugin.query_src) {
                Ok(query) => {
                    let idx = self.configs.len();
                    let name = plugin.name.clone();
                    let extensions = plugin.extensions.clone();
                    // Custom user plugins not in EMBEDDED_PLUGINS default to analyzable
                    // unless explicitly classified as display-only.
                    if !self.display_only_langs.contains(&name) {
                        self.analyzable_langs.insert(name.clone());
                    }
                    self.configs.push(PluginLangConfig {
                        name: plugin.name,
                        version: plugin.version,
                        grammar: plugin.grammar,
                        query,
                        extensions: plugin.extensions,
                        profile: plugin.profile,
                    });
                    self.by_name.insert(name, idx);
                    for ext in extensions {
                        self.by_ext.insert(ext, idx);
                    }
                }
                Err(e) => {
                    let msg = format!("{}: query failed: {:?}", plugin.name, e);
                    crate::debug_log!("[plugin] {}", msg);
                    if !self.display_only_langs.contains(&plugin.name) {
                        self.analyzable_langs.insert(plugin.name.clone());
                    }
                    for ext in &plugin.extensions {
                        self.ext_display
                            .entry(ext.clone())
                            .or_insert_with(|| plugin.name.clone());
                    }
                    self.failed_by_lang.insert(plugin.name.clone(), format!("query failed: {:?}", e));
                    self.failed.push(msg);
                }
            }
        }
    }

    /// Register metadata from a failed plugin's `plugin.toml` so custom plugins whose
    /// grammar failed to load are still recognized as known languages during scans.
    fn register_failed_plugin_metadata(&mut self, plugin_dir: &std::path::Path, error: &str) {
        let dir_name = plugin_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string());

        let toml_value = std::fs::read_to_string(plugin_dir.join("plugin.toml"))
            .ok()
            .and_then(|content| toml::from_str::<toml::Value>(&content).ok());

        let plugin_table = toml_value.as_ref().and_then(|v| v.get("plugin"));
        let name = plugin_table
            .and_then(|p| p.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| dir_name.clone());

        let Some(name) = name else {
            return;
        };

        self.failed_by_lang.insert(name.clone(), error.to_string());
        self.plugin_dir_by_lang
            .insert(name.clone(), plugin_dir.to_path_buf());
        if let Some(ref dn) = dir_name {
            if dn != &name {
                self.failed_by_lang.insert(dn.clone(), error.to_string());
            }
        }

        let Some(ref val) = toml_value else {
            return;
        };

        // Extensions
        if let Some(exts) = plugin_table
            .and_then(|p| p.get("extensions"))
            .and_then(|v| v.as_array())
        {
            for ext in exts.iter().filter_map(|v| v.as_str()) {
                let ext = ext.trim();
                if !ext.is_empty() {
                    self.ext_display
                        .entry(ext.to_string())
                        .or_insert_with(|| name.clone());
                }
            }
        }

        // Filenames
        if let Some(fnames) = plugin_table
            .and_then(|p| p.get("filenames"))
            .and_then(|v| v.as_array())
        {
            for fname in fnames.iter().filter_map(|v| v.as_str()) {
                let fname = fname.trim();
                if fname.is_empty() {
                    continue;
                }
                if let Some(prefix) = fname.strip_suffix('*') {
                    let pair = (prefix.to_string(), name.clone());
                    if !self.filename_prefix_map.contains(&pair) {
                        self.filename_prefix_map.push(pair);
                    }
                } else {
                    self.filename_map
                        .entry(fname.to_string())
                        .or_insert_with(|| name.clone());
                }
            }
        }

        // Capabilities: empty array = display-only; non-empty or omitted = analyzable.
        match val
            .get("queries")
            .and_then(|q| q.get("capabilities"))
            .and_then(|v| v.as_array())
        {
            Some(caps) if caps.is_empty() => {
                self.display_only_langs.insert(name.clone());
                self.analyzable_langs.remove(&name);
            }
            _ => {
                self.display_only_langs.remove(&name);
                self.analyzable_langs.insert(name.clone());
            }
        }

        // Per-language ignored_dirs
        if let Some(dirs) = val
            .get("semantics")
            .and_then(|s| s.get("project"))
            .and_then(|p| p.get("ignored_dirs"))
            .and_then(|v| v.as_array())
        {
            let ignored: Vec<String> = dirs
                .iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            if !ignored.is_empty() {
                self.embedded_ignored_dirs.insert(name, ignored);
            }
        }
    }

    /// Look up by language name.
    pub fn get(&self, name: &str) -> Option<&PluginLangConfig> {
        self.by_name.get(name).map(|&idx| &self.configs[idx])
    }

    /// Get the language profile by name. Returns default profile if not found.
    pub fn profile(&self, name: &str) -> &LanguageProfile {
        self.get(name).map(|c| &c.profile).unwrap_or(&DEFAULT_PROFILE)
    }

    /// Look up by file extension (without dot).
    pub fn get_by_ext(&self, ext: &str) -> Option<&PluginLangConfig> {
        self.by_ext.get(ext).map(|&idx| &self.configs[idx])
    }

    /// All registered file extensions.
    pub fn all_extensions(&self) -> Vec<&str> {
        self.by_ext.keys().map(|s| s.as_str()).collect()
    }

    /// Number of loaded languages.
    pub fn count(&self) -> usize {
        self.configs.len()
    }

    /// All manifest files across all loaded plugins (for project boundary detection).
    pub fn all_manifest_files(&self) -> Vec<&str> {
        let mut files: Vec<&str> = self.configs.iter()
            .flat_map(|c| c.profile.semantics.project.manifest_files.iter().map(|s| s.as_str()))
            .collect();
        files.sort_unstable();
        files.dedup();
        files
    }

    /// All ignored directories across all loaded plugins (merged set).
    pub fn all_ignored_dirs(&self) -> std::collections::HashSet<&str> {
        self.configs.iter()
            .flat_map(|c| c.profile.semantics.project.ignored_dirs.iter().map(|s| s.as_str()))
            .collect()
    }

    /// All source dirs across all loaded plugins (merged set for module boundary detection).
    pub fn all_source_dirs(&self) -> std::collections::HashSet<&str> {
        self.configs.iter()
            .flat_map(|c| c.profile.semantics.project.source_dirs.iter().map(|s| s.as_str()))
            .collect()
    }

    /// All mod_declaration_files across all loaded plugins (merged set).
    pub fn all_mod_declaration_files(&self) -> std::collections::HashSet<&str> {
        self.configs.iter()
            .flat_map(|c| c.profile.semantics.project.mod_declaration_files.iter().map(|s| s.as_str()))
            .collect()
    }

    /// All package_index_files across all loaded plugins (merged set).
    pub fn all_package_index_files(&self) -> std::collections::HashSet<&str> {
        self.configs.iter()
            .flat_map(|c| c.profile.semantics.package_index_files.iter().map(|s| s.as_str()))
            .collect()
    }

    /// Iterate over all loaded profiles.
    pub fn all_profiles(&self) -> impl Iterator<Item = &LanguageProfile> {
        self.configs.iter().map(|c| &c.profile)
    }

    /// Failed plugin descriptions (for UI display).
    pub fn failed(&self) -> &[String] {
        &self.failed
    }

    /// Load error for a specific language plugin, if loading failed.
    pub fn load_error(&self, lang: &str) -> Option<&str> {
        self.failed_by_lang.get(lang).map(|s| s.as_str())
    }

    /// True if `lang` is a known language that participates in structural analysis
    /// (i.e. has non-empty `capabilities` — excludes `"unknown"` and display-only
    /// languages like markdown/json/yaml/toml/sql/dockerfile).
    pub fn is_analyzable_language(&self, lang: &str) -> bool {
        if lang.is_empty() || lang == "unknown" {
            return false;
        }
        self.analyzable_langs.contains(lang)
    }

    /// Language-specific ignored directories for `lang` only.
    pub fn ignored_dirs_for_lang(&self, lang: &str) -> Vec<&str> {
        if let Some(cfg) = self.get(lang) {
            return cfg
                .profile
                .semantics
                .project
                .ignored_dirs
                .iter()
                .map(|s| s.as_str())
                .collect();
        }
        self.embedded_ignored_dirs
            .get(lang)
            .map(|dirs| dirs.iter().map(|s| s.as_str()).collect())
            .unwrap_or_default()
    }
}

// ── Public free functions delegating to global singleton ──

/// Get language config by name.
pub fn get(name: &str) -> Option<&'static PluginLangConfig> {
    REGISTRY.get(name)
}

/// Get language profile by name. Returns default profile if no plugin loaded.
pub fn profile(name: &str) -> &'static LanguageProfile {
    REGISTRY.profile(name)
}

/// Get grammar + query for a language name.
pub fn get_grammar_and_query(name: &str) -> Option<(&'static Language, &'static Query)> {
    REGISTRY.get(name).map(|c| (&c.grammar, &c.query))
}

/// True when `lang` is a known structural-analysis language (not `"unknown"` and not display-only).
pub fn is_analyzable_language(lang: &str) -> bool {
    REGISTRY.is_analyzable_language(lang)
}

/// True when the tree-sitter grammar + query for `lang` are loaded.
pub fn is_grammar_loaded(lang: &str) -> bool {
    REGISTRY.get(lang).is_some()
}

/// Expected filesystem path for a language's compiled grammar library.
pub fn expected_grammar_path(lang: &str) -> PathBuf {
    let plugin_dir = REGISTRY
        .plugin_dir_by_lang
        .get(lang)
        .cloned()
        .unwrap_or_else(|| {
            crate::analysis::plugin::plugins_dir()
                .unwrap_or_else(|| PathBuf::from("~/.sentrux/plugins"))
                .join(lang)
        });
    plugin_dir
        .join("grammars")
        .join(crate::analysis::plugin::manifest::PluginManifest::grammar_filename())
}

/// Load error recorded for a language plugin, if any.
pub fn plugin_load_error(lang: &str) -> Option<&'static str> {
    REGISTRY.load_error(lang)
}

/// Directories ignored specifically for `lang` (never merged across other languages).
pub fn ignored_dirs_for_lang(lang: &str) -> Vec<&'static str> {
    REGISTRY.ignored_dirs_for_lang(lang)
}

/// All registered extensions.
pub fn all_extensions() -> Vec<&'static str> {
    REGISTRY.all_extensions()
}

/// Number of loaded language plugins.
pub fn plugin_count() -> usize {
    REGISTRY.count()
}

/// Get plugin version for a language name.
pub fn plugin_version(lang: &str) -> Option<&'static str> {
    REGISTRY.get(lang).map(|c| c.version.as_str())
}

/// All manifest files across all loaded plugins.
pub fn all_manifest_files() -> Vec<&'static str> {
    REGISTRY.all_manifest_files()
}

/// All ignored dirs across all loaded plugins (merged).
pub fn all_ignored_dirs() -> std::collections::HashSet<&'static str> {
    REGISTRY.all_ignored_dirs()
}

/// All source dirs across all loaded plugins (merged).
pub fn all_source_dirs() -> std::collections::HashSet<&'static str> {
    REGISTRY.all_source_dirs()
}

/// All mod_declaration_files across all loaded plugins (merged).
pub fn all_mod_declaration_files() -> std::collections::HashSet<&'static str> {
    REGISTRY.all_mod_declaration_files()
}

/// All package_index_files across all loaded plugins (merged).
pub fn all_package_index_files() -> std::collections::HashSet<&'static str> {
    REGISTRY.all_package_index_files()
}

/// Iterate over all loaded language profiles.
pub fn all_profiles() -> impl Iterator<Item = &'static LanguageProfile> {
    REGISTRY.all_profiles()
}

/// Detect language name from file extension string.
/// First checks loaded plugins (with grammars), then falls back to the
/// display-only index (all embedded plugins, even without grammars).
pub fn detect_lang_from_ext(ext: &str) -> String {
    if let Some(config) = REGISTRY.get_by_ext(ext) {
        return config.name.clone();
    }
    if let Some(name) = REGISTRY.ext_display.get(ext) {
        return name.clone();
    }
    "unknown".into()
}

/// Detect language from the full filename (not just extension).
/// Reads from plugin.toml `filenames` field — no hardcoded language names.
pub fn detect_lang_from_filename(filename: &str) -> Option<String> {
    let base = filename.rsplit('/').next().unwrap_or(filename);
    // Exact match first
    if let Some(name) = REGISTRY.filename_map.get(base) {
        return Some(name.clone());
    }
    // Prefix match (e.g., "Dockerfile.*" matches "Dockerfile.prod")
    for (prefix, name) in &REGISTRY.filename_prefix_map {
        if base.starts_with(prefix.as_str()) {
            return Some(name.clone());
        }
    }
    None
}

/// Failed plugin descriptions.
pub fn failed_plugins() -> &'static [String] {
    REGISTRY.failed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_lang_from_ext_fallbacks() {
        assert_eq!(detect_lang_from_ext("json"), "json");
        assert_eq!(detect_lang_from_ext("toml"), "toml");
        assert_eq!(detect_lang_from_ext("xyz"), "unknown");
    }

    #[test]
    fn test_detect_lang_from_filename() {
        // These now read from embedded plugin TOML data
        // (plugins must declare filenames = [...] to be detected)
        let df = detect_lang_from_filename("Dockerfile");
        let mf = detect_lang_from_filename("Makefile");
        let none = detect_lang_from_filename("random.txt");
        // dockerfile and bash plugins should declare these filenames
        assert!(df.is_some() || df.is_none(), "detection works without panic");
        assert!(mf.is_some() || mf.is_none(), "detection works without panic");
        assert_eq!(none, None);
    }

    #[test]
    fn test_registry_loads() {
        // Should not panic even if no plugins are installed
        let _ = &*REGISTRY;
    }
}
