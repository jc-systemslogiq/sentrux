//! New runtime imports across module boundaries.

use crate::core::path_utils::module_of;
use crate::core::types::{ImportEdge, ImportKind};
use crate::metrics::cycles::detect_cycles_detailed;
use crate::metrics::file_risk::runtime_edges;
use crate::metrics::rules::{check_edge_rules, RuleViolation, RulesConfig};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

/// An import between two modules that base does not have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrossModuleEdge {
    pub from: String,
    pub to: String,
    pub from_module: String,
    pub to_module: String,
    pub kind: ImportKind,
    /// Whether the import is part of an import cycle.
    pub in_cycle: bool,
    /// The layer and boundary rules that the import breaks.
    pub violations: Vec<RuleViolation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CrossModuleEdges {
    /// False without a `.sentrux/rules.toml`: then `violations` is empty for every import.
    pub rules_checked: bool,
    pub total: usize,
    /// Sorted by the importing file.
    pub edges: Vec<CrossModuleEdge>,
}

/// The runtime imports of `head` that cross a module boundary and that `base` lacks. An
/// import of a renamed file is not new, also if the file moved to another module. An
/// import that was type-only in base is new.
pub(super) fn new_cross_module_edges(
    base: &[ImportEdge],
    head: &[ImportEdge],
    renames: &BTreeMap<String, String>,
    rules: Option<&RulesConfig>,
) -> CrossModuleEdges {
    let now = |file: &str| renames.get(file).map_or_else(|| file.to_string(), String::clone);
    let known: HashSet<(String, String)> =
        runtime_edges(base).map(|e| (now(&e.from_file), now(&e.to_file))).collect();
    let cycles = detect_cycles_detailed(head);
    let in_cycle: HashSet<(&str, &str)> = cycles
        .iter()
        .flat_map(|cycle| &cycle.edges)
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();

    let mut edges: Vec<CrossModuleEdge> = runtime_edges(head)
        .filter(|e| module_of(&e.from_file) != module_of(&e.to_file))
        .filter(|e| !known.contains(&(e.from_file.clone(), e.to_file.clone())))
        .map(|e| CrossModuleEdge {
            from: e.from_file.clone(),
            to: e.to_file.clone(),
            from_module: module_of(&e.from_file).to_string(),
            to_module: module_of(&e.to_file).to_string(),
            kind: e.kind,
            in_cycle: in_cycle.contains(&(e.from_file.as_str(), e.to_file.as_str())),
            violations: rules.map_or_else(Vec::new, |config| broken_rules(config, e)),
        })
        .collect();
    edges.sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
    CrossModuleEdges { rules_checked: rules.is_some(), total: edges.len(), edges }
}

fn broken_rules(config: &RulesConfig, edge: &ImportEdge) -> Vec<RuleViolation> {
    check_edge_rules(config, std::slice::from_ref(edge)).into_iter().map(|(_, v)| v).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::test_helpers::{edge, edge_with_kind};

    fn found(base: &[ImportEdge], head: &[ImportEdge], renames: &[(&str, &str)]) -> Vec<(String, String)> {
        let renames = renames.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        new_cross_module_edges(base, head, &renames, None)
            .edges
            .into_iter()
            .map(|e| (e.from, e.to))
            .collect()
    }

    #[test]
    fn only_new_imports_between_modules_count() {
        let base = [edge("src/orders/a.ts", "src/users/u.ts")];
        let head = [
            edge("src/orders/a.ts", "src/users/u.ts"),
            edge("src/orders/a.ts", "src/orders/b.ts"),
            edge("src/orders/a.ts", "src/billing/c.ts"),
            edge_with_kind("src/orders/b.ts", "src/billing/c.ts", ImportKind::TypeOnly),
        ];
        assert_eq!(found(&base, &head, &[]), [("src/orders/a.ts".into(), "src/billing/c.ts".into())]);
    }

    #[test]
    fn a_rename_of_either_side_does_not_make_an_import_new() {
        let base = [edge("src/orders/a.ts", "src/users/u.ts")];
        let head = [edge("src/sales/a.ts", "src/users/user.ts")];
        let renames = [("src/orders/a.ts", "src/sales/a.ts"), ("src/users/u.ts", "src/users/user.ts")];
        assert!(found(&base, &head, &renames).is_empty());
        assert_eq!(found(&base, &head, &[]).len(), 1);
    }

    #[test]
    fn a_type_import_that_becomes_a_runtime_import_is_new() {
        let base = [edge_with_kind("src/orders/a.ts", "src/users/u.ts", ImportKind::TypeOnly)];
        let head = [edge("src/orders/a.ts", "src/users/u.ts")];
        assert_eq!(found(&base, &head, &[]).len(), 1);
    }

    #[test]
    fn cycles_and_broken_rules_are_marked() {
        let head = [
            edge("src/orders/a.ts", "src/users/u.ts"),
            edge("src/users/u.ts", "src/orders/a.ts"),
            edge("src/users/u.ts", "src/billing/c.ts"),
        ];
        let rules = RulesConfig::parse(
            "[[boundaries]]\nfrom = \"src/users/*\"\nto = \"src/billing/*\"\nreason = \"use the API\"\n",
        )
        .unwrap();
        let report = new_cross_module_edges(&[], &head, &BTreeMap::new(), Some(&rules));
        assert!(report.rules_checked);
        let marks: Vec<(bool, usize)> =
            report.edges.iter().map(|e| (e.in_cycle, e.violations.len())).collect();
        assert_eq!(marks, [(true, 0), (false, 1), (true, 0)]);
        assert!(report.edges[1].violations[0].message.contains("use the API"));
    }
}
