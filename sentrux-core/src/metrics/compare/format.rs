//! Human-readable text output of a comparison.

use super::accept::{can_be_accepted, ACCEPT_KEY};
use super::{Acceptance, CompareReport, ComparedFinding, FindingStatus};
use crate::metrics::advisor::{AdviceSummary, FindingKind};

fn fmt_int_delta(before: usize, after: usize) -> String {
    let diff = after as isize - before as isize;
    if diff == 0 {
        "0".to_string()
    } else {
        format!("{diff:+}")
    }
}

fn fmt_u32_delta(before: u32, after: u32) -> String {
    let diff = after as i64 - before as i64;
    if diff == 0 {
        "0".to_string()
    } else {
        format!("{diff:+}")
    }
}

fn fmt_float_delta(before: f64, after: f64) -> String {
    let diff = after - before;
    if diff.abs() < 0.005 {
        "0.00".to_string()
    } else {
        format!("{diff:+.2}")
    }
}

fn format_cycle_line(item: &ComparedFinding) -> String {
    if item.failing {
        if let Some(ref reason) = item.reason {
            return format!("cycle ({}): {reason}", item.status.as_str());
        }
    }
    if !item.new_cycle_edges.is_empty() && item.status == FindingStatus::Worse {
        let edges: Vec<String> = item
            .new_cycle_edges
            .iter()
            .map(|e| format!("{} -> {}", e.from, e.to))
            .collect();
        return format!(
            "cycle ({}): new edge(s) inside cycle group: {}",
            item.status.as_str(),
            edges.join(", ")
        );
    }
    let path = item
        .cycle
        .as_ref()
        .map(|c| c.path.join(" -> "))
        .unwrap_or_else(|| item.file.clone());
    format!("cycle ({}): {}", item.status.as_str(), path)
}

fn format_file_line(item: &ComparedFinding) -> String {
    let label = match item.kind {
        FindingKind::GodFile => "god_file",
        FindingKind::Hotspot => "hotspot",
        _ => "large_file",
    };
    if item.status == FindingStatus::Moved {
        if let (Some(bf), Some(bv), Some(hv)) = (&item.base_file, item.base_value, item.head_value) {
            return format!("{label} (moved): {bf} ({bv}) -> {} ({hv})", item.file);
        }
    }
    match (item.base_value, item.head_value) {
        (None, Some(hv)) => format!("{label} ({}): {} ({hv})", item.status.as_str(), item.file),
        (Some(bv), None) => format!("{label} ({}): {} (was {bv})", item.status.as_str(), item.file),
        (Some(bv), Some(hv)) => format!("{label} ({}): {} ({bv} -> {hv})", item.status.as_str(), item.file),
        (None, None) => format!("{label} ({}): {}", item.status.as_str(), item.file),
    }
}

fn format_func_line(item: &ComparedFinding) -> String {
    let (kind_label, metric) = match item.kind {
        FindingKind::ComplexFunction => ("complex_function", "cc"),
        FindingKind::LongFunction => ("long_function", "lines"),
        FindingKind::CogComplexFunction => ("cog_complex_function", "cog"),
        _ => ("high_param_function", "params"),
    };
    let sym = item.qualified_symbol.as_deref().unwrap_or("<anon>");
    match (item.status, item.base_value, item.head_value) {
        (FindingStatus::Moved, Some(bv), Some(hv)) => {
            let from_file = item.base_file.as_deref().unwrap_or(&item.file);
            let from_sym = item.base_symbol.as_deref().unwrap_or(sym);
            format!("{kind_label} (moved): {from_file}::{from_sym} ({metric}={bv}) -> {}::{sym} ({metric}={hv})", item.file)
        }
        (_, None, Some(hv)) => format!("{kind_label} ({}): {}::{sym} ({metric}={hv}, threshold={})", item.status.as_str(), item.file, item.threshold),
        (_, Some(bv), None) => format!("{kind_label} ({}): {}::{sym} (was {metric}={bv})", item.status.as_str(), item.file),
        (_, Some(bv), Some(hv)) => match item.base_symbol.as_deref() {
            Some(bs) if bs != sym => format!("{kind_label} ({}): {}::{bs} -> {sym} ({metric}={bv} -> {hv})", item.status.as_str(), item.file),
            _ => format!("{kind_label} ({}): {}::{sym} ({metric}={bv} -> {hv})", item.status.as_str(), item.file),
        },
        (_, None, None) => format!("{kind_label} ({}): {}::{sym}", item.status.as_str(), item.file),
    }
}

fn format_finding_line(item: &ComparedFinding) -> String {
    match item.kind {
        FindingKind::Cycle => format_cycle_line(item),
        FindingKind::RuleViolation => match &item.rule_violation {
            Some(rv) => format!("rule [{}] ({}, {:?}): {}", rv.rule, item.status.as_str(), rv.severity, rv.message),
            None => format!("rule ({}): {}", item.status.as_str(), item.file),
        },
        FindingKind::GodFile | FindingKind::Hotspot | FindingKind::LargeFile => format_file_line(item),
        FindingKind::ComplexFunction
        | FindingKind::LongFunction
        | FindingKind::CogComplexFunction
        | FindingKind::HighParamFunction => format_func_line(item),
    }
}

fn push_compare_summary_lines(lines: &mut Vec<String>, b: &AdviceSummary, h: &AdviceSummary) {
    let rows = [
        ("Complex fns: ", b.complex_function_count, h.complex_function_count),
        ("Cog fns:     ", b.cog_complex_function_count, h.cog_complex_function_count),
        ("Long fns:    ", b.long_function_count, h.long_function_count),
        ("God files:   ", b.god_file_count, h.god_file_count),
        ("Cycles:      ", b.cycle_count, h.cycle_count),
        ("Hotspots:    ", b.hotspot_count, h.hotspot_count),
    ];
    for (label, bv, hv) in rows {
        lines.push(format!("{label} {bv} -> {hv} ({})", fmt_int_delta(bv, hv)));
    }
    lines.push(format!(
        "Quality:      {} -> {} ({})",
        b.quality_signal,
        h.quality_signal,
        fmt_u32_delta(b.quality_signal, h.quality_signal)
    ));
    lines.push(format!(
        "Coupling:     {:.2} -> {:.2} ({})",
        b.coupling_score,
        h.coupling_score,
        fmt_float_delta(b.coupling_score, h.coupling_score)
    ));
}

fn push_failure_lines(lines: &mut Vec<String>, report: &CompareReport) {
    lines.push(String::new());
    lines.push(match &report.restores {
        Some(commit) => format!(
            "Passes because it restores {commit} exactly. Worse again ({}):",
            report.failures.len()
        ),
        None => format!("Failures ({}):", report.failures.len()),
    });
    for item in &report.failures {
        lines.push(format!("  - {}", format_finding_line(item)));
    }
    if report.restores.is_none() && report.failures.iter().any(can_be_accepted) {
        lines.push(String::new());
        lines.push("If this is on purpose and agreed, say so in a commit message of the change:".into());
        lines.push(format!("  {ACCEPT_KEY} <file>::<function> because <reason>"));
    }
}

/// Format a `CompareReport` as concise human-readable text.
pub fn format_compare_text(report: &CompareReport) -> String {
    let mut lines = Vec::new();
    for notice in &report.notices {
        lines.push(format!("Note: {notice}"));
    }
    if !report.notices.is_empty() {
        lines.push(String::new());
    }
    let verdict = if report.passed { "PASS" } else { "FAIL" };
    lines.push(format!("sentrux compare: {verdict}"));
    lines.push(format!("Comparing {} -> {}", report.base_label, report.head_label));
    lines.push(String::new());
    push_compare_summary_lines(&mut lines, &report.base_summary, &report.head_summary);

    if !report.failures.is_empty() {
        push_failure_lines(&mut lines, report);
    }

    let accepted: Vec<(&ComparedFinding, &Acceptance)> = report
        .findings
        .iter()
        .filter_map(|f| f.accepted.as_ref().map(|a| (f, a)))
        .collect();
    if !accepted.is_empty() {
        lines.push(String::new());
        lines.push(format!("Accepted on purpose ({}):", accepted.len()));
        for (item, a) in accepted {
            lines.push(format!("  - {}", format_finding_line(item)));
            lines.push(format!("    {}: {}", a.commit, a.reason));
        }
    }

    let advisory_changes: Vec<&ComparedFinding> = report
        .findings
        .iter()
        .filter(|f| !f.failing && f.accepted.is_none() && f.status != FindingStatus::Unchanged)
        .collect();
    if !advisory_changes.is_empty() {
        lines.push(String::new());
        lines.push(format!("Other changes ({}):", advisory_changes.len()));
        for item in advisory_changes {
            lines.push(format!("  - {}", format_finding_line(item)));
        }
    }

    lines.push(String::new());
    lines.push(format!(
        "Findings: {} introduced, {} worse, {} better, {} moved, {} resolved, {} unchanged",
        report.counts.introduced,
        report.counts.worse,
        report.counts.better,
        report.counts.moved,
        report.counts.resolved,
        report.counts.unchanged
    ));
    lines.push(String::new());
    lines.join("\n")
}
