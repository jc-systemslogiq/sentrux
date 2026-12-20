#[cfg(test)]
mod tests {
    use crate::metrics::*;
    use crate::metrics::stability::module_of;
    use crate::core::types::{EntryPoint, ImportEdge};
    use crate::core::snapshot::Snapshot;
    use crate::core::types::{FileNode, StructuralAnalysis, FuncInfo};
    use std::collections::HashMap;
    use std::sync::Arc;

    use crate::metrics::test_helpers::{edge, file, snap_with_edges};

    // ── Boundary test: empty graph → grade A, no issues ──
    #[test]
    fn empty_graph_is_healthy() {
        let snap = snap_with_edges(Vec::new(), Vec::new());
        let report = compute_health(&snap);
        assert!(report.quality_signal > 0.8, "empty graph should have high quality signal");
        assert_eq!(report.coupling_score, 0.0);
        assert_eq!(report.circular_dep_count, 0);
        assert!(report.god_files.is_empty());
        assert!(report.hotspot_files.is_empty());
    }

    // ── Symmetry test: A→B and B→A form a cycle ──
    #[test]
    fn detects_simple_cycle() {
        let edges = vec![
            edge("src/a.rs", "src/b.rs"),
            edge("src/b.rs", "src/a.rs"),
        ];
        let snap = snap_with_edges(edges, vec![file("src/a.rs"), file("src/b.rs")]);
        let report = compute_health(&snap);
        assert_eq!(report.circular_dep_count, 1);
        assert_eq!(report.circular_dep_files[0].len(), 2);
    }

    // ── Invariance test: intra-directory edges don't increase coupling ──
    #[test]
    fn intra_directory_zero_coupling() {
        // Files in the same subdirectory under dominant dir = intra-module
        let edges = vec![
            edge("src/mod1/a.rs", "src/mod1/b.rs"),
            edge("src/mod1/b.rs", "src/mod1/c.rs"),
        ];
        let snap = snap_with_edges(
            edges,
            vec![file("src/mod1/a.rs"), file("src/mod1/b.rs"), file("src/mod1/c.rs")],
        );
        let report = compute_health(&snap);
        assert_eq!(report.coupling_score, 0.0);
        assert_eq!(report.cross_module_edges, 0);
    }

    // ── Flat files under dominant dir are separate modules ──
    #[test]
    fn flat_files_under_dominant_are_separate_modules() {
        // src/a.rs and src/b.rs are different modules ("src/a" vs "src/b").
        // Each file directly under the dominant dir gets its own module identity
        // (file stem). This prevents flat src/ layouts from showing 0% coupling
        // when files import each other — that IS cross-module coupling.
        let edges = vec![
            edge("src/a.rs", "src/b.rs"),
        ];
        let snap = snap_with_edges(
            edges,
            vec![file("src/a.rs"), file("src/b.rs")],
        );
        let report = compute_health(&snap);
        assert_eq!(report.coupling_score > 0.25, true, "flat files under dominant dir are separate modules");
        assert_eq!(report.cross_module_edges, 1);
    }

    // ── Root-level files across different dirs are cross-module ──
    #[test]
    fn root_level_files_cross_dir_are_cross_module() {
        // src/a.rs and lib/b.rs are different modules ("src" vs "lib")
        let edges = vec![
            edge("src/a.rs", "lib/b.rs"),
        ];
        let snap = snap_with_edges(
            edges,
            vec![file("src/a.rs"), file("lib/b.rs")],
        );
        let report = compute_health(&snap);
        assert_eq!(report.coupling_score > 0.25, true, "files in different dirs are different modules");
        assert_eq!(report.cross_module_edges, 1);
    }

    // ── Oracle test: 1 cross-module out of 2 edges = 0.5 coupling ──
    #[test]
    fn coupling_score_correct() {
        let edges = vec![
            edge("src/mod1/a.rs", "src/mod1/b.rs"),  // same sub-module ("src/mod1")
            edge("src/mod1/a.rs", "lib/c.rs"),        // cross top-module ("src/mod1" → "lib")
        ];
        let snap = snap_with_edges(
            edges,
            vec![file("src/mod1/a.rs"), file("src/mod1/b.rs"), file("lib/c.rs")],
        );
        let report = compute_health(&snap);
        // Beta(1,1): 1 cross-unstable out of 2 total → (1+1)/(2+2) = 0.5
        assert!(report.coupling_score > 0.3 && report.coupling_score < 0.6);
        assert_eq!(report.cross_module_edges, 1);
    }

    // ── Adaptive module depth: depth-3 boundary detection ──
    #[test]
    fn adaptive_module_depth_single_dominant() {
        // All files under "src/" → dominant dir
        // Module boundaries: depth-2 for flat, depth-3 for nested
        // "src/commands/add.rs" → module "src/commands"
        // "src/commands/utils/helper.rs" → module "src/commands/utils" (depth-3!)
        // These are DIFFERENT modules under depth-3, so edge IS cross-module.
        // Same-depth edges (both at depth-2) within one dir are intra-module.
        let edges = vec![
            edge("src/models/user.rs", "src/models/base.rs"),           // same module "src/models"
            edge("src/models/admin.rs", "src/models/base.rs"),          // same module "src/models"
        ];
        let snap = snap_with_edges(
            edges,
            vec![
                file("src/models/user.rs"),
                file("src/models/base.rs"),
                file("src/models/admin.rs"),
            ],
        );
        let report = compute_health(&snap);
        assert_eq!(report.coupling_score, 0.0, "same depth-2 module should not count as cross-module");
    }

    // ── Adaptive: cross second-level dirs within dominant DOES count ──
    #[test]
    fn adaptive_cross_second_level_is_coupling() {
        // src/commands → src/models = cross-module when dominant = "src"
        let edges = vec![
            edge("src/commands/add.rs", "src/models/user.rs"), // cross: commands → models
            edge("src/models/user.rs", "src/models/base.rs"),  // same: models → models
        ];
        let snap = snap_with_edges(
            edges,
            vec![
                file("src/commands/add.rs"),
                file("src/models/user.rs"),
                file("src/models/base.rs"),
            ],
        );
        let report = compute_health(&snap);
        // Beta(1,1): 1 cross-unstable out of 2 → (1+1)/(2+2) = 0.5
        assert!(report.coupling_score > 0.3 && report.coupling_score < 0.6,
            "1 cross-module out of 2 edges, got {}", report.coupling_score);
    }

    // ── Root-level files in dominant dir ARE cross-module with subdirs ──
    // BUG FIX: previously treated as intra-module, masking real coupling.
    // src/app.rs (module "src") → src/layout/types.rs (module "src/layout")
    // are different modules — the coupling metric should reflect this.
    #[test]
    fn root_level_file_cross_module_with_subdirs() {
        let edges = vec![
            edge("src/app.rs", "src/layout/types.rs"),
        ];
        let snap = snap_with_edges(
            edges,
            vec![file("src/app.rs"), file("src/layout/types.rs")],
        );
        let report = compute_health(&snap);
        assert_eq!(report.coupling_score > 0.25, true,
            "root-level src/app.rs importing src/layout/ IS cross-module");
    }

    // ── No dominant dir: uses first level ──
    #[test]
    fn no_dominant_uses_first_level() {
        // packages/auth → packages/api = cross-module (different first-level)
        // But 50% of endpoints are "packages", 50% are "services" → no dominant
        let edges = vec![
            edge("packages/auth/login.rs", "services/api/handler.rs"),
        ];
        let snap = snap_with_edges(
            edges,
            vec![
                file("packages/auth/login.rs"),
                file("services/api/handler.rs"),
            ],
        );
        let report = compute_health(&snap);
        assert_eq!(report.coupling_score > 0.25, true, "cross first-level dirs = 100% coupling");
    }

    // ── Idempotency test: computing twice gives same result ──
    #[test]
    fn idempotent() {
        let edges = vec![
            edge("src/a.rs", "lib/b.rs"),
            edge("lib/b.rs", "src/a.rs"),
        ];
        let snap = snap_with_edges(edges, vec![file("src/a.rs"), file("lib/b.rs")]);
        let r1 = compute_health(&snap);
        let r2 = compute_health(&snap);
        assert!((r1.quality_signal - r2.quality_signal).abs() < f64::EPSILON);
        assert_eq!(r1.coupling_score, r2.coupling_score);
        assert_eq!(r1.circular_dep_count, r2.circular_dep_count);
    }

    // ── Monotonicity test: more cycles = worse grade ──
    #[test]
    fn more_cycles_worse_score() {
        // 0 cycles
        let snap0 = snap_with_edges(
            vec![edge("src/a.rs", "src/b.rs")],
            vec![file("src/a.rs"), file("src/b.rs")],
        );
        let r0 = compute_health(&snap0);

        // 1 cycle
        let snap1 = snap_with_edges(
            vec![
                edge("src/a.rs", "src/b.rs"),
                edge("src/b.rs", "src/a.rs"),
            ],
            vec![file("src/a.rs"), file("src/b.rs")],
        );
        let r1 = compute_health(&snap1);

        assert!(r0.quality_signal >= r1.quality_signal, "more cycles should lower quality signal");
    }

    // ── Three-node cycle detection ──
    #[test]
    fn detects_three_node_cycle() {
        let edges = vec![
            edge("src/a.rs", "src/b.rs"),
            edge("src/b.rs", "src/c.rs"),
            edge("src/c.rs", "src/a.rs"),
        ];
        let snap = snap_with_edges(
            edges,
            vec![file("src/a.rs"), file("src/b.rs"), file("src/c.rs")],
        );
        let report = compute_health(&snap);
        assert_eq!(report.circular_dep_count, 1);
        assert_eq!(report.circular_dep_files[0].len(), 3);
    }

    // ── Fan-out god file detection (requires fan-out > limit AND lines > 300 or func cc > 15) ──
    #[test]
    fn detects_god_file() {
        let mut edges = Vec::new();
        let mut god = file("src/god.rs");
        god.lines = 350;
        let mut files_vec = vec![god];
        for i in 0..20 {
            let target = format!("src/dep{}.rs", i);
            edges.push(edge("src/god.rs", &target));
            files_vec.push(file(&target));
        }
        let snap = snap_with_edges(edges, files_vec);
        let report = compute_health(&snap);
        assert_eq!(report.god_files.len(), 1);
        assert_eq!(report.god_files[0].path, "src/god.rs");
        assert_eq!(report.god_files[0].value, 20);
    }

    #[test]
    fn composite_god_file_requires_size_or_complexity() {
        let make_edges_and_files = |mut f: FileNode| -> HealthReport {
            let path = f.path.clone();
            let mut edges = Vec::new();
            let mut files_vec = vec![];
            for i in 0..18 {
                let target = format!("src/dep{i}.ts");
                edges.push(edge(&path, &target));
                let mut dep = file(&target);
                dep.lang = "typescript".into();
                files_vec.push(dep);
            }
            f.lang = "typescript".into();
            files_vec.push(f);
            compute_health(&snap_with_edges(edges, files_vec))
        };

        // 300 lines and max cc = 15 (not strictly over either threshold) -> NOT a god file.
        let mut boundary = file("src/wire.ts");
        boundary.lines = 300;
        boundary.sa = Some(StructuralAnalysis {
            functions: Some(vec![FuncInfo {
                n: "wire".into(),
                qn: None,
                sl: 1,
                el: 40,
                ln: 40,
                cc: Some(15),
                cog: None,
                pc: None,
                bh: None,
                d: None,
                co: None,
                is_public: true,
                is_method: false,
                is_anonymous: false,
            }]),
            cls: None, imp: None, co: None, tags: None, comment_lines: None, imp_sites: Vec::new(),
        });
        assert!(
            make_edges_and_files(boundary).god_files.is_empty(),
            "fan-out > 15 with lines == 300 and max cc == 15 must not be a god file"
        );

        // 301 lines and simple functions -> IS a god file.
        let mut large = file("src/large.ts");
        large.lines = 301;
        let large_report = make_edges_and_files(large);
        assert_eq!(large_report.god_files.len(), 1);
        assert_eq!(large_report.god_files[0].path, "src/large.ts");

        // 120 lines but a function with cc == 16 -> IS a god file.
        let mut complex = file("src/complex.ts");
        complex.lines = 120;
        complex.sa = Some(StructuralAnalysis {
            functions: Some(vec![FuncInfo {
                n: "dispatch".into(),
                qn: None,
                sl: 1,
                el: 50,
                ln: 50,
                cc: Some(16),
                cog: None,
                pc: None,
                bh: None,
                d: None,
                co: None,
                is_public: true,
                is_method: false,
                is_anonymous: false,
            }]),
            cls: None, imp: None, co: None, tags: None, comment_lines: None, imp_sites: Vec::new(),
        });
        let complex_report = make_edges_and_files(complex);
        assert_eq!(complex_report.god_files.len(), 1);
        assert_eq!(complex_report.god_files[0].path, "src/complex.ts");
    }

    // ── Complex function detection ──
    #[test]
    fn detects_complex_function() {
        let f = FileNode {
            path: "src/complex.rs".to_string(),
            name: "complex.rs".to_string(),
            is_dir: false,
            lines: 200,
            logic: 150,
            comments: 20,
            blanks: 30,
            funcs: 1,
            mtime: 0.0,
            gs: String::new(),
            lang: "rust".to_string(),
            sa: Some(StructuralAnalysis {
                functions: Some(vec![FuncInfo {
                    n: "monster_func".to_string(),
                    qn: None,
                    sl: 1,
                    el: 200,
                    ln: 200,
                    cc: Some(25),
                    cog: None,
                    pc: None,
                    bh: None,
                    d: None,
                    co: None, is_public: false, is_method: false, is_anonymous: false,
                }]),
                cls: None,
                imp: None,
                co: None,
                tags: None, comment_lines: None, imp_sites: Vec::new(),
            }),
            children: None,
        };
        let snap = snap_with_edges(Vec::new(), vec![f]);
        let report = compute_health(&snap);
        assert_eq!(report.complex_functions.len(), 1);
        assert_eq!(report.complex_functions[0].func, "monster_func");
        assert_eq!(report.complex_functions[0].value, 25);
        assert_eq!(report.long_functions.len(), 1);
        assert_eq!(report.long_functions[0].value, 200);
    }

    // ── Shannon entropy: single cross-module pair = 0 entropy ──
    #[test]
    fn single_pair_zero_entropy() {
        // Two edges between the same module pair = single pair = entropy 0
        let edges = vec![
            edge("src/mod1/a.rs", "src/mod2/b.rs"),
            edge("src/mod1/c.rs", "src/mod2/b.rs"),
        ];
        let snap = snap_with_edges(
            edges,
            vec![file("src/mod1/a.rs"), file("src/mod1/c.rs"), file("src/mod2/b.rs")],
        );
        let report = compute_health(&snap);
        assert_eq!(report.entropy, 0.0);
    }

    #[test]
    fn type_only_edges_excluded_from_runtime_metrics_but_checked_by_boundaries() {
        use crate::core::types::ImportKind;
        use crate::metrics::test_helpers::edge_with_kind;

        // 1. Pure runtime cycle (r1 <-> r2), pure type-only cycle (t1 <-> t2),
        //    and mixed pair (m1 --runtime--> m2 --type_only--> m1).
        let mut edges = vec![
            edge_with_kind("src/r1.ts", "src/r2.ts", ImportKind::Runtime),
            edge_with_kind("src/r2.ts", "src/r1.ts", ImportKind::Runtime),
            edge_with_kind("src/t1.ts", "src/t2.ts", ImportKind::TypeOnly),
            edge_with_kind("src/t2.ts", "src/t1.ts", ImportKind::TypeOnly),
            edge_with_kind("src/m1.ts", "src/m2.ts", ImportKind::Runtime),
            edge_with_kind("src/m2.ts", "src/m1.ts", ImportKind::TypeOnly),
        ];

        // 2. God-file fan-out: `type_heavy.ts` has 18 type_only imports (NOT a god file);
        //    `runtime_heavy.ts` has 16 runtime/dynamic/re_export imports (IS a god file).
        //    Both exceed 300 lines so composite god-file sizing is satisfied and only import kinds differ.
        let mut type_heavy = file("src/type_heavy.ts");
        type_heavy.lines = 350;
        let mut runtime_heavy = file("src/runtime_heavy.ts");
        runtime_heavy.lines = 350;
        let mut files = vec![
            file("src/r1.ts"),
            file("src/r2.ts"),
            file("src/t1.ts"),
            file("src/t2.ts"),
            file("src/m1.ts"),
            file("src/m2.ts"),
            type_heavy,
            runtime_heavy,
            file("src/stable_hub.ts"),
            file("src/domain/a.ts"),
            file("src/ui/b.ts"),
        ];
        for i in 0..18 {
            let target = format!("src/dep_{i}.ts");
            files.push(file(&target));
            edges.push(edge_with_kind("src/type_heavy.ts", &target, ImportKind::TypeOnly));
            if i < 16 {
                let kind = match i % 3 {
                    0 => ImportKind::Runtime,
                    1 => ImportKind::Dynamic,
                    _ => ImportKind::ReExport,
                };
                edges.push(edge_with_kind("src/runtime_heavy.ts", &target, kind));
            }
        }

        // 3. Hotspot instability: `stable_hub.ts` has 25 runtime importers and 10 type_only
        //    outgoing imports -> runtime instability = 0.0 (< 0.15) -> NOT a hotspot.
        for i in 0..25 {
            let caller = format!("src/caller_{i}.ts");
            files.push(file(&caller));
            edges.push(edge_with_kind(&caller, "src/stable_hub.ts", ImportKind::Runtime));
        }
        for i in 0..10 {
            let target = format!("src/dep_{i}.ts");
            edges.push(edge_with_kind("src/stable_hub.ts", &target, ImportKind::TypeOnly));
        }

        // 4. Boundary violation via type-only import: domain -> ui.
        edges.push(edge_with_kind("src/domain/a.ts", "src/ui/b.ts", ImportKind::TypeOnly));

        let snap = snap_with_edges(edges, files);
        let health = compute_health(&snap);
        let arch = crate::metrics::arch::compute_arch(&snap);

        // Only r1 <-> r2 is a runtime cycle
        assert_eq!(health.circular_dep_count, 1, "cycles: {:?}", health.cycles);
        assert_eq!(health.cycles[0].members, vec!["src/r1.ts", "src/r2.ts"]);

        // Pure type-only cycle is listed apart in type_cycles
        assert_eq!(health.type_cycles.len(), 1, "type_cycles: {:?}", health.type_cycles);
        assert_eq!(health.type_cycles[0].members, vec!["src/t1.ts", "src/t2.ts"]);

        // God-file fan-out ignores type-only imports
        assert!(
            !health.god_files.iter().any(|g| g.path == "src/type_heavy.ts"),
            "type-only imports must not make a god file: {:?}",
            health.god_files
        );
        assert!(
            health.god_files.iter().any(|g| g.path == "src/runtime_heavy.ts"),
            "runtime/dynamic/re_export imports should still count for god files: {:?}",
            health.god_files
        );

        // Hotspot instability ignores type-only outgoing imports
        assert!(
            !health.hotspot_files.iter().any(|h| h.path == "src/stable_hub.ts"),
            "type-only outgoing imports must not inflate hotspot instability: {:?}",
            health.hotspot_files
        );

        // Advice report exposes type_cycles apart from cycles and findings
        let advice = crate::metrics::advisor::build_advice_report(&health, &arch, 10);
        assert_eq!(advice.cycles.len(), 1);
        assert_eq!(advice.type_cycles.len(), 1);
        assert_eq!(advice.type_cycles[0].members, vec!["src/t1.ts", "src/t2.ts"]);

        // Boundary rules in rules.toml keep checking type-only imports, while max_cycles
        // only counts runtime cycles.
        let rules = crate::metrics::rules::RulesConfig::parse(
            r#"
[constraints]
max_cycles = 1

[[boundaries]]
from = "src/domain/**"
to = "src/ui/**"
reason = "domain must not depend on ui"
"#,
        )
        .unwrap();
        let check = crate::metrics::rules::check_rules(&rules, &health, &arch, &snap.import_graph);
        assert!(!check.passed, "type-only boundary violation must fail check");
        assert!(
            check.violations.iter().any(|v| v.rule == "boundary" && v.files.contains(&"src/domain/a.ts".to_string())),
            "expected boundary violation for type-only import: {:?}",
            check.violations
        );
        assert!(
            !check.violations.iter().any(|v| v.rule == "max_cycles"),
            "type_cycles must not trigger max_cycles: {:?}",
            check.violations
        );
    }

    #[test]
    fn import_edge_dedup_promotes_runtime_over_type_only_and_skips_type_only_calls() {
        use crate::core::types::ImportKind;

        let dir = std::env::temp_dir().join(format!(
            "sentrux_import_kind_graph_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/a.ts"),
            "import type { Model } from './b';\nimport { live } from './b';\nexport function useBoth(m: Model) { return live(m); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/c.ts"),
            "import type { Model } from './b';\nexport function onlyType(m: Model): Model { return m; }\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/b.ts"),
            "export interface Model { id: string }\nexport function live(m: Model) { return m.id; }\n",
        )
        .unwrap();

        let limits = crate::analysis::scanner::common::ScanLimits {
            max_file_size_kb: 1024,
            max_parse_size_kb: 1024,
            max_call_targets: 5,
        };
        let res = crate::analysis::scanner::scan_directory(
            dir.to_str().unwrap(),
            None,
            None,
            &limits,
            None,
        )
        .unwrap();

        let ab = res
            .snapshot
            .import_graph
            .iter()
            .find(|e| e.from_file == "src/a.ts" && e.to_file == "src/b.ts")
            .expect("missing a -> b edge");
        assert_eq!(
            ab.kind,
            ImportKind::Runtime,
            "runtime import must dominate earlier type-only import to same file"
        );

        let cb = res
            .snapshot
            .import_graph
            .iter()
            .find(|e| e.from_file == "src/c.ts" && e.to_file == "src/b.ts")
            .expect("missing c -> b edge");
        assert_eq!(cb.kind, ImportKind::TypeOnly);

        // `c.ts` only has a type-only import and type reference to `Model` -> zero call edges from c.ts
        assert!(
            !res.snapshot.call_graph.iter().any(|e| e.from_file == "src/c.ts"),
            "type-only import + reference.type must not produce call edges: {:?}",
            res.snapshot.call_graph
        );
        // `a.ts` calls `live` over a runtime import -> call edge exists
        assert!(
            res.snapshot
                .call_graph
                .iter()
                .any(|e| e.from_file == "src/a.ts" && e.to_file == "src/b.ts" && e.to_func == "live"),
            "expected runtime call edge a -> b::live: {:?}",
            res.snapshot.call_graph
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

}
