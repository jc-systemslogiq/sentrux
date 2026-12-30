//! Import-cycle analysis: real shortest directed paths and heuristic cuts.
//!
//! For each strongly connected component (SCC) with more than one file:
//! - `path` is a shortest directed cycle in import direction (`A -> B -> C -> A`),
//!   found by breadth-first search over the SCC's induced subgraph.
//! - `members` lists every file in the SCC in sorted order.
//! - `cut_edges` is a small set of edges inside the SCC whose removal breaks
//!   every cycle in the SCC (a cut — not guaranteed to be the exact minimum cut).

use crate::core::types::ImportEdge;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

/// Single predicate deciding which import edges participate in runtime cycle
/// detection and count as edges inside a cycle group.
///
/// Only runtime (non-type-only) dependency edges participate in cycles; type-only
/// cycles are reported separately as informational `type_cycles` and never fail
/// a comparison.
#[inline]
pub(crate) fn is_cycle_edge(edge: &ImportEdge) -> bool {
    !crate::metrics::types::is_mod_declaration_edge(edge) && !edge.kind.is_type_only()
}

/// A directed import edge inside a cycle (`from` imports `to`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CycleEdge {
    pub from: String,
    pub to: String,
}

/// Detailed description of one strongly connected component (import cycle).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CycleDetail {
    /// Shortest directed cycle in import direction, closed back to its starting file
    /// (e.g. `["a.ts", "c.ts", "b.ts", "a.ts"]`).
    pub path: Vec<String>,
    /// All files belonging to this strongly connected component, sorted lexicographically.
    pub members: Vec<String>,
    /// A small set of directed edges in this SCC whose removal leaves it acyclic (a cut).
    pub cut_edges: Vec<CycleEdge>,
    /// All directed cycle-relevant import edges whose endpoints are both inside this SCC,
    /// sorted lexicographically by `(from, to)`.
    #[serde(default)]
    pub edges: Vec<CycleEdge>,
}

/// Detect all runtime import-graph cycles (SCCs with > 1 file) using `is_cycle_edge`,
/// with deterministic ordering, real shortest directed paths, full member lists,
/// all internal runtime edges, and a cut for each SCC.
pub fn detect_cycles_detailed(edges: &[ImportEdge]) -> Vec<CycleDetail> {
    detect_cycles_filtered(edges, is_cycle_edge)
}

/// Like `detect_cycles_detailed`, for edges that are all known to be runtime imports.
pub(crate) fn detect_runtime_cycles(edges: &[ImportEdge]) -> Vec<CycleDetail> {
    detect_cycles_filtered(edges, |_| true)
}

/// Detect informational cycles formed solely by type-only import edges.
pub fn detect_type_cycles_detailed(edges: &[ImportEdge]) -> Vec<CycleDetail> {
    detect_cycles_filtered(edges, |e| {
        !crate::metrics::types::is_mod_declaration_edge(e) && e.kind.is_type_only()
    })
}

fn detect_cycles_filtered(
    edges: &[ImportEdge],
    include: impl Fn(&ImportEdge) -> bool,
) -> Vec<CycleDetail> {
    let relevant: Vec<&ImportEdge> = edges.iter().filter(|e| include(e)).collect();
    if relevant.is_empty() {
        return Vec::new();
    }

    // Collect and sort all nodes for deterministic Tarjan traversal.
    let mut node_set: HashSet<&str> = HashSet::new();
    for edge in &relevant {
        node_set.insert(edge.from_file.as_str());
        node_set.insert(edge.to_file.as_str());
    }
    let mut nodes: Vec<&str> = node_set.into_iter().collect();
    nodes.sort_unstable();
    let node_idx: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(idx, &node)| (node, idx))
        .collect();

    // Deduplicated, sorted adjacency list (ignoring self-loops).
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for edge in &relevant {
        if edge.from_file == edge.to_file {
            continue;
        }
        let u = node_idx[edge.from_file.as_str()];
        let v = node_idx[edge.to_file.as_str()];
        adj[u].push(v);
    }
    for neighbors in &mut adj {
        neighbors.sort_unstable();
        neighbors.dedup();
    }

    let mut sccs = tarjan_sccs(nodes.len(), &adj);
    for scc in &mut sccs {
        scc.sort_unstable();
    }
    sccs.sort();

    sccs.into_iter()
        .map(|scc| build_cycle_detail(&scc, &nodes, &adj))
        .collect()
}

/// Iterative Tarjan's SCC over `0..n`. Returns only SCCs with > 1 node.
fn tarjan_sccs(n: usize, adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNVISITED: u32 = u32::MAX;
    let mut index_counter: u32 = 0;
    let mut index = vec![UNVISITED; n];
    let mut lowlink = vec![0u32; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut sccs: Vec<Vec<usize>> = Vec::new();

    for start in 0..n {
        if index[start] != UNVISITED {
            continue;
        }

        index[start] = index_counter;
        lowlink[start] = index_counter;
        index_counter += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;

        let mut dfs_stack: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some((v, ni)) = dfs_stack.last_mut() {
            let v_node = *v;
            if *ni < adj[v_node].len() {
                let w = adj[v_node][*ni];
                *ni += 1;

                if index[w] == UNVISITED {
                    index[w] = index_counter;
                    lowlink[w] = index_counter;
                    index_counter += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    dfs_stack.push((w, 0));
                } else if on_stack[w] && index[w] < lowlink[v_node] {
                    lowlink[v_node] = index[w];
                }
            } else {
                let v_low = lowlink[v_node];
                if v_low == index[v_node] {
                    let mut scc = Vec::new();
                    while let Some(w) = tarjan_stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v_node {
                            break;
                        }
                    }
                    if scc.len() > 1 {
                        sccs.push(scc);
                    }
                }
                dfs_stack.pop();
                if let Some(&(parent, _)) = dfs_stack.last() {
                    if v_low < lowlink[parent] {
                        lowlink[parent] = v_low;
                    }
                }
            }
        }
    }

    sccs
}

fn build_cycle_detail(scc: &[usize], nodes: &[&str], global_adj: &[Vec<usize>]) -> CycleDetail {
    let k = scc.len();
    let members: Vec<String> = scc.iter().map(|&gid| nodes[gid].to_string()).collect();
    let local_idx: HashMap<usize, usize> = scc
        .iter()
        .enumerate()
        .map(|(lid, &gid)| (gid, lid))
        .collect();

    // Build induced subgraph on 0..k (already sorted because global_adj is sorted and scc is sorted).
    let mut sub_adj: Vec<Vec<usize>> = vec![Vec::new(); k];
    for (u_local, &u_global) in scc.iter().enumerate() {
        for &v_global in &global_adj[u_global] {
            if let Some(&v_local) = local_idx.get(&v_global) {
                if v_local != u_local {
                    sub_adj[u_local].push(v_local);
                }
            }
        }
    }

    let cycle_indices = shortest_cycle_in_scc(k, &sub_adj);
    let mut path: Vec<String> = cycle_indices
        .iter()
        .map(|&idx| members[idx].clone())
        .collect();
    if let Some(first) = path.first().cloned() {
        path.push(first);
    }

    let cut_pairs = find_cycle_cut(k, &sub_adj, &cycle_indices);
    let cut_edges: Vec<CycleEdge> = cut_pairs
        .into_iter()
        .map(|(u, v)| CycleEdge {
            from: members[u].clone(),
            to: members[v].clone(),
        })
        .collect();

    let mut edges: Vec<CycleEdge> = Vec::new();
    for (u, neighbors) in sub_adj.iter().enumerate() {
        for &v in neighbors {
            edges.push(CycleEdge {
                from: members[u].clone(),
                to: members[v].clone(),
            });
        }
    }

    CycleDetail {
        path,
        members,
        cut_edges,
        edges,
    }
}

/// Find a shortest directed cycle inside the SCC using BFS from each node.
/// Returns the unclosed vertex sequence rotated so its smallest index is first,
/// breaking length ties lexicographically.
fn shortest_cycle_in_scc(k: usize, adj: &[Vec<usize>]) -> Vec<usize> {
    let mut best_len = usize::MAX;
    let mut best_cycle: Vec<usize> = Vec::new();
    let mut dist = vec![usize::MAX; k];
    let mut parent = vec![usize::MAX; k];
    let mut queue: VecDeque<usize> = VecDeque::new();

    for start in 0..k {
        dist.fill(usize::MAX);
        parent.fill(usize::MAX);
        queue.clear();

        for &next in &adj[start] {
            if dist[next] == usize::MAX {
                dist[next] = 1;
                parent[next] = start;
                queue.push_back(next);
            }
        }

        while let Some(u) = queue.pop_front() {
            let d = dist[u];
            if d + 1 > best_len {
                break;
            }
            for &w in &adj[u] {
                if w == start {
                    let cyc_len = d + 1;
                    let candidate = canonicalize_cycle(reconstruct_cycle(start, u, &parent));
                    if cyc_len < best_len
                        || (cyc_len == best_len && (best_cycle.is_empty() || candidate < best_cycle))
                    {
                        best_len = cyc_len;
                        best_cycle = candidate;
                    }
                } else if dist[w] == usize::MAX && d + 1 < best_len {
                    dist[w] = d + 1;
                    parent[w] = u;
                    queue.push_back(w);
                }
            }
        }
    }

    best_cycle
}

fn reconstruct_cycle(start: usize, last: usize, parent: &[usize]) -> Vec<usize> {
    let mut rev = vec![last];
    let mut cur = last;
    while cur != start {
        cur = parent[cur];
        rev.push(cur);
    }
    rev.reverse();
    rev
}

fn canonicalize_cycle(mut cycle: Vec<usize>) -> Vec<usize> {
    if let Some((min_pos, _)) = cycle.iter().enumerate().min_by_key(|&(_, &node)| node) {
        cycle.rotate_left(min_pos);
    }
    cycle
}

/// Find a small feedback arc set (a cut) whose removal makes the SCC acyclic.
///
/// 1. Check whether removing a single edge from the shortest cycle breaks the whole SCC.
/// 2. Otherwise run the Eades-Lin-Smyth (1993) greedy ordering heuristic to get a valid cut,
///    then prune redundant edges while preserving acyclicity.
fn find_cycle_cut(k: usize, adj: &[Vec<usize>], shortest_cycle: &[usize]) -> Vec<(usize, usize)> {
    // Phase 1: any cut must break the shortest cycle, so a 1-edge cut (if one exists)
    // must be one of its edges.
    if shortest_cycle.len() >= 2 {
        let mut cycle_edges: Vec<(usize, usize)> = (0..shortest_cycle.len())
            .map(|i| (shortest_cycle[i], shortest_cycle[(i + 1) % shortest_cycle.len()]))
            .collect();
        cycle_edges.sort_unstable();
        cycle_edges.dedup();

        for &(u, v) in &cycle_edges {
            if is_acyclic_without_edge(k, adj, (u, v)) {
                return vec![(u, v)];
            }
        }
    }

    // Phase 2: Eades-Lin-Smyth greedy feedback arc set.
    let order = eades_lin_smyth_order(k, adj);
    let mut pos = vec![0usize; k];
    for (idx, &node) in order.iter().enumerate() {
        pos[node] = idx;
    }

    let mut cut: Vec<(usize, usize)> = Vec::new();
    let mut dag_adj: Vec<Vec<usize>> = vec![Vec::new(); k];
    for (u, neighbors) in adj.iter().enumerate() {
        for &v in neighbors {
            if pos[u] > pos[v] {
                cut.push((u, v));
            } else {
                dag_adj[u].push(v);
            }
        }
    }
    cut.sort_unstable();

    // Phase 3: prune redundant cut edges (an edge u->v can be restored iff u is not reachable from v).
    if cut.len() <= 256 {
        let mut kept: Vec<(usize, usize)> = Vec::with_capacity(cut.len());
        let mut visited = vec![false; k];
        let mut queue = VecDeque::new();
        for (u, v) in cut {
            if can_reach(v, u, &dag_adj, &mut visited, &mut queue) {
                kept.push((u, v));
            } else {
                dag_adj[u].push(v);
            }
        }
        cut = kept;
    }

    cut
}

fn is_acyclic_without_edge(k: usize, adj: &[Vec<usize>], skip: (usize, usize)) -> bool {
    let mut in_deg = vec![0usize; k];
    for (u, neighbors) in adj.iter().enumerate() {
        for &v in neighbors {
            if (u, v) != skip {
                in_deg[v] += 1;
            }
        }
    }
    let mut queue: VecDeque<usize> = in_deg
        .iter()
        .enumerate()
        .filter_map(|(u, &deg)| (deg == 0).then_some(u))
        .collect();
    let mut visited = 0usize;
    while let Some(u) = queue.pop_front() {
        visited += 1;
        for &v in &adj[u] {
            if (u, v) == skip {
                continue;
            }
            in_deg[v] -= 1;
            if in_deg[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    visited == k
}

fn eades_lin_smyth_order(k: usize, adj: &[Vec<usize>]) -> Vec<usize> {
    let mut rev: Vec<Vec<usize>> = vec![Vec::new(); k];
    let mut out_deg = vec![0usize; k];
    let mut in_deg = vec![0usize; k];
    for (u, neighbors) in adj.iter().enumerate() {
        out_deg[u] = neighbors.len();
        for &v in neighbors {
            rev[v].push(u);
            in_deg[v] += 1;
        }
    }

    let mut active = vec![true; k];
    let mut remaining = k;
    let mut left: Vec<usize> = Vec::with_capacity(k);
    let mut right: Vec<usize> = Vec::new();

    let remove_node = |u: usize,
                       active: &mut [bool],
                       remaining: &mut usize,
                       out_deg: &mut [usize],
                       in_deg: &mut [usize]| {
        active[u] = false;
        *remaining -= 1;
        for &v in &adj[u] {
            if active[v] {
                in_deg[v] -= 1;
            }
        }
        for &p in &rev[u] {
            if active[p] {
                out_deg[p] -= 1;
            }
        }
    };

    while remaining > 0 {
        let mut peeled = true;
        while peeled && remaining > 0 {
            peeled = false;
            for u in 0..k {
                if active[u] && out_deg[u] == 0 {
                    right.push(u);
                    remove_node(u, &mut active, &mut remaining, &mut out_deg, &mut in_deg);
                    peeled = true;
                }
            }
            for u in 0..k {
                if active[u] && in_deg[u] == 0 {
                    left.push(u);
                    remove_node(u, &mut active, &mut remaining, &mut out_deg, &mut in_deg);
                    peeled = true;
                }
            }
        }

        if remaining > 0 {
            let best = (0..k)
                .filter(|&u| active[u])
                .max_by(|&a, &b| {
                    let da = out_deg[a] as isize - in_deg[a] as isize;
                    let db = out_deg[b] as isize - in_deg[b] as isize;
                    da.cmp(&db).then_with(|| b.cmp(&a))
                })
                .unwrap();
            left.push(best);
            remove_node(best, &mut active, &mut remaining, &mut out_deg, &mut in_deg);
        }
    }

    left.extend(right.into_iter().rev());
    left
}

fn can_reach(
    start: usize,
    target: usize,
    adj: &[Vec<usize>],
    visited: &mut [bool],
    queue: &mut VecDeque<usize>,
) -> bool {
    visited.fill(false);
    queue.clear();
    visited[start] = true;
    queue.push_back(start);
    while let Some(u) = queue.pop_front() {
        for &v in &adj[u] {
            if v == target {
                return true;
            }
            if !visited[v] {
                visited[v] = true;
                queue.push_back(v);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::test_helpers::edge;

    fn assert_cut_breaks_all_cycles(edges: &[ImportEdge], detail: &CycleDetail) {
        // Every consecutive pair in `path` must be a real edge in import direction.
        assert!(detail.path.len() >= 3, "path must close back to start: {:?}", detail.path);
        assert_eq!(detail.path.first(), detail.path.last());
        let edge_set: HashSet<(&str, &str)> = edges
            .iter()
            .map(|e| (e.from_file.as_str(), e.to_file.as_str()))
            .collect();
        for pair in detail.path.windows(2) {
            assert!(
                edge_set.contains(&(pair[0].as_str(), pair[1].as_str())),
                "non-existent cycle edge {} -> {}",
                pair[0],
                pair[1]
            );
        }

        // Every cut edge must be a real edge inside the SCC.
        let member_set: HashSet<&str> = detail.members.iter().map(String::as_str).collect();
        assert!(!detail.cut_edges.is_empty(), "cut must not be empty");
        for ce in &detail.cut_edges {
            assert!(member_set.contains(ce.from.as_str()));
            assert!(member_set.contains(ce.to.as_str()));
            assert!(edge_set.contains(&(ce.from.as_str(), ce.to.as_str())));
        }

        // Removing the cut edges must leave zero cycles inside the SCC.
        let cut_set: HashSet<(&str, &str)> = detail
            .cut_edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        let remaining: Vec<ImportEdge> = edges
            .iter()
            .filter(|e| {
                member_set.contains(e.from_file.as_str())
                    && member_set.contains(e.to_file.as_str())
                    && !cut_set.contains(&(e.from_file.as_str(), e.to_file.as_str()))
            })
            .cloned()
            .collect();
        assert!(
            detect_cycles_detailed(&remaining).is_empty(),
            "removing cut {:?} must leave SCC acyclic",
            detail.cut_edges
        );
    }

    #[test]
    fn follows_real_import_direction_not_sorted_members() {
        // Real cycle is a -> c -> b -> a (NOT a -> b -> c).
        let edges = vec![
            edge("a.ts", "c.ts"),
            edge("c.ts", "b.ts"),
            edge("b.ts", "a.ts"),
        ];
        let cycles = detect_cycles_detailed(&edges);
        assert_eq!(cycles.len(), 1);
        let c = &cycles[0];
        assert_eq!(c.path, vec!["a.ts", "c.ts", "b.ts", "a.ts"]);
        assert_eq!(c.members, vec!["a.ts", "b.ts", "c.ts"]);
        assert_eq!(c.cut_edges.len(), 1);
        assert_cut_breaks_all_cycles(&edges, c);
    }

    #[test]
    fn finds_shortest_cycle_and_single_edge_cut_in_larger_scc() {
        // 4-node SCC with a 2-cycle b <-> c inside a -> b -> c -> d -> a.
        // Removing b -> c breaks both cycles at once.
        let edges = vec![
            edge("a.ts", "b.ts"),
            edge("b.ts", "c.ts"),
            edge("c.ts", "d.ts"),
            edge("d.ts", "a.ts"),
            edge("c.ts", "b.ts"),
        ];
        let cycles = detect_cycles_detailed(&edges);
        assert_eq!(cycles.len(), 1);
        let c = &cycles[0];
        assert_eq!(c.path, vec!["b.ts", "c.ts", "b.ts"]);
        assert_eq!(c.members, vec!["a.ts", "b.ts", "c.ts", "d.ts"]);
        assert_eq!(c.cut_edges, vec![CycleEdge { from: "b.ts".into(), to: "c.ts".into() }]);
        assert_cut_breaks_all_cycles(&edges, c);
    }

    #[test]
    fn finds_multi_edge_cut_when_no_single_edge_suffices() {
        // Two edge-disjoint cycles sharing node b: a <-> b and b -> c -> d -> b.
        let edges = vec![
            edge("a.ts", "b.ts"),
            edge("b.ts", "a.ts"),
            edge("b.ts", "c.ts"),
            edge("c.ts", "d.ts"),
            edge("d.ts", "b.ts"),
        ];
        let cycles = detect_cycles_detailed(&edges);
        assert_eq!(cycles.len(), 1);
        let c = &cycles[0];
        assert_eq!(c.path, vec!["a.ts", "b.ts", "a.ts"]);
        assert_eq!(c.members, vec!["a.ts", "b.ts", "c.ts", "d.ts"]);
        assert_eq!(c.cut_edges.len(), 2);
        assert_cut_breaks_all_cycles(&edges, c);
    }

    #[test]
    fn cycle_detection_order_is_deterministic() {
        let edges_a = vec![
            edge("z.ts", "y.ts"),
            edge("y.ts", "z.ts"),
            edge("b.ts", "a.ts"),
            edge("a.ts", "b.ts"),
        ];
        let mut edges_b = edges_a.clone();
        edges_b.reverse();

        assert_eq!(detect_cycles_detailed(&edges_a), detect_cycles_detailed(&edges_b));
    }

    #[test]
    fn runtime_cycle_detection_excludes_type_only_edges() {
        let mut type_ab = edge("a.ts", "b.ts");
        type_ab.kind = crate::core::types::ImportKind::TypeOnly;
        let mut type_ba = edge("b.ts", "a.ts");
        type_ba.kind = crate::core::types::ImportKind::TypeOnly;

        // Pure type-only cycle is excluded from runtime cycles and reported in type_cycles.
        let pure_type = vec![type_ab.clone(), type_ba.clone()];
        assert!(detect_cycles_detailed(&pure_type).is_empty());
        assert_eq!(detect_type_cycles_detailed(&pure_type).len(), 1);

        // Runtime cycle a <-> b with a type-only edge a -> c and c -> a: c is not pulled in,
        // and a type-only edge b -> a is excluded from runtime internal edges if a -> b is runtime.
        let mut type_ac = edge("a.ts", "c.ts");
        type_ac.kind = crate::core::types::ImportKind::TypeOnly;
        let mut type_ca = edge("c.ts", "a.ts");
        type_ca.kind = crate::core::types::ImportKind::TypeOnly;
        let mixed = vec![edge("a.ts", "b.ts"), edge("b.ts", "a.ts"), type_ac, type_ca];
        let runtime = detect_cycles_detailed(&mixed);
        assert_eq!(runtime.len(), 1);
        assert_eq!(runtime[0].members, vec!["a.ts", "b.ts"]);
        assert_eq!(
            runtime[0].edges,
            vec![
                CycleEdge { from: "a.ts".into(), to: "b.ts".into() },
                CycleEdge { from: "b.ts".into(), to: "a.ts".into() },
            ]
        );
    }
}
