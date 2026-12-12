# Changelog

All notable changes to **PinealGraph** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-13

Initial open-source release of **PinealGraph**, a pure-Rust embedded property graph database across 7 workspace crates (`graph-core`, `graph-storage`, `graph-cypher`, `graph-engine`, `graph-cli`, `graph-studio`, `graph-bench`), verified with 225 automated tests, `#![forbid(unsafe_code)]`, and zero `unwrap()`/`expect()` usage.

### Added

- **Core Property Graph Model (`graph-core`):**
  - Dense `NodeId(u64)` / `EdgeId(u64)` identifiers, `Direction`, `PropertyValue` with Cypher three-valued logic, `Node`, `Edge`, `AdjEntry`, `CompactionStats`, typed `GraphError`, and the lock-free `GraphStore` trait.
- **Storage, Indexing, ACID Transactions & WAL (`graph-storage`):**
  - Arena-backed `InMemoryGraphStore` with directed/undirected adjacency lists, O(1) `LabelIndex` and equality `PropertyIndex`, ordered BTree `RangeIndex` (numeric and string prefix seeks), O(1) `UniqueConstraint` enforcement, and small-set `NodeIdSet` optimization.
  - Binary CRC32-framed Write-Ahead Log with 25 record tags (`1..=25`), `SyncMode::Fsync` (`fsync=on`) and `SyncMode::Buffered` (`fsync=off`), torn-tail crash recovery, atomic `compact_wal()`, and persisted named/unnamed indexes & constraints.
  - Explicit ACID transactions (`BEGIN` / `COMMIT` / `ROLLBACK`) with LIFO undo log, read-your-own-writes isolation, and single-`sync_data()` atomic commit.
- **Cypher Lexer, Parser & Query Engine (`graph-cypher`, `graph-engine`):**
  - 74 case-insensitive Cypher keywords supporting `MATCH`, `OPTIONAL MATCH`, `WHERE`, `WITH`, `UNWIND`, `CREATE`, `MERGE` (`ON CREATE/MATCH SET`), `FOREACH`, `SET` (`=`/`+=`/labels), `REMOVE`, `DELETE`/`DETACH DELETE`, `UNION`/`UNION ALL`, `CALL { ... }`, `CALL proc(...) YIELD ...`, `EXPLAIN`, `PROFILE`, `shortestPath`/`allShortestPaths`, variable-length paths (`*min..max`), `:A|B` node/relationship label disjunctions, `EXISTS`/`COUNT`/`COLLECT { ... }` subqueries, `CASE`, `REDUCE`, map projections, list comprehensions, regex (`=~`), `$param` scalars/maps/`List<Map>`, named index/constraint DDL, and `SHOW` / `TERMINATE TRANSACTIONS`.
  - Cardinality-aware logical/physical planner (`PropertyIndexSeek`, `MultiPropertyIndexSeek`, `PropertyRangeSeek`, `PropertyIndexJoin`, `LIMIT` early-stop pushdown, filter fusion, `PreparedQuery`, and schema-versioned `plan_template` caching).
  - Zero-clone streaming push executor, streaming aggregation, 70 built-in functions (63 core + 7 `apoc.*`, including vector similarity `cosineSimilarity`, `euclideanDistance`, `dotProduct`), and 20 built-in procedures (6 `algo.*` incl. `pageRank`, `connectedComponents`, `dijkstra`, `triangleCount`, `degree`, `knn`; 6 `db.*`; `dbms.components`; 7 `apoc.*` incl. `apoc.periodic.iterate`, `apoc.cypher.run`, `apoc.export.graphml.all`).
  - Zero-lock, zero-clone Rust Plugin SDK (`CypherFunction`, `CypherProcedure`, `GraphPlugin`, `ProcedureRegistry`, `ArgRef`).
- **Interactive CLI & REPL (`graph-cli`):**
  - Interactive Cypher REPL and `--exec` script runner with `--db`, `--fsync`, `--explain`, `--profile`, and meta-commands (`:help`, `:stats`, `:compact`, `:flush`, `:quit`).
- **Graph Studio Server, Embedded Web UI & Neo4j Bolt Server (`graph-studio`):**
  - Single-actor zero-lock HTTP/1.1 Keep-Alive server (`--port 7475`) with REST JSON API (`/api/query`, `/api/explain`, `/api/profile`, `/api/overview`, `/api/indexes`, `/api/constraints`, `/api/compact`, `/api/seed`, `/api/benchmarks`) and compact zero-alloc response mode.
  - Neo4j Bolt v4.4 & v5.0–5.4 binary wire protocol + PackStream v1 (`--bolt-port 7687`, `--bolt-auth` / `NEO4J_AUTH`) compatible with standard Neo4j drivers.
  - 100% offline embedded Graph Studio Web UI (force-directed HTML5 Canvas, Cypher editor, `$params` drawer, `EXPLAIN`/`PROFILE` visualizer, Analytics panel, Schema manager, and Benchmark viewer).
- **Benchmarking & Neo4j Comparison Suite (`graph-bench`):**
  - 25 Criterion micro/macro benchmarks and 32 end-to-end scenarios across 7 families, including 3-way comparison (In-Process vs. Docker HTTP `fsync=on` vs. Neo4j 5 CE Docker HTTP) with an automated `>5.0%` regression gate.
- **Open-Source Infrastructure:**
  - MIT `LICENSE`, English `README.md`, `CONTRIBUTING.md`, `SECURITY.md`, GitHub Actions CI (`fmt`, `clippy`, `test`), Issue/PR templates, and multi-stage `Dockerfile`.
