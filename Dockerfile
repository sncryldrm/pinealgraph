# Multi-stage Dockerfile for `rust-graph-db` (`graph-studio` HTTP server).
# Produces a minimal Debian Bookworm runtime image for apples-to-apples Docker HTTP
# benchmarking alongside Neo4j 5 CE as well as standalone containerized deployments.

# --- Stage 1: Build release `graph-studio` binary ---
FROM rust:1-slim-bookworm AS builder

WORKDIR /usr/src/rust-graph-db

COPY Cargo.toml Cargo.lock README.md ./
COPY crates ./crates

# Prefer reproducible --locked build; gracefully fall back if host Cargo.lock format is newer.
RUN cargo build --release -p graph-studio --locked \
    || (rm -f Cargo.lock && cargo build --release -p graph-studio)

# --- Stage 2: Minimal Debian Bookworm runtime image ---
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --shell /usr/sbin/nologin rgdb \
    && mkdir -p /data \
    && chown -R rgdb:rgdb /data

COPY --from=builder /usr/src/rust-graph-db/target/release/graph-studio /usr/local/bin/graph-studio

USER rgdb
WORKDIR /data
VOLUME ["/data"]
EXPOSE 7475 7687

HEALTHCHECK --interval=5s --timeout=3s --start-period=5s --retries=10 \
    CMD curl -fsS http://127.0.0.1:7475/api/health >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/graph-studio"]
CMD ["--host", "0.0.0.0", "--port", "7475", "--bolt-port", "7687", "--db", "/data/graph.wal", "--fsync", "on"]
