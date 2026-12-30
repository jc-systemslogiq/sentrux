//! Human-readable text output of a review.

use super::{
    BlastRadius, ChangeStatus, CoChangeReport, ContentionReport, CrossModuleEdge, CrossModuleEdges,
    FileChange, ReviewReport, UntestedFile,
};
use crate::metrics::compare::format_compare_text;

/// Format a review as text, with at most `limit` rows per section. The first part is the
/// text of `sentrux compare`.
pub fn format_review_text(report: &ReviewReport, limit: usize) -> String {
    let mut out = Sections { lines: Vec::new(), limit: limit.max(1) };
    out.changed_files(&report.changed_files);
    out.cross_module_edges(&report.cross_module_edges);
    out.blast_radius(&report.blast_radius);
    out.untested(&report.untested_changed_files);
    out.companions(&report.co_change);
    if let Some(contention) = &report.contention {
        out.contention(contention);
    }
    out.lines.push(String::new());
    format!("{}{}", format_compare_text(&report.compare), out.lines.join("\n"))
}

struct Sections {
    lines: Vec<String>,
    limit: usize,
}

impl Sections {
    fn section(&mut self, title: &str, total: usize, rows: impl Iterator<Item = String>) {
        self.lines.push(String::new());
        if total == 0 {
            self.lines.push(format!("{title}: none"));
            return;
        }
        self.lines.push(format!("{title} ({total}):"));
        self.lines.extend(rows.take(self.limit).map(|row| format!("  - {row}")));
        if total > self.limit {
            self.lines.push(format!("  ... {} more", total - self.limit));
        }
    }

    fn note(&mut self, text: &str) {
        self.lines.push(format!("  Note: {text}"));
    }

    fn changed_files(&mut self, changes: &[FileChange]) {
        self.section("Changed files", changes.len(), changes.iter().map(change_row));
    }

    fn cross_module_edges(&mut self, found: &CrossModuleEdges) {
        self.section("New imports across modules", found.total, found.edges.iter().map(edge_row));
        if !found.rules_checked && found.total > 0 {
            self.note("no .sentrux/rules.toml, so no layer or boundary rule was checked");
        }
    }

    fn blast_radius(&mut self, radius: &BlastRadius) {
        for (title, total, files) in [
            ("Affected tests", radius.affected_tests_total, &radius.affected_tests),
            ("Affected source files", radius.affected_sources_total, &radius.affected_sources),
        ] {
            let rows = files.iter().map(|f| match f.distance {
                0 => format!("{} (changed)", f.file),
                1 => format!("{} (direct)", f.file),
                n => format!("{} ({n} imports away)", f.file),
            });
            self.section(title, total, rows);
        }
    }

    fn untested(&mut self, files: &[UntestedFile]) {
        let rows = files
            .iter()
            .map(|f| format!("{} (cc={}, fan-in={})", f.file, f.max_complexity, f.fan_in));
        self.section("Changed source files that no test imports", files.len(), rows);
    }

    fn companions(&mut self, report: &CoChangeReport) {
        let rows = report.companions.iter().map(|c| {
            format!(
                "{} (in {:.0}% of the commits to {}, {} commits)",
                c.file,
                c.confidence * 100.0,
                c.changes_with,
                c.co_change_count
            )
        });
        self.section("Usually changed together, but not in this change", report.companions_total, rows);
        if let Some(notice) = &report.notice {
            self.note(notice);
        }
    }

    fn contention(&mut self, report: &ContentionReport) {
        let sides = report.refs.iter().map(|r| format!("{}: {} changed", r.name, file_count(r.changed_files)));
        // Every side is shown: a missing one would look like a branch without conflicts.
        self.lines.push(String::new());
        self.lines.push("Compared branches:".to_string());
        self.lines.extend(sides.map(|side| format!("  - {side}")));
        for notice in &report.notices {
            self.note(notice);
        }
        let files = report.files.iter().map(|f| format!("{}: {}", f.file, f.refs.join(", ")));
        self.section("Files changed by several branches", report.files.len(), files);
        let modules = report
            .modules
            .iter()
            .map(|m| format!("{} [{}]: {}", m.module, file_count(m.changed_files), m.refs.join(", ")));
        self.section("Modules changed by several branches", report.modules.len(), modules);
    }
}

fn file_count(count: usize) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

fn change_row(change: &FileChange) -> String {
    match (change.status, &change.old_path) {
        (ChangeStatus::Renamed, Some(old)) => format!("renamed   {old} -> {}", change.path),
        (ChangeStatus::Added, _) => format!("added     {}", change.path),
        (ChangeStatus::Deleted, _) => format!("deleted   {}", change.path),
        _ => format!("modified  {}", change.path),
    }
}

fn edge_row(edge: &CrossModuleEdge) -> String {
    let mut row = format!("{} -> {}", edge.from, edge.to);
    if edge.in_cycle {
        row.push_str(" [cycle]");
    }
    for violation in &edge.violations {
        let severity = format!("{:?}", violation.severity).to_lowercase();
        row.push_str(&format!("\n      {severity}: {}", violation.message));
    }
    row
}
