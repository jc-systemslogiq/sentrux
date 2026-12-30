//! Sentrux binary — GUI, CLI, and MCP entry points.
//!
//! All logic lives in `sentrux-core`. This crate is just the entry point
//! that wires together the three modes:
//! - GUI mode (default): interactive treemap/blueprint visualizer
//! - MCP mode (`sentrux mcp`): Model Context Protocol server for AI agent integration
//! - Check mode (`sentrux check [path]`): CLI architectural rules enforcement
//! - Gate mode (`sentrux gate [--save] [path]`): structural regression testing
//! - Debt mode (`sentrux debt [path]`): advisory refactoring target report
//!
//! Builds without the `gui` feature have every mode except the GUI.

use clap::{Parser, Subcommand};
use sentrux_core::analysis;
use sentrux_core::analysis::plugin::PluginSource;
use sentrux_core::app;
use sentrux_core::core;
use sentrux_core::metrics;

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

fn edition_name() -> &'static str {
    let tier = sentrux_core::license::current_tier();
    if tier >= sentrux_core::license::Tier::Pro {
        "Pro"
    } else {
        ""            // Don't show "Free" or "Community" — just "sentrux"
    }
}

fn version_string() -> &'static str {
    use std::sync::OnceLock;
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| {
        let edition = edition_name();
        let base = if edition.is_empty() {
            format!(
                "{} (commit {}, schema {})",
                env!("CARGO_PKG_VERSION"),
                sentrux_core::GIT_COMMIT,
                sentrux_core::REPORT_SCHEMA_VERSION,
            )
        } else {
            format!(
                "{} ({}, commit {}, schema {})",
                env!("CARGO_PKG_VERSION"),
                edition,
                sentrux_core::GIT_COMMIT,
                sentrux_core::REPORT_SCHEMA_VERSION,
            )
        };
        if let Some(latest) = sentrux_core::app::update_check::available_update() {
            format!("{}\n  Update available: v{} → brew upgrade sentrux", base, latest)
        } else {
            base
        }
    })
}

#[derive(Parser)]
#[command(
    name = "sentrux",
    about = "Live codebase visualization and structural quality gate",
    version = version_string(),
    arg_required_else_help = false,
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Directory to open in the GUI
    #[arg(global = false)]
    path: Option<String>,

    /// Start MCP server (hidden alias for `sentrux mcp`)
    #[arg(long = "mcp", hide = true)]
    mcp_flag: bool,

    /// In a git repository, scan only git-tracked files (skip untracked files)
    #[arg(long, global = true)]
    tracked_only: bool,

    /// List relative, alias, and workspace imports that resolved to nothing (with file and line)
    #[arg(long, global = true)]
    unresolved_internal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

/// The change to simulate; exactly one is required.
#[derive(Debug, Default, clap::Args)]
struct WhatIfArgs {
    /// Remove an import edge, formatted as from:to
    #[arg(long)]
    remove_edge: Option<String>,

    /// Add an import edge, formatted as from:to
    #[arg(long)]
    add_edge: Option<String>,

    /// Remove one file from the graph
    #[arg(long)]
    remove_file: Option<String>,

    /// Move one file, formatted as old:new
    #[arg(long)]
    move_file: Option<String>,

    /// Break a cycle, formatted as comma-separated files
    #[arg(long)]
    break_cycle: Option<String>,

    /// Remove the cut edges of every import cycle at once
    #[arg(long)]
    cut_cycles: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Enforce architectural rules defined in .sentrux/rules.toml
    Check {
        /// Directory to check
        #[arg(default_value = ".")]
        path: String,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Structural regression gate — compare against a saved baseline
    Gate {
        /// Save current metrics as the new baseline
        #[arg(long)]
        save: bool,

        /// Directory to gate
        #[arg(default_value = ".")]
        path: String,
    },

    /// Compare two versions of a git repository (`--base <ref> [head]` or `<refA>..<refB>`)
    Compare {
        /// Base git ref to compare against (alternative to `<base>..<head>`)
        #[arg(long)]
        base: Option<String>,

        /// Optional head git ref (with --base) or `<base>..<head>` range; omit for working tree
        #[arg(value_name = "HEAD_OR_RANGE")]
        target: Option<String>,

        /// Repository directory to compare
        #[arg(long, short = 'C', default_value = ".")]
        path: String,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Compare two complete JSON reports (pure report diff)
    CompareReports {
        /// Path to the base JSON report
        base: String,

        /// Path to the head JSON report
        head: String,

        /// Optional file mapping git renames (`git diff -M --name-status` or JSON object)
        #[arg(long)]
        renames: Option<String>,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Print advisory architecture debt targets without failing the build
    Debt {
        /// Directory to inspect
        #[arg(default_value = ".")]
        path: String,

        /// Maximum rows to print per section
        #[arg(long, default_value_t = 10)]
        limit: usize,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Print root-cause-organized architecture diagnostics
    Diagnostics {
        /// Directory to inspect
        #[arg(default_value = ".")]
        path: String,

        /// Maximum rows to print per section
        #[arg(long, default_value_t = 10)]
        limit: usize,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Print focused metrics for one file
    FileDetail {
        /// Directory to inspect
        path: String,

        /// Repo-relative file path
        file: String,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Simulate an architecture graph change without editing files
    WhatIf {
        /// Directory to inspect
        #[arg(default_value = ".")]
        path: String,

        #[command(flatten)]
        action: WhatIfArgs,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Open the GUI with a pre-loaded directory
    Scan {
        /// Directory to visualize
        path: Option<String>,
    },

    /// Start the MCP (Model Context Protocol) server for AI agent integration
    Mcp,

    /// Manage language plugins
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },

    /// Control anonymous aggregate usage analytics
    Analytics {
        #[command(subcommand)]
        action: Option<AnalyticsAction>,
    },

    /// Open browser to purchase / sign in for Sentrux Pro
    Login,

    /// Manage Pro license and plugin
    Pro {
        #[command(subcommand)]
        action: ProAction,
    },
}

#[derive(Subcommand)]
enum ProAction {
    /// Activate Pro with a license key
    Activate {
        /// License key JSON string or path to key file
        key: String,
    },
    /// Show Pro license status
    Status,
    /// Deactivate Pro (remove license + plugin)
    Deactivate,
    /// Update Pro plugin to latest version
    Update,
}

#[derive(Subcommand)]
enum AnalyticsAction {
    /// Turn analytics on
    On,
    /// Turn analytics off
    Off,
}

#[derive(Subcommand)]
enum PluginAction {
    /// List installed plugins
    List,

    /// Install all standard language plugins
    AddStandard,

    /// Install a single language plugin from the plugin registry
    Add {
        /// Plugin name (e.g. "python", "rust")
        name: String,
    },

    /// Remove an installed plugin
    Remove {
        /// Plugin name to remove
        name: String,
    },

    /// Create a new plugin template
    Init {
        /// Language name for the new plugin
        name: String,
    },

    /// Validate a plugin directory
    Validate {
        /// Path to the plugin directory
        dir: String,
    },

    /// Write embedded plugin configs (plugin.toml and queries/tags.scm) without network access
    Sync,
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

/// Result of [`run`]. GUI builds return eframe's error type.
#[cfg(feature = "gui")]
pub type RunResult = eframe::Result<()>;
/// Result of [`run`].
#[cfg(not(feature = "gui"))]
pub type RunResult = Result<(), Box<dyn std::error::Error>>;

pub fn run() -> RunResult {
    // Initialize license + Pro plugin (reads ~/.sentrux/license.key, loads pro.dylib if valid)
    sentrux_core::license::init();

    // Parse CLI before touching local plugin configs so --version / --help stay pure.
    let cli = Cli::parse();

    // Sync embedded plugin configs locally without any network access.
    // Grammar binaries are never downloaded automatically at startup or during a scan.
    // Skip implicit sync for `plugin remove`, explicit `plugin sync`, and pure `compare-reports`.
    // Builds with bundled grammars read the embedded configs directly and never sync implicitly.
    let skip_implicit_sync = sentrux_core::analysis::plugin::HAS_BUNDLED_GRAMMARS || matches!(
        cli.command,
        Some(Command::Plugin {
            action: PluginAction::Remove { .. } | PluginAction::Sync
        }) | Some(Command::CompareReports { .. })
    );
    if !skip_implicit_sync {
        sentrux_core::analysis::plugin::sync_embedded_plugins();
    }

    // Hidden --mcp flag for backward compat with MCP client configs
    if cli.mcp_flag {
        app::mcp_server::run_mcp_server(None);
        return Ok(());
    }

    let scan_options = analysis::scanner::ScanOptions {
        tracked_only: cli.tracked_only,
        ..Default::default()
    };
    let show_unresolved = cli.unresolved_internal;

    match cli.command {
        Some(cmd) => dispatch_command(cmd, &scan_options, show_unresolved),
        None => {
            if show_unresolved {
                std::process::exit(run_unresolved_internal(
                    cli.path.as_deref().unwrap_or("."),
                    &scan_options,
                ));
            }
            run_gui(cli.path)
        }
    }
}

fn dispatch_command(
    command: Command,
    scan_options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> RunResult {
    match command {
        Command::Mcp => {
            app::mcp_server::run_mcp_server(None);
            Ok(())
        }
        Command::Plugin { action } => {
            run_plugin(action);
            Ok(())
        }
        Command::Analytics { action } => {
            run_analytics(action);
            Ok(())
        }
        Command::Login => {
            run_login();
            Ok(())
        }
        Command::Pro { action } => {
            run_pro(action);
            Ok(())
        }
        Command::Scan { path } => {
            if show_unresolved {
                std::process::exit(run_unresolved_internal(
                    path.as_deref().unwrap_or("."),
                    scan_options,
                ));
            }
            run_gui(path)
        }
        other => std::process::exit(dispatch_analysis_command(
            other,
            scan_options,
            show_unresolved,
        )),
    }
}

fn dispatch_analysis_command(
    command: Command,
    scan_options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> i32 {
    match command {
        Command::Check { path, format } => run_check(&path, format, scan_options, show_unresolved),
        Command::Gate { save, path } => run_gate(&path, save, scan_options, show_unresolved),
        Command::Compare { base, target, path, format } => {
            run_compare(base, target, &path, format, scan_options.tracked_only)
        }
        Command::CompareReports { base, head, renames, format } => {
            run_compare_reports(&base, &head, renames.as_deref(), format)
        }
        Command::Debt { path, limit, format } => {
            run_debt(&path, limit, format, scan_options, show_unresolved)
        }
        Command::Diagnostics { path, limit, format } => {
            run_diagnostics(&path, limit, format, scan_options, show_unresolved)
        }
        Command::FileDetail { path, file, format } => {
            run_file_detail(&path, &file, format, scan_options, show_unresolved)
        }
        Command::WhatIf { path, action, format } => {
            run_what_if(&path, action, format, scan_options, show_unresolved)
        }
        _ => unreachable!("handled in dispatch_command"),
    }
}

// ---------------------------------------------------------------------------
// Check
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Analytics
// ---------------------------------------------------------------------------

fn analytics_opt_out_path() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|h| h.join(".sentrux").join("telemetry_opt_out"))
}

fn run_login() {
    println!();
    println!("  Sentrux Pro — purchase at https://sentrux.dev/pro");
    println!();
    println!("  After purchase, activate with:");
    println!("    sentrux pro activate <license-key>");
    println!();
    println!("  Or paste your license key file:");
    println!("    sentrux pro activate /path/to/license.key");
    println!();
    // Try to open the browser
    let _ = open_url("https://sentrux.dev/pro");
}

fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    { let _ = std::process::Command::new("open").arg(url).spawn(); }
    #[cfg(target_os = "linux")]
    { let _ = std::process::Command::new("xdg-open").arg(url).spawn(); }
    #[cfg(target_os = "windows")]
    { let _ = std::process::Command::new("cmd").args(["/c", "start", url]).spawn(); }
}

fn run_pro(action: ProAction) {
    match action {
        ProAction::Activate { key } => pro_activate(&key),
        ProAction::Status => pro_status(),
        ProAction::Deactivate => pro_deactivate(),
        ProAction::Update => pro_update(),
    }
}

fn pro_activate(key_input: &str) {
    // key_input is either a JSON string or a path to a file
    let key_json = if key_input.starts_with('{') {
        key_input.to_string()
    } else if std::path::Path::new(key_input).exists() {
        match std::fs::read_to_string(key_input) {
            Ok(content) => content,
            Err(e) => {
                eprintln!("Failed to read key file: {}", e);
                return;
            }
        }
    } else {
        eprintln!("Invalid key: not a JSON string or file path");
        return;
    };

    // Validate the key
    match sentrux_core::license::validate_license(&key_json) {
        Some(license) => {
            // Save to disk
            let dir = match dirs::home_dir() {
                Some(h) => h.join(".sentrux"),
                None => { eprintln!("Cannot find home directory"); return; }
            };
            let _ = std::fs::create_dir_all(&dir);
            let key_path = dir.join("license.key");
            match std::fs::write(&key_path, &key_json) {
                Ok(_) => {
                    println!("License activated!");
                    println!("  User:    {}", license.user);
                    println!("  Tier:    {}", license.tier);
                    println!("  Expires: {}", license.expires);
                    println!("  Saved:   {}", key_path.display());
                    println!();
                    println!("Restart sentrux to enable Pro features.");
                }
                Err(e) => eprintln!("Failed to save license: {}", e),
            }
        }
        None => {
            eprintln!("Invalid or expired license key.");
        }
    }
}

fn pro_status() {
    let tier = sentrux_core::license::current_tier();
    println!("Tier: {}", tier);

    // Try to read and show license details
    if let Some(home) = dirs::home_dir() {
        let key_path = home.join(".sentrux").join("license.key");
        if let Ok(content) = std::fs::read_to_string(&key_path) {
            if let Some(license) = sentrux_core::license::validate_license(&content) {
                println!("User:    {}", license.user);
                println!("Expires: {}", license.expires);
                println!("ID:      {}", license.id);
            } else {
                println!("License: invalid or expired");
            }
        } else {
            println!("License: not found");
        }

        let dylib_name = if cfg!(target_os = "macos") { "pro.dylib" }
            else if cfg!(target_os = "windows") { "pro.dll" }
            else { "pro.so" };
        let dylib_path = home.join(".sentrux").join("pro").join(dylib_name);
        if dylib_path.exists() {
            println!("Plugin:  {} (installed)", dylib_path.display());
        } else {
            println!("Plugin:  not installed");
        }
    }

    if let Some((name, version)) = sentrux_core::pro_registry::plugin_info() {
        println!("Loaded:  {} v{}", name, version);
    }

    if sentrux_core::pro_registry::is_loaded() {
        println!("Status:  Pro features active");
    } else {
        println!("Status:  Free");
    }
}

fn pro_deactivate() {
    if let Some(home) = dirs::home_dir() {
        let key_path = home.join(".sentrux").join("license.key");
        let pro_dir = home.join(".sentrux").join("pro");

        if key_path.exists() {
            let _ = std::fs::remove_file(&key_path);
            println!("License removed.");
        }
        if pro_dir.exists() {
            let _ = std::fs::remove_dir_all(&pro_dir);
            println!("Pro plugin removed.");
        }
        println!("Deactivated. Restart sentrux to return to free mode.");
    }
}

fn pro_update() {
    println!("Pro plugin update: not yet implemented.");
    println!("For now, download the latest pro.dylib from https://sentrux.dev/pro");
    println!("and place it in ~/.sentrux/pro/");
}

fn run_analytics(action: Option<AnalyticsAction>) {
    let path = analytics_opt_out_path();
    match action {
        None => {
            // No subcommand = show state (like `brew analytics`)
            let opted_out = path.as_ref().map_or(false, |p| p.exists());
            if opted_out {
                println!("Analytics are disabled.");
            } else {
                println!("Analytics are enabled.");
            }
        }
        Some(AnalyticsAction::On) => {
            if let Some(p) = &path {
                let _ = std::fs::remove_file(p);
            }
            println!("Analytics are enabled.");
        }
        Some(AnalyticsAction::Off) => {
            if let Some(p) = &path {
                let _ = std::fs::create_dir_all(p.parent().unwrap());
                let _ = std::fs::write(p, "1");
            }
            println!("Analytics are disabled.");
        }
    }
}

// ---------------------------------------------------------------------------
// Check
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoveragePolicy {
    /// `check` and `gate`: fail closed on parse errors, missing tsconfig extends, and 100k file cap.
    StrictGate,
    /// JSON reports: fail closed on parse/grammar/empty-source errors; warn on stderr for gate-only issues.
    StrictJson,
    /// Advisory text commands and `--unresolved-internal`: warn on stderr and still produce output.
    WarnOnly,
    /// Caller validates coverage after rendering (used by `check --format json` so it emits JSON
    /// including `coverage` even when coverage fails, then exits non-zero).
    Deferred,
}

/// Scan a directory for CLI commands and apply the command's coverage validation policy.
fn scan_for_cli(
    path: &str,
    options: &analysis::scanner::ScanOptions,
    policy: CoveragePolicy,
) -> Result<analysis::scanner::ScanResult, i32> {
    let root = std::path::Path::new(path);
    if !root.is_dir() {
        eprintln!("Error: not a directory: {path}");
        return Err(1);
    }

    sentrux_core::debug_log!("Scanning {path}...");
    let result = match analysis::scanner::scan_directory_with_options(
        path,
        None,
        None,
        &cli_scan_limits(),
        options,
        None,
    ) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Scan failed: {e}");
            return Err(1);
        }
    };

    match policy {
        CoveragePolicy::StrictGate => {
            if let Err(err) = result.coverage.validate_gate(path) {
                eprintln!("{err}");
                return Err(1);
            }
        }
        CoveragePolicy::StrictJson => {
            if let Err(err) = result.coverage.validate_parse(path) {
                eprintln!("{err}");
                return Err(1);
            }
            for err in result.coverage.gate_errors() {
                eprintln!("{err}");
            }
        }
        CoveragePolicy::WarnOnly => {
            for warning in result.coverage.warnings(path) {
                eprintln!("{warning}");
            }
        }
        CoveragePolicy::Deferred => {}
    }

    Ok(result)
}

/// Inject `schema_version`, `coverage`, and optionally `unresolved_internal` into a JSON report.
fn render_versioned_json(
    mut value: serde_json::Value,
    coverage: &analysis::scanner::ScanCoverage,
    unresolved: Option<&[analysis::scanner::UnresolvedImport]>,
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

/// Render a versioned JSON report and compute the CLI exit code.
/// Gate-level coverage errors (`missing_tsconfig_extends`, `file_cap_reached`) still
/// produce the full JSON output so callers can inspect `coverage`, while exiting non-zero.
fn format_versioned_json_with_exit(
    value: serde_json::Value,
    coverage: &analysis::scanner::ScanCoverage,
    unresolved: Option<&[analysis::scanner::UnresolvedImport]>,
    base_exit_code: i32,
) -> (Result<String, serde_json::Error>, i32) {
    let rendered = render_versioned_json(value, coverage, unresolved);
    let gate_failed = !coverage.gate_errors().is_empty();
    let code = match &rendered {
        Ok(_) if gate_failed => 1,
        Ok(_) => base_exit_code,
        Err(_) => 1,
    };
    (rendered, code)
}

fn print_unresolved_internal(items: &[analysis::scanner::UnresolvedImport]) {
    println!("\nUnresolved internal imports ({})", items.len());
    if items.is_empty() {
        println!("  none");
        return;
    }
    for item in items {
        println!(
            "  {}:{}  {} ({})",
            item.file,
            item.line,
            item.specifier,
            item.kind.as_str()
        );
    }
}

fn run_unresolved_internal(path: &str, options: &analysis::scanner::ScanOptions) -> i32 {
    let result = match scan_for_cli(path, options, CoveragePolicy::WarnOnly) {
        Ok(r) => r,
        Err(code) => return code,
    };
    println!("{}", result.coverage.summary_line());
    print_unresolved_internal(&result.unresolved_internal);
    0
}

/// Run architectural rules check from CLI. Returns exit code.
fn run_check(
    path: &str,
    format: OutputFormat,
    options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> i32 {
    let root = std::path::Path::new(path);
    if !root.is_dir() {
        eprintln!("Error: not a directory: {path}");
        return 1;
    }

    let config = match metrics::rules::RulesConfig::load_from_root(root) {
        Ok(c) => c,
        Err(metrics::rules::RulesLoadError::NotFound(_)) => {
            eprintln!("No .sentrux/rules.toml found in {path}");
            eprintln!("Create one to define architectural constraints.");
            return 1;
        }
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };

    let policy = match format {
        OutputFormat::Text => CoveragePolicy::StrictGate,
        // For JSON output, still emit the report (including `coverage`) on coverage
        // failures and then exit non-zero.
        OutputFormat::Json => CoveragePolicy::Deferred,
    };
    let result = match scan_for_cli(path, options, policy) {
        Ok(r) => r,
        Err(code) => return code,
    };

    let health = metrics::compute_health_with_rules(&result.snapshot, Some(&config));
    let arch_report = metrics::arch::compute_arch(&result.snapshot);
    let check = metrics::rules::check_rules(&config, &health, &arch_report, &result.snapshot.import_graph);

    match format {
        OutputFormat::Text => {
            let code = print_check_results(&check, &health, &arch_report, &result.coverage);
            if show_unresolved {
                print_unresolved_internal(&result.unresolved_internal);
            }
            code
        }
        OutputFormat::Json => {
            let mut coverage_failed = false;
            if let Err(err) = result.coverage.validate_parse(path) {
                eprintln!("{err}");
                coverage_failed = true;
            }
            for err in result.coverage.gate_errors() {
                eprintln!("{err}");
                coverage_failed = true;
            }
            let mut report = metrics::rules::build_check_report(&check, &health);
            if coverage_failed {
                report.passed = false;
            }
            let unresolved = show_unresolved.then_some(result.unresolved_internal.as_slice());
            let value = match serde_json::to_value(&report) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("Failed to render JSON: {e}");
                    return 1;
                }
            };
            match render_versioned_json(value, &result.coverage, unresolved) {
                Ok(json) => println!("{json}"),
                Err(e) => {
                    eprintln!("Failed to render JSON: {e}");
                    return 1;
                }
            }
            if report.passed { 0 } else { 1 }
        }
    }
}

/// Print check results and return exit code (0 = pass, 1 = error violations).
fn print_check_results(
    check: &metrics::rules::RuleCheckResult,
    health: &metrics::HealthReport,
    _arch_report: &metrics::arch::ArchReport,
    coverage: &analysis::scanner::ScanCoverage,
) -> i32 {
    println!("sentrux check — {} rules checked", check.rules_checked);
    println!("{}\n", coverage.summary_line());
    println!("Quality: {}",
        (health.quality_signal * 10000.0).round() as u32);
    print_critical_path(health.max_depth, &health.max_depth_path);
    println!();

    if check.violations.is_empty() {
        println!("✓ All rules pass");
        0
    } else {
        let mut errors = 0usize;
        let mut warnings = 0usize;
        for v in &check.violations {
            let icon = match v.severity {
                metrics::rules::Severity::Error => { errors += 1; "✗" }
                metrics::rules::Severity::Warning => { warnings += 1; "⚠" }
            };
            println!("{icon} [{:?}] {}: {}", v.severity, v.rule, v.message);
            let preview_limit = if v.rule == "max_upward_violations" { 5 } else { v.files.len() };
            for f in v.files.iter().take(preview_limit) {
                println!("    {f}");
            }
        }
        if check.passed {
            println!("\n✓ All rules pass ({warnings} warning(s))");
            0
        } else if warnings == 0 {
            println!("\n✗ {} violation(s) found", errors);
            1
        } else {
            println!("\n✗ {errors} error(s), {warnings} warning(s) found");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Debt
// ---------------------------------------------------------------------------

struct CliAdviceContext {
    result: analysis::scanner::ScanResult,
    health: metrics::HealthReport,
    arch_report: metrics::arch::ArchReport,
    report: metrics::advisor::AdviceReport,
}

fn load_optional_rules_for_cli(
    path: &str,
    format: OutputFormat,
) -> Result<Option<metrics::rules::RulesConfig>, i32> {
    match metrics::rules::RulesConfig::load_from_root(std::path::Path::new(path)) {
        Ok(c) => Ok(Some(c)),
        Err(metrics::rules::RulesLoadError::NotFound(_)) => Ok(None),
        Err(e) => {
            if format == OutputFormat::Json {
                eprintln!("{e}");
                return Err(2);
            }
            eprintln!("Warning: {e}");
            Ok(None)
        }
    }
}

fn build_cli_advice_context(
    path: &str,
    limit: usize,
    format: OutputFormat,
    options: &analysis::scanner::ScanOptions,
) -> Result<CliAdviceContext, i32> {
    let policy = match format {
        OutputFormat::Text => CoveragePolicy::WarnOnly,
        OutputFormat::Json => CoveragePolicy::StrictJson,
    };
    let result = scan_for_cli(path, options, policy)?;
    let rules_cfg = load_optional_rules_for_cli(path, format)?;
    let health = metrics::compute_health_with_rules(&result.snapshot, rules_cfg.as_ref());
    let arch_report = metrics::arch::compute_arch(&result.snapshot);
    let rule_findings = rules_cfg
        .as_ref()
        .map(|cfg| {
            metrics::rules::build_rule_violation_findings(
                cfg,
                &health,
                &arch_report,
                &result.snapshot.import_graph,
            )
        })
        .unwrap_or_default();
    let mut report = metrics::advisor::build_advice_report_with_rules(
        &health,
        &arch_report,
        limit.max(1),
        result.excludes.clone(),
        rule_findings,
    );
    report.has_rules_toml = Some(std::path::Path::new(path).join(".sentrux/rules.toml").is_file());
    report.has_active_rules = rules_cfg.as_ref().map(|cfg| cfg.has_active_rules());
    Ok(CliAdviceContext {
        result,
        health,
        arch_report,
        report,
    })
}

fn emit_versioned_json_report(
    report: &metrics::advisor::AdviceReport,
    coverage: &analysis::scanner::ScanCoverage,
    unresolved: Option<&[analysis::scanner::UnresolvedImport]>,
    base_exit_code: i32,
) -> i32 {
    let value = match serde_json::to_value(report) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Failed to render JSON: {e}");
            return 1;
        }
    };
    let (rendered, code) =
        format_versioned_json_with_exit(value, coverage, unresolved, base_exit_code);
    match rendered {
        Ok(json) => {
            println!("{json}");
            code
        }
        Err(e) => {
            eprintln!("Failed to render JSON: {e}");
            1
        }
    }
}

/// Print advisory refactoring targets from the same scan data used by check/gate.
/// Text output warns on coverage problems and still prints; JSON fails closed.
fn run_debt(
    path: &str,
    limit: usize,
    format: OutputFormat,
    options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> i32 {
    let ctx = match build_cli_advice_context(path, limit, format, options) {
        Ok(c) => c,
        Err(code) => return code,
    };

    match format {
        OutputFormat::Text => {
            print_debt_report(&ctx.health, &ctx.arch_report, &ctx.result.coverage, limit.max(1));
            if show_unresolved {
                print_unresolved_internal(&ctx.result.unresolved_internal);
            }
            0
        }
        OutputFormat::Json => {
            let unresolved = show_unresolved.then_some(ctx.result.unresolved_internal.as_slice());
            emit_versioned_json_report(&ctx.report, &ctx.result.coverage, unresolved, 0)
        }
    }
}

fn print_debt_report(
    health: &metrics::HealthReport,
    arch_report: &metrics::arch::ArchReport,
    coverage: &analysis::scanner::ScanCoverage,
    limit: usize,
) {
    println!("sentrux debt — advisory refactoring targets");
    println!("{}\n", coverage.summary_line());
    println!("Quality:      {}",
        (health.quality_signal * 10000.0).round() as u32);
    println!("Coupling:     {:.2}", health.coupling_score);
    println!("Cycles:       {}", health.circular_dep_count);
    if !health.type_cycles.is_empty() {
        println!("Type cycles:  {}", health.type_cycles.len());
    }
    println!("God files:    {}", health.god_files.len());
    println!("Hotspots:     {}", health.hotspot_files.len());
    println!("Complex fns:  {}", health.complex_functions.len());
    println!("Cog fns:      {}", health.cog_complex_functions.len());
    println!("Long fns:     {}", health.long_functions.len());
    if !arch_report.distance_metrics.is_empty() {
        println!("Main seq dist: {:.2}", arch_report.avg_distance);
    }

    print_file_metric_section("God files by fan-out", &health.god_files, "fan-out", limit);
    print_file_metric_section("Hotspots by fan-in", &health.hotspot_files, "fan-in", limit);
    print_cycles("Cycles", &health.cycles, limit);
    if !health.type_cycles.is_empty() {
        print_cycles("Type-only cycles", &health.type_cycles, limit);
    }
    print_func_metric_section(
        "Complex functions by cyclomatic complexity",
        &health.complex_functions,
        "cc",
        limit,
    );
    print_func_metric_section(
        "Long functions by line count",
        &health.long_functions,
        "lines",
        limit,
    );
    print_func_metric_section(
        "Functions by cognitive complexity",
        &health.cog_complex_functions,
        "cog",
        limit,
    );
}

fn run_diagnostics(
    path: &str,
    limit: usize,
    format: OutputFormat,
    options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> i32 {
    let ctx = match build_cli_advice_context(path, limit, format, options) {
        Ok(c) => c,
        Err(code) => return code,
    };

    match format {
        OutputFormat::Text => {
            print_diagnostics_report(&ctx.report, &ctx.result.coverage);
            if show_unresolved {
                print_unresolved_internal(&ctx.result.unresolved_internal);
            }
            0
        }
        OutputFormat::Json => {
            let unresolved = show_unresolved.then_some(ctx.result.unresolved_internal.as_slice());
            emit_versioned_json_report(&ctx.report, &ctx.result.coverage, unresolved, 0)
        }
    }
}

fn print_diagnostics_report(
    report: &metrics::advisor::AdviceReport,
    coverage: &analysis::scanner::ScanCoverage,
) {
    println!("sentrux diagnostics - root-cause refactoring queue");
    println!("{}\n", coverage.summary_line());
    println!("Quality: {}", report.summary.quality_signal);
    println!("Cycles:  {}", report.summary.cycle_count);
    print_critical_path(report.summary.max_depth, &report.summary.max_depth_path);
    println!("Targets:");
    for target in &report.targets {
        match &target.symbol {
            Some(symbol) => println!(
                "  {}: {}::{} priority={:.2}",
                target.category.label(), target.path, symbol, target.priority
            ),
            None => println!(
                "  {}: {} priority={:.2}",
                target.category.label(), target.path, target.priority
            ),
        }
    }
}

fn run_file_detail(
    path: &str,
    file: &str,
    format: OutputFormat,
    options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> i32 {
    let policy = match format {
        OutputFormat::Text => CoveragePolicy::WarnOnly,
        OutputFormat::Json => CoveragePolicy::StrictJson,
    };
    let result = match scan_for_cli(path, options, policy) {
        Ok(r) => r,
        Err(code) => return code,
    };
    let arch_report = metrics::arch::compute_arch(&result.snapshot);
    let report = metrics::advisor::build_file_detail_report(
        &result.snapshot,
        &result.snapshot.import_graph,
        Some(&arch_report),
        file,
    );

    match format {
        OutputFormat::Text => {
            print_file_detail_report(&report, &result.coverage);
            if show_unresolved {
                print_unresolved_internal(&result.unresolved_internal);
            }
        }
        OutputFormat::Json => {
            let unresolved = show_unresolved.then_some(result.unresolved_internal.as_slice());
            let value = match serde_json::to_value(&report) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("Failed to render JSON: {e}");
                    return 1;
                }
            };
            let base_code = if report.found { 0 } else { 1 };
            let (rendered, code) =
                format_versioned_json_with_exit(value, &result.coverage, unresolved, base_code);
            match rendered {
                Ok(json) => {
                    println!("{json}");
                    return code;
                }
                Err(e) => {
                    eprintln!("Failed to render JSON: {e}");
                    return 1;
                }
            }
        }
    }
    if report.found { 0 } else { 1 }
}

fn print_file_detail_report(
    report: &metrics::advisor::FileDetailReport,
    coverage: &analysis::scanner::ScanCoverage,
) {
    println!("sentrux file-detail");
    println!("{}\n", coverage.summary_line());
    println!("Path:  {}", report.path);
    println!("Found: {}", report.found);
    if let Some(language) = &report.language {
        println!("Lang:  {language}");
    }
    if let Some(lines) = report.lines {
        println!("Lines: {lines}");
    }
    println!("Imports:     {}", report.imports.len());
    println!("Imported by: {}", report.imported_by.len());
    if let Some(radius) = report.blast_radius {
        println!("Blast:       {radius}");
    }
    for function in report.functions.iter().take(20) {
        println!(
            "  {} cc={}",
            function.name,
            function.cyclomatic_complexity.unwrap_or(0)
        );
    }
}

fn parse_what_if_action(args: WhatIfArgs) -> Result<metrics::whatif::WhatIfAction, String> {
    select_what_if_action(args)?.normalized()
}

fn select_what_if_action(args: WhatIfArgs) -> Result<metrics::whatif::WhatIfAction, String> {
    use metrics::whatif::WhatIfAction;
    let count = args.remove_edge.is_some() as usize
        + args.add_edge.is_some() as usize
        + args.remove_file.is_some() as usize
        + args.move_file.is_some() as usize
        + args.break_cycle.is_some() as usize
        + args.cut_cycles as usize;
    if count != 1 {
        return Err("provide exactly one what-if action".into());
    }

    if args.cut_cycles {
        return Ok(WhatIfAction::CutCycles);
    }
    if let Some(edge) = args.remove_edge {
        let (from, to) = split_pair(&edge, "remove-edge")?;
        return Ok(WhatIfAction::RemoveEdge { from, to });
    }
    if let Some(edge) = args.add_edge {
        let (from, to) = split_pair(&edge, "add-edge")?;
        return Ok(WhatIfAction::AddEdge { from, to });
    }
    if let Some(path) = args.remove_file {
        return Ok(WhatIfAction::RemoveFile { path });
    }
    if let Some(pair) = args.move_file {
        let (old_path, new_path) = split_pair(&pair, "move-file")?;
        return Ok(WhatIfAction::MoveFile { old_path, new_path });
    }
    if let Some(files) = args.break_cycle {
        let values: Vec<String> = files
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(String::from)
            .collect();
        return Ok(WhatIfAction::BreakCycle { files: values });
    }
    Err("provide exactly one what-if action".into())
}

fn split_pair(value: &str, flag: &str) -> Result<(String, String), String> {
    let Some((left, right)) = value.split_once(':') else {
        return Err(format!("{flag} expects left:right"));
    };
    if left.trim().is_empty() || right.trim().is_empty() {
        return Err(format!("{flag} expects non-empty left:right"));
    }
    Ok((left.trim().into(), right.trim().into()))
}

fn run_what_if(
    path: &str,
    args: WhatIfArgs,
    format: OutputFormat,
    options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> i32 {
    let action = match parse_what_if_action(args) {
        Ok(action) => action,
        Err(e) => {
            eprintln!("Invalid what-if action: {e}");
            return 2;
        }
    };
    let policy = match format {
        OutputFormat::Text => CoveragePolicy::WarnOnly,
        OutputFormat::Json => CoveragePolicy::StrictJson,
    };
    let result = match scan_for_cli(path, options, policy) {
        Ok(r) => r,
        Err(code) => return code,
    };
    if let Err(e) = metrics::whatif::validate_action(&action, &result.snapshot, std::path::Path::new(path)) {
        eprintln!("Invalid what-if action: {e}");
        return 2;
    }
    let rules_cfg = match load_optional_rules_for_cli(path, format) {
        Ok(cfg) => cfg,
        Err(code) => return code,
    };
    let report = metrics::whatif::simulate_with_rules(
        &result.snapshot.import_graph,
        &result.snapshot.entry_points,
        &action,
        rules_cfg.as_ref(),
    );

    match format {
        OutputFormat::Text => {
            print_what_if_report(&report, &result.coverage);
            if show_unresolved {
                print_unresolved_internal(&result.unresolved_internal);
            }
            0
        }
        OutputFormat::Json => emit_what_if_json(&report, &result, show_unresolved),
    }
}

fn emit_what_if_json(
    report: &metrics::whatif::WhatIfResult,
    result: &analysis::scanner::ScanResult,
    show_unresolved: bool,
) -> i32 {
    let unresolved = show_unresolved.then_some(result.unresolved_internal.as_slice());
    let rendered = serde_json::to_value(report).and_then(|value| {
        let (json, code) = format_versioned_json_with_exit(value, &result.coverage, unresolved, 0);
        json.map(|json| (json, code))
    });
    match rendered {
        Ok((json, code)) => {
            println!("{json}");
            code
        }
        Err(e) => {
            eprintln!("Failed to render JSON: {e}");
            1
        }
    }
}

fn print_what_if_report(
    report: &metrics::whatif::WhatIfResult,
    coverage: &analysis::scanner::ScanCoverage,
) {
    println!("sentrux what-if");
    println!("{}\n", coverage.summary_line());
    for warning in &report.warnings {
        println!("Warning: {warning}");
    }
    println!("Action:   {}", report.action_description);
    println!("Score:    {:.3} -> {:.3}", report.score_before, report.score_after);
    println!("Depth:    {} -> {}", report.max_level_before, report.max_level_after);
    println!("Blast:    {} -> {}", report.max_blast_before, report.max_blast_after);
    println!("Cycles:   {} -> {}", report.cycles_before, report.cycles_after);
    println!(
        "Coupling: {:.3} -> {:.3} (cross-module edges {} -> {})",
        report.coupling_before,
        report.coupling_after,
        report.cross_module_edges_before,
        report.cross_module_edges_after
    );
    match (report.boundary_violations_before, report.boundary_violations_after) {
        (Some(before), Some(after)) => println!("Boundary violations: {before} -> {after}"),
        _ => println!("Boundary violations: not checked (no usable .sentrux/rules.toml)"),
    }
    let cut_edges: Vec<String> = report
        .cut_edges
        .iter()
        .map(|e| format!("{} -> {}", e.from, e.to))
        .collect();
    for (title, items) in [
        ("Cut edges", &cut_edges),
        ("Added violations", &report.added_boundary_violations),
        ("Resolved violations", &report.resolved_boundary_violations),
    ] {
        if !items.is_empty() {
            println!("{title} ({}):", items.len());
            for item in items {
                println!("  {item}");
            }
        }
    }
    println!(
        "Result:   {}",
        if report.improved { "improves architecture" } else { "does not improve architecture" }
    );
}

/// The longest dependency chain on one line; a long one loses its middle.
fn format_critical_path(path: &[String]) -> String {
    const HEAD: usize = 4;
    const TAIL: usize = 3;
    if path.len() <= HEAD + TAIL + 1 {
        return path.join(" -> ");
    }
    format!(
        "{} -> ... ({} more) -> {}",
        path[..HEAD].join(" -> "),
        path.len() - HEAD - TAIL,
        path[path.len() - TAIL..].join(" -> ")
    )
}

fn print_critical_path(depth: u32, path: &[String]) {
    if !path.is_empty() {
        println!("Critical path (depth {depth}): {}", format_critical_path(path));
    }
}

fn print_file_metric_section(
    title: &str,
    metrics: &[metrics::FileMetric],
    label: &str,
    limit: usize,
) {
    println!("\n{title}");
    if metrics.is_empty() {
        println!("  none");
        return;
    }

    for metric in metrics.iter().take(limit) {
        println!("  {} ({}={})", metric.path, label, metric.value);
    }
    print_more_count(metrics.len(), limit);
}

fn print_func_metric_section(
    title: &str,
    metrics: &[metrics::FuncMetric],
    label: &str,
    limit: usize,
) {
    println!("\n{title}");
    if metrics.is_empty() {
        println!("  none");
        return;
    }

    for metric in metrics.iter().take(limit) {
        println!("  {}::{} ({}={})", metric.file, metric.func, label, metric.value);
    }
    print_more_count(metrics.len(), limit);
}

fn print_cycles(title: &str, cycles: &[metrics::CycleDetail], limit: usize) {
    println!("\n{title}");
    if cycles.is_empty() {
        println!("  none");
        return;
    }

    for (index, cycle) in cycles.iter().take(limit).enumerate() {
        println!("  {}. {}", index + 1, cycle.path.join(" -> "));
        println!("     members ({}): {}", cycle.members.len(), cycle.members.join(", "));
        let cut: Vec<String> = cycle
            .cut_edges
            .iter()
            .map(|edge| format!("{} -> {}", edge.from, edge.to))
            .collect();
        println!("     a cut ({}): {}", cut.len(), cut.join(", "));
    }
    print_more_count(cycles.len(), limit);
}

fn print_more_count(total: usize, limit: usize) {
    if total > limit {
        println!("  ... {} more", total - limit);
    }
}

// ---------------------------------------------------------------------------
// Compare (git-backed two-version comparison)
// ---------------------------------------------------------------------------

fn parse_compare_refs(
    base: Option<String>,
    target: Option<String>,
) -> Result<(String, Option<String>), String> {
    match (base, target) {
        (Some(base_ref), Some(head_ref)) => {
            if base_ref.contains("..") || head_ref.contains("..") {
                return Err(
                    "do not combine `--base` with a `..` range; use either `--base <ref> [head]` or `<refA>..<refB>`"
                        .to_string(),
                );
            }
            if base_ref.trim().is_empty() || head_ref.trim().is_empty() {
                return Err("base and head refs must be non-empty".to_string());
            }
            Ok((base_ref, Some(head_ref)))
        }
        (Some(base_ref), None) => {
            if base_ref.contains("..") {
                return Err(
                    "do not pass a `..` range to `--base`; pass `<refA>..<refB>` as a positional argument"
                        .to_string(),
                );
            }
            if base_ref.trim().is_empty() {
                return Err("base ref must be non-empty".to_string());
            }
            Ok((base_ref, None))
        }
        (None, Some(range)) => {
            if range.contains("...") {
                return Err(
                    "triple-dot `...` ranges are not supported; use `<refA>..<refB>` or `--base <ref> [head]`"
                        .to_string(),
                );
            }
            let Some((left, right)) = range.split_once("..") else {
                return Err(format!(
                    "expected `--base <ref> [head]` or `<refA>..<refB>`, got `{range}`"
                ));
            };
            if left.trim().is_empty() {
                return Err(format!("missing base ref in range `{range}`"));
            }
            let head = if right.trim().is_empty() {
                None
            } else {
                Some(right.to_string())
            };
            Ok((left.to_string(), head))
        }
        (None, None) => Err(
            "missing refs: pass `--base <ref> [head]` or `<refA>..<refB>`".to_string(),
        ),
    }
}

fn run_compare(
    base: Option<String>,
    target: Option<String>,
    path: &str,
    format: OutputFormat,
    tracked_only: bool,
) -> i32 {
    let (base_ref, head_ref) = match parse_compare_refs(base, target) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("Error: {e}");
            return 2;
        }
    };

    let req = metrics::compare::GitCompareRequest {
        repo_path: std::path::PathBuf::from(path),
        base_ref,
        head_ref,
        tracked_only,
        limits: cli_scan_limits(),
    };

    match metrics::compare::run_git_compare(&req) {
        Ok(report) => emit_compare_output(&report, format),
        Err(e) => {
            eprintln!("Error: {e}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// Compare reports (pure comparison of two JSON reports)
// ---------------------------------------------------------------------------

fn emit_compare_output(report: &metrics::compare::CompareReport, format: OutputFormat) -> i32 {
    match format {
        OutputFormat::Text => {
            print!("{}", metrics::compare::format_compare_text(report));
        }
        OutputFormat::Json => match serde_json::to_string_pretty(report) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("Failed to render JSON: {e}");
                return 2;
            }
        },
    }
    if report.passed { 0 } else { 1 }
}

fn load_comparable_report(
    path: &str,
    side: &str,
) -> Result<metrics::compare::ComparableReport, i32> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: could not read {side} report {path}: {e}");
            return Err(2);
        }
    };
    match serde_json::from_str::<metrics::compare::ComparableReport>(&raw) {
        Ok(report) => Ok(report),
        Err(e) => {
            eprintln!("Error: invalid {side} report {path}: {e}");
            Err(2)
        }
    }
}

fn run_compare_reports(
    base_path: &str,
    head_path: &str,
    renames_path: Option<&str>,
    format: OutputFormat,
) -> i32 {
    let base = match load_comparable_report(base_path, "base") {
        Ok(r) => r,
        Err(code) => return code,
    };
    let head = match load_comparable_report(head_path, "head") {
        Ok(r) => r,
        Err(code) => return code,
    };
    let renames = match renames_path {
        Some(path) => {
            let content = match std::fs::read_to_string(path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Error: could not read renames file {path}: {e}");
                    return 2;
                }
            };
            match metrics::compare::parse_renames_text(&content) {
                Ok(map) => map,
                Err(e) => {
                    eprintln!("Error: {e}");
                    return 2;
                }
            }
        }
        None => std::collections::BTreeMap::new(),
    };

    match metrics::compare::compare_reports(&base, &head, &renames, base_path, head_path) {
        Ok(report) => emit_compare_output(&report, format),
        Err(e) => {
            eprintln!("Error: {e}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// Gate
// ---------------------------------------------------------------------------

/// Run structural regression gate from CLI. Returns exit code.
fn run_gate(
    path: &str,
    save_mode: bool,
    options: &analysis::scanner::ScanOptions,
    show_unresolved: bool,
) -> i32 {
    let root = std::path::Path::new(path);
    let baseline_path = root.join(".sentrux").join("baseline.json");

    let result = match scan_for_cli(path, options, CoveragePolicy::StrictGate) {
        Ok(r) => r,
        Err(code) => return code,
    };

    let rules_cfg = metrics::rules::RulesConfig::try_load(root);
    let health = metrics::compute_health_with_rules(&result.snapshot, rules_cfg.as_ref());
    let arch_report = metrics::arch::compute_arch(&result.snapshot);

    let code = if save_mode {
        gate_save(&baseline_path, &health, &arch_report, &result.coverage)
    } else {
        gate_compare(&baseline_path, &health, &arch_report, &result.coverage)
    };
    if show_unresolved {
        print_unresolved_internal(&result.unresolved_internal);
    }
    code
}

fn gate_save(
    baseline_path: &std::path::Path,
    health: &metrics::HealthReport,
    _arch_report: &metrics::arch::ArchReport,
    coverage: &analysis::scanner::ScanCoverage,
) -> i32 {
    if let Some(parent) = baseline_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("Failed to create directory {}: {e}", parent.display());
            return 1;
        }
    }
    let baseline = metrics::arch::ArchBaseline::from_health(health);
    match baseline.save(baseline_path) {
        Ok(()) => {
            println!("Baseline saved to {}", baseline_path.display());
            println!("{}", coverage.summary_line());
            println!("Quality: {}",
                (health.quality_signal * 10000.0).round() as u32);
            println!("\nRun `sentrux gate` after making changes to compare.");
            0
        }
        Err(e) => {
            eprintln!("Failed to save baseline: {e}");
            1
        }
    }
}

fn gate_compare(
    baseline_path: &std::path::Path,
    health: &metrics::HealthReport,
    arch_report: &metrics::arch::ArchReport,
    coverage: &analysis::scanner::ScanCoverage,
) -> i32 {
    let baseline = match metrics::arch::ArchBaseline::load(baseline_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Failed to load baseline at {}: {e}", baseline_path.display());
            eprintln!("Run `sentrux gate --save` first to create one.");
            return 1;
        }
    };

    let diff = baseline.diff(health);

    println!("sentrux gate — structural regression check");
    println!("{}\n", coverage.summary_line());
    println!("Quality:      {} -> {}",
        (diff.signal_before * 10000.0).round() as u32,
        (diff.signal_after * 10000.0).round() as u32);
    println!("Coupling:     {:.2} → {:.2}", diff.coupling_before, diff.coupling_after);
    println!("Cycles:       {} → {}", diff.cycles_before, diff.cycles_after);
    println!("God files:    {} → {}", diff.god_files_before, diff.god_files_after);

    if !arch_report.distance_metrics.is_empty() {
        println!("\nDistance from Main Sequence: {:.2}", arch_report.avg_distance);
    }

    if diff.degraded {
        println!("\n✗ DEGRADED");
        for v in &diff.violations {
            println!("  ✗ {v}");
        }
        1
    } else {
        println!("\n✓ No degradation detected");
        0
    }
}

// ---------------------------------------------------------------------------
// Plugin
// ---------------------------------------------------------------------------

fn run_plugin(action: PluginAction) {
    match action {
        PluginAction::List => plugin_list(),
        PluginAction::Init { name } => plugin_init(&name),
        PluginAction::Validate { dir } => plugin_validate(&dir),
        PluginAction::AddStandard => plugin_add_standard(),
        PluginAction::Add { name } => plugin_add(&name),
        PluginAction::Remove { name } => plugin_remove(&name),
        PluginAction::Sync => plugin_sync(),
    }
}

fn plugin_sync() {
    match sentrux_core::analysis::plugin::try_sync_embedded_plugins() {
        Ok(dir) => println!("Synced embedded plugin configs to {}", dir.display()),
        Err(e) => {
            eprintln!("Error: failed to sync embedded plugin configs: {e}");
            std::process::exit(1);
        }
    }
}

fn plugin_list() {
    let dir = sentrux_core::analysis::plugin::plugins_dir();
    println!("Plugin directory: {}", dir.as_ref().map_or("(none)".into(), |d| d.display().to_string()));
    let (loaded, errors) = sentrux_core::analysis::plugin::load_all_plugins();
    if loaded.is_empty() && errors.is_empty() {
        println!("No plugins installed.");
        println!("\nInstall a plugin by placing it in ~/.sentrux/plugins/<name>/");
    } else {
        for p in &loaded {
            let origin = match p.source {
                PluginSource::Bundled => " (bundled)",
                PluginSource::Installed => "",
            };
            println!("  {} v{} [{}] — {}{origin}", p.name, p.version, p.extensions.join(", "), p.display_name);
        }
        for e in &errors {
            println!("  (error) {} — {}", e.plugin_dir.display(), e.error);
        }
    }
}

fn plugin_init(name: &str) {
    let dir = sentrux_core::analysis::plugin::plugins_dir()
        .unwrap_or_else(|| { eprintln!("Cannot determine home directory"); std::process::exit(1); });
    let plugin_dir = dir.join(name);
    if plugin_dir.exists() {
        eprintln!("Plugin directory already exists: {}", plugin_dir.display());
        std::process::exit(1);
    }
    std::fs::create_dir_all(plugin_dir.join("grammars")).unwrap();
    std::fs::create_dir_all(plugin_dir.join("queries")).unwrap();
    std::fs::create_dir_all(plugin_dir.join("tests")).unwrap();
    std::fs::write(plugin_dir.join("plugin.toml"), format!(r#"[plugin]
name = "{name}"
display_name = "{name}"
version = "0.1.0"
extensions = ["TODO"]
min_sentrux_version = "0.1.3"

[plugin.metadata]
author = ""
description = ""

[grammar]
source = "https://github.com/TODO/tree-sitter-{name}"
ref = "main"
abi_version = 14

[queries]
capabilities = ["functions", "classes", "imports"]

[checksums]
"#)).unwrap();
    std::fs::write(plugin_dir.join("queries").join("tags.scm"),
        ";; TODO: Write tree-sitter queries for this language\n;;\n;; Required captures:\n;;   @func.def / @func.name — function definitions\n;;   @class.def / @class.name — class definitions\n;;   @import.path — import statements\n;;   @call.name — function calls (optional)\n"
    ).unwrap();
    println!("Created plugin template at {}", plugin_dir.display());
    println!("\nNext steps:");
    println!("  1. Edit plugin.toml — set extensions, grammar source");
    println!("  2. Build the grammar: tree-sitter generate && cc -shared -o grammars/{} src/parser.c",
        sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename());
    println!("  3. Write queries/tags.scm");
    println!("  4. Test: sentrux plugin validate {}", plugin_dir.display());
}

fn plugin_validate(dir: &str) {
    let plugin_dir = std::path::Path::new(dir);
    print!("Validating {}... ", plugin_dir.display());
    match sentrux_core::analysis::plugin::manifest::PluginManifest::load(plugin_dir) {
        Ok(manifest) => {
            println!("plugin.toml OK");
            println!("  name: {}", manifest.plugin.name);
            println!("  version: {}", manifest.plugin.version);
            println!("  extensions: [{}]", manifest.plugin.extensions.join(", "));
            println!("  capabilities: [{}]", manifest.queries.capabilities.join(", "));
            let query_path = plugin_dir.join("queries").join("tags.scm");
            match std::fs::read_to_string(&query_path) {
                Ok(qs) => {
                    match manifest.validate_query_captures(&qs) {
                        Ok(()) => println!("  queries/tags.scm: OK (captures valid)"),
                        Err(e) => println!("  queries/tags.scm: FAIL — {}", e),
                    }
                }
                Err(e) => println!("  queries/tags.scm: MISSING — {}", e),
            }
            let gf = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();
            let gp = plugin_dir.join("grammars").join(gf);
            if gp.exists() {
                println!("  grammars/{}: OK", gf);
            } else {
                println!("  grammars/{}: MISSING — build the grammar first", gf);
            }
        }
        Err(e) => {
            println!("FAIL — {}", e);
            std::process::exit(1);
        }
    }
}

fn plugin_add_standard() {
    sentrux_core::analysis::plugin::sync_embedded_plugins();
    download_standard_grammars();
    println!("Done. All plugins synced from embedded data.");
}

fn plugin_add(name: &str) {
    let dir = sentrux_core::analysis::plugin::plugins_dir()
        .unwrap_or_else(|| { eprintln!("Cannot determine home directory"); std::process::exit(1); });
    let plugin_dir = dir.join(name);
    let platform = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();
    let platform_key = platform.rsplit_once('.').map_or(platform, |(k, _)| k);
    let grammar_path = plugin_dir.join("grammars").join(platform);
    if grammar_path.is_file() {
        eprintln!(
            "Plugin '{}' grammar is already installed at {}",
            name,
            grammar_path.display()
        );
        eprintln!("Remove it first: sentrux plugin remove {}", name);
        std::process::exit(1);
    }

    let version = match sentrux_core::analysis::plugin::embedded::EMBEDDED_PLUGINS
        .iter()
        .find(|&&(n, _, _)| n == name)
        .and_then(|&(_, toml, _)| toml.lines()
            .find(|l| l.starts_with("version"))
            .and_then(|l| l.split('"').nth(1)))
    {
        Some(v) => v,
        None => {
            eprintln!("Plugin '{}' not found in embedded data. Is it a valid plugin name?", name);
            std::process::exit(1);
        }
    };
    let url = format!(
        "https://github.com/sentrux/plugins/releases/download/{name}-v{version}/{name}-{platform_key}.tar.gz"
    );
    println!("Downloading {name} plugin for {platform_key}...");
    println!("  {url}");

    std::fs::create_dir_all(&dir).unwrap();
    let tarball = dir.join(format!("{name}.tar.gz"));
    download_and_extract_plugin(&dir, name, &tarball, &url, &plugin_dir, &grammar_path);
}

fn download_and_extract_plugin(
    dir: &std::path::Path,
    name: &str,
    tarball: &std::path::Path,
    url: &str,
    plugin_dir: &std::path::Path,
    grammar_path: &std::path::Path,
) {
    let output = std::process::Command::new("curl")
        .args(["-fsSL", url, "-o"])
        .arg(tarball)
        .status();

    match output {
        Ok(s) if s.success() => {
            let extract = std::process::Command::new("tar")
                .args(["xzf", &format!("{}.tar.gz", name)])
                .current_dir(dir)
                .status();
            let _ = std::fs::remove_file(tarball);
            match extract {
                Ok(s) if s.success() => {
                    // Keep embedded plugin.toml and queries/tags.scm current alongside the installed grammar.
                    sentrux_core::analysis::plugin::sync_embedded_plugins();
                    if !grammar_path.is_file() {
                        eprintln!(
                            "Archive extracted, but expected grammar binary was not found at {}",
                            grammar_path.display()
                        );
                        std::process::exit(1);
                    }
                    println!("Installed {} to {}", name, plugin_dir.display());
                }
                _ => {
                    eprintln!("Failed to extract plugin archive");
                    std::process::exit(1);
                }
            }
        }
        _ => {
            let _ = std::fs::remove_file(tarball);
            eprintln!("Failed to download plugin '{}'.", name);
            eprintln!("Check available plugins: https://github.com/sentrux/plugins/releases");
            std::process::exit(1);
        }
    }
}

fn plugin_remove(name: &str) {
    let dir = sentrux_core::analysis::plugin::plugins_dir()
        .unwrap_or_else(|| { eprintln!("Cannot determine home directory"); std::process::exit(1); });
    let plugin_dir = dir.join(name);
    if !plugin_dir.exists() {
        eprintln!("Plugin '{}' not installed.", name);
        std::process::exit(1);
    }
    std::fs::remove_dir_all(&plugin_dir).unwrap();
    println!("Removed plugin '{}'", name);
}

// ---------------------------------------------------------------------------
// GUI
// ---------------------------------------------------------------------------

/// Probe which wgpu backends have usable GPU adapters on this system.
/// Returns only backends that actually have hardware support, avoiding
/// blind attempts that panic on unsupported drivers.
#[cfg(feature = "gui")]
fn probe_available_backends() -> Vec<eframe::wgpu::Backends> {
    let candidates = [
        ("Primary+GL", eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL),
        ("GL-only",    eframe::wgpu::Backends::GL),
        ("Primary",    eframe::wgpu::Backends::PRIMARY),
    ];

    let mut available = Vec::new();
    for (label, backends) in &candidates {
        let instance = eframe::wgpu::Instance::new(&eframe::wgpu::InstanceDescriptor {
            backends: *backends,
            ..Default::default()
        });
        let adapters: Vec<_> = instance.enumerate_adapters(eframe::wgpu::Backends::all());
        if !adapters.is_empty() {
            sentrux_core::debug_log!("[gpu] probe {label}: {} adapter(s) found", adapters.len());
            available.push(*backends);
        } else {
            sentrux_core::debug_log!("[gpu] probe {label}: no adapters");
        }
    }
    available
}

/// Builds without the `gui` feature cannot open a window.
#[cfg(not(feature = "gui"))]
fn run_gui(_path: Option<String>) -> RunResult {
    eprintln!("Error: this sentrux binary was built without GUI support.");
    eprintln!("Run `sentrux --help` to list the available commands.");
    std::process::exit(2);
}

#[cfg(feature = "gui")]
fn run_gui(path: Option<String>) -> RunResult {
    let initial_path = path
        .map(|p| {
            std::path::Path::new(&p)
                .canonicalize()
                .map(|c| c.to_string_lossy().to_string())
                .unwrap_or(p)
        })
        .filter(|p| std::path::Path::new(p).is_dir());

    // Determine backends: respect user override, otherwise probe hardware.
    let env_backends = eframe::wgpu::Backends::from_env();
    let backend_attempts: Vec<eframe::wgpu::Backends> = if let Some(user_choice) = env_backends {
        // User explicitly chose via WGPU_BACKEND — respect it, no fallback
        vec![user_choice]
    } else {
        let probed = probe_available_backends();
        if probed.is_empty() {
            // No hardware GPU — try software rendering via glow (OpenGL)
            return run_gui_glow(initial_path);
        }
        probed
    };

    let version = env!("CARGO_PKG_VERSION");
    let title = {
        let edition = edition_name();
        if edition.is_empty() {
            format!("sentrux v{}", version)
        } else {
            format!("Sentrux {} v{}", edition, version)
        }
    };
    let title = title.as_str();

    for (i, backends) in backend_attempts.iter().enumerate() {
        sentrux_core::debug_log!("[gpu] attempt {}/{}: backends {:?}", i + 1, backend_attempts.len(), backends);

        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([1600.0, 1000.0])
                .with_maximized(true)
                .with_title(title),
            renderer: eframe::Renderer::Wgpu,
            wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
                wgpu_setup: eframe::egui_wgpu::WgpuSetup::CreateNew(eframe::egui_wgpu::WgpuSetupCreateNew {
                    instance_descriptor: eframe::wgpu::InstanceDescriptor {
                        backends: *backends,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };

        let path_clone = initial_path.clone();
        // catch_unwind as safety net: wgpu can panic on surface creation
        // even when adapter enumeration succeeded (driver bugs, missing DRI3)
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eframe::run_native(
                "Sentrux",
                options,
                Box::new(move |cc| Ok(Box::new(app::SentruxApp::new(cc, path_clone)))),
            )
        }));

        match result {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) => {
                sentrux_core::debug_log!("[gpu] backend {:?} failed: {e}", backends);
            }
            Err(_panic) => {
                sentrux_core::debug_log!("[gpu] backend {:?} panicked (driver issue)", backends);
            }
        }

        if i + 1 == backend_attempts.len() {
            // All wgpu backends failed — fall back to glow (software OpenGL)
            return run_gui_glow(initial_path);
        }
    }
    Ok(())
}

/// Fallback GUI using glow (OpenGL) renderer — works on systems without
/// hardware GPU (VMs, RDP, headless servers with software OpenGL).
#[cfg(feature = "gui")]
fn run_gui_glow(initial_path: Option<String>) -> RunResult {
    sentrux_core::debug_log!("[gpu] falling back to glow (software OpenGL)");
    let version = env!("CARGO_PKG_VERSION");
    let title = {
        let edition = edition_name();
        if edition.is_empty() {
            format!("sentrux v{}", version)
        } else {
            format!("Sentrux {} v{}", edition, version)
        }
    };
    let title = title.as_str();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1600.0, 1000.0])
            .with_maximized(true)
            .with_title(title),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Sentrux",
        options,
        Box::new(move |cc| Ok(Box::new(app::SentruxApp::new(cc, initial_path)))),
    )
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cli_scan_limits() -> analysis::scanner::common::ScanLimits {
    let s = core::settings::Settings::default();
    analysis::scanner::common::ScanLimits {
        max_file_size_kb: s.max_file_size_kb,
        max_parse_size_kb: s.max_parse_size_kb,
        max_call_targets: s.max_call_targets,
    }
}

/// Download missing grammar binaries on explicit `sentrux plugin add-standard`.
/// Never invoked automatically at startup or during a scan.
fn download_standard_grammars() {
    // CI sets this to prevent overwriting already-installed grammars
    // with a 404 from a version tag that doesn't have grammar assets yet
    if std::env::var("SENTRUX_SKIP_GRAMMAR_DOWNLOAD").is_ok() {
        return;
    }

    let dir = match sentrux_core::analysis::plugin::plugins_dir() {
        Some(d) => d,
        None => return,
    };

    let platform = sentrux_core::analysis::plugin::manifest::PluginManifest::grammar_filename();
    let platform_key = platform.rsplit_once('.').map_or(platform, |(k, _)| k);

    let _ = std::fs::create_dir_all(&dir);

    // Check if ANY grammar is missing
    let any_missing = sentrux_core::analysis::plugin::embedded::EMBEDDED_PLUGINS
        .iter()
        .any(|&(name, toml, _)| {
            toml.contains("[grammar]")
                && !dir.join(name).join("grammars").join(platform).exists()
        });

    if !any_missing {
        return;
    }

    let version = env!("CARGO_PKG_VERSION");
    let url = format!(
        "https://github.com/sentrux/sentrux/releases/download/v{version}/grammars-{platform_key}.tar.gz"
    );
    let tarball = dir.join("grammars.tar.gz");

    eprintln!();
    eprintln!("  Downloading language grammars for v{version}...");
    eprintln!("  (one-time download, ~30MB)");
    eprint!("  [░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░]   0%");
    let _ = std::io::Write::flush(&mut std::io::stderr());

    let ok = std::process::Command::new("curl")
        .args(["-fsSL", "--progress-bar", &url, "-o"])
        .arg(&tarball)
        .stderr(std::process::Stdio::inherit()) // Show curl progress
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    if ok {
        // Extract: tarball contains <lang>/grammars/<platform>.dylib for each language
        let extracted = std::process::Command::new("tar")
            .args(["xzf"])
            .arg(&tarball)
            .current_dir(&dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        let _ = std::fs::remove_file(&tarball);

        if extracted {
            // Count how many grammars we now have
            let count = sentrux_core::analysis::plugin::embedded::EMBEDDED_PLUGINS
                .iter()
                .filter(|&&(name, _, _)| dir.join(name).join("grammars").join(platform).exists())
                .count();
            eprintln!("  {count} language grammars ready.");
        } else {
            eprintln!("  Failed to extract grammars archive.");
        }
    } else {
        let _ = std::fs::remove_file(&tarball);
        eprintln!("  Download failed. Check your network and try again.");
        eprintln!("  URL: {url}");
    }
    eprintln!();
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_check_json_format() {
        let cli = Cli::try_parse_from(["sentrux", "check", ".", "--format", "json"]).unwrap();
        match cli.command {
            Some(Command::Check { path, format }) => {
                assert_eq!(path, ".");
                assert_eq!(format, OutputFormat::Json);
            }
            _ => panic!("expected check command"),
        }
    }

    #[test]
    fn parses_debt_json_format() {
        let cli = Cli::try_parse_from(["sentrux", "debt", ".", "--format", "json"]).unwrap();
        match cli.command {
            Some(Command::Debt { format, .. }) => assert_eq!(format, OutputFormat::Json),
            _ => panic!("expected debt command"),
        }
    }

    #[test]
    fn parses_diagnostics_json_format() {
        let cli = Cli::try_parse_from([
            "sentrux",
            "diagnostics",
            ".",
            "--limit",
            "5",
            "--format",
            "json",
        ]).unwrap();
        match cli.command {
            Some(Command::Diagnostics { path, limit, format }) => {
                assert_eq!(path, ".");
                assert_eq!(limit, 5);
                assert_eq!(format, OutputFormat::Json);
            }
            _ => panic!("expected diagnostics command"),
        }
    }

    #[test]
    fn parses_file_detail_json_format() {
        let cli = Cli::try_parse_from([
            "sentrux",
            "file-detail",
            ".",
            "src/main.rs",
            "--format",
            "json",
        ]).unwrap();
        match cli.command {
            Some(Command::FileDetail { path, file, format }) => {
                assert_eq!(path, ".");
                assert_eq!(file, "src/main.rs");
                assert_eq!(format, OutputFormat::Json);
            }
            _ => panic!("expected file-detail command"),
        }
    }

    #[test]
    fn parses_what_if_remove_edge_action() {
        let action = parse_what_if_action(WhatIfArgs {
            remove_edge: Some("a.rs:b.rs".into()),
            ..Default::default()
        }).unwrap();
        match action {
            metrics::whatif::WhatIfAction::RemoveEdge { from, to } => {
                assert_eq!(from, "a.rs");
                assert_eq!(to, "b.rs");
            }
            _ => panic!("expected remove edge"),
        }
    }

    #[test]
    fn parses_what_if_remove_file_json_command() {
        let cli = Cli::try_parse_from([
            "sentrux",
            "what-if",
            ".",
            "--remove-file",
            "src/main.rs",
            "--format",
            "json",
        ]).unwrap();
        match cli.command {
            Some(Command::WhatIf { path, action, format }) => {
                assert_eq!(path, ".");
                assert_eq!(action.remove_file.as_deref(), Some("src/main.rs"));
                assert_eq!(format, OutputFormat::Json);
            }
            _ => panic!("expected what-if command"),
        }
    }

    #[test]
    fn parses_what_if_move_file_json_command() {
        let cli = Cli::try_parse_from([
            "sentrux",
            "what-if",
            ".",
            "--move-file",
            "old.rs:new.rs",
            "--format",
            "json",
        ]).unwrap();
        match cli.command {
            Some(Command::WhatIf { path, action, format }) => {
                assert_eq!(path, ".");
                assert_eq!(action.move_file.as_deref(), Some("old.rs:new.rs"));
                assert_eq!(format, OutputFormat::Json);
            }
            _ => panic!("expected what-if command"),
        }
    }

    #[test]
    fn parses_what_if_break_cycle_json_command() {
        let cli = Cli::try_parse_from([
            "sentrux",
            "what-if",
            ".",
            "--break-cycle",
            "a.rs,b.rs,c.rs",
            "--format",
            "json",
        ]).unwrap();
        match cli.command {
            Some(Command::WhatIf { path, action, format }) => {
                assert_eq!(path, ".");
                assert_eq!(action.break_cycle.as_deref(), Some("a.rs,b.rs,c.rs"));
                assert_eq!(format, OutputFormat::Json);
            }
            _ => panic!("expected what-if command"),
        }
    }

    #[test]
    fn rejects_multiple_what_if_actions() {
        let error = parse_what_if_action(WhatIfArgs {
            remove_edge: Some("a.rs:b.rs".into()),
            cut_cycles: true,
            ..Default::default()
        }).unwrap_err();
        assert!(error.contains("exactly one"));
        assert!(parse_what_if_action(WhatIfArgs::default()).is_err());
    }

    #[test]
    fn rejects_what_if_pairs_with_the_same_file_twice() {
        let same = || Some("a.rs:a.rs".to_string());
        assert!(parse_what_if_action(WhatIfArgs { add_edge: same(), ..Default::default() }).is_err());
        assert!(parse_what_if_action(WhatIfArgs { move_file: same(), ..Default::default() }).is_err());
        let spelled = || Some("a.rs:./a.rs".to_string());
        assert!(parse_what_if_action(WhatIfArgs { add_edge: spelled(), ..Default::default() }).is_err());
        assert!(parse_what_if_action(WhatIfArgs { move_file: spelled(), ..Default::default() }).is_err());
    }

    #[test]
    fn long_critical_paths_lose_their_middle() {
        let path: Vec<String> = (0..12).map(|i| format!("f{i}")).collect();
        assert_eq!(format_critical_path(&path[..3]), "f0 -> f1 -> f2");
        assert_eq!(format_critical_path(&path[..8]).matches("->").count(), 7);
        assert_eq!(
            format_critical_path(&path),
            "f0 -> f1 -> f2 -> f3 -> ... (5 more) -> f9 -> f10 -> f11"
        );
    }

    #[test]
    fn json_reports_exit_nonzero_and_still_render_full_json_on_missing_extends_and_file_cap() {
        let mut cov_cap = analysis::scanner::ScanCoverage {
            files_found: 100_000,
            files_parsed: 100_000,
            source_files_found: 100_000,
            file_cap_reached: true,
            ..Default::default()
        };
        let (rendered, code) = format_versioned_json_with_exit(
            serde_json::json!({"summary": {"ok": true}}),
            &cov_cap,
            None,
            0,
        );
        assert_eq!(code, 1, "file_cap_reached must exit non-zero for JSON reports");
        let parsed: serde_json::Value =
            serde_json::from_str(&rendered.expect("full JSON must still render")).unwrap();
        assert_eq!(parsed["schema_version"], sentrux_core::REPORT_SCHEMA_VERSION);
        assert_eq!(parsed["coverage"]["file_cap_reached"], true);
        assert_eq!(parsed["summary"]["ok"], true);

        cov_cap.file_cap_reached = false;
        cov_cap.missing_tsconfig_extends.push(analysis::scanner::MissingTsConfigExtends {
            missing_path: "app/.gen/tsconfig.json".into(),
            needed_by: vec!["app/tsconfig.json".into()],
            unresolved_bare_imports: 4,
        });
        let (rendered2, code2) = format_versioned_json_with_exit(
            serde_json::json!({"summary": {"ok": true}}),
            &cov_cap,
            None,
            0,
        );
        assert_eq!(code2, 1, "missing_tsconfig_extends must exit non-zero for JSON reports");
        let parsed2: serde_json::Value =
            serde_json::from_str(&rendered2.expect("full JSON must still render")).unwrap();
        assert_eq!(
            parsed2["coverage"]["missing_tsconfig_extends"][0]["missing_path"],
            "app/.gen/tsconfig.json"
        );
        assert_eq!(parsed2["summary"]["ok"], true);
    }
}
