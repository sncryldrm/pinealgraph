//! Synchronous `rust-graph-db` Docker HTTP API client (`ureq`) talking to `graph-studio`'s
//! `GET /api/health`, `GET /api/overview`, `POST /api/query`, and `POST /api/clear` endpoints
//! for apples-to-apples 3-way benchmarking (embedded in-process vs. Docker HTTP `fsync=on`
//! vs. Neo4j 5 CE Docker HTTP).

use crate::scenarios::{
    ALGO_CONNECTED_COMPONENTS_QUERY, ALGO_PAGERANK_QUERY, ALL_SHORTEST_PATHS_QUERY,
    RANGE_INDEX_SEEK_QUERY, REDUCE_MAP_PROJECTION_QUERY,
};
use crate::stats::{LatencyCollector, MetricSummary};
use crate::workload::{KnowsSpec, PersonSpec, SyntheticGraph, WorkloadConfig};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

/// Default base URL for the containerized `rust-graph-db` benchmark server (`7476 -> 7475`).
pub const RUST_HTTP_DEFAULT_URL: &str = "http://127.0.0.1:7476";

/// Exact one-liner command printed whenever the containerized `rust-graph-db` HTTP server is unreachable.
pub const DOCKER_COMPARE_REPRO_COMMAND: &str = "docker compose -f bench/docker-compose.compare.yml up -d --build --wait && cargo run --release -p graph-bench -- --compare-neo4j --compare-docker-http";

/// Connection and batching settings for the containerized `rust-graph-db` HTTP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustHttpConfig {
    /// Base HTTP URL (default: `http://127.0.0.1:7476`).
    pub url: String,
    /// TCP connect timeout in seconds.
    pub connect_timeout_secs: u64,
    /// Per-HTTP-request read/write timeout in seconds.
    pub request_timeout_secs: u64,
    /// Chunk size for `UNWIND $rows` node batch inserts (matching Neo4j's `5,000` chunk size).
    pub node_batch_chunk_size: usize,
    /// Chunk size for `UNWIND $rows` edge batch inserts (matching Neo4j's `5,000` chunk size).
    pub edge_batch_chunk_size: usize,
}

impl Default for RustHttpConfig {
    fn default() -> Self {
        Self {
            url: RUST_HTTP_DEFAULT_URL.to_owned(),
            connect_timeout_secs: 5,
            request_timeout_secs: 300,
            node_batch_chunk_size: 5_000,
            edge_batch_chunk_size: 5_000,
        }
    }
}

/// Availability outcome of containerized `rust-graph-db` Docker HTTP benchmarking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RustHttpStatus {
    /// Docker HTTP comparison was not requested (`--compare-docker-http` omitted).
    NotRequested,
    /// Containerized `rust-graph-db` responded and completed comparison benchmarks.
    Available {
        /// Base URL contacted.
        url: String,
        /// Server version string returned by `GET /api/health`.
        version: Option<String>,
        /// Storage WAL durability mode reported by `GET /api/overview` (e.g., `"fsync"`).
        sync_mode: Option<String>,
        /// Whether batch chunks ran inside explicit `BEGIN; ...; COMMIT` ACID transactions.
        transactional_batches: bool,
    },
    /// Server was unreachable or returned an error; gracefully skipped.
    Skipped {
        /// Human-readable reason for skipping the Docker HTTP comparison.
        reason: String,
    },
}

/// Formats the standard warning message + reproduction one-liner when Docker HTTP is skipped.
pub fn format_skip_warning(reason: &str) -> String {
    format!(
        "[WARN] rust-graph-db Docker HTTP comparison skipped ({reason}).\n\
         To start both rust-graph-db and Neo4j 5 CE containers and run the 3-way comparison, execute:\n  \
         {DOCKER_COMPARE_REPRO_COMMAND}"
    )
}

/// Encodes a slice of [`PersonSpec`] into `StudioApp`-compatible list-of-lists `params`
/// (`{ "rows": [[uid, age, city, score], ...] }`) with zero nested JSON objects.
pub fn encode_person_rows_param(nodes: &[PersonSpec]) -> Value {
    let rows: Vec<Value> = nodes
        .iter()
        .map(|n| json!([n.uid, n.age, n.city, n.score]))
        .collect();
    json!({ "rows": rows })
}

/// Encodes a slice of [`KnowsSpec`] into `StudioApp`-compatible list-of-lists `params`
/// (`{ "rows": [[src_uid, dst_uid, since, weight], ...] }`) with zero nested JSON objects.
pub fn encode_edge_rows_param(edges: &[KnowsSpec]) -> Value {
    let rows: Vec<Value> = edges
        .iter()
        .map(|e| json!([e.src_uid, e.dst_uid, e.since, e.weight]))
        .collect();
    json!({ "rows": rows })
}

/// Returns the parameterized `UNWIND $rows` node batch Cypher statement, optionally wrapped in
/// `BEGIN; ...; COMMIT` so the entire chunk commits with a single durable `fsync`.
pub const fn node_batch_cypher(wrap_tx: bool) -> &'static str {
    if wrap_tx {
        "BEGIN; UNWIND $rows AS r CREATE (:Person {uid: r[0], age: r[1], city: r[2], score: r[3]}); COMMIT"
    } else {
        "UNWIND $rows AS r CREATE (:Person {uid: r[0], age: r[1], city: r[2], score: r[3]})"
    }
}

/// Returns the parameterized `UNWIND $rows` edge batch Cypher statement using runtime
/// `PropertyIndexJoin` + `create_edges_batch` in a single atomic WAL frame + `sync_data()`.
pub const fn edge_batch_cypher() -> &'static str {
    "UNWIND $rows AS r MATCH (a:Person {uid: r[0]}), (b:Person {uid: r[1]}) CREATE (a)-[:KNOWS {since: r[2], weight: r[3]}]->(b)"
}

/// Builds a multi-statement Cypher edge batch script where each `MATCH` uses O(1)
/// `PropertyIndexSeek` on `(:Person {uid})`, optionally wrapped in `BEGIN; ...; COMMIT`.
pub fn format_edge_batch_script(edges: &[KnowsSpec], wrap_tx: bool) -> String {
    let mut script = String::with_capacity(edges.len().saturating_mul(112) + 24);
    if wrap_tx {
        script.push_str("BEGIN;\n");
    }
    for edge in edges {
        let _ = writeln!(
            script,
            "MATCH (a:Person {{uid: {}}}), (b:Person {{uid: {}}}) CREATE (a)-[:KNOWS {{since: {}, weight: {}}}]->(b);",
            edge.src_uid, edge.dst_uid, edge.since, edge.weight
        );
    }
    if wrap_tx {
        script.push_str("COMMIT");
    }
    script
}

/// Builds a multi-statement Cypher cleanup script that deletes specific `Person.uid`s via O(1)
/// `PropertyIndexSeek`, optionally wrapped in `BEGIN; ...; COMMIT`.
pub fn format_delete_uids_script(uids: &[i64], wrap_tx: bool) -> String {
    let mut script = String::with_capacity(uids.len().saturating_mul(56) + 24);
    if wrap_tx {
        script.push_str("BEGIN;\n");
    }
    for &uid in uids {
        let _ = writeln!(script, "MATCH (p:Person {{uid: {uid}}}) DETACH DELETE p;");
    }
    if wrap_tx {
        script.push_str("COMMIT");
    }
    script
}

/// Synchronous HTTP client for containerized `rust-graph-db` (`graph-studio`).
#[derive(Debug, Clone)]
pub struct RustHttpClient {
    config: RustHttpConfig,
    agent: ureq::Agent,
}

impl RustHttpClient {
    /// Creates a new client with configured TCP connect and request timeouts.
    pub fn new(config: RustHttpConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(config.connect_timeout_secs))
            .timeout(Duration::from_secs(config.request_timeout_secs))
            .build();
        Self { config, agent }
    }

    /// Returns the base URL with any trailing slash stripped.
    fn base_url(&self) -> &str {
        self.config.url.trim_end_matches('/')
    }

    /// Returns the `GET /api/health` endpoint URL.
    pub fn health_url(&self) -> String {
        format!("{}/api/health", self.base_url())
    }

    /// Returns the `GET /api/overview` endpoint URL.
    pub fn overview_url(&self) -> String {
        format!("{}/api/overview", self.base_url())
    }

    /// Returns the `POST /api/query` endpoint URL.
    pub fn query_url(&self) -> String {
        format!("{}/api/query", self.base_url())
    }

    /// Returns the `POST /api/clear` endpoint URL.
    pub fn clear_url(&self) -> String {
        format!("{}/api/clear", self.base_url())
    }

    /// Probes `GET /api/health` and returns the reported server version if reachable.
    pub fn health(&self) -> Result<Option<String>, String> {
        let resp = match self
            .agent
            .get(&self.health_url())
            .set("Accept", "application/json")
            .call()
        {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                return Err(format!("HTTP {code} from rust-graph-db /api/health: {text}"));
            }
            Err(ureq::Error::Transport(err)) => {
                return Err(format!(
                    "rust-graph-db HTTP unreachable at {}: {err}",
                    self.config.url
                ));
            }
        };

        let payload: Value = resp
            .into_json()
            .map_err(|err| format!("invalid JSON from rust-graph-db /api/health: {err}"))?;
        let status = payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if status != "ok" {
            return Err(format!(
                "unexpected /api/health status from rust-graph-db: '{status}'"
            ));
        }

        let version = payload
            .get("version")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        Ok(version)
    }

    /// Best-effort read of `sync_mode` (`"fsync"`, `"buffered"`, or `"in-memory"`) from `/api/overview`.
    pub fn overview_sync_mode(&self) -> Option<String> {
        let resp = self
            .agent
            .get(&self.overview_url())
            .set("Accept", "application/json")
            .call()
            .ok()?;
        let payload: Value = resp.into_json().ok()?;
        payload
            .get("sync_mode")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    }

    /// Executes a Cypher query (with optional `params` JSON object) via `POST /api/query`
    /// in compact row-only mode (`"compact": true`) matching Neo4j's HTTP payload shape.
    pub fn execute(&self, cypher: &str, params: Option<Value>) -> Result<Value, String> {
        let body = match params {
            Some(p) => json!({ "cypher": cypher, "compact": true, "params": p }),
            None => json!({ "cypher": cypher, "compact": true }),
        };

        let resp = match self
            .agent
            .post(&self.query_url())
            .set("Accept", "application/json")
            .send_json(body)
        {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                return Err(format!("HTTP {code} from rust-graph-db /api/query: {text}"));
            }
            Err(ureq::Error::Transport(err)) => {
                return Err(format!(
                    "rust-graph-db HTTP unreachable at {}: {err}",
                    self.config.url
                ));
            }
        };

        let payload: Value = resp
            .into_json()
            .map_err(|err| format!("invalid JSON from rust-graph-db /api/query: {err}"))?;

        if payload.get("ok").and_then(Value::as_bool) != Some(true) {
            let err_msg = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown rust-graph-db query error");
            return Err(format!("rust-graph-db query failed: {err_msg}"));
        }

        Ok(payload)
    }

    /// Clears all nodes and edges from the server, using a single transactional `DETACH DELETE`
    /// (automatic implicit WAL transaction) or `POST /api/clear` when transactions are unavailable.
    pub fn clear_benchmark_data(&self, supports_transactions: bool) -> Result<(), String> {
        if supports_transactions {
            self.execute("MATCH (n) DETACH DELETE n", None)?;
            return Ok(());
        }

        let resp = match self
            .agent
            .post(&self.clear_url())
            .set("Accept", "application/json")
            .call()
        {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                return Err(format!("HTTP {code} from rust-graph-db /api/clear: {text}"));
            }
            Err(ureq::Error::Transport(err)) => {
                return Err(format!(
                    "rust-graph-db HTTP unreachable at {}: {err}",
                    self.config.url
                ));
            }
        };

        let payload: Value = resp
            .into_json()
            .map_err(|err| format!("invalid JSON from rust-graph-db /api/clear: {err}"))?;
        if payload.get("ok").and_then(Value::as_bool) != Some(true) {
            let err_msg = payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown rust-graph-db clear error");
            return Err(format!("rust-graph-db /api/clear failed: {err_msg}"));
        }
        Ok(())
    }

    /// Creates supporting exact and range indexes matching Neo4j 5 CE's benchmark setup.
    pub fn ensure_indexes(&self) -> Result<(), String> {
        self.execute(
            "CREATE INDEX IF NOT EXISTS FOR (p:Person) ON (p.uid)",
            None,
        )?;
        self.execute(
            "CREATE INDEX IF NOT EXISTS FOR (p:Person) ON (p.city)",
            None,
        )?;
        self.execute(
            "CREATE RANGE INDEX IF NOT EXISTS FOR (p:Person) ON (p.age)",
            None,
        )?;
        Ok(())
    }

    /// Probes whether the remote `rust-graph-db` server supports explicit `BEGIN`/`COMMIT`.
    pub fn probe_transactions(&self) -> bool {
        self.execute("BEGIN; COMMIT", None).is_ok()
    }

    /// Executes warm-up round-trips so TCP keep-alive connections and HTTP handling are hot.
    pub fn warmup(&self, iterations: usize) -> Result<(), String> {
        for _ in 0..iterations.max(1) {
            self.execute("RETURN 1 AS warm", None)?;
        }
        Ok(())
    }

    /// Runs the full comparative benchmark suite against containerized `rust-graph-db` over HTTP.
    ///
    /// Never panics: if the server is unreachable or errors, returns `RustHttpStatus::Skipped`
    /// along with any completed metrics and prints the warning + exact reproduction one-liner.
    pub fn run_suite(
        &self,
        config: &WorkloadConfig,
        small_graph: &SyntheticGraph,
        large_graph: &SyntheticGraph,
    ) -> (RustHttpStatus, BTreeMap<String, MetricSummary>) {
        let version = match self.health() {
            Ok(v) => v,
            Err(reason) => {
                eprintln!("{}", format_skip_warning(&reason));
                return (RustHttpStatus::Skipped { reason }, BTreeMap::new());
            }
        };

        let sync_mode = self.overview_sync_mode();
        let transactional_batches = self.probe_transactions();

        let mut results = BTreeMap::new();
        if let Err(reason) = self.run_suite_inner(
            config,
            small_graph,
            large_graph,
            transactional_batches,
            &mut results,
        ) {
            eprintln!("{}", format_skip_warning(&reason));
            return (RustHttpStatus::Skipped { reason }, results);
        }

        (
            RustHttpStatus::Available {
                url: self.config.url.clone(),
                version,
                sync_mode,
                transactional_batches,
            },
            results,
        )
    }

    fn run_suite_inner(
        &self,
        config: &WorkloadConfig,
        small_graph: &SyntheticGraph,
        large_graph: &SyntheticGraph,
        wrap_tx: bool,
        out: &mut BTreeMap<String, MetricSummary>,
    ) -> Result<(), String> {
        self.warmup(config.warmup_iters)?;
        self.ensure_indexes()?;
        self.clear_benchmark_data(wrap_tx)?;

        // 1. Single node writes
        let single_n = config.single_ops.min(200).min(small_graph.nodes.len());
        let mut single_node_col = LatencyCollector::with_capacity(single_n);
        for person in small_graph.nodes.iter().take(single_n) {
            let start = Instant::now();
            self.execute(
                "CREATE (:Person {uid: $uid, age: $age, city: $city, score: $score})",
                Some(person.to_json_row()),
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
                Some(edge.to_json_row()),
            )?;
            single_edge_col.record_duration(start.elapsed(), 1);
        }
        out.insert("write_single_edge".to_owned(), single_edge_col.finish());

        // 3. Batch small (10k full / 1k quick) node + edge writes (leaves small graph loaded)
        let (small_nodes_metric, small_edges_metric) =
            self.bench_batch_ingest(small_graph, config.batch_iters.clamp(1, 2), wrap_tx)?;
        out.insert("write_batch_nodes_10k".to_owned(), small_nodes_metric);
        out.insert("write_batch_edges_10k".to_owned(), small_edges_metric);

        // 4. Property SET on loaded small graph
        let set_n = config.single_ops.min(200).min(small_graph.nodes.len());
        let mut set_col = LatencyCollector::with_capacity(set_n);
        for i in 0..set_n {
            let start = Instant::now();
            self.execute(
                "MATCH (p:Person {uid: $uid}) SET p.score = $score",
                Some(json!({ "uid": i as i64, "score": 99.5 })),
            )?;
            set_col.record_duration(start.elapsed(), 1);
        }
        out.insert("property_set_node".to_owned(), set_col.finish());

        let query_warm = config.warmup_iters.clamp(1, 3);

        // 5. 1-hop traversal
        let hop1_stmt = "MATCH (a:Person {uid: $uid})-[:KNOWS]->(b:Person) RETURN b.uid";
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..config.warmup_iters.max(1) {
                self.execute(hop1_stmt, Some(json!({ "uid": anchor })))?;
            }
        }
        let mut hop1 = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(hop1_stmt, Some(json!({ "uid": uid })))?;
            hop1.record_duration(start.elapsed(), 1);
        }
        out.insert("query_1hop_traversal".to_owned(), hop1.finish());

        // 6. 2-hop traversal
        let hop2_stmt = "MATCH (a:Person {uid: $uid})-[:KNOWS]->(:Person)-[:KNOWS]->(c:Person) RETURN c.uid LIMIT 100";
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(hop2_stmt, Some(json!({ "uid": anchor })))?;
            }
        }
        let mut hop2 = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(hop2_stmt, Some(json!({ "uid": uid })))?;
            hop2.record_duration(start.elapsed(), 1);
        }
        out.insert("query_2hop_traversal".to_owned(), hop2.finish());

        // 7. 3-hop traversal
        let hop3_stmt = "MATCH (a:Person {uid: $uid})-[:KNOWS]->(:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(d:Person) RETURN d.uid LIMIT 100";
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(hop3_stmt, Some(json!({ "uid": anchor })))?;
            }
        }
        let mut hop3 = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(hop3_stmt, Some(json!({ "uid": uid })))?;
            hop3.record_duration(start.elapsed(), 1);
        }
        out.insert("query_3hop_traversal".to_owned(), hop3.finish());

        // 8. Filtered MATCH ... WHERE ... RETURN
        let filter_stmt = "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = $city AND a.age >= $min_age AND b.score >= $min_score RETURN a.uid, b.uid LIMIT 100";
        let filter_params = json!({
            "city": small_graph.filter_city,
            "min_age": small_graph.filter_min_age,
            "min_score": small_graph.filter_min_score,
        });
        for _ in 0..query_warm {
            self.execute(filter_stmt, Some(filter_params.clone()))?;
        }
        let mut filtered = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(filter_stmt, Some(filter_params.clone()))?;
            filtered.record_duration(start.elapsed(), 1);
        }
        out.insert("query_filtered_where".to_owned(), filtered.finish());

        // 9. Range Index Seek (`PropertyRangeSeek` on `:Person(age)`)
        for _ in 0..query_warm {
            self.execute(RANGE_INDEX_SEEK_QUERY, None)?;
        }
        let mut range_seek = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(RANGE_INDEX_SEEK_QUERY, None)?;
            range_seek.record_duration(start.elapsed(), 1);
        }
        out.insert("query_range_index_seek".to_owned(), range_seek.finish());

        // 10. OPTIONAL MATCH + COALESCE
        let opt_stmt = "MATCH (a:Person {uid: $uid}) OPTIONAL MATCH (a)-[:KNOWS]->(b:Person) WHERE b.age > 55 RETURN a.uid, coalesce(b.uid, -1) LIMIT 20";
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(opt_stmt, Some(json!({ "uid": anchor })))?;
            }
        }
        let mut opt_col = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(opt_stmt, Some(json!({ "uid": uid })))?;
            opt_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_optional_match".to_owned(), opt_col.finish());

        // 11. WITH + Aggregation + ORDER BY + LIMIT
        let with_agg_stmt = "MATCH (a:Person {city: $city})-[:KNOWS]->(b:Person) WITH a.age AS age, count(b) AS deg, avg(b.score) AS avg_score WHERE deg >= 2 RETURN age, deg, avg_score ORDER BY deg DESC LIMIT 10";
        for _ in 0..query_warm {
            self.execute(
                with_agg_stmt,
                Some(json!({ "city": small_graph.filter_city })),
            )?;
        }
        let mut with_agg_col = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(
                with_agg_stmt,
                Some(json!({ "city": small_graph.filter_city })),
            )?;
            with_agg_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_with_aggregation".to_owned(), with_agg_col.finish());

        // 12. UNWIND + CASE
        let unwind_case_stmt = "UNWIND range(1, 200) AS x RETURN x, CASE WHEN x % 15 = 0 THEN 'fb' WHEN x % 3 = 0 THEN 'f' WHEN x % 5 = 0 THEN 'b' ELSE toString(x) END AS tag LIMIT 50";
        for _ in 0..query_warm {
            self.execute(unwind_case_stmt, None)?;
        }
        let mut unwind_col = LatencyCollector::with_capacity(config.query_samples);
        for _ in 0..config.query_samples {
            let start = Instant::now();
            self.execute(unwind_case_stmt, None)?;
            unwind_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_unwind_case".to_owned(), unwind_col.finish());

        // 13. shortestPath BFS 1..5
        let sp_stmt = "MATCH (a:Person {uid: $src}), (b:Person {uid: $dst}), p = shortestPath((a)-[:KNOWS*1..5]->(b)) RETURN length(p)";
        let sp_pairs = small_graph.shortest_path_pairs(config.query_samples);
        if let Some(&(src, dst)) = sp_pairs.first() {
            for _ in 0..query_warm {
                self.execute(sp_stmt, Some(json!({ "src": src, "dst": dst })))?;
            }
        }
        let mut sp_col = LatencyCollector::with_capacity(sp_pairs.len());
        for &(src, dst) in &sp_pairs {
            let start = Instant::now();
            self.execute(sp_stmt, Some(json!({ "src": src, "dst": dst })))?;
            sp_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_shortest_path".to_owned(), sp_col.finish());

        // 14. allShortestPaths BFS 1..4
        let asp_pairs = small_graph.all_shortest_path_pairs(config.query_samples);
        if let Some(&(src, dst)) = asp_pairs.first() {
            for _ in 0..query_warm {
                self.execute(
                    ALL_SHORTEST_PATHS_QUERY,
                    Some(json!({ "src": src, "dst": dst })),
                )?;
            }
        }
        let mut asp_col = LatencyCollector::with_capacity(asp_pairs.len());
        for &(src, dst) in &asp_pairs {
            let start = Instant::now();
            self.execute(
                ALL_SHORTEST_PATHS_QUERY,
                Some(json!({ "src": src, "dst": dst })),
            )?;
            asp_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_all_shortest_paths".to_owned(), asp_col.finish());

        // 15. REDUCE + Map Projection
        if let Some(&anchor) = small_graph.anchor_uids.first() {
            for _ in 0..query_warm {
                self.execute(
                    REDUCE_MAP_PROJECTION_QUERY,
                    Some(json!({ "uid": anchor })),
                )?;
            }
        }
        let mut rmp_col = LatencyCollector::with_capacity(config.query_samples);
        for i in 0..config.query_samples {
            let uid = small_graph.anchor_uids[i % small_graph.anchor_uids.len()];
            let start = Instant::now();
            self.execute(REDUCE_MAP_PROJECTION_QUERY, Some(json!({ "uid": uid })))?;
            rmp_col.record_duration(start.elapsed(), 1);
        }
        out.insert("query_reduce_map_projection".to_owned(), rmp_col.finish());

        // 16. Built-in Graph Algorithms over Docker HTTP (run before mutating MERGE / DELETE)
        let algo_samples = config.query_samples.clamp(1, 10);
        let algo_warm = config.warmup_iters.clamp(1, 2);

        for _ in 0..algo_warm {
            self.execute(ALGO_PAGERANK_QUERY, None)?;
        }
        let mut pr_col = LatencyCollector::with_capacity(algo_samples);
        for _ in 0..algo_samples {
            let start = Instant::now();
            self.execute(ALGO_PAGERANK_QUERY, None)?;
            pr_col.record_duration(start.elapsed(), 1);
        }
        out.insert("algo_pagerank_10k".to_owned(), pr_col.finish());

        for _ in 0..algo_warm {
            self.execute(ALGO_CONNECTED_COMPONENTS_QUERY, None)?;
        }
        let mut cc_col = LatencyCollector::with_capacity(algo_samples);
        for _ in 0..algo_samples {
            let start = Instant::now();
            self.execute(ALGO_CONNECTED_COMPONENTS_QUERY, None)?;
            cc_col.record_duration(start.elapsed(), 1);
        }
        out.insert("algo_connected_components_10k".to_owned(), cc_col.finish());

        // 17. MERGE Upsert (ON CREATE + ON MATCH), warming and cleaning synthetic UIDs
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
            self.execute(merge_stmt, Some(json!({ "uid": uid })))?;
        }
        if !warmup_created.is_empty() {
            self.execute(
                "UNWIND $uids AS uid MATCH (p:Person {uid: uid}) DETACH DELETE p",
                Some(json!({ "uids": warmup_created })),
            )?;
        }

        let (merge_uids, created_uids) = small_graph.merge_upsert_uids(config.query_samples);
        let mut merge_col = LatencyCollector::with_capacity(merge_uids.len());
        for &uid in &merge_uids {
            let start = Instant::now();
            self.execute(merge_stmt, Some(json!({ "uid": uid })))?;
            merge_col.record_duration(start.elapsed(), 1);
        }
        if !created_uids.is_empty() {
            self.execute(
                "UNWIND $uids AS uid MATCH (p:Person {uid: uid}) DETACH DELETE p",
                Some(json!({ "uids": created_uids })),
            )?;
        }
        out.insert("query_merge_upsert".to_owned(), merge_col.finish());

        // 18. DETACH DELETE speed on loaded small graph
        let del_n = config.single_ops.min(200).min(small_graph.nodes.len());
        let mut del_col = LatencyCollector::with_capacity(del_n);
        for i in 0..del_n {
            let start = Instant::now();
            self.execute(
                "MATCH (p:Person {uid: $uid}) DETACH DELETE p",
                Some(json!({ "uid": i as i64 })),
            )?;
            del_col.record_duration(start.elapsed(), 1);
        }
        out.insert("delete_node_detach".to_owned(), del_col.finish());

        // 19. Batch large (100k full / 5k quick) node + edge writes
        let (large_nodes_metric, large_edges_metric) =
            self.bench_batch_ingest(large_graph, 1, wrap_tx)?;
        out.insert("write_batch_nodes_100k".to_owned(), large_nodes_metric);
        out.insert("write_batch_edges_100k".to_owned(), large_edges_metric);

        self.clear_benchmark_data(wrap_tx)?;
        Ok(())
    }

    fn bench_batch_ingest(
        &self,
        graph: &SyntheticGraph,
        iterations: usize,
        wrap_tx: bool,
    ) -> Result<(MetricSummary, MetricSummary), String> {
        let node_chunk_size = self.config.node_batch_chunk_size.max(1);
        let edge_chunk_size = self.config.edge_batch_chunk_size.max(1);
        // Single-statement `UNWIND` CREATE commits in one atomic `CreateNodesBatch` /
        // `CreateEdgesBatch` WAL frame + single `sync_data()`, matching Neo4j `/tx/commit`.
        let node_query = node_batch_cypher(false);
        let edge_query = edge_batch_cypher();

        // Pre-encode request payloads outside the timed loop (mirrors `neo4j.rs` pre-encoding).
        let node_chunks: Vec<Value> = graph
            .nodes
            .chunks(node_chunk_size)
            .map(encode_person_rows_param)
            .collect();
        let edge_chunks: Vec<Value> = graph
            .edges
            .chunks(edge_chunk_size)
            .map(encode_edge_rows_param)
            .collect();

        let mut node_col = LatencyCollector::with_capacity(iterations);
        let mut edge_col = LatencyCollector::with_capacity(iterations);

        for _ in 0..iterations {
            self.clear_benchmark_data(wrap_tx)?;

            let n_start = Instant::now();
            for chunk_params in &node_chunks {
                self.execute(node_query, Some(chunk_params.clone()))?;
            }
            node_col.record_duration(n_start.elapsed(), graph.nodes.len() as u64);

            let e_start = Instant::now();
            for chunk_params in &edge_chunks {
                self.execute(edge_query, Some(chunk_params.clone()))?;
            }
            edge_col.record_duration(e_start.elapsed(), graph.edges.len() as u64);
        }

        Ok((node_col.finish(), edge_col.finish()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workload::{WorkloadScale, DEFAULT_SEED};
    use std::net::TcpListener;

    #[test]
    fn encodes_list_of_lists_params_without_nested_objects() {
        let g = SyntheticGraph::generate(12, 3, DEFAULT_SEED);

        let node_params = encode_person_rows_param(&g.nodes);
        let Some(node_rows) = node_params.get("rows").and_then(Value::as_array) else {
            panic!("expected 'rows' array in node params");
        };
        assert_eq!(node_rows.len(), g.nodes.len());
        for (idx, row) in node_rows.iter().enumerate() {
            let Some(arr) = row.as_array() else {
                panic!("expected list row, got {row:?}");
            };
            assert_eq!(arr.len(), 4);
            assert_eq!(arr[0].as_i64(), Some(g.nodes[idx].uid));
            assert_eq!(arr[1].as_i64(), Some(g.nodes[idx].age));
            assert_eq!(arr[2].as_str(), Some(g.nodes[idx].city.as_str()));
            assert!(arr[3].as_f64().is_some());
            for elem in arr {
                assert!(!elem.is_object(), "nested objects rejected by StudioApp");
            }
        }

        let edge_params = encode_edge_rows_param(&g.edges);
        let Some(edge_rows) = edge_params.get("rows").and_then(Value::as_array) else {
            panic!("expected 'rows' array in edge params");
        };
        assert_eq!(edge_rows.len(), g.edges.len());
        for (idx, row) in edge_rows.iter().enumerate() {
            let Some(arr) = row.as_array() else {
                panic!("expected list row, got {row:?}");
            };
            assert_eq!(arr.len(), 4);
            assert_eq!(arr[0].as_i64(), Some(g.edges[idx].src_uid));
            assert_eq!(arr[1].as_i64(), Some(g.edges[idx].dst_uid));
            assert_eq!(arr[2].as_i64(), Some(g.edges[idx].since));
            assert!(arr[3].as_f64().is_some());
        }

        let script_tx = format_edge_batch_script(&g.edges[..2], true);
        assert!(script_tx.starts_with("BEGIN;\n"));
        assert!(script_tx.ends_with("COMMIT"));
        assert!(script_tx.contains("MATCH (a:Person {uid:"));
        assert!(script_tx.contains("CREATE (a)-[:KNOWS {since:"));

        let script_plain = format_edge_batch_script(&g.edges[..2], false);
        assert!(!script_plain.contains("BEGIN"));
        assert!(!script_plain.contains("COMMIT"));

        assert!(node_batch_cypher(true).starts_with("BEGIN; UNWIND $rows AS r"));
        assert!(node_batch_cypher(true).ends_with("COMMIT"));
        assert_eq!(
            node_batch_cypher(false),
            "UNWIND $rows AS r CREATE (:Person {uid: r[0], age: r[1], city: r[2], score: r[3]})"
        );
        assert_eq!(
            edge_batch_cypher(),
            "UNWIND $rows AS r MATCH (a:Person {uid: r[0]}), (b:Person {uid: r[1]}) CREATE (a)-[:KNOWS {since: r[2], weight: r[3]}]->(b)"
        );
        let default_cfg = RustHttpConfig::default();
        assert_eq!(default_cfg.node_batch_chunk_size, 5_000);
        assert_eq!(default_cfg.edge_batch_chunk_size, 5_000);

        let del_script = format_delete_uids_script(&[1000, 1001], true);
        assert!(del_script.starts_with("BEGIN;\n"));
        assert!(del_script.contains("MATCH (p:Person {uid: 1000}) DETACH DELETE p;"));
        assert!(del_script.contains("MATCH (p:Person {uid: 1001}) DETACH DELETE p;"));
        assert!(del_script.ends_with("COMMIT"));
    }

    #[test]
    fn unreachable_rust_http_gracefully_skips_and_formats_repro_command() {
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(l) => l,
            Err(err) => panic!("failed to bind ephemeral test port: {err}"),
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => panic!("failed to read local addr: {err}"),
        };
        drop(listener);

        let cfg = RustHttpConfig {
            url: format!("http://127.0.0.1:{port}"),
            connect_timeout_secs: 1,
            request_timeout_secs: 1,
            ..RustHttpConfig::default()
        };
        let client = RustHttpClient::new(cfg);
        assert_eq!(
            client.health_url(),
            format!("http://127.0.0.1:{port}/api/health")
        );
        assert_eq!(
            client.query_url(),
            format!("http://127.0.0.1:{port}/api/query")
        );
        assert_eq!(
            client.clear_url(),
            format!("http://127.0.0.1:{port}/api/clear")
        );

        let wcfg = WorkloadConfig::for_scale(WorkloadScale::Quick);
        let g = SyntheticGraph::generate(20, 2, DEFAULT_SEED);
        let (status, metrics) = client.run_suite(&wcfg, &g, &g);

        assert!(metrics.is_empty());
        match status {
            RustHttpStatus::Skipped { reason } => {
                assert!(!reason.is_empty());
                let warning = format_skip_warning(&reason);
                assert!(warning.contains(DOCKER_COMPARE_REPRO_COMMAND));
            }
            other => panic!("expected RustHttpStatus::Skipped, got {other:?}"),
        }
    }
}
