# BENCHMARK_LOG.md — `rust-graph-db` Performance & Neo4j Comparison Log

This log records reproducible benchmark baselines for `rust-graph-db` and side-by-side comparisons against Neo4j 5 Community Edition.

## Methodology & Fair Comparison Rules

1. **Architectural Separation (In-Process vs. Client-Server):**
   - **`rust-graph-db` (in-process):** Runs embedded inside the benchmark process using `&self` / `&mut self` ownership over dense memory arenas (`NodeId(u64)` / `EdgeId(u64)`), zero network transport, and zero JSON/HTTP framing overhead.
   - **`Neo4j 5 CE` (HTTP client-server):** Runs in a separate Dockerized JVM server (`neo4j:5-community`, fixed `1G` heap initial/max, `512M` pagecache) accessed via the HTTP transactional endpoint (`POST /db/neo4j/tx/commit`). Its measurements naturally include loopback TCP, HTTP framing, JSON serialization/deserialization, and JVM execution overhead.
   - All comparison tables explicitly label both architectures so throughput and latency differences are interpreted honestly.

2. **Warm-Up, Determinism, and Batching:**
   - **Deterministic Workload:** Synthetic graphs are generated with `StdRng::seed_from_u64(42)` (`10k` and `100k` `:Person` nodes with `{uid, age, city, score}` and `:KNOWS` edges with deterministic degree distribution).
   - **Warm-Up:** Both `rust-graph-db` (CPU caches / allocator) and Neo4j (JVM JIT + pagecache) execute warm-up iterations prior to collecting latency samples.
   - **Batching:** Multi-record inserts use `GraphStore::create_nodes_batch` / `create_edges_batch` in `rust-graph-db` and chunked `UNWIND $rows AS row` batch transactions in Neo4j.
   - **WAL Durability Split:** Embedded WAL `fsync=on` (`SyncMode::Fsync`) vs. `fsync=off` (`SyncMode::Buffered`) scenarios measure durable disk flush cost transparently.

3. **`>5.0%` Performance Regression Gate:**
   - Each scenario is compared against the last recorded baseline in `benchmarks/baseline.json`.
   - Any scenario exhibiting **> +5.0% latency increase** (`p50`) or **< -5.0% throughput decrease** (`ops/sec`) is marked **`REGRESSION`**.
   - Changes triggering a regression are not considered complete until either optimized back within budget or explicitly justified and approved in this log.

## Running Benchmarks

```bash
# Criterion micro/macro benchmarks
cargo bench -p graph-bench --bench graph_benchmarks
# Quick Criterion smoke run
cargo bench -p graph-bench --bench graph_benchmarks -- --quick

# Local baseline + Neo4j comparison (gracefully skips Neo4j if Docker/Neo4j is unreachable)
cargo run --release -p graph-bench -- --compare-neo4j

# Start reproducible Neo4j 5 CE container and run full comparison
docker compose -f bench/neo4j/docker-compose.yml up -d && cargo run --release -p graph-bench -- --compare-neo4j
```

---

## Run — 2026-11-26T19:28:55Z (full (10k / 100k))

- **Hardware:** Apple M3 (8 logical cores) | RAM: 8.0 GiB | OS: macos/aarch64 | rustc 1.100.0 (0ef1bc386 2026-11-09)
- **Neo4j 5 CE Status:** `SKIPPED` (Neo4j unreachable at http://127.0.0.1:7474: http://127.0.0.1:7474/db/neo4j/tx/commit: Connection Failed: Connect error: Connection refused (os error 61))
- **Reproduce with Neo4j:** `docker compose -f bench/neo4j/docker-compose.yml up -d && cargo run --release -p graph-bench -- --compare-neo4j`

| Category | Scenario | rust-graph-db (in-process) ops/s | rust-graph-db p50 / p95 / p99 (µs) | Neo4j 5 CE (HTTP client-server) ops/s | Neo4j p50 / p95 / p99 (µs) | vs Baseline (lat / tput) | Gate |
|---|---|---:|---:|---:|---:|---:|---|
| Writes | Single Node Write | 6.83M | 0.1 / 0.1 / 1.5 | SKIPPED | - | new baseline | NEW BASELINE |
| Writes | Single Edge Write | 18.65M | 0.0 / 0.1 / 0.3 | SKIPPED | - | new baseline | NEW BASELINE |
| Writes | Batch Node Write (10k) | 14.52M | 630.1 / 817.0 / 833.6 | SKIPPED | - | new baseline | NEW BASELINE |
| Writes | Batch Edge Write (61.2k) | 23.05M | 2677.7 / 2705.1 / 2707.5 | SKIPPED | - | new baseline | NEW BASELINE |
| Writes | Batch Node Write (100k) | 14.35M | 7092.3 / 7289.6 / 7307.1 | SKIPPED | - | new baseline | NEW BASELINE |
| Writes | Batch Edge Write (612.2k) | 17.56M | 36645.8 / 38344.1 / 38495.1 | SKIPPED | - | new baseline | NEW BASELINE |
| Updates & Deletes | Property SET (Node) | 10.67M | 0.1 / 0.2 / 0.2 | SKIPPED | - | new baseline | NEW BASELINE |
| Updates & Deletes | DETACH DELETE (Node) | 524.7k | 1.6 / 3.1 / 6.7 | SKIPPED | - | new baseline | NEW BASELINE |
| Traversal & Query | 1-Hop Traversal (10k graph) | 143.0k | 6.8 / 8.9 / 9.9 | SKIPPED | - | new baseline | NEW BASELINE |
| Traversal & Query | 2-Hop Traversal (10k graph) | 59.4k | 16.5 / 23.5 / 23.8 | SKIPPED | - | new baseline | NEW BASELINE |
| Traversal & Query | 3-Hop Traversal (10k graph) | 11.5k | 80.1 / 148.8 / 210.3 | SKIPPED | - | new baseline | NEW BASELINE |
| Traversal & Query | Filtered MATCH WHERE (10k graph) | 975.8 | 982.8 / 1343.7 / 1582.9 | SKIPPED | - | new baseline | NEW BASELINE |
| WAL Durability | WAL Single Write (fsync=on) | 366.4 | 2964.0 / 3399.7 / 4104.0 | N/A (embedded WAL) | - | new baseline | NEW BASELINE |
| WAL Durability | WAL Single Write (fsync=off) | 1.76M | 0.2 / 0.5 / 4.5 | N/A (embedded WAL) | - | new baseline | NEW BASELINE |
| WAL Durability | WAL Batch 10k Nodes (fsync=on) | 1.44M | 6877.9 / 7152.2 / 7176.6 | N/A (embedded WAL) | - | new baseline | NEW BASELINE |
| WAL Durability | WAL Batch 10k Nodes (fsync=off) | 3.17M | 3079.7 / 3556.0 / 3598.3 | N/A (embedded WAL) | - | new baseline | NEW BASELINE |

**Regression Gate Summary (±5.0% threshold):** `0 PASS`, `0 IMPROVED`, `0 REGRESSION`, `16 NEW BASELINE`.

_Architectural fairness note: `rust-graph-db` runs embedded in-process directly over dense memory arenas (zero TCP/HTTP/JSON framing overhead), whereas `Neo4j 5 CE` runs in a separate JVM container accessed over loopback HTTP (`POST /db/neo4j/tx/commit`, fixed `1G` heap / `512M` pagecache). Multi-record writes use `create_*_batch` vs. `UNWIND` batching after warm-up iterations._

---

