## Summary
Briefly describe what this pull request changes and why.

## Related Issues
Closes #

## Changes Made
-
-

## Architectural & Safety Checklist
- [ ] Respects acyclic crate boundaries (`graph-core` <- `graph-storage` / `graph-cypher` <- `graph-engine` <- `graph-cli` / `graph-studio` / `graph-bench`)
- [ ] Zero `unsafe` code, zero `unwrap()` / `expect()`, zero `Rc` / `RefCell` / unnecessary locks
- [ ] Added or updated unit/integration tests covering happy paths and edge cases
- [ ] Updated relevant documentation (`README.md`, `docs/ARCHITECTURE.md`, `CHANGELOG.md`) if needed

## Verification
- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] Benchmark regression gate (`<= 5.0%`) verified if hot paths were touched (link or note rationale in `benchmarks/BENCHMARK_LOG.md`)
