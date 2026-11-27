//! Command-line argument definitions for `graph-cli`.

use clap::{Parser, ValueEnum};
use graph_storage::{StorageConfig, SyncMode};
use std::fmt;
use std::path::PathBuf;

/// WAL durability mode passed via `--fsync <on|off>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum FsyncArg {
    /// Call `File::sync_data()` on every write or batch (`SyncMode::Fsync`).
    #[default]
    On,
    /// Buffer WAL writes and sync only on explicit `:flush` or clean exit (`SyncMode::Buffered`).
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

/// Interactive Cypher REPL and non-interactive query runner for `rust-graph-db`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "graph-cli",
    version,
    about = "Embedded Rust property graph database with Cypher REPL and WAL persistence"
)]
pub struct CliArgs {
    /// Optional WAL file path for durable disk persistence (runs in-memory if omitted).
    #[arg(long, value_name = "PATH")]
    pub db: Option<PathBuf>,

    /// WAL durability mode: `on` (fsync per write/batch) or `off` (buffered until flush/exit).
    #[arg(long, value_enum, default_value_t = FsyncArg::On)]
    pub fsync: FsyncArg,

    /// Execute one or more semicolon-separated Cypher statements non-interactively and exit.
    #[arg(short = 'e', long = "exec", value_name = "CYPHER")]
    pub exec: Option<String>,

    /// Print the physical query plan instead of executing (requires `--exec`).
    #[arg(long, requires = "exec", conflicts_with = "profile")]
    pub explain: bool,

    /// Execute `--exec` queries with per-operator profiling enabled (requires `--exec`).
    #[arg(long, requires = "exec", conflicts_with = "explain")]
    pub profile: bool,
}

impl CliArgs {
    /// Builds the corresponding [`StorageConfig`] from `--db` and `--fsync`.
    pub fn storage_config(&self) -> StorageConfig {
        match &self.db {
            Some(path) => StorageConfig::persistent(path.clone(), self.fsync.into()),
            None => StorageConfig::in_memory(),
        }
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
    fn defaults_to_in_memory_and_fsync_on() {
        let args = parse_ok(&["graph-cli"]);
        assert_eq!(args.db, None);
        assert_eq!(args.fsync, FsyncArg::On);
        assert_eq!(args.exec, None);
        assert!(!args.explain);
        assert!(!args.profile);
        assert_eq!(args.storage_config(), StorageConfig::in_memory());
    }

    #[test]
    fn parses_persistent_exec_and_explain_flags() {
        let args = parse_ok(&[
            "graph-cli",
            "--db",
            "/tmp/test.wal",
            "--fsync",
            "off",
            "-e",
            "MATCH (n) RETURN n",
            "--explain",
        ]);
        assert_eq!(args.db, Some(PathBuf::from("/tmp/test.wal")));
        assert_eq!(args.fsync, FsyncArg::Off);
        assert_eq!(args.exec.as_deref(), Some("MATCH (n) RETURN n"));
        assert!(args.explain);
        assert!(!args.profile);
        assert_eq!(
            args.storage_config(),
            StorageConfig::persistent("/tmp/test.wal", SyncMode::Buffered)
        );
    }

    #[test]
    fn parses_exec_with_profile_flag() {
        let args = parse_ok(&[
            "graph-cli",
            "--exec",
            "MATCH (n) RETURN n",
            "--profile",
        ]);
        assert_eq!(args.exec.as_deref(), Some("MATCH (n) RETURN n"));
        assert!(!args.explain);
        assert!(args.profile);
    }

    #[test]
    fn rejects_explain_without_exec() {
        let res = CliArgs::try_parse_from(["graph-cli", "--explain"]);
        assert!(res.is_err());
    }

    #[test]
    fn rejects_profile_without_exec() {
        let res = CliArgs::try_parse_from(["graph-cli", "--profile"]);
        assert!(res.is_err());
    }

    #[test]
    fn rejects_explain_and_profile_together() {
        let res = CliArgs::try_parse_from([
            "graph-cli",
            "--exec",
            "MATCH (n) RETURN n",
            "--explain",
            "--profile",
        ]);
        assert!(res.is_err());
    }

    #[test]
    fn rejects_invalid_fsync_value() {
        let res = CliArgs::try_parse_from(["graph-cli", "--fsync", "maybe"]);
        assert!(res.is_err());
    }
}
