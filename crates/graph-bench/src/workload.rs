//! Deterministic synthetic property-graph generator (`StdRng::seed_from_u64(42)`)
//! shared by both `rust-graph-db` and Neo4j benchmark suites.

use graph_core::{PropertyMap, PropertyValue};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;

/// Canonical deterministic RNG seed for reproducible synthetic graphs.
pub const DEFAULT_SEED: u64 = 42;

/// Offset added above `graph.nodes.len()` for synthetic `MERGE ON CREATE` UIDs so they
/// never collide with pre-populated `Person.uid` values (`0..node_count`).
pub const MERGE_SYNTHETIC_UID_OFFSET: i64 = 1_000_000;

/// Fixed city catalog (10 values => ~10% equality selectivity on `city`).
pub const CITIES: &[&str] = &[
    "Istanbul", "Ankara", "Izmir", "Berlin", "London", "Tokyo", "Austin", "Toronto", "Paris",
    "Seoul",
];

/// Benchmark execution scale (`Full` runs 10k & 100k scenarios; `Quick` is a fast smoke suite).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkloadScale {
    /// Scaled-down smoke mode for rapid iteration (`1k` / `5k`).
    Quick,
    /// Full standard matrix (`10k` / `100k`).
    Full,
}

impl WorkloadScale {
    /// Returns a human-readable label for reports.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Quick => "quick (1k / 5k smoke)",
            Self::Full => "full (10k / 100k)",
        }
    }

    /// Returns a stable machine key for `baseline.json`.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Full => "full",
        }
    }
}

/// Numeric parameters driving workload generation and sample counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadConfig {
    /// Active scale preset.
    pub scale: WorkloadScale,
    /// Deterministic RNG seed.
    pub seed: u64,
    /// Small graph node count (`10_000` in full mode, `1_000` in quick mode).
    pub small_nodes: usize,
    /// Large graph node count (`100_000` in full mode, `5_000` in quick mode).
    pub large_nodes: usize,
    /// Target average outgoing `KNOWS` degree per `Person`.
    pub avg_degree: usize,
    /// Number of single-operation write/update/delete samples.
    pub single_ops: usize,
    /// Number of single-operation WAL `fsync=on` samples (kept bounded because each calls `sync_data`).
    pub wal_single_ops: usize,
    /// Number of traversal/filter query samples measured after warm-up.
    pub query_samples: usize,
    /// Number of warm-up iterations executed before measurement.
    pub warmup_iters: usize,
    /// Number of timed batch iterations per batch scenario.
    pub batch_iters: usize,
}

impl WorkloadConfig {
    /// Builds the standard configuration for the chosen [`WorkloadScale`].
    pub const fn for_scale(scale: WorkloadScale) -> Self {
        match scale {
            WorkloadScale::Quick => Self {
                scale,
                seed: DEFAULT_SEED,
                small_nodes: 1_000,
                large_nodes: 5_000,
                avg_degree: 6,
                single_ops: 100,
                wal_single_ops: 20,
                query_samples: 20,
                warmup_iters: 2,
                batch_iters: 2,
            },
            WorkloadScale::Full => Self {
                scale,
                seed: DEFAULT_SEED,
                small_nodes: 10_000,
                large_nodes: 100_000,
                avg_degree: 6,
                single_ops: 1_000,
                wal_single_ops: 100,
                query_samples: 50,
                warmup_iters: 5,
                batch_iters: 3,
            },
        }
    }
}

/// Synthetic `:Person` node record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonSpec {
    /// Dense unique external identifier (`0..node_count`).
    pub uid: i64,
    /// Age in years (`18..=77`).
    pub age: i64,
    /// City name sampled deterministically from [`CITIES`].
    pub city: String,
    /// Floating-point score (`0.00..=100.00`).
    pub score: f64,
}

impl PersonSpec {
    /// Converts this synthetic person into `(labels, PropertyMap)` for `GraphStore`.
    pub fn to_labels_and_props(&self) -> (Vec<String>, PropertyMap) {
        let mut props = PropertyMap::new();
        props.insert("uid".to_owned(), PropertyValue::Int(self.uid));
        props.insert("age".to_owned(), PropertyValue::Int(self.age));
        props.insert("city".to_owned(), PropertyValue::String(self.city.clone()));
        props.insert("score".to_owned(), PropertyValue::Float(self.score));
        (vec!["Person".to_owned()], props)
    }

    /// Converts this synthetic person into a JSON object for Neo4j `UNWIND` batches.
    pub fn to_json_row(&self) -> Value {
        json!({
            "uid": self.uid,
            "age": self.age,
            "city": self.city,
            "score": self.score,
        })
    }
}

/// Synthetic `:KNOWS` directed edge record connecting two `Person.uid`s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowsSpec {
    /// Source `Person.uid`.
    pub src_uid: i64,
    /// Destination `Person.uid`.
    pub dst_uid: i64,
    /// Year the relationship started (`2015..=2025`).
    pub since: i64,
    /// Affinity weight (`0.1..=10.0`).
    pub weight: f64,
}

impl KnowsSpec {
    /// Converts edge attributes into a `PropertyMap` for `GraphStore`.
    pub fn to_props(&self) -> PropertyMap {
        let mut props = PropertyMap::new();
        props.insert("since".to_owned(), PropertyValue::Int(self.since));
        props.insert("weight".to_owned(), PropertyValue::Float(self.weight));
        props
    }

    /// Converts this synthetic edge into a JSON object for Neo4j `UNWIND` batches.
    pub fn to_json_row(&self) -> Value {
        json!({
            "src": self.src_uid,
            "dst": self.dst_uid,
            "since": self.since,
            "weight": self.weight,
        })
    }
}

/// Complete deterministic synthetic graph dataset ready for ingestion and traversal queries.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntheticGraph {
    /// Seed used to generate this graph.
    pub seed: u64,
    /// All generated `:Person` nodes (`uid == index`).
    pub nodes: Vec<PersonSpec>,
    /// All generated `:KNOWS` edges.
    pub edges: Vec<KnowsSpec>,
    /// Pre-selected anchor `uid`s guaranteed to have outgoing `:KNOWS` edges.
    pub anchor_uids: Vec<i64>,
    /// Filter predicate target city (`"Istanbul"`).
    pub filter_city: String,
    /// Filter predicate minimum age (`30`).
    pub filter_min_age: i64,
    /// Filter predicate minimum target score (`50.0`).
    pub filter_min_score: f64,
}

impl SyntheticGraph {
    /// Generates a deterministic property graph with `node_count` `:Person` nodes and
    /// approximately `node_count * avg_degree` `:KNOWS` edges using `StdRng::seed_from_u64(seed)`.
    ///
    /// Edge generation uses a deterministic small-world + bounded-hub degree distribution so
    /// 1-hop, 2-hop, and 3-hop traversals from `anchor_uids` exercise realistic multi-hop
    /// neighborhoods without combinatorial explosion.
    pub fn generate(node_count: usize, avg_degree: usize, seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut nodes = Vec::with_capacity(node_count);

        for idx in 0..node_count {
            let age = rng.gen_range(18_i64..=77_i64);
            let city_idx = rng.gen_range(0..CITIES.len());
            let city = CITIES
                .get(city_idx)
                .copied()
                .unwrap_or("Istanbul")
                .to_owned();
            let score = (rng.gen_range(0_u32..=10_000_u32) as f64) / 100.0;
            nodes.push(PersonSpec {
                uid: idx as i64,
                age,
                city,
                score,
            });
        }

        let estimated_edges = node_count.saturating_mul(avg_degree);
        let mut edges = Vec::with_capacity(estimated_edges);
        let mut anchor_uids = Vec::new();

        if node_count >= 2 && avg_degree > 0 {
            let max_possible = node_count - 1;
            let low = avg_degree.saturating_sub(2).max(1);
            let high = (avg_degree + 2).min(max_possible);
            let hub_deg = avg_degree.saturating_mul(2).min(max_possible);
            let mut chosen_targets: Vec<usize> = Vec::with_capacity(hub_deg);

            for src in 0..node_count {
                // ~2% moderate hubs, 98% bounded regular degree around `avg_degree`.
                let degree = if src % 50 == 0 {
                    hub_deg
                } else if low < high {
                    rng.gen_range(low..=high)
                } else {
                    low.min(max_possible)
                };

                chosen_targets.clear();
                // Guarantee deterministic forward connectivity (ring backbone) on the first edge
                // so 1-hop, 2-hop, and 3-hop paths always exist from any anchor node.
                let next_ring = (src + 1) % node_count;
                chosen_targets.push(next_ring);

                let mut attempts = 0_usize;
                let max_attempts = degree.saturating_mul(8).max(8);
                while chosen_targets.len() < degree && attempts < max_attempts {
                    attempts += 1;
                    // 70% local community window (small-world clustering), 30% uniform long-range.
                    let dst = if rng.gen_ratio(7, 10) && node_count > 64 {
                        let offset = rng.gen_range(1..=64);
                        (src + offset) % node_count
                    } else {
                        rng.gen_range(0..node_count)
                    };
                    if dst != src && !chosen_targets.contains(&dst) {
                        chosen_targets.push(dst);
                    }
                }

                if anchor_uids.len() < 256 && !chosen_targets.is_empty() {
                    // Spread anchors evenly across the graph.
                    let stride = (node_count / 256).max(1);
                    if src % stride == 0 {
                        anchor_uids.push(src as i64);
                    }
                }

                for &dst in &chosen_targets {
                    let since = rng.gen_range(2015_i64..=2025_i64);
                    let weight = (rng.gen_range(1_u32..=100_u32) as f64) / 10.0;
                    edges.push(KnowsSpec {
                        src_uid: src as i64,
                        dst_uid: dst as i64,
                        since,
                        weight,
                    });
                }
            }
        }

        if anchor_uids.is_empty() && !nodes.is_empty() {
            anchor_uids.push(0);
        }

        Self {
            seed,
            nodes,
            edges,
            anchor_uids,
            filter_city: "Istanbul".to_owned(),
            filter_min_age: 30,
            filter_min_score: 50.0,
        }
    }

    /// Returns node batch inputs ready for `GraphStore::create_nodes_batch`.
    pub fn to_node_batch(&self) -> Vec<(Vec<String>, PropertyMap)> {
        self.nodes
            .iter()
            .map(PersonSpec::to_labels_and_props)
            .collect()
    }

    /// Deterministically selects `count` `(src_uid, dst_uid)` pairs drawn from `anchor_uids`
    /// (with a ring-backbone fallback for tiny graphs) such that `dst_uid` is guaranteed
    /// reachable from `src_uid` within `1..=5` directed `:KNOWS` hops.
    pub fn shortest_path_pairs(&self, count: usize) -> Vec<(i64, i64)> {
        let n = self.nodes.len();
        if count == 0 || n < 2 || self.anchor_uids.is_empty() {
            return Vec::new();
        }

        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for edge in &self.edges {
            if let (Ok(src), Ok(dst)) =
                (usize::try_from(edge.src_uid), usize::try_from(edge.dst_uid))
            {
                if let Some(neighbors) = adj.get_mut(src) {
                    if dst < n {
                        neighbors.push(dst);
                    }
                }
            }
        }

        let mut is_anchor = vec![false; n];
        for &uid in &self.anchor_uids {
            if let Ok(idx) = usize::try_from(uid) {
                if let Some(flag) = is_anchor.get_mut(idx) {
                    *flag = true;
                }
            }
        }

        let mut seen_stamp = vec![0_u32; n];
        let mut stamp = 0_u32;
        let mut queue: VecDeque<(usize, u8)> = VecDeque::new();
        let mut pairs = Vec::with_capacity(count);

        for i in 0..count {
            let src_uid = self.anchor_uids[i % self.anchor_uids.len()];
            let Ok(src) = usize::try_from(src_uid) else {
                continue;
            };
            if src >= n {
                continue;
            }

            stamp = stamp.wrapping_add(1);
            if stamp == 0 {
                seen_stamp.fill(0);
                stamp = 1;
            }
            queue.clear();
            seen_stamp[src] = stamp;
            queue.push_back((src, 0));

            // Prefer realistic multi-hop anchor targets at depth 3..=4 before 2, 5, or 1.
            let mut anchor_by_depth: [Option<usize>; 6] = [None; 6];
            while let Some((cur, depth)) = queue.pop_front() {
                if depth >= 5 {
                    continue;
                }
                let next_depth = depth + 1;
                for &nxt in &adj[cur] {
                    if seen_stamp[nxt] == stamp {
                        continue;
                    }
                    seen_stamp[nxt] = stamp;
                    if nxt != src
                        && is_anchor[nxt]
                        && anchor_by_depth[next_depth as usize].is_none()
                    {
                        anchor_by_depth[next_depth as usize] = Some(nxt);
                    }
                    if next_depth < 5 {
                        queue.push_back((nxt, next_depth));
                    }
                }
                if anchor_by_depth[3].is_some() {
                    break;
                }
            }

            let dst = anchor_by_depth[3]
                .or(anchor_by_depth[4])
                .or(anchor_by_depth[2])
                .or(anchor_by_depth[5])
                .or(anchor_by_depth[1])
                .unwrap_or_else(|| (src + 3.min(n - 1)) % n);

            pairs.push((src as i64, dst as i64));
        }

        pairs
    }

    /// Deterministically selects `count` `(src_uid, dst_uid)` pairs drawn from `anchor_uids`
    /// (with a ring-backbone fallback for tiny graphs) such that `dst_uid` is guaranteed
    /// reachable from `src_uid` within `1..=4` directed `:KNOWS` hops for `allShortestPaths`.
    pub fn all_shortest_path_pairs(&self, count: usize) -> Vec<(i64, i64)> {
        let n = self.nodes.len();
        if count == 0 || n < 2 || self.anchor_uids.is_empty() {
            return Vec::new();
        }

        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for edge in &self.edges {
            if let (Ok(src), Ok(dst)) =
                (usize::try_from(edge.src_uid), usize::try_from(edge.dst_uid))
            {
                if let Some(neighbors) = adj.get_mut(src) {
                    if dst < n {
                        neighbors.push(dst);
                    }
                }
            }
        }

        let mut is_anchor = vec![false; n];
        for &uid in &self.anchor_uids {
            if let Ok(idx) = usize::try_from(uid) {
                if let Some(flag) = is_anchor.get_mut(idx) {
                    *flag = true;
                }
            }
        }

        let mut seen_stamp = vec![0_u32; n];
        let mut stamp = 0_u32;
        let mut queue: VecDeque<(usize, u8)> = VecDeque::new();
        let mut pairs = Vec::with_capacity(count);

        for i in 0..count {
            let src_uid = self.anchor_uids[i % self.anchor_uids.len()];
            let Ok(src) = usize::try_from(src_uid) else {
                continue;
            };
            if src >= n {
                continue;
            }

            stamp = stamp.wrapping_add(1);
            if stamp == 0 {
                seen_stamp.fill(0);
                stamp = 1;
            }
            queue.clear();
            seen_stamp[src] = stamp;
            queue.push_back((src, 0));

            // Strictly bound search depth to 1..=4 hops so `allShortestPaths(*1..4)` always matches.
            let mut anchor_by_depth: [Option<usize>; 5] = [None; 5];
            while let Some((cur, depth)) = queue.pop_front() {
                if depth >= 4 {
                    continue;
                }
                let next_depth = depth + 1;
                for &nxt in &adj[cur] {
                    if seen_stamp[nxt] == stamp {
                        continue;
                    }
                    seen_stamp[nxt] = stamp;
                    if nxt != src
                        && is_anchor[nxt]
                        && anchor_by_depth[next_depth as usize].is_none()
                    {
                        anchor_by_depth[next_depth as usize] = Some(nxt);
                    }
                    if next_depth < 4 {
                        queue.push_back((nxt, next_depth));
                    }
                }
                if anchor_by_depth[3].is_some() {
                    break;
                }
            }

            let dst = anchor_by_depth[3]
                .or(anchor_by_depth[2])
                .or(anchor_by_depth[4])
                .or(anchor_by_depth[1])
                .unwrap_or_else(|| (src + 3.min(n - 1)) % n);

            pairs.push((src as i64, dst as i64));
        }

        pairs
    }

    /// Generates `count` deterministic `Person.uid` inputs for `MERGE` upsert benchmarking,
    /// alternating existing `anchor_uids` (`ON MATCH`) and fresh synthetic UIDs (`ON CREATE`).
    ///
    /// Returns `(all_uids, created_synthetic_uids)` so callers can cleanly remove synthetic
    /// nodes after timed measurements.
    pub fn merge_upsert_uids(&self, count: usize) -> (Vec<i64>, Vec<i64>) {
        if count == 0 || self.anchor_uids.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let base_synthetic = (self.nodes.len() as i64) + MERGE_SYNTHETIC_UID_OFFSET;
        let mut all_uids = Vec::with_capacity(count);
        let mut created_uids = Vec::with_capacity(count / 2 + 1);
        for i in 0..count {
            if i % 2 == 0 {
                let existing = self.anchor_uids[(i / 2) % self.anchor_uids.len()];
                all_uids.push(existing);
            } else {
                let synthetic = base_synthetic + ((i / 2) as i64);
                all_uids.push(synthetic);
                created_uids.push(synthetic);
            }
        }
        (all_uids, created_uids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generator_is_strictly_deterministic_for_same_seed() {
        let g1 = SyntheticGraph::generate(500, 6, DEFAULT_SEED);
        let g2 = SyntheticGraph::generate(500, 6, DEFAULT_SEED);
        assert_eq!(g1, g2);
        assert_eq!(g1.nodes.len(), 500);
        assert!(!g1.edges.is_empty());
        assert!(!g1.anchor_uids.is_empty());

        // Average degree should stay near target (6 +/- 1.5).
        let avg_deg = (g1.edges.len() as f64) / (g1.nodes.len() as f64);
        assert!((4.5..=7.5).contains(&avg_deg));

        // Verify no self-loops and valid uid bounds.
        for edge in &g1.edges {
            assert_ne!(edge.src_uid, edge.dst_uid);
            assert!((0..500).contains(&edge.src_uid));
            assert!((0..500).contains(&edge.dst_uid));
        }
    }

    #[test]
    fn full_scale_generates_10k_and_100k_node_counts() {
        let cfg = WorkloadConfig::for_scale(WorkloadScale::Full);
        assert_eq!(cfg.small_nodes, 10_000);
        assert_eq!(cfg.large_nodes, 100_000);

        let g10k = SyntheticGraph::generate(cfg.small_nodes, cfg.avg_degree, cfg.seed);
        assert_eq!(g10k.nodes.len(), 10_000);
        assert!(g10k.edges.len() >= 50_000);
        assert!(!g10k.anchor_uids.is_empty());
    }

    #[test]
    fn person_and_knows_convert_to_core_props_and_json() {
        let g = SyntheticGraph::generate(10, 3, DEFAULT_SEED);
        let Some(person) = g.nodes.first() else {
            panic!("expected at least one node");
        };
        let (labels, props) = person.to_labels_and_props();
        assert_eq!(labels, vec!["Person"]);
        assert_eq!(props.get("uid"), Some(&PropertyValue::Int(0)));
        assert!(props.contains_key("age"));
        assert!(props.contains_key("city"));
        assert!(props.contains_key("score"));

        let row = person.to_json_row();
        assert_eq!(row.get("uid").and_then(Value::as_i64), Some(0));

        let Some(edge) = g.edges.first() else {
            panic!("expected at least one edge");
        };
        let eprops = edge.to_props();
        assert!(eprops.contains_key("since"));
        assert!(eprops.contains_key("weight"));
        let erow = edge.to_json_row();
        assert_eq!(erow.get("src").and_then(Value::as_i64), Some(edge.src_uid));
    }

    #[test]
    fn shortest_path_pairs_and_merge_uids_are_deterministic_and_valid() {
        let g = SyntheticGraph::generate(500, 6, DEFAULT_SEED);
        let pairs_a = g.shortest_path_pairs(25);
        let pairs_b = g.shortest_path_pairs(25);
        assert_eq!(pairs_a, pairs_b);
        assert_eq!(pairs_a.len(), 25);
        for &(src, dst) in &pairs_a {
            assert_ne!(src, dst);
            assert!(g.anchor_uids.contains(&src));
            assert!(g.anchor_uids.contains(&dst));
        }

        let asp_a = g.all_shortest_path_pairs(25);
        let asp_b = g.all_shortest_path_pairs(25);
        assert_eq!(asp_a, asp_b);
        assert_eq!(asp_a.len(), 25);
        for &(src, dst) in &asp_a {
            assert_ne!(src, dst);
            assert!(g.anchor_uids.contains(&src));
            assert!(g.anchor_uids.contains(&dst));
        }

        let (all_uids, created_uids) = g.merge_upsert_uids(20);
        assert_eq!(all_uids.len(), 20);
        assert_eq!(created_uids.len(), 10);
        for (idx, &uid) in all_uids.iter().enumerate() {
            if idx % 2 == 0 {
                assert!((0..500).contains(&uid));
            } else {
                assert!(uid >= 500 + MERGE_SYNTHETIC_UID_OFFSET);
                assert!(created_uids.contains(&uid));
            }
        }
    }
}
