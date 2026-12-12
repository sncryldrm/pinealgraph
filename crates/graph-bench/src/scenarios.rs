//! Local `rust-graph-db` benchmark scenarios covering all 6 scenario families (28 scenarios):
//! 1. Single and batch (`10k`, `100k`) node & edge writes (`ops/sec`, `p50`/`p95`/`p99`)
//! 2. Property `SET` (update) and `DETACH DELETE` speed
//! 3. 1-hop, 2-hop, 3-hop, filtered `MATCH ... WHERE`, range index seek, and prepared 1-hop traversal latency
//! 4. Advanced Cypher (`OPTIONAL MATCH`+`COALESCE`, `WITH`+aggregation, `UNWIND`+`CASE`, `shortestPath`, `allShortestPaths`, `REDUCE`+map projection, `MERGE` upsert)
//! 5. Built-in graph algorithms (`CALL algo.pageRank`, `CALL algo.connectedComponents`)
//! 6. WAL `fsync=on` (`SyncMode::Fsync`) vs. `fsync=off` (`SyncMode::Buffered`) write cost & WAL compaction

use crate::report::ScenarioRecord;
use crate::stats::{LatencyCollector, MetricSummary};
use crate::workload::{SyntheticGraph, WorkloadConfig};
use graph_core::{GraphStore, NodeId, PropertyValue};
use graph_engine::{QueryEngine, QueryParams};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::time::Instant;
use tempfile::tempdir;

/// Parameterized Phase 5 `allShortestPaths` Cypher query shared by `rust-graph-db` and Neo4j 5 CE.
pub const ALL_SHORTEST_PATHS_QUERY: &str = "MATCH (a:Person {uid: $src}), (b:Person {uid: $dst}), p = allShortestPaths((a)-[:KNOWS*1..4]->(b)) RETURN length(p) AS hops";

/// Parameterized Phase 5 `REDUCE` + map projection Cypher query shared by `rust-graph-db` and Neo4j 5 CE.
pub const REDUCE_MAP_PROJECTION_QUERY: &str = "MATCH (a:Person {uid: $uid})-[:KNOWS]->(b:Person) WITH a, collect(b.score) AS scores RETURN a { .uid, .city, total: reduce(s = 0.0, x IN scores | s + x) } AS summary";

/// Phase 6 range-index seek Cypher query shared by `rust-graph-db` and Neo4j 5 CE.
pub const RANGE_INDEX_SEEK_QUERY: &str =
    "MATCH (p:Person) WHERE p.age >= 55 AND p.age <= 58 RETURN p.uid LIMIT 100";

/// Parameterized Phase 6 prepared 1-hop Cypher query pre-compiled once via `QueryEngine::prepare`.
pub const PREPARED_1HOP_QUERY: &str =
    "MATCH (a:Person {uid: $uid})-[:KNOWS]->(b:Person) RETURN b.uid";

/// Phase 6 PageRank graph algorithm benchmark query (`10` iterations, damping `0.85`).
pub const ALGO_PAGERANK_QUERY: &str =
    "CALL algo.pageRank('Person', 'KNOWS', 10, 0.85) YIELD node, score RETURN node.uid, score ORDER BY score DESC LIMIT 10";

/// Phase 6 Connected Components graph algorithm benchmark query.
pub const ALGO_CONNECTED_COMPONENTS_QUERY: &str =
    "CALL algo.connectedComponents('Person', 'KNOWS') YIELD componentId RETURN count(DISTINCT componentId)";

/// Pre-builds deterministic `$uid` parameter maps for [`PREPARED_1HOP_QUERY`].
pub fn prepared_1hop_params(graph: &SyntheticGraph, count: usize) -> Vec<QueryParams> {
    reduce_map_projection_params(graph, count)
}

/// Pre-builds deterministic `$src`/`$dst` parameter maps for [`ALL_SHORTEST_PATHS_QUERY`].
pub fn all_shortest_path_params(graph: &SyntheticGraph, count: usize) -> Vec<QueryParams> {
    graph
        .all_shortest_path_pairs(count)
        .into_iter()
        .map(|(src, dst)| {
            let mut params = QueryParams::new();
            params.insert("src".to_owned(), PropertyValue::Int(src));
            params.insert("dst".to_owned(), PropertyValue::Int(dst));
            params
        })
        .collect()
}

/// Pre-builds deterministic `$uid` parameter maps for [`REDUCE_MAP_PROJECTION_QUERY`].
pub fn reduce_map_projection_params(graph: &SyntheticGraph, count: usize) -> Vec<QueryParams> {
    if count == 0 || graph.anchor_uids.is_empty() {
        return Vec::new();
    }
    (0..count)
        .map(|i| {
            let uid = graph.anchor_uids[i % graph.anchor_uids.len()];
            let mut params = QueryParams::new();
            params.insert("uid".to_owned(), PropertyValue::Int(uid));
            params
        })
        .collect()
}

/// Builds a persistent WAL-backed store populated with `graph.nodes`, detach-deletes 80% of
/// nodes (`idx % 5 != 0`), flushes pending WAL frames, and returns `(store, expected_live_nodes)`.
pub fn prepare_wal_compaction_store(
    graph: &SyntheticGraph,
    wal_path: &Path,
) -> Result<(InMemoryGraphStore, usize), String> {
    let mut store =
        InMemoryGraphStore::open(StorageConfig::persistent(wal_path, SyncMode::Buffered))
            .map_err(|err| format!("failed to open WAL compaction store: {err}"))?;

    let node_ids = store
        .create_nodes_batch(graph.to_node_batch())
        .map_err(|err| format!("WAL compaction batch node insert failed: {err}"))?;

    let mut deleted = 0_usize;
    for (idx, &nid) in node_ids.iter().enumerate() {
        if idx % 5 != 0 {
            store
                .detach_delete_node(nid)
                .map_err(|err| format!("WAL compaction detach-delete failed: {err}"))?;
            deleted += 1;
        }
    }

    store
        .flush()
        .map_err(|err| format!("WAL compaction setup flush failed: {err}"))?;

    let expected_live = node_ids.len().saturating_sub(deleted);
    Ok((store, expected_live))
}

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

/// Deletes any `:Person` nodes matching `uid` via the `(:Person {uid})` secondary index.
pub fn delete_person_by_uid(store: &mut InMemoryGraphStore, uid: i64) -> Result<(), String> {
    let mut to_delete = Vec::new();
    let uid_val = PropertyValue::Int(uid);
    store.for_each_node_by_property("Person", "uid", &uid_val, &mut |nid| {
        to_delete.push(nid);
        ControlFlow::Continue(())
    });
    for nid in to_delete {
        store
            .detach_delete_node(nid)
            .map_err(|err| format!("failed to cleanup synthetic Person uid={uid}: {err}"))?;
    }
    Ok(())
}

/// Attaches containerized `rust-graph-db` Docker HTTP metrics (and N/A notes for
/// embedded-only WAL / prepared API scenarios) onto collected [`ScenarioRecord`] rows.
pub fn attach_rust_http_metrics(
    records: &mut [ScenarioRecord],
    rust_http_metrics: &BTreeMap<String, MetricSummary>,
) {
    for record in records.iter_mut() {
        if let Some(metric) = rust_http_metrics.get(&record.id) {
            record.rust_docker_http = Some(metric.clone());
            record.rust_docker_http_note = None;
        } else if record.id == "query_prepared_1hop" {
            record.rust_docker_http_note = Some("N/A (embedded prepared API)".to_owned());
        } else if record.category == "WAL Durability" {
            record.rust_docker_http_note = Some("N/A (embedded WAL)".to_owned());
        }
    }
}

/// Runs all 6 scenario families (28 scenarios total) and merges optional Neo4j metrics by ID.
pub fn run_all_scenarios(
    config: &WorkloadConfig,
    small_graph: &SyntheticGraph,
    large_graph: &SyntheticGraph,
    neo4j_metrics: &BTreeMap<String, MetricSummary>,
) -> Result<Vec<ScenarioRecord>, String> {
    let mut records = Vec::with_capacity(28);

    // Family 1 & 2: Single/batch writes, SET, DELETE
    let mut write_and_mut =
        run_write_and_mutation_scenarios(config, small_graph, large_graph, neo4j_metrics)?;
    records.append(&mut write_and_mut);

    // Family 3 & 4: Traversal/filter/range/prepared queries + Advanced Cypher scenarios via QueryEngine
    let mut query_records = run_traversal_and_query_scenarios(config, small_graph, neo4j_metrics)?;
    records.append(&mut query_records);

    // Family 5: Built-in graph algorithms (PageRank, Connected Components)
    let mut algo_records = run_graph_algorithm_scenarios(config, small_graph)?;
    records.append(&mut algo_records);

    // Family 6: WAL durability fsync=on vs fsync=off (single & batch) & compaction
    let mut wal_records = run_wal_scenarios(config, small_graph)?;
    records.append(&mut wal_records);

    // Family 7: Plugin SDK UDFs, APOC batch/label/rel helpers, and `:A|B` disjunctions
    let mut plugin_apoc_records = run_plugin_and_apoc_scenarios(config, small_graph)?;
    records.append(&mut plugin_apoc_records);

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
        rust_docker_http: None,
        rust_docker_http_note: None,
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
        rust_docker_http: None,
        rust_docker_http_note: None,
        neo4j: neo4j_metrics.get("write_single_edge").cloned(),
        neo4j_note: None,
    });

    // 3. Batch small (10k full / 1k quick) node & edge writes
    let (batch_small_nodes, batch_small_edges) =
        bench_batch_writes(small_graph, config.warmup_iters.min(2), config.batch_iters)?;
    records.push(ScenarioRecord {
        id: "write_batch_nodes_10k".to_owned(),
        name: format!(
            "Batch Node Write ({})",
            format_count(small_graph.nodes.len())
        ),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_small_nodes,
        rust_docker_http: None,
        rust_docker_http_note: None,
        neo4j: neo4j_metrics.get("write_batch_nodes_10k").cloned(),
        neo4j_note: None,
    });
    records.push(ScenarioRecord {
        id: "write_batch_edges_10k".to_owned(),
        name: format!(
            "Batch Edge Write ({})",
            format_count(small_graph.edges.len())
        ),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_small_edges,
        rust_docker_http: None,
        rust_docker_http_note: None,
        neo4j: neo4j_metrics.get("write_batch_edges_10k").cloned(),
        neo4j_note: None,
    });

    // 4. Batch large (100k full / 5k quick) node & edge writes
    let (batch_large_nodes, batch_large_edges) =
        bench_batch_writes(large_graph, 1, config.batch_iters)?;
    records.push(ScenarioRecord {
        id: "write_batch_nodes_100k".to_owned(),
        name: format!(
            "Batch Node Write ({})",
            format_count(large_graph.nodes.len())
        ),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_large_nodes,
        rust_docker_http: None,
        rust_docker_http_note: None,
        neo4j: neo4j_metrics.get("write_batch_nodes_100k").cloned(),
        neo4j_note: None,
    });
    records.push(ScenarioRecord {
        id: "write_batch_edges_100k".to_owned(),
        name: format!(
            "Batch Edge Write ({})",
            format_count(large_graph.edges.len())
        ),
        category: "Writes".to_owned(),
        unit_label: "batch".to_owned(),
        rust_db: batch_large_edges,
        rust_docker_http: None,
        rust_docker_http_note: None,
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
        rust_docker_http: None,
        rust_docker_http_note: None,
        neo4j: neo4j_metrics.get("property_set_node").cloned(),
        neo4j_note: None,
    });
    records.push(ScenarioRecord {
        id: "delete_node_detach".to_owned(),
        name: "DETACH DELETE (Node)".to_owned(),
        category: "Updates & Deletes".to_owned(),
        unit_label: "op".to_owned(),
        rust_db: detach_del,
        rust_docker_http: None,
        rust_docker_http_note: None,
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

    let optional_match_queries: Vec<String> = (0..config.query_samples)
        .map(|i| {
            let uid = graph.anchor_uids[i % graph.anchor_uids.len()];
            format!(
                "MATCH (a:Person {{uid: {uid}}}) OPTIONAL MATCH (a)-[:KNOWS]->(b:Person) WHERE b.age > 55 RETURN a.uid, coalesce(b.uid, -1) LIMIT 20"
            )
        })
        .collect();

    let with_agg_query = format!(
        "MATCH (a:Person {{city: '{}'}})-[:KNOWS]->(b:Person) WITH a.age AS age, count(b) AS deg, avg(b.score) AS avg_score WHERE deg >= 2 RETURN age, deg, avg_score ORDER BY deg DESC LIMIT 10",
        graph.filter_city
    );
    let with_agg_queries: Vec<String> = vec![with_agg_query; config.query_samples];

    let unwind_case_query = "UNWIND range(1, 200) AS x RETURN x, CASE WHEN x % 15 = 0 THEN 'fb' WHEN x % 3 = 0 THEN 'f' WHEN x % 5 = 0 THEN 'b' ELSE toString(x) END AS tag LIMIT 50".to_owned();
    let unwind_case_queries: Vec<String> = vec![unwind_case_query; config.query_samples];

    let sp_pairs = graph.shortest_path_pairs(config.query_samples);
    let shortest_path_queries: Vec<String> = sp_pairs
        .iter()
        .map(|&(src, dst)| {
            format!(
                "MATCH (a:Person {{uid: {src}}}), (b:Person {{uid: {dst}}}), p = shortestPath((a)-[:KNOWS*1..5]->(b)) RETURN length(p)"
            )
        })
        .collect();

    let hop1_metric =
        bench_cypher_queries(&engine, &mut store, &hop1_queries, config.warmup_iters)?;
    let hop2_metric =
        bench_cypher_queries(&engine, &mut store, &hop2_queries, config.warmup_iters)?;
    let hop3_metric =
        bench_cypher_queries(&engine, &mut store, &hop3_queries, config.warmup_iters)?;
    let filtered_metric =
        bench_cypher_queries(&engine, &mut store, &filtered_queries, config.warmup_iters)?;

    // Phase 6: Range index seek on `(Person, age)`.
    // Registered strictly on this query store for this scenario and dropped immediately after
    // so neither ingestion benchmarks nor mutating `query_merge_upsert` incur extra index work.
    store
        .create_range_index("Person", "age")
        .map_err(|err| format!("failed to create (Person, age) range index: {err}"))?;
    let range_plan = engine
        .explain(&store, RANGE_INDEX_SEEK_QUERY)
        .map_err(|err| format!("explain range index seek failed: {err}"))?;
    let range_explain = range_plan.explain();
    if !range_explain.contains("PropertyRangeSeek") || !range_explain.contains("[limit=100]") {
        return Err(format!(
            "expected PropertyRangeSeek and [limit=100] in range index seek plan:\n{range_explain}"
        ));
    }
    let range_queries: Vec<String> = vec![RANGE_INDEX_SEEK_QUERY.to_owned(); config.query_samples];
    let range_seek_metric =
        bench_cypher_queries(&engine, &mut store, &range_queries, config.warmup_iters)?;
    store
        .drop_range_index("Person", "age")
        .map_err(|err| format!("failed to drop (Person, age) range index: {err}"))?;

    // Phase 6: Pre-compiled PreparedQuery 1-hop traversal (compiled once outside timed loop).
    let prepared_params = prepared_1hop_params(graph, config.query_samples);
    let prepared_1hop_metric = bench_cypher_prepared_queries(
        &engine,
        &mut store,
        PREPARED_1HOP_QUERY,
        &prepared_params,
        config.warmup_iters,
    )?;

    // Advanced Cypher read-only scenarios (run before mutating MERGE upsert)
    let optional_match_metric = bench_cypher_queries(
        &engine,
        &mut store,
        &optional_match_queries,
        config.warmup_iters,
    )?;
    let with_agg_metric =
        bench_cypher_queries(&engine, &mut store, &with_agg_queries, config.warmup_iters)?;
    let unwind_case_metric = bench_cypher_queries(
        &engine,
        &mut store,
        &unwind_case_queries,
        config.warmup_iters,
    )?;
    let shortest_path_metric = bench_cypher_queries(
        &engine,
        &mut store,
        &shortest_path_queries,
        config.warmup_iters,
    )?;

    // Phase 5 parameterized Cypher read-only scenarios (run before mutating MERGE upsert)
    let asp_params = all_shortest_path_params(graph, config.query_samples);
    let all_shortest_paths_metric = bench_cypher_parameterized_queries(
        &engine,
        &mut store,
        ALL_SHORTEST_PATHS_QUERY,
        &asp_params,
        config.warmup_iters,
    )?;

    let rmp_params = reduce_map_projection_params(graph, config.query_samples);
    let reduce_map_proj_metric = bench_cypher_parameterized_queries(
        &engine,
        &mut store,
        REDUCE_MAP_PROJECTION_QUERY,
        &rmp_params,
        config.warmup_iters,
    )?;

    // Advanced Cypher mutating MERGE upsert (exercises both ON MATCH and ON CREATE + cleans up synthetic UIDs)
    let merge_upsert_metric = bench_merge_upsert_queries(
        &engine,
        &mut store,
        graph,
        config.query_samples,
        config.warmup_iters,
    )?;

    let graph_label = format_count(graph.nodes.len());
    Ok(vec![
        ScenarioRecord {
            id: "query_1hop_traversal".to_owned(),
            name: format!("1-Hop Traversal ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: hop1_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_1hop_traversal").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_2hop_traversal".to_owned(),
            name: format!("2-Hop Traversal ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: hop2_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_2hop_traversal").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_3hop_traversal".to_owned(),
            name: format!("3-Hop Traversal ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: hop3_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_3hop_traversal").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_filtered_where".to_owned(),
            name: format!("Filtered MATCH WHERE ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: filtered_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_filtered_where").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_range_index_seek".to_owned(),
            name: format!("Range Index Seek age 55..=58 ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: range_seek_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_range_index_seek").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_prepared_1hop".to_owned(),
            name: format!("Prepared 1-Hop Traversal ({graph_label} graph)"),
            category: "Traversal & Query".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: prepared_1hop_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: Some("N/A (embedded prepared API)".to_owned()),
        },
        ScenarioRecord {
            id: "query_optional_match".to_owned(),
            name: format!("OPTIONAL MATCH + COALESCE ({graph_label} graph)"),
            category: "Cypher Advanced".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: optional_match_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_optional_match").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_with_aggregation".to_owned(),
            name: format!("WITH + Aggregation ({graph_label} graph)"),
            category: "Cypher Advanced".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: with_agg_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_with_aggregation").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_unwind_case".to_owned(),
            name: "UNWIND + CASE (200 items, LIMIT 50)".to_owned(),
            category: "Cypher Advanced".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: unwind_case_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_unwind_case").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_shortest_path".to_owned(),
            name: format!("shortestPath BFS 1..5 ({graph_label} graph)"),
            category: "Cypher Advanced".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: shortest_path_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_shortest_path").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_merge_upsert".to_owned(),
            name: format!("MERGE Upsert ON CREATE/MATCH ({graph_label} graph)"),
            category: "Cypher Advanced".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: merge_upsert_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_merge_upsert").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_all_shortest_paths".to_owned(),
            name: format!("allShortestPaths BFS 1..4 ({graph_label} graph)"),
            category: "Cypher Advanced".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: all_shortest_paths_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_all_shortest_paths").cloned(),
            neo4j_note: None,
        },
        ScenarioRecord {
            id: "query_reduce_map_projection".to_owned(),
            name: format!("REDUCE + Map Projection ({graph_label} graph)"),
            category: "Cypher Advanced".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: reduce_map_proj_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: neo4j_metrics.get("query_reduce_map_projection").cloned(),
            neo4j_note: None,
        },
    ])
}

/// Runs built-in graph algorithm scenarios (`algo.pageRank`, `algo.connectedComponents`)
/// over the populated `Person`/`KNOWS` graph (`10k` full / `1k` quick).
pub fn run_graph_algorithm_scenarios(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
) -> Result<Vec<ScenarioRecord>, String> {
    let mut store = InMemoryGraphStore::new_in_memory();
    populate_store(&mut store, graph, false)?;
    let engine = QueryEngine::new();

    let algo_samples = config.query_samples.clamp(1, 10);
    let warmup = config.warmup_iters.clamp(1, 2);

    let pagerank_queries: Vec<String> = vec![ALGO_PAGERANK_QUERY.to_owned(); algo_samples];
    let pagerank_metric = bench_cypher_queries(&engine, &mut store, &pagerank_queries, warmup)?;

    let cc_queries: Vec<String> = vec![ALGO_CONNECTED_COMPONENTS_QUERY.to_owned(); algo_samples];
    let cc_metric = bench_cypher_queries(&engine, &mut store, &cc_queries, warmup)?;

    let graph_label = format_count(graph.nodes.len());
    let algo_note = Some("N/A (Neo4j CE has no GDS)".to_owned());

    Ok(vec![
        ScenarioRecord {
            id: "algo_pagerank_10k".to_owned(),
            name: format!("PageRank 10 iters ({graph_label} graph)"),
            category: "Graph Algorithms".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: pagerank_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: algo_note.clone(),
        },
        ScenarioRecord {
            id: "algo_connected_components_10k".to_owned(),
            name: format!("Connected Components ({graph_label} graph)"),
            category: "Graph Algorithms".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: cc_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: algo_note,
        },
    ])
}

/// Runs WAL durability comparison scenarios (`SyncMode::Fsync` vs. `SyncMode::Buffered`)
/// for both single-node and batched writes, plus WAL compaction after 80% delete churn.
pub fn run_wal_scenarios(
    config: &WorkloadConfig,
    small_graph: &SyntheticGraph,
) -> Result<Vec<ScenarioRecord>, String> {
    let wal_single_fsync = bench_wal_single_writes(config, small_graph, SyncMode::Fsync)?;
    let wal_single_buffered = bench_wal_single_writes(config, small_graph, SyncMode::Buffered)?;
    let wal_batch_fsync = bench_wal_batch_writes(config, small_graph, SyncMode::Fsync)?;
    let wal_batch_buffered = bench_wal_batch_writes(config, small_graph, SyncMode::Buffered)?;
    let wal_compaction = bench_wal_compaction(config, small_graph)?;

    let wal_note = Some("N/A (embedded WAL)".to_owned());
    let batch_label = format_count(small_graph.nodes.len());

    Ok(vec![
        ScenarioRecord {
            id: "wal_single_fsync_on".to_owned(),
            name: "WAL Single Write (fsync=on)".to_owned(),
            category: "WAL Durability".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: wal_single_fsync,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: wal_note.clone(),
        },
        ScenarioRecord {
            id: "wal_single_fsync_off".to_owned(),
            name: "WAL Single Write (fsync=off)".to_owned(),
            category: "WAL Durability".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: wal_single_buffered,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: wal_note.clone(),
        },
        ScenarioRecord {
            id: "wal_batch_10k_fsync_on".to_owned(),
            name: format!("WAL Batch {batch_label} Nodes (fsync=on)"),
            category: "WAL Durability".to_owned(),
            unit_label: "batch".to_owned(),
            rust_db: wal_batch_fsync,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: wal_note.clone(),
        },
        ScenarioRecord {
            id: "wal_batch_10k_fsync_off".to_owned(),
            name: format!("WAL Batch {batch_label} Nodes (fsync=off)"),
            category: "WAL Durability".to_owned(),
            unit_label: "batch".to_owned(),
            rust_db: wal_batch_buffered,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: wal_note.clone(),
        },
        ScenarioRecord {
            id: "wal_compaction_10k".to_owned(),
            name: format!("WAL Compaction {batch_label} (80% deleted)"),
            category: "WAL Durability".to_owned(),
            unit_label: "batch".to_owned(),
            rust_db: wal_compaction,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: wal_note,
        },
    ])
}

/// Runs Plugin SDK zero-clone UDF, APOC batch/label/rel, and `:A|B` label disjunction benchmarks.
pub fn run_plugin_and_apoc_scenarios(
    config: &WorkloadConfig,
    small_graph: &SyntheticGraph,
) -> Result<Vec<ScenarioRecord>, String> {
    use graph_engine::{ArgRef, EvalValue as EngEval, FnFunction, FunctionContext};
    use std::collections::BTreeMap as StdBTreeMap;

    let count = small_graph.nodes.len();
    let count_label = format_count(count);
    let batch_size = 500_usize.min(count.max(1));

    // 1. apoc.periodic.iterate batched insert workload
    let batch_iters = config.batch_iters.max(1);
    let warmup = config.warmup_iters.min(1);
    let engine = QueryEngine::new();
    let mut rows_param = Vec::with_capacity(count);
    for idx in 0..count {
        let mut m = StdBTreeMap::new();
        m.insert("uid".to_owned(), EngEval::from(idx as i64));
        rows_param.push(EngEval::Map(m));
    }
    let mut iter_params = QueryParams::new();
    iter_params.insert("rows", EngEval::List(rows_param));
    let iterate_cypher = format!(
        "CALL apoc.periodic.iterate(\
           'UNWIND $rows AS r RETURN r', \
           'UNWIND $_batch AS item CREATE (:IterNode {{uid: item.r.uid}})', \
           {{batchSize: {batch_size}, iterateList: true, params: {{rows: $rows}}}}\
         ) YIELD committedOperations RETURN committedOperations"
    );
    let mut iter_collector = LatencyCollector::with_capacity(batch_iters);
    for iter in 0..(warmup + batch_iters) {
        let mut s = InMemoryGraphStore::new_in_memory();
        let start = Instant::now();
        let res = engine
            .execute_with_params(&mut s, &iterate_cypher, &iter_params)
            .map_err(|e| format!("apoc_periodic_iterate bench failed: {e}"))?;
        let elapsed = start.elapsed();
        std::hint::black_box(res.rows.len());
        if iter >= warmup {
            iter_collector.record_duration(elapsed, count as u64);
        }
    }
    let periodic_metric = iter_collector.finish();

    // 2. Zero-clone custom CypherFunction hot loop reading NodeId directly
    let udf_count = (count * 10).max(1_000);
    let udf_label = format_count(udf_count);
    let mut udf_engine = QueryEngine::new();
    udf_engine
        .register_function(FnFunction::new(
            "bench.nodeScore",
            |ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                let Some(nid) = args.first().and_then(ArgRef::as_node_id) else {
                    return Ok(EngEval::from(0_i64));
                };
                let age = ctx
                    .store()
                    .get_node(nid)
                    .and_then(|n| n.property("age"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                Ok(EngEval::from(age + 1))
            },
        ))
        .map_err(|e| format!("register bench.nodeScore failed: {e}"))?;
    let mut store = InMemoryGraphStore::new_in_memory();
    populate_store(&mut store, small_graph, true)?;
    let udf_samples = config.query_samples.clamp(1, 5);
    let udf_queries = vec![
        "UNWIND range(1, 10) AS rep MATCH (p:Person) RETURN count(bench.nodeScore(p))".to_owned();
        udf_samples
    ];
    let udf_metric = bench_cypher_queries(&udf_engine, &mut store, &udf_queries, 1)?;

    // 3. Node label disjunction (:A|B) multi-property index seek
    for idx in 0..200_i64 {
        let label = if idx % 2 == 0 {
            "Breaker"
        } else {
            "Disconnector"
        };
        let mut p = graph_core::PropertyMap::new();
        p.insert("uid".to_owned(), graph_core::PropertyValue::Int(idx));
        store
            .create_node(vec![label.to_owned()], p)
            .map_err(|e| format!("disjunction seed failed: {e}"))?;
    }
    store.create_property_index("Breaker", "uid");
    store.create_property_index("Disconnector", "uid");
    let disj_params: Vec<QueryParams> = (0..config.query_samples.max(1))
        .map(|i| {
            let mut qp = QueryParams::new();
            qp.insert("uid", (i % 200) as i64);
            qp
        })
        .collect();
    let disj_metric = bench_cypher_prepared_queries(
        &engine,
        &mut store,
        "MATCH (n:Breaker|Disconnector {uid: $uid}) RETURN n.uid",
        &disj_params,
        config.warmup_iters.max(1),
    )?;

    // 4. APOC dynamic addLabels + create.relationship workflow
    let dyn_samples = config.query_samples.clamp(1, 10);
    let mut dyn_collector = LatencyCollector::with_capacity(dyn_samples);
    for iter in 0..(1 + dyn_samples) {
        let mut dyn_store = InMemoryGraphStore::new_in_memory();
        engine
            .execute(
                &mut dyn_store,
                "UNWIND range(1, 100) AS id CREATE (:DynSrc {id: id}), (:DynDst {id: id})",
            )
            .map_err(|e| format!("dyn seed failed: {e}"))?;
        let start = Instant::now();
        let res = engine
            .execute(
                &mut dyn_store,
                "MATCH (a:DynSrc), (b:DynDst) WHERE a.id = b.id \
                 CALL apoc.create.addLabels(a, ['Active']) YIELD node \
                 CALL apoc.create.relationship(node, 'LINKED', {w: 1}, b) YIELD rel \
                 RETURN count(rel)",
            )
            .map_err(|e| format!("apoc_dynamic_labels_and_rels failed: {e}"))?;
        let elapsed = start.elapsed();
        std::hint::black_box(res.rows.len());
        if iter >= 1 {
            dyn_collector.record_duration(elapsed, 100);
        }
    }
    let dyn_metric = dyn_collector.finish();

    let note = Some("N/A (Phase 10+ SDK/APOC)".to_owned());
    Ok(vec![
        ScenarioRecord {
            id: "apoc_periodic_iterate_10k".to_owned(),
            name: format!("apoc.periodic.iterate ({count_label} rows)"),
            category: "Plugin & APOC".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: periodic_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: note.clone(),
        },
        ScenarioRecord {
            id: "udf_hot_loop_100k".to_owned(),
            name: format!("Zero-Clone UDF Hot Loop ({udf_label} calls)"),
            category: "Plugin & APOC".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: udf_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: note.clone(),
        },
        ScenarioRecord {
            id: "node_label_disjunction_or".to_owned(),
            name: "Node Label Disjunction :Breaker|Disconnector Seek".to_owned(),
            category: "Plugin & APOC".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: disj_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: note.clone(),
        },
        ScenarioRecord {
            id: "apoc_dynamic_labels_and_rels".to_owned(),
            name: "APOC Dynamic addLabels + relationship (100 pairs)".to_owned(),
            category: "Plugin & APOC".to_owned(),
            unit_label: "op".to_owned(),
            rust_db: dyn_metric,
            rust_docker_http: None,
            rust_docker_http_note: None,
            neo4j: None,
            neo4j_note: note,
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

fn bench_cypher_parameterized_queries(
    engine: &QueryEngine,
    store: &mut InMemoryGraphStore,
    cypher: &str,
    params_list: &[QueryParams],
    warmup_iters: usize,
) -> Result<MetricSummary, String> {
    if params_list.is_empty() {
        return Ok(MetricSummary::empty());
    }

    for i in 0..warmup_iters {
        let params = &params_list[i % params_list.len()];
        let res = engine
            .execute_with_params(store, cypher, params)
            .map_err(|err| format!("warmup parameterized query failed (`{cypher}`): {err}"))?;
        std::hint::black_box(res.rows.len());
    }

    let mut collector = LatencyCollector::with_capacity(params_list.len());
    for params in params_list {
        let start = Instant::now();
        let res = engine
            .execute_with_params(store, cypher, params)
            .map_err(|err| format!("parameterized query failed (`{cypher}`): {err}"))?;
        std::hint::black_box(res.rows.len());
        collector.record_duration(start.elapsed(), 1);
    }

    Ok(collector.finish())
}

fn bench_cypher_prepared_queries(
    engine: &QueryEngine,
    store: &mut InMemoryGraphStore,
    cypher: &str,
    params_list: &[QueryParams],
    warmup_iters: usize,
) -> Result<MetricSummary, String> {
    if params_list.is_empty() {
        return Ok(MetricSummary::empty());
    }

    let prepared = engine
        .prepare(cypher)
        .map_err(|err| format!("prepare query failed (`{cypher}`): {err}"))?;

    for i in 0..warmup_iters {
        let params = &params_list[i % params_list.len()];
        let res = engine
            .execute_prepared(store, &prepared, params)
            .map_err(|err| format!("warmup prepared query failed (`{cypher}`): {err}"))?;
        std::hint::black_box(res.rows.len());
    }

    let mut collector = LatencyCollector::with_capacity(params_list.len());
    for params in params_list {
        let start = Instant::now();
        let res = engine
            .execute_prepared(store, &prepared, params)
            .map_err(|err| format!("prepared query failed (`{cypher}`): {err}"))?;
        std::hint::black_box(res.rows.len());
        collector.record_duration(start.elapsed(), 1);
    }

    Ok(collector.finish())
}

fn format_merge_upsert_query(uid: i64) -> String {
    format!(
        "MERGE (p:Person {{uid: {uid}}}) ON CREATE SET p.age = 30, p.city = 'Ankara', p.score = 80.0 ON MATCH SET p.score = 85.0 RETURN p.uid"
    )
}

fn bench_merge_upsert_queries(
    engine: &QueryEngine,
    store: &mut InMemoryGraphStore,
    graph: &SyntheticGraph,
    query_samples: usize,
    warmup_iters: usize,
) -> Result<MetricSummary, String> {
    if query_samples == 0 || graph.anchor_uids.is_empty() {
        return Ok(MetricSummary::empty());
    }

    // Warm up both ON MATCH and ON CREATE paths with throwaway synthetic UIDs, then clean up
    // before timed measurement so ON CREATE samples always insert fresh nodes.
    let warmup_base = (graph.nodes.len() as i64) + 900_000;
    let mut warmup_created = Vec::new();
    for w in 0..warmup_iters {
        let uid = if w % 2 == 0 {
            graph.anchor_uids[(w / 2) % graph.anchor_uids.len()]
        } else {
            let synthetic = warmup_base + ((w / 2) as i64);
            warmup_created.push(synthetic);
            synthetic
        };
        let q = format_merge_upsert_query(uid);
        let res = engine
            .execute(store, &q)
            .map_err(|err| format!("warmup merge query failed (`{q}`): {err}"))?;
        std::hint::black_box(res.rows.len());
    }
    for uid in warmup_created {
        delete_person_by_uid(store, uid)?;
    }

    let (all_uids, created_uids) = graph.merge_upsert_uids(query_samples);
    let queries: Vec<String> = all_uids
        .iter()
        .map(|&uid| format_merge_upsert_query(uid))
        .collect();

    let mut collector = LatencyCollector::with_capacity(queries.len());
    for q in &queries {
        let start = Instant::now();
        let res = engine
            .execute(store, q)
            .map_err(|err| format!("merge upsert query failed (`{q}`): {err}"))?;
        std::hint::black_box(res.rows.len());
        collector.record_duration(start.elapsed(), 1);
    }

    // Clean up all newly created synthetic nodes outside timed measurements.
    for uid in created_uids {
        delete_person_by_uid(store, uid)?;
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

fn bench_wal_compaction(
    config: &WorkloadConfig,
    graph: &SyntheticGraph,
) -> Result<MetricSummary, String> {
    let iters = config.batch_iters.max(1);
    let warmup = 1_usize;
    let mut collector = LatencyCollector::with_capacity(iters);

    for iter in 0..(warmup + iters) {
        let dir =
            tempdir().map_err(|err| format!("failed to create WAL compaction tempdir: {err}"))?;
        let wal_path = dir.path().join("compact.wal");
        let (mut store, expected_live) = prepare_wal_compaction_store(graph, &wal_path)?;

        let start = Instant::now();
        let stats = store
            .compact_wal()
            .map_err(|err| format!("WAL compaction failed: {err}"))?;
        let elapsed = start.elapsed();

        if stats.bytes_after >= stats.bytes_before {
            return Err(format!(
                "WAL compaction did not shrink WAL file (before={} B, after={} B)",
                stats.bytes_before, stats.bytes_after
            ));
        }
        if stats.live_nodes != expected_live {
            return Err(format!(
                "WAL compaction live_nodes mismatch: expected {expected_live}, got {}",
                stats.live_nodes
            ));
        }

        if iter >= warmup {
            collector.record_duration(elapsed, stats.live_nodes as u64);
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
    fn all_six_scenario_families_execute_and_produce_valid_metrics() {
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

        assert_eq!(records.len(), 32);
        let ids: Vec<&str> = records.iter().map(|r| r.id.as_str()).collect();
        for expected in [
            "write_single_node",
            "write_single_edge",
            "write_batch_nodes_10k",
            "write_batch_edges_10k",
            "write_batch_nodes_100k",
            "write_batch_edges_100k",
            "property_set_node",
            "delete_node_detach",
            "query_1hop_traversal",
            "query_2hop_traversal",
            "query_3hop_traversal",
            "query_filtered_where",
            "query_range_index_seek",
            "query_prepared_1hop",
            "query_optional_match",
            "query_with_aggregation",
            "query_unwind_case",
            "query_shortest_path",
            "query_merge_upsert",
            "query_all_shortest_paths",
            "query_reduce_map_projection",
            "algo_pagerank_10k",
            "algo_connected_components_10k",
            "wal_single_fsync_on",
            "wal_single_fsync_off",
            "wal_batch_10k_fsync_on",
            "wal_batch_10k_fsync_off",
            "wal_compaction_10k",
        ] {
            assert!(ids.contains(&expected), "missing scenario id `{expected}`");
        }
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
    fn traversal_queries_use_property_index_seek_limit_pushdown_and_return_matches() {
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
        let plan_f_text = plan_f.explain();
        assert!(
            plan_f_text.contains("PropertyIndexSeek"),
            "expected PropertyIndexSeek for city filter:\n{plan_f_text}"
        );
        assert!(
            plan_f_text.contains("[limit=100]") && plan_f_text.contains("[filter="),
            "expected pushed [limit=100] and fused [filter=...] in filtered plan:\n{plan_f_text}"
        );
        let rf = match engine.execute(&mut store, &qf) {
            Ok(r) => r,
            Err(err) => panic!("execute filtered failed: {err}"),
        };
        assert!(!rf.rows.is_empty());
    }

    #[test]
    fn advanced_cypher_scenarios_return_expected_results_and_cleanup_merge_nodes() {
        let graph = SyntheticGraph::generate(300, 6, DEFAULT_SEED);
        let mut store = InMemoryGraphStore::new_in_memory();
        if let Err(err) = populate_store(&mut store, &graph, true) {
            panic!("populate_store failed: {err}");
        }
        let initial_node_count = store.node_count();
        let engine = QueryEngine::new();

        // 1. OPTIONAL MATCH + COALESCE
        let opt_q = format!(
            "MATCH (a:Person {{uid: {}}}) OPTIONAL MATCH (a)-[:KNOWS]->(b:Person) WHERE b.age > 55 RETURN a.uid, coalesce(b.uid, -1) LIMIT 20",
            graph.anchor_uids[0]
        );
        let opt_res = match engine.execute(&mut store, &opt_q) {
            Ok(r) => r,
            Err(err) => panic!("optional match failed: {err}"),
        };
        assert!(!opt_res.rows.is_empty());
        assert!(opt_res.rows.len() <= 20);

        // 2. WITH + Aggregation + ORDER BY + LIMIT
        let with_q = format!(
            "MATCH (a:Person {{city: '{}'}})-[:KNOWS]->(b:Person) WITH a.age AS age, count(b) AS deg, avg(b.score) AS avg_score WHERE deg >= 2 RETURN age, deg, avg_score ORDER BY deg DESC LIMIT 10",
            graph.filter_city
        );
        let with_res = match engine.execute(&mut store, &with_q) {
            Ok(r) => r,
            Err(err) => panic!("with aggregation failed: {err}"),
        };
        assert!(!with_res.rows.is_empty());
        assert!(with_res.rows.len() <= 10);

        // 3. UNWIND + CASE
        let unwind_q = "UNWIND range(1, 200) AS x RETURN x, CASE WHEN x % 15 = 0 THEN 'fb' WHEN x % 3 = 0 THEN 'f' WHEN x % 5 = 0 THEN 'b' ELSE toString(x) END AS tag LIMIT 50";
        let unwind_res = match engine.execute(&mut store, unwind_q) {
            Ok(r) => r,
            Err(err) => panic!("unwind case failed: {err}"),
        };
        assert_eq!(unwind_res.rows.len(), 50);
        assert_eq!(unwind_res.rows[0][1].as_str(), Some("1"));
        assert_eq!(unwind_res.rows[2][1].as_str(), Some("f"));
        assert_eq!(unwind_res.rows[4][1].as_str(), Some("b"));
        assert_eq!(unwind_res.rows[14][1].as_str(), Some("fb"));

        // 4. shortestPath BFS 1..5
        let pairs = graph.shortest_path_pairs(5);
        assert_eq!(pairs.len(), 5);
        for (src, dst) in pairs {
            let sp_q = format!(
                "MATCH (a:Person {{uid: {src}}}), (b:Person {{uid: {dst}}}), p = shortestPath((a)-[:KNOWS*1..5]->(b)) RETURN length(p)"
            );
            let sp_res = match engine.execute(&mut store, &sp_q) {
                Ok(r) => r,
                Err(err) => panic!("shortestPath failed for ({src}->{dst}): {err}"),
            };
            assert_eq!(sp_res.rows.len(), 1);
            let hops = sp_res.rows[0][0].as_i64().unwrap_or(0);
            assert!(
                (1..=5).contains(&hops),
                "unexpected shortestPath hops: {hops}"
            );
        }

        // 5. Phase 5: parameterized allShortestPaths BFS 1..4
        let asp_params = all_shortest_path_params(&graph, 5);
        assert_eq!(asp_params.len(), 5);
        for params in &asp_params {
            let asp_plan =
                match engine.explain_with_params(&store, ALL_SHORTEST_PATHS_QUERY, params) {
                    Ok(p) => p,
                    Err(err) => panic!("explain_with_params allShortestPaths failed: {err}"),
                };
            assert!(
                asp_plan.explain().contains("PropertyIndexSeek"),
                "expected PropertyIndexSeek for parameterized allShortestPaths:\n{}",
                asp_plan.explain()
            );
            let asp_res =
                match engine.execute_with_params(&mut store, ALL_SHORTEST_PATHS_QUERY, params) {
                    Ok(r) => r,
                    Err(err) => panic!("allShortestPaths failed: {err}"),
                };
            assert_eq!(asp_res.columns, vec!["hops"]);
            assert!(!asp_res.rows.is_empty());
            let first_hops = asp_res.rows[0][0].as_i64().unwrap_or(0);
            assert!(
                (1..=4).contains(&first_hops),
                "unexpected allShortestPaths hops: {first_hops}"
            );
            for row in &asp_res.rows {
                assert_eq!(row[0].as_i64(), Some(first_hops));
            }
        }

        // 6. Phase 5: parameterized REDUCE + Map Projection
        let rmp_params = reduce_map_projection_params(&graph, 5);
        assert_eq!(rmp_params.len(), 5);
        for params in &rmp_params {
            let rmp_plan =
                match engine.explain_with_params(&store, REDUCE_MAP_PROJECTION_QUERY, params) {
                    Ok(p) => p,
                    Err(err) => panic!("explain_with_params REDUCE+MapProjection failed: {err}"),
                };
            assert!(
                rmp_plan.explain().contains("PropertyIndexSeek"),
                "expected PropertyIndexSeek for parameterized REDUCE+MapProjection:\n{}",
                rmp_plan.explain()
            );
            let rmp_res =
                match engine.execute_with_params(&mut store, REDUCE_MAP_PROJECTION_QUERY, params) {
                    Ok(r) => r,
                    Err(err) => panic!("REDUCE+MapProjection failed: {err}"),
                };
            assert_eq!(rmp_res.columns, vec!["summary"]);
            assert_eq!(rmp_res.rows.len(), 1);
            let Some(map) = rmp_res.rows[0][0].as_map() else {
                panic!(
                    "expected EvalValue::Map summary, got {:?}",
                    rmp_res.rows[0][0]
                );
            };
            assert_eq!(
                map.get("uid").and_then(|v| v.as_i64()),
                params.get("uid").and_then(|v| v.as_i64())
            );
            assert!(map.get("city").and_then(|v| v.as_str()).is_some());
            let total = map.get("total").and_then(|v| v.as_f64()).unwrap_or(-1.0);
            assert!(
                total >= 0.0,
                "expected non-negative reduced score total, got {total}"
            );
        }

        // 7. MERGE Upsert ON CREATE/MATCH + cleanup returns store to exact original node count
        let merge_metric = match bench_merge_upsert_queries(&engine, &mut store, &graph, 10, 2) {
            Ok(m) => m,
            Err(err) => panic!("bench_merge_upsert_queries failed: {err}"),
        };
        assert_eq!(merge_metric.sample_count, 10);
        assert_eq!(store.node_count(), initial_node_count);
    }

    #[test]
    fn wal_compaction_scenario_shrinks_wal_and_preserves_live_nodes() {
        let graph = SyntheticGraph::generate(250, 6, DEFAULT_SEED);
        let dir = match tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let wal_path = dir.path().join("compact_test.wal");
        let (mut store, expected_live) = match prepare_wal_compaction_store(&graph, &wal_path) {
            Ok(v) => v,
            Err(err) => panic!("prepare_wal_compaction_store failed: {err}"),
        };
        assert_eq!(expected_live, 50);
        assert_eq!(store.node_count(), expected_live);

        let stats = match store.compact_wal() {
            Ok(s) => s,
            Err(err) => panic!("compact_wal failed: {err}"),
        };
        assert_eq!(stats.live_nodes, expected_live);
        assert!(
            stats.bytes_after < stats.bytes_before,
            "expected compacted WAL {} B < before {} B",
            stats.bytes_after,
            stats.bytes_before
        );
        drop(store);

        let reopened = match InMemoryGraphStore::open(StorageConfig::persistent(
            &wal_path,
            SyncMode::Buffered,
        )) {
            Ok(s) => s,
            Err(err) => panic!("reopen compacted WAL failed: {err}"),
        };
        assert_eq!(reopened.node_count(), expected_live);
    }

    #[test]
    fn phase6_range_seek_prepared_and_algorithms_verify_plans_and_outputs() {
        let graph = SyntheticGraph::generate(300, 6, DEFAULT_SEED);
        let mut store = InMemoryGraphStore::new_in_memory();
        if let Err(err) = populate_store(&mut store, &graph, true) {
            panic!("populate_store failed: {err}");
        }
        if let Err(err) = store.create_range_index("Person", "age") {
            panic!("create_range_index failed: {err}");
        }

        let engine = QueryEngine::new();

        // 1. Range index seek selects PropertyRangeSeek + [limit=100] and respects bounds
        let range_plan = match engine.explain(&store, RANGE_INDEX_SEEK_QUERY) {
            Ok(p) => p,
            Err(err) => panic!("explain RANGE_INDEX_SEEK_QUERY failed: {err}"),
        };
        let range_text = range_plan.explain();
        assert!(
            range_text.contains("PropertyRangeSeek"),
            "expected PropertyRangeSeek in plan:\n{range_text}"
        );
        assert!(
            range_text.contains("[limit=100]"),
            "expected [limit=100] pushdown in plan:\n{range_text}"
        );
        let range_res = match engine.execute(&mut store, RANGE_INDEX_SEEK_QUERY) {
            Ok(r) => r,
            Err(err) => panic!("execute RANGE_INDEX_SEEK_QUERY failed: {err}"),
        };
        assert!(!range_res.rows.is_empty());
        assert!(range_res.rows.len() <= 100);
        for row in &range_res.rows {
            let Some(uid) = row[0].as_i64() else {
                panic!("expected i64 uid, got {:?}", row[0]);
            };
            let idx = match usize::try_from(uid) {
                Ok(i) => i,
                Err(err) => panic!("invalid uid {uid}: {err}"),
            };
            let age = graph.nodes[idx].age;
            assert!(
                (55..=58).contains(&age),
                "returned uid={uid} with out-of-range age={age}"
            );
        }

        // Filtered query still prefers exact PropertyIndexSeek over range index on age.
        let qf = format!(
            "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = '{}' AND a.age >= {} AND b.score >= {} RETURN a.uid, b.uid LIMIT 100",
            graph.filter_city, graph.filter_min_age, graph.filter_min_score
        );
        let qf_plan = match engine.explain(&store, &qf) {
            Ok(p) => p,
            Err(err) => panic!("explain filtered query with range index failed: {err}"),
        };
        let qf_text = qf_plan.explain();
        assert!(
            qf_text.contains("PropertyIndexSeek") && qf_text.contains("[limit=100]"),
            "expected exact PropertyIndexSeek + [limit=100] to win over range seek:\n{qf_text}"
        );

        // 2. Prepared 1-hop query uses PropertyIndexSeek and matches ad-hoc execution
        let prepared = match engine.prepare(PREPARED_1HOP_QUERY) {
            Ok(p) => p,
            Err(err) => panic!("prepare PREPARED_1HOP_QUERY failed: {err}"),
        };
        let params_list = prepared_1hop_params(&graph, 5);
        assert_eq!(params_list.len(), 5);
        for params in &params_list {
            let prep_plan = match engine.explain_prepared(&store, &prepared, params) {
                Ok(p) => p,
                Err(err) => panic!("explain_prepared failed: {err}"),
            };
            assert!(
                prep_plan.explain().contains("PropertyIndexSeek"),
                "expected PropertyIndexSeek for prepared 1-hop:\n{}",
                prep_plan.explain()
            );
            let prep_res = match engine.execute_prepared(&mut store, &prepared, params) {
                Ok(r) => r,
                Err(err) => panic!("execute_prepared failed: {err}"),
            };
            let uid = params.get("uid").and_then(|v| v.as_i64()).unwrap_or(-1);
            let adhoc_q =
                format!("MATCH (a:Person {{uid: {uid}}})-[:KNOWS]->(b:Person) RETURN b.uid");
            let adhoc_res = match engine.execute(&mut store, &adhoc_q) {
                Ok(r) => r,
                Err(err) => panic!("ad-hoc 1-hop failed: {err}"),
            };
            assert_eq!(prep_res.rows, adhoc_res.rows);
            assert!(!prep_res.rows.is_empty());
        }

        // 3. PageRank top-10 descending scores
        let pr_res = match engine.execute(&mut store, ALGO_PAGERANK_QUERY) {
            Ok(r) => r,
            Err(err) => panic!("ALGO_PAGERANK_QUERY failed: {err}"),
        };
        assert_eq!(pr_res.rows.len(), 10);
        let mut prev_score = f64::INFINITY;
        for row in &pr_res.rows {
            assert!(row[0].as_i64().is_some());
            let score = row[1].as_f64().unwrap_or(-1.0);
            assert!(score > 0.0 && score <= prev_score);
            prev_score = score;
        }

        // 4. Connected components returns 1 component (ring backbone guarantees connectivity)
        let cc_res = match engine.execute(&mut store, ALGO_CONNECTED_COMPONENTS_QUERY) {
            Ok(r) => r,
            Err(err) => panic!("ALGO_CONNECTED_COMPONENTS_QUERY failed: {err}"),
        };
        assert_eq!(cc_res.rows.len(), 1);
        assert_eq!(cc_res.rows[0][0].as_i64(), Some(1));
    }
}
