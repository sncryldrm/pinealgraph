//! Command-line argument definitions for `graph-studio`.

use crate::bolt::BoltAuth;
use clap::{Parser, ValueEnum};
use graph_core::Result;
use graph_storage::{StorageConfig, SyncMode};
use std::fmt;
use std::path::PathBuf;

/// WAL durability mode passed via `--fsync <on|off>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum FsyncArg {
    /// Call `File::sync_data()` on every write or batch (`SyncMode::Fsync`).
    #[default]
    On,
    /// Buffer WAL writes and sync only on explicit `/api/flush` (`SyncMode::Buffered`).
    Off,
}

impl From<FsyncArg> for SyncMode {
    #[inline]
    fn from(arg: FsyncArg) -> Self {
        match arg {
            FsyncArg::On => Self::Fsync,
            FsyncArg::Off => Self::Buffered,
        }
    }
}

impl fmt::Display for FsyncArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::On => write!(f, "on"),
            Self::Off => write!(f, "off"),
        }
    }
}

/// Embedded HTTP server & interactive Web UI ("Rust Graph Studio") for `rust-graph-db`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "graph-studio",
    version,
    about = "Embedded zero-lock HTTP server and interactive Web UI for rust-graph-db"
)]
pub struct CliArgs {
    /// Bind host address for the HTTP server.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,

    /// Bind TCP port for the HTTP server.
    #[arg(long, default_value_t = 7475)]
    pub port: u16,

    /// Bind TCP port for Neo4j Bolt v4.4/v5.x wire protocol (0 disables Bolt).
    #[arg(long, default_value_t = 7687)]
    pub bolt_port: u16,

    /// Optional Bolt authentication (`none` or `user/password`; falls back to `NEO4J_AUTH`).
    #[arg(long, value_name = "SPEC")]
    pub bolt_auth: Option<String>,

    /// Optional WAL file path for durable disk persistence (runs in-memory if omitted).
    #[arg(long, value_name = "PATH")]
    pub db: Option<PathBuf>,

    /// WAL durability mode: `on` (fsync per write/batch) or `off` (buffered until flush).
    #[arg(long, value_enum, default_value_t = FsyncArg::On)]
    pub fsync: FsyncArg,

    /// Preload the Tech & Movies Knowledge Graph demo dataset on startup if the store is empty.
    #[arg(long, default_value_t = false)]
    pub seed_demo: bool,

    /// Path to the benchmark baseline JSON file displayed in the Benchmarks tab.
    #[arg(long, value_name = "PATH", default_value = "benchmarks/baseline.json")]
    pub baseline_path: PathBuf,
}

impl CliArgs {
    /// Builds the corresponding [`StorageConfig`] from `--db` and `--fsync`.
    pub fn storage_config(&self) -> StorageConfig {
        match &self.db {
            Some(path) => StorageConfig::persistent(path.clone(), self.fsync.into()),
            None => StorageConfig::in_memory(),
        }
    }

    /// Formats the `host:port` bind address string.
    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Formats the `host:bolt_port` bind address string.
    pub fn bolt_bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.bolt_port)
    }

    /// Resolves Bolt authentication from `--bolt-auth`, falling back to `NEO4J_AUTH`, or `None`.
    pub fn resolve_bolt_auth(&self) -> Result<BoltAuth> {
        if let Some(spec) = &self.bolt_auth {
            return BoltAuth::parse(spec);
        }
        if let Ok(env_spec) = std::env::var("NEO4J_AUTH") {
            return BoltAuth::parse(&env_spec);
        }
        Ok(BoltAuth::None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(args: &[&str]) -> CliArgs {
        match CliArgs::try_parse_from(args) {
            Ok(parsed) => parsed,
            Err(err) => panic!("expected CLI parse success, got: {err}"),
        }
    }

    #[test]
    fn defaults_match_spec() {
        let args = parse_ok(&["graph-studio"]);
        assert_eq!(args.host, "127.0.0.1");
        assert_eq!(args.port, 7475);
        assert_eq!(args.bolt_port, 7687);
        assert_eq!(args.bolt_auth, None);
        assert_eq!(args.db, None);
        assert_eq!(args.fsync, FsyncArg::On);
        assert!(!args.seed_demo);
        assert_eq!(
            args.baseline_path,
            PathBuf::from("benchmarks/baseline.json")
        );
        assert_eq!(args.bind_addr(), "127.0.0.1:7475");
        assert_eq!(args.storage_config(), StorageConfig::in_memory());
    }

    #[test]
    fn parses_all_flags() {
        let args = parse_ok(&[
            "graph-studio",
            "--host",
            "0.0.0.0",
            "--port",
            "8080",
            "--db",
            "/tmp/studio.wal",
            "--fsync",
            "off",
            "--seed-demo",
            "--baseline-path",
            "/tmp/custom-baseline.json",
        ]);
        assert_eq!(args.host, "0.0.0.0");
        assert_eq!(args.port, 8080);
        assert_eq!(args.db, Some(PathBuf::from("/tmp/studio.wal")));
        assert_eq!(args.fsync, FsyncArg::Off);
        assert!(args.seed_demo);
        assert_eq!(
            args.baseline_path,
            PathBuf::from("/tmp/custom-baseline.json")
        );
        assert_eq!(args.bind_addr(), "0.0.0.0:8080");
        assert_eq!(
            args.storage_config(),
            StorageConfig::persistent("/tmp/studio.wal", SyncMode::Buffered)
        );
    }

    #[test]
    fn rejects_invalid_fsync_value() {
        let res = CliArgs::try_parse_from(["graph-studio", "--fsync", "always"]);
        assert!(res.is_err());
    }

    #[test]
    fn parses_bolt_flags_and_auth() {
        let args = parse_ok(&[
            "graph-studio",
            "--bolt-port",
            "0",
            "--bolt-auth",
            "neo4j/pass123",
        ]);
        assert_eq!(args.bolt_port, 0);
        assert_eq!(args.bolt_auth.as_deref(), Some("neo4j/pass123"));
        assert_eq!(
            args.resolve_bolt_auth().ok(),
            Some(BoltAuth::Basic {
                username: "neo4j".to_owned(),
                password: "pass123".to_owned(),
            })
        );
    }
}
