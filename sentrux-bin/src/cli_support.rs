//! What the CLI commands share: the output format, JSON rendering and scan limits.

use sentrux_core::analysis::scanner;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum OutputFormat {
    Text,
    Json,
}

/// Inject `schema_version`, `coverage`, and optionally `unresolved_internal` into a JSON report.
pub(crate) fn render_versioned_json(
    mut value: serde_json::Value,
    coverage: &scanner::ScanCoverage,
    unresolved: Option<&[scanner::UnresolvedImport]>,
) -> Result<String, serde_json::Error> {
    if let serde_json::Value::Object(ref mut map) = value {
        map.insert(
            "schema_version".to_string(),
            serde_json::json!(sentrux_core::REPORT_SCHEMA_VERSION),
        );
        map.insert("coverage".to_string(), serde_json::to_value(coverage)?);
        if let Some(items) = unresolved {
            map.insert(
                "unresolved_internal".to_string(),
                serde_json::to_value(items)?,
            );
        }
    }
    serde_json::to_string_pretty(&value)
}

pub(crate) fn cli_scan_limits() -> scanner::common::ScanLimits {
    let s = sentrux_core::core::settings::Settings::default();
    scanner::common::ScanLimits {
        max_file_size_kb: s.max_file_size_kb,
        max_parse_size_kb: s.max_parse_size_kb,
        max_call_targets: s.max_call_targets,
    }
}
