//! Local `rust-graph-db` benchmark scenarios covering all 4 required families:
//! 1. Single and batch (`10k`, `100k`) node & edge writes (`ops/sec`, `p50`/`p95`/`p99`)
//! 2. Property `SET` (update) and `DETACH DELETE` speed
//! 3. 1-hop, 2-hop, 3-hop, and filtered `MATCH ... WHERE ... RETURN` traversal latency
//! 4. WAL `fsync=on` (`SyncMode::Fsync`) vs. `fsync=off` (`SyncMode::Buffered`) write cost

use crate::report::ScenarioRecord;
use crate::stats::{LatencyCollector, MetricSummary};
use crate::workload::{SyntheticGraph, WorkloadConfig};
use graph_core::{GraphStore, NodeId, PropertyValue};
use graph_engine::QueryEngine;
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::collections::BTreeMap;
use std::time::Instant;
use tempfile::tempdir;

/// Populates an [`InMemoryGraphStore`] with the nodes and edges of `graph` and
/// optionally creates secondary property indexes on `(:Person {uid})` and `(:Person {city})`.
///
/// Returns the assigned [`NodeId`] vector aligned by `Person.uid` index (`0..nodes.len()`).
pub fn populate_store(
    store: &mut InMemoryGraphStore,
    graph: &SyntheticGraph,
    with_property_indexes: bool,
) -> Result<Vec<NodeId>, String> {
    if with_property_indexes {
        store.create_property_index("Person", "uid");
        store.create_property_index("Person", "city");
    }

    let node_ids = store
        .create_nodes_batch(graph.to_node_batch())
        .map_err(|err| format!("failed to populate nodes: {err}"))?;

    let edge_batch = build_edge_batch(graph, &node_ids)?;
    store
        .create_edges_batch(edge_batch)
        .map_err(|err| format!("failed to populate edges: {err}"))?;

    Ok(node_ids)
}

/// Converts a [`SyntheticGraph`]'s edge specs into `GraphStore::create_edges_batch` inputs
/// using the dense `node_ids` returned by `create_nodes_batch`.
pub fn build_edge_batch(
    graph: &SyntheticGraph,
    node_ids: &[NodeId],
) -> Result<Vec<(NodeId, NodeId, String, graph_core::PropertyMap)>, String> {
    let mut batch = Vec::with_capacity(graph.edges.len());
    for spec in &graph.edges {
        let src = node_ids
            .get(spec.src_uid as usize)
            .copied()
            .ok_or_else(|| format!("src_uid {} out of range", spec.src_uid))?;
        let dst = node_ids
            .get(spec.dst_uid as usize)
            .copied()
            .ok_or_else(|| format!("dst_uid {} out of range", spec.dst_uid))?;
        batch.push((src, dst, "KNOWS".to_owned(), spec.to_props()));
    }
    Ok(batch)
}

/// Runs all 4 scenario families (16 scenarios total) and merges optional Neo4j metrics by ID.
pub fn run_all_scenarios(
    config: &WorkloadConfig,
    small_graph: &SyntheticGraph,
    large_graph: &SyntheticGraph,
    neo4j_metrics: &BTreeMap<String, MetricSummary>,
) -> Result<Vec<ScenarioRecord>, String> {
    let mut records = Vec::with_capacity(16);

    // Family 1 & 2: Single/batch writes, SET, DELETE
    let mut write_and_mut = run_write_and_mutation_scenarios(config, small_graph, large_graph, neo4j_metrics)?;
    records.append(&mut write_and_mut);

    // Family 3: 1-hop, 2-hop, 3-hop, and filtered MATCH ... WHERE ... RETURN via QueryEngine
    let mut query_records = run_traversal_and_query_scenarios(config, small_graph, neo4j_metrics)?;
    records.append(&mut query_records);

    // Family 4: WAL durability fsync=on vs fsync=off (single & batch)
    let mut wal_records = run_wal_scenarios(config, small_graph)?;
    records.append(&mut wal_records);

    Ok(records)
}

/// Runs single/batch (10k & 100k) node/edge writes and property `SET` / `DETACH DELETE` scenarios.
pub fn run_write_and_mutation_scenarios(
    config: &WorkloadConfig,
    small_graph: &SyntheticGraph,
    large_graph: &SyntheticGraph,
    neo4j_metrics: &BTreeMap<String, MetricSummary>,
) -> Result<Vec<ScenarioRecord>, String> {
    let mut records = Vec::with_capacity(8);

    // 1. Single node writes (in-memory)
    let single_node = bench_single_node_writes(config, small_graph)?;
    records.push(ScenarioRecord {
        id: "write_single_node".to_owned(),
        name: "Single Node Write".to_owned(),
        category: "Writes".to_owned(),
        unit_label: "op".to_owned(),
        rust_db: single_node,
        neo4j: neo4j_metrics.get("write_single_node").cloned(),
        neo4j_note: None,
    });

    // 2. Single edge writes (in-memory)
    let single_edge = bench_single_edge_writes(config, small_graph)?;
    records.push(ScenarioRecord {
        id: "write_single_edge".to_owned(),
        name: "Single Edge Write".to_owned(),
        category: "Writes".to_owned(),
        unit_label: "op".to_owned(),
        rust_db: single_edge,
        neo4j: neo4j_metrics.get("write_single_edge").cloned(),
        neo4j_note: None,
    });

    // 3. Batch small (10k full / 1k quick) node & edge writes
    let (batch_small_nodes, batch_small_edges) =
        bench_batch_writes(small_graph, config.warmup_iters.min(2), config.batch_iters)?;
    records.push(ScenarioRecord {
        id: "write_batch_nodes_10k".to_owned(),
        name: format!("Batch Node Write ({})", format_count(small_graph.nodes.len())),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_small_nodes,
        neo4j: neo4j_metrics.get("write_batch_nodes_10k").cloned(),
        neo4j_note: None,
    });
    records.push(ScenarioRecord {
        id: "write_batch_edges_10k".to_owned(),
        name: format!("Batch Edge Write ({})", format_count(small_graph.edges.len())),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_small_edges,
        neo4j: neo4j_metrics.get("write_batch_edges_10k").cloned(),
        neo4j_note: None,
    });

    // 4. Batch large (100k full / 5k quick) node & edge writes
    let (batch_large_nodes, batch_large_edges) =
        bench_batch_writes(large_graph, 1, config.batch_iters)?;
    records.push(ScenarioRecord {
        id: "write_batch_nodes_100k".to_owned(),
        name: format!("Batch Node Write ({})", format_count(large_graph.nodes.len())),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_large_nodes,
        neo4j: neo4j_metrics.get("write_batch_nodes_100k").cloned(),
        neo4j_note: None,
    });
    records.push(ScenarioRecord {
        id: "write_batch_edges_100k".to_owned(),
        name: format!("Batch Edge Write ({})", format_count(large_graph.edges.len())),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_large_edges,
        neo4j: neo4j_metrics.get("write_batch_edges_100k").cloned(),
        neo4j_note: None,
    });

    // 5. Property SET (update) and DETACH DELETE speed on indexed small graph
    let (prop_set, detach_del) = bench_property_set_and_delete(config, small_graph)?;
    records.push(ScenarioRecord {
        id: "property_set_node".to_owned(),
        name: "Property SET (Node)".to_owned(),
        category: "Updates & Deletes".to_owned(),
        unit_label: "op".to_owned(),
        rust_db: prop_set,
        neo4j: neo4j_metrics.get("property_set_node").cloned(),
        neo4j_note: None,
    });
    records.push(ScenarioRecord {
        id: "delete_node_detach".to_owned(),
        name: "DETACH DELETE (Node)".to_owned(),
        category: "Updates & Deletes".to_owned(),
        unit_label: "op".to_owned(),
        rust_db: detach_del,
        neo4j: neo4j_metrics.get("delete_node_detach").cloned(),
        neo4j_note: None,
    });

    Ok(records)
}

/// Runs 1-hop, 2-hop, 3-hop, and filtered `MATCH ... WHERE ... RETURN` Cypher queries
/// through [`QueryEngine`] against an indexed [`InMemoryGraphStore`].
pub fn run_traversal_and_query_scenarios(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
    neo4j_metrics: &BTreeMap<String, MetricSummary>,
) -> Result<Vec<ScenarioRecord>, String> {
    let mut store = InMemoryGraphStore::new_in_memory();
    populate_store(&mut store, graph, true)?;
    let engine = QueryEngine::new();

    if graph.anchor_uids.is_empty() {
        return Err("synthetic graph has no anchor_uids for traversal benchmarks".to_owned());
    }

    let hop1_queries: Vec<String> = (0..config.query_samples)
        .map(|i| {
            let uid = graph.anchor_uids[i % graph.anchor_uids.len()];
            format!("MATCH (a:Person {{uid: {uid}}})-[:KNOWS]->(b:Person) RETURN b.uid")
        })
        .collect();

    let hop2_queries: Vec<String> = (0..config.query_samples)
        .map(|i| {
            let uid = graph.anchor_uids[i % graph.anchor_uids.len()];
            format!(
                "MATCH (a:Person {{uid: {uid}}})-[:KNOWS]->(:Person)-[:KNOWS]->(c:Person) RETURN c.uid LIMIT 100"
            )
        })
        .collect();

    let hop3_queries: Vec<String> = (0..config.query_samples)
        .map(|i| {
            let uid = graph.anchor_uids[i % graph.anchor_uids.len()];
            format!(
                "MATCH (a:Person {{uid: {uid}}})-[:KNOWS]->(:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(d:Person) RETURN d.uid LIMIT 100"
            )
        })
        .collect();

    let filtered_query = format!(
        "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = '{}' AND a.age >= {} AND b.score >= {} RETURN a.uid, b.uid LIMIT 100",
        graph.filter_city, graph.filter_min_age, graph.filter_min_score
    );
    let filtered_queries: Vec<String> = vec![filtered_query; config.query_samples];

    let hop1_metric = bench_cypher_queries(&engine, &mut store, &hop1_queries, config.warmup_iters)?;
    let hop2_metric = bench_cypher_queries(&engine, &mut store, &hop2_queries, config.warmup_iters)?;
    let hop3_metric = bench_cypher_queries(&engine, &mut store, &hop3_queries, config.warmup_iters)?;
    let filtered_metric =
        bench_cypher_queries(&engine, &mut store, &filtered_queries, config.warmup_iters)?;

    let graph_label = format_count(graph.nodes.len());
    Ok(vec![
        ScenarioRecord {
            id: "query_1hop_traversal".to_owned(),
            name: format!("1-Hop Traversal ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: hop1_metric,
            neo4j: neo4j_metrics.get("query_1hop_traversal").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_2hop_traversal".to_owned(),
            name: format!("2-Hop Traversal ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: hop2_metric,
            neo4j: neo4j_metrics.get("query_2hop_traversal").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_3hop_traversal".to_owned(),
            name: format!("3-Hop Traversal ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: hop3_metric,
            neo4j: neo4j_metrics.get("query_3hop_traversal").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_filtered_where".to_owned(),
            name: format!("Filtered MATCH WHERE ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: filtered_metric,
            neo4j: neo4j_metrics.get("query_filtered_where").cloned(),
            neo4j_note: None,
        },
    ])
}

/// Runs WAL durability comparison scenarios (`SyncMode::Fsync` vs. `SyncMode::Buffered`)
/// for both single-node and batched writes.
pub fn run_wal_scenarios(
    config: &WorkloadConfig,
    small_graph: &SyntheticGraph,
) -> Result<Vec<ScenarioRecord>, String> {
    let wal_single_fsync = bench_wal_single_writes(config, small_graph, SyncMode::Fsync)?;
    let wal_single_buffered = bench_wal_single_writes(config, small_graph, SyncMode::Buffered)?;
    let wal_batch_fsync = bench_wal_batch_writes(config, small_graph, SyncMode::Fsync)?;
    let wal_batch_buffered = bench_wal_batch_writes(config, small_graph, SyncMode::Buffered)?;

    let wal_note = Some("N/A (embedded WAL)".to_owned());
    let batch_label = format_count(small_graph.nodes.len());

    Ok(vec![
        ScenarioRecord {
            id: "wal_single_fsync_on".to_owned(),
            name: "WAL Single Write (fsync=on)".to_owned(),
            category: "WAL Durability".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: wal_single_fsync,
            neo4j: None,
            neo4j_note: wal_note.clone(),
        },
        ScenarioRecord {
            id: "wal_single_fsync_off".to_owned(),
            name: "WAL Single Write (fsync=off)".to_owned(),
            category: "WAL Durability".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: wal_single_buffered,
            neo4j: None,
            neo4j_note: wal_note.clone(),
        },
        ScenarioRecord {
            id: "wal_batch_10k_fsync_on".to_owned(),
            name: format!("WAL Batch {batch_label} Nodes (fsync=on)"),
            category: "WAL Durability".to_owned(),
            unit_label: "batch".to_owned(),
            rust_db: wal_batch_fsync,
            neo4j: None,
            neo4j_note: wal_note.clone(),
        },
        ScenarioRecord {
            id: "wal_batch_10k_fsync_off".to_owned(),
            name: format!("WAL Batch {batch_label} Nodes (fsync=off)"),
            category: "WAL Durability".to_owned(),
            unit_label: "batch".to_owned(),
            rust_db: wal_batch_buffered,
            neo4j: None,
            neo4j_note: wal_note,
        },
    ])
}

fn bench_cypher_queries(
    engine: &QueryEngine,
    store: &mut InMemoryGraphStore,
    queries: &[String],
    warmup_iters: usize,
) -> Result<MetricSummary, String> {
    if queries.is_empty() {
        return Ok(MetricSummary::empty());
    }

    // Warm-up queries (CPU cache + planner/executor hot paths)
    for i in 0..warmup_iters {
        let q = &queries[i % queries.len()];
        let res = engine
            .execute(store, q)
            .map_err(|err| format!("warmup query failed (`{q}`): {err}"))?;
        std::hint::black_box(res.rows.len());
    }

    let mut collector = LatencyCollector::with_capacity(queries.len());
    for q in queries {
        let start = Instant::now();
        let res = engine
            .execute(store, q)
            .map_err(|err| format!("query failed (`{q}`): {err}"))?;
        std::hint::black_box(res.rows.len());
        collector.record_duration(start.elapsed(), 1);
    }

    Ok(collector.finish())
}

fn bench_single_node_writes(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
) -> Result<MetricSummary, String> {
    let ops = config.single_ops.min(graph.nodes.len());
    let warmup = config.warmup_iters.min(graph.nodes.len());

    let mut warm_store = InMemoryGraphStore::new_in_memory();
    for spec in graph.nodes.iter().take(warmup) {
        let (labels, props) = spec.to_labels_and_props();
        warm_store
            .create_node(labels, props)
            .map_err(|err| format!("warmup single node write failed: {err}"))?;
    }

    let prepared: Vec<_> = graph
        .nodes
        .iter()
        .take(ops)
        .map(|s| s.to_labels_and_props())
        .collect();

    let mut store = InMemoryGraphStore::new_in_memory();
    let mut collector = LatencyCollector::with_capacity(prepared.len());
    for (labels, props) in prepared {
        let start = Instant::now();
        store
            .create_node(labels, props)
            .map_err(|err| format!("single node write failed: {err}"))?;
        collector.record_duration(start.elapsed(), 1);
    }

    Ok(collector.finish())
}

fn bench_single_edge_writes(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
) -> Result<MetricSummary, String> {
    let ops = config.single_ops.min(graph.edges.len());
    let mut store = InMemoryGraphStore::new_in_memory();
    let node_ids = store
        .create_nodes_batch(graph.to_node_batch())
        .map_err(|err| format!("setup nodes for single edge write failed: {err}"))?;

    let warmup = config.warmup_iters.min(graph.edges.len());
    for spec in graph.edges.iter().take(warmup) {
        let src = node_ids
            .get(spec.src_uid as usize)
            .copied()
            .ok_or_else(|| "invalid warmup src_uid".to_owned())?;
        let dst = node_ids
            .get(spec.dst_uid as usize)
            .copied()
            .ok_or_else(|| "invalid warmup dst_uid".to_owned())?;
        store
            .create_edge(src, dst, "KNOWS".to_owned(), spec.to_props())
            .map_err(|err| format!("warmup single edge write failed: {err}"))?;
    }

    let prepared: Vec<_> = graph
        .edges
        .iter()
        .skip(warmup)
        .take(ops)
        .map(|spec| {
            let src = node_ids
                .get(spec.src_uid as usize)
                .copied()
                .ok_or_else(|| "invalid src_uid".to_owned())?;
            let dst = node_ids
                .get(spec.dst_uid as usize)
                .copied()
                .ok_or_else(|| "invalid dst_uid".to_owned())?;
            Ok((src, dst, "KNOWS".to_owned(), spec.to_props()))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let mut collector = LatencyCollector::with_capacity(prepared.len());
    for (src, dst, rel_type, props) in prepared {
        let start = Instant::now();
        store
            .create_edge(src, dst, rel_type, props)
            .map_err(|err| format!("single edge write failed: {err}"))?;
        collector.record_duration(start.elapsed(), 1);
    }

    Ok(collector.finish())
}

fn bench_batch_writes(
    graph: &SyntheticGraph,
    warmup_iters: usize,
    timed_iters: usize,
) -> Result<(MetricSummary, MetricSummary), String> {
    let iters = timed_iters.max(1);
    let mut node_col = LatencyCollector::with_capacity(iters);
    let mut edge_col = LatencyCollector::with_capacity(iters);

    for iter in 0..(warmup_iters + iters) {
        let mut store = InMemoryGraphStore::new_in_memory();
        let node_batch = graph.to_node_batch();
        let node_count = node_batch.len() as u64;

        let n_start = Instant::now();
        let node_ids = store
            .create_nodes_batch(node_batch)
            .map_err(|err| format!("batch node write failed: {err}"))?;
        let n_elapsed = n_start.elapsed();

        let edge_batch = build_edge_batch(graph, &node_ids)?;
        let edge_count = edge_batch.len() as u64;

        let e_start = Instant::now();
        store
            .create_edges_batch(edge_batch)
            .map_err(|err| format!("batch edge write failed: {err}"))?;
        let e_elapsed = e_start.elapsed();

        if iter >= warmup_iters {
            node_col.record_duration(n_elapsed, node_count);
            edge_col.record_duration(e_elapsed, edge_count);
        }
    }

    Ok((node_col.finish(), edge_col.finish()))
}

fn bench_property_set_and_delete(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
) -> Result<(MetricSummary, MetricSummary), String> {
    let mut store = InMemoryGraphStore::new_in_memory();
    let node_ids = populate_store(&mut store, graph, true)?;

    let ops = config.single_ops.min(node_ids.len());
    let warmup = config.warmup_iters.min(node_ids.len());

    for &nid in node_ids.iter().take(warmup) {
        store
            .set_node_property(nid, "score".to_owned(), PropertyValue::Float(95.0))
            .map_err(|err| format!("warmup property SET failed: {err}"))?;
    }

    let mut set_col = LatencyCollector::with_capacity(ops);
    for (idx, &nid) in node_ids.iter().take(ops).enumerate() {
        let new_score = PropertyValue::Float(50.0 + ((idx % 50) as f64));
        let start = Instant::now();
        store
            .set_node_property(nid, "score".to_owned(), new_score)
            .map_err(|err| format!("property SET failed: {err}"))?;
        set_col.record_duration(start.elapsed(), 1);
    }

    let mut del_col = LatencyCollector::with_capacity(ops);
    for &nid in node_ids.iter().take(ops) {
        let start = Instant::now();
        store
            .detach_delete_node(nid)
            .map_err(|err| format!("DETACH DELETE failed: {err}"))?;
        del_col.record_duration(start.elapsed(), 1);
    }

    Ok((set_col.finish(), del_col.finish()))
}

fn bench_wal_single_writes(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
    sync_mode: SyncMode,
) -> Result<MetricSummary, String> {
    let dir = tempdir().map_err(|err| format!("failed to create WAL tempdir: {err}"))?;
    let wal_path = dir.path().join("single.wal");
    let mut store = InMemoryGraphStore::open(StorageConfig::persistent(&wal_path, sync_mode))
        .map_err(|err| format!("failed to open WAL store: {err}"))?;

    let ops = match sync_mode {
        SyncMode::Fsync => config.wal_single_ops.min(graph.nodes.len()),
        SyncMode::Buffered => config.single_ops.min(graph.nodes.len()),
    };
    let warmup = config.warmup_iters.min(5).min(graph.nodes.len());

    for spec in graph.nodes.iter().take(warmup) {
        let (labels, props) = spec.to_labels_and_props();
        store
            .create_node(labels, props)
            .map_err(|err| format!("WAL warmup write failed: {err}"))?;
    }

    let prepared: Vec<_> = graph
        .nodes
        .iter()
        .skip(warmup)
        .take(ops)
        .map(|s| s.to_labels_and_props())
        .collect();

    let mut collector = LatencyCollector::with_capacity(prepared.len());
    for (labels, props) in prepared {
        let start = Instant::now();
        store
            .create_node(labels, props)
            .map_err(|err| format!("WAL single write failed: {err}"))?;
        collector.record_duration(start.elapsed(), 1);
    }

    store
        .flush()
        .map_err(|err| format!("WAL flush failed: {err}"))?;
    Ok(collector.finish())
}

fn bench_wal_batch_writes(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
    sync_mode: SyncMode,
) -> Result<MetricSummary, String> {
    let iters = config.batch_iters.max(1);
    let warmup = 1_usize;
    let mut collector = LatencyCollector::with_capacity(iters);

    for iter in 0..(warmup + iters) {
        let dir = tempdir().map_err(|err| format!("failed to create WAL batch tempdir: {err}"))?;
        let wal_path = dir.path().join("batch.wal");
        let mut store = InMemoryGraphStore::open(StorageConfig::persistent(&wal_path, sync_mode))
            .map_err(|err| format!("failed to open WAL batch store: {err}"))?;

        let batch = graph.to_node_batch();
        let count = batch.len() as u64;

        let start = Instant::now();
        store
            .create_nodes_batch(batch)
            .map_err(|err| format!("WAL batch write failed: {err}"))?;
        let elapsed = start.elapsed();

        store
            .flush()
            .map_err(|err| format!("WAL batch flush failed: {err}"))?;

        if iter >= warmup {
            collector.record_duration(elapsed, count);
        }
    }

    Ok(collector.finish())
}

fn format_count(n: usize) -> String {
    if n >= 1_000 && n % 1_000 == 0 {
        format!("{}k", n / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::{WorkloadScale, DEFAULT_SEED};

    #[test]
    fn all_four_scenario_families_execute_and_produce_valid_metrics() {
        let mut cfg = WorkloadConfig::for_scale(WorkloadScale::Quick);
        cfg.small_nodes = 120;
        cfg.large_nodes = 250;
        cfg.single_ops = 20;
        cfg.wal_single_ops = 5;
        cfg.query_samples = 6;
        cfg.batch_iters = 1;
        cfg.warmup_iters = 1;

        let small = SyntheticGraph::generate(cfg.small_nodes, cfg.avg_degree, DEFAULT_SEED);
        let large = SyntheticGraph::generate(cfg.large_nodes, cfg.avg_degree, DEFAULT_SEED + 1);
        let records = match run_all_scenarios(&cfg, &small, &large, &BTreeMap::new()) {
            Ok(r) => r,
            Err(err) => panic!("run_all_scenarios failed: {err}"),
        };

        assert_eq!(records.len(), 16);
        for rec in &records {
            assert!(rec.rust_db.sample_count > 0, "empty samples for {}", rec.id);
            assert!(rec.rust_db.total_ops > 0, "zero ops for {}", rec.id);
            assert!(rec.rust_db.ops_per_sec > 0.0, "zero ops/s for {}", rec.id);
            assert!(rec.rust_db.p50_us >= 0.0);
            assert!(rec.rust_db.p95_us >= rec.rust_db.p50_us);
            assert!(rec.rust_db.p99_us >= rec.rust_db.p95_us);
        }
    }

    #[test]
    fn traversal_queries_use_property_index_seek_and_return_matches() {
        let graph = SyntheticGraph::generate(200, 6, DEFAULT_SEED);
        let mut store = InMemoryGraphStore::new_in_memory();
        if let Err(err) = populate_store(&mut store, &graph, true) {
            panic!("populate_store failed: {err}");
        }

        let engine = QueryEngine::new();
        let uid = graph.anchor_uids[0];
        let q1 = format!("MATCH (a:Person {{uid: {uid}}})-[:KNOWS]->(b:Person) RETURN b.uid");
        let plan1 = match engine.explain(&store, &q1) {
            Ok(p) => p,
            Err(err) => panic!("explain 1-hop failed: {err}"),
        };
        assert!(
            plan1.explain().contains("PropertyIndexSeek"),
            "expected PropertyIndexSeek in plan:\n{}",
            plan1.explain()
        );
        let r1 = match engine.execute(&mut store, &q1) {
            Ok(r) => r,
            Err(err) => panic!("execute 1-hop failed: {err}"),
        };
        assert!(!r1.rows.is_empty());

        let qf = format!(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = '{}' AND a.age >= {} AND b.score >= {} RETURN a.uid, b.uid LIMIT 100",
            graph.filter_city, graph.filter_min_age, graph.filter_min_score
        );
        let plan_f = match engine.explain(&store, &qf) {
            Ok(p) => p,
            Err(err) => panic!("explain filtered failed: {err}"),
        };
        assert!(
            plan_f.explain().contains("PropertyIndexSeek"),
            "expected PropertyIndexSeek for city filter:\n{}",
            plan_f.explain()
        );
        let rf = match engine.execute(&mut store, &qf) {
            Ok(r) => r,
            Err(err) => panic!("execute filtered failed: {err}"),
        };
        assert!(!rf.rows.is_empty());
    }
}
