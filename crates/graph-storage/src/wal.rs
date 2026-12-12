use crate::config::SyncMode;
use graph_core::{Edge, EdgeId, GraphError, Node, NodeId, PropertyMap, PropertyValue, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// 8-byte file magic identifying a `rust-graph-db` WAL file.
pub const WAL_MAGIC: &[u8; 8] = b"RGDBWAL\0";

/// Current binary WAL format version.
pub const WAL_VERSION: u32 = 1;

/// Fixed WAL header length in bytes (`8` magic + `4` version).
pub const WAL_HEADER_LEN: usize = 12;

/// Fixed WAL frame header length in bytes (`4` payload_len + `4` crc32).
pub const WAL_FRAME_HEADER_LEN: usize = 8;

/// Upper bound on a single WAL frame payload (256 MiB) to defend against corrupted length fields.
const MAX_FRAME_PAYLOAD_LEN: usize = 256 * 1024 * 1024;

/// Maximum nested `PropertyValue::List` depth allowed during WAL decoding.
const MAX_LIST_DEPTH: usize = 64;

/// Buffered writer capacity for WAL writes (256 KiB).
const WAL_BUF_CAPACITY: usize = 256 * 1024;

/// Target batch frame payload size in bytes during WAL compaction (4 MiB).
const COMPACT_BATCH_TARGET_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of entities packed into a single compaction batch frame.
const COMPACT_BATCH_MAX_ITEMS: usize = 4096;

// Stable binary record tags — NEVER renumber existing variants.
const TAG_CREATE_NODE: u8 = 1;
const TAG_CREATE_NODES_BATCH: u8 = 2;
const TAG_CREATE_EDGE: u8 = 3;
const TAG_CREATE_EDGES_BATCH: u8 = 4;
const TAG_SET_NODE_PROPERTY: u8 = 5;
const TAG_SET_NODE_PROPERTIES: u8 = 6;
const TAG_REMOVE_NODE_PROPERTY: u8 = 7;
const TAG_ADD_NODE_LABEL: u8 = 8;
const TAG_REMOVE_NODE_LABEL: u8 = 9;
const TAG_SET_EDGE_PROPERTY: u8 = 10;
const TAG_SET_EDGE_PROPERTIES: u8 = 11;
const TAG_REMOVE_EDGE_PROPERTY: u8 = 12;
const TAG_DELETE_EDGE: u8 = 13;
const TAG_DELETE_NODE: u8 = 14;
const TAG_DETACH_DELETE_NODE: u8 = 15;
const TAG_CREATE_PROPERTY_INDEX: u8 = 16;
const TAG_DROP_PROPERTY_INDEX: u8 = 17;
const TAG_ADVANCE_NEXT_IDS: u8 = 18;
const TAG_CREATE_RANGE_INDEX: u8 = 19;
const TAG_DROP_RANGE_INDEX: u8 = 20;
const TAG_CREATE_UNIQUE_CONSTRAINT: u8 = 21;
const TAG_DROP_UNIQUE_CONSTRAINT: u8 = 22;
const TAG_CREATE_NAMED_PROPERTY_INDEX: u8 = 23;
const TAG_CREATE_NAMED_RANGE_INDEX: u8 = 24;
const TAG_DROP_NAMED_INDEX: u8 = 25;

// PropertyValue binary type tags.
const VAL_NULL: u8 = 0;
const VAL_BOOL: u8 = 1;
const VAL_INT: u8 = 2;
const VAL_FLOAT: u8 = 3;
const VAL_STRING: u8 = 4;
const VAL_LIST: u8 = 5;

/// Owned WAL mutation record produced during decoding / crash recovery or testing.
#[derive(Debug, Clone, PartialEq)]
pub enum WalRecord {
    /// Creates a single node at `id`.
    CreateNode {
        /// Assigned dense node ID.
        id: NodeId,
        /// Node labels.
        labels: Vec<String>,
        /// Node properties.
        properties: PropertyMap,
    },
    /// Creates a batch of nodes in a single atomic frame.
    CreateNodesBatch {
        /// Ordered batch of `(id, labels, properties)`.
        nodes: Vec<(NodeId, Vec<String>, PropertyMap)>,
    },
    /// Creates a single directed edge at `id`.
    CreateEdge {
        /// Assigned dense edge ID.
        id: EdgeId,
        /// Source node ID.
        src: NodeId,
        /// Destination node ID.
        dst: NodeId,
        /// Relationship type name.
        rel_type: String,
        /// Edge properties.
        properties: PropertyMap,
    },
    /// Creates a batch of directed edges in a single atomic frame.
    CreateEdgesBatch {
        /// Ordered batch of `(id, src, dst, rel_type, properties)`.
        edges: Vec<(EdgeId, NodeId, NodeId, String, PropertyMap)>,
    },
    /// Sets a single non-null property on a node.
    SetNodeProperty {
        /// Target node ID.
        id: NodeId,
        /// Property key.
        key: String,
        /// Property value.
        value: PropertyValue,
    },
    /// Applies multiple property updates (including `Null` removals) on a single node.
    SetNodeProperties {
        /// Target node ID.
        id: NodeId,
        /// Ordered `(key, value)` updates.
        updates: Vec<(String, PropertyValue)>,
    },
    /// Removes a property key from a node.
    RemoveNodeProperty {
        /// Target node ID.
        id: NodeId,
        /// Property key to remove.
        key: String,
    },
    /// Adds a label to a node.
    AddNodeLabel {
        /// Target node ID.
        id: NodeId,
        /// Label to add.
        label: String,
    },
    /// Removes a label from a node.
    RemoveNodeLabel {
        /// Target node ID.
        id: NodeId,
        /// Label to remove.
        label: String,
    },
    /// Sets a single non-null property on an edge.
    SetEdgeProperty {
        /// Target edge ID.
        id: EdgeId,
        /// Property key.
        key: String,
        /// Property value.
        value: PropertyValue,
    },
    /// Applies multiple property updates (including `Null` removals) on a single edge.
    SetEdgeProperties {
        /// Target edge ID.
        id: EdgeId,
        /// Ordered `(key, value)` updates.
        updates: Vec<(String, PropertyValue)>,
    },
    /// Removes a property key from an edge.
    RemoveEdgeProperty {
        /// Target edge ID.
        id: EdgeId,
        /// Property key to remove.
        key: String,
    },
    /// Deletes an edge by ID.
    DeleteEdge {
        /// Target edge ID.
        id: EdgeId,
    },
    /// Deletes an isolated node by ID.
    DeleteNode {
        /// Target node ID.
        id: NodeId,
    },
    /// Deletes a node together with all of its incident edges.
    DetachDeleteNode {
        /// Target node ID.
        id: NodeId,
    },
    /// Registers a secondary equality property index for `(label, key)`.
    CreatePropertyIndex {
        /// Indexed node label.
        label: String,
        /// Indexed property key.
        key: String,
    },
    /// Drops a secondary equality property index for `(label, key)`.
    DropPropertyIndex {
        /// Indexed node label.
        label: String,
        /// Indexed property key.
        key: String,
    },
    /// Advances monotonic `next_node_id` and `next_edge_id` counters to preserve sparse
    /// tombstone gaps across WAL compaction without reusing deleted IDs.
    AdvanceNextIds {
        /// Target next node ID (monotonically non-decreasing).
        next_node_id: u64,
        /// Target next edge ID (monotonically non-decreasing).
        next_edge_id: u64,
    },
    /// Registers an ordered range index for `(label, key)`.
    CreateRangeIndex {
        /// Indexed node label.
        label: String,
        /// Indexed property key.
        key: String,
    },
    /// Drops an ordered range index for `(label, key)`.
    DropRangeIndex {
        /// Indexed node label.
        label: String,
        /// Indexed property key.
        key: String,
    },
    /// Registers a uniqueness constraint for `(label, key)`.
    CreateUniqueConstraint {
        /// Constrained node label.
        label: String,
        /// Constrained property key.
        key: String,
    },
    /// Drops a uniqueness constraint for `(label, key)`.
    DropUniqueConstraint {
        /// Constrained node label.
        label: String,
        /// Constrained property key.
        key: String,
    },
    /// Registers a named secondary equality property index for `(label, key)`.
    CreateNamedPropertyIndex {
        /// Index name.
        name: String,
        /// Indexed node label.
        label: String,
        /// Indexed property key.
        key: String,
    },
    /// Registers a named ordered range index for `(label, key)`.
    CreateNamedRangeIndex {
        /// Index name.
        name: String,
        /// Indexed node label.
        label: String,
        /// Indexed property key.
        key: String,
    },
    /// Drops a named property or range index by `name`.
    DropNamedIndex {
        /// Index name.
        name: String,
    },
}

/// Decoded WAL record tagged with the file byte offset where its frame began.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RecoveredRecord {
    pub(crate) offset: u64,
    pub(crate) record: WalRecord,
}

/// CRC32-protected binary write-ahead log writer with reusable encoding buffer.
#[derive(Debug)]
pub(crate) struct WalWriter {
    writer: BufWriter<File>,
    sync_mode: SyncMode,
    encode_buf: Vec<u8>,
}

impl WalWriter {
    /// Opens or initializes a WAL file at `path`, recovers all valid frames, truncates any
    /// incomplete trailing frame, and returns the recovered records alongside an append-ready writer.
    pub(crate) fn open_and_recover(
        path: &Path,
        sync_mode: SyncMode,
    ) -> Result<(Vec<RecoveredRecord>, Self)> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;

        let file_len = file.metadata()?.len();
        if file_len == 0 {
            let mut header = [0_u8; WAL_HEADER_LEN];
            header[..8].copy_from_slice(WAL_MAGIC);
            header[8..12].copy_from_slice(&WAL_VERSION.to_le_bytes());
            file.write_all(&header)?;
            file.sync_data()?;
            let writer = BufWriter::with_capacity(WAL_BUF_CAPACITY, file);
            return Ok((
                Vec::new(),
                Self {
                    writer,
                    sync_mode,
                    encode_buf: Vec::with_capacity(4096),
                },
            ));
        }

        if file_len < WAL_HEADER_LEN as u64 {
            return Err(GraphError::WalCorruption {
                offset: 0,
                reason: format!(
                    "truncated WAL header: expected {WAL_HEADER_LEN} bytes, found {file_len}"
                ),
            });
        }

        file.seek(SeekFrom::Start(0))?;
        let mut header = [0_u8; WAL_HEADER_LEN];
        file.read_exact(&mut header)?;

        if &header[..8] != WAL_MAGIC {
            return Err(GraphError::WalCorruption {
                offset: 0,
                reason: "invalid WAL magic header".to_owned(),
            });
        }
        let version = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
        if version != WAL_VERSION {
            return Err(GraphError::WalCorruption {
                offset: 8,
                reason: format!("unsupported WAL version {version} (expected {WAL_VERSION})"),
            });
        }

        let mut records = Vec::new();
        let mut offset = WAL_HEADER_LEN as u64;
        let mut payload_buf = Vec::new();
        let mut truncated_tail = false;

        while offset < file_len {
            let remaining = file_len - offset;
            if remaining < WAL_FRAME_HEADER_LEN as u64 {
                // Incomplete trailing frame header (torn write): truncate cleanly to `offset`.
                truncated_tail = true;
                break;
            }

            let mut frame_hdr = [0_u8; WAL_FRAME_HEADER_LEN];
            file.read_exact(&mut frame_hdr)?;
            let payload_len =
                u32::from_le_bytes([frame_hdr[0], frame_hdr[1], frame_hdr[2], frame_hdr[3]])
                    as usize;
            let expected_crc =
                u32::from_le_bytes([frame_hdr[4], frame_hdr[5], frame_hdr[6], frame_hdr[7]]);

            if payload_len == 0 {
                return Err(GraphError::WalCorruption {
                    offset,
                    reason: "zero-length WAL frame payload".to_owned(),
                });
            }
            if payload_len > MAX_FRAME_PAYLOAD_LEN {
                return Err(GraphError::WalCorruption {
                    offset,
                    reason: format!(
                        "WAL frame payload length {payload_len} exceeds maximum {MAX_FRAME_PAYLOAD_LEN}"
                    ),
                });
            }

            let total_frame_len = WAL_FRAME_HEADER_LEN as u64 + payload_len as u64;
            if total_frame_len > remaining {
                // Incomplete trailing payload (torn write): truncate cleanly to `offset`.
                truncated_tail = true;
                break;
            }

            payload_buf.resize(payload_len, 0);
            file.read_exact(&mut payload_buf)?;

            let actual_crc = crc32fast::hash(&payload_buf);
            if actual_crc != expected_crc {
                return Err(GraphError::WalCorruption {
                    offset,
                    reason: format!(
                        "CRC32 mismatch (expected 0x{expected_crc:08x}, got 0x{actual_crc:08x})"
                    ),
                });
            }

            let record = decode_record(&payload_buf, offset)?;
            records.push(RecoveredRecord { offset, record });
            offset += total_frame_len;
        }

        if truncated_tail {
            file.set_len(offset)?;
            file.sync_data()?;
        }
        file.seek(SeekFrom::Start(offset))?;

        let writer = BufWriter::with_capacity(WAL_BUF_CAPACITY, file);
        Ok((
            records,
            Self {
                writer,
                sync_mode,
                encode_buf: Vec::with_capacity(4096),
            },
        ))
    }

    /// Creates or truncates a fresh WAL file at `path`, writes the 12-byte WAL header, and
    /// returns an append-ready writer.
    pub(crate) fn create_fresh(path: &Path, sync_mode: SyncMode) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;

        let mut header = [0_u8; WAL_HEADER_LEN];
        header[..8].copy_from_slice(WAL_MAGIC);
        header[8..12].copy_from_slice(&WAL_VERSION.to_le_bytes());
        file.write_all(&header)?;

        let writer = BufWriter::with_capacity(WAL_BUF_CAPACITY, file);
        Ok(Self {
            writer,
            sync_mode,
            encode_buf: Vec::with_capacity(4096),
        })
    }

    /// Opens an existing WAL file positioned at EOF for appending new frames, returning the
    /// writer alongside the current file size in bytes.
    pub(crate) fn open_append(path: &Path, sync_mode: SyncMode) -> Result<(Self, u64)> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.seek(SeekFrom::End(0))?;
        let writer = BufWriter::with_capacity(WAL_BUF_CAPACITY, file);
        Ok((
            Self {
                writer,
                sync_mode,
                encode_buf: Vec::with_capacity(4096),
            },
            len,
        ))
    }

    /// Flushes any buffered bytes to the OS and calls `File::sync_data()`.
    pub(crate) fn flush(&mut self) -> Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
        Ok(())
    }

    // --- Borrowed zero-clone mutation writers ---

    pub(crate) fn append_create_node(&mut self, node: &Node) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_NODE);
        encode_u64(&mut self.encode_buf, node.id.as_u64());
        encode_strings(&mut self.encode_buf, &node.labels)?;
        encode_property_map(&mut self.encode_buf, &node.properties)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_nodes_batch(&mut self, nodes: &[Node]) -> Result<()> {
        self.encode_buf.clear();
        self.encode_buf.reserve(nodes.len().saturating_mul(64));
        encode_u8(&mut self.encode_buf, TAG_CREATE_NODES_BATCH);
        encode_len(&mut self.encode_buf, nodes.len())?;
        for node in nodes {
            encode_u64(&mut self.encode_buf, node.id.as_u64());
            encode_strings(&mut self.encode_buf, &node.labels)?;
            encode_property_map(&mut self.encode_buf, &node.properties)?;
        }
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_edge(&mut self, edge: &Edge) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_EDGE);
        encode_u64(&mut self.encode_buf, edge.id.as_u64());
        encode_u64(&mut self.encode_buf, edge.src.as_u64());
        encode_u64(&mut self.encode_buf, edge.dst.as_u64());
        encode_str(&mut self.encode_buf, &edge.rel_type)?;
        encode_property_map(&mut self.encode_buf, &edge.properties)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_edges_batch(&mut self, edges: &[Edge]) -> Result<()> {
        self.encode_buf.clear();
        self.encode_buf.reserve(edges.len().saturating_mul(56));
        encode_u8(&mut self.encode_buf, TAG_CREATE_EDGES_BATCH);
        encode_len(&mut self.encode_buf, edges.len())?;
        for edge in edges {
            encode_u64(&mut self.encode_buf, edge.id.as_u64());
            encode_u64(&mut self.encode_buf, edge.src.as_u64());
            encode_u64(&mut self.encode_buf, edge.dst.as_u64());
            encode_str(&mut self.encode_buf, &edge.rel_type)?;
            encode_property_map(&mut self.encode_buf, &edge.properties)?;
        }
        self.write_encoded_frame()
    }

    pub(crate) fn append_set_node_property(
        &mut self,
        id: NodeId,
        key: &str,
        value: &PropertyValue,
    ) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_SET_NODE_PROPERTY);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_str(&mut self.encode_buf, key)?;
        encode_property_value(&mut self.encode_buf, value)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_set_node_properties(
        &mut self,
        id: NodeId,
        updates: &[(String, PropertyValue)],
    ) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_SET_NODE_PROPERTIES);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_len(&mut self.encode_buf, updates.len())?;
        for (key, value) in updates {
            encode_str(&mut self.encode_buf, key)?;
            encode_property_value(&mut self.encode_buf, value)?;
        }
        self.write_encoded_frame()
    }

    pub(crate) fn append_remove_node_property(&mut self, id: NodeId, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_REMOVE_NODE_PROPERTY);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_add_node_label(&mut self, id: NodeId, label: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_ADD_NODE_LABEL);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_str(&mut self.encode_buf, label)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_remove_node_label(&mut self, id: NodeId, label: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_REMOVE_NODE_LABEL);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_str(&mut self.encode_buf, label)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_set_edge_property(
        &mut self,
        id: EdgeId,
        key: &str,
        value: &PropertyValue,
    ) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_SET_EDGE_PROPERTY);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_str(&mut self.encode_buf, key)?;
        encode_property_value(&mut self.encode_buf, value)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_set_edge_properties(
        &mut self,
        id: EdgeId,
        updates: &[(String, PropertyValue)],
    ) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_SET_EDGE_PROPERTIES);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_len(&mut self.encode_buf, updates.len())?;
        for (key, value) in updates {
            encode_str(&mut self.encode_buf, key)?;
            encode_property_value(&mut self.encode_buf, value)?;
        }
        self.write_encoded_frame()
    }

    pub(crate) fn append_remove_edge_property(&mut self, id: EdgeId, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_REMOVE_EDGE_PROPERTY);
        encode_u64(&mut self.encode_buf, id.as_u64());
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_delete_edge(&mut self, id: EdgeId) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_DELETE_EDGE);
        encode_u64(&mut self.encode_buf, id.as_u64());
        self.write_encoded_frame()
    }

    pub(crate) fn append_delete_node(&mut self, id: NodeId) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_DELETE_NODE);
        encode_u64(&mut self.encode_buf, id.as_u64());
        self.write_encoded_frame()
    }

    pub(crate) fn append_detach_delete_node(&mut self, id: NodeId) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_DETACH_DELETE_NODE);
        encode_u64(&mut self.encode_buf, id.as_u64());
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_property_index(&mut self, label: &str, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_PROPERTY_INDEX);
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_drop_property_index(&mut self, label: &str, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_DROP_PROPERTY_INDEX);
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_advance_next_ids(
        &mut self,
        next_node_id: u64,
        next_edge_id: u64,
    ) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_ADVANCE_NEXT_IDS);
        encode_u64(&mut self.encode_buf, next_node_id);
        encode_u64(&mut self.encode_buf, next_edge_id);
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_range_index(&mut self, label: &str, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_RANGE_INDEX);
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_drop_range_index(&mut self, label: &str, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_DROP_RANGE_INDEX);
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_unique_constraint(&mut self, label: &str, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_UNIQUE_CONSTRAINT);
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_drop_unique_constraint(&mut self, label: &str, key: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_DROP_UNIQUE_CONSTRAINT);
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_named_property_index(
        &mut self,
        name: &str,
        label: &str,
        key: &str,
    ) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_NAMED_PROPERTY_INDEX);
        encode_str(&mut self.encode_buf, name)?;
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_create_named_range_index(
        &mut self,
        name: &str,
        label: &str,
        key: &str,
    ) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_NAMED_RANGE_INDEX);
        encode_str(&mut self.encode_buf, name)?;
        encode_str(&mut self.encode_buf, label)?;
        encode_str(&mut self.encode_buf, key)?;
        self.write_encoded_frame()
    }

    pub(crate) fn append_drop_named_index(&mut self, name: &str) -> Result<()> {
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_DROP_NAMED_INDEX);
        encode_str(&mut self.encode_buf, name)?;
        self.write_encoded_frame()
    }

    /// Writes a contiguous run of live node references into one or more WAL frames during
    /// compaction without cloning `Node` payloads, automatically chunking large runs.
    pub(crate) fn append_compacted_nodes(&mut self, nodes: &[&Node]) -> Result<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        if nodes.len() == 1 {
            return self.append_create_node(nodes[0]);
        }

        let mut batch_count: u32 = 0;
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_NODES_BATCH);
        self.encode_buf.extend_from_slice(&0_u32.to_le_bytes());

        for &node in nodes {
            let checkpoint = self.encode_buf.len();
            encode_u64(&mut self.encode_buf, node.id.as_u64());
            encode_strings(&mut self.encode_buf, &node.labels)?;
            encode_property_map(&mut self.encode_buf, &node.properties)?;

            if batch_count > 0 && self.encode_buf.len() > MAX_FRAME_PAYLOAD_LEN {
                self.encode_buf.truncate(checkpoint);
                self.encode_buf[1..5].copy_from_slice(&batch_count.to_le_bytes());
                self.write_encoded_frame()?;

                batch_count = 0;
                self.encode_buf.clear();
                encode_u8(&mut self.encode_buf, TAG_CREATE_NODES_BATCH);
                self.encode_buf.extend_from_slice(&0_u32.to_le_bytes());
                encode_u64(&mut self.encode_buf, node.id.as_u64());
                encode_strings(&mut self.encode_buf, &node.labels)?;
                encode_property_map(&mut self.encode_buf, &node.properties)?;
            }

            batch_count += 1;
            if batch_count as usize >= COMPACT_BATCH_MAX_ITEMS
                || self.encode_buf.len() >= COMPACT_BATCH_TARGET_BYTES
            {
                self.encode_buf[1..5].copy_from_slice(&batch_count.to_le_bytes());
                self.write_encoded_frame()?;
                batch_count = 0;
                self.encode_buf.clear();
                encode_u8(&mut self.encode_buf, TAG_CREATE_NODES_BATCH);
                self.encode_buf.extend_from_slice(&0_u32.to_le_bytes());
            }
        }

        if batch_count > 0 {
            self.encode_buf[1..5].copy_from_slice(&batch_count.to_le_bytes());
            self.write_encoded_frame()?;
        }
        Ok(())
    }

    /// Writes a contiguous run of live edge references into one or more WAL frames during
    /// compaction without cloning `Edge` payloads, automatically chunking large runs.
    pub(crate) fn append_compacted_edges(&mut self, edges: &[&Edge]) -> Result<()> {
        if edges.is_empty() {
            return Ok(());
        }
        if edges.len() == 1 {
            return self.append_create_edge(edges[0]);
        }

        let mut batch_count: u32 = 0;
        self.encode_buf.clear();
        encode_u8(&mut self.encode_buf, TAG_CREATE_EDGES_BATCH);
        self.encode_buf.extend_from_slice(&0_u32.to_le_bytes());

        for &edge in edges {
            let checkpoint = self.encode_buf.len();
            encode_u64(&mut self.encode_buf, edge.id.as_u64());
            encode_u64(&mut self.encode_buf, edge.src.as_u64());
            encode_u64(&mut self.encode_buf, edge.dst.as_u64());
            encode_str(&mut self.encode_buf, &edge.rel_type)?;
            encode_property_map(&mut self.encode_buf, &edge.properties)?;

            if batch_count > 0 && self.encode_buf.len() > MAX_FRAME_PAYLOAD_LEN {
                self.encode_buf.truncate(checkpoint);
                self.encode_buf[1..5].copy_from_slice(&batch_count.to_le_bytes());
                self.write_encoded_frame()?;

                batch_count = 0;
                self.encode_buf.clear();
                encode_u8(&mut self.encode_buf, TAG_CREATE_EDGES_BATCH);
                self.encode_buf.extend_from_slice(&0_u32.to_le_bytes());
                encode_u64(&mut self.encode_buf, edge.id.as_u64());
                encode_u64(&mut self.encode_buf, edge.src.as_u64());
                encode_u64(&mut self.encode_buf, edge.dst.as_u64());
                encode_str(&mut self.encode_buf, &edge.rel_type)?;
                encode_property_map(&mut self.encode_buf, &edge.properties)?;
            }

            batch_count += 1;
            if batch_count as usize >= COMPACT_BATCH_MAX_ITEMS
                || self.encode_buf.len() >= COMPACT_BATCH_TARGET_BYTES
            {
                self.encode_buf[1..5].copy_from_slice(&batch_count.to_le_bytes());
                self.write_encoded_frame()?;
                batch_count = 0;
                self.encode_buf.clear();
                encode_u8(&mut self.encode_buf, TAG_CREATE_EDGES_BATCH);
                self.encode_buf.extend_from_slice(&0_u32.to_le_bytes());
            }
        }

        if batch_count > 0 {
            self.encode_buf[1..5].copy_from_slice(&batch_count.to_le_bytes());
            self.write_encoded_frame()?;
        }
        Ok(())
    }

    /// Writes a batch of owned [`WalRecord`]s in order into the WAL, flushing and syncing once
    /// at the end when `SyncMode::Fsync` is enabled.
    pub(crate) fn append_records_atomic(&mut self, records: &[WalRecord]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        for record in records {
            self.encode_buf.clear();
            encode_record(record, &mut self.encode_buf)?;
            self.write_encoded_frame_nosync()?;
        }
        if self.sync_mode == SyncMode::Fsync {
            self.writer.flush()?;
            self.writer.get_ref().sync_data()?;
        }
        Ok(())
    }

    fn write_encoded_frame(&mut self) -> Result<()> {
        self.write_encoded_frame_nosync()?;
        if self.sync_mode == SyncMode::Fsync {
            self.writer.flush()?;
            self.writer.get_ref().sync_data()?;
        }
        Ok(())
    }

    fn write_encoded_frame_nosync(&mut self) -> Result<()> {
        let payload_len = u32::try_from(self.encode_buf.len()).map_err(|_| {
            GraphError::Serialization("WAL payload exceeds u32 length limit".to_owned())
        })?;
        if (payload_len as usize) > MAX_FRAME_PAYLOAD_LEN {
            return Err(GraphError::Serialization(format!(
                "WAL payload length {payload_len} exceeds maximum {MAX_FRAME_PAYLOAD_LEN}"
            )));
        }
        let crc = crc32fast::hash(&self.encode_buf);

        let mut frame_hdr = [0_u8; WAL_FRAME_HEADER_LEN];
        frame_hdr[..4].copy_from_slice(&payload_len.to_le_bytes());
        frame_hdr[4..8].copy_from_slice(&crc.to_le_bytes());

        self.writer.write_all(&frame_hdr)?;
        self.writer.write_all(&self.encode_buf)?;
        Ok(())
    }
}

/// Encodes an owned [`WalRecord`] into binary payload bytes.
pub fn encode_record(record: &WalRecord, buf: &mut Vec<u8>) -> Result<()> {
    match record {
        WalRecord::CreateNode {
            id,
            labels,
            properties,
        } => {
            encode_u8(buf, TAG_CREATE_NODE);
            encode_u64(buf, id.as_u64());
            encode_strings(buf, labels)?;
            encode_property_map(buf, properties)?;
        }
        WalRecord::CreateNodesBatch { nodes } => {
            encode_u8(buf, TAG_CREATE_NODES_BATCH);
            encode_len(buf, nodes.len())?;
            for (id, labels, properties) in nodes {
                encode_u64(buf, id.as_u64());
                encode_strings(buf, labels)?;
                encode_property_map(buf, properties)?;
            }
        }
        WalRecord::CreateEdge {
            id,
            src,
            dst,
            rel_type,
            properties,
        } => {
            encode_u8(buf, TAG_CREATE_EDGE);
            encode_u64(buf, id.as_u64());
            encode_u64(buf, src.as_u64());
            encode_u64(buf, dst.as_u64());
            encode_str(buf, rel_type)?;
            encode_property_map(buf, properties)?;
        }
        WalRecord::CreateEdgesBatch { edges } => {
            encode_u8(buf, TAG_CREATE_EDGES_BATCH);
            encode_len(buf, edges.len())?;
            for (id, src, dst, rel_type, properties) in edges {
                encode_u64(buf, id.as_u64());
                encode_u64(buf, src.as_u64());
                encode_u64(buf, dst.as_u64());
                encode_str(buf, rel_type)?;
                encode_property_map(buf, properties)?;
            }
        }
        WalRecord::SetNodeProperty { id, key, value } => {
            encode_u8(buf, TAG_SET_NODE_PROPERTY);
            encode_u64(buf, id.as_u64());
            encode_str(buf, key)?;
            encode_property_value(buf, value)?;
        }
        WalRecord::SetNodeProperties { id, updates } => {
            encode_u8(buf, TAG_SET_NODE_PROPERTIES);
            encode_u64(buf, id.as_u64());
            encode_len(buf, updates.len())?;
            for (key, value) in updates {
                encode_str(buf, key)?;
                encode_property_value(buf, value)?;
            }
        }
        WalRecord::RemoveNodeProperty { id, key } => {
            encode_u8(buf, TAG_REMOVE_NODE_PROPERTY);
            encode_u64(buf, id.as_u64());
            encode_str(buf, key)?;
        }
        WalRecord::AddNodeLabel { id, label } => {
            encode_u8(buf, TAG_ADD_NODE_LABEL);
            encode_u64(buf, id.as_u64());
            encode_str(buf, label)?;
        }
        WalRecord::RemoveNodeLabel { id, label } => {
            encode_u8(buf, TAG_REMOVE_NODE_LABEL);
            encode_u64(buf, id.as_u64());
            encode_str(buf, label)?;
        }
        WalRecord::SetEdgeProperty { id, key, value } => {
            encode_u8(buf, TAG_SET_EDGE_PROPERTY);
            encode_u64(buf, id.as_u64());
            encode_str(buf, key)?;
            encode_property_value(buf, value)?;
        }
        WalRecord::SetEdgeProperties { id, updates } => {
            encode_u8(buf, TAG_SET_EDGE_PROPERTIES);
            encode_u64(buf, id.as_u64());
            encode_len(buf, updates.len())?;
            for (key, value) in updates {
                encode_str(buf, key)?;
                encode_property_value(buf, value)?;
            }
        }
        WalRecord::RemoveEdgeProperty { id, key } => {
            encode_u8(buf, TAG_REMOVE_EDGE_PROPERTY);
            encode_u64(buf, id.as_u64());
            encode_str(buf, key)?;
        }
        WalRecord::DeleteEdge { id } => {
            encode_u8(buf, TAG_DELETE_EDGE);
            encode_u64(buf, id.as_u64());
        }
        WalRecord::DeleteNode { id } => {
            encode_u8(buf, TAG_DELETE_NODE);
            encode_u64(buf, id.as_u64());
        }
        WalRecord::DetachDeleteNode { id } => {
            encode_u8(buf, TAG_DETACH_DELETE_NODE);
            encode_u64(buf, id.as_u64());
        }
        WalRecord::CreatePropertyIndex { label, key } => {
            encode_u8(buf, TAG_CREATE_PROPERTY_INDEX);
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::DropPropertyIndex { label, key } => {
            encode_u8(buf, TAG_DROP_PROPERTY_INDEX);
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::AdvanceNextIds {
            next_node_id,
            next_edge_id,
        } => {
            encode_u8(buf, TAG_ADVANCE_NEXT_IDS);
            encode_u64(buf, *next_node_id);
            encode_u64(buf, *next_edge_id);
        }
        WalRecord::CreateRangeIndex { label, key } => {
            encode_u8(buf, TAG_CREATE_RANGE_INDEX);
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::DropRangeIndex { label, key } => {
            encode_u8(buf, TAG_DROP_RANGE_INDEX);
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::CreateUniqueConstraint { label, key } => {
            encode_u8(buf, TAG_CREATE_UNIQUE_CONSTRAINT);
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::DropUniqueConstraint { label, key } => {
            encode_u8(buf, TAG_DROP_UNIQUE_CONSTRAINT);
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::CreateNamedPropertyIndex { name, label, key } => {
            encode_u8(buf, TAG_CREATE_NAMED_PROPERTY_INDEX);
            encode_str(buf, name)?;
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::CreateNamedRangeIndex { name, label, key } => {
            encode_u8(buf, TAG_CREATE_NAMED_RANGE_INDEX);
            encode_str(buf, name)?;
            encode_str(buf, label)?;
            encode_str(buf, key)?;
        }
        WalRecord::DropNamedIndex { name } => {
            encode_u8(buf, TAG_DROP_NAMED_INDEX);
            encode_str(buf, name)?;
        }
    }
    Ok(())
}

/// Decodes a [`WalRecord`] from verified frame payload bytes.
pub fn decode_record(payload: &[u8], frame_offset: u64) -> Result<WalRecord> {
    let mut dec = Decoder::new(payload, frame_offset);
    let tag = dec.read_u8()?;
    let record = match tag {
        TAG_CREATE_NODE => {
            let id = NodeId::new(dec.read_u64()?);
            let labels = dec.read_strings()?;
            let properties = dec.read_property_map()?;
            WalRecord::CreateNode {
                id,
                labels,
                properties,
            }
        }
        TAG_CREATE_NODES_BATCH => {
            let count = dec.read_len()?;
            let mut nodes = Vec::with_capacity(count.min(dec.remaining()));
            for _ in 0..count {
                let id = NodeId::new(dec.read_u64()?);
                let labels = dec.read_strings()?;
                let properties = dec.read_property_map()?;
                nodes.push((id, labels, properties));
            }
            WalRecord::CreateNodesBatch { nodes }
        }
        TAG_CREATE_EDGE => {
            let id = EdgeId::new(dec.read_u64()?);
            let src = NodeId::new(dec.read_u64()?);
            let dst = NodeId::new(dec.read_u64()?);
            let rel_type = dec.read_string()?;
            let properties = dec.read_property_map()?;
            WalRecord::CreateEdge {
                id,
                src,
                dst,
                rel_type,
                properties,
            }
        }
        TAG_CREATE_EDGES_BATCH => {
            let count = dec.read_len()?;
            let mut edges = Vec::with_capacity(count.min(dec.remaining()));
            for _ in 0..count {
                let id = EdgeId::new(dec.read_u64()?);
                let src = NodeId::new(dec.read_u64()?);
                let dst = NodeId::new(dec.read_u64()?);
                let rel_type = dec.read_string()?;
                let properties = dec.read_property_map()?;
                edges.push((id, src, dst, rel_type, properties));
            }
            WalRecord::CreateEdgesBatch { edges }
        }
        TAG_SET_NODE_PROPERTY => {
            let id = NodeId::new(dec.read_u64()?);
            let key = dec.read_string()?;
            let value = dec.read_property_value(0)?;
            WalRecord::SetNodeProperty { id, key, value }
        }
        TAG_SET_NODE_PROPERTIES => {
            let id = NodeId::new(dec.read_u64()?);
            let count = dec.read_len()?;
            let mut updates = Vec::with_capacity(count.min(dec.remaining()));
            for _ in 0..count {
                let key = dec.read_string()?;
                let value = dec.read_property_value(0)?;
                updates.push((key, value));
            }
            WalRecord::SetNodeProperties { id, updates }
        }
        TAG_REMOVE_NODE_PROPERTY => {
            let id = NodeId::new(dec.read_u64()?);
            let key = dec.read_string()?;
            WalRecord::RemoveNodeProperty { id, key }
        }
        TAG_ADD_NODE_LABEL => {
            let id = NodeId::new(dec.read_u64()?);
            let label = dec.read_string()?;
            WalRecord::AddNodeLabel { id, label }
        }
        TAG_REMOVE_NODE_LABEL => {
            let id = NodeId::new(dec.read_u64()?);
            let label = dec.read_string()?;
            WalRecord::RemoveNodeLabel { id, label }
        }
        TAG_SET_EDGE_PROPERTY => {
            let id = EdgeId::new(dec.read_u64()?);
            let key = dec.read_string()?;
            let value = dec.read_property_value(0)?;
            WalRecord::SetEdgeProperty { id, key, value }
        }
        TAG_SET_EDGE_PROPERTIES => {
            let id = EdgeId::new(dec.read_u64()?);
            let count = dec.read_len()?;
            let mut updates = Vec::with_capacity(count.min(dec.remaining()));
            for _ in 0..count {
                let key = dec.read_string()?;
                let value = dec.read_property_value(0)?;
                updates.push((key, value));
            }
            WalRecord::SetEdgeProperties { id, updates }
        }
        TAG_REMOVE_EDGE_PROPERTY => {
            let id = EdgeId::new(dec.read_u64()?);
            let key = dec.read_string()?;
            WalRecord::RemoveEdgeProperty { id, key }
        }
        TAG_DELETE_EDGE => {
            let id = EdgeId::new(dec.read_u64()?);
            WalRecord::DeleteEdge { id }
        }
        TAG_DELETE_NODE => {
            let id = NodeId::new(dec.read_u64()?);
            WalRecord::DeleteNode { id }
        }
        TAG_DETACH_DELETE_NODE => {
            let id = NodeId::new(dec.read_u64()?);
            WalRecord::DetachDeleteNode { id }
        }
        TAG_CREATE_PROPERTY_INDEX => {
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::CreatePropertyIndex { label, key }
        }
        TAG_DROP_PROPERTY_INDEX => {
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::DropPropertyIndex { label, key }
        }
        TAG_ADVANCE_NEXT_IDS => {
            let next_node_id = dec.read_u64()?;
            let next_edge_id = dec.read_u64()?;
            WalRecord::AdvanceNextIds {
                next_node_id,
                next_edge_id,
            }
        }
        TAG_CREATE_RANGE_INDEX => {
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::CreateRangeIndex { label, key }
        }
        TAG_DROP_RANGE_INDEX => {
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::DropRangeIndex { label, key }
        }
        TAG_CREATE_UNIQUE_CONSTRAINT => {
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::CreateUniqueConstraint { label, key }
        }
        TAG_DROP_UNIQUE_CONSTRAINT => {
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::DropUniqueConstraint { label, key }
        }
        TAG_CREATE_NAMED_PROPERTY_INDEX => {
            let name = dec.read_string()?;
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::CreateNamedPropertyIndex { name, label, key }
        }
        TAG_CREATE_NAMED_RANGE_INDEX => {
            let name = dec.read_string()?;
            let label = dec.read_string()?;
            let key = dec.read_string()?;
            WalRecord::CreateNamedRangeIndex { name, label, key }
        }
        TAG_DROP_NAMED_INDEX => {
            let name = dec.read_string()?;
            WalRecord::DropNamedIndex { name }
        }
        other => {
            return Err(GraphError::WalCorruption {
                offset: frame_offset,
                reason: format!("unknown WAL record tag: {other}"),
            });
        }
    };

    if dec.remaining() != 0 {
        return Err(GraphError::WalCorruption {
            offset: frame_offset,
            reason: format!("{} trailing unconsumed bytes in WAL frame", dec.remaining()),
        });
    }

    Ok(record)
}

// --- Primitive Binary Encoding ---

#[inline]
fn encode_u8(buf: &mut Vec<u8>, v: u8) {
    buf.push(v);
}

#[inline]
fn encode_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn encode_i64(buf: &mut Vec<u8>, v: i64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn encode_len(buf: &mut Vec<u8>, len: usize) -> Result<()> {
    let len_u32 = u32::try_from(len).map_err(|_| {
        GraphError::Serialization(format!("collection length {len} exceeds u32::MAX"))
    })?;
    buf.extend_from_slice(&len_u32.to_le_bytes());
    Ok(())
}

fn encode_str(buf: &mut Vec<u8>, s: &str) -> Result<()> {
    encode_len(buf, s.len())?;
    buf.extend_from_slice(s.as_bytes());
    Ok(())
}

fn encode_strings(buf: &mut Vec<u8>, items: &[String]) -> Result<()> {
    encode_len(buf, items.len())?;
    for item in items {
        encode_str(buf, item)?;
    }
    Ok(())
}

fn encode_property_value(buf: &mut Vec<u8>, value: &PropertyValue) -> Result<()> {
    match value {
        PropertyValue::Null => encode_u8(buf, VAL_NULL),
        PropertyValue::Bool(b) => {
            encode_u8(buf, VAL_BOOL);
            encode_u8(buf, u8::from(*b));
        }
        PropertyValue::Int(i) => {
            encode_u8(buf, VAL_INT);
            encode_i64(buf, *i);
        }
        PropertyValue::Float(f) => {
            encode_u8(buf, VAL_FLOAT);
            encode_u64(buf, f.to_bits());
        }
        PropertyValue::String(s) => {
            encode_u8(buf, VAL_STRING);
            encode_str(buf, s)?;
        }
        PropertyValue::List(items) => {
            encode_u8(buf, VAL_LIST);
            encode_len(buf, items.len())?;
            for item in items {
                encode_property_value(buf, item)?;
            }
        }
    }
    Ok(())
}

fn encode_property_map(buf: &mut Vec<u8>, map: &PropertyMap) -> Result<()> {
    encode_len(buf, map.len())?;
    for (k, v) in map {
        encode_str(buf, k)?;
        encode_property_value(buf, v)?;
    }
    Ok(())
}

// --- Primitive Binary Decoding ---

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
    frame_offset: u64,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8], frame_offset: u64) -> Self {
        Self {
            bytes,
            pos: 0,
            frame_offset,
        }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn corruption(&self, reason: impl Into<String>) -> GraphError {
        GraphError::WalCorruption {
            offset: self.frame_offset,
            reason: reason.into(),
        }
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| self.corruption("length overflow while decoding WAL frame"))?;
        if end > self.bytes.len() {
            return Err(self.corruption(format!(
                "unexpected end of WAL frame payload (needed {len} bytes, {} remaining)",
                self.remaining()
            )));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        let b = self.read_slice(1)?;
        Ok(b[0])
    }

    fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_slice(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64> {
        let b = self.read_slice(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_i64(&mut self) -> Result<i64> {
        let b = self.read_slice(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_len(&mut self) -> Result<usize> {
        let raw = self.read_u32()?;
        usize::try_from(raw)
            .map_err(|_| self.corruption(format!("length {raw} does not fit usize")))
    }

    fn read_string(&mut self) -> Result<String> {
        let len = self.read_len()?;
        let slice = self.read_slice(len)?;
        let s = std::str::from_utf8(slice)
            .map_err(|err| self.corruption(format!("invalid UTF-8 string in WAL: {err}")))?;
        Ok(s.to_owned())
    }

    fn read_strings(&mut self) -> Result<Vec<String>> {
        let count = self.read_len()?;
        let mut items = Vec::with_capacity(count.min(self.remaining()));
        for _ in 0..count {
            items.push(self.read_string()?);
        }
        Ok(items)
    }

    fn read_property_value(&mut self, depth: usize) -> Result<PropertyValue> {
        if depth > MAX_LIST_DEPTH {
            return Err(
                self.corruption(format!("nested list depth exceeds limit {MAX_LIST_DEPTH}"))
            );
        }
        let tag = self.read_u8()?;
        match tag {
            VAL_NULL => Ok(PropertyValue::Null),
            VAL_BOOL => match self.read_u8()? {
                0 => Ok(PropertyValue::Bool(false)),
                1 => Ok(PropertyValue::Bool(true)),
                other => Err(self.corruption(format!("invalid boolean byte {other}"))),
            },
            VAL_INT => Ok(PropertyValue::Int(self.read_i64()?)),
            VAL_FLOAT => Ok(PropertyValue::Float(f64::from_bits(self.read_u64()?))),
            VAL_STRING => Ok(PropertyValue::String(self.read_string()?)),
            VAL_LIST => {
                let count = self.read_len()?;
                let mut items = Vec::with_capacity(count.min(self.remaining()));
                for _ in 0..count {
                    items.push(self.read_property_value(depth + 1)?);
                }
                Ok(PropertyValue::List(items))
            }
            other => Err(self.corruption(format!("unknown PropertyValue tag {other}"))),
        }
    }

    fn read_property_map(&mut self) -> Result<PropertyMap> {
        let count = self.read_len()?;
        let mut map = PropertyMap::new();
        for _ in 0..count {
            let key = self.read_string()?;
            let val = self.read_property_value(0)?;
            map.insert(key, val);
        }
        Ok(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_or_fail<T, E: std::fmt::Display>(res: std::result::Result<T, E>) -> T {
        match res {
            Ok(v) => v,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    #[test]
    fn wal_record_encode_decode_round_trip_all_variants() {
        let mut props = PropertyMap::new();
        props.insert("null_v".to_owned(), PropertyValue::Null);
        props.insert("bool_t".to_owned(), PropertyValue::Bool(true));
        props.insert("bool_f".to_owned(), PropertyValue::Bool(false));
        props.insert("int_v".to_owned(), PropertyValue::Int(-987_654_321));
        props.insert("float_v".to_owned(), PropertyValue::Float(3.5));
        props.insert("str_v".to_owned(), PropertyValue::from("merhaba 🚀"));
        props.insert(
            "list_v".to_owned(),
            PropertyValue::List(vec![
                PropertyValue::Int(1),
                PropertyValue::List(vec![
                    PropertyValue::from("nested"),
                    PropertyValue::Bool(false),
                ]),
            ]),
        );

        let records = vec![
            WalRecord::CreateNode {
                id: NodeId::new(0),
                labels: vec!["Person".to_owned(), "Admin".to_owned()],
                properties: props.clone(),
            },
            WalRecord::CreateNodesBatch {
                nodes: vec![
                    (
                        NodeId::new(1),
                        vec!["Person".to_owned()],
                        PropertyMap::new(),
                    ),
                    (NodeId::new(2), vec!["Company".to_owned()], props.clone()),
                ],
            },
            WalRecord::CreateEdge {
                id: EdgeId::new(0),
                src: NodeId::new(0),
                dst: NodeId::new(1),
                rel_type: "KNOWS".to_owned(),
                properties: props.clone(),
            },
            WalRecord::CreateEdgesBatch {
                edges: vec![(
                    EdgeId::new(1),
                    NodeId::new(1),
                    NodeId::new(2),
                    "WORKS_AT".to_owned(),
                    PropertyMap::new(),
                )],
            },
            WalRecord::SetNodeProperty {
                id: NodeId::new(0),
                key: "score".to_owned(),
                value: PropertyValue::Float(99.25),
            },
            WalRecord::SetNodeProperties {
                id: NodeId::new(0),
                updates: vec![
                    ("a".to_owned(), PropertyValue::Int(1)),
                    ("b".to_owned(), PropertyValue::Null),
                ],
            },
            WalRecord::RemoveNodeProperty {
                id: NodeId::new(0),
                key: "score".to_owned(),
            },
            WalRecord::AddNodeLabel {
                id: NodeId::new(0),
                label: "VIP".to_owned(),
            },
            WalRecord::RemoveNodeLabel {
                id: NodeId::new(0),
                label: "Admin".to_owned(),
            },
            WalRecord::SetEdgeProperty {
                id: EdgeId::new(0),
                key: "since".to_owned(),
                value: PropertyValue::Int(2024),
            },
            WalRecord::SetEdgeProperties {
                id: EdgeId::new(0),
                updates: vec![
                    ("w".to_owned(), PropertyValue::Float(0.75)),
                    ("old".to_owned(), PropertyValue::Null),
                ],
            },
            WalRecord::RemoveEdgeProperty {
                id: EdgeId::new(0),
                key: "since".to_owned(),
            },
            WalRecord::DeleteEdge { id: EdgeId::new(1) },
            WalRecord::DeleteNode { id: NodeId::new(2) },
            WalRecord::DetachDeleteNode { id: NodeId::new(0) },
            WalRecord::CreatePropertyIndex {
                label: "Person".to_owned(),
                key: "email".to_owned(),
            },
            WalRecord::DropPropertyIndex {
                label: "Person".to_owned(),
                key: "email".to_owned(),
            },
            WalRecord::AdvanceNextIds {
                next_node_id: 500,
                next_edge_id: 1_000,
            },
            WalRecord::CreateRangeIndex {
                label: "Person".to_owned(),
                key: "age".to_owned(),
            },
            WalRecord::DropRangeIndex {
                label: "Person".to_owned(),
                key: "age".to_owned(),
            },
            WalRecord::CreateUniqueConstraint {
                label: "Person".to_owned(),
                key: "email".to_owned(),
            },
            WalRecord::DropUniqueConstraint {
                label: "Person".to_owned(),
                key: "email".to_owned(),
            },
            WalRecord::CreateNamedPropertyIndex {
                name: "idx_switch_mrid".to_owned(),
                label: "Switch".to_owned(),
                key: "mrid".to_owned(),
            },
            WalRecord::CreateNamedRangeIndex {
                name: "idx_switch_voltage".to_owned(),
                label: "Switch".to_owned(),
                key: "voltage".to_owned(),
            },
            WalRecord::DropNamedIndex {
                name: "idx_switch_mrid".to_owned(),
            },
        ];

        let mut buf = Vec::new();
        for (idx, rec) in records.iter().enumerate() {
            buf.clear();
            ok_or_fail(encode_record(rec, &mut buf));
            // Stable tag numbers 1..=22 must never shift.
            assert_eq!(buf.first().copied(), Some((idx + 1) as u8));
            let decoded = ok_or_fail(decode_record(&buf, 12));
            assert_eq!(&decoded, rec);
        }
    }

    #[test]
    fn decode_rejects_truncated_phase6_records() {
        for (tag, offset) in [
            (TAG_CREATE_RANGE_INDEX, 64_u64),
            (TAG_DROP_RANGE_INDEX, 72_u64),
            (TAG_CREATE_UNIQUE_CONSTRAINT, 80_u64),
            (TAG_DROP_UNIQUE_CONSTRAINT, 88_u64),
        ] {
            let mut buf = Vec::new();
            encode_u8(&mut buf, tag);
            ok_or_fail(encode_str(&mut buf, "Person"));
            assert!(matches!(
                decode_record(&buf, offset),
                Err(GraphError::WalCorruption { offset: err_off, .. }) if err_off == offset
            ));
        }
    }

    #[test]
    fn decode_rejects_truncated_phase5_records() {
        // Truncated CreatePropertyIndex (missing key)
        let mut buf = Vec::new();
        encode_u8(&mut buf, TAG_CREATE_PROPERTY_INDEX);
        ok_or_fail(encode_str(&mut buf, "Person"));
        assert!(matches!(
            decode_record(&buf, 32),
            Err(GraphError::WalCorruption { offset: 32, .. })
        ));

        // Truncated DropPropertyIndex (missing key)
        buf.clear();
        encode_u8(&mut buf, TAG_DROP_PROPERTY_INDEX);
        ok_or_fail(encode_str(&mut buf, "Person"));
        assert!(matches!(
            decode_record(&buf, 40),
            Err(GraphError::WalCorruption { offset: 40, .. })
        ));

        // Truncated AdvanceNextIds (only 8 bytes instead of 16)
        buf.clear();
        encode_u8(&mut buf, TAG_ADVANCE_NEXT_IDS);
        encode_u64(&mut buf, 10);
        assert!(matches!(
            decode_record(&buf, 48),
            Err(GraphError::WalCorruption { offset: 48, .. })
        ));
    }

    #[test]
    fn decode_rejects_unknown_tag_and_trailing_bytes() {
        let err = decode_record(&[255], 12);
        assert!(matches!(
            err,
            Err(GraphError::WalCorruption { offset: 12, .. })
        ));

        let mut buf = Vec::new();
        ok_or_fail(encode_record(
            &WalRecord::DeleteNode { id: NodeId::new(5) },
            &mut buf,
        ));
        buf.push(0xAA);
        let trailing = decode_record(&buf, 64);
        assert!(matches!(
            trailing,
            Err(GraphError::WalCorruption { offset: 64, .. })
        ));
    }
}
