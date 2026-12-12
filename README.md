# PinealGraph

[![CI](https://github.com/sncryldrm/pinealgraph/actions/workflows/ci.yml/badge.svg)](https://github.com/sncryldrm/pinealgraph/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust MSRV](https://img.shields.io/badge/Rust-1.78%2B-orange.svg)](Cargo.toml)

**PinealGraph** is a pure-Rust embedded property graph database with a Cypher query engine, ACID Write-Ahead Log (WAL), Neo4j Bolt v4.4/v5.x wire protocol, zero-clone Rust Plugin SDK with built-in APOC extensions, and an offline embedded Graph Studio Web UI.

Built from scratch with **`unsafe_code = "forbid"`**, **zero `unwrap()`/`expect()`**, and **zero-lock `&self`/`&mut self` ownership** over dense `u64` arena IDs (`NodeId`, `EdgeId`) — no reference cycles, no `Rc`/`RefCell`, and no unnecessary `Arc<RwLock<...>>` overhead in the embedded core.

---

## Highlights

- **Pure Safe Rust & Zero-Lock Core:** `#![forbid(unsafe_code)]`, `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"`, and dense arena storage (`Vec<Option<Node>>` / `Vec<Option<Edge>>`) with direct $O(1)$ ID indexing.
- **Comprehensive Cypher Engine:** **74** case-insensitive keywords, **70** built-in functions (63 core + 7 `apoc.*`), **20** built-in procedures, cardinality-aware query planner (`PropertyIndexSeek`, `MultiPropertyIndexSeek`, `PropertyRangeSeek`, `PropertyIndexJoin`, `LIMIT` early-stop pushdown), `PreparedQuery`, schema-versioned `plan_template` caching, `EXPLAIN`, and per-operator `PROFILE`.
- **Indexes, Constraints & ACID WAL:** O(1) label & hash equality indexes, ordered BTree range & string-prefix indexes, O(1) `UNIQUE` constraints, explicit `BEGIN`/`COMMIT`/`ROLLBACK` ACID transactions, CRC32-verified binary WAL (25 record tags, `fsync=on|off`), torn-tail crash recovery, and atomic online WAL compaction (`compact_wal`).
- **Built-In Graph & Vector Analytics:** `algo.pageRank`, `algo.connectedComponents`, `algo.dijkstra`, `algo.triangleCount`, `algo.degree`, and `algo.knn` (`cosine` / `euclidean` vector search) plus `cosineSimilarity`, `euclideanDistance`, and `dotProduct`.
- **Zero-Clone Plugin SDK & Built-In APOC:** Extensible `CypherFunction`, `CypherProcedure`, and `GraphPlugin` traits backed by borrowed `ArgRef<'a>`, shipping with 14 built-in APOC functions & procedures (including batched `apoc.periodic.iterate`, `apoc.cypher.run`, `apoc.create.*`, and `apoc.export.graphml.all`).
- **Neo4j Bolt v4.4 & v5.x + Graph Studio Web UI:** Single-actor zero-lock HTTP/1.1 Keep-Alive server (`:7475`) + Bolt binary wire protocol & PackStream v1 (`:7687`, `NEO4J_AUTH` support, `dbms.components()`) + 100% offline embedded force-directed Graph Studio Web UI.

---

## Workspace Architecture

PinealGraph is organized as a strictly acyclic 7-crate Rust workspace:

```text
graph-core  <──  graph-storage  <──┐
    ▲                              ├──  graph-cli
    ├──────────  graph-cypher   <──┼──  graph-studio
    └──────────  graph-engine   <──┴──  graph-bench
                   (uses graph-core, graph-cypher)
```

| Crate | Path | Responsibility |
| --- | --- | --- |
| `graph-core` | [`crates/graph-core`](crates/graph-core) | `NodeId(u64)`, `EdgeId(u64)`, `Direction`, `PropertyValue`, `Node`, `Edge`, `AdjEntry`, `GraphError`, and the `GraphStore` trait (zero internal dependencies) |
| `graph-storage` | [`crates/graph-storage`](crates/graph-storage) | Arena-backed `InMemoryGraphStore`, directed/undirected adjacency lists, label/equality/BTree range indexes, `UNIQUE` constraints, ACID transactions, and CRC32 WAL + atomic compaction |
| `graph-cypher` | [`crates/graph-cypher`](crates/graph-cypher) | Line/column-tracking Cypher lexer (74 keywords), recursive-descent parser, and typed AST |
| `graph-engine` | [`crates/graph-engine`](crates/graph-engine) | Logical/physical planner, streaming push executor, `PreparedQuery`, graph/vector algorithms, Plugin SDK, and built-in APOC extensions (depends only on `graph-core` + `graph-cypher`) |
| `graph-cli` | [`crates/graph-cli`](crates/graph-cli) | Interactive Cypher REPL and non-interactive `--exec` CLI with `--explain`, `--profile`, and WAL persistence |
| `graph-studio` | [`crates/graph-studio`](crates/graph-studio) | Zero-lock HTTP/1.1 Keep-Alive REST API, Neo4j Bolt v4.4/v5.x wire server, and offline embedded Web UI |
| `graph-bench` | [`crates/graph-bench`](crates/graph-bench) | 25 Criterion micro/macro benchmarks + 32-scenario runner with 3-way Neo4j comparison and `>5.0%` regression gate |

For deep architectural internals, see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

---

## Quick Start

### 1. Embedded Rust Library

Use `graph-storage` and `graph-engine` directly in-process with zero network or lock overhead:

```rust
use graph_core::Result;
use graph_engine::{QueryEngine, QueryParams};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};

fn main() -> Result<()> {
    // Open an in-memory store or persistent WAL-backed store:
    // let config = StorageConfig::persistent("graph.wal", SyncMode::Fsync);
    let mut store = InMemoryGraphStore::open(StorageConfig::in_memory())?;
    let engine = QueryEngine::new();

    engine.execute(
        &mut store,
        "CREATE INDEX FOR (p:Person) ON (p.name)",
    )?;
    engine.execute(
        &mut store,
        "CREATE (a:Person {name: 'Alice', role: 'Maintainer'})-[:KNOWS]->(b:Person {name: 'Bob', role: 'Contributor'})",
    )?;

    let mut params = QueryParams::new();
    params.insert("name", "Alice");

    let result = engine.execute_with_params(
        &mut store,
        "MATCH (a:Person {name: $name})-[:KNOWS]->(friend:Person) RETURN a.name, friend.name, friend.role",
        &params,
    )?;

    println!("{}", result.format_table());
    Ok(())
}
```

### 2. Interactive Cypher CLI & REPL

```bash
# Start an interactive WAL-backed Cypher REPL
cargo run --release -p graph-cli -- --db ./data.wal --fsync on

# Execute a non-interactive Cypher script with per-operator profiling
cargo run --release -p graph-cli -- \
  --exec "CREATE (a:Person {name: 'Ada'})-[:BUILT]->(p:Project {name: 'PinealGraph'}); MATCH (a:Person)-[:BUILT]->(p) RETURN a.name, p.name" \
  --profile

# Inspect the physical query plan without mutating data
cargo run --release -p graph-cli -- \
  --exec "MATCH (p:Person {name: 'Ada'}) RETURN p" \
  --explain
```

REPL meta-commands: `:help`, `:stats`, `:compact`, `:flush`, `:quit`.

### 3. Embedded Graph Studio Web UI & Bolt Server

```bash
# Start HTTP/1.1 Studio Web UI (:7475) + Neo4j Bolt v4.4/v5.x server (:7687) with demo dataset
cargo run --release -p graph-studio -- \
  --host 127.0.0.1 \
  --port 7475 \
  --bolt-port 7687 \
  --seed-demo
```

- **Graph Studio Web UI:** open `http://127.0.0.1:7475` (force-directed graph canvas, Cypher editor, `$params` drawer, `EXPLAIN`/`PROFILE` viewer, 1-click PageRank/Components/Dijkstra analytics, index & constraint manager, and benchmark charts).
- **Neo4j Bolt Wire Protocol:** connect any Neo4j Bolt v4.4/v5.x driver (Python `neo4j`, JS `neo4j-driver`, `cypher-shell`) to `bolt://127.0.0.1:7687`. Enable credentials with `--bolt-auth neo4j/secret` or `NEO4J_AUTH=neo4j/secret` (or pass `--bolt-port 0` to disable Bolt).

### 4. Docker Deployment

```bash
docker build -t pinealgraph:latest .
docker run --rm -p 7475:7475 -p 7687:7687 -v pinealgraph-data:/data pinealgraph:latest
```

---

## Performance & Neo4j 5 CE Comparison

PinealGraph includes a reproducible **3-way benchmark harness** that explicitly separates execution architectures so results are interpreted honestly:

1. **PinealGraph (In-Process):** Embedded Rust execution over dense arenas with zero TCP, HTTP, or JSON framing overhead.
2. **PinealGraph (Docker HTTP, WAL `fsync=on`):** Containerized `graph-studio` (`1536m` memory limit) serving `POST /api/query` over loopback TCP/HTTP/JSON with durable `fsync=on` WAL inside the **same Docker Linux VM** as Neo4j.
3. **Neo4j 5 CE (Docker HTTP):** Containerized `neo4j:5-community` (`5.26.33`, fixed `1G` heap, `512M` pagecache, `2g` memory limit) serving `POST /db/neo4j/tx/commit` with matching indexes on `:Person(uid)`, `:Person(city)`, and range `:Person(age)`.

> **Measured Hardware:** Apple M3 (8 logical cores) | 8.0 GiB RAM | macOS/aarch64 | `rustc 1.100.0` (`[profile.release]` with `lto = "fat"`, `codegen-units = 1`, `opt-level = 3`) | Deterministic dataset (`StdRng::seed_from_u64(42)`) after warm-up iterations. Source run: `2026-12-06T13:06:16Z` in [benchmarks/BENCHMARK_LOG.md](benchmarks/BENCHMARK_LOG.md).

### Selected 3-Way Results (In-Process vs. Docker HTTP `fsync=on` vs. Neo4j 5 CE Docker HTTP)

| Scenario | PinealGraph (in-process) | PinealGraph (Docker HTTP, `fsync=on`) | Neo4j 5 CE (Docker HTTP) | Docker HTTP Speedup vs. Neo4j |
| --- | ---: | ---: | ---: | ---: |
| Single Node Write | 8.25M ops/s (0.0 µs p50) | 2.4k ops/s (360.8 µs p50) | 117.2 ops/s (7,638.6 µs p50) | **20.11x** tput / **21.17x** p50 |
| Batch Node Write (10k) | 35.79M ops/s (277.9 µs p50) | 336.6k ops/s (29.7 ms p50) | 28.5k ops/s (351.5 ms p50) | **11.83x** tput / **11.83x** p50 |
| Batch Edge Write (61.2k) | 25.19M ops/s (2.33 ms p50) | 411.3k ops/s (148.8 ms p50) | 35.1k ops/s (1,742.5 ms p50) | **11.71x** tput / **11.71x** p50 |
| Batch Node Write (100k) | 21.38M ops/s (4.47 ms p50) | 69.2k ops/s (1,445.8 ms p50) | 53.8k ops/s (1,858.8 ms p50) | **1.29x** tput / **1.29x** p50 |
| Batch Edge Write (612.2k)\* | 15.78M ops/s (38.40 ms p50) | 57.0k ops/s (10,745.0 ms p50) | 68.1k ops/s (8,986.3 ms p50) | **0.84x** tput / **0.84x** p50 |
| 1-Hop Traversal (10k graph) | 150.9k ops/s (6.4 µs p50) | 6.2k ops/s (153.7 µs p50) | 448.7 ops/s (2,031.5 µs p50) | **13.88x** tput / **13.21x** p50 |
| 3-Hop Traversal (10k graph) | 48.1k ops/s (21.4 µs p50) | 5.9k ops/s (162.3 µs p50) | 413.6 ops/s (2,297.9 µs p50) | **14.37x** tput / **14.16x** p50 |
| Range Index Seek (`age 55..=58`) | 126.5k ops/s (7.9 µs p50) | 6.6k ops/s (148.4 µs p50) | 416.3 ops/s (2,114.8 µs p50) | **15.96x** tput / **14.25x** p50 |
| `OPTIONAL MATCH` + `COALESCE` | 125.6k ops/s (7.6 µs p50) | 7.1k ops/s (134.0 µs p50) | 388.3 ops/s (1,986.1 µs p50) | **18.18x** tput / **14.82x** p50 |
| `WITH` + Aggregation (10k) | 2.6k ops/s (380.3 µs p50) | 1.7k ops/s (576.1 µs p50) | 182.4 ops/s (5,021.9 µs p50) | **9.19x** tput / **8.72x** p50 |
| `shortestPath` BFS `1..5` | 100.0k ops/s (9.3 µs p50) | 6.9k ops/s (138.9 µs p50) | 600.6 ops/s (1,506.5 µs p50) | **11.53x** tput / **10.85x** p50 |
| `MERGE` Upsert (`ON CREATE`/`MATCH`) | 126.4k ops/s (6.7 µs p50) | 2.6k ops/s (347.3 µs p50) | 317.0 ops/s (2,999.7 µs p50) | **8.24x** tput / **8.64x** p50 |

_\*In the `2026-12-06T13:06:16Z` dual-container run, PinealGraph Docker HTTP (`fsync=on`) won 19 of 20 direct Docker-vs-Docker scenarios; Neo4j 5 CE led on the single-iteration `Batch Edge Write (612.2k)` Docker HTTP scenario (`68.1k` vs `57.0k ops/s`) under VirtioFS/overlayfs `fsync` pressure on the 8 GiB host, whereas in-process PinealGraph achieved `15.78M ops/s` (and `21.00M ops/s` in the latest Phase 15 local run). See the full 32-scenario history, Plugin/APOC benchmarks, and engineering notes in [benchmarks/BENCHMARK_LOG.md](benchmarks/BENCHMARK_LOG.md)._

### Reproduce Benchmarks Locally

```bash
# 1. Start reproducible Neo4j 5 CE container and run comparison
docker compose -f bench/neo4j/docker-compose.yml up -d && cargo run --release -p graph-bench -- --compare-neo4j

# 2. Or run the full 3-way Docker-vs-Docker comparison (In-Process vs PinealGraph Docker HTTP vs Neo4j 5 CE)
docker compose -f bench/docker-compose.compare.yml up -d --build --wait
cargo run --release -p graph-bench -- --compare-neo4j --compare-docker-http
docker compose -f bench/docker-compose.compare.yml down -v

# 3. Criterion micro/macro benchmarks (no Docker required)
cargo bench -p graph-bench --bench graph_benchmarks -- --quick
```

---

## Testing & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Current test suite: **225 tests passing, 0 failed, 0 ignored** across all 7 workspace crates (unit, WAL crash-recovery, Cypher parser/engine, Plugin SDK & APOC, CLI E2E, Studio REST API, Bolt wire protocol, and benchmark harness tests).

---

## Roadmap

- [x] **v0.1.0:** 7-crate pure-Rust workspace, 74 Cypher keywords, 70 built-in functions, 20 built-in procedures (`algo.*`, `db.*`, `dbms.components`, `apoc.*`), ACID WAL + compaction, BTree range & hash indexes, `UNIQUE` constraints, zero-clone Plugin SDK, Neo4j Bolt v4.4/v5.x wire server, offline Graph Studio Web UI, and 3-way Neo4j benchmark harness.
- [ ] **Storage & Indexing:** Disk-paged / memory-mapped store option for graphs larger than RAM, composite multi-property indexes, and HNSW approximate nearest-neighbor vector index.
- [ ] **Bolt & Protocol Ecosystem:** TLS (`bolt+s://`) transport, Bolt driver integration matrix (Python/JS/Go/Rust), and streaming cursor batching for large result sets.
- [ ] **Concurrency & Distribution:** Multi-reader MVCC snapshots while preserving the zero-lock embedded single-owner fast path.
- [ ] **Packaging:** Publish core crates to `crates.io` after API stabilization.

---

## Contributing

Contributions are welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) and [AGENTS.md](AGENTS.md) before opening a pull request. All PRs must satisfy `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and the `5%` benchmark regression gate.

## Security

To report a security vulnerability privately, please see [SECURITY.md](SECURITY.md).

## License

Licensed under the [MIT License](LICENSE) — Copyright (c) 2026 Sancar Yıldırım.
