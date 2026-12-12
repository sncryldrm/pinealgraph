use crate::config::{StorageConfig, SyncMode};
use crate::index::{FastHashMap, IndexKey, LabelIndex, NodeIdSet, PropertyIndex, RangeIndex};
use crate::wal::{WalRecord, WalWriter};
use graph_core::{
    AdjEntry, CompactionStats, Direction, Edge, EdgeId, GraphError, GraphStore, Node, NodeId,
    PropertyMap, PropertyValue, Result,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::ops::{Bound, ControlFlow};
use std::path::{Path, PathBuf};

/// Compact, copyable adjacency record stored in per-node `outgoing` and `incoming` lists.
///
/// Stores an interned `rel_type_id` so filtered neighbor traversals avoid chasing `edges[edge_id]`
/// or comparing heap strings on the hot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdjRecord {
    edge_id: EdgeId,
    neighbor_id: NodeId,
    rel_type_id: u32,
}

/// Exact inverse operation recorded in the transaction undo log for `ROLLBACK`.
#[derive(Debug)]
enum UndoOp {
    UndoCreateNode(NodeId),
    UndoCreateEdge(EdgeId),
    RestoreNodeProperty {
        id: NodeId,
        key: String,
        old_value: Option<PropertyValue>,
    },
    UndoAddNodeLabel {
        id: NodeId,
        label: String,
    },
    RestoreNodeLabel {
        id: NodeId,
        label: String,
        pos: usize,
    },
    RestoreEdgeProperty {
        id: EdgeId,
        key: String,
        old_value: Option<PropertyValue>,
    },
    RestoreDeletedEdge(Edge),
    RestoreDeletedNode(Node),
    RestoreDetachDeletedNode {
        node: Node,
        edges: Vec<Edge>,
    },
    UndoCreatePropertyIndex {
        label: String,
        key: String,
    },
    RestoreDroppedPropertyIndex {
        label: String,
        key: String,
    },
    UndoCreateRangeIndex {
        label: String,
        key: String,
    },
    RestoreDroppedRangeIndex {
        label: String,
        key: String,
    },
    UndoCreateUniqueConstraint {
        label: String,
        key: String,
    },
    RestoreDroppedUniqueConstraint {
        label: String,
        key: String,
    },
    UndoCreateNamedIndex {
        name: String,
        is_range: bool,
        label: String,
        key: String,
        existed_unnamed: bool,
    },
    RestoreDroppedNamedIndex {
        name: String,
        is_range: bool,
        label: String,
        key: String,
    },
}

/// Active explicit ACID transaction state: in-memory undo log + deferred WAL buffer.
#[derive(Debug)]
struct ActiveTransaction {
    undo: Vec<UndoOp>,
    pending_wal: Vec<WalRecord>,
    start_node_len: usize,
    start_edge_len: usize,
}

/// Embedded in-memory property graph store backed by dense arenas, directed/undirected adjacency
/// indexes, O(1) label index, optional secondary `(label, property)` equality & ordered range
/// indexes, optional uniqueness constraints, and an optional CRC32-protected binary write-ahead
/// log (WAL).
#[derive(Debug)]
pub struct InMemoryGraphStore {
    config: StorageConfig,
    nodes: Vec<Option<Node>>,
    edges: Vec<Option<Edge>>,
    live_nodes: usize,
    live_edges: usize,
    outgoing: Vec<Vec<AdjRecord>>,
    incoming: Vec<Vec<AdjRecord>>,
    rel_type_ids: FastHashMap<String, u32>,
    label_index: LabelIndex,
    property_index: PropertyIndex,
    range_index: RangeIndex,
    constraint_index: PropertyIndex,
    named_indexes: BTreeMap<String, (bool, String, String)>,
    schema_version: u64,
    wal: Option<WalWriter>,
    active_tx: Option<Box<ActiveTransaction>>,
}

impl Default for InMemoryGraphStore {
    #[inline]
    fn default() -> Self {
        Self::new_in_memory()
    }
}

impl InMemoryGraphStore {
    /// Creates a fresh ephemeral in-memory graph store with no WAL persistence.
    pub fn new_in_memory() -> Self {
        Self {
            config: StorageConfig::in_memory(),
            nodes: Vec::new(),
            edges: Vec::new(),
            live_nodes: 0,
            live_edges: 0,
            outgoing: Vec::new(),
            incoming: Vec::new(),
            rel_type_ids: FastHashMap::default(),
            label_index: LabelIndex::default(),
            property_index: PropertyIndex::default(),
            range_index: RangeIndex::default(),
            constraint_index: PropertyIndex::default(),
            named_indexes: BTreeMap::new(),
            schema_version: 0,
            wal: None,
            active_tx: None,
        }
    }

    /// Opens a graph store according to `config`.
    ///
    /// When `config.wal_path` is `Some(path)`, opens or initializes the WAL file, replays all
    /// valid frames through the shared internal `apply_*` helpers, and gracefully truncates any
    /// incomplete/torn trailing frame. Returns [`GraphError::WalCorruption`] on an invalid WAL
    /// header or mid-file corruption.
    pub fn open(config: StorageConfig) -> Result<Self> {
        let Some(path) = config.wal_path.clone() else {
            return Ok(Self {
                config,
                ..Self::new_in_memory()
            });
        };

        let (records, wal_writer) = WalWriter::open_and_recover(&path, config.sync_mode)?;
        let mut store = Self {
            config,
            nodes: Vec::new(),
            edges: Vec::new(),
            live_nodes: 0,
            live_edges: 0,
            outgoing: Vec::new(),
            incoming: Vec::new(),
            rel_type_ids: FastHashMap::default(),
            label_index: LabelIndex::default(),
            property_index: PropertyIndex::default(),
            range_index: RangeIndex::default(),
            constraint_index: PropertyIndex::default(),
            named_indexes: BTreeMap::new(),
            schema_version: 0,
            wal: None,
            active_tx: None,
        };

        for recovered in records {
            store.replay_record(recovered.record, recovered.offset)?;
        }

        store.wal = Some(wal_writer);
        Ok(store)
    }

    /// Returns the configuration this store was opened with.
    #[inline]
    pub fn config(&self) -> &StorageConfig {
        &self.config
    }

    // --- Explicit ACID Transaction Lifecycle ---

    /// Returns `true` if an explicit transaction is currently active.
    #[inline]
    pub fn in_transaction(&self) -> bool {
        self.active_tx.is_some()
    }

    /// Begins an explicit ACID transaction with read-your-own-writes isolation and deferred WAL
    /// durability until [`Self::commit_transaction`].
    pub fn begin_transaction(&mut self) -> Result<()> {
        if self.active_tx.is_some() {
            return Err(GraphError::TransactionError(
                "transaction already active (nested transactions are not supported)".to_owned(),
            ));
        }
        self.active_tx = Some(Box::new(ActiveTransaction {
            undo: Vec::new(),
            pending_wal: Vec::new(),
            start_node_len: self.nodes.len(),
            start_edge_len: self.edges.len(),
        }));
        Ok(())
    }

    /// Commits the active transaction, writing all buffered WAL records atomically with a single
    /// `sync_data()` (in `SyncMode::Fsync`) and clearing the undo log.
    pub fn commit_transaction(&mut self) -> Result<()> {
        if self.active_tx.is_none() {
            return Err(GraphError::TransactionError(
                "no active transaction to commit".to_owned(),
            ));
        }
        if let (Some(wal), Some(tx)) = (&mut self.wal, &self.active_tx) {
            wal.append_records_atomic(&tx.pending_wal)?;
        }
        self.active_tx = None;
        Ok(())
    }

    /// Rolls back the active transaction, replaying the undo log in reverse order to restore the
    /// exact pre-transaction in-memory state (including monotonic ID high-water marks) while
    /// discarding all buffered WAL records so zero uncommitted bytes ever touch disk.
    pub fn rollback_transaction(&mut self) -> Result<()> {
        let Some(tx) = self.active_tx.take() else {
            return Err(GraphError::TransactionError(
                "no active transaction to rollback".to_owned(),
            ));
        };

        for op in tx.undo.into_iter().rev() {
            self.apply_undo_op(op);
        }

        self.nodes.truncate(tx.start_node_len);
        self.outgoing.truncate(tx.start_node_len);
        self.incoming.truncate(tx.start_node_len);
        self.edges.truncate(tx.start_edge_len);
        Ok(())
    }

    fn apply_undo_op(&mut self, op: UndoOp) {
        match op {
            UndoOp::UndoCreateNode(id) => {
                self.apply_delete_node(id);
            }
            UndoOp::UndoCreateEdge(id) => {
                self.apply_delete_edge(id);
            }
            UndoOp::RestoreNodeProperty { id, key, old_value } => match old_value {
                Some(val) => self.apply_set_node_property(id, key, val),
                None => self.apply_remove_node_property(id, &key),
            },
            UndoOp::UndoAddNodeLabel { id, label } => {
                self.apply_remove_node_label(id, &label);
            }
            UndoOp::RestoreNodeLabel { id, label, pos } => {
                self.restore_removed_node_label(id, label, pos);
            }
            UndoOp::RestoreEdgeProperty { id, key, old_value } => match old_value {
                Some(val) => self.apply_set_edge_property(id, key, val),
                None => self.apply_remove_edge_property(id, &key),
            },
            UndoOp::RestoreDeletedEdge(edge) => {
                self.restore_deleted_edge(edge);
            }
            UndoOp::RestoreDeletedNode(node) => {
                self.restore_deleted_node(node);
            }
            UndoOp::RestoreDetachDeletedNode { node, edges } => {
                self.restore_deleted_node(node);
                for edge in edges {
                    self.restore_deleted_edge(edge);
                }
            }
            UndoOp::UndoCreatePropertyIndex { label, key } => {
                self.apply_drop_property_index(&label, &key);
            }
            UndoOp::RestoreDroppedPropertyIndex { label, key } => {
                self.apply_create_property_index(label, key);
            }
            UndoOp::UndoCreateRangeIndex { label, key } => {
                self.apply_drop_range_index(&label, &key);
            }
            UndoOp::RestoreDroppedRangeIndex { label, key } => {
                self.apply_create_range_index(label, key);
            }
            UndoOp::UndoCreateUniqueConstraint { label, key } => {
                self.apply_drop_unique_constraint(&label, &key);
            }
            UndoOp::RestoreDroppedUniqueConstraint { label, key } => {
                self.apply_create_unique_constraint(label, key);
            }
            UndoOp::UndoCreateNamedIndex {
                name,
                is_range,
                label,
                key,
                existed_unnamed,
            } => {
                self.named_indexes.remove(&name);
                if !existed_unnamed {
                    if is_range {
                        self.apply_drop_range_index(&label, &key);
                    } else {
                        self.apply_drop_property_index(&label, &key);
                    }
                } else {
                    self.schema_version = self.schema_version.wrapping_add(1);
                }
            }
            UndoOp::RestoreDroppedNamedIndex {
                name,
                is_range,
                label,
                key,
            } => {
                self.apply_create_named_index(name, is_range, label, key);
            }
        }
    }

    fn restore_removed_node_label(&mut self, id: NodeId, label: String, pos: usize) {
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) else {
            return;
        };
        if node.has_label(&label) {
            return;
        }
        self.label_index.insert(&label, id);
        if !self.property_index.is_empty() {
            self.property_index
                .on_label_added(id, &label, &node.properties);
        }
        if !self.range_index.is_empty() {
            self.range_index
                .on_label_added(id, &label, &node.properties);
        }
        if !self.constraint_index.is_empty() {
            self.constraint_index
                .on_label_added(id, &label, &node.properties);
        }
        let insert_at = pos.min(node.labels.len());
        node.labels.insert(insert_at, label);
    }

    fn restore_deleted_node(&mut self, node: Node) {
        let id = node.id;
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        if idx >= self.nodes.len() || self.nodes[idx].is_some() {
            return;
        }
        for label in &node.labels {
            self.label_index.insert(label, id);
        }
        if !self.property_index.is_empty() {
            self.property_index
                .index_node(id, &node.labels, &node.properties);
        }
        if !self.range_index.is_empty() {
            self.range_index
                .index_node(id, &node.labels, &node.properties);
        }
        if !self.constraint_index.is_empty() {
            self.constraint_index
                .index_node(id, &node.labels, &node.properties);
        }
        self.nodes[idx] = Some(node);
        self.live_nodes += 1;
    }

    fn restore_deleted_edge(&mut self, edge: Edge) {
        let id = edge.id;
        let Some(idx) = Self::edge_index(id) else {
            return;
        };
        if idx >= self.edges.len() || self.edges[idx].is_some() {
            return;
        }
        let Ok(rel_type_id) = self.intern_rel_type(&edge.rel_type) else {
            return;
        };
        if let Some(src_idx) = Self::node_index(edge.src) {
            if let Some(out_list) = self.outgoing.get_mut(src_idx) {
                out_list.push(AdjRecord {
                    edge_id: id,
                    neighbor_id: edge.dst,
                    rel_type_id,
                });
            }
        }
        if let Some(dst_idx) = Self::node_index(edge.dst) {
            if let Some(in_list) = self.incoming.get_mut(dst_idx) {
                in_list.push(AdjRecord {
                    edge_id: id,
                    neighbor_id: edge.src,
                    rel_type_id,
                });
            }
        }
        self.edges[idx] = Some(edge);
        self.live_edges += 1;
    }

    /// Registers a secondary equality index for `(label, key)` and backfills all existing live
    /// nodes carrying `label`. Calling this again for an already-indexed pair is a safe no-op.
    ///
    /// When WAL persistence is enabled, this method performs best-effort WAL persistence before
    /// updating memory; prefer [`GraphStore::create_property_index`] or
    /// [`Self::create_property_index_persisted`] to handle I/O errors explicitly.
    pub fn create_property_index(&mut self, label: impl Into<String>, key: impl Into<String>) {
        let _ = self.create_property_index_persisted(label, key);
    }

    /// Registers a secondary equality index for `(label, key)`, writing WAL tag `16` before
    /// backfilling in memory when persistence is enabled. No-op (and writes no WAL frame) if
    /// already indexed.
    pub fn create_property_index_persisted(
        &mut self,
        label: impl Into<String>,
        key: impl Into<String>,
    ) -> Result<()> {
        let label = label.into();
        let key = key.into();
        if self.property_index.has_index(&label, &key) {
            return Ok(());
        }
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::UndoCreatePropertyIndex {
                label: label.clone(),
                key: key.clone(),
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::CreatePropertyIndex {
                    label: label.clone(),
                    key: key.clone(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_property_index(&label, &key)?;
        }
        self.apply_create_property_index(label, key);
        Ok(())
    }

    /// Drops an existing secondary equality index for `(label, key)`. Returns `true` if removed.
    ///
    /// When WAL persistence is enabled, this method performs best-effort WAL persistence before
    /// updating memory; prefer [`GraphStore::drop_property_index`] or
    /// [`Self::drop_property_index_persisted`] to handle I/O errors explicitly.
    pub fn drop_property_index(&mut self, label: &str, key: &str) -> bool {
        self.drop_property_index_persisted(label, key)
            .unwrap_or(false)
    }

    /// Drops an existing secondary equality index for `(label, key)`, writing WAL tag `17` before
    /// updating memory when persistence is enabled. Returns `true` if the index existed (and
    /// writes no WAL frame if absent).
    pub fn drop_property_index_persisted(&mut self, label: &str, key: &str) -> Result<bool> {
        if !self.property_index.has_index(label, key) {
            return Ok(false);
        }
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::RestoreDroppedPropertyIndex {
                label: label.to_owned(),
                key: key.to_owned(),
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::DropPropertyIndex {
                    label: label.to_owned(),
                    key: key.to_owned(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_drop_property_index(label, key)?;
        }
        Ok(self.apply_drop_property_index(label, key))
    }

    /// Registers an ordered range index for `(label, key)`, writing WAL tag `19` before
    /// backfilling in memory when persistence is enabled. No-op (and writes no WAL frame) if
    /// already indexed.
    pub fn create_range_index_persisted(
        &mut self,
        label: impl Into<String>,
        key: impl Into<String>,
    ) -> Result<()> {
        let label = label.into();
        let key = key.into();
        if self.range_index.has_index(&label, &key) {
            return Ok(());
        }
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::UndoCreateRangeIndex {
                label: label.clone(),
                key: key.clone(),
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::CreateRangeIndex {
                    label: label.clone(),
                    key: key.clone(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_range_index(&label, &key)?;
        }
        self.apply_create_range_index(label, key);
        Ok(())
    }

    /// Drops an existing ordered range index for `(label, key)`, writing WAL tag `20` before
    /// updating memory when persistence is enabled. Returns `true` if the index existed (and
    /// writes no WAL frame if absent).
    pub fn drop_range_index_persisted(&mut self, label: &str, key: &str) -> Result<bool> {
        if !self.range_index.has_index(label, key) {
            return Ok(false);
        }
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::RestoreDroppedRangeIndex {
                label: label.to_owned(),
                key: key.to_owned(),
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::DropRangeIndex {
                    label: label.to_owned(),
                    key: key.to_owned(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_drop_range_index(label, key)?;
        }
        Ok(self.apply_drop_range_index(label, key))
    }

    /// Creates a uniqueness constraint for `(label, key)`, validating all existing live nodes
    /// first, then writing WAL tag `21` before updating in-memory state. Idempotent (writes no
    /// WAL frame if already registered).
    pub fn create_unique_constraint_persisted(
        &mut self,
        label: impl Into<String>,
        key: impl Into<String>,
    ) -> Result<()> {
        let label = label.into();
        let key = key.into();
        if self.constraint_index.has_index(&label, &key) {
            return Ok(());
        }
        self.validate_existing_unique_constraint(&label, &key)?;
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::UndoCreateUniqueConstraint {
                label: label.clone(),
                key: key.clone(),
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::CreateUniqueConstraint {
                    label: label.clone(),
                    key: key.clone(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_unique_constraint(&label, &key)?;
        }
        self.apply_create_unique_constraint(label, key);
        Ok(())
    }

    /// Drops an existing uniqueness constraint for `(label, key)`, writing WAL tag `22` before
    /// updating memory when persistence is enabled. Returns `true` if the constraint existed (and
    /// writes no WAL frame if absent).
    pub fn drop_unique_constraint_persisted(&mut self, label: &str, key: &str) -> Result<bool> {
        if !self.constraint_index.has_index(label, key) {
            return Ok(false);
        }
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::RestoreDroppedUniqueConstraint {
                label: label.to_owned(),
                key: key.to_owned(),
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::DropUniqueConstraint {
                    label: label.to_owned(),
                    key: key.to_owned(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_drop_unique_constraint(label, key)?;
        }
        Ok(self.apply_drop_unique_constraint(label, key))
    }

    /// Registers a named secondary equality index (`WAL` tag `23`).
    pub fn create_named_property_index_persisted(
        &mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        key: impl Into<String>,
    ) -> Result<()> {
        let name = name.into();
        let label = label.into();
        let key = key.into();
        if self.named_indexes.contains_key(&name) {
            return Ok(());
        }
        let existed_unnamed = self.property_index.has_index(&label, &key);
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::UndoCreateNamedIndex {
                name: name.clone(),
                is_range: false,
                label: label.clone(),
                key: key.clone(),
                existed_unnamed,
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::CreateNamedPropertyIndex {
                    name: name.clone(),
                    label: label.clone(),
                    key: key.clone(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_named_property_index(&name, &label, &key)?;
        }
        self.apply_create_named_index(name, false, label, key);
        Ok(())
    }

    /// Registers a named ordered range index (`WAL` tag `24`).
    pub fn create_named_range_index_persisted(
        &mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        key: impl Into<String>,
    ) -> Result<()> {
        let name = name.into();
        let label = label.into();
        let key = key.into();
        if self.named_indexes.contains_key(&name) {
            return Ok(());
        }
        let existed_unnamed = self.range_index.has_index(&label, &key);
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::UndoCreateNamedIndex {
                name: name.clone(),
                is_range: true,
                label: label.clone(),
                key: key.clone(),
                existed_unnamed,
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::CreateNamedRangeIndex {
                    name: name.clone(),
                    label: label.clone(),
                    key: key.clone(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_named_range_index(&name, &label, &key)?;
        }
        self.apply_create_named_index(name, true, label, key);
        Ok(())
    }

    /// Drops a named equality or range index by `name` (`WAL` tag `25`).
    pub fn drop_index_by_name_persisted(&mut self, name: &str) -> Result<bool> {
        let Some((is_range, label, key)) = self.named_indexes.get(name).cloned() else {
            return Ok(false);
        };
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::RestoreDroppedNamedIndex {
                name: name.to_owned(),
                is_range,
                label,
                key,
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::DropNamedIndex {
                    name: name.to_owned(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_drop_named_index(name)?;
        }
        Ok(self.apply_drop_named_index(name))
    }

    /// Rewrites persistent WAL state into a crash-safe, atomically replaced snapshot of all live
    /// nodes, live edges, monotonic ID high-water marks, registered secondary equality & ordered
    /// range indexes, and active uniqueness constraints.
    ///
    /// [`CompactionStats::persisted_indexes`] reports the combined count of persisted exact
    /// property indexes and ordered range indexes; active uniqueness constraints are also
    /// persisted in the compacted WAL.
    ///
    /// Ephemeral in-memory stores return zero-byte [`CompactionStats`] with live counts.
    pub fn compact_wal(&mut self) -> Result<CompactionStats> {
        if self.active_tx.is_some() {
            return Err(GraphError::TransactionError(
                "cannot compact WAL while a transaction is active".to_owned(),
            ));
        }
        let Some(wal_path) = self.config.wal_path.clone() else {
            return Ok(CompactionStats {
                bytes_before: 0,
                bytes_after: 0,
                live_nodes: self.live_nodes,
                live_edges: self.live_edges,
                persisted_indexes: self.property_index.list_indexes().len()
                    + self.range_index.list_indexes().len(),
            });
        };

        if let Some(wal) = &mut self.wal {
            wal.flush()?;
        }
        let bytes_before = fs::metadata(&wal_path)?.len();
        let tmp_path = Self::compaction_temp_path(&wal_path);

        let persisted_indexes = match self.write_compacted_wal(&tmp_path) {
            Ok(count) => count,
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        };

        if let Err(err) = fs::rename(&tmp_path, &wal_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }

        // Best-effort sync of the parent directory so the atomic rename is durable on POSIX.
        if let Some(parent) = wal_path.parent() {
            let dir_path = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            if let Ok(dir) = File::open(dir_path) {
                let _ = dir.sync_all();
            }
        }

        // Release old WAL handle before reopening at EOF of the compacted WAL file.
        self.wal = None;
        let (new_writer, bytes_after) = WalWriter::open_append(&wal_path, self.config.sync_mode)?;
        self.wal = Some(new_writer);

        Ok(CompactionStats {
            bytes_before,
            bytes_after,
            live_nodes: self.live_nodes,
            live_edges: self.live_edges,
            persisted_indexes,
        })
    }

    fn compaction_temp_path(wal_path: &Path) -> PathBuf {
        let mut os = wal_path.as_os_str().to_os_string();
        os.push(".compact.tmp");
        PathBuf::from(os)
    }

    fn write_compacted_wal(&self, tmp_path: &Path) -> Result<usize> {
        let mut writer = WalWriter::create_fresh(tmp_path, SyncMode::Buffered)?;
        let total_node_slots = self.nodes.len() as u64;
        let total_edge_slots = self.edges.len() as u64;
        let mut emitted_node_cursor: u64 = 0;
        let mut emitted_edge_cursor: u64 = 0;

        // Emit live nodes grouped into contiguous ID runs, advancing past deleted tombstone gaps.
        let mut node_run: Vec<&Node> = Vec::new();
        let mut idx = 0usize;
        while idx < self.nodes.len() {
            if self.nodes[idx].is_none() {
                idx += 1;
                continue;
            }
            let run_start = idx as u64;
            if run_start > emitted_node_cursor {
                writer.append_advance_next_ids(run_start, emitted_edge_cursor)?;
            }
            node_run.clear();
            while idx < self.nodes.len() {
                match self.nodes[idx].as_ref() {
                    Some(node) => {
                        node_run.push(node);
                        idx += 1;
                    }
                    None => break,
                }
            }
            writer.append_compacted_nodes(&node_run)?;
            emitted_node_cursor = idx as u64;
        }

        // Emit live edges grouped into contiguous ID runs, advancing past deleted tombstone gaps.
        let mut edge_run: Vec<&Edge> = Vec::new();
        let mut idx = 0usize;
        while idx < self.edges.len() {
            if self.edges[idx].is_none() {
                idx += 1;
                continue;
            }
            let run_start = idx as u64;
            if run_start > emitted_edge_cursor {
                writer.append_advance_next_ids(total_node_slots, run_start)?;
                emitted_node_cursor = total_node_slots;
            }
            edge_run.clear();
            while idx < self.edges.len() {
                match self.edges[idx].as_ref() {
                    Some(edge) => {
                        edge_run.push(edge);
                        idx += 1;
                    }
                    None => break,
                }
            }
            writer.append_compacted_edges(&edge_run)?;
            emitted_edge_cursor = idx as u64;
        }

        // Preserve exact monotonic high-water marks when tail slots are tombstones.
        if emitted_node_cursor < total_node_slots || emitted_edge_cursor < total_edge_slots {
            writer.append_advance_next_ids(total_node_slots, total_edge_slots)?;
        }

        // Persist every active secondary property index deterministically (using named tags when named).
        let property_indexes = self.property_index.list_indexes();
        for (label, key) in &property_indexes {
            if let Some((name, _)) = self
                .named_indexes
                .iter()
                .find(|(_, (r, l, k))| !*r && l == label && k == key)
            {
                writer.append_create_named_property_index(name, label, key)?;
            } else {
                writer.append_create_property_index(label, key)?;
            }
        }

        // Persist every active ordered range index deterministically (using named tags when named).
        let range_indexes = self.range_index.list_indexes();
        for (label, key) in &range_indexes {
            if let Some((name, _)) = self
                .named_indexes
                .iter()
                .find(|(_, (r, l, k))| *r && l == label && k == key)
            {
                writer.append_create_named_range_index(name, label, key)?;
            } else {
                writer.append_create_range_index(label, key)?;
            }
        }

        // Persist every active uniqueness constraint deterministically.
        let unique_constraints = self.constraint_index.list_indexes();
        for (label, key) in &unique_constraints {
            writer.append_create_unique_constraint(label, key)?;
        }

        writer.flush()?;
        Ok(property_indexes.len() + range_indexes.len())
    }

    // --- Internal ID & Interning Helpers ---

    #[inline]
    fn next_node_id(&self) -> NodeId {
        NodeId::new(self.nodes.len() as u64)
    }

    #[inline]
    fn next_edge_id(&self) -> EdgeId {
        EdgeId::new(self.edges.len() as u64)
    }

    #[inline]
    fn node_index(id: NodeId) -> Option<usize> {
        usize::try_from(id.as_u64()).ok()
    }

    #[inline]
    fn edge_index(id: EdgeId) -> Option<usize> {
        usize::try_from(id.as_u64()).ok()
    }

    #[inline]
    fn get_node_internal(&self, id: NodeId) -> Option<&Node> {
        Self::node_index(id)
            .and_then(|idx| self.nodes.get(idx))
            .and_then(Option::as_ref)
    }

    #[inline]
    fn get_edge_internal(&self, id: EdgeId) -> Option<&Edge> {
        Self::edge_index(id)
            .and_then(|idx| self.edges.get(idx))
            .and_then(Option::as_ref)
    }

    fn intern_rel_type(&mut self, rel_type: &str) -> Result<u32> {
        if let Some(&id) = self.rel_type_ids.get(rel_type) {
            return Ok(id);
        }
        let next_id = u32::try_from(self.rel_type_ids.len()).map_err(|_| {
            GraphError::InvalidArgument("relationship type interner capacity exceeded".to_owned())
        })?;
        self.rel_type_ids.insert(rel_type.to_owned(), next_id);
        Ok(next_id)
    }

    fn remove_adj_edge(list: &mut Vec<AdjRecord>, edge_id: EdgeId) {
        if let Some(pos) = list.iter().position(|rec| rec.edge_id == edge_id) {
            list.swap_remove(pos);
        }
    }

    // --- Shared Internal `apply_*` Mutation Helpers (used by BOTH live writes and WAL replay) ---

    fn apply_created_node(&mut self, node: Node) {
        let id = node.id;
        for label in &node.labels {
            self.label_index.insert(label, id);
        }
        if !self.property_index.is_empty() {
            self.property_index
                .index_node(id, &node.labels, &node.properties);
        }
        if !self.range_index.is_empty() {
            self.range_index
                .index_node(id, &node.labels, &node.properties);
        }
        if !self.constraint_index.is_empty() {
            self.constraint_index
                .index_node(id, &node.labels, &node.properties);
        }
        self.nodes.push(Some(node));
        self.outgoing.push(Vec::new());
        self.incoming.push(Vec::new());
        self.live_nodes += 1;
    }

    fn apply_created_edge(&mut self, edge: Edge) -> Result<()> {
        let rel_type_id = self.intern_rel_type(&edge.rel_type)?;
        let edge_id = edge.id;
        let src = edge.src;
        let dst = edge.dst;

        let src_idx = Self::node_index(src).ok_or(GraphError::NodeNotFound(src))?;
        let dst_idx = Self::node_index(dst).ok_or(GraphError::NodeNotFound(dst))?;

        self.outgoing[src_idx].push(AdjRecord {
            edge_id,
            neighbor_id: dst,
            rel_type_id,
        });
        self.incoming[dst_idx].push(AdjRecord {
            edge_id,
            neighbor_id: src,
            rel_type_id,
        });

        self.edges.push(Some(edge));
        self.live_edges += 1;
        Ok(())
    }

    fn apply_set_node_property(&mut self, id: NodeId, key: String, value: PropertyValue) {
        if value.is_null() {
            self.apply_remove_node_property(id, &key);
            return;
        }
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) else {
            return;
        };
        let old_val = node.properties.insert(key.clone(), value);
        if !self.property_index.is_empty()
            || !self.range_index.is_empty()
            || !self.constraint_index.is_empty()
        {
            let new_val = node.properties.get(&key);
            if !self.property_index.is_empty() {
                self.property_index.on_property_changed(
                    id,
                    &node.labels,
                    &key,
                    old_val.as_ref(),
                    new_val,
                );
            }
            if !self.range_index.is_empty() {
                self.range_index.on_property_changed(
                    id,
                    &node.labels,
                    &key,
                    old_val.as_ref(),
                    new_val,
                );
            }
            if !self.constraint_index.is_empty() {
                self.constraint_index.on_property_changed(
                    id,
                    &node.labels,
                    &key,
                    old_val.as_ref(),
                    new_val,
                );
            }
        }
    }

    fn apply_set_node_properties(&mut self, id: NodeId, updates: Vec<(String, PropertyValue)>) {
        for (key, value) in updates {
            if value.is_null() {
                self.apply_remove_node_property(id, &key);
            } else {
                self.apply_set_node_property(id, key, value);
            }
        }
    }

    fn apply_remove_node_property(&mut self, id: NodeId, key: &str) {
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) else {
            return;
        };
        if let Some(old_val) = node.properties.remove(key) {
            if !self.property_index.is_empty() {
                self.property_index.on_property_changed(
                    id,
                    &node.labels,
                    key,
                    Some(&old_val),
                    None,
                );
            }
            if !self.range_index.is_empty() {
                self.range_index
                    .on_property_changed(id, &node.labels, key, Some(&old_val), None);
            }
            if !self.constraint_index.is_empty() {
                self.constraint_index.on_property_changed(
                    id,
                    &node.labels,
                    key,
                    Some(&old_val),
                    None,
                );
            }
        }
    }

    fn apply_add_node_label(&mut self, id: NodeId, label: String) {
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) else {
            return;
        };
        if node.has_label(&label) {
            return;
        }
        self.label_index.insert(&label, id);
        if !self.property_index.is_empty() {
            self.property_index
                .on_label_added(id, &label, &node.properties);
        }
        if !self.range_index.is_empty() {
            self.range_index
                .on_label_added(id, &label, &node.properties);
        }
        if !self.constraint_index.is_empty() {
            self.constraint_index
                .on_label_added(id, &label, &node.properties);
        }
        node.labels.push(label);
    }

    fn apply_remove_node_label(&mut self, id: NodeId, label: &str) {
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(idx).and_then(Option::as_mut) else {
            return;
        };
        let Some(pos) = node.labels.iter().position(|existing| existing == label) else {
            return;
        };
        node.labels.remove(pos);
        self.label_index.remove(label, id);
        if !self.property_index.is_empty() {
            self.property_index
                .on_label_removed(id, label, &node.properties);
        }
        if !self.range_index.is_empty() {
            self.range_index
                .on_label_removed(id, label, &node.properties);
        }
        if !self.constraint_index.is_empty() {
            self.constraint_index
                .on_label_removed(id, label, &node.properties);
        }
    }

    fn apply_set_edge_property(&mut self, id: EdgeId, key: String, value: PropertyValue) {
        if value.is_null() {
            self.apply_remove_edge_property(id, &key);
            return;
        }
        let Some(idx) = Self::edge_index(id) else {
            return;
        };
        if let Some(edge) = self.edges.get_mut(idx).and_then(Option::as_mut) {
            edge.properties.insert(key, value);
        }
    }

    fn apply_set_edge_properties(&mut self, id: EdgeId, updates: Vec<(String, PropertyValue)>) {
        let Some(idx) = Self::edge_index(id) else {
            return;
        };
        if let Some(edge) = self.edges.get_mut(idx).and_then(Option::as_mut) {
            for (key, value) in updates {
                if value.is_null() {
                    edge.properties.remove(&key);
                } else {
                    edge.properties.insert(key, value);
                }
            }
        }
    }

    fn apply_remove_edge_property(&mut self, id: EdgeId, key: &str) {
        let Some(idx) = Self::edge_index(id) else {
            return;
        };
        if let Some(edge) = self.edges.get_mut(idx).and_then(Option::as_mut) {
            edge.properties.remove(key);
        }
    }

    fn apply_delete_edge(&mut self, id: EdgeId) {
        let Some(idx) = Self::edge_index(id) else {
            return;
        };
        let Some(edge) = self.edges.get_mut(idx).and_then(Option::take) else {
            return;
        };
        if let Some(src_idx) = Self::node_index(edge.src) {
            if let Some(list) = self.outgoing.get_mut(src_idx) {
                Self::remove_adj_edge(list, id);
            }
        }
        if let Some(dst_idx) = Self::node_index(edge.dst) {
            if let Some(list) = self.incoming.get_mut(dst_idx) {
                Self::remove_adj_edge(list, id);
            }
        }
        self.live_edges -= 1;
    }

    fn apply_delete_node(&mut self, id: NodeId) {
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        let Some(node) = self.nodes.get_mut(idx).and_then(Option::take) else {
            return;
        };
        for label in &node.labels {
            self.label_index.remove(label, id);
        }
        if !self.property_index.is_empty() {
            self.property_index
                .deindex_node(id, &node.labels, &node.properties);
        }
        if !self.range_index.is_empty() {
            self.range_index
                .deindex_node(id, &node.labels, &node.properties);
        }
        if !self.constraint_index.is_empty() {
            self.constraint_index
                .deindex_node(id, &node.labels, &node.properties);
        }
        self.live_nodes -= 1;
    }

    fn apply_detach_delete_node(&mut self, id: NodeId) {
        let Some(idx) = Self::node_index(id) else {
            return;
        };
        if self.nodes.get(idx).and_then(Option::as_ref).is_none() {
            return;
        }

        // Detach outgoing edges (including self-loops) and clean up opposite endpoints.
        let out_records = std::mem::take(&mut self.outgoing[idx]);
        let in_records = std::mem::take(&mut self.incoming[idx]);

        for rec in out_records {
            if rec.neighbor_id != id {
                if let Some(dst_idx) = Self::node_index(rec.neighbor_id) {
                    if let Some(dst_in) = self.incoming.get_mut(dst_idx) {
                        Self::remove_adj_edge(dst_in, rec.edge_id);
                    }
                }
            }
            if let Some(e_idx) = Self::edge_index(rec.edge_id) {
                if self.edges.get_mut(e_idx).and_then(Option::take).is_some() {
                    self.live_edges -= 1;
                }
            }
        }

        // Detach incoming edges from distinct neighbors (self-loops were already removed above).
        for rec in in_records {
            if rec.neighbor_id == id {
                continue;
            }
            if let Some(src_idx) = Self::node_index(rec.neighbor_id) {
                if let Some(src_out) = self.outgoing.get_mut(src_idx) {
                    Self::remove_adj_edge(src_out, rec.edge_id);
                }
            }
            if let Some(e_idx) = Self::edge_index(rec.edge_id) {
                if self.edges.get_mut(e_idx).and_then(Option::take).is_some() {
                    self.live_edges -= 1;
                }
            }
        }

        self.apply_delete_node(id);
    }

    fn apply_create_property_index(&mut self, label: String, key: String) -> bool {
        if !self
            .property_index
            .register_index(label.clone(), key.clone())
        {
            return false;
        }
        for &node_id in self.label_index.nodes_slice(&label) {
            if let Some(node) = Self::node_index(node_id)
                .and_then(|idx| self.nodes.get(idx))
                .and_then(Option::as_ref)
            {
                if let Some(val) = node.property(&key) {
                    self.property_index
                        .insert_single(&label, &key, val, node_id);
                }
            }
        }
        self.schema_version = self.schema_version.wrapping_add(1);
        true
    }

    fn apply_drop_property_index(&mut self, label: &str, key: &str) -> bool {
        let dropped = self.property_index.drop_index(label, key);
        self.named_indexes
            .retain(|_, (r, l, k)| *r || l != label || k != key);
        if dropped {
            self.schema_version = self.schema_version.wrapping_add(1);
        }
        dropped
    }

    fn apply_create_range_index(&mut self, label: String, key: String) -> bool {
        if !self.range_index.register_index(label.clone(), key.clone()) {
            return false;
        }
        for &node_id in self.label_index.nodes_slice(&label) {
            if let Some(node) = Self::node_index(node_id)
                .and_then(|idx| self.nodes.get(idx))
                .and_then(Option::as_ref)
            {
                if let Some(val) = node.property(&key) {
                    self.range_index.insert_single(&label, &key, val, node_id);
                }
            }
        }
        self.schema_version = self.schema_version.wrapping_add(1);
        true
    }

    fn apply_drop_range_index(&mut self, label: &str, key: &str) -> bool {
        let dropped = self.range_index.drop_index(label, key);
        self.named_indexes
            .retain(|_, (r, l, k)| !*r || l != label || k != key);
        if dropped {
            self.schema_version = self.schema_version.wrapping_add(1);
        }
        dropped
    }

    fn apply_create_named_index(
        &mut self,
        name: String,
        is_range: bool,
        label: String,
        key: String,
    ) {
        self.named_indexes
            .insert(name, (is_range, label.clone(), key.clone()));
        let added = if is_range {
            self.apply_create_range_index(label, key)
        } else {
            self.apply_create_property_index(label, key)
        };
        if !added {
            self.schema_version = self.schema_version.wrapping_add(1);
        }
    }

    fn apply_drop_named_index(&mut self, name: &str) -> bool {
        let Some((is_range, label, key)) = self.named_indexes.remove(name) else {
            return false;
        };
        let dropped = if is_range {
            self.apply_drop_range_index(&label, &key)
        } else {
            self.apply_drop_property_index(&label, &key)
        };
        if !dropped {
            self.schema_version = self.schema_version.wrapping_add(1);
        }
        true
    }

    fn apply_create_unique_constraint(&mut self, label: String, key: String) -> bool {
        if !self
            .constraint_index
            .register_index(label.clone(), key.clone())
        {
            return false;
        }
        for &node_id in self.label_index.nodes_slice(&label) {
            if let Some(node) = Self::node_index(node_id)
                .and_then(|idx| self.nodes.get(idx))
                .and_then(Option::as_ref)
            {
                if let Some(val) = node.property(&key) {
                    self.constraint_index
                        .insert_single(&label, &key, val, node_id);
                }
            }
        }
        self.schema_version = self.schema_version.wrapping_add(1);
        true
    }

    fn apply_drop_unique_constraint(&mut self, label: &str, key: &str) -> bool {
        let dropped = self.constraint_index.drop_index(label, key);
        if dropped {
            self.schema_version = self.schema_version.wrapping_add(1);
        }
        dropped
    }

    // --- Range & Uniqueness Constraint Validation Helpers ---

    fn property_in_range(
        prop: &PropertyValue,
        lower: Bound<&PropertyValue>,
        upper: Bound<&PropertyValue>,
    ) -> bool {
        let lower_ok = match lower {
            Bound::Unbounded => true,
            Bound::Included(v) => matches!(
                prop.partial_cmp_cypher(v),
                Some(Ordering::Greater | Ordering::Equal)
            ),
            Bound::Excluded(v) => matches!(prop.partial_cmp_cypher(v), Some(Ordering::Greater)),
        };
        if !lower_ok {
            return false;
        }
        match upper {
            Bound::Unbounded => true,
            Bound::Included(v) => matches!(
                prop.partial_cmp_cypher(v),
                Some(Ordering::Less | Ordering::Equal)
            ),
            Bound::Excluded(v) => matches!(prop.partial_cmp_cypher(v), Some(Ordering::Less)),
        }
    }

    fn check_unique_bucket_conflict(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        buckets: &FastHashMap<IndexKey, NodeIdSet>,
        exclude_node: Option<NodeId>,
    ) -> Result<()> {
        let Some(idx_key) = IndexKey::from_property_value(value) else {
            return Ok(());
        };
        let Some(existing_ids) = buckets.get(&idx_key) else {
            return Ok(());
        };
        let is_exact = idx_key.is_exact_bucket();
        for &existing_id in existing_ids.as_slice() {
            if exclude_node == Some(existing_id) {
                continue;
            }
            if is_exact {
                return Err(GraphError::ConstraintViolation {
                    label: label.to_owned(),
                    property: key.to_owned(),
                    value: value.to_string(),
                });
            }
            if let Some(existing_node) = self.get_node_internal(existing_id) {
                if let Some(existing_prop) = existing_node.property(key) {
                    if existing_prop.eq_cypher(value) == Some(true) {
                        return Err(GraphError::ConstraintViolation {
                            label: label.to_owned(),
                            property: key.to_owned(),
                            value: value.to_string(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_existing_unique_constraint(&self, label: &str, key: &str) -> Result<()> {
        let mut seen: HashMap<IndexKey, Vec<&PropertyValue>> = HashMap::new();
        for &node_id in self.label_index.nodes_slice(label) {
            let Some(node) = self.get_node_internal(node_id) else {
                continue;
            };
            let Some(val) = node.property(key) else {
                continue;
            };
            let Some(idx_key) = IndexKey::from_property_value(val) else {
                continue;
            };
            let is_exact = idx_key.is_exact_bucket();
            let bucket = seen.entry(idx_key).or_default();
            let collides = if is_exact {
                !bucket.is_empty()
            } else {
                bucket
                    .iter()
                    .any(|existing| existing.eq_cypher(val) == Some(true))
            };
            if collides {
                return Err(GraphError::ConstraintViolation {
                    label: label.to_owned(),
                    property: key.to_owned(),
                    value: val.to_string(),
                });
            }
            bucket.push(val);
        }
        Ok(())
    }

    fn validate_create_node_constraints(
        &self,
        labels: &[String],
        properties: &PropertyMap,
    ) -> Result<()> {
        if labels.is_empty() || properties.is_empty() {
            return Ok(());
        }
        for label in labels {
            let Some(constrained_keys) = self.constraint_index.keys_for_label(label) else {
                continue;
            };
            for (key, buckets) in constrained_keys {
                if let Some(val) = properties.get(key.as_str()) {
                    self.check_unique_bucket_conflict(label, key, val, buckets, None)?;
                }
            }
        }
        Ok(())
    }

    fn validate_create_nodes_batch_constraints(&self, prepared: &[Node]) -> Result<()> {
        let mut batch_seen: HashMap<(&str, &str), HashMap<IndexKey, Vec<&PropertyValue>>> =
            HashMap::new();
        for node in prepared {
            if node.labels.is_empty() || node.properties.is_empty() {
                continue;
            }
            for label in &node.labels {
                let Some(constrained_keys) = self.constraint_index.keys_for_label(label) else {
                    continue;
                };
                for (key, buckets) in constrained_keys {
                    let Some(val) = node.properties.get(key.as_str()) else {
                        continue;
                    };
                    self.check_unique_bucket_conflict(label, key, val, buckets, None)?;
                    let Some(idx_key) = IndexKey::from_property_value(val) else {
                        continue;
                    };
                    let is_exact = idx_key.is_exact_bucket();
                    let seen_buckets = batch_seen
                        .entry((label.as_str(), key.as_str()))
                        .or_default();
                    let bucket = seen_buckets.entry(idx_key).or_default();
                    let collides = if is_exact {
                        !bucket.is_empty()
                    } else {
                        bucket
                            .iter()
                            .any(|existing| existing.eq_cypher(val) == Some(true))
                    };
                    if collides {
                        return Err(GraphError::ConstraintViolation {
                            label: label.clone(),
                            property: key.clone(),
                            value: val.to_string(),
                        });
                    }
                    bucket.push(val);
                }
            }
        }
        Ok(())
    }

    fn validate_set_node_property_constraints(
        &self,
        id: NodeId,
        labels: &[String],
        key: &str,
        value: &PropertyValue,
    ) -> Result<()> {
        if labels.is_empty() {
            return Ok(());
        }
        for label in labels {
            if let Some(buckets) = self.constraint_index.buckets_for(label, key) {
                self.check_unique_bucket_conflict(label, key, value, buckets, Some(id))?;
            }
        }
        Ok(())
    }

    fn validate_set_node_properties_constraints(
        &self,
        id: NodeId,
        labels: &[String],
        updates: &[(String, PropertyValue)],
    ) -> Result<()> {
        if labels.is_empty() || updates.is_empty() {
            return Ok(());
        }
        let any_constrained = labels
            .iter()
            .any(|label| self.constraint_index.keys_for_label(label).is_some());
        if !any_constrained {
            return Ok(());
        }
        let mut final_values: HashMap<&str, &PropertyValue> = HashMap::with_capacity(updates.len());
        for (key, value) in updates {
            final_values.insert(key.as_str(), value);
        }
        for label in labels {
            let Some(constrained_keys) = self.constraint_index.keys_for_label(label) else {
                continue;
            };
            for (key, buckets) in constrained_keys {
                if let Some(&val) = final_values.get(key.as_str()) {
                    if !val.is_null() {
                        self.check_unique_bucket_conflict(label, key, val, buckets, Some(id))?;
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_add_node_label_constraints(
        &self,
        id: NodeId,
        label: &str,
        properties: &PropertyMap,
    ) -> Result<()> {
        if properties.is_empty() {
            return Ok(());
        }
        let Some(constrained_keys) = self.constraint_index.keys_for_label(label) else {
            return Ok(());
        };
        for (key, buckets) in constrained_keys {
            if let Some(val) = properties.get(key.as_str()) {
                self.check_unique_bucket_conflict(label, key, val, buckets, Some(id))?;
            }
        }
        Ok(())
    }

    // --- WAL Replay ---

    fn replay_record(&mut self, record: WalRecord, offset: u64) -> Result<()> {
        let corrupt = |reason: String| GraphError::WalCorruption { offset, reason };

        match record {
            WalRecord::CreateNode {
                id,
                labels,
                properties,
            } => {
                let expected = self.next_node_id();
                if id != expected {
                    return Err(corrupt(format!(
                        "CreateNode ID mismatch: expected {expected}, found {id}"
                    )));
                }
                let node = Node::new(id, labels, properties);
                if !self.constraint_index.is_empty() {
                    if let Err(err) =
                        self.validate_create_node_constraints(&node.labels, &node.properties)
                    {
                        return Err(corrupt(format!(
                            "CreateNode constraint replay failed: {err}"
                        )));
                    }
                }
                self.apply_created_node(node);
            }
            WalRecord::CreateNodesBatch { nodes } => {
                self.nodes.reserve(nodes.len());
                self.outgoing.reserve(nodes.len());
                self.incoming.reserve(nodes.len());
                if self.constraint_index.is_empty() {
                    for (id, labels, properties) in nodes {
                        let expected = self.next_node_id();
                        if id != expected {
                            return Err(corrupt(format!(
                                "CreateNodesBatch ID mismatch: expected {expected}, found {id}"
                            )));
                        }
                        self.apply_created_node(Node::new(id, labels, properties));
                    }
                } else {
                    let mut prepared = Vec::with_capacity(nodes.len());
                    let start = self.nodes.len() as u64;
                    for (offset, (id, labels, properties)) in nodes.into_iter().enumerate() {
                        let expected = NodeId::new(start + offset as u64);
                        if id != expected {
                            return Err(corrupt(format!(
                                "CreateNodesBatch ID mismatch: expected {expected}, found {id}"
                            )));
                        }
                        prepared.push(Node::new(id, labels, properties));
                    }
                    if let Err(err) = self.validate_create_nodes_batch_constraints(&prepared) {
                        return Err(corrupt(format!(
                            "CreateNodesBatch constraint replay failed: {err}"
                        )));
                    }
                    for node in prepared {
                        self.apply_created_node(node);
                    }
                }
            }
            WalRecord::CreateEdge {
                id,
                src,
                dst,
                rel_type,
                properties,
            } => {
                let expected = self.next_edge_id();
                if id != expected {
                    return Err(corrupt(format!(
                        "CreateEdge ID mismatch: expected {expected}, found {id}"
                    )));
                }
                if self.get_node_internal(src).is_none() || self.get_node_internal(dst).is_none() {
                    return Err(corrupt(format!(
                        "CreateEdge {id} references missing endpoint ({src} -> {dst})"
                    )));
                }
                self.apply_created_edge(Edge::new(id, src, dst, rel_type, properties))?;
            }
            WalRecord::CreateEdgesBatch { edges } => {
                self.edges.reserve(edges.len());
                for (id, src, dst, rel_type, properties) in edges {
                    let expected = self.next_edge_id();
                    if id != expected {
                        return Err(corrupt(format!(
                            "CreateEdgesBatch ID mismatch: expected {expected}, found {id}"
                        )));
                    }
                    if self.get_node_internal(src).is_none()
                        || self.get_node_internal(dst).is_none()
                    {
                        return Err(corrupt(format!(
                            "CreateEdgesBatch {id} references missing endpoint ({src} -> {dst})"
                        )));
                    }
                    self.apply_created_edge(Edge::new(id, src, dst, rel_type, properties))?;
                }
            }
            WalRecord::SetNodeProperty { id, key, value } => {
                let Some(node) = self.get_node_internal(id) else {
                    return Err(corrupt(format!("SetNodeProperty on missing {id}")));
                };
                if !value.is_null() && !self.constraint_index.is_empty() {
                    if let Err(err) =
                        self.validate_set_node_property_constraints(id, &node.labels, &key, &value)
                    {
                        return Err(corrupt(format!(
                            "SetNodeProperty constraint replay failed: {err}"
                        )));
                    }
                }
                self.apply_set_node_property(id, key, value);
            }
            WalRecord::SetNodeProperties { id, updates } => {
                let Some(node) = self.get_node_internal(id) else {
                    return Err(corrupt(format!("SetNodeProperties on missing {id}")));
                };
                if !self.constraint_index.is_empty() {
                    if let Err(err) =
                        self.validate_set_node_properties_constraints(id, &node.labels, &updates)
                    {
                        return Err(corrupt(format!(
                            "SetNodeProperties constraint replay failed: {err}"
                        )));
                    }
                }
                self.apply_set_node_properties(id, updates);
            }
            WalRecord::RemoveNodeProperty { id, key } => {
                if self.get_node_internal(id).is_none() {
                    return Err(corrupt(format!("RemoveNodeProperty on missing {id}")));
                }
                self.apply_remove_node_property(id, &key);
            }
            WalRecord::AddNodeLabel { id, label } => {
                let Some(node) = self.get_node_internal(id) else {
                    return Err(corrupt(format!("AddNodeLabel on missing {id}")));
                };
                if !node.has_label(&label) && !self.constraint_index.is_empty() {
                    if let Err(err) =
                        self.validate_add_node_label_constraints(id, &label, &node.properties)
                    {
                        return Err(corrupt(format!(
                            "AddNodeLabel constraint replay failed: {err}"
                        )));
                    }
                }
                self.apply_add_node_label(id, label);
            }
            WalRecord::RemoveNodeLabel { id, label } => {
                if self.get_node_internal(id).is_none() {
                    return Err(corrupt(format!("RemoveNodeLabel on missing {id}")));
                }
                self.apply_remove_node_label(id, &label);
            }
            WalRecord::SetEdgeProperty { id, key, value } => {
                if self.get_edge_internal(id).is_none() {
                    return Err(corrupt(format!("SetEdgeProperty on missing {id}")));
                }
                self.apply_set_edge_property(id, key, value);
            }
            WalRecord::SetEdgeProperties { id, updates } => {
                if self.get_edge_internal(id).is_none() {
                    return Err(corrupt(format!("SetEdgeProperties on missing {id}")));
                }
                self.apply_set_edge_properties(id, updates);
            }
            WalRecord::RemoveEdgeProperty { id, key } => {
                if self.get_edge_internal(id).is_none() {
                    return Err(corrupt(format!("RemoveEdgeProperty on missing {id}")));
                }
                self.apply_remove_edge_property(id, &key);
            }
            WalRecord::DeleteEdge { id } => {
                if self.get_edge_internal(id).is_none() {
                    return Err(corrupt(format!("DeleteEdge on missing {id}")));
                }
                self.apply_delete_edge(id);
            }
            WalRecord::DeleteNode { id } => {
                let Some(idx) = Self::node_index(id) else {
                    return Err(corrupt(format!("DeleteNode on invalid {id}")));
                };
                if self.get_node_internal(id).is_none() {
                    return Err(corrupt(format!("DeleteNode on missing {id}")));
                }
                if !self.outgoing[idx].is_empty() || !self.incoming[idx].is_empty() {
                    return Err(corrupt(format!("DeleteNode on {id} with incident edges")));
                }
                self.apply_delete_node(id);
            }
            WalRecord::DetachDeleteNode { id } => {
                if self.get_node_internal(id).is_none() {
                    return Err(corrupt(format!("DetachDeleteNode on missing {id}")));
                }
                self.apply_detach_delete_node(id);
            }
            WalRecord::CreatePropertyIndex { label, key } => {
                self.apply_create_property_index(label, key);
            }
            WalRecord::DropPropertyIndex { label, key } => {
                self.apply_drop_property_index(&label, &key);
            }
            WalRecord::AdvanceNextIds {
                next_node_id,
                next_edge_id,
            } => {
                let current_nodes = self.nodes.len() as u64;
                let current_edges = self.edges.len() as u64;
                if next_node_id < current_nodes {
                    return Err(corrupt(format!(
                        "AdvanceNextIds node ID regression: current {current_nodes}, found {next_node_id}"
                    )));
                }
                if next_edge_id < current_edges {
                    return Err(corrupt(format!(
                        "AdvanceNextIds edge ID regression: current {current_edges}, found {next_edge_id}"
                    )));
                }
                let target_nodes = usize::try_from(next_node_id).map_err(|_| {
                    corrupt(format!(
                        "AdvanceNextIds node ID {next_node_id} overflows usize"
                    ))
                })?;
                let target_edges = usize::try_from(next_edge_id).map_err(|_| {
                    corrupt(format!(
                        "AdvanceNextIds edge ID {next_edge_id} overflows usize"
                    ))
                })?;

                let add_nodes = target_nodes - self.nodes.len();
                if add_nodes > 0 {
                    self.nodes.try_reserve(add_nodes).map_err(|err| {
                        corrupt(format!("AdvanceNextIds node allocation failed: {err}"))
                    })?;
                    self.outgoing.try_reserve(add_nodes).map_err(|err| {
                        corrupt(format!("AdvanceNextIds outgoing allocation failed: {err}"))
                    })?;
                    self.incoming.try_reserve(add_nodes).map_err(|err| {
                        corrupt(format!("AdvanceNextIds incoming allocation failed: {err}"))
                    })?;
                    self.nodes.resize_with(target_nodes, || None);
                    self.outgoing.resize_with(target_nodes, Vec::new);
                    self.incoming.resize_with(target_nodes, Vec::new);
                }

                let add_edges = target_edges - self.edges.len();
                if add_edges > 0 {
                    self.edges.try_reserve(add_edges).map_err(|err| {
                        corrupt(format!("AdvanceNextIds edge allocation failed: {err}"))
                    })?;
                    self.edges.resize_with(target_edges, || None);
                }
            }
            WalRecord::CreateRangeIndex { label, key } => {
                self.apply_create_range_index(label, key);
            }
            WalRecord::DropRangeIndex { label, key } => {
                self.apply_drop_range_index(&label, &key);
            }
            WalRecord::CreateUniqueConstraint { label, key } => {
                if !self.constraint_index.has_index(&label, &key) {
                    if let Err(err) = self.validate_existing_unique_constraint(&label, &key) {
                        return Err(corrupt(format!(
                            "CreateUniqueConstraint replay failed: {err}"
                        )));
                    }
                    self.apply_create_unique_constraint(label, key);
                }
            }
            WalRecord::DropUniqueConstraint { label, key } => {
                self.apply_drop_unique_constraint(&label, &key);
            }
            WalRecord::CreateNamedPropertyIndex { name, label, key } => {
                self.apply_create_named_index(name, false, label, key);
            }
            WalRecord::CreateNamedRangeIndex { name, label, key } => {
                self.apply_create_named_index(name, true, label, key);
            }
            WalRecord::DropNamedIndex { name } => {
                self.apply_drop_named_index(&name);
            }
        }
        Ok(())
    }
}

impl GraphStore for InMemoryGraphStore {
    #[inline]
    fn get_node(&self, id: NodeId) -> Option<&Node> {
        self.get_node_internal(id)
    }

    #[inline]
    fn get_edge(&self, id: EdgeId) -> Option<&Edge> {
        self.get_edge_internal(id)
    }

    #[inline]
    fn node_count(&self) -> usize {
        self.live_nodes
    }

    #[inline]
    fn edge_count(&self) -> usize {
        self.live_edges
    }

    #[inline]
    fn label_count(&self, label: &str) -> usize {
        self.label_index.count(label)
    }

    fn degree(&self, node: NodeId, direction: Direction) -> usize {
        let Some(idx) = Self::node_index(node) else {
            return 0;
        };
        if self.nodes.get(idx).and_then(Option::as_ref).is_none() {
            return 0;
        }
        match direction {
            Direction::Outgoing => self.outgoing[idx].len(),
            Direction::Incoming => self.incoming[idx].len(),
            Direction::Both => {
                let out_len = self.outgoing[idx].len();
                let in_non_self = self.incoming[idx]
                    .iter()
                    .filter(|rec| rec.neighbor_id != node)
                    .count();
                out_len + in_non_self
            }
        }
    }

    fn all_node_ids(&self) -> Vec<NodeId> {
        let mut ids = Vec::with_capacity(self.live_nodes);
        for node in self.nodes.iter().flatten() {
            ids.push(node.id);
        }
        ids
    }

    fn all_edge_ids(&self) -> Vec<EdgeId> {
        let mut ids = Vec::with_capacity(self.live_edges);
        for edge in self.edges.iter().flatten() {
            ids.push(edge.id);
        }
        ids
    }

    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        self.label_index.nodes_slice(label).to_vec()
    }

    fn neighbors(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
    ) -> Vec<AdjEntry> {
        let capacity = if rel_type.is_none() {
            self.degree(node, direction)
        } else {
            0
        };
        let mut result = Vec::with_capacity(capacity);
        self.for_each_neighbor(node, direction, rel_type, &mut |entry| {
            result.push(entry);
            ControlFlow::Continue(())
        });
        result
    }

    fn for_each_node_id(&self, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        for node in self.nodes.iter().flatten() {
            if f(node.id).is_break() {
                break;
            }
        }
    }

    fn for_each_node_with_label(&self, label: &str, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        for &id in self.label_index.nodes_slice(label) {
            if f(id).is_break() {
                break;
            }
        }
    }

    fn for_each_neighbor(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
        f: &mut dyn FnMut(AdjEntry) -> ControlFlow<()>,
    ) {
        let Some(idx) = Self::node_index(node) else {
            return;
        };
        if self.nodes.get(idx).and_then(Option::as_ref).is_none() {
            return;
        }
        let target_rel_id = match rel_type {
            Some(rt) => match self.rel_type_ids.get(rt) {
                Some(&id) => Some(id),
                None => return,
            },
            None => None,
        };

        let matches_type = |rec: &AdjRecord| match target_rel_id {
            None => true,
            Some(target) => rec.rel_type_id == target,
        };

        match direction {
            Direction::Outgoing => {
                for rec in &self.outgoing[idx] {
                    if matches_type(rec)
                        && f(AdjEntry::new(
                            rec.edge_id,
                            rec.neighbor_id,
                            Direction::Outgoing,
                        ))
                        .is_break()
                    {
                        break;
                    }
                }
            }
            Direction::Incoming => {
                for rec in &self.incoming[idx] {
                    if matches_type(rec)
                        && f(AdjEntry::new(
                            rec.edge_id,
                            rec.neighbor_id,
                            Direction::Incoming,
                        ))
                        .is_break()
                    {
                        break;
                    }
                }
            }
            Direction::Both => {
                for rec in &self.outgoing[idx] {
                    if matches_type(rec)
                        && f(AdjEntry::new(
                            rec.edge_id,
                            rec.neighbor_id,
                            Direction::Outgoing,
                        ))
                        .is_break()
                    {
                        return;
                    }
                }
                for rec in &self.incoming[idx] {
                    // Self-loops are already emitted in the outgoing pass.
                    if rec.neighbor_id == node {
                        continue;
                    }
                    if matches_type(rec)
                        && f(AdjEntry::new(
                            rec.edge_id,
                            rec.neighbor_id,
                            Direction::Incoming,
                        ))
                        .is_break()
                    {
                        break;
                    }
                }
            }
        }
    }

    #[inline]
    fn has_property_index(&self, label: &str, key: &str) -> bool {
        self.property_index.has_index(label, key)
    }

    fn create_property_index(&mut self, label: &str, key: &str) -> Result<()> {
        self.create_property_index_persisted(label, key)
    }

    fn drop_property_index(&mut self, label: &str, key: &str) -> Result<bool> {
        self.drop_property_index_persisted(label, key)
    }

    fn list_labels(&self) -> Vec<(String, usize)> {
        self.label_index.list_counts()
    }

    fn list_property_indexes(&self) -> Vec<(String, String)> {
        self.property_index.list_indexes()
    }

    fn create_named_property_index(&mut self, name: &str, label: &str, key: &str) -> Result<()> {
        self.create_named_property_index_persisted(name, label, key)
    }

    fn create_named_range_index(&mut self, name: &str, label: &str, key: &str) -> Result<()> {
        self.create_named_range_index_persisted(name, label, key)
    }

    fn drop_index_by_name(&mut self, name: &str) -> Result<bool> {
        self.drop_index_by_name_persisted(name)
    }

    #[inline]
    fn has_named_index(&self, name: &str) -> bool {
        self.named_indexes.contains_key(name)
    }

    fn list_named_indexes(&self) -> Vec<(String, String, String, String)> {
        self.named_indexes
            .iter()
            .map(|(name, (is_range, label, key))| {
                let kind = if *is_range { "RANGE" } else { "EXACT" };
                (name.clone(), kind.to_owned(), label.clone(), key.clone())
            })
            .collect()
    }

    #[inline]
    fn has_range_index(&self, label: &str, key: &str) -> bool {
        self.range_index.has_index(label, key)
    }

    fn create_range_index(&mut self, label: &str, key: &str) -> Result<()> {
        self.create_range_index_persisted(label, key)
    }

    fn drop_range_index(&mut self, label: &str, key: &str) -> Result<bool> {
        self.drop_range_index_persisted(label, key)
    }

    fn list_range_indexes(&self) -> Vec<(String, String)> {
        self.range_index.list_indexes()
    }

    fn for_each_node_by_property_range(
        &self,
        label: &str,
        key: &str,
        lower: Bound<&PropertyValue>,
        upper: Bound<&PropertyValue>,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        if let Some(domain) = self.range_index.get_domain(label, key) {
            let handled = domain.for_each_in_range(lower, upper, |candidates, needs_verify| {
                if !needs_verify {
                    for &id in candidates {
                        if f(id).is_break() {
                            return ControlFlow::Break(());
                        }
                    }
                } else {
                    for &id in candidates {
                        if let Some(node) = self.get_node_internal(id) {
                            if let Some(prop) = node.property(key) {
                                if Self::property_in_range(prop, lower, upper) && f(id).is_break() {
                                    return ControlFlow::Break(());
                                }
                            }
                        }
                    }
                }
                ControlFlow::Continue(())
            });
            if handled {
                return;
            }
        }

        // Fallback to zero-allocation label scan when no range index is registered
        // (or when both bounds are Unbounded).
        for &id in self.label_index.nodes_slice(label) {
            if let Some(node) = self.get_node_internal(id) {
                if let Some(prop) = node.property(key) {
                    if !prop.is_null()
                        && Self::property_in_range(prop, lower, upper)
                        && f(id).is_break()
                    {
                        break;
                    }
                }
            }
        }
    }

    #[inline]
    fn has_unique_constraint(&self, label: &str, key: &str) -> bool {
        self.constraint_index.has_index(label, key)
    }

    fn create_unique_constraint(&mut self, label: &str, key: &str) -> Result<()> {
        self.create_unique_constraint_persisted(label, key)
    }

    fn drop_unique_constraint(&mut self, label: &str, key: &str) -> Result<bool> {
        self.drop_unique_constraint_persisted(label, key)
    }

    fn list_unique_constraints(&self) -> Vec<(String, String)> {
        self.constraint_index.list_indexes()
    }

    fn for_each_node_by_property(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        if value.is_null() {
            return;
        }
        let indexed = self.property_index.lookup(label, key, value).or_else(|| {
            if self.constraint_index.is_empty() {
                None
            } else {
                self.constraint_index.lookup(label, key, value)
            }
        });
        if let Some((candidates, needs_verify)) = indexed {
            if !needs_verify {
                for &id in candidates {
                    if f(id).is_break() {
                        break;
                    }
                }
            } else {
                for &id in candidates {
                    if let Some(node) = self.get_node_internal(id) {
                        if let Some(prop) = node.property(key) {
                            if prop.eq_cypher(value) == Some(true) && f(id).is_break() {
                                break;
                            }
                        }
                    }
                }
            }
            return;
        }

        // Fallback to zero-allocation label scan when no secondary index is registered.
        for &id in self.label_index.nodes_slice(label) {
            if let Some(node) = self.get_node_internal(id) {
                if let Some(prop) = node.property(key) {
                    if prop.eq_cypher(value) == Some(true) && f(id).is_break() {
                        break;
                    }
                }
            }
        }
    }

    fn create_node(&mut self, labels: Vec<String>, properties: PropertyMap) -> Result<NodeId> {
        let id = self.next_node_id();
        let node = Node::new(id, labels, properties);
        if !self.constraint_index.is_empty() {
            self.validate_create_node_constraints(&node.labels, &node.properties)?;
        }
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::UndoCreateNode(id));
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::CreateNode {
                    id,
                    labels: node.labels.clone(),
                    properties: node.properties.clone(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_node(&node)?;
        }
        self.apply_created_node(node);
        Ok(id)
    }

    fn create_nodes_batch(
        &mut self,
        nodes: Vec<(Vec<String>, PropertyMap)>,
    ) -> Result<Vec<NodeId>> {
        if nodes.is_empty() {
            return Ok(Vec::new());
        }
        let start_id = self.nodes.len() as u64;
        let mut prepared = Vec::with_capacity(nodes.len());
        let mut ids = Vec::with_capacity(nodes.len());

        for (offset, (labels, props)) in nodes.into_iter().enumerate() {
            let id = NodeId::new(start_id + offset as u64);
            ids.push(id);
            prepared.push(Node::new(id, labels, props));
        }

        if !self.constraint_index.is_empty() {
            self.validate_create_nodes_batch_constraints(&prepared)?;
        }

        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.reserve(prepared.len());
            for node in &prepared {
                tx.undo.push(UndoOp::UndoCreateNode(node.id));
            }
            if self.wal.is_some() {
                let wal_nodes = prepared
                    .iter()
                    .map(|n| (n.id, n.labels.clone(), n.properties.clone()))
                    .collect();
                tx.pending_wal
                    .push(WalRecord::CreateNodesBatch { nodes: wal_nodes });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_nodes_batch(&prepared)?;
        }

        self.label_index.insert_nodes_batch(&prepared);
        if !self.property_index.is_empty() {
            self.property_index.index_nodes_batch(&prepared);
        }
        if !self.range_index.is_empty() {
            self.range_index.index_nodes_batch(&prepared);
        }
        if !self.constraint_index.is_empty() {
            self.constraint_index.index_nodes_batch(&prepared);
        }

        self.nodes.reserve(prepared.len());
        self.outgoing
            .resize_with(self.outgoing.len() + prepared.len(), Vec::new);
        self.incoming
            .resize_with(self.incoming.len() + prepared.len(), Vec::new);
        self.live_nodes += prepared.len();

        for node in prepared {
            self.nodes.push(Some(node));
        }

        Ok(ids)
    }

    fn create_edge(
        &mut self,
        src: NodeId,
        dst: NodeId,
        rel_type: String,
        properties: PropertyMap,
    ) -> Result<EdgeId> {
        if self.get_node_internal(src).is_none() {
            return Err(GraphError::NodeNotFound(src));
        }
        if self.get_node_internal(dst).is_none() {
            return Err(GraphError::NodeNotFound(dst));
        }

        let id = self.next_edge_id();
        let edge = Edge::new(id, src, dst, rel_type, properties);
        if self.active_tx.is_some() {
            let _ = self.intern_rel_type(&edge.rel_type)?;
            if let Some(tx) = self.active_tx.as_mut() {
                tx.undo.push(UndoOp::UndoCreateEdge(id));
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::CreateEdge {
                        id,
                        src,
                        dst,
                        rel_type: edge.rel_type.clone(),
                        properties: edge.properties.clone(),
                    });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_edge(&edge)?;
        }
        self.apply_created_edge(edge)?;
        Ok(id)
    }

    fn create_edges_batch(
        &mut self,
        edges: Vec<(NodeId, NodeId, String, PropertyMap)>,
    ) -> Result<Vec<EdgeId>> {
        if edges.is_empty() {
            return Ok(Vec::new());
        }

        // Validate every endpoint before mutating WAL or memory so the batch is atomic.
        for (src, dst, _, _) in &edges {
            if self.get_node_internal(*src).is_none() {
                return Err(GraphError::NodeNotFound(*src));
            }
            if self.get_node_internal(*dst).is_none() {
                return Err(GraphError::NodeNotFound(*dst));
            }
        }

        let start_id = self.edges.len() as u64;
        let mut prepared = Vec::with_capacity(edges.len());
        let mut ids = Vec::with_capacity(edges.len());

        for (offset, (src, dst, rel_type, props)) in edges.into_iter().enumerate() {
            let id = EdgeId::new(start_id + offset as u64);
            ids.push(id);
            prepared.push(Edge::new(id, src, dst, rel_type, props));
        }

        if self.active_tx.is_some() {
            for edge in &prepared {
                let _ = self.intern_rel_type(&edge.rel_type)?;
            }
            if let Some(tx) = self.active_tx.as_mut() {
                tx.undo.reserve(prepared.len());
                for edge in &prepared {
                    tx.undo.push(UndoOp::UndoCreateEdge(edge.id));
                }
                if self.wal.is_some() {
                    let wal_edges = prepared
                        .iter()
                        .map(|e| (e.id, e.src, e.dst, e.rel_type.clone(), e.properties.clone()))
                        .collect();
                    tx.pending_wal
                        .push(WalRecord::CreateEdgesBatch { edges: wal_edges });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_create_edges_batch(&prepared)?;
        }

        self.edges.reserve(prepared.len());
        let uniform_rel_type_id =
            if let Some(first_rt) = prepared.first().map(|e| e.rel_type.as_str()) {
                if prepared.iter().all(|e| e.rel_type == first_rt) {
                    Some(self.intern_rel_type(first_rt)?)
                } else {
                    None
                }
            } else {
                None
            };

        if let Some(rel_type_id) = uniform_rel_type_id {
            self.live_edges += prepared.len();
            for edge in prepared {
                let edge_id = edge.id;
                let src = edge.src;
                let dst = edge.dst;
                let src_idx = Self::node_index(src).ok_or(GraphError::NodeNotFound(src))?;
                let dst_idx = Self::node_index(dst).ok_or(GraphError::NodeNotFound(dst))?;
                self.outgoing[src_idx].push(AdjRecord {
                    edge_id,
                    neighbor_id: dst,
                    rel_type_id,
                });
                self.incoming[dst_idx].push(AdjRecord {
                    edge_id,
                    neighbor_id: src,
                    rel_type_id,
                });
                self.edges.push(Some(edge));
            }
        } else {
            for edge in prepared {
                self.apply_created_edge(edge)?;
            }
        }

        Ok(ids)
    }

    fn set_node_property(&mut self, id: NodeId, key: String, value: PropertyValue) -> Result<()> {
        if value.is_null() {
            return self.remove_node_property(id, &key);
        }
        let Some(node) = self.get_node_internal(id) else {
            return Err(GraphError::NodeNotFound(id));
        };
        if !self.constraint_index.is_empty() {
            self.validate_set_node_property_constraints(id, &node.labels, &key, &value)?;
        }
        if self.active_tx.is_some() {
            let old_value = self
                .get_node_internal(id)
                .and_then(|n| n.properties.get(&key).cloned());
            if let Some(tx) = self.active_tx.as_mut() {
                tx.undo.push(UndoOp::RestoreNodeProperty {
                    id,
                    key: key.clone(),
                    old_value,
                });
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::SetNodeProperty {
                        id,
                        key: key.clone(),
                        value: value.clone(),
                    });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_set_node_property(id, &key, &value)?;
        }
        self.apply_set_node_property(id, key, value);
        Ok(())
    }

    fn set_node_properties(
        &mut self,
        id: NodeId,
        updates: Vec<(String, PropertyValue)>,
    ) -> Result<()> {
        let Some(node) = self.get_node_internal(id) else {
            return Err(GraphError::NodeNotFound(id));
        };
        if updates.is_empty() {
            return Ok(());
        }
        if !self.constraint_index.is_empty() {
            self.validate_set_node_properties_constraints(id, &node.labels, &updates)?;
        }
        if self.active_tx.is_some() {
            let mut old_entries = Vec::with_capacity(updates.len());
            if let Some(node) = self.get_node_internal(id) {
                for (key, _) in &updates {
                    old_entries.push((key.clone(), node.properties.get(key).cloned()));
                }
            }
            if let Some(tx) = self.active_tx.as_mut() {
                for (key, old_value) in old_entries {
                    tx.undo
                        .push(UndoOp::RestoreNodeProperty { id, key, old_value });
                }
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::SetNodeProperties {
                        id,
                        updates: updates.clone(),
                    });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_set_node_properties(id, &updates)?;
        }
        self.apply_set_node_properties(id, updates);
        Ok(())
    }

    fn remove_node_property(&mut self, id: NodeId, key: &str) -> Result<()> {
        let Some(node) = self.get_node_internal(id) else {
            return Err(GraphError::NodeNotFound(id));
        };
        if !node.properties.contains_key(key) {
            return Ok(());
        }
        if self.active_tx.is_some() {
            let old_value = self
                .get_node_internal(id)
                .and_then(|n| n.properties.get(key).cloned());
            if let Some(tx) = self.active_tx.as_mut() {
                tx.undo.push(UndoOp::RestoreNodeProperty {
                    id,
                    key: key.to_owned(),
                    old_value,
                });
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::RemoveNodeProperty {
                        id,
                        key: key.to_owned(),
                    });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_remove_node_property(id, key)?;
        }
        self.apply_remove_node_property(id, key);
        Ok(())
    }

    fn add_node_label(&mut self, id: NodeId, label: String) -> Result<()> {
        let Some(node) = self.get_node_internal(id) else {
            return Err(GraphError::NodeNotFound(id));
        };
        if node.has_label(&label) {
            return Ok(());
        }
        if !self.constraint_index.is_empty() {
            self.validate_add_node_label_constraints(id, &label, &node.properties)?;
        }
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::UndoAddNodeLabel {
                id,
                label: label.clone(),
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::AddNodeLabel {
                    id,
                    label: label.clone(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_add_node_label(id, &label)?;
        }
        self.apply_add_node_label(id, label);
        Ok(())
    }

    fn remove_node_label(&mut self, id: NodeId, label: &str) -> Result<()> {
        let Some(node) = self.get_node_internal(id) else {
            return Err(GraphError::NodeNotFound(id));
        };
        let Some(pos) = node.labels.iter().position(|existing| existing == label) else {
            return Ok(());
        };
        if let Some(tx) = self.active_tx.as_mut() {
            tx.undo.push(UndoOp::RestoreNodeLabel {
                id,
                label: label.to_owned(),
                pos,
            });
            if self.wal.is_some() {
                tx.pending_wal.push(WalRecord::RemoveNodeLabel {
                    id,
                    label: label.to_owned(),
                });
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_remove_node_label(id, label)?;
        }
        self.apply_remove_node_label(id, label);
        Ok(())
    }

    fn set_edge_property(&mut self, id: EdgeId, key: String, value: PropertyValue) -> Result<()> {
        if value.is_null() {
            return self.remove_edge_property(id, &key);
        }
        if self.get_edge_internal(id).is_none() {
            return Err(GraphError::EdgeNotFound(id));
        }
        if self.active_tx.is_some() {
            let old_value = self
                .get_edge_internal(id)
                .and_then(|e| e.properties.get(&key).cloned());
            if let Some(tx) = self.active_tx.as_mut() {
                tx.undo.push(UndoOp::RestoreEdgeProperty {
                    id,
                    key: key.clone(),
                    old_value,
                });
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::SetEdgeProperty {
                        id,
                        key: key.clone(),
                        value: value.clone(),
                    });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_set_edge_property(id, &key, &value)?;
        }
        self.apply_set_edge_property(id, key, value);
        Ok(())
    }

    fn set_edge_properties(
        &mut self,
        id: EdgeId,
        updates: Vec<(String, PropertyValue)>,
    ) -> Result<()> {
        if self.get_edge_internal(id).is_none() {
            return Err(GraphError::EdgeNotFound(id));
        }
        if updates.is_empty() {
            return Ok(());
        }
        if self.active_tx.is_some() {
            let mut old_entries = Vec::with_capacity(updates.len());
            if let Some(edge) = self.get_edge_internal(id) {
                for (key, _) in &updates {
                    old_entries.push((key.clone(), edge.properties.get(key).cloned()));
                }
            }
            if let Some(tx) = self.active_tx.as_mut() {
                for (key, old_value) in old_entries {
                    tx.undo
                        .push(UndoOp::RestoreEdgeProperty { id, key, old_value });
                }
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::SetEdgeProperties {
                        id,
                        updates: updates.clone(),
                    });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_set_edge_properties(id, &updates)?;
        }
        self.apply_set_edge_properties(id, updates);
        Ok(())
    }

    fn remove_edge_property(&mut self, id: EdgeId, key: &str) -> Result<()> {
        let Some(edge) = self.get_edge_internal(id) else {
            return Err(GraphError::EdgeNotFound(id));
        };
        if !edge.properties.contains_key(key) {
            return Ok(());
        }
        if self.active_tx.is_some() {
            let old_value = self
                .get_edge_internal(id)
                .and_then(|e| e.properties.get(key).cloned());
            if let Some(tx) = self.active_tx.as_mut() {
                tx.undo.push(UndoOp::RestoreEdgeProperty {
                    id,
                    key: key.to_owned(),
                    old_value,
                });
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::RemoveEdgeProperty {
                        id,
                        key: key.to_owned(),
                    });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_remove_edge_property(id, key)?;
        }
        self.apply_remove_edge_property(id, key);
        Ok(())
    }

    fn delete_edge(&mut self, id: EdgeId) -> Result<()> {
        if self.get_edge_internal(id).is_none() {
            return Err(GraphError::EdgeNotFound(id));
        }
        if self.active_tx.is_some() {
            let edge_snapshot = self.get_edge_internal(id).cloned();
            if let (Some(tx), Some(edge)) = (self.active_tx.as_mut(), edge_snapshot) {
                tx.undo.push(UndoOp::RestoreDeletedEdge(edge));
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::DeleteEdge { id });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_delete_edge(id)?;
        }
        self.apply_delete_edge(id);
        Ok(())
    }

    fn delete_node(&mut self, id: NodeId) -> Result<()> {
        let Some(idx) = Self::node_index(id) else {
            return Err(GraphError::NodeNotFound(id));
        };
        if self.nodes.get(idx).and_then(Option::as_ref).is_none() {
            return Err(GraphError::NodeNotFound(id));
        }
        if !self.outgoing[idx].is_empty() || !self.incoming[idx].is_empty() {
            return Err(GraphError::NodeHasIncidentEdges(id));
        }
        if self.active_tx.is_some() {
            let node_snapshot = self.get_node_internal(id).cloned();
            if let (Some(tx), Some(node)) = (self.active_tx.as_mut(), node_snapshot) {
                tx.undo.push(UndoOp::RestoreDeletedNode(node));
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::DeleteNode { id });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_delete_node(id)?;
        }
        self.apply_delete_node(id);
        Ok(())
    }

    fn detach_delete_node(&mut self, id: NodeId) -> Result<()> {
        let Some(idx) = Self::node_index(id) else {
            return Err(GraphError::NodeNotFound(id));
        };
        if self.nodes.get(idx).and_then(Option::as_ref).is_none() {
            return Err(GraphError::NodeNotFound(id));
        }
        if self.active_tx.is_some() {
            let node_snapshot = self.get_node_internal(id).cloned();
            let mut incident_edges =
                Vec::with_capacity(self.outgoing[idx].len() + self.incoming[idx].len());
            for rec in &self.outgoing[idx] {
                if let Some(edge) = self.get_edge_internal(rec.edge_id) {
                    incident_edges.push(edge.clone());
                }
            }
            for rec in &self.incoming[idx] {
                if rec.neighbor_id == id {
                    continue;
                }
                if let Some(edge) = self.get_edge_internal(rec.edge_id) {
                    incident_edges.push(edge.clone());
                }
            }
            if let (Some(tx), Some(node)) = (self.active_tx.as_mut(), node_snapshot) {
                tx.undo.push(UndoOp::RestoreDetachDeletedNode {
                    node,
                    edges: incident_edges,
                });
                if self.wal.is_some() {
                    tx.pending_wal.push(WalRecord::DetachDeleteNode { id });
                }
            }
        } else if let Some(wal) = &mut self.wal {
            wal.append_detach_delete_node(id)?;
        }
        self.apply_detach_delete_node(id);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(wal) = &mut self.wal {
            wal.flush()?;
        }
        Ok(())
    }

    fn compact_wal(&mut self) -> Result<CompactionStats> {
        InMemoryGraphStore::compact_wal(self)
    }

    #[inline]
    fn schema_version(&self) -> u64 {
        self.schema_version
    }

    #[inline]
    fn is_wal_enabled(&self) -> bool {
        self.wal.is_some()
    }

    #[inline]
    fn in_transaction(&self) -> bool {
        InMemoryGraphStore::in_transaction(self)
    }

    fn begin_transaction(&mut self) -> Result<()> {
        InMemoryGraphStore::begin_transaction(self)
    }

    fn commit_transaction(&mut self) -> Result<()> {
        InMemoryGraphStore::commit_transaction(self)
    }

    fn rollback_transaction(&mut self) -> Result<()> {
        InMemoryGraphStore::rollback_transaction(self)
    }
}
