//! Shared benchmark harness modules for `rust-graph-db`:
//! - Latency statistics and `>5.0%` regression gate ([`stats`])
//! - Host hardware inventory ([`hardware`])
//! - Deterministic synthetic property-graph workloads ([`workload`])
//! - Neo4j 5 HTTP transactional API client with graceful fallback ([`neo4j`])
//! - Containerized `rust-graph-db` Docker HTTP API client for 3-way comparison ([`rust_http`])
//! - Baseline JSON persistence and Markdown benchmark log writer ([`report`])

pub mod hardware;
pub mod neo4j;
pub mod report;
pub mod rust_http;
pub mod scenarios;
pub mod stats;
pub mod workload;
