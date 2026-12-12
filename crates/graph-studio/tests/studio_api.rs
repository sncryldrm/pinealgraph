//! End-to-end HTTP integration tests for `graph-studio` over a real ephemeral HTTP/1.1
//! Keep-Alive listener using `ureq` and raw `TcpStream`.

use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use graph_studio::{RunningStudioServer, StudioApp, StudioServer};
use serde_json::{json, Value};
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use tempfile::tempdir;

fn ok<T, E: fmt::Display>(res: std::result::Result<T, E>, ctx: &str) -> T {
    match res {
        Ok(val) => val,
        Err(err) => panic!("{ctx}: {err}"),
    }
}

fn spawn_test_server(baseline_path: PathBuf) -> RunningStudioServer {
    let app = StudioApp::new(InMemoryGraphStore::new_in_memory(), baseline_path);
    let server = ok(StudioServer::bind("127.0.0.1:0", app), "bind StudioServer");
    ok(server.spawn_in_background(), "spawn StudioServer")
}

fn workspace_baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/baseline.json")
}

fn read_json_response(resp: ureq::Response, ctx: &str) -> Value {
    ok(resp.into_json::<Value>(), ctx)
}

#[test]
fn serves_static_ui_assets_and_health() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    // GET /
    let html_resp = ok(ureq::get(&format!("{base}/")).call(), "GET /");
    assert_eq!(html_resp.status(), 200);
    assert!(html_resp.content_type().contains("text/html"));
    let html = ok(html_resp.into_string(), "read index.html");
    assert!(html.contains("Rust Graph Studio"));
    assert!(html.contains("/styles.css"));
    assert!(html.contains("/app.js"));
    // Verify offline self-contained guarantee (zero external CDN links)
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));

    // GET /styles.css
    let css_resp = ok(
        ureq::get(&format!("{base}/styles.css")).call(),
        "GET /styles.css",
    );
    assert_eq!(css_resp.status(), 200);
    assert!(css_resp.content_type().contains("text/css"));
    let css = ok(css_resp.into_string(), "read styles.css");
    assert!(css.contains("--bg-canvas"));
    assert!(css.contains("[data-theme=\"light\"]"));

    // GET /app.js
    let js_resp = ok(ureq::get(&format!("{base}/app.js")).call(), "GET /app.js");
    assert_eq!(js_resp.status(), 200);
    assert!(js_resp.content_type().contains("javascript"));
    let js = ok(js_resp.into_string(), "read app.js");
    assert!(js.contains("GraphViewport"));
    assert!(js.contains("PropertyIndexSeek"));

    // GET /api/health
    let health_resp = ok(
        ureq::get(&format!("{base}/api/health")).call(),
        "GET /api/health",
    );
    assert_eq!(health_resp.status(), 200);
    let health = read_json_response(health_resp, "parse /api/health");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["version"], "0.1.0");

    server.shutdown();
}

#[test]
fn exercises_full_seed_overview_query_index_explain_clear_lifecycle() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    // 1. Seed rich Tech & Movies demo dataset
    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);
    let seed_json = read_json_response(seed_resp, "parse /api/seed");
    assert_eq!(seed_json["ok"], true);
    let node_count = seed_json["node_count"].as_u64().unwrap_or(0);
    let edge_count = seed_json["edge_count"].as_u64().unwrap_or(0);
    assert!(
        node_count >= 30,
        "expected >= 30 demo nodes, got {node_count}"
    );
    assert!(
        edge_count >= 45,
        "expected >= 45 demo edges, got {edge_count}"
    );

    // 2. GET /api/overview
    let overview_resp = ok(
        ureq::get(&format!("{base}/api/overview")).call(),
        "GET /api/overview",
    );
    assert_eq!(overview_resp.status(), 200);
    let overview = read_json_response(overview_resp, "parse /api/overview");
    assert_eq!(overview["node_count"], node_count);
    assert_eq!(overview["edge_count"], edge_count);
    assert_eq!(overview["sync_mode"], "in-memory");
    assert!(overview["wal_path"].is_null());
    assert_eq!(
        overview["graph"]["nodes"].as_array().map(Vec::len),
        Some(node_count as usize)
    );
    assert_eq!(
        overview["graph"]["edges"].as_array().map(Vec::len),
        Some(edge_count as usize)
    );

    let label_names: Vec<&str> = overview["labels"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item["name"].as_str())
                .collect()
        })
        .unwrap_or_default();
    for expected in ["City", "Company", "Movie", "Person", "Technology"] {
        assert!(
            label_names.contains(&expected),
            "missing demo label {expected} in {label_names:?}"
        );
    }

    let rel_names: Vec<&str> = overview["rel_types"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item["name"].as_str())
                .collect()
        })
        .unwrap_or_default();
    for expected in [
        "ACTED_IN", "BASED_IN", "BUILT", "DIRECTED", "KNOWS", "WORKS_AT",
    ] {
        assert!(
            rel_names.contains(&expected),
            "missing demo rel_type {expected} in {rel_names:?}"
        );
    }

    // 3. POST /api/query (returns nodes + induced edges + typed cells + table + stats + plan)
    let query_resp = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "MATCH (p:Person) RETURN p, p.name AS name LIMIT 12"
        })),
        "POST /api/query",
    );
    assert_eq!(query_resp.status(), 200);
    let q = read_json_response(query_resp, "parse /api/query");
    assert_eq!(q["ok"], true);
    assert_eq!(q["columns"], json!(["p", "name"]));
    let rows = ok(q["rows"].as_array().ok_or("rows missing"), "rows array");
    assert_eq!(rows.len(), 12);
    assert_eq!(rows[0][0]["kind"], "node");
    assert!(rows[0][0]["display"].is_string());
    assert!(rows[0][0]["value"]["properties"]["name"].is_string());
    assert_eq!(rows[0][1]["kind"], "scalar");
    assert!(q["elapsed_us"].is_u64());
    assert!(q["table"].as_str().unwrap_or("").contains("12 rows"));
    assert!(q["plan"].as_str().unwrap_or("").contains("LabelScan"));
    assert_eq!(q["graph"]["nodes"].as_array().map(Vec::len), Some(12));
    // Induced KNOWS edges connecting returned Person nodes should be automatically included!
    assert!(
        q["graph"]["edges"].as_array().map(Vec::len).unwrap_or(0) > 0,
        "expected induced edges between returned Person nodes"
    );

    // 4. Multi-statement semicolon-separated Cypher script
    let multi_resp = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "CREATE (x:Sandbox {name: 'TempNode'}); MATCH (x:Sandbox {name: 'TempNode'}) RETURN x.name AS created_name"
        })),
        "POST /api/query multi-statement",
    );
    assert_eq!(multi_resp.status(), 200);
    let mq = read_json_response(multi_resp, "parse multi-statement response");
    assert_eq!(mq["ok"], true);
    assert_eq!(mq["stats"]["nodes_created"], 1);
    assert_eq!(mq["rows"][0][0]["value"], "TempNode");

    // 5. EXPLAIN before index -> LabelScan
    let explain_before_resp = ok(
        ureq::post(&format!("{base}/api/explain")).send_json(json!({
            "cypher": "MATCH (p:Person {name: 'Ada Lovelace'}) RETURN p"
        })),
        "POST /api/explain before index",
    );
    assert_eq!(explain_before_resp.status(), 200);
    let explain_before = read_json_response(explain_before_resp, "parse explain before");
    assert_eq!(explain_before["ok"], true);
    let plan_before = explain_before["plan"].as_str().unwrap_or("");
    assert!(
        plan_before.contains("LabelScan"),
        "expected LabelScan before index, got:\n{plan_before}"
    );
    assert!(
        !plan_before.contains("PropertyIndexSeek"),
        "unexpected PropertyIndexSeek before index:\n{plan_before}"
    );

    // 6. POST /api/indexes -> create (Person, name) index
    let create_idx_resp = ok(
        ureq::post(&format!("{base}/api/indexes")).send_json(json!({
            "label": "Person",
            "property": "name"
        })),
        "POST /api/indexes",
    );
    assert_eq!(create_idx_resp.status(), 200);
    let idx_json = read_json_response(create_idx_resp, "parse POST /api/indexes");
    assert_eq!(idx_json["ok"], true);
    assert_eq!(
        idx_json["indexes"],
        json!([{ "label": "Person", "property": "name" }])
    );

    // 7. EXPLAIN after index -> PropertyIndexSeek!
    let explain_after_resp = ok(
        ureq::post(&format!("{base}/api/explain")).send_json(json!({
            "cypher": "MATCH (p:Person {name: 'Ada Lovelace'}) RETURN p"
        })),
        "POST /api/explain after index",
    );
    assert_eq!(explain_after_resp.status(), 200);
    let explain_after = read_json_response(explain_after_resp, "parse explain after");
    assert_eq!(explain_after["ok"], true);
    let plan_after = explain_after["plan"].as_str().unwrap_or("");
    assert!(
        plan_after.contains("PropertyIndexSeek"),
        "expected PropertyIndexSeek after index creation, got:\n{plan_after}"
    );

    // 8. DELETE /api/indexes -> drop index and confirm EXPLAIN falls back to LabelScan
    let del_idx_resp = ok(
        ureq::delete(&format!("{base}/api/indexes")).send_json(json!({
            "label": "Person",
            "property": "name"
        })),
        "DELETE /api/indexes",
    );
    assert_eq!(del_idx_resp.status(), 200);
    let del_idx = read_json_response(del_idx_resp, "parse DELETE /api/indexes");
    assert_eq!(del_idx["ok"], true);
    assert_eq!(del_idx["removed"], true);
    assert_eq!(del_idx["indexes"], json!([]));

    let explain_reverted = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/explain")).send_json(json!({
                "cypher": "MATCH (p:Person {name: 'Ada Lovelace'}) RETURN p"
            })),
            "POST /api/explain after drop",
        ),
        "parse explain after drop",
    );
    assert!(explain_reverted["plan"]
        .as_str()
        .unwrap_or("")
        .contains("LabelScan"));

    // 9. POST /api/flush
    let flush_resp = ok(
        ureq::post(&format!("{base}/api/flush")).call(),
        "POST /api/flush",
    );
    assert_eq!(flush_resp.status(), 200);
    assert_eq!(
        read_json_response(flush_resp, "parse /api/flush")["ok"],
        true
    );

    // 10. POST /api/clear -> removes all nodes and edges
    let clear_resp = ok(
        ureq::post(&format!("{base}/api/clear")).call(),
        "POST /api/clear",
    );
    assert_eq!(clear_resp.status(), 200);
    let clear_json = read_json_response(clear_resp, "parse /api/clear");
    assert_eq!(clear_json["ok"], true);
    assert_eq!(clear_json["node_count"], 0);
    assert_eq!(clear_json["edge_count"], 0);

    server.shutdown();
}

#[test]
fn benchmarks_endpoint_loads_existing_baseline_and_handles_missing_gracefully() {
    // Case A: Real workspace benchmarks/baseline.json (with sibling BENCHMARK_LOG.md)
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let resp = ok(
        ureq::get(&format!("{base}/api/benchmarks")).call(),
        "GET /api/benchmarks (existing)",
    );
    assert_eq!(resp.status(), 200);
    let body = read_json_response(resp, "parse /api/benchmarks");
    assert_eq!(body["available"], true);
    assert!(body["baseline"]["scenarios"]["write_batch_nodes_10k"]["ops_per_sec"].is_f64());
    assert!(body["fairness_note"]
        .as_str()
        .unwrap_or("")
        .contains("Neo4j"));
    assert_eq!(body["neo4j_comparison"]["available"], true);
    assert!(body["neo4j_comparison"]["scenarios"]["write_batch_nodes_10k"]["ops_per_sec"].is_f64());
    server.shutdown();

    // Case B: Missing baseline file -> clean { available: false }
    let tmp = ok(tempdir(), "create tempdir");
    let missing_path = tmp.path().join("does-not-exist.json");
    let server_missing = spawn_test_server(missing_path);
    let base_missing = server_missing.base_url();

    let resp_missing = ok(
        ureq::get(&format!("{base_missing}/api/benchmarks")).call(),
        "GET /api/benchmarks (missing)",
    );
    assert_eq!(resp_missing.status(), 200);
    let body_missing = read_json_response(resp_missing, "parse missing /api/benchmarks");
    assert_eq!(body_missing["available"], false);
    assert!(body_missing.get("baseline").is_none());
    server_missing.shutdown();
}

#[test]
fn returns_clean_400_and_404_errors_and_persists_wal_on_flush() {
    let tmp = ok(tempdir(), "create tempdir");
    let wal_path = tmp.path().join("studio_test.wal");
    let app = ok(
        StudioApp::open(
            StorageConfig::persistent(&wal_path, SyncMode::Buffered),
            tmp.path().join("missing.json"),
            false,
        ),
        "open WAL-backed StudioApp",
    );
    let server = ok(
        StudioServer::bind("127.0.0.1:0", app).and_then(StudioServer::spawn_in_background),
        "spawn WAL StudioServer",
    );
    let base = server.base_url();

    // Verify WAL metadata reported in /api/overview
    let overview = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "GET /api/overview WAL",
        ),
        "parse WAL overview",
    );
    assert_eq!(overview["sync_mode"], "buffered");
    assert!(overview["wal_path"]
        .as_str()
        .unwrap_or("")
        .contains("studio_test.wal"));

    // Invalid Cypher -> 400 Bad Request with { ok: false, error: "..." }
    let err_res = ureq::post(&format!("{base}/api/query")).send_json(json!({
        "cypher": "MATCH (n:Person WHERE broken"
    }));
    match err_res {
        Err(ureq::Error::Status(400, resp)) => {
            let err_json = read_json_response(resp, "parse 400 query error");
            assert_eq!(err_json["ok"], false);
            assert!(!err_json["error"].as_str().unwrap_or("").is_empty());
        }
        other => panic!("expected HTTP 400 for invalid Cypher, got: {other:?}"),
    }

    // Empty Cypher -> 400 Bad Request
    let empty_res = ureq::post(&format!("{base}/api/explain")).send_json(json!({
        "cypher": "   ;  // only comment"
    }));
    match empty_res {
        Err(ureq::Error::Status(400, resp)) => {
            let err_json = read_json_response(resp, "parse 400 empty explain");
            assert_eq!(err_json["ok"], false);
        }
        other => panic!("expected HTTP 400 for empty explain, got: {other:?}"),
    }

    // Unknown route -> 404 Not Found
    let not_found_res = ureq::get(&format!("{base}/api/does-not-exist")).call();
    match not_found_res {
        Err(ureq::Error::Status(404, resp)) => {
            let err_json = read_json_response(resp, "parse 404 response");
            assert_eq!(err_json["ok"], false);
        }
        other => panic!("expected HTTP 404 for unknown route, got: {other:?}"),
    }

    // Create data via /api/query + flush WAL, then reopen store directly to confirm durability
    let create_res = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "CREATE (a:Person {name: 'DurableNode'}) RETURN a"
        })),
        "create durable node",
    );
    assert_eq!(create_res.status(), 200);
    let flush_res = ok(
        ureq::post(&format!("{base}/api/flush")).call(),
        "flush buffered WAL",
    );
    assert_eq!(flush_res.status(), 200);

    server.shutdown();

    // Confirm WAL file is non-empty and recovers the node cleanly
    let meta = ok(fs::metadata(&wal_path), "stat WAL file");
    assert!(meta.len() > 12, "expected WAL records on disk");
    let reopened = ok(
        InMemoryGraphStore::open(StorageConfig::persistent(&wal_path, SyncMode::Fsync)),
        "reopen WAL store",
    );
    assert_eq!(graph_core::GraphStore::node_count(&reopened), 1);
}

#[test]
fn executes_all_studio_ui_advanced_cypher_presets_end_to_end() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    // Seed demo graph first
    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    let presets = [
        ("Full Graph", "MATCH (a)-[r]->(b) RETURN a, r, b LIMIT 80"),
        (
            "2-Hop Network",
            "MATCH (p:Person {name: 'Ada Lovelace'})-[:KNOWS*1..2]->(friend:Person) RETURN p, friend",
        ),
        (
            "Shortest Path",
            "MATCH p = shortestPath((a:Person {name: 'Ada Lovelace'})-[:KNOWS*1..6]-(b:Person {name: 'Christopher Nolan'})) RETURN p",
        ),
        (
            "OPTIONAL MATCH",
            "MATCH (p:Person) OPTIONAL MATCH (p)-[r:DIRECTED]->(m:Movie) RETURN p.name AS person, m.title AS directed_movie ORDER BY person",
        ),
        (
            "WITH + Aggregation",
            "MATCH (p:Person)-[:BASED_IN]->(c:City) WITH c.name AS city, COUNT(p) AS people, AVG(p.score) AS avg_score WHERE people >= 1 RETURN city, people, avg_score ORDER BY people DESC",
        ),
        (
            "UNWIND + CASE",
            "UNWIND ['Rust', 'Linux Kernel', 'Cypher'] AS tech MATCH (t:Technology {name: tech}) RETURN t.name AS tech, t.year AS year, CASE WHEN t.year >= 2010 THEN 'Modern' ELSE 'Classic' END AS era",
        ),
        (
            "MERGE Upsert",
            "MERGE (t:Technology {name: 'WebGPU'}) ON CREATE SET t.year = 2024, t.paradigm = 'GPU Compute' ON MATCH SET t.updated = true RETURN t",
        ),
        (
            "COLLECT + Map Graph Extraction",
            "MATCH (p:Person {name: 'Ada Lovelace'})-[:KNOWS]->(f:Person) RETURN {root: p, friends: COLLECT(f)} AS net",
        ),
    ];

    for (name, cypher) in presets {
        let resp = ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({ "cypher": cypher })),
            name,
        );
        assert_eq!(resp.status(), 200, "preset {name} failed HTTP status");
        let body = read_json_response(resp, name);
        assert_eq!(body["ok"], true, "preset {name} ok=false: {body}");
        assert!(
            !body["rows"].as_array().map(Vec::is_empty).unwrap_or(true),
            "preset {name} returned 0 rows"
        );
        if name == "Shortest Path" {
            assert_eq!(body["rows"][0][0]["kind"], "path");
            assert!(
                body["graph"]["nodes"].as_array().map(Vec::len).unwrap_or(0) >= 2,
                "Shortest Path should extract path nodes into graph payload"
            );
            assert!(
                body["graph"]["edges"].as_array().map(Vec::len).unwrap_or(0) >= 1,
                "Shortest Path should extract path edges into graph payload"
            );
        }
        if name == "COLLECT + Map Graph Extraction" {
            assert!(
                body["graph"]["nodes"].as_array().map(Vec::len).unwrap_or(0) >= 2,
                "Map/List collector should recursively extract nested nodes"
            );
        }
    }

    // Verify EXPLAIN prefix in /api/query does NOT mutate the store
    let before = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "overview before EXPLAIN CREATE",
        ),
        "parse overview",
    );
    let explain_create = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "EXPLAIN CREATE (ghost:Ghost {name: 'NeverCreated'})"
            })),
            "EXPLAIN CREATE via /api/query",
        ),
        "parse EXPLAIN CREATE",
    );
    assert_eq!(explain_create["ok"], true);
    assert_eq!(explain_create["columns"], json!(["plan"]));
    let after = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "overview after EXPLAIN CREATE",
        ),
        "parse overview after",
    );
    assert_eq!(before["node_count"], after["node_count"]);

    server.shutdown();
}

#[test]
fn parameterized_query_and_explain_support_and_validation() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    // 1. Parameterized query with string, numeric, boolean, list, and null params
    let resp = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "MATCH (p:Person {name: $name}) WHERE p.score >= $min_score AND p.active = $active AND p.name IN $allowed RETURN p.name AS name, $empty AS empty_val",
            "params": {
                "name": "Ada Lovelace",
                "min_score": 90.0,
                "active": true,
                "allowed": ["Ada Lovelace", "Alan Turing"],
                "empty": null
            }
        })),
        "POST /api/query with params",
    );
    assert_eq!(resp.status(), 200);
    let body = read_json_response(resp, "parse parameterized query");
    assert_eq!(body["ok"], true);
    assert_eq!(body["rows"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["rows"][0][0]["value"], "Ada Lovelace");
    assert!(body["rows"][0][1]["value"].is_null());

    // 2. Parameterized EXPLAIN uses PropertyIndexSeek when index exists
    let create_idx = ok(
        ureq::post(&format!("{base}/api/indexes")).send_json(json!({
            "label": "Person",
            "property": "name"
        })),
        "create (Person, name) index",
    );
    assert_eq!(create_idx.status(), 200);

    let explain_resp = ok(
        ureq::post(&format!("{base}/api/explain")).send_json(json!({
            "cypher": "MATCH (p:Person {name: $name}) RETURN p",
            "params": { "name": "Ada Lovelace" }
        })),
        "POST /api/explain with params",
    );
    assert_eq!(explain_resp.status(), 200);
    let explain_json = read_json_response(explain_resp, "parse parameterized explain");
    assert_eq!(explain_json["ok"], true);
    let plan = explain_json["plan"].as_str().unwrap_or("");
    assert!(
        plan.contains("PropertyIndexSeek"),
        "expected PropertyIndexSeek with $name param, got:\n{plan}"
    );

    // 3. Missing parameter -> 400 Bad Request
    let missing = ureq::post(&format!("{base}/api/query")).send_json(json!({
        "cypher": "MATCH (p:Person {name: $missing_param}) RETURN p",
        "params": {}
    }));
    match missing {
        Err(ureq::Error::Status(400, r)) => {
            let err_json = read_json_response(r, "parse missing param error");
            assert_eq!(err_json["ok"], false);
            assert!(
                err_json["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("missing_param"),
                "expected missing_param diagnostic, got: {err_json}"
            );
        }
        other => panic!("expected 400 for missing query parameter, got: {other:?}"),
    }

    // 4. Non-object params -> 400 Bad Request on /api/query, /api/explain, and /api/profile
    for endpoint in ["/api/query", "/api/explain", "/api/profile"] {
        for bad_params in [
            json!([1, 2, 3]),
            json!("not-an-object"),
            json!(42),
            json!(null),
        ] {
            let res = ureq::post(&format!("{base}{endpoint}")).send_json(json!({
                "cypher": "MATCH (p:Person) RETURN p LIMIT 1",
                "params": bad_params
            }));
            match res {
                Err(ureq::Error::Status(400, r)) => {
                    let err_json = read_json_response(r, "parse non-object params error");
                    assert_eq!(err_json["ok"], false);
                    assert!(
                        err_json["error"]
                            .as_str()
                            .unwrap_or("")
                            .contains("JSON object"),
                        "expected JSON object error on {endpoint}, got: {err_json}"
                    );
                }
                other => panic!("expected 400 for non-object params on {endpoint}, got: {other:?}"),
            }
        }
    }

    server.shutdown();
}

#[test]
fn profile_endpoint_and_profile_prefix_return_operator_telemetry() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    // 1. POST /api/profile with $params returns real rows + [rows=..., elapsed_us=...] profile tree
    let prof_resp = ok(
        ureq::post(&format!("{base}/api/profile")).send_json(json!({
            "cypher": "MATCH (p:Person {name: $name})-[r]-(x) RETURN p, r, x",
            "params": { "name": "Ada Lovelace" }
        })),
        "POST /api/profile",
    );
    assert_eq!(prof_resp.status(), 200);
    let prof = read_json_response(prof_resp, "parse /api/profile");
    assert_eq!(prof["ok"], true);
    assert_eq!(prof["columns"], json!(["p", "r", "x"]));
    assert!(!prof["rows"].as_array().map(Vec::is_empty).unwrap_or(true));
    assert!(prof["graph"]["nodes"].as_array().map(Vec::len).unwrap_or(0) >= 2);
    assert!(prof["elapsed_us"].is_u64());
    assert!(prof["table"].is_string());
    let profile_tree = prof["profile"].as_str().unwrap_or("");
    assert!(
        profile_tree.contains("[rows=") && profile_tree.contains("elapsed_us="),
        "expected operator profile telemetry, got:\n{profile_tree}"
    );

    // 2. POST /api/query with `PROFILE ...` prefix includes `profile` field alongside rows
    let q_prof_resp = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "PROFILE MATCH (p:Person)-[:BASED_IN]->(c:City) WITH c.name AS city, count(p) AS people, avg(p.score) AS avg_score RETURN city, people, avg_score ORDER BY people DESC"
        })),
        "POST /api/query with PROFILE prefix",
    );
    assert_eq!(q_prof_resp.status(), 200);
    let q_prof = read_json_response(q_prof_resp, "parse PROFILE query response");
    assert_eq!(q_prof["ok"], true);
    assert!(!q_prof["rows"].as_array().map(Vec::is_empty).unwrap_or(true));
    let q_profile_tree = q_prof["profile"].as_str().unwrap_or("");
    assert!(
        q_profile_tree.contains("[rows=") && q_profile_tree.contains("Aggregate"),
        "expected Aggregate operator profile telemetry, got:\n{q_profile_tree}"
    );

    // 3. Regular POST /api/query omits `profile` field
    let regular_resp = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "MATCH (c:City) RETURN c.name LIMIT 3"
        })),
        "POST /api/query regular",
    );
    let regular = read_json_response(regular_resp, "parse regular query");
    assert!(regular.get("profile").is_none());

    server.shutdown();
}

#[test]
fn compact_wal_endpoint_shrinks_file_and_reports_overview_wal_bytes() {
    let tmp = ok(tempdir(), "create WAL tempdir");
    let wal_path = tmp.path().join("compact_studio.wal");
    let app = ok(
        StudioApp::open(
            StorageConfig::persistent(&wal_path, SyncMode::Buffered),
            tmp.path().join("missing.json"),
            false,
        ),
        "open persistent StudioApp",
    );
    let server = ok(
        StudioServer::bind("127.0.0.1:0", app).and_then(StudioServer::spawn_in_background),
        "spawn persistent StudioServer",
    );
    let base = server.base_url();

    // Create persisted secondary index + 120 nodes, then delete 100 to generate WAL churn
    let idx_resp = ok(
        ureq::post(&format!("{base}/api/indexes")).send_json(json!({
            "label": "Item",
            "property": "seq"
        })),
        "create persisted index",
    );
    assert_eq!(idx_resp.status(), 200);

    let insert_resp = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "UNWIND range(1, 120) AS i CREATE (n:Item {seq: i, payload: 'wal-compaction-churn-record'})"
        })),
        "insert 120 nodes",
    );
    assert_eq!(insert_resp.status(), 200);

    let del_resp = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "MATCH (n:Item) WHERE n.seq <= 100 DETACH DELETE n"
        })),
        "delete 100 nodes",
    );
    assert_eq!(del_resp.status(), 200);

    let flush_resp = ok(
        ureq::post(&format!("{base}/api/flush")).call(),
        "flush WAL before compact",
    );
    assert_eq!(flush_resp.status(), 200);

    // /api/overview reports live wal_bytes on disk
    let ov_before = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "overview before compact",
        ),
        "parse overview before compact",
    );
    let wal_bytes_before = ov_before["wal_bytes"].as_u64().unwrap_or(0);
    assert!(
        wal_bytes_before > 1000,
        "expected substantial WAL before compaction, got {wal_bytes_before}"
    );
    assert_eq!(ov_before["node_count"], 20);

    // POST /api/compact shrinks WAL file cleanly
    let compact_resp = ok(
        ureq::post(&format!("{base}/api/compact")).call(),
        "POST /api/compact",
    );
    assert_eq!(compact_resp.status(), 200);
    let compact = read_json_response(compact_resp, "parse /api/compact");
    assert_eq!(compact["ok"], true);
    let bytes_before = compact["stats"]["bytes_before"].as_u64().unwrap_or(0);
    let bytes_after = compact["stats"]["bytes_after"].as_u64().unwrap_or(0);
    assert!(
        bytes_after > 0 && bytes_after < bytes_before,
        "expected WAL size to shrink: before={bytes_before}, after={bytes_after}"
    );
    assert_eq!(compact["stats"]["live_nodes"], 20);
    assert_eq!(compact["stats"]["live_edges"], 0);
    assert_eq!(compact["stats"]["persisted_indexes"], 1);

    let ov_after = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "overview after compact",
        ),
        "parse overview after compact",
    );
    assert_eq!(ov_after["wal_bytes"], bytes_after);

    server.shutdown();

    // Fresh reopen verifies exact 20 surviving nodes & persisted secondary index
    let reopened = ok(
        InMemoryGraphStore::open(StorageConfig::persistent(&wal_path, SyncMode::Fsync)),
        "reopen compacted WAL",
    );
    assert_eq!(graph_core::GraphStore::node_count(&reopened), 20);
    assert!(graph_core::GraphStore::has_property_index(
        &reopened, "Item", "seq"
    ));
}

#[test]
fn executes_all_phase5_presets_visual_edits_and_v2_ui_assets() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    // Verify SPA v2 UI assets remain 100% offline and include Phase 5 features
    let html = ok(
        ok(ureq::get(&format!("{base}/")).call(), "GET /").into_string(),
        "read v2 html",
    );
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));
    for id in [
        "btn-profile",
        "btn-compact",
        "btn-ref",
        "btn-toggle-params",
        "params-drawer",
        "btn-open-create-node",
        "btn-open-create-edge",
        "btn-export-png",
        "btn-export-csv",
        "modal-create",
        "modal-ref",
    ] {
        assert!(
            html.contains(id),
            "missing expected v2 UI element id `{id}`"
        );
    }

    let js = ok(
        ok(ureq::get(&format!("{base}/app.js")).call(), "GET /app.js").into_string(),
        "read v2 js",
    );
    for token in [
        "query_all_shortest_paths",
        "query_reduce_map_projection",
        "wal_compaction_10k",
        "CYPHER_REFERENCE",
        "mergeGraph",
        "exportPngDataUrl",
        "exportTableCsv",
    ] {
        assert!(
            js.contains(token),
            "missing expected v2 JS symbol `{token}`"
        );
    }

    // Seed demo graph
    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    // Execute every new Phase 5 preset end-to-end
    let phase5_presets: [(&str, &str, Option<Value>); 7] = [
        (
            "PROFILE Aggregation",
            "PROFILE MATCH (p:Person)-[:BASED_IN]->(c:City) WITH c.name AS city, count(p) AS people, avg(p.score) AS avg_score RETURN city, people, avg_score ORDER BY people DESC",
            None,
        ),
        (
            "All Shortest Paths",
            "MATCH (a:Person {name: 'Ada Lovelace'}), (b:Person {name: 'Christopher Nolan'}), p = allShortestPaths((a)-[:KNOWS*1..5]-(b)) RETURN length(p) AS hops, [n IN nodes(p) | n.name] AS path",
            None,
        ),
        (
            "Map Projection",
            "MATCH (p:Person)-[:BUILT]->(t:Technology) RETURN p { .name, .role, built: collect(t.name) } AS profile LIMIT 10",
            None,
        ),
        (
            "REDUCE & Power (^)",
            "UNWIND [1, 2, 3, 4, 5] AS n WITH collect(n ^ 2) AS squares RETURN squares, reduce(acc = 0.0, x IN squares | acc + x) AS sum_of_squares",
            None,
        ),
        (
            "Correlated CALL",
            "MATCH (p:Person) CALL { WITH p MATCH (p)-[:KNOWS]-(f:Person) RETURN count(f) AS degree } RETURN p.name, degree ORDER BY degree DESC LIMIT 8",
            None,
        ),
        ("SHOW Introspection", "SHOW LABELS", None),
        (
            "Parameterized ($name)",
            "MATCH (p:Person {name: $name})-[r]-(x) RETURN p, r, x",
            Some(json!({ "name": "Ada Lovelace" })),
        ),
    ];

    for (name, cypher, params) in phase5_presets {
        let payload = match params {
            Some(p) => json!({ "cypher": cypher, "params": p }),
            None => json!({ "cypher": cypher }),
        };
        let resp = ok(
            ureq::post(&format!("{base}/api/query")).send_json(payload),
            name,
        );
        assert_eq!(resp.status(), 200, "Phase 5 preset {name} failed HTTP");
        let body = read_json_response(resp, name);
        assert_eq!(body["ok"], true, "Phase 5 preset {name} ok=false: {body}");
        assert!(
            !body["rows"].as_array().map(Vec::is_empty).unwrap_or(true),
            "Phase 5 preset {name} returned 0 rows"
        );
        if name == "PROFILE Aggregation" {
            assert!(
                body["profile"].as_str().unwrap_or("").contains("[rows="),
                "PROFILE Aggregation preset should return profile tree"
            );
        }
        if name == "REDUCE & Power (^)" {
            assert_eq!(body["rows"][0][1]["value"], json!(55.0));
        }
    }

    // Exercise interactive visual editor & canvas double-click expand Cypher flows
    let expand = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH (n)-[r]-(m) WHERE id(n) = $id RETURN n, r, m LIMIT 50",
                "params": { "id": 0 }
            })),
            "double-click expand node #0",
        ),
        "parse expand",
    );
    assert_eq!(expand["ok"], true);
    assert!(
        expand["graph"]["edges"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0)
            >= 1
    );

    // Visual + Node -> + Edge -> Inspector Set/AddLabel/Remove -> Delete Edge -> Delete Node
    let created_node = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CREATE (n:`Researcher` {`name`: $p0, `score`: $p1}) RETURN n",
                "params": { "p0": "Barbara Liskov", "p1": 99.5 }
            })),
            "visual create node",
        ),
        "parse created node",
    );
    assert_eq!(created_node["ok"], true);
    let new_nid = created_node["graph"]["nodes"][0]["id"]
        .as_u64()
        .unwrap_or(999_999);

    let add_lbl = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH (n) WHERE id(n) = $id SET n:`TuringAward` RETURN n",
                "params": { "id": new_nid }
            })),
            "inspector add label",
        ),
        "parse add label",
    );
    assert_eq!(add_lbl["ok"], true);
    assert_eq!(
        add_lbl["graph"]["nodes"][0]["labels"],
        json!(["Researcher", "TuringAward"])
    );

    let created_edge = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH (a), (b) WHERE id(a) = $src AND id(b) = $dst CREATE (a)-[r:`MENTORED` {`year`: $p0}]->(b) RETURN a, r, b",
                "params": { "src": new_nid, "dst": 0, "p0": 2020 }
            })),
            "visual create edge",
        ),
        "parse created edge",
    );
    assert_eq!(created_edge["ok"], true);
    assert_eq!(created_edge["stats"]["edges_created"], 1);
    let new_eid = created_edge["graph"]["edges"][0]["id"]
        .as_u64()
        .unwrap_or(999_999);

    let set_edge_prop = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH ()-[r]->() WHERE id(r) = $id SET r.`note` = $val RETURN r",
                "params": { "id": new_eid, "val": "Systems" }
            })),
            "inspector edit edge property",
        ),
        "parse edge set prop",
    );
    assert_eq!(set_edge_prop["ok"], true);
    assert_eq!(
        set_edge_prop["graph"]["edges"][0]["properties"]["note"],
        "Systems"
    );

    let del_edge = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH ()-[r]->() WHERE id(r) = $id DELETE r",
                "params": { "id": new_eid }
            })),
            "inspector delete edge",
        ),
        "parse delete edge",
    );
    assert_eq!(del_edge["ok"], true);
    assert_eq!(del_edge["stats"]["edges_deleted"], 1);

    let del_node = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH (n) WHERE id(n) = $id DETACH DELETE n",
                "params": { "id": new_nid }
            })),
            "inspector detach delete node",
        ),
        "parse delete node",
    );
    assert_eq!(del_node["ok"], true);
    assert_eq!(del_node["stats"]["nodes_deleted"], 1);

    server.shutdown();
}

#[test]
fn range_index_lifecycle_via_api_and_cypher_ddl() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    let range_query = "MATCH (p:Person) WHERE p.score >= 95.0 RETURN p.name, p.score LIMIT 10";

    // 1. Before range index: EXPLAIN uses LabelScan
    let explain_before = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/explain")).send_json(json!({ "cypher": range_query })),
            "EXPLAIN before range index",
        ),
        "parse explain before range index",
    );
    let plan_before = explain_before["plan"].as_str().unwrap_or("");
    assert!(plan_before.contains("LabelScan"), "got:\n{plan_before}");
    assert!(
        !plan_before.contains("PropertyRangeSeek"),
        "unexpected PropertyRangeSeek before index:\n{plan_before}"
    );

    // 2. POST /api/indexes with kind="range"
    let create_resp = ok(
        ureq::post(&format!("{base}/api/indexes")).send_json(json!({
            "label": "Person",
            "property": "score",
            "kind": "range"
        })),
        "POST /api/indexes kind=range",
    );
    assert_eq!(create_resp.status(), 200);
    let created = read_json_response(create_resp, "parse create range index");
    assert_eq!(created["ok"], true);
    assert_eq!(created["kind"], "range");
    assert_eq!(created["indexes"], json!([]));
    assert_eq!(
        created["range_indexes"],
        json!([{ "label": "Person", "property": "score" }])
    );

    // 3. GET /api/overview reports range_indexes
    let overview = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "GET /api/overview after range index",
        ),
        "parse overview after range index",
    );
    assert_eq!(
        overview["range_indexes"],
        json!([{ "label": "Person", "property": "score" }])
    );
    assert_eq!(overview["indexes"], json!([]));

    // 4. POST /api/explain now selects PropertyRangeSeek
    let explain_after = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/explain")).send_json(json!({ "cypher": range_query })),
            "EXPLAIN after range index",
        ),
        "parse explain after range index",
    );
    let plan_after = explain_after["plan"].as_str().unwrap_or("");
    assert!(
        plan_after.contains("PropertyRangeSeek"),
        "expected PropertyRangeSeek after range index, got:\n{plan_after}"
    );

    // 5. Invalid kind rejected with 400 Bad Request
    let bad_kind = ureq::post(&format!("{base}/api/indexes")).send_json(json!({
        "label": "Person",
        "property": "score",
        "kind": "fulltext"
    }));
    match bad_kind {
        Err(ureq::Error::Status(400, resp)) => {
            let err_json = read_json_response(resp, "parse 400 invalid index kind");
            assert_eq!(err_json["ok"], false);
        }
        other => panic!("expected 400 for invalid index kind, got: {other:?}"),
    }

    // 6. DELETE /api/indexes with kind="range" drops range index and reverts EXPLAIN
    let del_resp = ok(
        ureq::delete(&format!("{base}/api/indexes")).send_json(json!({
            "label": "Person",
            "property": "score",
            "kind": "range"
        })),
        "DELETE /api/indexes kind=range",
    );
    assert_eq!(del_resp.status(), 200);
    let deleted = read_json_response(del_resp, "parse delete range index");
    assert_eq!(deleted["ok"], true);
    assert_eq!(deleted["kind"], "range");
    assert_eq!(deleted["removed"], true);
    assert_eq!(deleted["range_indexes"], json!([]));

    let explain_reverted = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/explain")).send_json(json!({ "cypher": range_query })),
            "EXPLAIN after drop range index",
        ),
        "parse explain reverted",
    );
    assert!(explain_reverted["plan"]
        .as_str()
        .unwrap_or("")
        .contains("LabelScan"));

    // 7. Cypher DDL CREATE/DROP RANGE INDEX via POST /api/query sets schema_changed=true
    let ddl_create = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CREATE RANGE INDEX IF NOT EXISTS FOR (p:Person) ON (p.born)"
            })),
            "Cypher CREATE RANGE INDEX",
        ),
        "parse CREATE RANGE INDEX",
    );
    assert_eq!(ddl_create["ok"], true);
    assert_eq!(ddl_create["schema_changed"], true);

    let ov_ddl = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "overview after DDL range index",
        ),
        "parse overview after DDL",
    );
    assert_eq!(
        ov_ddl["range_indexes"],
        json!([{ "label": "Person", "property": "born" }])
    );

    let ddl_drop = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "DROP RANGE INDEX IF EXISTS FOR (p:Person) ON (p.born)"
            })),
            "Cypher DROP RANGE INDEX",
        ),
        "parse DROP RANGE INDEX",
    );
    assert_eq!(ddl_drop["ok"], true);
    assert_eq!(ddl_drop["schema_changed"], true);

    server.shutdown();
}

#[test]
fn unique_constraint_lifecycle_and_conflict_handling() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    // 1. POST /api/constraints on duplicate-containing property (Person, role) -> 409 Conflict
    let bad_constraint = ureq::post(&format!("{base}/api/constraints")).send_json(json!({
        "label": "Person",
        "property": "role"
    }));
    match bad_constraint {
        Err(ureq::Error::Status(409, resp)) => {
            let err_json = read_json_response(resp, "parse 409 constraint creation");
            assert_eq!(err_json["ok"], false);
            assert!(
                err_json["error"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .contains("uniqueness constraint"),
                "expected uniqueness constraint message, got: {err_json}"
            );
        }
        other => panic!("expected 409 Conflict for duplicate existing property, got: {other:?}"),
    }

    // 2. POST /api/constraints on unique property (Person, name) -> 200 OK
    let create_resp = ok(
        ureq::post(&format!("{base}/api/constraints")).send_json(json!({
            "label": "Person",
            "property": "name"
        })),
        "POST /api/constraints (Person, name)",
    );
    assert_eq!(create_resp.status(), 200);
    let created = read_json_response(create_resp, "parse create constraint");
    assert_eq!(created["ok"], true);
    assert_eq!(
        created["constraints"],
        json!([{ "label": "Person", "property": "name" }])
    );

    // 3. GET /api/overview reports constraints cleanly
    let overview = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "GET /api/overview after constraint",
        ),
        "parse overview after constraint",
    );
    assert_eq!(
        overview["constraints"],
        json!([{ "label": "Person", "property": "name" }])
    );

    // 4. Duplicate node creation via POST /api/query returns 409 Conflict cleanly
    let dup_node = ureq::post(&format!("{base}/api/query")).send_json(json!({
        "cypher": "CREATE (p:Person {name: 'Ada Lovelace'}) RETURN p"
    }));
    match dup_node {
        Err(ureq::Error::Status(409, resp)) => {
            let err_json = read_json_response(resp, "parse 409 duplicate node");
            assert_eq!(err_json["ok"], false);
            let msg = err_json["error"].as_str().unwrap_or("");
            assert!(
                msg.contains("Ada Lovelace"),
                "expected duplicate value in error message, got: {msg}"
            );
        }
        other => panic!("expected 409 Conflict for duplicate constrained node, got: {other:?}"),
    }

    // 5. DELETE /api/constraints drops constraint cleanly
    let del_resp = ok(
        ureq::delete(&format!("{base}/api/constraints")).send_json(json!({
            "label": "Person",
            "property": "name"
        })),
        "DELETE /api/constraints",
    );
    assert_eq!(del_resp.status(), 200);
    let deleted = read_json_response(del_resp, "parse delete constraint");
    assert_eq!(deleted["ok"], true);
    assert_eq!(deleted["removed"], true);
    assert_eq!(deleted["constraints"], json!([]));

    // 6. After dropping constraint, duplicate creation succeeds
    let allowed = ok(
        ureq::post(&format!("{base}/api/query")).send_json(json!({
            "cypher": "CREATE (p:Person {name: 'Ada Lovelace'}) RETURN p"
        })),
        "create duplicate after constraint drop",
    );
    assert_eq!(allowed.status(), 200);
    assert_eq!(
        read_json_response(allowed, "parse allowed create")["ok"],
        true
    );

    // 7. Cypher CREATE/DROP CONSTRAINT via POST /api/query sets schema_changed=true
    let cypher_create = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CREATE CONSTRAINT IF NOT EXISTS FOR (c:City) REQUIRE c.name IS UNIQUE"
            })),
            "Cypher CREATE CONSTRAINT",
        ),
        "parse Cypher CREATE CONSTRAINT",
    );
    assert_eq!(cypher_create["ok"], true);
    assert_eq!(cypher_create["schema_changed"], true);

    let ov_after_ddl = read_json_response(
        ok(
            ureq::get(&format!("{base}/api/overview")).call(),
            "overview after Cypher CREATE CONSTRAINT",
        ),
        "parse overview after Cypher constraint",
    );
    assert_eq!(
        ov_after_ddl["constraints"],
        json!([{ "label": "City", "property": "name" }])
    );

    let cypher_drop = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "DROP CONSTRAINT IF EXISTS FOR (c:City) REQUIRE c.name IS UNIQUE"
            })),
            "Cypher DROP CONSTRAINT",
        ),
        "parse Cypher DROP CONSTRAINT",
    );
    assert_eq!(cypher_drop["ok"], true);
    assert_eq!(cypher_drop["schema_changed"], true);

    server.shutdown();
}

#[test]
fn executes_all_phase6_analytics_procedures_and_subquery_presets() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    // 1. PageRank (Sizing)
    let pr = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CALL algo.pageRank(null, null, 20, 0.85) YIELD node, score RETURN node, score ORDER BY score DESC"
            })),
            "CALL algo.pageRank",
        ),
        "parse pageRank",
    );
    assert_eq!(pr["ok"], true);
    assert_eq!(pr["columns"], json!(["node", "score"]));
    let pr_rows = ok(pr["rows"].as_array().ok_or("missing rows"), "pr rows");
    assert_eq!(pr_rows.len(), 32);
    assert_eq!(pr_rows[0][0]["kind"], "node");
    let score_sum: f64 = pr_rows.iter().filter_map(|r| r[1]["value"].as_f64()).sum();
    assert!(
        (score_sum - 1.0).abs() < 1e-4,
        "expected PageRank scores to sum to ~1.0, got {score_sum}"
    );
    assert_eq!(pr["graph"]["nodes"].as_array().map(Vec::len), Some(32));
    assert!(
        pr["graph"]["edges"].as_array().map(Vec::len).unwrap_or(0) > 0,
        "expected induced edges alongside PageRank nodes"
    );

    // 2. Communities (WCC)
    let wcc = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CALL algo.connectedComponents() YIELD node, componentId RETURN node, componentId ORDER BY componentId"
            })),
            "CALL algo.connectedComponents",
        ),
        "parse connectedComponents",
    );
    assert_eq!(wcc["ok"], true);
    assert_eq!(wcc["columns"], json!(["node", "componentId"]));
    assert_eq!(wcc["rows"].as_array().map(Vec::len), Some(32));
    assert_eq!(wcc["rows"][0][0]["kind"], "node");
    assert!(wcc["rows"][0][1]["value"].is_i64());

    // 3. Weighted Dijkstra
    let dijkstra = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH (a:Person {name: 'Ada Lovelace'}), (b:Person {name: 'Christopher Nolan'}) CALL algo.dijkstra(a, b, 'weight', 'KNOWS', 'BOTH') YIELD path, totalCost RETURN path, totalCost"
            })),
            "CALL algo.dijkstra",
        ),
        "parse dijkstra",
    );
    assert_eq!(dijkstra["ok"], true);
    assert_eq!(dijkstra["columns"], json!(["path", "totalCost"]));
    assert_eq!(dijkstra["rows"].as_array().map(Vec::len), Some(1));
    assert_eq!(dijkstra["rows"][0][0]["kind"], "path");
    assert!(
        dijkstra["rows"][0][1]["value"].as_f64().unwrap_or(0.0) >= 1.0,
        "expected positive Dijkstra totalCost"
    );
    assert!(
        dijkstra["graph"]["nodes"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0)
            >= 3,
        "expected Dijkstra path nodes in graph payload"
    );

    // 4. Triangle Count
    let tri = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CALL algo.triangleCount() YIELD node, triangles WHERE triangles > 0 RETURN node, triangles ORDER BY triangles DESC"
            })),
            "CALL algo.triangleCount",
        ),
        "parse triangleCount",
    );
    assert_eq!(tri["ok"], true);
    assert_eq!(tri["columns"], json!(["node", "triangles"]));
    let tri_rows = ok(tri["rows"].as_array().ok_or("missing tri rows"), "tri rows");
    assert!(
        !tri_rows.is_empty(),
        "expected demo graph to have triangles"
    );
    assert!(
        tri_rows
            .iter()
            .all(|r| r[1]["value"].as_i64().unwrap_or(0) > 0),
        "expected all filtered triangle counts > 0"
    );

    // 5. Range Seek EXPLAIN preset
    let range_preset = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CREATE RANGE INDEX IF NOT EXISTS FOR (p:Person) ON (p.score); EXPLAIN MATCH (p:Person) WHERE p.score >= 95.0 RETURN p.name, p.score LIMIT 10"
            })),
            "Range Seek EXPLAIN preset",
        ),
        "parse Range Seek EXPLAIN preset",
    );
    assert_eq!(range_preset["ok"], true);
    assert_eq!(range_preset["schema_changed"], true);
    assert!(
        range_preset["plan"]
            .as_str()
            .unwrap_or("")
            .contains("PropertyRangeSeek"),
        "expected PropertyRangeSeek in plan, got:\n{}",
        range_preset["plan"]
    );

    // 6. Subquery COUNT { } preset
    let count_sub = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH (p:Person) WHERE COUNT { (p)-[:KNOWS]-(:Person) } >= 2 RETURN p.name, COUNT { (p)-[:KNOWS]-(:Person) } AS friends ORDER BY friends DESC"
            })),
            "Subquery COUNT { } preset",
        ),
        "parse COUNT { } preset",
    );
    assert_eq!(count_sub["ok"], true);
    let count_rows = ok(
        count_sub["rows"].as_array().ok_or("missing count rows"),
        "count_sub rows",
    );
    assert!(
        count_rows.len() >= 5,
        "expected >= 5 people with >= 2 KNOWS neighbors, got {}",
        count_rows.len()
    );
    assert!(
        count_rows
            .iter()
            .all(|r| r[1]["value"].as_i64().unwrap_or(0) >= 2),
        "expected all projected friend counts >= 2"
    );

    // 7. DB Stats (CALL) preset (both standalone YIELD * and backtick-escaped RETURN)
    let stats = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CALL db.stats() YIELD *"
            })),
            "CALL db.stats()",
        ),
        "parse db.stats",
    );
    assert_eq!(stats["ok"], true);
    assert_eq!(
        stats["columns"],
        json!([
            "nodes",
            "edges",
            "labels",
            "relationshipTypes",
            "indexes",
            "rangeIndexes",
            "constraints"
        ])
    );
    assert_eq!(stats["rows"].as_array().map(Vec::len), Some(1));
    assert_eq!(stats["rows"][0][0]["value"], json!(32));
    assert_eq!(stats["rows"][0][1]["value"], json!(54));
    assert_eq!(stats["rows"][0][2]["value"], json!(5));
    assert_eq!(stats["rows"][0][3]["value"], json!(6));
    assert_eq!(stats["rows"][0][5]["value"], json!(1));

    let stats_projected = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CALL db.stats() YIELD * RETURN nodes, edges, `labels`, relationshipTypes, `indexes`, rangeIndexes, `constraints`"
            })),
            "CALL db.stats() with backtick RETURN",
        ),
        "parse db.stats projected",
    );
    assert_eq!(stats_projected["ok"], true);
    assert_eq!(stats_projected["rows"].as_array().map(Vec::len), Some(1));

    // 8. Additional Phase 6 procedures, introspection & functions from ? Ref modal
    let extra_queries = [
        "CALL algo.degree('Person', 'BOTH') YIELD node, inDegree, outDegree, totalDegree RETURN node.name, inDegree, outDegree, totalDegree ORDER BY totalDegree DESC LIMIT 5",
        "CALL db.labels() YIELD label, count RETURN label, count ORDER BY count DESC",
        "CALL db.relationshipTypes() YIELD relationshipType, count RETURN relationshipType, count ORDER BY count DESC",
        "CALL db.indexes() YIELD label, property, type RETURN label, property, type",
        "CALL db.constraints() YIELD label, property, type RETURN label, property, type",
        "SHOW CONSTRAINTS",
        "MATCH (p:Person) WHERE EXISTS { (p)-[:BUILT]->(:Technology) } RETURN p.name",
        "RETURN toStringOrNull(42) AS ok, toStringOrNull([1, 2]) AS bad, randomUUID() AS uuid, date() AS today, date('2026-11-29') AS parsed",
        "MATCH (p:Person) WITH p, [toFloat(coalesce(p.born, 1980)) / 2000.0, coalesce(p.score, 85.0) / 100.0] AS vec RETURN p.name, round(cosineSimilarity(vec, [0.98, 0.96]), 4) AS cos_sim, round(euclideanDistance(vec, [0.98, 0.96]), 4) AS dist, dotProduct([1, 2], [3, 4]) AS dp ORDER BY cos_sim DESC LIMIT 6",
        "BEGIN; CREATE (tmp:Person {name: 'TxGhost', score: 99.0}); ROLLBACK; MATCH (p:Person {name: 'TxGhost'}) RETURN count(p) AS ghosts_after_rollback",
    ];
    for cypher in extra_queries {
        let resp = ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({ "cypher": cypher })),
            cypher,
        );
        assert_eq!(resp.status(), 200, "extra Phase 6 query failed: {cypher}");
        let body = read_json_response(resp, cypher);
        assert_eq!(body["ok"], true, "extra Phase 6 query ok=false: {cypher}");
    }

    server.shutdown();
}

#[test]
fn verifies_v3_ui_assets_151_cypher_reference_counts_and_zero_cdn() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let html = ok(
        ok(ureq::get(&format!("{base}/")).call(), "GET /").into_string(),
        "read v3 index.html",
    );
    let css = ok(
        ok(
            ureq::get(&format!("{base}/styles.css")).call(),
            "GET /styles.css",
        )
        .into_string(),
        "read v3 styles.css",
    );
    let js = ok(
        ok(ureq::get(&format!("{base}/app.js")).call(), "GET /app.js").into_string(),
        "read v3 app.js",
    );

    // 1. Strict offline guarantee: 0 external CDN URLs across HTML, CSS, and JS
    for (asset_name, content) in [("index.html", &html), ("styles.css", &css), ("app.js", &js)] {
        assert!(
            !content.contains("http://") && !content.contains("https://"),
            "external URL found in {asset_name}"
        );
    }

    // 2. Verify Phase 6 HTML elements & taller params textarea
    for token in [
        "Schema: Indexes &amp; Constraints",
        "id=\"idx-kind\"",
        "id=\"analytics-overlay-banner\"",
        "id=\"btn-clear-overlay\"",
        "rows=\"4\"",
        "data-ref-cat=\"procedure\"",
        "All (151)",
        "Keywords (72)",
        "Aggregations (11)",
        "Functions (57)",
        "Procedures (11)",
    ] {
        assert!(html.contains(token), "missing v3 HTML token `{token}`");
    }

    // 3. Verify Phase 6 CSS upgrades (taller params, schema badges, overlay banner)
    for token in [
        "min-height: 86px",
        ".index-badge.kind-range",
        ".index-badge.kind-unique",
        ".analytics-overlay-banner",
        ".ref-badge.procedure",
        ".op-range",
    ] {
        assert!(css.contains(token), "missing v3 CSS rule `{token}`");
    }

    // 4. Verify Phase 6 JS symbols, 4 new benchmark IDs, and Graph Algorithms category
    for token in [
        "extractAnalyticsOverlay",
        "setAnalyticsOverlay",
        "/api/constraints",
        "PropertyRangeSeek",
        "Graph Algorithms",
        "query_range_index_seek",
        "query_prepared_1hop",
        "algo_pagerank_10k",
        "algo_connected_components_10k",
        "PageRank (Sizing)",
        "Communities (WCC)",
        "Weighted Dijkstra",
        "Triangle Count",
        "Range Seek EXPLAIN",
        "Subquery COUNT { }",
        "DB Stats (CALL)",
        "Vector Similarity",
        "ACID Rollback",
        "algo.knn",
        "72 Keywords · 11 Aggregations · 57 Functions · 11 Procedures",
    ] {
        assert!(js.contains(token), "missing v3 JS symbol `{token}`");
    }

    // 5. Verify exact CYPHER_REFERENCE entry counts: 72 keywords + 11 agg + 57 funcs + 11 procs = 151
    let ref_start = ok(
        js.find("const CYPHER_REFERENCE = [")
            .ok_or("CYPHER_REFERENCE start not found"),
        "locate CYPHER_REFERENCE start",
    );
    let ref_tail = &js[ref_start..];
    let ref_end = ok(
        ref_tail
            .find("\n  ];")
            .ok_or("CYPHER_REFERENCE end not found"),
        "locate CYPHER_REFERENCE end",
    );
    let ref_block = &ref_tail[..ref_end];

    let kw_count = ref_block.matches("kind: \"keyword\"").count();
    let agg_count = ref_block.matches("kind: \"aggregation\"").count();
    let fn_count = ref_block.matches("kind: \"function\"").count();
    let proc_count = ref_block.matches("kind: \"procedure\"").count();
    let total = kw_count + agg_count + fn_count + proc_count;

    assert_eq!(kw_count, 72, "expected 72 keywords in CYPHER_REFERENCE");
    assert_eq!(
        agg_count, 11,
        "expected 11 aggregations in CYPHER_REFERENCE"
    );
    assert_eq!(fn_count, 57, "expected 57 functions in CYPHER_REFERENCE");
    assert_eq!(proc_count, 11, "expected 11 procedures in CYPHER_REFERENCE");
    assert_eq!(total, 151, "expected 151 total entries in CYPHER_REFERENCE");

    server.shutdown();
}

#[test]
fn compact_mode_prepared_cache_and_http11_keep_alive_chunked_and_413() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();
    let addr = server.local_addr();

    let seed_resp = ok(
        ureq::post(&format!("{base}/api/seed")).call(),
        "POST /api/seed",
    );
    assert_eq!(seed_resp.status(), 200);

    // 1. Compact query mode omits table/plan/graph and serializes scalars, lists, maps, nodes, edges, paths directly
    let compact_resp = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "MATCH p = (a:Person {name: $name})-[r:KNOWS]->(b:Person) RETURN a, r, p, a.name AS name, [1, 2] AS nums, {k: 'v'} AS meta LIMIT 1",
                "params": { "name": "Ada Lovelace" },
                "compact": true
            })),
            "POST /api/query compact",
        ),
        "parse compact response",
    );
    assert_eq!(compact_resp["ok"], true);
    assert!(compact_resp.get("table").is_none());
    assert!(compact_resp.get("plan").is_none());
    assert!(compact_resp.get("graph").is_none());
    assert_eq!(
        compact_resp["columns"],
        json!(["a", "r", "p", "name", "nums", "meta"])
    );
    let row0 = ok(
        compact_resp["rows"][0].as_array().ok_or("row0 array"),
        "compact row0",
    );
    assert_eq!(row0.len(), 6);
    assert_eq!(row0[0]["properties"]["name"], json!("Ada Lovelace"));
    assert_eq!(row0[1]["rel_type"], json!("KNOWS"));
    assert_eq!(row0[2]["length"], json!(1));
    assert_eq!(row0[3], json!("Ada Lovelace"));
    assert_eq!(row0[4], json!([1, 2]));
    assert_eq!(row0[5], json!({ "k": "v" }));

    // 2. Repeated executions hit StudioApp::prepared_cache with different $params
    for expected_name in ["Ada Lovelace", "Alan Turing", "Grace Hopper"] {
        let res = read_json_response(
            ok(
                ureq::post(&format!("{base}/api/query")).send_json(json!({
                    "cypher": "MATCH (p:Person {name: $name}) RETURN p.name AS name",
                    "params": { "name": expected_name },
                    "compact": true
                })),
                "prepared_cache repeat query",
            ),
            "parse cached query response",
        );
        assert_eq!(res["ok"], true);
        assert_eq!(res["rows"], json!([[expected_name]]));
    }

    // Compact mode still returns structured 400 errors on invalid Cypher
    let err_res = ureq::post(&format!("{base}/api/query")).send_json(json!({
        "cypher": "MATCH (n RETURN n",
        "compact": true
    }));
    assert!(matches!(err_res, Err(ureq::Error::Status(400, _))));

    // 3. Raw TCP HTTP/1.1 Keep-Alive reuse + Transfer-Encoding: chunked + Expect: 100-continue
    let mut stream = ok(TcpStream::connect(addr), "connect raw TcpStream");
    ok(stream.set_nodelay(true), "set_nodelay");
    let read_clone = ok(stream.try_clone(), "clone TcpStream");
    let mut reader = BufReader::new(read_clone);

    // Request #1 on persistent connection: GET /api/health
    ok(
        stream.write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\n\r\n"),
        "write keep-alive req 1",
    );
    ok(stream.flush(), "flush req 1");
    let (status1, body1) = read_raw_http_response(&mut reader);
    assert_eq!(status1, 200);
    let j1: Value = ok(serde_json::from_slice(&body1), "parse keep-alive health");
    assert_eq!(j1["status"], "ok");

    // Request #2 on SAME TCP socket: Transfer-Encoding: chunked POST /api/query
    let chunk_json = br#"{"cypher":"RETURN 40 + 2 AS ans","compact":true}"#;
    let chunk_req = format!(
        "POST /api/query HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        chunk_json.len(),
        std::str::from_utf8(chunk_json).unwrap_or("")
    );
    ok(
        stream.write_all(chunk_req.as_bytes()),
        "write chunked req 2",
    );
    ok(stream.flush(), "flush req 2");
    let (status2, body2) = read_raw_http_response(&mut reader);
    assert_eq!(status2, 200);
    let j2: Value = ok(serde_json::from_slice(&body2), "parse chunked response");
    assert_eq!(j2["rows"], json!([[42]]));

    // Request #3 on SAME TCP socket: Expect: 100-continue with > 8 MiB Content-Length -> 413 Payload Too Large
    ok(
        stream.write_all(
            b"POST /api/query HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 9000000\r\nConnection: close\r\n\r\n",
        ),
        "write oversized req 3",
    );
    ok(stream.flush(), "flush req 3");
    let (status3, body3) = read_raw_http_response(&mut reader);
    assert_eq!(status3, 413);
    let j3: Value = ok(serde_json::from_slice(&body3), "parse 413 response");
    assert_eq!(j3["ok"], false);

    server.shutdown();
}

fn read_raw_http_response(reader: &mut BufReader<TcpStream>) -> (u16, Vec<u8>) {
    let mut status_line = String::new();
    ok(reader.read_line(&mut status_line), "read status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let mut content_len: usize = 0;
    loop {
        let mut hdr = String::new();
        ok(reader.read_line(&mut hdr), "read header line");
        let trimmed = hdr.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                content_len = val.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    let mut body = vec![0_u8; content_len];
    if content_len > 0 {
        ok(reader.read_exact(&mut body), "read response body");
    }
    (status, body)
}

#[test]
fn studio_template_cache_reuses_param_plan_and_invalidates_on_ddl() {
    let server = spawn_test_server(workspace_baseline_path());
    let base = server.base_url();

    let seed = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CREATE (:Person {uid: 1, name: 'Ada'}), (:Person {uid: 2, name: 'Lin'})",
                "compact": true
            })),
            "seed nodes",
        ),
        "parse seed response",
    );
    assert_eq!(seed["ok"], true);

    let query = "MATCH (p:Person {uid: $id}) RETURN p.name";
    for (id, expected) in [(1, "Ada"), (2, "Lin")] {
        let parsed = read_json_response(
            ok(
                ureq::post(&format!("{base}/api/query")).send_json(json!({
                    "cypher": query,
                    "params": { "id": id },
                    "compact": true
                })),
                "query template hit",
            ),
            "parse template hit",
        );
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["rows"], json!([[expected]]));
    }

    // Adding an index bumps schema_version, invalidates cached template plan, and upgrades to PropertyIndexSeek.
    let create_idx = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "CREATE INDEX FOR (p:Person) ON (p.uid)",
                "compact": true
            })),
            "create index",
        ),
        "parse create index",
    );
    assert_eq!(create_idx["ok"], true);

    let exp1 = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/explain")).send_json(json!({
                "cypher": query,
                "params": { "id": 1 }
            })),
            "explain indexed",
        ),
        "parse explain indexed",
    );
    assert!(
        exp1["plan"]
            .as_str()
            .unwrap_or("")
            .contains("PropertyIndexSeek"),
        "expected PropertyIndexSeek in plan, got: {}",
        exp1["plan"]
    );

    let p_idx = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": query,
                "params": { "id": 2 },
                "compact": true
            })),
            "query after index",
        ),
        "parse after index",
    );
    assert_eq!(p_idx["rows"], json!([["Lin"]]));

    // Dropping the index bumps schema_version again and downgrades cleanly without stale seek panics.
    let drop_idx = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "DROP INDEX FOR (p:Person) ON (p.uid)",
                "compact": true
            })),
            "drop index",
        ),
        "parse drop index",
    );
    assert_eq!(drop_idx["ok"], true);

    let p_drop = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": query,
                "params": { "id": 1 },
                "compact": true
            })),
            "query after drop index",
        ),
        "parse after drop index",
    );
    assert_eq!(p_drop["rows"], json!([["Ada"]]));

    server.shutdown();
}

#[test]
fn studio_with_engine_supports_custom_plugins_and_nested_json_params() {
    use graph_engine::{ArgRef, EvalValue, FnFunction, FunctionContext, QueryEngine};

    let mut engine = QueryEngine::new();
    ok(
        engine.register_function(FnFunction::new(
            "elc.studio.tag",
            |_ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                let prefix = args.first().and_then(ArgRef::as_str).unwrap_or("");
                let code = args.get(1).and_then(ArgRef::as_i64).unwrap_or(0);
                Ok(EvalValue::from(format!("{prefix}-{code}")))
            },
        )),
        "register custom studio UDF",
    );

    let app = StudioApp::with_engine(
        InMemoryGraphStore::new_in_memory(),
        engine,
        workspace_baseline_path(),
    );
    let server = ok(StudioServer::bind("127.0.0.1:0", app), "bind StudioServer");
    let server = ok(server.spawn_in_background(), "spawn StudioServer");
    let base = server.base_url();

    let resp = read_json_response(
        ok(
            ureq::post(&format!("{base}/api/query")).send_json(json!({
                "cypher": "UNWIND $items AS item \
                           RETURN elc.studio.tag(item.kind, item.code) AS tag, \
                                  apoc.coll.sort(item.flags) AS flags",
                "params": {
                    "items": [
                        {"kind": "SW", "code": 10, "flags": [3, 1, 2]},
                        {"kind": "BRK", "code": 20, "flags": [5, 4]}
                    ]
                },
                "compact": true
            })),
            "query custom plugin over studio API",
        ),
        "parse studio plugin response",
    );
    assert_eq!(resp["ok"], true);
    assert_eq!(
        resp["rows"],
        json!([["SW-10", [1, 2, 3]], ["BRK-20", [4, 5]]])
    );

    server.shutdown();
}
