//! Criterion micro- and macro-benchmarks for `rust-graph-db` (6 groups / 25 benchmarks):
//! 1. Single and batch (`10k`) node & edge writes
//! 2. Property `SET` (update) and `DETACH DELETE` speed
//! 3. 1-hop, 2-hop, 3-hop, filtered `MATCH ... WHERE`, range index seek, and prepared 1-hop traversal latency
//! 4. Advanced Cypher (`OPTIONAL MATCH`+`COALESCE`, `WITH`+aggregation, `UNWIND`+`CASE`, `shortestPath`, `allShortestPaths`, `REDUCE`+map projection, `MERGE` upsert)
//! 5. Built-in graph algorithms (`CALL algo.pageRank`, `CALL algo.connectedComponents`)
//! 6. WAL `fsync=on` (`SyncMode::Fsync`) vs. `fsync=off` (`SyncMode::Buffered`) write cost & WAL compaction
//!
//! Note: `iter_batched` routines return owned `InMemoryGraphStore` / `TempDir` values and
//! `cypher_merge_upsert_10k` uses `iter_custom` so setup/teardown/cleanup execute *outside*
//! the timed measurement window.

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use graph_bench::scenarios::{
    all_shortest_path_params, build_edge_batch, delete_person_by_uid, populate_store,
    prepare_wal_compaction_store, prepared_1hop_params, reduce_map_projection_params,
    ALGO_CONNECTED_COMPONENTS_QUERY, ALGO_PAGERANK_QUERY, ALL_SHORTEST_PATHS_QUERY,
    PREPARED_1HOP_QUERY, RANGE_INDEX_SEEK_QUERY, REDUCE_MAP_PROJECTION_QUERY,
};
use graph_bench::workload::{SyntheticGraph, DEFAULT_SEED, MERGE_SYNTHETIC_UID_OFFSET};
use graph_core::{GraphStore, PropertyValue};
use graph_engine::QueryEngine;
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::time::{Duration, Instant};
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
            || {
                (
                    InMemoryGraphStore::new_in_memory(),
                    graph_10k.to_node_batch(),
                )
            },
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
    // Register ordered range index on `(Person, age)` strictly on the read-only traversal store.
    if let Err(err) = store.create_range_index("Person", "age") {
        panic!("create_range_index for traversals failed: {err}");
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

    // Verify Phase 3 LIMIT early-stop pushdown, filter fusion, and Phase 6 PropertyRangeSeek before entering timed loops.
    for (label, query) in [
        ("cypher_2hop_10k", q_2hop.as_str()),
        ("cypher_3hop_10k", q_3hop.as_str()),
        ("cypher_filtered_where_10k", q_filtered.as_str()),
        ("cypher_range_index_seek_10k", RANGE_INDEX_SEEK_QUERY),
    ] {
        let plan = match engine.explain(&store, query) {
            Ok(p) => p,
            Err(err) => panic!("explain {label} failed: {err}"),
        };
        let explain_text = plan.explain();
        assert!(
            explain_text.contains("[limit=100]"),
            "expected LIMIT pushdown [limit=100] for {label}:\n{explain_text}"
        );
        if label == "cypher_range_index_seek_10k" {
            assert!(
                explain_text.contains("PropertyRangeSeek"),
                "expected PropertyRangeSeek for {label}:\n{explain_text}"
            );
        }
        if label == "cypher_filtered_where_10k" {
            assert!(
                explain_text.contains("PropertyIndexSeek"),
                "expected PropertyIndexSeek for {label}:\n{explain_text}"
            );
        }
    }

    let prepared_1hop = match engine.prepare(PREPARED_1HOP_QUERY) {
        Ok(p) => p,
        Err(err) => panic!("prepare cypher_prepared_1hop_10k failed: {err}"),
    };
    let prepared_1hop_params_list = prepared_1hop_params(&graph_10k, 50);
    if let Some(first_params) = prepared_1hop_params_list.first() {
        let prep_plan = match engine.explain_prepared(&store, &prepared_1hop, first_params) {
            Ok(p) => p,
            Err(err) => panic!("explain_prepared cypher_prepared_1hop_10k failed: {err}"),
        };
        assert!(
            prep_plan.explain().contains("PropertyIndexSeek"),
            "expected PropertyIndexSeek for cypher_prepared_1hop_10k:\n{}",
            prep_plan.explain()
        );
    }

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

    group.bench_function("cypher_range_index_seek_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, RANGE_INDEX_SEEK_QUERY) {
                Ok(r) => r,
                Err(err) => panic!("cypher_range_index_seek_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_prepared_1hop_10k", |b| {
        let mut idx = 0_usize;
        b.iter(|| {
            let params = &prepared_1hop_params_list[idx % prepared_1hop_params_list.len()];
            idx = idx.wrapping_add(1);
            let res = match engine.execute_prepared(&mut store, &prepared_1hop, params) {
                Ok(r) => r,
                Err(err) => panic!("cypher_prepared_1hop_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.finish();
}

fn bench_cypher_advanced(c: &mut Criterion) {
    let graph_10k = SyntheticGraph::generate(10_000, 6, DEFAULT_SEED);
    let mut store = InMemoryGraphStore::new_in_memory();
    if let Err(err) = populate_store(&mut store, &graph_10k, true) {
        panic!("populate_store for cypher_advanced failed: {err}");
    }
    let engine = QueryEngine::new();

    // Pre-format query pools outside timed closures so formatting overhead is excluded.
    let optional_queries: Vec<String> = graph_10k
        .anchor_uids
        .iter()
        .take(50)
        .map(|&uid| {
            format!(
                "MATCH (a:Person {{uid: {uid}}}) OPTIONAL MATCH (a)-[:KNOWS]->(b:Person) WHERE b.age > 55 RETURN a.uid, coalesce(b.uid, -1) LIMIT 20"
            )
        })
        .collect();

    let q_with_agg = format!(
        "MATCH (a:Person {{city: '{}'}})-[:KNOWS]->(b:Person) WITH a.age AS age, count(b) AS deg, avg(b.score) AS avg_score WHERE deg >= 2 RETURN age, deg, avg_score ORDER BY deg DESC LIMIT 10",
        graph_10k.filter_city
    );

    let q_unwind_case = "UNWIND range(1, 200) AS x RETURN x, CASE WHEN x % 15 = 0 THEN 'fb' WHEN x % 3 = 0 THEN 'f' WHEN x % 5 = 0 THEN 'b' ELSE toString(x) END AS tag LIMIT 50";

    let sp_pairs = graph_10k.shortest_path_pairs(50);
    let sp_queries: Vec<String> = sp_pairs
        .iter()
        .map(|&(src, dst)| {
            format!(
                "MATCH (a:Person {{uid: {src}}}), (b:Person {{uid: {dst}}}), p = shortestPath((a)-[:KNOWS*1..5]->(b)) RETURN length(p)"
            )
        })
        .collect();

    let asp_params = all_shortest_path_params(&graph_10k, 50);
    let rmp_params = reduce_map_projection_params(&graph_10k, 50);

    let mut group = c.benchmark_group("cypher_advanced");
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    group.bench_function("cypher_optional_match_10k", |b| {
        let mut idx = 0_usize;
        b.iter(|| {
            let q = &optional_queries[idx % optional_queries.len()];
            idx = idx.wrapping_add(1);
            let res = match engine.execute(&mut store, q) {
                Ok(r) => r,
                Err(err) => panic!("cypher_optional_match_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_with_aggregation_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, &q_with_agg) {
                Ok(r) => r,
                Err(err) => panic!("cypher_with_aggregation_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_unwind_case", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, q_unwind_case) {
                Ok(r) => r,
                Err(err) => panic!("cypher_unwind_case failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_shortest_path_10k", |b| {
        let mut idx = 0_usize;
        b.iter(|| {
            let q = &sp_queries[idx % sp_queries.len()];
            idx = idx.wrapping_add(1);
            let res = match engine.execute(&mut store, q) {
                Ok(r) => r,
                Err(err) => panic!("cypher_shortest_path_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_all_shortest_paths_10k", |b| {
        let mut idx = 0_usize;
        b.iter(|| {
            let params = &asp_params[idx % asp_params.len()];
            idx = idx.wrapping_add(1);
            let res = match engine.execute_with_params(&mut store, ALL_SHORTEST_PATHS_QUERY, params)
            {
                Ok(r) => r,
                Err(err) => panic!("cypher_all_shortest_paths_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("cypher_reduce_map_projection_10k", |b| {
        let mut idx = 0_usize;
        b.iter(|| {
            let params = &rmp_params[idx % rmp_params.len()];
            idx = idx.wrapping_add(1);
            let res =
                match engine.execute_with_params(&mut store, REDUCE_MAP_PROJECTION_QUERY, params) {
                    Ok(r) => r,
                    Err(err) => panic!("cypher_reduce_map_projection_10k failed: {err}"),
                };
            black_box(res.rows.len());
        });
    });

    // MERGE upsert uses iter_custom so pre-formatting and synthetic-node teardown run strictly
    // outside the timed measurement window while exercising both ON MATCH and ON CREATE.
    group.sample_size(20);
    let base_synthetic = (graph_10k.nodes.len() as i64) + MERGE_SYNTHETIC_UID_OFFSET;
    let mut phase_offset = 0_usize;
    group.bench_function("cypher_merge_upsert_10k", |b| {
        b.iter_custom(|iters| {
            let n = usize::try_from(iters).unwrap_or(1);
            let mut queries = Vec::with_capacity(n);
            let mut created_uids = Vec::with_capacity(n / 2 + 1);
            let mut next_synth = base_synthetic;

            for i in 0..n {
                let uid = if (i + phase_offset) % 2 == 0 {
                    graph_10k.anchor_uids[(i / 2) % graph_10k.anchor_uids.len()]
                } else {
                    let s = next_synth;
                    next_synth += 1;
                    created_uids.push(s);
                    s
                };
                queries.push(format!(
                    "MERGE (p:Person {{uid: {uid}}}) ON CREATE SET p.age = 30, p.city = 'Ankara', p.score = 80.0 ON MATCH SET p.score = 85.0 RETURN p.uid"
                ));
            }
            phase_offset = phase_offset.wrapping_add(n);

            let start = Instant::now();
            for q in &queries {
                let res = match engine.execute(&mut store, q) {
                    Ok(r) => r,
                    Err(err) => panic!("cypher_merge_upsert_10k failed: {err}"),
                };
                black_box(res.rows.len());
            }
            let elapsed = start.elapsed();

            // Teardown: remove newly created synthetic nodes outside timing.
            for uid in created_uids {
                if let Err(err) = delete_person_by_uid(&mut store, uid) {
                    panic!("cypher_merge_upsert_10k cleanup failed: {err}");
                }
            }

            elapsed
        });
    });

    group.finish();
}

fn bench_graph_algorithms(c: &mut Criterion) {
    let graph_10k = SyntheticGraph::generate(10_000, 6, DEFAULT_SEED);
    let mut store = InMemoryGraphStore::new_in_memory();
    if let Err(err) = populate_store(&mut store, &graph_10k, false) {
        panic!("populate_store for graph_algorithms failed: {err}");
    }
    let engine = QueryEngine::new();

    // Sanity-check outputs outside timed loops.
    let pr_check = match engine.execute(&mut store, ALGO_PAGERANK_QUERY) {
        Ok(r) => r,
        Err(err) => panic!("algo_pagerank_10k pre-check failed: {err}"),
    };
    assert_eq!(pr_check.rows.len(), 10);

    let cc_check = match engine.execute(&mut store, ALGO_CONNECTED_COMPONENTS_QUERY) {
        Ok(r) => r,
        Err(err) => panic!("algo_connected_components_10k pre-check failed: {err}"),
    };
    assert_eq!(cc_check.rows.len(), 1);
    assert_eq!(cc_check.rows[0][0].as_i64(), Some(1));

    let mut group = c.benchmark_group("graph_algorithms");
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));
    group.throughput(Throughput::Elements(1));

    group.bench_function("algo_pagerank_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, ALGO_PAGERANK_QUERY) {
                Ok(r) => r,
                Err(err) => panic!("algo_pagerank_10k failed: {err}"),
            };
            black_box(res.rows.len());
        });
    });

    group.bench_function("algo_connected_components_10k", |b| {
        b.iter(|| {
            let res = match engine.execute(&mut store, ALGO_CONNECTED_COMPONENTS_QUERY) {
                Ok(r) => r,
                Err(err) => panic!("algo_connected_components_10k failed: {err}"),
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
        let mut store =
            match InMemoryGraphStore::open(StorageConfig::persistent(&path, SyncMode::Buffered)) {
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

    let expected_live = graph_10k.nodes.len().div_ceil(5);
    group.throughput(Throughput::Elements(expected_live as u64));
    group.bench_function("wal_compaction_10k", |b| {
        b.iter_batched(
            || {
                let dir = match tempdir() {
                    Ok(d) => d,
                    Err(err) => panic!("tempdir failed: {err}"),
                };
                let path = dir.path().join("compact_10k.wal");
                let (store, live) = match prepare_wal_compaction_store(&graph_10k, &path) {
                    Ok(v) => v,
                    Err(err) => panic!("wal_compaction_10k setup failed: {err}"),
                };
                (dir, store, live)
            },
            |(dir, mut store, live)| {
                let stats = match store.compact_wal() {
                    Ok(s) => s,
                    Err(err) => panic!("wal_compaction_10k failed: {err}"),
                };
                assert!(
                    stats.bytes_after < stats.bytes_before,
                    "WAL compaction did not shrink file: before={} B, after={} B",
                    stats.bytes_before,
                    stats.bytes_after
                );
                assert_eq!(stats.live_nodes, live);
                (dir, store, black_box(stats))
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
    bench_cypher_advanced,
    bench_graph_algorithms,
    bench_wal_durability
);
criterion_main!(benches);
