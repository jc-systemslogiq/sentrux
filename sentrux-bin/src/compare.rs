//! The commands that look at a change between two versions: `compare`,
//! `compare-reports` and `review`.

use crate::cli_support::{cli_scan_limits, render_versioned_json, OutputFormat};
use sentrux_core::metrics::{compare, review};
use std::path::{Path, PathBuf};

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

pub(crate) fn run_compare(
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

    let req = compare::GitCompareRequest {
        repo_path: std::path::PathBuf::from(path),
        base_ref,
        head_ref,
        tracked_only,
        limits: cli_scan_limits(),
    };

    match compare::run_git_compare(&req) {
        Ok(report) => emit_compare_output(&report, format),
        Err(e) => {
            eprintln!("Error: {e}");
            2
        }
    }
}

fn emit_compare_output(report: &compare::CompareReport, format: OutputFormat) -> i32 {
    match format {
        OutputFormat::Text => {
            print!("{}", compare::format_compare_text(report));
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
) -> Result<compare::ComparableReport, i32> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: could not read {side} report {path}: {e}");
            return Err(2);
        }
    };
    match serde_json::from_str::<compare::ComparableReport>(&raw) {
        Ok(report) => Ok(report),
        Err(e) => {
            eprintln!("Error: invalid {side} report {path}: {e}");
            Err(2)
        }
    }
}

pub(crate) fn run_compare_reports(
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
            match compare::parse_renames_text(&content) {
                Ok(map) => map,
                Err(e) => {
                    eprintln!("Error: {e}");
                    return 2;
                }
            }
        }
        None => std::collections::BTreeMap::new(),
    };

    match compare::compare_reports(&base, &head, &renames, base_path, head_path) {
        Ok(report) => emit_compare_output(&report, format),
        Err(e) => {
            eprintln!("Error: {e}");
            2
        }
    }
}

// ---------------------------------------------------------------------------
// Review
// ---------------------------------------------------------------------------

#[derive(Debug, clap::Args)]
pub(crate) struct ReviewArgs {
    /// `<base>..<head>`, or `<base>..` or `<base>` to review the working tree
    #[arg(value_name = "RANGE")]
    range: Option<String>,

    /// Directory to review [default: .]
    #[arg(value_name = "PATH")]
    path: Option<String>,

    /// Base git ref (alternative to RANGE)
    #[arg(long, value_name = "REF")]
    base: Option<String>,

    /// Git ref to review (with --base); omit for the working tree
    #[arg(long, value_name = "REF")]
    target: Option<String>,

    /// Days of history before the base commit to search for files that change together
    #[arg(long, value_name = "N", default_value_t = 90, value_parser = lookback_days())]
    lookback_days: u32,

    /// Other branches to check for changes to the same files (comma-separated or repeated)
    #[arg(long, value_name = "REFS", value_delimiter = ',')]
    branches: Vec<String>,

    /// Maximum rows per section; JSON output cuts only affected files and companions
    #[arg(long, value_name = "N", default_value_t = 20)]
    limit: usize,

    /// Output format
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
}

/// A history window of one day up to a hundred years.
pub(crate) fn lookback_days() -> clap::builder::RangedI64ValueParser<u32> {
    clap::value_parser!(u32).range(1..=36_500)
}

/// Review a change. The result is advice: exit code 0 also with findings, 1 if the
/// review failed, 2 for wrong arguments or an unknown ref.
pub(crate) fn run_review(args: ReviewArgs, tracked_only: bool) -> i32 {
    match review_output(args, tracked_only) {
        Ok(text) => {
            println!("{}", text.trim_end());
            0
        }
        Err((code, message)) => {
            eprintln!("Error: {message}");
            code
        }
    }
}

/// The text to print, or the exit code with an error message.
fn review_output(args: ReviewArgs, tracked_only: bool) -> Result<String, (i32, String)> {
    let (limit, format) = (args.limit, args.format);
    let request = review_request(args, tracked_only).map_err(|e| (2, e))?;
    let report = review::run_review(&request).map_err(|e| match e {
        review::ReviewError::InvalidRequest(message) => (2, message),
        review::ReviewError::Failed(message) => (1, message),
    })?;
    match format {
        OutputFormat::Text => Ok(review::format_review_text(&report, limit)),
        OutputFormat::Json => {
            render_json(&report).map_err(|e| (1, format!("failed to render JSON: {e}")))
        }
    }
}

fn render_json(report: &review::ReviewReport) -> Result<String, serde_json::Error> {
    render_versioned_json(serde_json::to_value(report)?, &report.coverage, None)
}

fn review_request(args: ReviewArgs, tracked_only: bool) -> Result<review::ReviewRequest, String> {
    let (base_ref, head_ref, path) = parse_review_refs(args.range, args.path, args.base, args.target)?;
    Ok(review::ReviewRequest {
        compare: compare::GitCompareRequest {
            repo_path: PathBuf::from(path),
            base_ref,
            head_ref,
            tracked_only,
            limits: cli_scan_limits(),
        },
        lookback_days: args.lookback_days,
        branches: args.branches,
        limit: args.limit,
    })
}

/// The base ref, the head ref unless it is the working tree, and the directory.
fn parse_review_refs(
    range: Option<String>,
    path: Option<String>,
    base: Option<String>,
    target: Option<String>,
) -> Result<(String, Option<String>, String), String> {
    let here = || ".".to_string();
    if base.is_none() && target.is_none() {
        let range = range
            .ok_or("missing refs: pass `<base>..<head>`, `<base>` or `--base <ref> [--target <ref>]`")?;
        let (base_ref, head_ref) = if range.contains("..") {
            parse_compare_refs(None, Some(range))?
        } else {
            parse_compare_refs(Some(range), None)?
        };
        return Ok((base_ref, head_ref, path.unwrap_or_else(here)));
    }
    // With --base, a single positional argument can only be the directory.
    let path = match (range, path) {
        (None, _) => here(),
        (Some(dir), None) if Path::new(&dir).is_dir() => dir,
        (Some(range), _) => {
            return Err(format!("do not combine the range `{range}` with `--base` or `--target`"));
        }
    };
    if base.is_none() {
        return Err("`--target` needs `--base <ref>`".to_string());
    }
    let (base_ref, head_ref) = parse_compare_refs(base, target)?;
    Ok((base_ref, head_ref, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: [Option<&str>; 4]) -> Result<(String, Option<String>, String), String> {
        let [range, path, base, target] = args.map(|arg| arg.map(String::from));
        parse_review_refs(range, path, base, target)
    }

    fn refs(base: &str, head: Option<&str>, path: &str) -> Result<(String, Option<String>, String), String> {
        Ok((base.into(), head.map(String::from), path.into()))
    }

    #[test]
    fn accepts_every_way_to_name_the_versions() {
        assert_eq!(parse([Some("main..topic"), None, None, None]), refs("main", Some("topic"), "."));
        assert_eq!(parse([Some("main.."), Some("web"), None, None]), refs("main", None, "web"));
        assert_eq!(parse([Some("main"), None, None, None]), refs("main", None, "."));
        assert_eq!(parse([None, None, Some("main"), None]), refs("main", None, "."));
        assert_eq!(parse([None, None, Some("main"), Some("topic")]), refs("main", Some("topic"), "."));
        // `src` is a directory of this package.
        assert_eq!(parse([Some("src"), None, Some("main"), None]), refs("main", None, "src"));
    }

    #[test]
    fn refuses_missing_and_conflicting_refs() {
        for args in [
            [None, None, None, None],
            [Some("..topic"), None, None, None],
            [Some("main...topic"), None, None, None],
            [None, None, None, Some("topic")],
            [Some("main..topic"), None, Some("main"), None],
            [Some("main..topic"), None, None, Some("topic")],
            [Some("main..topic"), Some("src"), Some("main"), None],
            [None, None, Some("main..topic"), None],
            [None, None, Some(""), None],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }
}
