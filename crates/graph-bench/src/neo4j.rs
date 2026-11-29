//! Synchronous Neo4j 5 HTTP transactional API client (`ureq`) with warm-up,
//! `UNWIND` batch inserts, traversal/filter queries, and graceful fallback when
//! Docker or Neo4j is unreachable.

use crate::scenarios::{
    ALL_SHORTEST_PATHS_QUERY, RANGE_INDEX_SEEK_QUERY, REDUCE_MAP_PROJECTION_QUERY,
};
use crate::stats::{LatencyCollector, MetricSummary};
use crate::workload::{SyntheticGraph, WorkloadConfig};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Exact one-liner command printed whenever Neo4j is unreachable.
pub const NEO4J_REPRO_COMMAND: &str = "docker compose -f bench/neo4j/docker-compose.yml up -d && cargo run --release -p graph-bench -- --compare-neo4j";

/// Connection and batching settings for the Neo4j 5 HTTP transactional API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Neo4jConfig {
    /// Base HTTP URL (default: `http://127.0.0.1:7474`).
    pub url: String,
    /// Target Neo4j database name (default: `neo4j`).
    pub database: String,
    /// Neo4j username (default: `neo4j`).
    pub username: String,
    /// Neo4j password (default: `benchmarkpass`).
    pub password: String,
    /// TCP connect timeout in seconds.
    pub connect_timeout_secs: u64,
    /// Per-HTTP-request read/write timeout in seconds.
    pub request_timeout_secs: u64,
    /// Chunk size for `UNWIND` batch inserts to stay safely inside fixed 1G heap.
    pub batch_chunk_size: usize,
}

impl Default for Neo4jConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:7474".to_owned(),
            database: "neo4j".to_owned(),
            username: "neo4j".to_owned(),
            password: "benchmarkpass".to_owned(),
            connect_timeout_secs: 5,
            request_timeout_secs: 120,
            batch_chunk_size: 5_000,
        }
    }
}

/// Availability outcome of Neo4j comparison during a benchmark run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Neo4jStatus {
    /// Neo4j comparison was not requested (`--compare-neo4j` omitted).
    NotRequested,
    /// Neo4j responded and completed comparison benchmarks.
    Available {
        /// Base URL contacted.
        url: String,
        /// Server version string returned by `dbms.components()`, if available.
        version: Option<String>,
    },
    /// Docker or Neo4j was unreachable or returned an error; gracefully skipped.
    Skipped {
        /// Human-readable reason for skipping Neo4j.
        reason: String,
    },
}

/// Formats the standard warning message + one-liner when Neo4j is skipped.
pub fn format_skip_warning(reason: &str) -> String {
    format!(
        "[WARN] Neo4j comparison skipped ({reason}).\n\
         To start Neo4j 5 CE and run the full comparison, execute:\n  \
         {NEO4J_REPRO_COMMAND}"
    )
}

/// Synchronous HTTP transactional API client for Neo4j 5 (`POST /db/<db>/tx/commit`).
#[derive(Debug, Clone)]
pub struct Neo4jClient {
    config: Neo4jConfig,
    agent: ureq::Agent,
    auth_header: String,
}

impl Neo4jClient {
    /// Creates a new client with configured timeouts and Basic auth header.
    pub fn new(config: Neo4jConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(config.connect_timeout_secs))
            .timeout(Duration::from_secs(config.request_timeout_secs))
            .build();
        let raw_creds = format!("{}:{}", config.username, config.password);
        let auth_header = format!("Basic {}", base64_encode(raw_creds.as_bytes()));
        Self {
            config,
            agent,
            auth_header,
        }
    }

    /// Returns the transactional commit endpoint URL (`POST /db/<db>/tx/commit`).
    pub fn tx_commit_url(&self) -> String {
        format!(
            "{}/db/{}/tx/commit",
            self.config.url.trim_end_matches('/'),
            self.config.database
        )
    }

    /// Executes a single Cypher statement with JSON parameters via `POST /db/<db>/tx/commit`.
    pub fn execute(&self, statement: &str, parameters: Value) -> Result<Value, String> {
        let body = json!({
            "statements": [
                {
                    "statement": statement,
                    "parameters": parameters,
                }
            ]
        });

        let response = self
            .agent
            .post(&self.tx_commit_url())
            .set("Authorization", &self.auth_header)
            .set("Accept", "application/json")
            .send_json(body);

        let resp = match response {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                return Err(format!("HTTP {code} from Neo4j: {text}"));
            }
            Err(ureq::Error::Transport(err)) => {
                return Err(format!("Neo4j unreachable at {}: {err}", self.config.url));
            }
        };

        let payload: Value = resp
            .into_json()
            .map_err(|err| format!("invalid JSON response from Neo4j: {err}"))?;

        if let Some(errors) = payload.get("errors").and_then(Value::as_array) {
            if !errors.is_empty() {
                let first_msg = errors
                    .first()
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown Neo4j Cypher error");
                let first_code = errors
                    .first()
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("Neo.Error");
                return Err(format!("{first_code}: {first_msg}"));
            }
        }

        Ok(payload)
    }

    /// Probes Neo4j reachability and attempts to read the Neo4j server version.
    pub fn ping(&self) -> Result<Option<String>, String> {
        if let Ok(payload) = self.execute(
            "CALL dbms.components() YIELD name, versions WHERE name = 'Neo4j Kernel' RETURN versions[0] AS version",
            json!({}),
        ) {
            let version = payload
                .pointer("/results/0/data/0/row/0")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            return Ok(version);
        }

        self.execute("RETURN 1 AS ok", json!({}))?;
        Ok(None)
    }

    /// Removes all `:Person` benchmark nodes in bounded batches to stay within 1G heap.
    pub fn clear_benchmark_data(&self) -> Result<(), String> {
        loop {
            let payload = self.execute(
                "MATCH (n:Person) WITH n LIMIT 10000 DETACH DELETE n RETURN count(n) AS deleted",
                json!({}),
            )?;
            let deleted = payload
                .pointer("/results/0/data/0/row/0")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if deleted == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Creates supporting lookup and range indexes matching `rust-graph-db`'s benchmark setup.
    pub fn ensure_indexes(&self) -> Result<(), String> {
        self.execute(
            "CREATE INDEX person_uid_idx IF NOT EXISTS FOR (p:Person) ON (p.uid)",
            json!({}),
        )?;
        self.execute(
            "CREATE INDEX person_city_idx IF NOT EXISTS FOR (p:Person) ON (p.city)",
            json!({}),
        )?;
        self.execute(
            "CREATE INDEX person_age_idx IF NOT EXISTS FOR (p:Person) ON (p.age)",
            json!({}),
        )?;
        // Await index population (best-effort; ignore if unsupported).
        let _ = self.execute("CALL db.awaitIndexes(30)", json!({}));
        Ok(())
    }

    /// Executes warm-up round-trips so HTTP connection pooling and Neo4j query plans are warm.
    pub fn warmup(&self, iterations: usize) -> Result<(), String> {
        for _ in 0..iterations.max(1) {
            self.execute("RETURN 1 AS warm", json!({}))?;
        }
        Ok(())
    }

    /// Runs the full comparative benchmark suite against Neo4j 5 CE.
    ///
    /// Never panics: if Neo4j is unreachable or fails, returns `Neo4jStatus::Skipped` along
    /// with any completed metrics and prints the warning + exact reproduction one-liner.
    pub fn run_suite(
        &self,
        config: &WorkloadConfig,
        small_graph: &SyntheticGraph,
        large_graph: &SyntheticGraph,
    ) -> (Neo4jStatus, BTreeMap<String, MetricSummary>) {
        let version = match self.ping() {
            Ok(v) => v,
            Err(reason) => {
                eprintln!("{}", format_skip_warning(&reason));
                return (Neo4jStatus::Skipped { reason }, BTreeMap::new());
            }
        };

        let mut results = BTreeMap::new();
        if let Err(reason) = self.run_suite_inner(config, small_graph, large_graph, &mut results) {
            eprintln!("{}", format_skip_warning(&reason));
            return (Neo4jStatus::Skipped { reason }, results);
        }

        (
            Neo4jStatus::Available {
                url: self.config.url.clone(),
                version,
            },
            results,
        )
    }

    fn run_suite_inner(
        &self,
        config: &WorkloadConfig,
        small_graph: &SyntheticGraph,
        large_graph: &SyntheticGraph,
        out: &mut BTreeMap<String, MetricSummary>,
    ) -> Result<(), String> {
        self.warmup(config.warmup_iters)?;
        self.ensure_indexes()?;
        self.clear_benchmark_data()?;

        // 1. Single node writes
        let single_n = config.single_ops.min(200).min(small_graph.nodes.len());
        let mut single_node_col = LatencyCollector::with_capacity(single_n);
        for person in small_graph.nodes.iter().take(single_n) {
            let start = Instant::now();
            self.execute(
                "CREATE (:Person {uid: $uid, age: $age, city: $city, score: $score})",
                person.to_json_row(),
            )?;
            single_node_col.record_duration(start.elapsed(), 1);
        }
        out.insert("write_single_node".to_owned(), single_node_col.finish());

        // 2. Single edge writes (among inserted single nodes)
        let eligible_edges: Vec<_> = small_graph
            .edges
            .iter()
            .filter(|e| (e.src_uid as usize) < single_n && (e.dst_uid as usize) < single_n)
            .take(single_n)
            .collect();
        let mut single_edge_col = LatencyCollector::with_capacity(eligible_edges.len());
        for edge in eligible_edges {
            let start = Instant::now();
            self.execute(
                "MATCH (a:Person {uid: $src}), (b:Person {uid: $dst}) CREATE (a)-[:KNOWS {since: $since, weight: $weight}]->(b)",
                edge.to_json_row(),
            )?;
            single_edge_col.record_duration(start.elapsed(), 1);
        }
        out.insert("write_single_edge".to_owned(), single_edge_col.finish());

        // 3. Batch small (10k full / 1k quick) node + edge writes via UNWIND
        let (small_nodes_metric, small_edges_metric) =
            self.bench_batch_ingest(small_graph, config.batch_iters.clamp(1, 2))?;
        out.insert("write_batch_nodes_10k".to_owned(), small_nodes_metric);
        out.insert("write_batch_edges_10k".to_owned(), small_edges_metric);

        // 4. Property SET and Traversals on the loaded small (10k) graph
        let set_n = config.single_ops.min(200).min(small_graph.nodes.len());
        let mut set_col = LatencyCollector::with_capacity(set_n);
        for i in 0..set_n {
            let start = Instant::now();
            self.execute(
                "MATCH (p:Person {uid: $uid}) SET p.score = $score",
                json!({ "uid": i as i64, "score": 99.5 }),
            )?;
            set_col.record_duration(start.elapsed(), 1);
        }
        out.insert("property_set_node".to_owned(), set_col.finish());

        // Warm-up traversal queries
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..config.warmup_iters {
                self.execute(
                    "MATCH (a:Person {uid: $uid})-[:KNOWS]->(b:Person) RETURN b.uid",
                    json!({ "uid": anchor }),
                )?;
            }
        }

        // 1-hop traversal
        let mut hop1 = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(
                "MATCH (a:Person {uid: $uid})-[:KNOWS]->(b:Person) RETURN b.uid",
                json!({ "uid": uid }),
            )?;
            hop1.record_duration(start.elapsed(), 1);
        }
        out.insert("query_1hop_traversal".to_owned(), hop1.finish());

        // 2-hop traversal (warm up query plan first)
        let query_warm = config.warmup_iters.clamp(1, 3);
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(
                    "MATCH (a:Person {uid: $uid})-[:KNOWS]->(:Person)-[:KNOWS]->(c:Person) RETURN c.uid LIMIT 100",
                    json!({ "uid": anchor }),
                )?;
            }
        }
        let mut hop2 = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(
                "MATCH (a:Person {uid: $uid})-[:KNOWS]->(:Person)-[:KNOWS]->(c:Person) RETURN c.uid LIMIT 100",
                json!({ "uid": uid }),
            )?;
            hop2.record_duration(start.elapsed(), 1);
        }
        out.insert("query_2hop_traversal".to_owned(), hop2.finish());

        // 3-hop traversal (warm up query plan first)
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(
                    "MATCH (a:Person {uid: $uid})-[:KNOWS]->(:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(d:Person) RETURN d.uid LIMIT 100",
                    json!({ "uid": anchor }),
                )?;
            }
        }
        let mut hop3 = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(
                "MATCH (a:Person {uid: $uid})-[:KNOWS]->(:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(d:Person) RETURN d.uid LIMIT 100",
                json!({ "uid": uid }),
            )?;
            hop3.record_duration(start.elapsed(), 1);
        }
        out.insert("query_3hop_traversal".to_owned(), hop3.finish());

        // Filtered MATCH ... WHERE ... RETURN (warm up query plan first)
        for _ in 0..query_warm {
            self.execute(
                "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = $city AND a.age >= $min_age AND b.score >= $min_score RETURN a.uid, b.uid LIMIT 100",
                json!({
                    "city": small_graph.filter_city,
                    "min_age": small_graph.filter_min_age,
                    "min_score": small_graph.filter_min_score,
                }),
            )?;
        }
        let mut filtered = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(
                "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = $city AND a.age >= $min_age AND b.score >= $min_score RETURN a.uid, b.uid LIMIT 100",
                json!({
                    "city": small_graph.filter_city,
                    "min_age": small_graph.filter_min_age,
                    "min_score": small_graph.filter_min_score,
                }),
            )?;
            filtered.record_duration(start.elapsed(), 1);
        }
        out.insert("query_filtered_where".to_owned(), filtered.finish());

        // Range Index Seek (`person_age_idx` range index on `:Person(age)`)
        for _ in 0..query_warm {
            self.execute(RANGE_INDEX_SEEK_QUERY, json!({}))?;
        }
        let mut range_seek = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(RANGE_INDEX_SEEK_QUERY, json!({}))?;
            range_seek.record_duration(start.elapsed(), 1);
        }
        out.insert("query_range_index_seek".to_owned(), range_seek.finish());

        // 4b. Advanced Cypher scenarios (5 Phase 4 scenarios, each warmed before timing)
        // 4b-1. OPTIONAL MATCH + COALESCE
        let opt_stmt = "MATCH (a:Person {uid: $uid}) OPTIONAL MATCH (a)-[:KNOWS]->(b:Person) WHERE b.age > 55 RETURN a.uid, coalesce(b.uid, -1) LIMIT 20";
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(opt_stmt, json!({ "uid": anchor }))?;
            }
        }
        let mut opt_col = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(opt_stmt, json!({ "uid": uid }))?;
            opt_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_optional_match".to_owned(), opt_col.finish());

        // 4b-2. WITH + Aggregation + ORDER BY + LIMIT
        let with_agg_stmt = "MATCH (a:Person {city: $city})-[:KNOWS]->(b:Person) WITH a.age AS age, count(b) AS deg, avg(b.score) AS avg_score WHERE deg >= 2 RETURN age, deg, avg_score ORDER BY deg DESC LIMIT 10";
        for _ in 0..query_warm {
            self.execute(with_agg_stmt, json!({ "city": small_graph.filter_city }))?;
        }
        let mut with_agg_col = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(with_agg_stmt, json!({ "city": small_graph.filter_city }))?;
            with_agg_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_with_aggregation".to_owned(), with_agg_col.finish());

        // 4b-3. UNWIND + CASE
        let unwind_case_stmt = "UNWIND range(1, 200) AS x RETURN x, CASE WHEN x % 15 = 0 THEN 'fb' WHEN x % 3 = 0 THEN 'f' WHEN x % 5 = 0 THEN 'b' ELSE toString(x) END AS tag LIMIT 50";
        for _ in 0..query_warm {
            self.execute(unwind_case_stmt, json!({}))?;
        }
        let mut unwind_col = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(unwind_case_stmt, json!({}))?;
            unwind_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_unwind_case".to_owned(), unwind_col.finish());

        // 4b-4. shortestPath BFS 1..5
        let sp_stmt = "MATCH (a:Person {uid: $src}), (b:Person {uid: $dst}), p = shortestPath((a)-[:KNOWS*1..5]->(b)) RETURN length(p)";
        let sp_pairs = small_graph.shortest_path_pairs(config.query_samples);
        if let Some(&(src, dst)) = sp_pairs.first() {
            for _ in 0..query_warm {
                self.execute(sp_stmt, json!({ "src": src, "dst": dst }))?;
            }
        }
        let mut sp_col = LatencyCollector::with_capacity(sp_pairs.len());
        for &(src, dst) in &sp_pairs {
            let start = Instant::now();
            self.execute(sp_stmt, json!({ "src": src, "dst": dst }))?;
            sp_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_shortest_path".to_owned(), sp_col.finish());

        // 4b-5. Phase 5: allShortestPaths BFS 1..4 (parameterized; run before mutating MERGE)
        let asp_pairs = small_graph.all_shortest_path_pairs(config.query_samples);
        if let Some(&(src, dst)) = asp_pairs.first() {
            for _ in 0..query_warm {
                self.execute(ALL_SHORTEST_PATHS_QUERY, json!({ "src": src, "dst": dst }))?;
            }
        }
        let mut asp_col = LatencyCollector::with_capacity(asp_pairs.len());
        for &(src, dst) in &asp_pairs {
            let start = Instant::now();
            self.execute(ALL_SHORTEST_PATHS_QUERY, json!({ "src": src, "dst": dst }))?;
            asp_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_all_shortest_paths".to_owned(), asp_col.finish());

        // 4b-6. Phase 5: REDUCE + Map Projection (parameterized; run before mutating MERGE)
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(REDUCE_MAP_PROJECTION_QUERY, json!({ "uid": anchor }))?;
            }
        }
        let mut rmp_col = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(REDUCE_MAP_PROJECTION_QUERY, json!({ "uid": uid }))?;
            rmp_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_reduce_map_projection".to_owned(), rmp_col.finish());

        // 4b-7. MERGE Upsert (ON CREATE + ON MATCH), warming with throwaway UIDs and cleaning up synthetic UIDs
        let merge_stmt = "MERGE (p:Person {uid: $uid}) ON CREATE SET p.age = 30, p.city = 'Ankara', p.score = 80.0 ON MATCH SET p.score = 85.0 RETURN p.uid";
        let warmup_base = (small_graph.nodes.len() as i64) + 900_000;
        let mut warmup_created: Vec<i64> = Vec::new();
        for w in 0..query_warm {
            let uid = if w % 2 == 0 {
                small_graph.anchor_uids[(w / 2) % small_graph.anchor_uids.len()]
            } else {
                let synthetic = warmup_base + ((w / 2) as i64);
                warmup_created.push(synthetic);
                synthetic
            };
            self.execute(merge_stmt, json!({ "uid": uid }))?;
        }
        if !warmup_created.is_empty() {
            self.execute(
                "UNWIND $uids AS uid MATCH (p:Person {uid: uid}) DETACH DELETE p",
                json!({ "uids": warmup_created }),
            )?;
        }

        let (merge_uids, created_uids) = small_graph.merge_upsert_uids(config.query_samples);
        let mut merge_col = LatencyCollector::with_capacity(merge_uids.len());
        for &uid in &merge_uids {
            let start = Instant::now();
            self.execute(merge_stmt, json!({ "uid": uid }))?;
            merge_col.record_duration(start.elapsed(), 1);
        }
        if !created_uids.is_empty() {
            self.execute(
                "UNWIND $uids AS uid MATCH (p:Person {uid: uid}) DETACH DELETE p",
                json!({ "uids": created_uids }),
            )?;
        }
        out.insert("query_merge_upsert".to_owned(), merge_col.finish());

        // 5. DETACH DELETE speed on the loaded small graph
        let del_n = config.single_ops.min(200).min(small_graph.nodes.len());
        let mut del_col = LatencyCollector::with_capacity(del_n);
        for i in 0..del_n {
            let start = Instant::now();
            self.execute(
                "MATCH (p:Person {uid: $uid}) DETACH DELETE p",
                json!({ "uid": i as i64 }),
            )?;
            del_col.record_duration(start.elapsed(), 1);
        }
        out.insert("delete_node_detach".to_owned(), del_col.finish());

        // 6. Batch large (100k full / 5k quick) node + edge writes via UNWIND
        let (large_nodes_metric, large_edges_metric) = self.bench_batch_ingest(large_graph, 1)?;
        out.insert("write_batch_nodes_100k".to_owned(), large_nodes_metric);
        out.insert("write_batch_edges_100k".to_owned(), large_edges_metric);

        self.clear_benchmark_data()?;
        Ok(())
    }

    fn bench_batch_ingest(
        &self,
        graph: &SyntheticGraph,
        iterations: usize,
    ) -> Result<(MetricSummary, MetricSummary), String> {
        let chunk_size = self.config.batch_chunk_size.max(1);
        let node_rows: Vec<Value> = graph.nodes.iter().map(|n| n.to_json_row()).collect();
        let edge_rows: Vec<Value> = graph.edges.iter().map(|e| e.to_json_row()).collect();

        let mut node_col = LatencyCollector::with_capacity(iterations);
        let mut edge_col = LatencyCollector::with_capacity(iterations);

        for _ in 0..iterations {
            self.clear_benchmark_data()?;

            let n_start = Instant::now();
            for chunk in node_rows.chunks(chunk_size) {
                self.execute(
                    "UNWIND $rows AS row CREATE (:Person {uid: row.uid, age: row.age, city: row.city, score: row.score})",
                    json!({ "rows": chunk }),
                )?;
            }
            node_col.record_duration(n_start.elapsed(), graph.nodes.len() as u64);

            let e_start = Instant::now();
            for chunk in edge_rows.chunks(chunk_size) {
                self.execute(
                    "UNWIND $rows AS row MATCH (a:Person {uid: row.src}), (b:Person {uid: row.dst}) CREATE (a)-[:KNOWS {since: row.since, weight: row.weight}]->(b)",
                    json!({ "rows": chunk }),
                )?;
            }
            edge_col.record_duration(e_start.elapsed(), graph.edges.len() as u64);
        }

        Ok((node_col.finish(), edge_col.finish()))
    }
}

/// Minimal RFC 4648 standard Base64 encoder for HTTP Basic Authorization headers.
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::{WorkloadScale, DEFAULT_SEED};
    use std::net::TcpListener;

    #[test]
    fn base64_encodes_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(
            base64_encode(b"neo4j:benchmarkpass"),
            "bmVvNGo6YmVuY2htYXJrcGFzcw=="
        );
    }

    #[test]
    fn unreachable_neo4j_gracefully_skips_and_formats_exact_repro_command() {
        // Bind an ephemeral loopback port and immediately drop it so connections fail fast
        // without depending on external network or Docker state.
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(err) => panic!("failed to bind ephemeral test port: {err}"),
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => panic!("failed to read local addr: {err}"),
        };
        drop(listener);

        let cfg = Neo4jConfig {
            url: format!("http://127.0.0.1:{port}"),
            connect_timeout_secs: 1,
            request_timeout_secs: 1,
            ..Neo4jConfig::default()
        };
        let client = Neo4jClient::new(cfg);
        assert_eq!(
            client.tx_commit_url(),
            format!("http://127.0.0.1:{port}/db/neo4j/tx/commit")
        );

        let wcfg = WorkloadConfig::for_scale(WorkloadScale::Quick);
        let g = SyntheticGraph::generate(20, 2, DEFAULT_SEED);
        let (status, metrics) = client.run_suite(&wcfg, &g, &g);

        assert!(metrics.is_empty());
        match status {
            Neo4jStatus::Skipped { reason } => {
                assert!(!reason.is_empty());
                let warning = format_skip_warning(&reason);
                assert!(warning.contains(
                    "docker compose -f bench/neo4j/docker-compose.yml up -d && cargo run --release -p graph-bench -- --compare-neo4j"
                ));
            }
            other => panic!("expected Neo4jStatus::Skipped, got {other:?}"),
        }
    }
}
