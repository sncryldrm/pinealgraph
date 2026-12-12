use crate::entity::{Edge, Node};
use crate::error::{GraphError, Result};
use crate::id::{AdjEntry, Direction, EdgeId, NodeId};
use crate::value::{PropertyMap, PropertyValue};
use serde::{Deserialize, Serialize};
use std::ops::{Bound, ControlFlow};

/// Summary statistics returned after compacting a persistent WAL file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionStats {
    /// WAL size in bytes before compaction.
    pub bytes_before: u64,
    /// WAL size in bytes after compaction.
    pub bytes_after: u64,
    /// Number of live nodes written into the compacted WAL.
    pub live_nodes: usize,
    /// Number of live edges written into the compacted WAL.
    pub live_edges: usize,
    /// Number of persisted secondary property indexes written into the compacted WAL.
    pub persisted_indexes: usize,
}

/// Core persistence and indexing abstraction implemented by storage engines and consumed
/// directly by the query planner and executor via `&self` / `&mut self` borrowing.
pub trait GraphStore {
    // --- Point lookups & cardinality metadata ---

    /// Returns a reference to the node with the given ID, if it exists.
    fn get_node(&self, id: NodeId) -> Option<&Node>;

    /// Returns a reference to the edge with the given ID, if it exists.
    fn get_edge(&self, id: EdgeId) -> Option<&Edge>;

    /// Returns the total number of live nodes in the graph.
    fn node_count(&self) -> usize;

    /// Returns the total number of live edges in the graph.
    fn edge_count(&self) -> usize;

    /// Returns the number of live nodes carrying `label` (used for cardinality-based planning).
    fn label_count(&self, label: &str) -> usize;

    /// Returns the number of incident edges for `node` in the given `direction`.
    fn degree(&self, node: NodeId, direction: Direction) -> usize;

    // --- Collection & traversal queries ---

    /// Returns all live node IDs.
    fn all_node_ids(&self) -> Vec<NodeId>;

    /// Returns all live edge IDs.
    fn all_edge_ids(&self) -> Vec<EdgeId>;

    /// Returns all live node IDs carrying `label`.
    fn nodes_by_label(&self, label: &str) -> Vec<NodeId>;

    /// Returns adjacency entries incident to `node` filtered by `direction` and optional `rel_type`.
    fn neighbors(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
    ) -> Vec<AdjEntry>;

    // --- Allocation-free hot-path visitors (override for zero-alloc performance) ---

    /// Visits every live node ID until exhausted or `f` returns `ControlFlow::Break(())`.
    fn for_each_node_id(&self, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        for id in self.all_node_ids() {
            if f(id).is_break() {
                break;
            }
        }
    }

    /// Visits every live node ID carrying `label` until exhausted or `f` returns `Break`.
    fn for_each_node_with_label(&self, label: &str, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        for id in self.nodes_by_label(label) {
            if f(id).is_break() {
                break;
            }
        }
    }

    /// Visits incident adjacency entries for `node` matching `direction` and optional `rel_type`.
    fn for_each_neighbor(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
        f: &mut dyn FnMut(AdjEntry) -> ControlFlow<()>,
    ) {
        for entry in self.neighbors(node, direction, rel_type) {
            if f(entry).is_break() {
                break;
            }
        }
    }

    /// Returns `true` if a secondary equality index exists for `(label, key)`.
    fn has_property_index(&self, _label: &str, _key: &str) -> bool {
        false
    }

    /// Registers a secondary equality index for `(label, key)` if supported by the backend.
    fn create_property_index(&mut self, _label: &str, _key: &str) -> Result<()> {
        Ok(())
    }

    /// Drops a secondary equality index for `(label, key)`, returning `true` if it existed.
    fn drop_property_index(&mut self, _label: &str, _key: &str) -> Result<bool> {
        Ok(false)
    }

    /// Lists all active `(label, node_count)` pairs sorted by label name.
    fn list_labels(&self) -> Vec<(String, usize)> {
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for id in self.all_node_ids() {
            if let Some(node) = self.get_node(id) {
                for label in &node.labels {
                    *counts.entry(label.clone()).or_insert(0) += 1;
                }
            }
        }
        counts.into_iter().collect()
    }

    /// Lists all active `(rel_type, edge_count)` pairs sorted by relationship type.
    fn list_rel_types(&self) -> Vec<(String, usize)> {
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for id in self.all_edge_ids() {
            if let Some(edge) = self.get_edge(id) {
                *counts.entry(edge.rel_type.clone()).or_insert(0) += 1;
            }
        }
        counts.into_iter().collect()
    }

    /// Lists all registered `(label, property_key)` secondary indexes sorted lexicographically.
    fn list_property_indexes(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Registers a named secondary equality index for `(label, key)`.
    fn create_named_property_index(&mut self, _name: &str, label: &str, key: &str) -> Result<()> {
        self.create_property_index(label, key)
    }

    /// Registers a named ordered range index for `(label, key)`.
    fn create_named_range_index(&mut self, _name: &str, label: &str, key: &str) -> Result<()> {
        self.create_range_index(label, key)
    }

    /// Drops an equality or range index by its registered `name`, returning `true` if it existed.
    fn drop_index_by_name(&mut self, _name: &str) -> Result<bool> {
        Ok(false)
    }

    /// Returns `true` if a named index with `name` is currently registered.
    fn has_named_index(&self, _name: &str) -> bool {
        false
    }

    /// Lists all named indexes as `(name, kind, label, property_key)` tuples sorted by name.
    fn list_named_indexes(&self) -> Vec<(String, String, String, String)> {
        Vec::new()
    }

    /// Returns `true` if an ordered range index exists for `(label, key)`.
    fn has_range_index(&self, _label: &str, _key: &str) -> bool {
        false
    }

    /// Registers an ordered range index for `(label, key)` if supported by the backend.
    fn create_range_index(&mut self, _label: &str, _key: &str) -> Result<()> {
        Ok(())
    }

    /// Drops an ordered range index for `(label, key)`, returning `true` if it existed.
    fn drop_range_index(&mut self, _label: &str, _key: &str) -> Result<bool> {
        Ok(false)
    }

    /// Lists all registered `(label, property_key)` ordered range indexes sorted lexicographically.
    fn list_range_indexes(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Visits live nodes carrying `label` whose property `key` satisfies `[lower, upper]`
    /// under Cypher ordering (`partial_cmp_cypher`).
    ///
    /// Storage backends with a matching range index override this for $O(\log N + K)$ seek;
    /// the default falls back to scanning `for_each_node_with_label`.
    fn for_each_node_by_property_range(
        &self,
        label: &str,
        key: &str,
        lower: Bound<&PropertyValue>,
        upper: Bound<&PropertyValue>,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        self.for_each_node_with_label(label, &mut |id| {
            let Some(node) = self.get_node(id) else {
                return ControlFlow::Continue(());
            };
            let Some(prop) = node.property(key) else {
                return ControlFlow::Continue(());
            };
            if prop.is_null() {
                return ControlFlow::Continue(());
            }
            let lower_ok = match lower {
                Bound::Unbounded => true,
                Bound::Included(v) => matches!(
                    prop.partial_cmp_cypher(v),
                    Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                ),
                Bound::Excluded(v) => {
                    matches!(
                        prop.partial_cmp_cypher(v),
                        Some(std::cmp::Ordering::Greater)
                    )
                }
            };
            if !lower_ok {
                return ControlFlow::Continue(());
            }
            let upper_ok = match upper {
                Bound::Unbounded => true,
                Bound::Included(v) => matches!(
                    prop.partial_cmp_cypher(v),
                    Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                ),
                Bound::Excluded(v) => {
                    matches!(prop.partial_cmp_cypher(v), Some(std::cmp::Ordering::Less))
                }
            };
            if upper_ok {
                return f(id);
            }
            ControlFlow::Continue(())
        });
    }

    /// Returns `true` if a uniqueness constraint exists for `(label, key)`.
    fn has_unique_constraint(&self, _label: &str, _key: &str) -> bool {
        false
    }

    /// Creates a uniqueness constraint on `(label, key)` (validating existing nodes first).
    fn create_unique_constraint(&mut self, _label: &str, _key: &str) -> Result<()> {
        Ok(())
    }

    /// Drops a uniqueness constraint on `(label, key)`, returning `true` if it existed.
    fn drop_unique_constraint(&mut self, _label: &str, _key: &str) -> Result<bool> {
        Ok(false)
    }

    /// Lists all active `(label, property_key)` uniqueness constraints sorted lexicographically.
    fn list_unique_constraints(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Visits all live nodes carrying `label` whose property `key` equals `value` under Cypher equality.
    ///
    /// Storage backends with a matching secondary index override this for $O(1)$ lookup;
    /// the default implementation falls back to scanning `for_each_node_with_label`.
    fn for_each_node_by_property(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        self.for_each_node_with_label(label, &mut |id| {
            if let Some(node) = self.get_node(id) {
                if let Some(prop) = node.property(key) {
                    if prop.eq_cypher(value) == Some(true) {
                        return f(id);
                    }
                }
            }
            ControlFlow::Continue(())
        });
    }

    // --- Mutations ---

    /// Creates a new node with the given labels and properties.
    fn create_node(&mut self, labels: Vec<String>, properties: PropertyMap) -> Result<NodeId>;

    /// Creates a batch of nodes, returning their assigned IDs in input order.
    ///
    /// Persistent implementations should write a single batched WAL frame/flush for durability efficiency.
    fn create_nodes_batch(
        &mut self,
        nodes: Vec<(Vec<String>, PropertyMap)>,
    ) -> Result<Vec<NodeId>> {
        let mut ids = Vec::with_capacity(nodes.len());
        for (labels, props) in nodes {
            ids.push(self.create_node(labels, props)?);
        }
        Ok(ids)
    }

    /// Creates a directed edge from `src` to `dst` with type `rel_type` and properties.
    fn create_edge(
        &mut self,
        src: NodeId,
        dst: NodeId,
        rel_type: String,
        properties: PropertyMap,
    ) -> Result<EdgeId>;

    /// Creates a batch of directed edges, returning their assigned IDs in input order.
    fn create_edges_batch(
        &mut self,
        edges: Vec<(NodeId, NodeId, String, PropertyMap)>,
    ) -> Result<Vec<EdgeId>> {
        let mut ids = Vec::with_capacity(edges.len());
        for (src, dst, rel_type, props) in edges {
            ids.push(self.create_edge(src, dst, rel_type, props)?);
        }
        Ok(ids)
    }

    /// Sets a property on `id`. Per Cypher semantics, setting `PropertyValue::Null` removes the property.
    fn set_node_property(&mut self, id: NodeId, key: String, value: PropertyValue) -> Result<()>;

    /// Applies multiple property updates on a single node.
    fn set_node_properties(
        &mut self,
        id: NodeId,
        updates: Vec<(String, PropertyValue)>,
    ) -> Result<()> {
        for (key, value) in updates {
            if value.is_null() {
                self.remove_node_property(id, &key)?;
            } else {
                self.set_node_property(id, key, value)?;
            }
        }
        Ok(())
    }

    /// Removes a property from a node (no-op if the key is absent; errors if node does not exist).
    fn remove_node_property(&mut self, id: NodeId, key: &str) -> Result<()>;

    /// Adds a label to an existing node (no-op if already present).
    fn add_node_label(&mut self, id: NodeId, label: String) -> Result<()>;

    /// Removes a label from an existing node (no-op if not present).
    fn remove_node_label(&mut self, id: NodeId, label: &str) -> Result<()>;

    /// Sets a property on `id`. Per Cypher semantics, setting `PropertyValue::Null` removes the property.
    fn set_edge_property(&mut self, id: EdgeId, key: String, value: PropertyValue) -> Result<()>;

    /// Applies multiple property updates on a single edge.
    fn set_edge_properties(
        &mut self,
        id: EdgeId,
        updates: Vec<(String, PropertyValue)>,
    ) -> Result<()> {
        for (key, value) in updates {
            if value.is_null() {
                self.remove_edge_property(id, &key)?;
            } else {
                self.set_edge_property(id, key, value)?;
            }
        }
        Ok(())
    }

    /// Removes a property from an edge (no-op if the key is absent; errors if edge does not exist).
    fn remove_edge_property(&mut self, id: EdgeId, key: &str) -> Result<()>;

    /// Deletes an edge by ID.
    fn delete_edge(&mut self, id: EdgeId) -> Result<()>;

    /// Deletes a node only if it has zero incident edges; otherwise returns `GraphError::NodeHasIncidentEdges`.
    fn delete_node(&mut self, id: NodeId) -> Result<()>;

    /// Deletes a node together with all of its incident edges.
    fn detach_delete_node(&mut self, id: NodeId) -> Result<()>;

    /// Flushes and syncs any buffered persistence state (e.g., WAL) to durable storage.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }

    /// Rewrites persistent WAL state into a compact snapshot of live entities and indexes.
    ///
    /// Ephemeral/in-memory stores return default zero-byte `CompactionStats`.
    fn compact_wal(&mut self) -> Result<CompactionStats> {
        Ok(CompactionStats {
            bytes_before: 0,
            bytes_after: 0,
            live_nodes: self.node_count(),
            live_edges: self.edge_count(),
            persisted_indexes: self.list_property_indexes().len(),
        })
    }

    // --- Explicit ACID Transactions ---

    /// Monotonic schema version incremented whenever indexes or constraints change.
    #[inline]
    fn schema_version(&self) -> u64 {
        0
    }

    /// Returns `true` if this store has durable WAL persistence active.
    #[inline]
    fn is_wal_enabled(&self) -> bool {
        false
    }

    /// Returns `true` if an explicit transaction is currently active on this store.
    fn in_transaction(&self) -> bool {
        false
    }

    /// Begins an explicit ACID transaction.
    fn begin_transaction(&mut self) -> Result<()> {
        Err(GraphError::TransactionError(
            "transactions not supported by this store".to_owned(),
        ))
    }

    /// Commits the active transaction, durably persisting all buffered writes.
    fn commit_transaction(&mut self) -> Result<()> {
        Err(GraphError::TransactionError(
            "no active transaction".to_owned(),
        ))
    }

    /// Rolls back the active transaction, reverting all uncommitted writes in memory
    /// without touching durable storage.
    fn rollback_transaction(&mut self) -> Result<()> {
        Err(GraphError::TransactionError(
            "no active transaction".to_owned(),
        ))
    }
}

impl<T: GraphStore + ?Sized> GraphStore for &mut T {
    #[inline]
    fn get_node(&self, id: NodeId) -> Option<&Node> {
        (**self).get_node(id)
    }

    #[inline]
    fn get_edge(&self, id: EdgeId) -> Option<&Edge> {
        (**self).get_edge(id)
    }

    #[inline]
    fn node_count(&self) -> usize {
        (**self).node_count()
    }

    #[inline]
    fn edge_count(&self) -> usize {
        (**self).edge_count()
    }

    #[inline]
    fn label_count(&self, label: &str) -> usize {
        (**self).label_count(label)
    }

    #[inline]
    fn degree(&self, node: NodeId, direction: Direction) -> usize {
        (**self).degree(node, direction)
    }

    #[inline]
    fn all_node_ids(&self) -> Vec<NodeId> {
        (**self).all_node_ids()
    }

    #[inline]
    fn all_edge_ids(&self) -> Vec<EdgeId> {
        (**self).all_edge_ids()
    }

    #[inline]
    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        (**self).nodes_by_label(label)
    }

    #[inline]
    fn neighbors(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
    ) -> Vec<AdjEntry> {
        (**self).neighbors(node, direction, rel_type)
    }

    #[inline]
    fn for_each_node_id(&self, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        (**self).for_each_node_id(f)
    }

    #[inline]
    fn for_each_node_with_label(&self, label: &str, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        (**self).for_each_node_with_label(label, f)
    }

    #[inline]
    fn for_each_neighbor(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
        f: &mut dyn FnMut(AdjEntry) -> ControlFlow<()>,
    ) {
        (**self).for_each_neighbor(node, direction, rel_type, f)
    }

    #[inline]
    fn has_property_index(&self, label: &str, key: &str) -> bool {
        (**self).has_property_index(label, key)
    }

    #[inline]
    fn create_property_index(&mut self, label: &str, key: &str) -> Result<()> {
        (**self).create_property_index(label, key)
    }

    #[inline]
    fn drop_property_index(&mut self, label: &str, key: &str) -> Result<bool> {
        (**self).drop_property_index(label, key)
    }

    #[inline]
    fn list_labels(&self) -> Vec<(String, usize)> {
        (**self).list_labels()
    }

    #[inline]
    fn list_rel_types(&self) -> Vec<(String, usize)> {
        (**self).list_rel_types()
    }

    #[inline]
    fn list_property_indexes(&self) -> Vec<(String, String)> {
        (**self).list_property_indexes()
    }

    #[inline]
    fn create_named_property_index(&mut self, name: &str, label: &str, key: &str) -> Result<()> {
        (**self).create_named_property_index(name, label, key)
    }

    #[inline]
    fn create_named_range_index(&mut self, name: &str, label: &str, key: &str) -> Result<()> {
        (**self).create_named_range_index(name, label, key)
    }

    #[inline]
    fn drop_index_by_name(&mut self, name: &str) -> Result<bool> {
        (**self).drop_index_by_name(name)
    }

    #[inline]
    fn has_named_index(&self, name: &str) -> bool {
        (**self).has_named_index(name)
    }

    #[inline]
    fn list_named_indexes(&self) -> Vec<(String, String, String, String)> {
        (**self).list_named_indexes()
    }

    #[inline]
    fn has_range_index(&self, label: &str, key: &str) -> bool {
        (**self).has_range_index(label, key)
    }

    #[inline]
    fn create_range_index(&mut self, label: &str, key: &str) -> Result<()> {
        (**self).create_range_index(label, key)
    }

    #[inline]
    fn drop_range_index(&mut self, label: &str, key: &str) -> Result<bool> {
        (**self).drop_range_index(label, key)
    }

    #[inline]
    fn list_range_indexes(&self) -> Vec<(String, String)> {
        (**self).list_range_indexes()
    }

    #[inline]
    fn for_each_node_by_property_range(
        &self,
        label: &str,
        key: &str,
        lower: Bound<&PropertyValue>,
        upper: Bound<&PropertyValue>,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        (**self).for_each_node_by_property_range(label, key, lower, upper, f)
    }

    #[inline]
    fn has_unique_constraint(&self, label: &str, key: &str) -> bool {
        (**self).has_unique_constraint(label, key)
    }

    #[inline]
    fn create_unique_constraint(&mut self, label: &str, key: &str) -> Result<()> {
        (**self).create_unique_constraint(label, key)
    }

    #[inline]
    fn drop_unique_constraint(&mut self, label: &str, key: &str) -> Result<bool> {
        (**self).drop_unique_constraint(label, key)
    }

    #[inline]
    fn list_unique_constraints(&self) -> Vec<(String, String)> {
        (**self).list_unique_constraints()
    }

    #[inline]
    fn for_each_node_by_property(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        (**self).for_each_node_by_property(label, key, value, f)
    }

    #[inline]
    fn create_node(&mut self, labels: Vec<String>, properties: PropertyMap) -> Result<NodeId> {
        (**self).create_node(labels, properties)
    }

    #[inline]
    fn create_nodes_batch(
        &mut self,
        nodes: Vec<(Vec<String>, PropertyMap)>,
    ) -> Result<Vec<NodeId>> {
        (**self).create_nodes_batch(nodes)
    }

    #[inline]
    fn create_edge(
        &mut self,
        src: NodeId,
        dst: NodeId,
        rel_type: String,
        properties: PropertyMap,
    ) -> Result<EdgeId> {
        (**self).create_edge(src, dst, rel_type, properties)
    }

    #[inline]
    fn create_edges_batch(
        &mut self,
        edges: Vec<(NodeId, NodeId, String, PropertyMap)>,
    ) -> Result<Vec<EdgeId>> {
        (**self).create_edges_batch(edges)
    }

    #[inline]
    fn set_node_property(&mut self, id: NodeId, key: String, value: PropertyValue) -> Result<()> {
        (**self).set_node_property(id, key, value)
    }

    #[inline]
    fn set_node_properties(
        &mut self,
        id: NodeId,
        updates: Vec<(String, PropertyValue)>,
    ) -> Result<()> {
        (**self).set_node_properties(id, updates)
    }

    #[inline]
    fn remove_node_property(&mut self, id: NodeId, key: &str) -> Result<()> {
        (**self).remove_node_property(id, key)
    }

    #[inline]
    fn add_node_label(&mut self, id: NodeId, label: String) -> Result<()> {
        (**self).add_node_label(id, label)
    }

    #[inline]
    fn remove_node_label(&mut self, id: NodeId, label: &str) -> Result<()> {
        (**self).remove_node_label(id, label)
    }

    #[inline]
    fn set_edge_property(&mut self, id: EdgeId, key: String, value: PropertyValue) -> Result<()> {
        (**self).set_edge_property(id, key, value)
    }

    #[inline]
    fn set_edge_properties(
        &mut self,
        id: EdgeId,
        updates: Vec<(String, PropertyValue)>,
    ) -> Result<()> {
        (**self).set_edge_properties(id, updates)
    }

    #[inline]
    fn remove_edge_property(&mut self, id: EdgeId, key: &str) -> Result<()> {
        (**self).remove_edge_property(id, key)
    }

    #[inline]
    fn delete_edge(&mut self, id: EdgeId) -> Result<()> {
        (**self).delete_edge(id)
    }

    #[inline]
    fn delete_node(&mut self, id: NodeId) -> Result<()> {
        (**self).delete_node(id)
    }

    #[inline]
    fn detach_delete_node(&mut self, id: NodeId) -> Result<()> {
        (**self).detach_delete_node(id)
    }

    #[inline]
    fn flush(&mut self) -> Result<()> {
        (**self).flush()
    }

    #[inline]
    fn compact_wal(&mut self) -> Result<CompactionStats> {
        (**self).compact_wal()
    }

    #[inline]
    fn schema_version(&self) -> u64 {
        (**self).schema_version()
    }

    #[inline]
    fn is_wal_enabled(&self) -> bool {
        (**self).is_wal_enabled()
    }

    #[inline]
    fn in_transaction(&self) -> bool {
        (**self).in_transaction()
    }

    #[inline]
    fn begin_transaction(&mut self) -> Result<()> {
        (**self).begin_transaction()
    }

    #[inline]
    fn commit_transaction(&mut self) -> Result<()> {
        (**self).commit_transaction()
    }

    #[inline]
    fn rollback_transaction(&mut self) -> Result<()> {
        (**self).rollback_transaction()
    }
}
