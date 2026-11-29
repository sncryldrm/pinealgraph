//! Embedded in-memory property graph storage with dense arena layout, directed/undirected
//! adjacency indexes, O(1) label index, optional secondary equality & ordered range property
//! indexes, uniqueness constraints, and a CRC32-protected binary write-ahead log (WAL).

pub mod config;
pub(crate) mod index;
pub mod store;
pub mod wal;

pub use config::{StorageConfig, SyncMode};
pub use graph_core::{self, CompactionStats};
pub use store::InMemoryGraphStore;
pub use wal::{WalRecord, WAL_FRAME_HEADER_LEN, WAL_HEADER_LEN, WAL_MAGIC, WAL_VERSION};
