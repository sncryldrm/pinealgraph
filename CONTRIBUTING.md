# Contributing to PinealGraph

Thank you for your interest in contributing to **PinealGraph**! This repository is a pure-Rust workspace built around strict safety, zero-lock ownership, and reproducible performance engineering.

## Development Environment

- **Rust Toolchain:** Rust `1.78+` (Edition 2021) with `rustfmt` and `clippy`
- **Optional (for Neo4j comparison benchmarks):** Docker with `docker compose`

```bash
git clone https://github.com/sncryldrm/pinealgraph.git
cd pinealgraph
cargo test --workspace
```

## Architectural Rules

All contributions must follow the workspace architecture documented in [AGENTS.md](AGENTS.md) and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md):

1. **Strict Acyclic Crate Boundaries:**
   - `graph-core` has zero internal dependencies and defines `NodeId`, `EdgeId`, `PropertyValue`, `Node`, `Edge`, `AdjEntry`, `GraphError`, and the `GraphStore` trait.
   - `graph-cypher` performs lexical and syntactic analysis only — no storage or execution logic.
   - `graph-engine` speaks strictly through `graph_core::GraphStore` and never accesses `graph-storage` internals directly.
2. **Zero `unsafe`, Zero `unwrap()`/`expect()`, Zero Reference Cycles:**
   - `[workspace.lints.rust] unsafe_code = "forbid"` is enforced across all crates.
   - `[workspace.lints.clippy] unwrap_used = "deny"` and `expect_used = "deny"` apply everywhere, including tests. Propagate errors with `?` and `GraphError`.
   - Never introduce raw pointers, `Rc<T>`, `RefCell<T>`, or unnecessary `Arc<RwLock<...>>` / `Arc<Mutex<...>>` locks in the embedded core. Use dense `u64` arena IDs (`NodeId`, `EdgeId`) and `&self` / `&mut self` ownership.
3. **Test Integrity:**
   - Never weaken assertions or mark failing tests `#[ignore]` to hide regressions.

## Mandatory Quality Gates

Before opening a pull request, every check below must pass with zero errors and zero warnings:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Performance & `5%` Regression Gate

For changes that touch storage, indexing, WAL, Cypher planning/execution, HTTP/Bolt serving, or algorithms:

1. Run the benchmark suite before and after your change:
   ```bash
   cargo run --release -p graph-bench
   # Or run Criterion micro/macro benchmarks:
   cargo bench -p graph-bench --bench graph_benchmarks -- --quick
   ```
2. Any scenario regressing by **more than `5.0%`** (`> +5.0%` p50 latency increase or `< -5.0%` throughput decrease vs. [benchmarks/baseline.json](benchmarks/baseline.json)) must either be optimized back within budget or explicitly justified in [benchmarks/BENCHMARK_LOG.md](benchmarks/BENCHMARK_LOG.md) and your PR description.

## Pull Request Workflow

1. Fork the repository and create a focused feature or bugfix branch from `main`.
2. Add unit and/or integration tests covering both happy paths and error cases.
3. Run the mandatory quality gates (`fmt`, `clippy`, `test`).
4. Update relevant documentation (`docs/ARCHITECTURE.md`, `README.md`, or `benchmarks/BENCHMARK_LOG.md`) when behavior, CLI flags, or performance characteristics change.
5. Open a pull request using the repository PR template.
