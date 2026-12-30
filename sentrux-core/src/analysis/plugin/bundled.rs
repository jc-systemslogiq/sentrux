//! Grammars compiled into the binary (feature `bundled-grammars`).
//!
//! Each grammar is paired with the `plugin.toml` and `tags.scm` that build.rs embeds from
//! `plugins/<lang>/`. Loading them touches neither the filesystem nor the network.

use super::embedded::EMBEDDED_PLUGINS;
use super::loader::{LoadedPlugin, PluginLoadError, PluginSource};
use super::manifest::PluginManifest;
use std::path::Path;
use tree_sitter_language::LanguageFn;

extern "C" {
    /// Compiled from `vendor/tree-sitter-scss` by build.rs.
    fn tree_sitter_scss() -> *const ();
    /// Compiled from `vendor/tree-sitter-vue` by build.rs.
    fn tree_sitter_vue() -> *const ();
}

/// Statically linked grammars, keyed by plugin name.
const GRAMMARS: &[(&str, LanguageFn)] = &[
    ("bash", tree_sitter_bash::LANGUAGE),
    ("c", tree_sitter_c::LANGUAGE),
    ("css", tree_sitter_css::LANGUAGE),
    ("html", tree_sitter_html::LANGUAGE),
    ("java", tree_sitter_java::LANGUAGE),
    ("javascript", tree_sitter_javascript::LANGUAGE),
    ("lua", tree_sitter_lua::LANGUAGE),
    ("powershell", tree_sitter_powershell::LANGUAGE),
    ("python", tree_sitter_python::LANGUAGE),
    ("rust", tree_sitter_rust::LANGUAGE),
    // Safety: `tree_sitter_scss` is the generated entry point and returns a static TSLanguage.
    ("scss", unsafe { LanguageFn::from_raw(tree_sitter_scss) }),
    ("swift", tree_sitter_swift::LANGUAGE),
    ("tsx", tree_sitter_typescript::LANGUAGE_TSX),
    ("typescript", tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
    // Safety: `tree_sitter_vue` is the generated entry point and returns a static TSLanguage.
    ("vue", unsafe { LanguageFn::from_raw(tree_sitter_vue) }),
];

/// Names of the languages compiled into this binary.
pub fn names() -> impl Iterator<Item = &'static str> {
    GRAMMARS.iter().map(|&(name, _)| name)
}

/// Load every bundled language. A failure means the grammar and its `tags.scm` do not
/// match; it is returned as an error so that scans of that language fail closed.
pub(super) fn load() -> (Vec<LoadedPlugin>, Vec<PluginLoadError>) {
    let mut loaded = Vec::new();
    let mut errors = Vec::new();
    for &(name, grammar) in GRAMMARS {
        match load_one(name, grammar) {
            Ok(plugin) => loaded.push(plugin),
            Err(error) => errors.push(PluginLoadError {
                plugin_dir: Path::new("<bundled>").join(name),
                error,
            }),
        }
    }
    (loaded, errors)
}

fn load_one(name: &str, grammar: LanguageFn) -> Result<LoadedPlugin, String> {
    let &(_, toml_src, query_src) = EMBEDDED_PLUGINS
        .iter()
        .find(|&&(n, _, _)| n == name)
        .ok_or_else(|| "No embedded plugin config".to_string())?;
    let manifest = PluginManifest::parse(toml_src)
        .map_err(|e| format!("Failed to parse embedded plugin.toml: {e}"))?;
    LoadedPlugin::new(manifest, query_src.to_string(), grammar.into(), PluginSource::Bundled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_grammar_compiles_its_query() {
        assert_eq!(
            names().collect::<Vec<_>>(),
            [
                "bash", "c", "css", "html", "java", "javascript", "lua", "powershell", "python",
                "rust", "scss", "swift", "tsx", "typescript", "vue"
            ]
        );
        let (loaded, errors) = load();
        assert!(errors.is_empty(), "bundled grammars must load: {errors:?}");
        assert_eq!(loaded.len(), GRAMMARS.len());
        for plugin in &loaded {
            tree_sitter::Query::new(&plugin.grammar, &plugin.query_src)
                .unwrap_or_else(|e| panic!("{}: tags.scm does not compile: {e:?}", plugin.name));
            assert_eq!(plugin.source, PluginSource::Bundled);
        }
    }
}
