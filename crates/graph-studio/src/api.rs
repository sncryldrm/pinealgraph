//! Core HTTP routing, REST JSON API handlers, graph subgraph extraction, and benchmark
//! comparison loader behind the zero-lock [`StudioApp`].

use crate::demo::seed_demo_graph;
use graph_core::{
    CompactionStats, Direction, Edge, GraphError, GraphStore, Node, NodeId, PropertyMap,
    PropertyValue, Result,
};
use graph_engine::{
    EvalValue, ExecutionStats, PhysicalPlan, PreparedQuery, QueryEngine, QueryParams, QueryResult,
};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use serde::de::{DeserializeSeed, Error as DeError, MapAccess, SeqAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Number, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::Instant;

const INDEX_HTML: &str = include_str!("../static/index.html");
const STYLES_CSS: &str = include_str!("../static/styles.css");
const APP_JS: &str = include_str!("../static/app.js");

/// Maximum number of nodes included in the `/api/overview` graph preview.
const OVERVIEW_GRAPH_NODE_LIMIT: usize = 150;

/// Maximum number of pre-parsed Cypher statements retained in [`StudioApp::prepared_cache`].
const MAX_PREPARED_CACHE: usize = 256;

/// Architectural fairness note surfaced alongside benchmark comparisons.
const BENCHMARK_FAIRNESS_NOTE: &str = "rust-graph-db runs embedded in-process directly over dense memory arenas (zero TCP/HTTP/JSON framing overhead), whereas Neo4j 5 CE runs in a separate JVM container accessed over loopback HTTP (POST /db/neo4j/tx/commit, fixed 1G heap / 512M pagecache). Multi-record writes use create_*_batch vs. UNWIND batching after warm-up iterations.";

/// Serialized HTTP response produced by [`StudioApp::handle_request`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code (e.g., `200`, `400`, `404`, `405`, `500`).
    pub status: u16,
    /// `Content-Type` header value.
    pub content_type: &'static str,
    /// Response payload bytes.
    pub body: Vec<u8>,
    /// Whether this response is dynamic API data that should disable browser caching.
    pub no_cache: bool,
}

impl HttpResponse {
    fn static_asset(content_type: &'static str, body: &'static str) -> Self {
        Self {
            status: 200,
            content_type,
            body: body.as_bytes().to_vec(),
            no_cache: false,
        }
    }

    fn json<T: Serialize>(status: u16, payload: &T) -> Self {
        let mut bytes = Vec::with_capacity(512);
        match serde_json::to_writer(&mut bytes, payload) {
            Ok(()) => Self {
                status,
                content_type: "application/json; charset=utf-8",
                body: bytes,
                no_cache: true,
            },
            Err(err) => Self::error(500, format!("failed to serialize JSON response: {err}")),
        }
    }

    /// Constructs a JSON error response `{ "ok": false, "error": ... }`.
    pub fn error(status: u16, message: impl Into<String>) -> Self {
        let payload = ErrorResponse {
            ok: false,
            error: message.into(),
        };
        let bytes = serde_json::to_vec(&payload)
            .unwrap_or_else(|_| br#"{"ok":false,"error":"internal serialization error"}"#.to_vec());
        Self {
            status,
            content_type: "application/json; charset=utf-8",
            body: bytes,
            no_cache: true,
        }
    }
}

#[derive(Debug)]
struct CachedPrepared {
    prepared: PreparedQuery,
    template_plan: Option<(u64, Option<PhysicalPlan>)>,
}

/// Zero-lock Graph Studio application owning `InMemoryGraphStore` and `QueryEngine` directly.
///
/// Designed to run on a single-threaded request loop (or directly inside unit tests)
/// using `&mut self` with zero mutexes or `RwLock`s.
#[derive(Debug)]
pub struct StudioApp {
    store: InMemoryGraphStore,
    engine: QueryEngine,
    prepared_cache: HashMap<String, CachedPrepared>,
    baseline_path: PathBuf,
}

impl StudioApp {
    /// Creates a new `StudioApp` wrapping an already-opened store and benchmark baseline path.
    pub fn new(store: InMemoryGraphStore, baseline_path: PathBuf) -> Self {
        Self::with_engine(store, QueryEngine::new(), baseline_path)
    }

    /// Creates a new `StudioApp` using a preconfigured [`QueryEngine`] (e.g. with custom plugins).
    pub fn with_engine(
        store: InMemoryGraphStore,
        engine: QueryEngine,
        baseline_path: PathBuf,
    ) -> Self {
        Self {
            store,
            engine,
            prepared_cache: HashMap::new(),
            baseline_path,
        }
    }

    /// Returns a shared reference to the embedded [`QueryEngine`].
    #[inline]
    pub const fn engine(&self) -> &QueryEngine {
        &self.engine
    }

    /// Returns a mutable reference to the embedded [`QueryEngine`] for plugin registration.
    #[inline]
    pub fn engine_mut(&mut self) -> &mut QueryEngine {
        &mut self.engine
    }

    /// Executes a single Cypher query using the schema-versioned prepared & template cache.
    pub fn execute_cypher_cached(
        &mut self,
        cypher: &str,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let schema_ver = self.store.schema_version();
        self.ensure_template_cached(cypher, schema_ver)?;
        let entry = self.prepared_cache.get(cypher).ok_or_else(|| {
            graph_core::GraphError::Execution("prepared query cache missing entry".to_owned())
        })?;
        match &entry.template_plan {
            Some((ver, Some(plan))) if *ver == schema_ver => {
                self.engine
                    .execute_prepared_plan(&mut self.store, &entry.prepared, plan, params)
            }
            _ => self
                .engine
                .execute_prepared(&mut self.store, &entry.prepared, params),
        }
    }

    fn ensure_prepared_cached(&mut self, stmt: &str) -> Result<()> {
        if !self.prepared_cache.contains_key(stmt) {
            let prepared = self.engine.prepare(stmt)?;
            if self.prepared_cache.len() >= MAX_PREPARED_CACHE {
                self.prepared_cache.clear();
            }
            self.prepared_cache.insert(
                stmt.to_owned(),
                CachedPrepared {
                    prepared,
                    template_plan: None,
                },
            );
        }
        Ok(())
    }

    fn ensure_template_cached(&mut self, stmt: &str, schema_version: u64) -> Result<()> {
        self.ensure_prepared_cached(stmt)?;
        let needs_plan = match self.prepared_cache.get(stmt) {
            Some(entry) => match entry.template_plan {
                Some((ver, _)) => ver != schema_version,
                None => true,
            },
            None => true,
        };
        if needs_plan {
            let plan = {
                let entry = self.prepared_cache.get(stmt).ok_or_else(|| {
                    graph_core::GraphError::Execution(
                        "prepared query cache missing entry".to_owned(),
                    )
                })?;
                self.engine.plan_template(&self.store, &entry.prepared)?
            };
            if let Some(entry) = self.prepared_cache.get_mut(stmt) {
                entry.template_plan = Some((schema_version, plan));
            }
        }
        Ok(())
    }

    /// Opens an [`InMemoryGraphStore`] with `config`, optionally seeding the demo graph if empty.
    pub fn open(
        config: StorageConfig,
        baseline_path: PathBuf,
        seed_demo_if_empty: bool,
    ) -> Result<Self> {
        let mut store = InMemoryGraphStore::open(config)?;
        if seed_demo_if_empty && store.node_count() == 0 {
            seed_demo_graph(&mut store)?;
        }
        Ok(Self::new(store, baseline_path))
    }

    /// Returns a shared reference to the underlying graph store.
    #[inline]
    pub fn store(&self) -> &InMemoryGraphStore {
        &self.store
    }

    /// Returns a mutable reference to the underlying graph store.
    #[inline]
    pub fn store_mut(&mut self) -> &mut InMemoryGraphStore {
        &mut self.store
    }

    /// Returns the configured benchmark baseline JSON path.
    #[inline]
    pub fn baseline_path(&self) -> &Path {
        &self.baseline_path
    }

    /// Dispatches one HTTP request directly against the owned store and query engine.
    pub fn handle_request(&mut self, method: &str, raw_path: &str, body: &[u8]) -> HttpResponse {
        let (path, query_str) = match raw_path.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (raw_path, None),
        };

        if method == "OPTIONS" {
            return HttpResponse {
                status: 204,
                content_type: "text/plain; charset=utf-8",
                body: Vec::new(),
                no_cache: true,
            };
        }

        match (method, path) {
            ("GET", "/" | "/index.html") => {
                HttpResponse::static_asset("text/html; charset=utf-8", INDEX_HTML)
            }
            ("GET", "/styles.css") => {
                HttpResponse::static_asset("text/css; charset=utf-8", STYLES_CSS)
            }
            ("GET", "/app.js") => {
                HttpResponse::static_asset("application/javascript; charset=utf-8", APP_JS)
            }
            ("GET", "/api/health") => self.handle_health(),
            ("GET", "/api/overview") => self.handle_overview(),
            ("POST", "/api/query") => self.handle_query(body),
            ("POST", "/api/explain") => self.handle_explain(body),
            ("POST", "/api/profile") => self.handle_profile(body),
            ("POST", "/api/indexes") => self.handle_create_index(body),
            ("DELETE", "/api/indexes") => self.handle_delete_index(body, query_str),
            ("POST", "/api/constraints") => self.handle_create_constraint(body),
            ("DELETE", "/api/constraints") => self.handle_delete_constraint(body, query_str),
            ("POST", "/api/seed") => self.handle_seed(),
            ("POST", "/api/clear") => self.handle_clear(),
            ("POST", "/api/flush") => self.handle_flush(),
            ("POST", "/api/compact") => self.handle_compact(),
            ("GET", "/api/benchmarks") => self.handle_benchmarks(),
            (
                _,
                "/" | "/index.html" | "/styles.css" | "/app.js" | "/api/health" | "/api/overview"
                | "/api/query" | "/api/explain" | "/api/profile" | "/api/indexes"
                | "/api/constraints" | "/api/seed" | "/api/clear" | "/api/flush" | "/api/compact"
                | "/api/benchmarks",
            ) => HttpResponse::error(405, format!("method {method} not allowed for {path}")),
            _ => HttpResponse::error(404, format!("route not found: {path}")),
        }
    }

    fn handle_health(&self) -> HttpResponse {
        HttpResponse::json(
            200,
            &HealthResponse {
                status: "ok",
                version: env!("CARGO_PKG_VERSION"),
            },
        )
    }

    fn build_overview(&self) -> OverviewResponse {
        let labels = self
            .store
            .list_labels()
            .into_iter()
            .map(|(name, count)| NameCountDto { name, count })
            .collect();

        let rel_types = self
            .store
            .list_rel_types()
            .into_iter()
            .map(|(name, count)| NameCountDto { name, count })
            .collect();

        let indexes = self.collect_indexes();
        let range_indexes = self.collect_range_indexes();
        let constraints = self.collect_constraints();

        let wal_path_ref = self.store.config().wal_path();
        let wal_bytes = wal_path_ref.and_then(|p| std::fs::metadata(p).ok().map(|m| m.len()));
        let wal_path = wal_path_ref.map(|p| p.to_string_lossy().into_owned());

        let sync_mode = if wal_path.is_none() {
            "in-memory"
        } else {
            match self.store.config().sync_mode() {
                SyncMode::Fsync => "fsync",
                SyncMode::Buffered => "buffered",
            }
        };

        let graph = self.sample_overview_graph(OVERVIEW_GRAPH_NODE_LIMIT);

        OverviewResponse {
            node_count: self.store.node_count(),
            edge_count: self.store.edge_count(),
            labels,
            rel_types,
            indexes,
            range_indexes,
            constraints,
            wal_path,
            wal_bytes,
            sync_mode,
            graph,
        }
    }

    fn sample_overview_graph(&self, max_nodes: usize) -> GraphPayloadDto {
        let mut nodes_map = BTreeMap::<u64, GraphNodeDto>::new();
        let mut sampled_ids = BTreeSet::<NodeId>::new();

        self.store.for_each_node_id(&mut |id| {
            if sampled_ids.len() >= max_nodes {
                return ControlFlow::Break(());
            }
            if let Some(node) = self.store.get_node(id) {
                sampled_ids.insert(id);
                nodes_map.insert(id.as_u64(), node_to_dto(node));
            }
            ControlFlow::Continue(())
        });

        let mut edges_map = BTreeMap::<u64, GraphEdgeDto>::new();
        for &src_id in &sampled_ids {
            self.store
                .for_each_neighbor(src_id, Direction::Outgoing, None, &mut |entry| {
                    if sampled_ids.contains(&entry.neighbor_id) {
                        if let Some(edge) = self.store.get_edge(entry.edge_id) {
                            edges_map.insert(edge.id.as_u64(), edge_to_dto(edge));
                        }
                    }
                    ControlFlow::Continue(())
                });
        }

        GraphPayloadDto {
            nodes: nodes_map.into_values().collect(),
            edges: edges_map.into_values().collect(),
        }
    }

    fn collect_indexes(&self) -> Vec<IndexDto> {
        self.store
            .list_property_indexes()
            .into_iter()
            .map(|(label, property)| IndexDto { label, property })
            .collect()
    }

    fn collect_range_indexes(&self) -> Vec<IndexDto> {
        self.store
            .list_range_indexes()
            .into_iter()
            .map(|(label, property)| IndexDto { label, property })
            .collect()
    }

    fn collect_constraints(&self) -> Vec<IndexDto> {
        self.store
            .list_unique_constraints()
            .into_iter()
            .map(|(label, property)| IndexDto { label, property })
            .collect()
    }

    fn handle_overview(&self) -> HttpResponse {
        HttpResponse::json(200, &self.build_overview())
    }

    fn execute_cached_stmt(
        &mut self,
        stmt: &str,
        params: &QueryParams,
        compact: bool,
        plans: &mut Vec<String>,
        schema_changed: &mut bool,
    ) -> std::result::Result<QueryResult, HttpResponse> {
        if compact {
            self.execute_cypher_cached(stmt, params)
                .map_err(|err| graph_error_to_response(&err))
        } else {
            if let Err(err) = self.ensure_prepared_cached(stmt) {
                return Err(graph_error_to_response(&err));
            }
            let Some(entry) = self.prepared_cache.get(stmt) else {
                return Err(HttpResponse::error(
                    500,
                    "prepared query cache missing entry",
                ));
            };
            let plan = match self
                .engine
                .explain_prepared(&self.store, &entry.prepared, params)
            {
                Ok(p) => p,
                Err(err) => return Err(graph_error_to_response(&err)),
            };
            if !entry.prepared.is_explain() && is_schema_mutation_plan(&plan) {
                *schema_changed = true;
            }
            plans.push(plan.explain());
            self.engine
                .execute_prepared_plan(&mut self.store, &entry.prepared, &plan, params)
                .map_err(|err| graph_error_to_response(&err))
        }
    }

    fn handle_query(&mut self, body: &[u8]) -> HttpResponse {
        let req: CypherRequest = match parse_json_body(body) {
            Ok(parsed) => parsed,
            Err(resp) => return resp,
        };
        let params = req.params.unwrap_or_default();

        let start = Instant::now();
        let mut total_stats = ExecutionStats::default();
        let mut last_result = QueryResult::default();
        let mut plans = Vec::new();
        let mut profiles = Vec::new();
        let mut schema_changed = false;

        if !req.cypher.contains(';') {
            let stmt = req.cypher.trim();
            if stmt.is_empty() {
                return HttpResponse::error(400, "Cypher query must not be empty");
            }
            match self.execute_cached_stmt(
                stmt,
                &params,
                req.compact,
                &mut plans,
                &mut schema_changed,
            ) {
                Ok(res) => {
                    total_stats.merge(&res.stats);
                    if let Some(prof) = &res.profile {
                        profiles.push(prof.clone());
                    }
                    last_result = res;
                }
                Err(resp) => return resp,
            }
        } else {
            let statements = split_statements(&req.cypher);
            if statements.is_empty() {
                return HttpResponse::error(400, "Cypher query must not be empty");
            }
            if !req.compact {
                plans.reserve(statements.len());
            }
            for stmt in &statements {
                match self.execute_cached_stmt(
                    stmt,
                    &params,
                    req.compact,
                    &mut plans,
                    &mut schema_changed,
                ) {
                    Ok(res) => {
                        total_stats.merge(&res.stats);
                        if let Some(prof) = &res.profile {
                            profiles.push(prof.clone());
                        }
                        last_result = res;
                    }
                    Err(resp) => return resp,
                }
            }
        }

        let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let profile = if profiles.is_empty() {
            None
        } else {
            Some(profiles.join("\n---\n"))
        };

        if req.compact {
            return HttpResponse::json(
                200,
                &CompactQueryResponse {
                    ok: true,
                    columns: &last_result.columns,
                    rows: CompactRows(&last_result.rows),
                    stats: &total_stats,
                    elapsed_us,
                    profile: &profile,
                },
            );
        }

        let table = last_result.format_table_with_stats(&total_stats);
        let (rows, graph) = self.serialize_result_rows_and_graph(&last_result);
        let plan_text = plans.join("\n---\n");

        HttpResponse::json(
            200,
            &QueryResponse {
                ok: true,
                columns: last_result.columns,
                rows,
                graph,
                stats: total_stats,
                elapsed_us,
                table,
                plan: plan_text,
                profile,
                schema_changed,
            },
        )
    }

    fn serialize_result_rows_and_graph(
        &self,
        result: &QueryResult,
    ) -> (Vec<Vec<CellDto>>, GraphPayloadDto) {
        let mut nodes_map = BTreeMap::<u64, GraphNodeDto>::new();
        let mut edges_map = BTreeMap::<u64, GraphEdgeDto>::new();
        let mut serialized_rows = Vec::with_capacity(result.rows.len());

        for row in &result.rows {
            let mut cells = Vec::with_capacity(row.len());
            for val in row {
                let cell = self.eval_value_to_cell(val, &mut nodes_map, &mut edges_map);
                cells.push(cell);
            }
            serialized_rows.push(cells);
        }

        // Automatically include all live edges connecting any pair of nodes already present
        // in the result subgraph so queries like `MATCH (n:Person) RETURN n` render richly.
        let present_ids: Vec<NodeId> = nodes_map.keys().copied().map(NodeId::new).collect();
        for src_id in present_ids {
            self.store
                .for_each_neighbor(src_id, Direction::Outgoing, None, &mut |entry| {
                    if nodes_map.contains_key(&entry.neighbor_id.as_u64()) {
                        let eid = entry.edge_id.as_u64();
                        if let std::collections::btree_map::Entry::Vacant(slot) =
                            edges_map.entry(eid)
                        {
                            if let Some(edge) = self.store.get_edge(entry.edge_id) {
                                slot.insert(edge_to_dto(edge));
                            }
                        }
                    }
                    ControlFlow::Continue(())
                });
        }

        let graph = GraphPayloadDto {
            nodes: nodes_map.into_values().collect(),
            edges: edges_map.into_values().collect(),
        };

        (serialized_rows, graph)
    }

    fn eval_value_to_cell(
        &self,
        val: &EvalValue,
        nodes_map: &mut BTreeMap<u64, GraphNodeDto>,
        edges_map: &mut BTreeMap<u64, GraphEdgeDto>,
    ) -> CellDto {
        let kind = match val {
            EvalValue::Node(_) => "node",
            EvalValue::Edge(_) => "edge",
            EvalValue::Path { .. } => "path",
            EvalValue::Scalar(_) | EvalValue::Map(_) | EvalValue::List(_) => "scalar",
        };
        let value = self.eval_value_to_json_and_collect(val, nodes_map, edges_map);
        CellDto {
            kind,
            display: val.to_string(),
            value,
        }
    }

    fn eval_value_to_json_and_collect(
        &self,
        val: &EvalValue,
        nodes_map: &mut BTreeMap<u64, GraphNodeDto>,
        edges_map: &mut BTreeMap<u64, GraphEdgeDto>,
    ) -> Value {
        match val {
            EvalValue::Node(node) => {
                let dto = node_to_dto(node);
                nodes_map.insert(dto.id, dto.clone());
                serde_json::to_value(&dto).unwrap_or(Value::Null)
            }
            EvalValue::Edge(edge) => {
                let dto = edge_to_dto(edge);
                edges_map.insert(dto.id, dto.clone());
                if let Some(src_node) = self.store.get_node(edge.src) {
                    nodes_map
                        .entry(src_node.id.as_u64())
                        .or_insert_with(|| node_to_dto(src_node));
                }
                if let Some(dst_node) = self.store.get_node(edge.dst) {
                    nodes_map
                        .entry(dst_node.id.as_u64())
                        .or_insert_with(|| node_to_dto(dst_node));
                }
                serde_json::to_value(&dto).unwrap_or(Value::Null)
            }
            EvalValue::Path { nodes, edges } => {
                let mut path_nodes = Vec::with_capacity(nodes.len());
                for &nid in nodes {
                    if let Some(node) = self.store.get_node(nid) {
                        let dto = node_to_dto(node);
                        nodes_map.entry(dto.id).or_insert_with(|| dto.clone());
                        path_nodes.push(dto);
                    }
                }
                let mut path_edges = Vec::with_capacity(edges.len());
                for &eid in edges {
                    if let Some(edge) = self.store.get_edge(eid) {
                        let dto = edge_to_dto(edge);
                        edges_map.entry(dto.id).or_insert_with(|| dto.clone());
                        if let Some(src_node) = self.store.get_node(edge.src) {
                            nodes_map
                                .entry(src_node.id.as_u64())
                                .or_insert_with(|| node_to_dto(src_node));
                        }
                        if let Some(dst_node) = self.store.get_node(edge.dst) {
                            nodes_map
                                .entry(dst_node.id.as_u64())
                                .or_insert_with(|| node_to_dto(dst_node));
                        }
                        path_edges.push(dto);
                    }
                }
                let path_dto = PathDto {
                    length: edges.len(),
                    nodes: path_nodes,
                    edges: path_edges,
                };
                serde_json::to_value(&path_dto).unwrap_or(Value::Null)
            }
            EvalValue::Scalar(prop) => property_value_to_json(prop),
            EvalValue::Map(entries) => {
                let mut map = Map::with_capacity(entries.len());
                for (k, v) in entries {
                    map.insert(
                        k.clone(),
                        self.eval_value_to_json_and_collect(v, nodes_map, edges_map),
                    );
                }
                Value::Object(map)
            }
            EvalValue::List(items) => Value::Array(
                items
                    .iter()
                    .map(|item| self.eval_value_to_json_and_collect(item, nodes_map, edges_map))
                    .collect(),
            ),
        }
    }

    fn handle_explain(&self, body: &[u8]) -> HttpResponse {
        let req: CypherRequest = match parse_json_body(body) {
            Ok(parsed) => parsed,
            Err(resp) => return resp,
        };
        let params = req.params.unwrap_or_default();

        let statements = split_statements(&req.cypher);
        if statements.is_empty() {
            return HttpResponse::error(400, "Cypher query must not be empty");
        }

        let mut plans = Vec::with_capacity(statements.len());
        for stmt in &statements {
            if let Some(entry) = self.prepared_cache.get(stmt) {
                match self
                    .engine
                    .explain_prepared(&self.store, &entry.prepared, &params)
                {
                    Ok(plan) => plans.push(plan.explain()),
                    Err(err) => return HttpResponse::error(400, err.to_string()),
                }
            } else {
                match self.engine.explain_with_params(&self.store, stmt, &params) {
                    Ok(plan) => plans.push(plan.explain()),
                    Err(err) => return HttpResponse::error(400, err.to_string()),
                }
            }
        }

        HttpResponse::json(
            200,
            &ExplainResponse {
                ok: true,
                plan: plans.join("\n---\n"),
            },
        )
    }

    fn handle_profile(&mut self, body: &[u8]) -> HttpResponse {
        let req: CypherRequest = match parse_json_body(body) {
            Ok(parsed) => parsed,
            Err(resp) => return resp,
        };
        let params = req.params.unwrap_or_default();

        let statements = split_statements(&req.cypher);
        if statements.is_empty() {
            return HttpResponse::error(400, "Cypher query must not be empty");
        }

        let start = Instant::now();
        let mut total_stats = ExecutionStats::default();
        let mut last_result = QueryResult::default();
        let mut profiles = Vec::with_capacity(statements.len());
        let mut schema_changed = false;

        for stmt in &statements {
            if let Err(err) = self.ensure_prepared_cached(stmt) {
                return graph_error_to_response(&err);
            }
            let Some(entry) = self.prepared_cache.get(stmt) else {
                return HttpResponse::error(500, "prepared query cache missing entry");
            };
            let plan = match self
                .engine
                .explain_prepared(&self.store, &entry.prepared, &params)
            {
                Ok(p) => p,
                Err(err) => return graph_error_to_response(&err),
            };
            if is_schema_mutation_plan(&plan) {
                schema_changed = true;
            }
            match self
                .engine
                .profile_prepared_plan(&mut self.store, &plan, &params)
            {
                Ok(res) => {
                    total_stats.merge(&res.stats);
                    profiles.push(res.profile.clone().unwrap_or_default());
                    last_result = res;
                }
                Err(err) => return graph_error_to_response(&err),
            }
        }

        let elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);

        let table = last_result.format_table_with_stats(&total_stats);
        let (rows, graph) = self.serialize_result_rows_and_graph(&last_result);
        let profile_text = profiles.join("\n---\n");

        HttpResponse::json(
            200,
            &ProfileResponse {
                ok: true,
                columns: last_result.columns,
                rows,
                graph,
                stats: total_stats,
                elapsed_us,
                table,
                profile: profile_text,
                schema_changed,
            },
        )
    }

    fn handle_create_index(&mut self, body: &[u8]) -> HttpResponse {
        let req: IndexRequest = match parse_json_body(body) {
            Ok(parsed) => parsed,
            Err(resp) => return resp,
        };

        let label = req.label.trim();
        let property = req.property.trim();
        if label.is_empty() || property.is_empty() {
            return HttpResponse::error(400, "both 'label' and 'property' must be non-empty");
        }

        let kind = match parse_index_kind(req.kind.as_deref()) {
            Ok(k) => k,
            Err(resp) => return resp,
        };

        let res = match kind {
            ApiIndexKind::Exact => {
                GraphStore::create_property_index(&mut self.store, label, property)
            }
            ApiIndexKind::Range => GraphStore::create_range_index(&mut self.store, label, property),
        };
        if let Err(err) = res {
            return graph_error_to_response(&err);
        }

        HttpResponse::json(
            200,
            &IndexMutationResponse {
                ok: true,
                kind: kind.as_str(),
                removed: None,
                indexes: self.collect_indexes(),
                range_indexes: self.collect_range_indexes(),
            },
        )
    }

    fn handle_delete_index(&mut self, body: &[u8], query_str: Option<&str>) -> HttpResponse {
        let req = if body.iter().all(|b| b.is_ascii_whitespace()) {
            match parse_index_query_params(query_str) {
                Some(parsed) => parsed,
                None => {
                    return HttpResponse::error(
                        400,
                        "expected JSON body with 'label' and 'property'",
                    );
                }
            }
        } else {
            match parse_json_body::<IndexRequest>(body) {
                Ok(parsed) => parsed,
                Err(resp) => return resp,
            }
        };

        let label = req.label.trim();
        let property = req.property.trim();
        if label.is_empty() || property.is_empty() {
            return HttpResponse::error(400, "both 'label' and 'property' must be non-empty");
        }

        let kind = match parse_index_kind(req.kind.as_deref()) {
            Ok(k) => k,
            Err(resp) => return resp,
        };

        let removed = match kind {
            ApiIndexKind::Exact => {
                match GraphStore::drop_property_index(&mut self.store, label, property) {
                    Ok(existed) => existed,
                    Err(err) => return graph_error_to_response(&err),
                }
            }
            ApiIndexKind::Range => {
                match GraphStore::drop_range_index(&mut self.store, label, property) {
                    Ok(existed) => existed,
                    Err(err) => return graph_error_to_response(&err),
                }
            }
        };

        HttpResponse::json(
            200,
            &IndexMutationResponse {
                ok: true,
                kind: kind.as_str(),
                removed: Some(removed),
                indexes: self.collect_indexes(),
                range_indexes: self.collect_range_indexes(),
            },
        )
    }

    fn handle_create_constraint(&mut self, body: &[u8]) -> HttpResponse {
        let req: ConstraintRequest = match parse_json_body(body) {
            Ok(parsed) => parsed,
            Err(resp) => return resp,
        };

        let label = req.label.trim();
        let property = req.property.trim();
        if label.is_empty() || property.is_empty() {
            return HttpResponse::error(400, "both 'label' and 'property' must be non-empty");
        }

        if let Err(err) = GraphStore::create_unique_constraint(&mut self.store, label, property) {
            return graph_error_to_response(&err);
        }

        HttpResponse::json(
            200,
            &ConstraintMutationResponse {
                ok: true,
                removed: None,
                constraints: self.collect_constraints(),
            },
        )
    }

    fn handle_delete_constraint(&mut self, body: &[u8], query_str: Option<&str>) -> HttpResponse {
        let req = if body.iter().all(|b| b.is_ascii_whitespace()) {
            match parse_constraint_query_params(query_str) {
                Some(parsed) => parsed,
                None => {
                    return HttpResponse::error(
                        400,
                        "expected JSON body with 'label' and 'property'",
                    );
                }
            }
        } else {
            match parse_json_body::<ConstraintRequest>(body) {
                Ok(parsed) => parsed,
                Err(resp) => return resp,
            }
        };

        let label = req.label.trim();
        let property = req.property.trim();
        if label.is_empty() || property.is_empty() {
            return HttpResponse::error(400, "both 'label' and 'property' must be non-empty");
        }

        let removed = match GraphStore::drop_unique_constraint(&mut self.store, label, property) {
            Ok(existed) => existed,
            Err(err) => return graph_error_to_response(&err),
        };

        HttpResponse::json(
            200,
            &ConstraintMutationResponse {
                ok: true,
                removed: Some(removed),
                constraints: self.collect_constraints(),
            },
        )
    }

    fn handle_seed(&mut self) -> HttpResponse {
        if self.store.node_count() > 0 {
            if let Err(err) = self
                .engine
                .execute(&mut self.store, "MATCH (n) DETACH DELETE n")
            {
                return HttpResponse::error(
                    500,
                    format!("failed to reset store before seed: {err}"),
                );
            }
        }

        let summary = match seed_demo_graph(&mut self.store) {
            Ok(s) => s,
            Err(err) => {
                return HttpResponse::error(500, format!("failed to seed demo graph: {err}"))
            }
        };

        let overview = self.build_overview();
        HttpResponse::json(
            200,
            &SeedResponse {
                ok: true,
                seeded_nodes: summary.nodes_created,
                seeded_edges: summary.edges_created,
                overview,
            },
        )
    }

    fn handle_clear(&mut self) -> HttpResponse {
        let res = match self
            .engine
            .execute(&mut self.store, "MATCH (n) DETACH DELETE n")
        {
            Ok(r) => r,
            Err(err) => return HttpResponse::error(500, format!("failed to clear graph: {err}")),
        };

        let overview = self.build_overview();
        HttpResponse::json(
            200,
            &ClearResponse {
                ok: true,
                stats: res.stats,
                overview,
            },
        )
    }

    fn handle_flush(&mut self) -> HttpResponse {
        match GraphStore::flush(&mut self.store) {
            Ok(()) => HttpResponse::json(200, &OkResponse { ok: true }),
            Err(err) => HttpResponse::error(500, format!("failed to flush store: {err}")),
        }
    }

    fn handle_compact(&mut self) -> HttpResponse {
        match GraphStore::compact_wal(&mut self.store) {
            Ok(stats) => HttpResponse::json(200, &CompactResponse { ok: true, stats }),
            Err(err) => HttpResponse::error(500, format!("failed to compact WAL: {err}")),
        }
    }

    fn handle_benchmarks(&self) -> HttpResponse {
        let raw = match std::fs::read_to_string(&self.baseline_path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return HttpResponse::json(
                    200,
                    &BenchmarksResponse {
                        available: false,
                        path: self.baseline_path.to_string_lossy().into_owned(),
                        baseline: None,
                        neo4j_comparison: Neo4jComparisonDto::unavailable(),
                        fairness_note: BENCHMARK_FAIRNESS_NOTE,
                        error: None,
                    },
                );
            }
            Err(err) => {
                return HttpResponse::json(
                    200,
                    &BenchmarksResponse {
                        available: false,
                        path: self.baseline_path.to_string_lossy().into_owned(),
                        baseline: None,
                        neo4j_comparison: Neo4jComparisonDto::unavailable(),
                        fairness_note: BENCHMARK_FAIRNESS_NOTE,
                        error: Some(format!("failed to read baseline file: {err}")),
                    },
                );
            }
        };

        let baseline: Value = match serde_json::from_str(&raw) {
            Ok(val) => val,
            Err(err) => {
                return HttpResponse::json(
                    200,
                    &BenchmarksResponse {
                        available: false,
                        path: self.baseline_path.to_string_lossy().into_owned(),
                        baseline: None,
                        neo4j_comparison: Neo4jComparisonDto::unavailable(),
                        fairness_note: BENCHMARK_FAIRNESS_NOTE,
                        error: Some(format!("invalid baseline JSON: {err}")),
                    },
                );
            }
        };

        let log_path = self.baseline_path.with_file_name("BENCHMARK_LOG.md");
        let neo4j_comparison = load_neo4j_comparison_from_log(&log_path)
            .unwrap_or_else(Neo4jComparisonDto::unavailable);

        HttpResponse::json(
            200,
            &BenchmarksResponse {
                available: true,
                path: self.baseline_path.to_string_lossy().into_owned(),
                baseline: Some(baseline),
                neo4j_comparison,
                fairness_note: BENCHMARK_FAIRNESS_NOTE,
                error: None,
            },
        )
    }
}

// --- DTO Types ---

#[derive(Debug, Serialize)]
struct ErrorResponse {
    ok: bool,
    error: String,
}

#[derive(Debug, Serialize)]
struct OkResponse {
    ok: bool,
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

#[derive(Debug, Serialize)]
struct NameCountDto {
    name: String,
    count: usize,
}

#[derive(Debug, Serialize)]
struct IndexDto {
    label: String,
    property: String,
}

#[derive(Debug, Clone, Serialize)]
struct GraphNodeDto {
    id: u64,
    labels: Vec<String>,
    properties: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
struct GraphEdgeDto {
    id: u64,
    src: u64,
    dst: u64,
    rel_type: String,
    properties: Map<String, Value>,
}

#[derive(Debug, Serialize)]
struct PathDto {
    length: usize,
    nodes: Vec<GraphNodeDto>,
    edges: Vec<GraphEdgeDto>,
}

#[derive(Debug, Serialize)]
struct GraphPayloadDto {
    nodes: Vec<GraphNodeDto>,
    edges: Vec<GraphEdgeDto>,
}

#[derive(Debug, Serialize)]
struct OverviewResponse {
    node_count: usize,
    edge_count: usize,
    labels: Vec<NameCountDto>,
    rel_types: Vec<NameCountDto>,
    indexes: Vec<IndexDto>,
    range_indexes: Vec<IndexDto>,
    constraints: Vec<IndexDto>,
    wal_path: Option<String>,
    wal_bytes: Option<u64>,
    sync_mode: &'static str,
    graph: GraphPayloadDto,
}

#[derive(Debug, Serialize)]
struct CompactResponse {
    ok: bool,
    stats: CompactionStats,
}

#[derive(Debug, Serialize)]
struct SeedResponse {
    ok: bool,
    seeded_nodes: usize,
    seeded_edges: usize,
    #[serde(flatten)]
    overview: OverviewResponse,
}

#[derive(Debug, Serialize)]
struct ClearResponse {
    ok: bool,
    stats: ExecutionStats,
    #[serde(flatten)]
    overview: OverviewResponse,
}

#[derive(Debug, Deserialize)]
struct CypherRequest {
    cypher: String,
    #[serde(default, deserialize_with = "deserialize_optional_query_params")]
    params: Option<QueryParams>,
    #[serde(default)]
    compact: bool,
}

fn deserialize_optional_query_params<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<QueryParams>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ParamsObjectVisitor;

    impl<'de> Visitor<'de> for ParamsObjectVisitor {
        type Value = Option<QueryParams>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object for 'params'")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut out = QueryParams::new();
            while let Some(key) = map.next_key::<String>()? {
                let val = map.next_value_seed(EvalValueSeed { key: &key })?;
                out.insert(key, val);
            }
            Ok(Some(out))
        }
    }

    deserializer.deserialize_any(ParamsObjectVisitor)
}

struct EvalValueSeed<'a> {
    key: &'a str,
}

impl<'de> DeserializeSeed<'de> for EvalValueSeed<'_> {
    type Value = EvalValue;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for EvalValueSeed<'_> {
    type Value = EvalValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a scalar, list, or map parameter value")
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(EvalValue::null())
    }

    fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(EvalValue::null())
    }

    fn visit_bool<E>(self, v: bool) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(EvalValue::from(v))
    }

    fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(EvalValue::from(v))
    }

    fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        match i64::try_from(v) {
            Ok(i) => Ok(EvalValue::from(i)),
            Err(_) => Ok(EvalValue::from(v as f64)),
        }
    }

    fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        if v.is_finite() {
            Ok(EvalValue::from(v))
        } else {
            Err(E::custom(format!(
                "parameter '${}' contains a non-finite number",
                self.key
            )))
        }
    }

    fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(EvalValue::from(v))
    }

    fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E>
    where
        E: DeError,
    {
        Ok(EvalValue::from(v))
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(elem) = seq.next_element_seed(EvalValueSeed { key: self.key })? {
            items.push(elem);
        }
        Ok(EvalValue::from_list(items))
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut out = BTreeMap::new();
        while let Some(k) = map.next_key::<String>()? {
            let v = map.next_value_seed(EvalValueSeed { key: self.key })?;
            out.insert(k, v);
        }
        Ok(EvalValue::Map(out))
    }
}

#[derive(Serialize)]
struct CompactQueryResponse<'a> {
    ok: bool,
    columns: &'a [String],
    rows: CompactRows<'a>,
    stats: &'a ExecutionStats,
    elapsed_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: &'a Option<String>,
}

struct CompactRows<'a>(&'a [Vec<EvalValue>]);

impl Serialize for CompactRows<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(self.0.iter().map(|row| CompactRow(row)))
    }
}

struct CompactRow<'a>(&'a [EvalValue]);

impl Serialize for CompactRow<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_seq(self.0.iter().map(CompactEvalValue))
    }
}

struct CompactEvalValue<'a>(&'a EvalValue);

impl Serialize for CompactEvalValue<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self.0 {
            EvalValue::Scalar(pv) => CompactPropertyValue(pv).serialize(serializer),
            EvalValue::List(items) => serializer.collect_seq(items.iter().map(CompactEvalValue)),
            EvalValue::Map(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (k, v) in entries {
                    map.serialize_entry(k, &CompactEvalValue(v))?;
                }
                map.end()
            }
            EvalValue::Node(node) => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("id", &node.id.as_u64())?;
                map.serialize_entry("labels", &node.labels)?;
                map.serialize_entry("properties", &CompactPropertyMap(&node.properties))?;
                map.end()
            }
            EvalValue::Edge(edge) => {
                let mut map = serializer.serialize_map(Some(5))?;
                map.serialize_entry("id", &edge.id.as_u64())?;
                map.serialize_entry("src", &edge.src.as_u64())?;
                map.serialize_entry("dst", &edge.dst.as_u64())?;
                map.serialize_entry("rel_type", &edge.rel_type)?;
                map.serialize_entry("properties", &CompactPropertyMap(&edge.properties))?;
                map.end()
            }
            EvalValue::Path { nodes, edges } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("length", &edges.len())?;
                let node_ids: Vec<u64> = nodes.iter().map(|id| id.as_u64()).collect();
                let edge_ids: Vec<u64> = edges.iter().map(|id| id.as_u64()).collect();
                map.serialize_entry("nodes", &node_ids)?;
                map.serialize_entry("edges", &edge_ids)?;
                map.end()
            }
        }
    }
}

struct CompactPropertyMap<'a>(&'a PropertyMap);

impl Serialize for CompactPropertyMap<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in self.0 {
            map.serialize_entry(k, &CompactPropertyValue(v))?;
        }
        map.end()
    }
}

struct CompactPropertyValue<'a>(&'a PropertyValue);

impl Serialize for CompactPropertyValue<'_> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self.0 {
            PropertyValue::Null => serializer.serialize_unit(),
            PropertyValue::Bool(b) => serializer.serialize_bool(*b),
            PropertyValue::Int(i) => serializer.serialize_i64(*i),
            PropertyValue::Float(f) => {
                if f.is_finite() {
                    serializer.serialize_f64(*f)
                } else {
                    serializer.serialize_str(&f.to_string())
                }
            }
            PropertyValue::String(s) => serializer.serialize_str(s),
            PropertyValue::List(items) => {
                serializer.collect_seq(items.iter().map(CompactPropertyValue))
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct CellDto {
    kind: &'static str,
    display: String,
    value: Value,
}

#[derive(Debug, Serialize)]
struct QueryResponse {
    ok: bool,
    columns: Vec<String>,
    rows: Vec<Vec<CellDto>>,
    graph: GraphPayloadDto,
    stats: ExecutionStats,
    elapsed_us: u64,
    table: String,
    plan: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    schema_changed: bool,
}

#[derive(Debug, Serialize)]
struct ProfileResponse {
    ok: bool,
    columns: Vec<String>,
    rows: Vec<Vec<CellDto>>,
    graph: GraphPayloadDto,
    stats: ExecutionStats,
    elapsed_us: u64,
    table: String,
    profile: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    schema_changed: bool,
}

#[derive(Debug, Serialize)]
struct ExplainResponse {
    ok: bool,
    plan: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApiIndexKind {
    Exact,
    Range,
}

impl ApiIndexKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Range => "range",
        }
    }
}

#[derive(Debug, Deserialize)]
struct IndexRequest {
    label: String,
    property: String,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, Serialize)]
struct IndexMutationResponse {
    ok: bool,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed: Option<bool>,
    indexes: Vec<IndexDto>,
    range_indexes: Vec<IndexDto>,
}

#[derive(Debug, Deserialize)]
struct ConstraintRequest {
    label: String,
    property: String,
}

#[derive(Debug, Serialize)]
struct ConstraintMutationResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed: Option<bool>,
    constraints: Vec<IndexDto>,
}

#[derive(Debug, Serialize)]
struct Neo4jScenarioDto {
    name: String,
    category: String,
    ops_per_sec: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
}

#[derive(Debug, Serialize)]
struct Neo4jComparisonDto {
    available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded_at_utc: Option<String>,
    scenarios: BTreeMap<String, Neo4jScenarioDto>,
}

impl Neo4jComparisonDto {
    fn unavailable() -> Self {
        Self {
            available: false,
            source: None,
            version: None,
            recorded_at_utc: None,
            scenarios: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Serialize)]
struct BenchmarksResponse {
    available: bool,
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline: Option<Value>,
    neo4j_comparison: Neo4jComparisonDto,
    fairness_note: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

// --- Serialization & Parsing Helpers ---

fn parse_json_body<T: for<'de> Deserialize<'de>>(
    body: &[u8],
) -> std::result::Result<T, HttpResponse> {
    if body.is_empty() {
        return Err(HttpResponse::error(400, "request body must be valid JSON"));
    }
    serde_json::from_slice(body)
        .map_err(|err| HttpResponse::error(400, format!("invalid JSON request body: {err}")))
}

fn graph_error_to_response(err: &GraphError) -> HttpResponse {
    let status = match err {
        GraphError::ConstraintViolation { .. } => 409,
        GraphError::Io(_) | GraphError::WalCorruption { .. } => 500,
        _ => 400,
    };
    HttpResponse::error(status, err.to_string())
}

const fn is_schema_mutation_plan(plan: &PhysicalPlan) -> bool {
    matches!(
        plan,
        PhysicalPlan::CreateIndexOp { .. }
            | PhysicalPlan::DropIndexOp { .. }
            | PhysicalPlan::CreateConstraintOp { .. }
            | PhysicalPlan::DropConstraintOp { .. }
    )
}

fn parse_index_kind(raw: Option<&str>) -> std::result::Result<ApiIndexKind, HttpResponse> {
    let Some(text) = raw else {
        return Ok(ApiIndexKind::Exact);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("exact") {
        Ok(ApiIndexKind::Exact)
    } else if trimmed.eq_ignore_ascii_case("range") {
        Ok(ApiIndexKind::Range)
    } else {
        Err(HttpResponse::error(
            400,
            format!("invalid index kind '{trimmed}' (expected 'exact' or 'range')"),
        ))
    }
}

fn parse_index_query_params(query: Option<&str>) -> Option<IndexRequest> {
    let q = query?;
    let mut label = None;
    let mut property = None;
    let mut kind = None;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = percent_decode(v);
            match k {
                "label" => label = Some(decoded),
                "property" => property = Some(decoded),
                "kind" => kind = Some(decoded),
                _ => {}
            }
        }
    }
    Some(IndexRequest {
        label: label?,
        property: property?,
        kind,
    })
}

fn parse_constraint_query_params(query: Option<&str>) -> Option<ConstraintRequest> {
    let q = query?;
    let mut label = None;
    let mut property = None;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = percent_decode(v);
            match k {
                "label" => label = Some(decoded),
                "property" => property = Some(decoded),
                _ => {}
            }
        }
    }
    Some(ConstraintRequest {
        label: label?,
        property: property?,
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2])) {
                out.push((hi << 4) | lo);
                idx += 3;
                continue;
            }
        }
        if bytes[idx] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[idx]);
        }
        idx += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn node_to_dto(node: &Node) -> GraphNodeDto {
    GraphNodeDto {
        id: node.id.as_u64(),
        labels: node.labels.clone(),
        properties: property_map_to_json(&node.properties),
    }
}

fn edge_to_dto(edge: &Edge) -> GraphEdgeDto {
    GraphEdgeDto {
        id: edge.id.as_u64(),
        src: edge.src.as_u64(),
        dst: edge.dst.as_u64(),
        rel_type: edge.rel_type.clone(),
        properties: property_map_to_json(&edge.properties),
    }
}

fn property_map_to_json(props: &PropertyMap) -> Map<String, Value> {
    let mut map = Map::with_capacity(props.len());
    for (k, v) in props {
        map.insert(k.clone(), property_value_to_json(v));
    }
    map
}

fn property_value_to_json(value: &PropertyValue) -> Value {
    match value {
        PropertyValue::Null => Value::Null,
        PropertyValue::Bool(b) => Value::Bool(*b),
        PropertyValue::Int(i) => Value::Number(Number::from(*i)),
        PropertyValue::Float(f) => Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(f.to_string())),
        PropertyValue::String(s) => Value::String(s.clone()),
        PropertyValue::List(items) => {
            Value::Array(items.iter().map(property_value_to_json).collect())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanMode {
    Normal,
    SingleQuote,
    DoubleQuote,
    Backtick,
    LineComment,
    BlockComment,
}

/// Splits semicolon-separated Cypher statements while ignoring semicolons inside quotes or comments.
pub fn split_statements(input: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut mode = ScanMode::Normal;
    let mut stmt_start = 0usize;
    let mut chars = input.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        match mode {
            ScanMode::Normal => match ch {
                ';' => {
                    let segment = &input[stmt_start..idx];
                    if has_non_comment_content(segment) {
                        statements.push(segment.trim().to_owned());
                    }
                    stmt_start = idx + ch.len_utf8();
                }
                '\'' => mode = ScanMode::SingleQuote,
                '"' => mode = ScanMode::DoubleQuote,
                '`' => mode = ScanMode::Backtick,
                '/' => {
                    if let Some(&(_, next_ch)) = chars.peek() {
                        if next_ch == '/' {
                            chars.next();
                            mode = ScanMode::LineComment;
                        } else if next_ch == '*' {
                            chars.next();
                            mode = ScanMode::BlockComment;
                        }
                    }
                }
                _ => {}
            },
            ScanMode::SingleQuote => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '\'' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::DoubleQuote => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '"' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::Backtick => {
                if ch == '`' {
                    if let Some(&(_, '`')) = chars.peek() {
                        chars.next();
                    } else {
                        mode = ScanMode::Normal;
                    }
                }
            }
            ScanMode::LineComment => {
                if ch == '\n' || ch == '\r' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::BlockComment => {
                if ch == '*' {
                    if let Some(&(_, '/')) = chars.peek() {
                        chars.next();
                        mode = ScanMode::Normal;
                    }
                }
            }
        }
    }

    let tail = &input[stmt_start..];
    if has_non_comment_content(tail) {
        statements.push(tail.trim().to_owned());
    }

    statements
}

fn has_non_comment_content(input: &str) -> bool {
    let mut mode = ScanMode::Normal;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match mode {
            ScanMode::Normal => {
                if ch.is_whitespace() {
                    continue;
                }
                if ch == '/' {
                    if let Some(&next_ch) = chars.peek() {
                        if next_ch == '/' {
                            chars.next();
                            mode = ScanMode::LineComment;
                            continue;
                        }
                        if next_ch == '*' {
                            chars.next();
                            mode = ScanMode::BlockComment;
                            continue;
                        }
                    }
                }
                return true;
            }
            ScanMode::LineComment => {
                if ch == '\n' || ch == '\r' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::BlockComment => {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::SingleQuote | ScanMode::DoubleQuote | ScanMode::Backtick => return true,
        }
    }

    matches!(mode, ScanMode::BlockComment)
}

// --- Neo4j BENCHMARK_LOG.md parser ---

fn load_neo4j_comparison_from_log(log_path: &Path) -> Option<Neo4jComparisonDto> {
    let text = std::fs::read_to_string(log_path).ok()?;
    let mut latest: Option<Neo4jComparisonDto> = None;

    for section in text.split("\n## Run — ").skip(1) {
        let mut lines = section.lines();
        let header_line = lines.next().unwrap_or("");
        let recorded_at = header_line.split_whitespace().next().map(str::to_owned);

        let mut neo4j_version: Option<String> = None;
        let mut scenarios = BTreeMap::new();

        for line in lines {
            let trimmed = line.trim();
            if trimmed.starts_with("- **Neo4j 5 CE Status:** Available") {
                neo4j_version = extract_first_backtick(trimmed);
            } else if trimmed.starts_with('|')
                && !trimmed.starts_with("|---")
                && !trimmed.starts_with("| Category")
            {
                let cols: Vec<&str> = trimmed
                    .trim_matches('|')
                    .split('|')
                    .map(str::trim)
                    .collect();
                if cols.len() >= 6 {
                    let category = cols[0];
                    let name = cols[1];
                    let neo_ops_str = cols[4];
                    let neo_lat_str = cols[5];

                    if let (Some(scenario_id), Some(ops_per_sec), Some((p50, p95, p99))) = (
                        scenario_name_to_id(name),
                        parse_scaled_ops(neo_ops_str),
                        parse_percentiles(neo_lat_str),
                    ) {
                        scenarios.insert(
                            scenario_id.to_owned(),
                            Neo4jScenarioDto {
                                name: name.to_owned(),
                                category: category.to_owned(),
                                ops_per_sec,
                                p50_us: p50,
                                p95_us: p95,
                                p99_us: p99,
                            },
                        );
                    }
                }
            }
        }

        if !scenarios.is_empty() {
            latest = Some(Neo4jComparisonDto {
                available: true,
                source: Some(log_path.to_string_lossy().into_owned()),
                version: neo4j_version.or_else(|| Some("Neo4j 5 CE".to_owned())),
                recorded_at_utc: recorded_at,
                scenarios,
            });
        }
    }

    latest
}

fn extract_first_backtick(line: &str) -> Option<String> {
    let start = line.find('`')?;
    let rest = &line[start + 1..];
    let end = rest.find('`')?;
    Some(rest[..end].to_owned())
}

fn scenario_name_to_id(name: &str) -> Option<&'static str> {
    match name {
        "Single Node Write" => Some("write_single_node"),
        "Single Edge Write" => Some("write_single_edge"),
        "Batch Node Write (10k)" => Some("write_batch_nodes_10k"),
        "Batch Node Write (100k)" => Some("write_batch_nodes_100k"),
        "Property SET (Node)" => Some("property_set_node"),
        "DETACH DELETE (Node)" => Some("delete_node_detach"),
        "1-Hop Traversal (10k graph)" => Some("query_1hop_traversal"),
        "2-Hop Traversal (10k graph)" => Some("query_2hop_traversal"),
        "3-Hop Traversal (10k graph)" => Some("query_3hop_traversal"),
        "Filtered MATCH WHERE (10k graph)" => Some("query_filtered_where"),
        "Range Index Seek age 55..=58 (10k graph)" => Some("query_range_index_seek"),
        "Prepared 1-Hop Traversal (10k graph)" => Some("query_prepared_1hop"),
        "PageRank 10 iters (10k graph)" => Some("algo_pagerank_10k"),
        "Connected Components (10k graph)" => Some("algo_connected_components_10k"),
        "OPTIONAL MATCH + COALESCE (10k graph)" => Some("query_optional_match"),
        "WITH + Aggregation (10k graph)" => Some("query_with_aggregation"),
        "UNWIND + CASE (200 items, LIMIT 50)" => Some("query_unwind_case"),
        "shortestPath BFS 1..5 (10k graph)" => Some("query_shortest_path"),
        "MERGE Upsert ON CREATE/MATCH (10k graph)" => Some("query_merge_upsert"),
        "WAL Single Write (fsync=on)" => Some("wal_single_fsync_on"),
        "WAL Single Write (fsync=off)" => Some("wal_single_fsync_off"),
        "WAL Batch 10k Nodes (fsync=on)" => Some("wal_batch_10k_fsync_on"),
        "WAL Batch 10k Nodes (fsync=off)" => Some("wal_batch_10k_fsync_off"),
        other if other.starts_with("Batch Edge Write") => {
            if other.contains("100k") || other.contains("612.") {
                Some("write_batch_edges_100k")
            } else {
                Some("write_batch_edges_10k")
            }
        }
        other => {
            let lower = other.to_ascii_lowercase();
            if lower.contains("allshortestpaths") || lower.contains("all shortest paths") {
                Some("query_all_shortest_paths")
            } else if lower.contains("reduce") && lower.contains("map") {
                Some("query_reduce_map_projection")
            } else if lower.contains("wal") && lower.contains("compact") {
                Some("wal_compaction_10k")
            } else if lower.contains("range") && lower.contains("seek") {
                Some("query_range_index_seek")
            } else if lower.contains("prepared") && lower.contains("1-hop") {
                Some("query_prepared_1hop")
            } else if lower.contains("pagerank") {
                Some("algo_pagerank_10k")
            } else if lower.contains("connected components") {
                Some("algo_connected_components_10k")
            } else {
                None
            }
        }
    }
}

fn parse_scaled_ops(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with("SKIPPED") || s.starts_with("N/A") || s == "-" {
        return None;
    }
    if let Some(num) = s.strip_suffix('M') {
        num.trim().parse::<f64>().ok().map(|v| v * 1_000_000.0)
    } else if let Some(num) = s.strip_suffix('k') {
        num.trim().parse::<f64>().ok().map(|v| v * 1_000.0)
    } else {
        s.parse::<f64>().ok()
    }
}

fn parse_percentiles(raw: &str) -> Option<(f64, f64, f64)> {
    let mut parts = raw.split('/').map(|p| p.trim().parse::<f64>().ok());
    let p50 = parts.next()??;
    let p95 = parts.next()??;
    let p99 = parts.next()??;
    Some((p50, p95, p99))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_json(resp: &HttpResponse) -> Value {
        match serde_json::from_slice(&resp.body) {
            Ok(v) => v,
            Err(err) => panic!("failed to decode response JSON: {err}"),
        }
    }

    #[test]
    fn statement_splitter_handles_quotes_and_comments() {
        let stmts = split_statements(
            r#"
            // comment ; ignored
            CREATE (a:Person {name: 'Ada;Lovelace'});
            /* multi ; line */
            MATCH (n:Person) RETURN n;
            "#,
        );
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("'Ada;Lovelace'"));
        assert!(stmts[1].ends_with("MATCH (n:Person) RETURN n"));
    }

    #[test]
    fn direct_studio_app_handles_core_routes() {
        let mut app = StudioApp::new(
            InMemoryGraphStore::new_in_memory(),
            PathBuf::from("nonexistent-baseline.json"),
        );

        let health = app.handle_request("GET", "/api/health", &[]);
        assert_eq!(health.status, 200);
        let health_json = parse_json(&health);
        assert_eq!(health_json["status"], "ok");

        let seed = app.handle_request("POST", "/api/seed", &[]);
        assert_eq!(seed.status, 200);
        let seed_json = parse_json(&seed);
        assert_eq!(seed_json["ok"], true);
        assert!(seed_json["node_count"].as_u64().unwrap_or(0) >= 30);
        assert!(seed_json["edge_count"].as_u64().unwrap_or(0) >= 40);

        let query = app.handle_request(
            "POST",
            "/api/query",
            br#"{"cypher":"MATCH (n:Person) RETURN n LIMIT 5"}"#,
        );
        assert_eq!(query.status, 200);
        let q_json = parse_json(&query);
        assert_eq!(q_json["ok"], true);
        assert_eq!(q_json["rows"].as_array().map(Vec::len), Some(5));
        assert_eq!(q_json["graph"]["nodes"].as_array().map(Vec::len), Some(5));

        let bench = app.handle_request("GET", "/api/benchmarks", &[]);
        assert_eq!(bench.status, 200);
        let b_json = parse_json(&bench);
        assert_eq!(b_json["available"], false);

        let bad = app.handle_request("POST", "/api/query", br#"{"cypher":"INVALID CYPHER"}"#);
        assert_eq!(bad.status, 400);
        assert_eq!(parse_json(&bad)["ok"], false);
    }

    #[test]
    fn parses_scaled_ops_and_percentiles() {
        assert_eq!(parse_scaled_ops("31.3k"), Some(31_300.0));
        assert_eq!(parse_scaled_ops("14.33M"), Some(14_330_000.0));
        assert_eq!(parse_scaled_ops("164.8"), Some(164.8));
        assert_eq!(parse_scaled_ops("SKIPPED"), None);
        assert_eq!(
            parse_percentiles("4390.4 / 9900.2 / 14069.7"),
            Some((4390.4, 9900.2, 14069.7))
        );
        assert_eq!(
            scenario_name_to_id("allShortestPaths BFS 1..4 (10k graph)"),
            Some("query_all_shortest_paths")
        );
        assert_eq!(
            scenario_name_to_id("REDUCE + Map Projection (10k graph)"),
            Some("query_reduce_map_projection")
        );
        assert_eq!(
            scenario_name_to_id("WAL Compaction (10k -> 2k live)"),
            Some("wal_compaction_10k")
        );
        assert_eq!(
            scenario_name_to_id("Range Index Seek age 55..=58 (10k graph)"),
            Some("query_range_index_seek")
        );
        assert_eq!(
            scenario_name_to_id("Prepared 1-Hop Traversal (10k graph)"),
            Some("query_prepared_1hop")
        );
        assert_eq!(
            scenario_name_to_id("PageRank 10 iters (10k graph)"),
            Some("algo_pagerank_10k")
        );
        assert_eq!(
            scenario_name_to_id("Connected Components (10k graph)"),
            Some("algo_connected_components_10k")
        );
    }

    #[test]
    fn parses_and_validates_query_params() {
        let ok_req: std::result::Result<CypherRequest, _> =
            serde_json::from_value(serde_json::json!({
                "cypher": "RETURN 1",
                "params": {
                    "name": "Ada",
                    "age": 36,
                    "score": 98.5,
                    "active": true,
                    "empty": null,
                    "tags": ["rust", 1, false],
                    "nested": { "x": 1 },
                    "batch": [{ "id": "sw-1", "props": { "normalOpen": true } }]
                }
            }));
        assert!(ok_req.is_ok());
        if let Ok(req) = ok_req {
            assert!(!req.compact);
            let map = req.params.unwrap_or_default();
            assert_eq!(map.get("name"), Some(&EvalValue::from("Ada")));
            assert_eq!(map.get("age"), Some(&EvalValue::from(36_i64)));
            assert_eq!(map.get("score"), Some(&EvalValue::from(98.5)));
            assert_eq!(map.get("active"), Some(&EvalValue::from(true)));
            assert_eq!(map.get("empty"), Some(&EvalValue::null()));
            assert_eq!(
                map.get("tags"),
                Some(&EvalValue::Scalar(PropertyValue::List(vec![
                    PropertyValue::from("rust"),
                    PropertyValue::Int(1),
                    PropertyValue::Bool(false),
                ])))
            );
            assert!(
                matches!(map.get("nested"), Some(EvalValue::Map(m)) if m.get("x") == Some(&EvalValue::from(1_i64)))
            );
            assert!(matches!(map.get("batch"), Some(EvalValue::List(items)) if items.len() == 1));
        }

        // Omitted params defaults to None; compact flag deserializes cleanly.
        let omitted: std::result::Result<CypherRequest, _> =
            serde_json::from_value(serde_json::json!({ "cypher": "RETURN 1", "compact": true }));
        assert!(matches!(
            omitted,
            Ok(CypherRequest {
                params: None,
                compact: true,
                ..
            })
        ));

        // Non-object params rejected.
        for bad in [
            serde_json::json!([1, 2]),
            serde_json::json!("bad"),
            serde_json::json!(42),
            serde_json::json!(null),
        ] {
            let body = serde_json::json!({ "cypher": "RETURN 1", "params": bad });
            let err = serde_json::from_value::<CypherRequest>(body);
            assert!(
                err.is_err(),
                "expected invalid params to fail deserialization"
            );
        }
    }
}
