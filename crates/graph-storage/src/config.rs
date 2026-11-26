use std::path::{Path, PathBuf};

/// Durability policy for the write-ahead log (WAL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Flush and call `File::sync_data()` after every single or batched mutation.
    ///
    /// Guarantees durability across OS crashes and power loss at the cost of disk fsync latency.
    #[default]
    Fsync,
    /// Write records to an internal userspace buffer / OS page cache without calling `sync_data()`.
    ///
    /// Maximizes write throughput; call `GraphStore::flush()` to durably persist buffered records.
    Buffered,
}

/// Configuration for opening an [`crate::InMemoryGraphStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageConfig {
    /// Optional path to the binary WAL file. `None` runs purely in memory without persistence.
    pub wal_path: Option<PathBuf>,
    /// WAL durability mode used when `wal_path` is `Some(_)`.
    pub sync_mode: SyncMode,
}

impl StorageConfig {
    /// Creates an ephemeral in-memory configuration without WAL persistence.
    #[inline]
    pub fn in_memory() -> Self {
        Self {
            wal_path: None,
            sync_mode: SyncMode::Buffered,
        }
    }

    /// Creates a WAL-backed persistent configuration at `path` with the requested `sync_mode`.
    #[inline]
    pub fn persistent(path: impl Into<PathBuf>, sync_mode: SyncMode) -> Self {
        Self {
            wal_path: Some(path.into()),
            sync_mode,
        }
    }

    /// Returns the configured WAL file path, if persistence is enabled.
    #[inline]
    pub fn wal_path(&self) -> Option<&Path> {
        self.wal_path.as_deref()
    }

    /// Returns the configured WAL synchronization mode.
    #[inline]
    pub const fn sync_mode(&self) -> SyncMode {
        self.sync_mode
    }
}

impl Default for StorageConfig {
    #[inline]
    fn default() -> Self {
        Self::in_memory()
    }
}
