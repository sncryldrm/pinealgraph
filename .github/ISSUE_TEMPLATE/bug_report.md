---
name: Bug Report
about: Report a bug or unexpected behavior in PinealGraph
title: "[bug]: "
labels: ["bug"]
assignees: []
---

## Summary
A clear and concise description of the bug.

## Affected Crate(s)
- [ ] `graph-core`
- [ ] `graph-storage`
- [ ] `graph-cypher`
- [ ] `graph-engine`
- [ ] `graph-cli`
- [ ] `graph-studio` (HTTP API / Web UI / Bolt)
- [ ] `graph-bench`

## Steps to Reproduce
Include minimal Cypher queries, Rust code, CLI command, or Bolt request:

```cypher
-- Minimal reproduction query
```

## Expected Behavior
What you expected to happen.

## Actual Behavior
What actually happened (including error messages or `EXPLAIN` / `PROFILE` output if relevant).

## Environment
- **PinealGraph version / commit:**
- **Rust version (`rustc --version`):**
- **OS & Architecture:**
- **Storage mode:** (in-memory / WAL `fsync=on` / WAL `fsync=off`)
