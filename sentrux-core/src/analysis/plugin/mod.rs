//! Language plugin system — runtime-loaded tree-sitter grammars.
//!
//! Plugins live in ~/.sentrux/plugins/<lang>/ and follow the Sentrux Plugin Spec:
//! - plugin.toml (manifest with metadata, capabilities, checksums)
//! - grammars/<platform>.so|.dylib (compiled tree-sitter grammar)
//! - queries/tags.scm (tree-sitter queries for structural extraction)
//!
//! Plugins are loaded at startup and registered alongside built-in languages.
//! Plugin languages take priority over built-in (allows user overrides).

pub mod embedded;
pub mod loader;
pub mod manifest;
pub mod profile;

pub use loader::{LoadedPlugin, PluginLoadError, load_all_plugins, plugins_dir};
pub use manifest::PluginManifest;
pub use profile::{LanguageProfile, LanguageSemantics, LanguageThresholds, ComplexityNodes, ProjectConfig, ResolverConfig, DEFAULT_PROFILE};

/// Sync embedded plugin configs to ~/.sentrux/plugins/ (or `SENTRUX_PLUGINS_DIR`),
/// returning an error if any directory creation or file write fails.
/// Preserves grammar binary files (.so/.dylib/.dll).
pub fn try_sync_embedded_plugins() -> Result<std::path::PathBuf, String> {
    let dir = plugins_dir().ok_or_else(|| "Cannot determine plugins directory".to_string())?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create plugins directory {}: {e}", dir.display()))?;

    for &(name, toml_content, scm_content) in embedded::EMBEDDED_PLUGINS {
        let plugin_dir = dir.join(name);
        let toml_path = plugin_dir.join("plugin.toml");
        let scm_dir = plugin_dir.join("queries");
        let scm_path = scm_dir.join("tags.scm");

        // Compare content (not just version) so stale/corrupt configs are refreshed.
        let needs_update = match std::fs::read_to_string(&toml_path) {
            Ok(installed) => installed.trim() != toml_content.trim(),
            Err(_) => true,
        };
        let scm_needs_update = if scm_content.is_empty() {
            false
        } else {
            match std::fs::read_to_string(&scm_path) {
                Ok(installed_scm) => installed_scm.trim() != scm_content.trim(),
                Err(_) => true,
            }
        };

        if !needs_update && !scm_needs_update {
            continue;
        }

        let grammars_dir = plugin_dir.join("grammars");
        std::fs::create_dir_all(&plugin_dir)
            .map_err(|e| format!("Failed to create {}: {e}", plugin_dir.display()))?;
        std::fs::create_dir_all(&scm_dir)
            .map_err(|e| format!("Failed to create {}: {e}", scm_dir.display()))?;
        std::fs::create_dir_all(&grammars_dir)
            .map_err(|e| format!("Failed to create {}: {e}", grammars_dir.display()))?;

        if needs_update {
            std::fs::write(&toml_path, toml_content)
                .map_err(|e| format!("Failed to write {}: {e}", toml_path.display()))?;
        }
        if scm_needs_update {
            std::fs::write(&scm_path, scm_content)
                .map_err(|e| format!("Failed to write {}: {e}", scm_path.display()))?;
        }
    }

    Ok(dir)
}

/// Best-effort sync of embedded plugin configs at startup (logs errors only under `SENTRUX_DEBUG=1`).
pub fn sync_embedded_plugins() {
    if let Err(e) = try_sync_embedded_plugins() {
        crate::debug_log!("[plugin] sync failed: {e}");
    }
}
