//! Language plugin system — runtime-loaded tree-sitter grammars.
//!
//! Plugins live in ~/.sentrux/plugins/<lang>/ and follow the Sentrux Plugin Spec:
//! - plugin.toml (manifest with metadata, capabilities, checksums)
//! - grammars/<platform>.so|.dylib (compiled tree-sitter grammar)
//! - queries/tags.scm (tree-sitter queries for structural extraction)
//!
//! Plugins are loaded at startup and registered alongside built-in languages.
//! Plugin languages take priority over built-in (allows user overrides).
//!
//! With the `bundled-grammars` feature the core languages are compiled into the binary and
//! need no plugin directory.

#[cfg(feature = "bundled-grammars")]
pub mod bundled;
pub mod embedded;
pub mod loader;
pub mod manifest;
pub mod profile;

pub use loader::{
    LoadedPlugin, PluginLoadError, PluginSource, active_plugins_dir, load_all_plugins, plugins_dir,
};
pub use manifest::PluginManifest;
pub use profile::{LanguageProfile, LanguageSemantics, LanguageThresholds, ComplexityNodes, ProjectConfig, ResolverConfig, DEFAULT_PROFILE};

/// True when the core language grammars are compiled into this binary.
pub const HAS_BUNDLED_GRAMMARS: bool = cfg!(feature = "bundled-grammars");

/// True when the grammar for `lang` is compiled into this binary.
pub fn is_bundled(lang: &str) -> bool {
    #[cfg(feature = "bundled-grammars")]
    return bundled::names().any(|name| name == lang);
    #[cfg(not(feature = "bundled-grammars"))]
    {
        let _ = lang;
        false
    }
}

fn sync_single_plugin(
    dir: &std::path::Path,
    name: &str,
    toml_content: &str,
    scm_content: &str,
) -> Result<(), String> {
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
        return Ok(());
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

    Ok(())
}

/// Sync all embedded plugins into `dir`, continuing past per-plugin write errors
/// and returning every collected error if any plugin failed.
fn sync_embedded_plugins_in(dir: &std::path::Path) -> Result<(), Vec<String>> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        return Err(vec![format!(
            "Failed to create plugins directory {}: {e}",
            dir.display()
        )]);
    }

    let mut errors = Vec::new();
    for &(name, toml_content, scm_content) in embedded::EMBEDDED_PLUGINS {
        if let Err(err) = sync_single_plugin(dir, name, toml_content, scm_content) {
            errors.push(err);
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Sync embedded plugin configs to ~/.sentrux/plugins/ (or `SENTRUX_PLUGINS_DIR`),
/// collecting errors across all plugins and returning an error if any write fails.
/// Preserves grammar binary files (.so/.dylib/.dll).
pub fn try_sync_embedded_plugins() -> Result<std::path::PathBuf, String> {
    let dir = plugins_dir().ok_or_else(|| "Cannot determine plugins directory".to_string())?;
    sync_embedded_plugins_in(&dir)
        .map(|()| dir)
        .map_err(|errs| errs.join("\n"))
}

/// Best-effort sync of embedded plugin configs at startup (logs errors only under `SENTRUX_DEBUG=1`).
/// Continues syncing remaining plugins even if one plugin encounters a write error.
pub fn sync_embedded_plugins() {
    let Some(dir) = plugins_dir() else {
        crate::debug_log!("[plugin] sync failed: Cannot determine plugins directory");
        return;
    };
    if let Err(errors) = sync_embedded_plugins_in(&dir) {
        for err in errors {
            crate::debug_log!("[plugin] sync failed: {err}");
        }
    }
}

#[cfg(test)]
mod sync_tests {
    use super::*;

    #[test]
    fn sync_continues_past_write_errors_and_collects_all_failures() {
        let dir = std::env::temp_dir().join(format!(
            "sentrux_plugin_sync_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("bash/plugin.toml")).unwrap();
        std::fs::create_dir_all(dir.join("rust/plugin.toml")).unwrap();

        let errs = sync_embedded_plugins_in(&dir).expect_err("blocked plugins must return errors");
        assert_eq!(errs.len(), 2, "expected errors for both blocked plugins: {errs:?}");
        assert!(errs.iter().any(|e| e.contains("bash")), "missing bash error: {errs:?}");
        assert!(errs.iter().any(|e| e.contains("rust")), "missing rust error: {errs:?}");
        assert!(
            dir.join("typescript/plugin.toml").is_file(),
            "subsequent plugins must still be synced after earlier write errors"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
