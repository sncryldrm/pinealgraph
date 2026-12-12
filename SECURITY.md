# Security Policy

## Supported Versions

PinealGraph is currently in pre-1.0 active development. Security fixes are provided for the latest release line on `main`:

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities (such as WAL parser panics/DoS, Bolt/PackStream protocol parsing bugs, HTTP parser exploits, authentication bypasses, or query-engine denial-of-service vectors).

Instead, report vulnerabilities privately using one of the following channels:

1. **GitHub Security Advisories (Preferred):** Use the **Report a vulnerability** button in the repository's [Security tab](https://github.com/sncryldrm/pinealgraph/security/advisories).
2. **Direct Maintainer Contact:** If Security Advisories are unavailable, contact the maintainer (`@sncryldrm`) via the email listed on the public GitHub profile.

Please include:
- A clear description of the vulnerability and affected crate(s) (e.g. `graph-storage`, `graph-cypher`, `graph-engine`, `graph-studio`)
- Minimal reproduction steps, Cypher query, WAL payload, or Bolt/HTTP request
- Expected vs. actual behavior and potential impact

### Response Timeline

- **Acknowledgment:** Within 72 hours
- **Triage & Fix Plan:** Within 7 days for confirmed issues
- **Disclosure:** Coordinated disclosure once a fix is merged and released

## Built-In Safety Guarantees

PinealGraph enforces strict memory and reliability invariants across all workspace crates via [Cargo.toml](Cargo.toml):

- `unsafe_code = "forbid"` — zero `unsafe` blocks anywhere in the workspace
- `clippy::unwrap_used = "deny"` and `clippy::expect_used = "deny"` — all runtime failures propagate as typed `graph_core::GraphError` values
- Recursive expression depth guard (`MAX_EXPR_DEPTH = 64`), HTTP payload size limit (`8 MiB`), and CRC32-verified WAL frames with torn-tail recovery
