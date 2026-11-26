//! Criterion micro- and macro-benchmarks for `rust-graph-db`:
//! 1. Single and batch (`10k`) node & edge writes
//! 2. Property `SET` (update) and `DETACH DELETE` speed
//! 3. 1-hop, 2-hop, 3-hop, and filtered `MATCH ... WHERE ... RETURN` traversal latency
//! 4. WAL `fsync=on` (`SyncMode::Fsync`) vs. `fsync=off` (`SyncMode::Buffered`) write cost
//!
//! Note: `iter_batched` routines return owned `InMemoryGraphStore` / `TempDir` values so
//! Criterion drops them *outside* the timed window instead of measuring teardown/unlink cost.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use graph_bench::scenarios::{build_edge_batch, populate_store};
use graph_bench::workload::{SyntheticGraph, DEFAULT_SEED};
use graph_core::{GraphStore, PropertyValue};
use graph_engine::QueryEngine;
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::time::Duration;
use tempfile::tempdir;

fn bench_writes(c: &mut Criterion) {
    let graph_10k = SyntheticGraph::generate(10_000, 6, DEFAULT_SEED);

    let mut group = c.benchmark_group("writes");
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    group.throughput(Throughput::Elements(1));
    group.bench_function("single_node_write", |b| {
        let mut store = InMemoryGraphStore::new_in_memory();
        let mut idx = 0_usize;
        b.iter(|| {
            let spec = &graph_10k.nodes[idx % graph_10k.nodes.len()];
            idx = idx.wrapping_add(1);
            let (labels, props) = spec.to_labels_and_props();
            let id = match store.create_node(labels, props) {
                Ok(id) => id,
                Err(err) => panic!("single_node_write failed: {err}"),
            };
            black_box(id);
        });
    });

    group.sample_size(10);
    group.throughput(Throughput::Elements(graph_10k.nodes.len() as u64));
    group.bench_function("batch_nodes_10k", |b| {
        b.iter_batched(
            || (InMemoryGraphStore::new_in_memory(), graph_10k.to_node_batch()),
            |(mut store, batch)| {
                let ids = match store.create_nodes_batch(batch) {
                    Ok(ids) => ids,
                    Err(err) => panic!("batch_nodes_10k failed: {err}"),
                };
                // Return store + ids so Drop executes outside the timed section.
                (store, black_box(ids))
            },
            BatchSize::LargeInput,
        );
    });

    group.throughput(Throughput::Elements(graph_10k.edges.len() as u64));
    group.bench_function("batch_edges_10k", |b| {
        b.iter_batched(
            || {
                let mut store = InMemoryGraphStore::new_in_memory();
                let node_ids = match store.create_nodes_batch(graph_10k.to_node_batch()) {
                    Ok(ids) => ids,
                    Err(err) => panic!("batch_edges_10k setup failed: {err}"),
                };
                let edges = match build_edge_batch(&graph_10k, &node_ids) {
                    Ok(e) => e,
                    Err(err) => panic!("build_edge_batch failed: {err}"),
                };
                (store, edges)
            },
            |(mut store, edges)| {
                let ids = match store.create_edges_batch(edges) {
                    Ok(ids) => ids,
                    Err(err) => panic!("batch_edges_10k failed: {err}"),
                };
                (store, black_box(ids))
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

fn bench_updates_and_deletes(c: &mut Criterion) {
    let graph_10k = SyntheticGraph::generate(10_000, 6, DEFAULT_SEED);

    let mut group = c.benchmark_group("updates_and_deletes");
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    let mut store = InMemoryGraphStore::new_in_memory();
    let node_ids = match populate_store(&mut store, &graph_10k, true) {
        Ok(ids) => ids,
        Err(err) => panic!("populate_store failed: {err}"),
    };

    group.bench_function("property_set_node", |b| {
        let mut idx = 0_usize;
        b.iter(|| {
            let nid = node_ids[idx % node_ids.len()];
            let score = PropertyValue::Float(50.0 + ((idx % 50) as f64));
            idx = idx.wrapping_add(1);
            if let Err(err) = store.set_node_property(nid, "score".to_owned(), score) {
                panic!("property_set_node failed: {err}");
            }
            black_box(nid);
        });
    });

    group.sample_size(20);
    let graph_small = SyntheticGraph::generate(500, 6, DEFAULT_SEED);
    group.bench_function("detach_delete_node", |b| {
        b.iter_batched_ref(
            || {
                let mut s = InMemoryGraphStore::new_in_memory();
                let ids = match populate_store(&mut s, &graph_small, true) {
                    Ok(ids) => ids,
                    Err(err) => panic!("detach_delete setup failed: {err}"),
                };
                (s, ids[0])
            },
            |(s, target)| {
                if let Err(err) = s.detach_delete_node(*target) {
                    panic!("detach_delete_node failed: {err}");
                }
                black_box(s.node_count());
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();
}

fn bench_traversals(c: &mut Criterion) {
    let graph_10k = SyntheticGraph::generate(10_000, 6, DEFAULT_SEED);
    let mut store = InMemoryGraphStore::new_in_memory();
    if let Err(err) = populate_store(&mut store, &graph_10k, true) {
        panic!("populate_store for traversals failed: {err}");
    }
    let engine = QueryEngine::new();
    let anchor = graph_10k.anchor_uids[0];

    let q_1hop = format!("MATCH (a:Person {{uid: {anchor}}})-[:KNOWS]->(b:Person) RETURN b.uid");
    let q_2hop = format!(
        "MATCH (a:Person {{uid: {anchor}}})-[:KNOWS]->(:Person)-[:KNOWS]->(c:Person) RETURN c.uid LIMIT 100"
    );
    let q_3hop = format!(
        "MATCH (a:Person {{uid: {anchor}}})-[:KNOWS]->(:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(d:Person) RETURN d.uid LIMIT 100"
    );
    let q_filtered = format!(
        "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = '{}' AND a.age >= {} AND b.score >= {} RETURN a.uid, b.uid LIMIT 100",
        graph_10k.filter_city, graph_10k.filter_min_age, graph_10k.filter_min_score
    );

    let mut group = c.benchmark_group("traversals");
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    group.bench_function("cypher_1hop_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, &q_1hop) {
                Ok(r) => r,
                Err(err) => panic!("cypher_1hop_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_2hop_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, &q_2hop) {
                Ok(r) => r,
                Err(err) => panic!("cypher_2hop_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_3hop_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, &q_3hop) {
                Ok(r) => r,
                Err(err) => panic!("cypher_3hop_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_filtered_where_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, &q_filtered) {
                Ok(r) => r,
                Err(err) => panic!("cypher_filtered_where_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.finish();
}

fn bench_wal_durability(c: &mut Criterion) {
    let graph_10k = SyntheticGraph::generate(10_000, 6, DEFAULT_SEED);

    let mut group = c.benchmark_group("wal_durability");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(500));
    group.measurement_time(Duration::from_secs(2));

    group.throughput(Throughput::Elements(1));
    group.bench_function("wal_single_fsync_off", |b| {
        let dir = match tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let path = dir.path().join("single_buffered.wal");
        let mut store = match InMemoryGraphStore::open(StorageConfig::persistent(
            &path,
            SyncMode::Buffered,
        )) {
            Ok(s) => s,
            Err(err) => panic!("open buffered WAL failed: {err}"),
        };
        let mut idx = 0_usize;
        b.iter(|| {
            let (labels, props) =
                graph_10k.nodes[idx % graph_10k.nodes.len()].to_labels_and_props();
            idx = idx.wrapping_add(1);
            let id = match store.create_node(labels, props) {
                Ok(id) => id,
                Err(err) => panic!("wal_single_fsync_off failed: {err}"),
            };
            black_box(id);
        });
    });

    group.bench_function("wal_single_fsync_on", |b| {
        let dir = match tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let path = dir.path().join("single_fsync.wal");
        let mut store =
            match InMemoryGraphStore::open(StorageConfig::persistent(&path, SyncMode::Fsync)) {
                Ok(s) => s,
                Err(err) => panic!("open fsync WAL failed: {err}"),
            };
        let mut idx = 0_usize;
        b.iter(|| {
            let (labels, props) =
                graph_10k.nodes[idx % graph_10k.nodes.len()].to_labels_and_props();
            idx = idx.wrapping_add(1);
            let id = match store.create_node(labels, props) {
                Ok(id) => id,
                Err(err) => panic!("wal_single_fsync_on failed: {err}"),
            };
            black_box(id);
        });
    });

    group.throughput(Throughput::Elements(graph_10k.nodes.len() as u64));
    group.bench_function("wal_batch_10k_fsync_off", |b| {
        b.iter_batched(
            || {
                let dir = match tempdir() {
                    Ok(d) => d,
                    Err(err) => panic!("tempdir failed: {err}"),
                };
                let path = dir.path().join("batch_buffered.wal");
                let store = match InMemoryGraphStore::open(StorageConfig::persistent(
                    &path,
                    SyncMode::Buffered,
                )) {
                    Ok(s) => s,
                    Err(err) => panic!("open batch buffered WAL failed: {err}"),
                };
                (dir, store, graph_10k.to_node_batch())
            },
            |(dir, mut store, batch)| {
                let ids = match store.create_nodes_batch(batch) {
                    Ok(ids) => ids,
                    Err(err) => panic!("wal_batch_10k_fsync_off failed: {err}"),
                };
                // Return dir + store + ids so TempDir unlink and store Drop happen outside timing.
                (dir, store, black_box(ids))
            },
            BatchSize::LargeInput,
        );
    });

    group.bench_function("wal_batch_10k_fsync_on", |b| {
        b.iter_batched(
            || {
                let dir = match tempdir() {
                    Ok(d) => d,
                    Err(err) => panic!("tempdir failed: {err}"),
                };
                let path = dir.path().join("batch_fsync.wal");
                let store = match InMemoryGraphStore::open(StorageConfig::persistent(
                    &path,
                    SyncMode::Fsync,
                )) {
                    Ok(s) => s,
                    Err(err) => panic!("open batch fsync WAL failed: {err}"),
                };
                (dir, store, graph_10k.to_node_batch())
            },
            |(dir, mut store, batch)| {
                let ids = match store.create_nodes_batch(batch) {
                    Ok(ids) => ids,
                    Err(err) => panic!("wal_batch_10k_fsync_on failed: {err}"),
                };
                (dir, store, black_box(ids))
            },
            BatchSize::LargeInput,
        );
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_writes,
    bench_updates_and_deletes,
    bench_traversals,
    bench_wal_durability
);
criterion_main!(benches);
