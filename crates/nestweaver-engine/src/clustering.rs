// Louvain-style local-moving community detection for code call graphs.
// Clusters graph nodes into functional communities to enable process-grouped search.
//
// NOTE: this is single-level local moving (the Louvain first phase), NOT the
// full Leiden algorithm — there is no refinement or aggregation phase. The
// entry point keeps the historical `leiden` name for API stability.

use rand::SeedableRng as _;
use rand::seq::SliceRandom as _;

/// Undirected weighted graph representation.
pub struct Graph {
    pub n: usize,
    /// Adjacency list: node -> [(neighbor_index, edge_weight)]
    pub neighbors: Vec<Vec<(usize, f64)>>,
    /// Sum of all edge weights (each undirected edge counted once).
    pub total_weight: f64,
}

/// A [`Graph`] built over uid-sorted nodes, plus the map back to input order.
pub struct CanonicalGraph {
    pub graph: Graph,
    /// `order[canonical_index]` is the position of that node in the `uids`
    /// slice handed to [`canonical_graph`].
    pub order: Vec<usize>,
}

/// Build a [`Graph`] whose node indices, neighbour lists and weights do not
/// depend on the order `uids` and `edges` arrive in (nw-958).
///
/// Store rows come back in storage order, which differs between two fresh
/// indexes of identical content. Nodes are sorted by uid ascending (ties by
/// input position), parallel and antiparallel edges are folded into one
/// weighted pair keyed by canonical indices, each pair's weights are summed in
/// ascending order (float addition is not associative, so summing in input
/// order would leak it), and neighbour lists are emitted in ascending pair
/// order. Edges naming an unknown uid are skipped. A self-loop contributes two
/// neighbour entries and its weight once to `total_weight`, as before.
pub fn canonical_graph<'a>(
    uids: &[&str],
    edges: impl IntoIterator<Item = (&'a str, &'a str, f64)>,
) -> CanonicalGraph {
    let mut order: Vec<usize> = (0..uids.len()).collect();
    order.sort_by(|&a, &b| uids[a].cmp(uids[b]).then(a.cmp(&b)));
    let mut uid_to_canon: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(uids.len());
    for (canon, &orig) in order.iter().enumerate() {
        // First (lowest canonical index) wins on a duplicate uid.
        uid_to_canon.entry(uids[orig]).or_insert(canon);
    }

    // One flat buffer of (a, b, weight) triples, sorted so equal pairs form
    // runs in ascending (a, b) order with ascending weights inside each run:
    // the same grouping, visit order and summation order as a per-pair map,
    // without a heap allocation per distinct pair (nw-1017).
    let edges = edges.into_iter();
    let mut triples: Vec<(usize, usize, f64)> = Vec::with_capacity(edges.size_hint().0);
    for (src, dst, w) in edges {
        if let (Some(&a), Some(&b)) = (uid_to_canon.get(src), uid_to_canon.get(dst)) {
            triples.push((a.min(b), a.max(b), w));
        }
    }
    triples.sort_unstable_by(|x, y| x.0.cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.total_cmp(&y.2)));

    let n = uids.len();
    let mut neighbors: Vec<Vec<(usize, f64)>> = vec![vec![]; n];
    let mut total_weight = 0.0_f64;
    let mut start = 0;
    while start < triples.len() {
        let (a, b, _) = triples[start];
        let mut end = start + 1;
        while end < triples.len() && (triples[end].0, triples[end].1) == (a, b) {
            end += 1;
        }
        let w: f64 = triples[start..end].iter().map(|t| t.2).sum();
        neighbors[a].push((b, w));
        neighbors[b].push((a, w));
        total_weight += w;
        start = end;
    }
    // Pairs were visited in ascending (a, b) order, so each list is already
    // ascending in the first-seen direction; sort for the mixed case where a
    // node is the larger endpoint of earlier pairs and the smaller of later.
    for list in &mut neighbors {
        list.sort_by_key(|&(j, _)| j);
    }
    CanonicalGraph {
        graph: Graph {
            n,
            neighbors,
            total_weight,
        },
        order,
    }
}

/// A detected community of nodes.
#[derive(Debug, Clone)]
pub struct Community {
    pub id: u32,
    pub members: Vec<usize>,
    /// internal_weight / total_weight for member nodes
    pub cohesion: f64,
}

/// Result returned by [`leiden`].
#[derive(Debug, Clone)]
pub struct ClusteringResult {
    /// Maps node index to community id.
    pub assignment: Vec<u32>,
    pub communities: Vec<Community>,
    pub modularity: f64,
}

/// Newman–Girvan modularity over ALL intra-community pairs:
///
///   Q = Σ_c [ l_c/m − (d_c/2m)² ]
///
/// where `m` is the total edge weight, `l_c` the internal edge weight of
/// community c (each undirected edge counted once), and `d_c` the sum of
/// weighted degrees of c's members. The degree-product term applies to every
/// pair of nodes in a community — not just adjacent ones — which is why the
/// per-community closed form is used. An all-in-one community yields Q = 0.
///
/// Returns 0.0 when total_weight is 0.
pub fn modularity(graph: &Graph, assignment: &[u32]) -> f64 {
    let m = graph.total_weight;
    if m == 0.0 {
        return 0.0;
    }

    // Per-community internal edge weight (adjacency counts each undirected
    // edge twice, once per direction) and summed weighted degree.
    // BTreeMap so the final sum over communities runs in a fixed order.
    let mut internal: std::collections::BTreeMap<u32, f64> = std::collections::BTreeMap::new();
    let mut degree_sum: std::collections::BTreeMap<u32, f64> = std::collections::BTreeMap::new();
    for i in 0..graph.n {
        let c = assignment[i];
        let deg_i: f64 = graph.neighbors[i].iter().map(|(_, w)| w).sum();
        *degree_sum.entry(c).or_insert(0.0) += deg_i;
        for (j, a_ij) in &graph.neighbors[i] {
            if assignment[*j] == c {
                *internal.entry(c).or_insert(0.0) += a_ij;
            }
        }
    }

    let mut q = 0.0_f64;
    for (c, d_c) in &degree_sum {
        let l_c = internal.get(c).copied().unwrap_or(0.0) / 2.0;
        q += l_c / m - (d_c / (2.0 * m)).powi(2);
    }
    q
}

/// Louvain-style local-moving community detection (single-level; no Leiden
/// refinement/aggregation phases — see the module note).
///
/// The result depends on node order and on neighbour-list order (the visit
/// order is a seeded shuffle of node indices, and ties resolve by index), so
/// a hand-built `graph` in store order is not reproducible. Callers must
/// build the graph with [`canonical_graph`] (nodes sorted by uid, parallel
/// edges folded, neighbours sorted) to get stable partitions and ids.
///
/// - `resolution` controls community size (typical range 0.5–2.0; 1.0 = standard modularity).
///   Non-finite or non-positive values are clamped to 1.0 so a garbage CLI/MCP
///   argument degrades to the standard partition instead of a nonsense one.
/// - `max_iterations` caps the local-moving phase.
pub fn leiden(graph: &Graph, resolution: f64, max_iterations: u32) -> ClusteringResult {
    let resolution = if resolution.is_finite() && resolution > 0.0 {
        resolution
    } else {
        1.0
    };
    if graph.n == 0 || graph.total_weight <= 0.0 {
        // No nodes or no edges — each node is its own singleton community.
        // Without edges, the delta-Q formula would divide by zero
        // (2 * total_weight), so bail out early.
        let assignment: Vec<u32> = (0..graph.n as u32).collect();
        let communities: Vec<Community> = (0..graph.n)
            .map(|i| Community {
                id: i as u32,
                members: vec![i],
                cohesion: 0.0,
            })
            .collect();
        return ClusteringResult {
            assignment,
            communities,
            modularity: 0.0,
        };
    }

    // Weighted degree of each node.
    let degrees: Vec<f64> = (0..graph.n)
        .map(|i| graph.neighbors[i].iter().map(|(_, w)| w).sum())
        .collect();

    // Start: every node in its own community.
    let mut assignment: Vec<u32> = (0..graph.n as u32).collect();

    // sigma[c] = sum of degrees of all nodes in community c.
    let mut sigma: Vec<f64> = degrees.clone();

    // Seed the RNG with a fixed constant so the shuffled visit order — and thus
    // the community labels and total count — are identical across processes. An
    // unseeded `rand::rng()` reseeds from OS entropy every run, which made a
    // handful of borderline nodes land in different communities and drift the
    // reported cluster_id / cluster_count between calls on the same graph.
    let mut rng = rand::rngs::StdRng::seed_from_u64(0x_4E57_C105); // "NW CLuS"
    let mut order: Vec<usize> = (0..graph.n).collect();

    for _ in 0..max_iterations {
        order.shuffle(&mut rng);
        let mut moved = false;

        for &i in &order {
            let c_old = assignment[i] as usize;

            // Compute w_in for each neighbouring community (including c_old).
            // w_in_to[c] = sum of weights from i to nodes in community c.
            // BTreeMap (not HashMap) so `keys()` below yields candidate
            // communities in a deterministic ascending order — equal-`delta`
            // ties then resolve to the lowest community index every run instead
            // of depending on per-process HashMap iteration order.
            let mut w_in_to: std::collections::BTreeMap<usize, f64> =
                std::collections::BTreeMap::new();
            for (j, w) in &graph.neighbors[i] {
                let cj = assignment[*j] as usize;
                *w_in_to.entry(cj).or_insert(0.0) += w;
            }

            let w_in_old = *w_in_to.get(&c_old).unwrap_or(&0.0);

            let mut best_c = c_old;
            let mut best_delta = 0.0_f64;

            // Try each neighboring community.
            let candidate_communities: Vec<usize> = w_in_to.keys().copied().collect();
            for c_new in candidate_communities {
                if c_new == c_old {
                    continue;
                }
                let w_in_new = *w_in_to.get(&c_new).unwrap_or(&0.0);

                // delta_Q for moving i from c_old -> c_new.
                let delta = (w_in_new - w_in_old)
                    + resolution * degrees[i] * (sigma[c_old] - degrees[i] - sigma[c_new])
                        / (2.0 * graph.total_weight);

                if delta > best_delta {
                    best_delta = delta;
                    best_c = c_new;
                }
            }

            if best_c != c_old {
                sigma[c_old] -= degrees[i];
                sigma[best_c] += degrees[i];
                assignment[i] = best_c as u32;
                moved = true;
            }
        }

        if !moved {
            break;
        }
    }

    // Compact community IDs to contiguous 0..k, ordered by (size desc, lowest
    // member index asc). Raw ids are whatever local moving left behind, so
    // numbering by first appearance made the labels depend on node order and
    // on the shuffle; with canonically ordered nodes this ordering is a pure
    // function of the content (nw-958).
    let mut raw_members: std::collections::BTreeMap<u32, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (i, &c) in assignment.iter().enumerate() {
        raw_members.entry(c).or_default().push(i);
    }
    let mut groups: Vec<Vec<usize>> = raw_members.into_values().collect();
    groups.sort_by(|a, b| b.len().cmp(&a.len()).then(a[0].cmp(&b[0])));
    let mut compacted: Vec<u32> = vec![0; graph.n];
    for (cid, g) in groups.iter().enumerate() {
        for &i in g {
            compacted[i] = cid as u32;
        }
    }
    let members = groups;

    // Build Community structs with cohesion.
    let communities: Vec<Community> = members
        .into_iter()
        .enumerate()
        .map(|(id, m)| {
            let cohesion = compute_cohesion(graph, &m);
            Community {
                id: id as u32,
                members: m,
                cohesion,
            }
        })
        .collect();

    let q = modularity(graph, &compacted);

    ClusteringResult {
        assignment: compacted,
        communities,
        // Guard against NaN/Infinity leaking into the result (can happen
        // when total_weight is 0 with isolated nodes). JSON serialisation
        // rejects non-finite f64 so this prevents a downstream error.
        modularity: if q.is_finite() { q } else { 0.0 },
    }
}

/// Internal cohesion of a set of nodes: internal_weight / total_weight.
///
/// `internal_weight` = sum of edge weights where both endpoints are in `members`.
/// `total_weight`    = sum of all edge weights incident on any member.
fn compute_cohesion(graph: &Graph, members: &[usize]) -> f64 {
    if members.is_empty() {
        return 0.0;
    }
    let member_set: std::collections::HashSet<usize> = members.iter().copied().collect();

    let mut internal_weight = 0.0_f64;
    let mut total_weight = 0.0_f64;

    for &i in members {
        for (j, w) in &graph.neighbors[i] {
            total_weight += w;
            if member_set.contains(j) {
                internal_weight += w;
            }
        }
    }

    if total_weight == 0.0 {
        return 0.0;
    }
    let c = internal_weight / total_weight;
    if c.is_finite() { c } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a triangle graph: 0-1, 1-2, 0-2 with given weight.
    fn triangle(weight: f64) -> Graph {
        let neighbors = vec![
            vec![(1, weight), (2, weight)],
            vec![(0, weight), (2, weight)],
            vec![(0, weight), (1, weight)],
        ];
        Graph {
            n: 3,
            neighbors,
            total_weight: 3.0 * weight,
        }
    }

    #[test]
    fn single_community_has_zero_modularity() {
        // True Newman–Girvan Q puts ALL nodes in one community at
        // Q = 0 (l_c = m and d_c = 2m, so m/m − (2m/2m)² = 0). The old
        // adjacent-pairs-only computation wrongly returned a positive value.
        let graph = triangle(1.0);
        let assignment = vec![0u32; 3];
        let q = modularity(&graph, &assignment);
        assert!(
            q.abs() < 1e-12,
            "expected ~0 modularity for all-in-one community, got {q}"
        );
    }

    #[test]
    fn modularity_matches_newman_girvan_closed_form() {
        // Two triangles joined by a weak bridge (0.1), partitioned along the
        // bridge: m = 6.1, each community has l_c = 3.0 and d_c = 6.1, so
        // Q = 2 * (3/6.1 − (6.1/12.2)²) ≈ 0.4836.
        let neighbors = vec![
            vec![(1, 1.0), (2, 1.0)],
            vec![(0, 1.0), (2, 1.0)],
            vec![(0, 1.0), (1, 1.0), (3, 0.1)],
            vec![(2, 0.1), (4, 1.0), (5, 1.0)],
            vec![(3, 1.0), (5, 1.0)],
            vec![(3, 1.0), (4, 1.0)],
        ];
        let raw: f64 = neighbors
            .iter()
            .flat_map(|v| v.iter().map(|(_, w)| w))
            .sum();
        let graph = Graph {
            n: 6,
            neighbors,
            total_weight: raw / 2.0,
        };
        let assignment = vec![0u32, 0, 0, 1, 1, 1];
        let q = modularity(&graph, &assignment);
        let expected = 2.0 * (3.0 / 6.1 - (6.1 / 12.2_f64).powi(2));
        assert!(
            (q - expected).abs() < 1e-12,
            "expected Q ≈ {expected}, got {q}"
        );
    }

    #[test]
    fn leiden_clamps_invalid_resolution() {
        // clusters --resolution NaN/inf/-1 must degrade to the standard
        // (resolution = 1.0) partition instead of producing garbage.
        let graph = triangle(1.0);
        let baseline = leiden(&graph, 1.0, 100);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 0.0] {
            let result = leiden(&graph, bad, 100);
            assert_eq!(
                result.assignment, baseline.assignment,
                "resolution {bad} must clamp to 1.0"
            );
            assert!(result.modularity.is_finite());
        }
    }

    #[test]
    fn each_own_community_has_zero_modularity() {
        let graph = triangle(1.0);
        let assignment = vec![0u32, 1, 2];
        let q = modularity(&graph, &assignment);
        assert!(
            q <= 0.0,
            "expected non-positive modularity for each-in-own community, got {q}"
        );
    }

    #[test]
    fn leiden_finds_two_clusters() {
        // Two triangles (0-1-2 and 3-4-5) connected by a weak bridge 2-3.
        let neighbors = vec![
            vec![(1, 1.0), (2, 1.0)],           // 0
            vec![(0, 1.0), (2, 1.0)],           // 1
            vec![(0, 1.0), (1, 1.0), (3, 0.1)], // 2
            vec![(2, 0.1), (4, 1.0), (5, 1.0)], // 3
            vec![(3, 1.0), (5, 1.0)],           // 4
            vec![(3, 1.0), (4, 1.0)],           // 5
        ];
        // total_weight: 3 + 3 + 0.1 = 6.1 (each undirected edge counted once here we count per
        // direction, so bridge adds 0.1*2 = 0.2; triangles 3*2=6 edges each side -> 6.0+0.2=6.2)
        // Actually count by summing all neighbor weights and dividing by 2.
        let raw: f64 = neighbors
            .iter()
            .flat_map(|v| v.iter().map(|(_, w)| w))
            .sum();
        let graph = Graph {
            n: 6,
            neighbors,
            total_weight: raw / 2.0,
        };

        let result = leiden(&graph, 1.0, 100);

        assert_eq!(result.assignment.len(), 6);

        // Group 0-1-2 should be in the same community.
        assert_eq!(
            result.assignment[0], result.assignment[1],
            "0 and 1 should cluster together"
        );
        assert_eq!(
            result.assignment[1], result.assignment[2],
            "1 and 2 should cluster together"
        );

        // Group 3-4-5 should be in the same community.
        assert_eq!(
            result.assignment[3], result.assignment[4],
            "3 and 4 should cluster together"
        );
        assert_eq!(
            result.assignment[4], result.assignment[5],
            "4 and 5 should cluster together"
        );

        // The two groups must differ.
        assert_ne!(
            result.assignment[0], result.assignment[3],
            "the two triangles should be in different communities"
        );

        assert!(
            result.modularity > 0.3,
            "expected modularity > 0.3, got {}",
            result.modularity
        );
    }

    #[test]
    fn leiden_handles_empty_graph() {
        let graph = Graph {
            n: 0,
            neighbors: vec![],
            total_weight: 0.0,
        };
        let result = leiden(&graph, 1.0, 10);
        assert!(result.assignment.is_empty());
        assert!(result.communities.is_empty());
    }

    #[test]
    fn leiden_handles_disconnected_nodes() {
        // 3 nodes, no edges.
        let graph = Graph {
            n: 3,
            neighbors: vec![vec![], vec![], vec![]],
            total_weight: 0.0,
        };
        let result = leiden(&graph, 1.0, 10);
        assert_eq!(result.assignment.len(), 3);
        // Each node should be in its own community (no edges to attract them).
        assert_ne!(result.assignment[0], result.assignment[1]);
        assert_ne!(result.assignment[1], result.assignment[2]);
        assert_ne!(result.assignment[0], result.assignment[2]);
        assert_eq!(result.communities.len(), 3);
    }

    #[test]
    fn leiden_low_resolution_produces_finite_values() {
        // Two triangles connected by a weak bridge.
        let neighbors = vec![
            vec![(1, 1.0), (2, 1.0)],
            vec![(0, 1.0), (2, 1.0)],
            vec![(0, 1.0), (1, 1.0), (3, 0.1)],
            vec![(2, 0.1), (4, 1.0), (5, 1.0)],
            vec![(3, 1.0), (5, 1.0)],
            vec![(3, 1.0), (4, 1.0)],
        ];
        let graph = Graph {
            n: 6,
            neighbors,
            total_weight: 6.1,
        };
        // Test with different resolution values including the new defaults.
        for &res in &[0.3, 0.5, 1.0, 2.0] {
            let result = leiden(&graph, res, 100);
            assert!(
                result.modularity.is_finite(),
                "modularity should be finite at resolution={res}, got {}",
                result.modularity
            );
            for c in &result.communities {
                assert!(
                    c.cohesion.is_finite(),
                    "cohesion should be finite at resolution={res}, got {}",
                    c.cohesion
                );
            }
        }
    }

    /// Deterministic permutation helper: a tiny LCG-driven Fisher-Yates.
    fn shuffled<T: Clone>(items: &[T], seed: u64) -> Vec<T> {
        let mut v = items.to_vec();
        let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        for i in (1..v.len()).rev() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let j = ((state >> 33) as usize) % (i + 1);
            v.swap(i, j);
        }
        v
    }

    /// nw-958: the same (uid, edge) set in any order yields an identical graph
    /// and identical `leiden` output, ids included.
    #[test]
    fn canonical_graph_and_leiden_ignore_input_order() {
        // Four 5-cliques in a ring joined by borderline bridges, with parallel
        // edges of differing weights (float-sum order) and both directions.
        let uid = |i: usize| format!("n{i:03}");
        let mut uids: Vec<String> = (0..20).map(uid).collect();
        let mut edges: Vec<(String, String, f64)> = Vec::new();
        for g in 0..4 {
            for a in 0..5 {
                for b in (a + 1)..5 {
                    edges.push((uid(g * 5 + a), uid(g * 5 + b), 0.1 + 0.07 * (a + b) as f64));
                    edges.push((uid(g * 5 + b), uid(g * 5 + a), 0.3));
                }
            }
            edges.push((uid(g * 5 + 4), uid(((g + 1) % 4) * 5), 0.3));
            edges.push((uid(g * 5 + 4), uid(((g + 1) % 4) * 5), 0.1));
        }
        let build = |uids: &[String], edges: &[(String, String, f64)]| {
            let refs: Vec<&str> = uids.iter().map(String::as_str).collect();
            let canon = canonical_graph(
                &refs,
                edges.iter().map(|(a, b, w)| (a.as_str(), b.as_str(), *w)),
            );
            let ids: Vec<String> = canon.order.iter().map(|&i| uids[i].clone()).collect();
            let res = leiden(&canon.graph, 1.0, 100);
            (ids, canon.graph, res)
        };
        let (ids0, g0, r0) = build(&uids, &edges);
        let mut sorted = ids0.clone();
        sorted.sort();
        assert_eq!(ids0, sorted, "nodes are in uid order");
        for seed in 1..=5u64 {
            let su = shuffled(&uids, seed);
            let se = shuffled(&edges, seed + 100);
            let (ids, g, r) = build(&su, &se);
            assert_eq!(ids, ids0);
            assert_eq!(g.neighbors, g0.neighbors, "seed {seed}: neighbours");
            assert_eq!(g.total_weight.to_bits(), g0.total_weight.to_bits());
            assert_eq!(r.assignment, r0.assignment, "seed {seed}: partition");
            assert_eq!(r.modularity.to_bits(), r0.modularity.to_bits());
            let c = |r: &ClusteringResult| {
                r.communities
                    .iter()
                    .map(|c| (c.id, c.members.clone(), c.cohesion.to_bits()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(c(&r), c(&r0));
        }
        uids.reverse();
        let (ids, _, r) = build(&uids, &edges);
        assert_eq!((ids, r.assignment), (ids0, r0.assignment.clone()));
    }

    /// Counts allocations made on the current thread while a test has armed
    /// it, so the fold's allocation behaviour can be asserted (nw-1017).
    struct CountingAlloc;

    thread_local! {
        static ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static ALLOCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    // SAFETY: delegates every call to `System`; the bookkeeping only touches
    // const-initialised thread-locals and never allocates.
    unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            if ARMED.with(|a| a.get()) {
                ALLOCS.with(|c| c.set(c.get() + 1));
            }
            unsafe { std::alloc::System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new: usize) -> *mut u8 {
            if ARMED.with(|a| a.get()) {
                ALLOCS.with(|c| c.set(c.get() + 1));
            }
            unsafe { std::alloc::System.realloc(ptr, layout, new) }
        }
    }

    #[global_allocator]
    static COUNTING: CountingAlloc = CountingAlloc;

    /// The pre-nw-1017 fold, kept as the reference the sort-and-fold must
    /// match bit for bit: one `BTreeMap` slot and `Vec` per distinct pair.
    fn canonical_graph_reference<'a>(
        uids: &[&str],
        edges: impl IntoIterator<Item = (&'a str, &'a str, f64)>,
    ) -> CanonicalGraph {
        let mut order: Vec<usize> = (0..uids.len()).collect();
        order.sort_by(|&a, &b| uids[a].cmp(uids[b]).then(a.cmp(&b)));
        let mut uid_to_canon: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(uids.len());
        for (canon, &orig) in order.iter().enumerate() {
            uid_to_canon.entry(uids[orig]).or_insert(canon);
        }
        let mut pairs: std::collections::BTreeMap<(usize, usize), Vec<f64>> =
            std::collections::BTreeMap::new();
        for (src, dst, w) in edges {
            if let (Some(&a), Some(&b)) = (uid_to_canon.get(src), uid_to_canon.get(dst)) {
                pairs.entry((a.min(b), a.max(b))).or_default().push(w);
            }
        }
        let n = uids.len();
        let mut neighbors: Vec<Vec<(usize, f64)>> = vec![vec![]; n];
        let mut total_weight = 0.0_f64;
        for ((a, b), mut ws) in pairs {
            ws.sort_by(f64::total_cmp);
            let w: f64 = ws.iter().sum();
            neighbors[a].push((b, w));
            neighbors[b].push((a, w));
            total_weight += w;
        }
        for list in &mut neighbors {
            list.sort_by_key(|&(j, _)| j);
        }
        CanonicalGraph {
            graph: Graph {
                n,
                neighbors,
                total_weight,
            },
            order,
        }
    }

    /// nw-1017: on a random multigraph with parallel and antiparallel edges,
    /// self-loops, duplicate uids and unknown endpoints, the sort-and-fold
    /// equals the old per-pair fold exactly, down to the float bits.
    #[test]
    fn canonical_graph_matches_the_reference_fold_bit_for_bit() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };
        for round in 0..20 {
            let n = 5 + (next() % 40) as usize;
            let mut uids: Vec<String> = (0..n).map(|i| format!("u{i:03}")).collect();
            if round % 4 == 0 {
                uids.push("u000".to_string()); // duplicate uid
            }
            let m = (next() % 600) as usize;
            let edges: Vec<(String, String, f64)> = (0..m)
                .map(|_| {
                    let a = (next() as usize) % (n + 2); // may name an unknown uid
                    let b = if next() % 8 == 0 {
                        a
                    } else {
                        (next() as usize) % n
                    };
                    // Weights of mixed magnitude make summation order visible.
                    let w = (next() % 1000) as f64 / 7.0 * 10f64.powi((next() % 7) as i32 - 3);
                    (format!("u{a:03}"), format!("u{b:03}"), w)
                })
                .collect();
            let refs: Vec<&str> = uids.iter().map(String::as_str).collect();
            let view = || {
                edges
                    .iter()
                    .map(|(a, b, w)| (a.as_str(), b.as_str(), *w))
                    .collect::<Vec<_>>()
            };
            let got = canonical_graph(&refs, view());
            let want = canonical_graph_reference(&refs, view());
            assert_eq!(got.order, want.order, "round {round}: order");
            assert_eq!(got.graph.n, want.graph.n);
            assert_eq!(
                got.graph.total_weight.to_bits(),
                want.graph.total_weight.to_bits(),
                "round {round}: total_weight"
            );
            let bits = |g: &Graph| {
                g.neighbors
                    .iter()
                    .map(|l| l.iter().map(|&(j, w)| (j, w.to_bits())).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                bits(&got.graph),
                bits(&want.graph),
                "round {round}: neighbors"
            );
        }
    }

    /// nw-1017: the fold must not allocate once per distinct node pair. With
    /// about a million distinct pairs the old map made about a million
    /// allocations; the sort-and-fold needs a bounded number (one triple
    /// buffer plus the neighbour lists' own growth).
    #[test]
    fn canonical_graph_fold_does_not_allocate_per_pair() {
        const N: usize = 1500;
        const EDGES: usize = 1_000_000;
        let uids: Vec<String> = (0..N).map(|i| format!("n{i:05}")).collect();
        let refs: Vec<&str> = uids.iter().map(String::as_str).collect();
        let mut state = 12345_u64;
        let ends: Vec<(usize, usize, f64)> = (0..EDGES)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let a = ((state >> 33) as usize) % N;
                let b = ((state >> 13) as usize) % N;
                (a, b, 0.5)
            })
            .collect();
        ALLOCS.with(|c| c.set(0));
        ARMED.with(|a| a.set(true));
        let canon = canonical_graph(&refs, ends.iter().map(|&(a, b, w)| (refs[a], refs[b], w)));
        ARMED.with(|a| a.set(false));
        let allocs = ALLOCS.with(|c| c.get());
        let pairs: usize = canon.graph.neighbors.iter().map(Vec::len).sum::<usize>() / 2;
        assert!(
            pairs > 500_000,
            "fixture must have many distinct pairs: {pairs}"
        );
        assert!(
            allocs < 50_000,
            "{allocs} allocations for {pairs} distinct pairs: the fold allocates per pair"
        );
    }

    /// Community ids are (size desc, lowest member index asc).
    #[test]
    fn leiden_ids_follow_size_then_lowest_member() {
        // Triangle {0,1,2}, pair {3,4}, triangle {5,6,7}: expect ids 0 for the
        // triangle at 0, 1 for the triangle at 5, 2 for the pair.
        let edges = [(0, 1), (1, 2), (0, 2), (3, 4), (5, 6), (6, 7), (5, 7)];
        let mut neighbors: Vec<Vec<(usize, f64)>> = vec![vec![]; 8];
        for (a, b) in edges {
            neighbors[a].push((b, 1.0));
            neighbors[b].push((a, 1.0));
        }
        let graph = Graph {
            n: 8,
            neighbors,
            total_weight: 7.0,
        };
        let r = leiden(&graph, 1.0, 100);
        assert_eq!(r.assignment, vec![0, 0, 0, 2, 2, 1, 1, 1]);
        assert_eq!(r.communities[1].members, vec![5, 6, 7]);
    }

    #[test]
    fn leiden_is_deterministic_across_runs() {
        // nw-081 regression: a symmetric graph with several borderline nodes,
        // whose community membership depends on visit order and tie-breaking.
        // Four triangles joined in a ring by equal-weight bridges — the bridge
        // endpoints sit near delta ~= 0, so an unseeded RNG or HashMap-ordered
        // tie-break used to move them differently between runs, drifting both
        // the labels and the total count. Both a fresh `rand::rng()` and a fresh
        // HashMap RandomState differ per call, so an in-process repeat reproduces
        // the old cross-process drift. After the fix, every run is identical.
        // 4 triangles: (0,1,2)(3,4,5)(6,7,8)(9,10,11); ring bridges 2-3,5-6,8-9,11-0.
        let b = 0.3; // equal-weight bridges — deliberately borderline
        let neighbors = vec![
            vec![(1, 1.0), (2, 1.0), (11, b)],  // 0
            vec![(0, 1.0), (2, 1.0)],           // 1
            vec![(0, 1.0), (1, 1.0), (3, b)],   // 2
            vec![(2, b), (4, 1.0), (5, 1.0)],   // 3
            vec![(3, 1.0), (5, 1.0)],           // 4
            vec![(3, 1.0), (4, 1.0), (6, b)],   // 5
            vec![(5, b), (7, 1.0), (8, 1.0)],   // 6
            vec![(6, 1.0), (8, 1.0)],           // 7
            vec![(6, 1.0), (7, 1.0), (9, b)],   // 8
            vec![(8, b), (10, 1.0), (11, 1.0)], // 9
            vec![(9, 1.0), (11, 1.0)],          // 10
            vec![(9, 1.0), (10, 1.0), (0, b)],  // 11
        ];
        let raw: f64 = neighbors
            .iter()
            .flat_map(|v| v.iter().map(|(_, w)| w))
            .sum();
        let make = || Graph {
            n: 12,
            neighbors: neighbors.clone(),
            total_weight: raw / 2.0,
        };

        let first = leiden(&make(), 1.0, 100);
        for run in 0..5 {
            let again = leiden(&make(), 1.0, 100);
            assert_eq!(
                first.assignment, again.assignment,
                "run {run}: per-node cluster labels must be identical across runs"
            );
            assert_eq!(
                first.communities.len(),
                again.communities.len(),
                "run {run}: cluster_count must be identical across runs"
            );
        }
    }
}
