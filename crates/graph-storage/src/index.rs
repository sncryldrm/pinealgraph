use graph_core::{NodeId, PropertyMap, PropertyValue};
use std::collections::hash_map::Entry;
use std::collections::HashMap;

/// Dense `NodeId` set backed by a contiguous `Vec<NodeId>` for cache-friendly scanning
/// and a `HashMap<NodeId, usize>` position table for O(1) swap-remove.
#[derive(Debug, Default)]
pub(crate) struct NodeIdSet {
    ids: Vec<NodeId>,
    positions: HashMap<NodeId, usize>,
}

impl NodeIdSet {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[NodeId] {
        self.ids.as_slice()
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        self.ids.reserve(additional);
        self.positions.reserve(additional);
    }

    /// Inserts `id` into the set. Returns `true` if newly inserted.
    pub(crate) fn insert(&mut self, id: NodeId) -> bool {
        match self.positions.entry(id) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                let idx = self.ids.len();
                self.ids.push(id);
                slot.insert(idx);
                true
            }
        }
    }

    /// Removes `id` in O(1) via swap-remove. Returns `true` if present.
    pub(crate) fn remove(&mut self, id: NodeId) -> bool {
        let Some(idx) = self.positions.remove(&id) else {
            return false;
        };
        self.ids.swap_remove(idx);
        if let Some(&moved_id) = self.ids.get(idx) {
            if let Some(pos) = self.positions.get_mut(&moved_id) {
                *pos = idx;
            }
        }
        true
    }
}

/// Label -> dense `NodeIdSet` index providing O(1) cardinality lookup, zero-alloc scans,
/// and O(1) swap-remove on label removal or node deletion.
#[derive(Debug, Default)]
pub(crate) struct LabelIndex {
    labels: HashMap<String, NodeIdSet>,
}

impl LabelIndex {
    #[inline]
    pub(crate) fn count(&self, label: &str) -> usize {
        self.labels.get(label).map_or(0, NodeIdSet::len)
    }

    #[inline]
    pub(crate) fn nodes_slice(&self, label: &str) -> &[NodeId] {
        self.labels.get(label).map_or(&[], NodeIdSet::as_slice)
    }

    pub(crate) fn list_counts(&self) -> Vec<(String, usize)> {
        let mut items: Vec<(String, usize)> = self
            .labels
            .iter()
            .filter(|(_, set)| !set.is_empty())
            .map(|(label, set)| (label.clone(), set.len()))
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        items
    }

    pub(crate) fn insert(&mut self, label: &str, id: NodeId) {
        if let Some(set) = self.labels.get_mut(label) {
            set.insert(id);
            return;
        }
        let mut set = NodeIdSet::default();
        set.insert(id);
        self.labels.insert(label.to_owned(), set);
    }

    pub(crate) fn reserve_label(&mut self, label: &str, additional: usize) {
        if let Some(set) = self.labels.get_mut(label) {
            set.reserve(additional);
        } else {
            let mut set = NodeIdSet::default();
            set.reserve(additional);
            self.labels.insert(label.to_owned(), set);
        }
    }

    pub(crate) fn remove(&mut self, label: &str, id: NodeId) {
        let should_prune = if let Some(set) = self.labels.get_mut(label) {
            set.remove(id);
            set.is_empty()
        } else {
            false
        };
        if should_prune {
            self.labels.remove(label);
        }
    }
}

/// Hashable canonical index key compatible with Cypher `PropertyValue::eq_cypher`.
///
/// Both `PropertyValue::Int(i)` (converted as `i as f64`) and `PropertyValue::Float(f)`
/// normalize `-0.0` to `+0.0` and share `IndexKey::Number(u64)` buckets so `Int(42)` and
/// `Float(42.0)` always collide in O(1). For large `i64` values (`|i| > 2^53`) where two
/// distinct integers share an `f64` representation, callers verify exact `eq_cypher` on hits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum IndexKey {
    Bool(bool),
    Number(u64),
    String(String),
    List(Vec<IndexKey>),
}

impl IndexKey {
    /// Converts a `PropertyValue` to its canonical `IndexKey`, returning `None` if the value
    /// can never equal any value under Cypher `=` semantics (`Null`, `Float(NaN)`, or lists
    /// containing such elements).
    pub(crate) fn from_property_value(value: &PropertyValue) -> Option<Self> {
        match value {
            PropertyValue::Null => None,
            PropertyValue::Bool(b) => Some(Self::Bool(*b)),
            PropertyValue::Int(i) => Self::from_f64(*i as f64),
            PropertyValue::Float(f) => Self::from_f64(*f),
            PropertyValue::String(s) => Some(Self::String(s.clone())),
            PropertyValue::List(items) => {
                let mut keys = Vec::with_capacity(items.len());
                for item in items {
                    keys.push(Self::from_property_value(item)?);
                }
                Some(Self::List(keys))
            }
        }
    }

    #[inline]
    fn from_f64(v: f64) -> Option<Self> {
        if v.is_nan() {
            return None;
        }
        let normalized = if v == 0.0 { 0.0_f64 } else { v };
        Some(Self::Number(normalized.to_bits()))
    }

    /// Returns `true` if the hash bucket is guaranteed exact without needing post-verification
    /// via `PropertyValue::eq_cypher`.
    #[inline]
    pub(crate) const fn is_exact_bucket(&self) -> bool {
        matches!(self, Self::Bool(_) | Self::String(_))
    }
}

/// Optional secondary equality index mapping `(label, property_key) -> IndexKey -> NodeIdSet`.
#[derive(Debug, Default)]
pub(crate) struct PropertyIndex {
    /// Outer key: label name; middle key: property key; inner map: value bucket -> node IDs.
    by_label: HashMap<String, HashMap<String, HashMap<IndexKey, NodeIdSet>>>,
}

impl PropertyIndex {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_label.is_empty()
    }

    #[inline]
    pub(crate) fn has_index(&self, label: &str, key: &str) -> bool {
        self.by_label
            .get(label)
            .is_some_and(|keys| keys.contains_key(key))
    }

    pub(crate) fn list_indexes(&self) -> Vec<(String, String)> {
        let mut items = Vec::new();
        for (label, keys) in &self.by_label {
            for key in keys.keys() {
                items.push((label.clone(), key.clone()));
            }
        }
        items.sort();
        items
    }

    /// Registers a new `(label, key)` index if not already present.
    /// Returns `true` if the index was newly created and needs backfilling.
    pub(crate) fn register_index(&mut self, label: String, key: String) -> bool {
        let keys = self.by_label.entry(label).or_default();
        match keys.entry(key) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                slot.insert(HashMap::new());
                true
            }
        }
    }

    /// Drops an existing `(label, key)` index. Returns `true` if it existed.
    pub(crate) fn drop_index(&mut self, label: &str, key: &str) -> bool {
        let mut removed = false;
        let mut empty_label = false;
        if let Some(keys) = self.by_label.get_mut(label) {
            removed = keys.remove(key).is_some();
            empty_label = keys.is_empty();
        }
        if empty_label {
            self.by_label.remove(label);
        }
        removed
    }

    /// Inserts a single `(label, key, value) -> id` entry if that `(label, key)` is indexed.
    pub(crate) fn insert_single(
        &mut self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        id: NodeId,
    ) {
        let Some(buckets) = self.by_label.get_mut(label).and_then(|m| m.get_mut(key)) else {
            return;
        };
        let Some(idx_key) = IndexKey::from_property_value(value) else {
            return;
        };
        buckets.entry(idx_key).or_default().insert(id);
    }

    /// Indexes all relevant properties of a node for all of its labels.
    pub(crate) fn index_node(&mut self, id: NodeId, labels: &[String], properties: &PropertyMap) {
        if self.by_label.is_empty() || labels.is_empty() || properties.is_empty() {
            return;
        }
        for label in labels {
            let Some(keys) = self.by_label.get_mut(label.as_str()) else {
                continue;
            };
            for (prop_key, buckets) in keys.iter_mut() {
                if let Some(val) = properties.get(prop_key) {
                    if let Some(idx_key) = IndexKey::from_property_value(val) {
                        buckets.entry(idx_key).or_default().insert(id);
                    }
                }
            }
        }
    }

    /// Removes a node from all property indexes covering its labels and properties.
    pub(crate) fn deindex_node(&mut self, id: NodeId, labels: &[String], properties: &PropertyMap) {
        if self.by_label.is_empty() || labels.is_empty() || properties.is_empty() {
            return;
        }
        for label in labels {
            let Some(keys) = self.by_label.get_mut(label.as_str()) else {
                continue;
            };
            for (prop_key, buckets) in keys.iter_mut() {
                if let Some(val) = properties.get(prop_key) {
                    if let Some(idx_key) = IndexKey::from_property_value(val) {
                        let should_prune = if let Some(set) = buckets.get_mut(&idx_key) {
                            set.remove(id);
                            set.is_empty()
                        } else {
                            false
                        };
                        if should_prune {
                            buckets.remove(&idx_key);
                        }
                    }
                }
            }
        }
    }

    /// Indexes a node's existing properties under a single newly added label.
    pub(crate) fn on_label_added(&mut self, id: NodeId, label: &str, properties: &PropertyMap) {
        if properties.is_empty() {
            return;
        }
        let Some(keys) = self.by_label.get_mut(label) else {
            return;
        };
        for (prop_key, buckets) in keys.iter_mut() {
            if let Some(val) = properties.get(prop_key) {
                if let Some(idx_key) = IndexKey::from_property_value(val) {
                    buckets.entry(idx_key).or_default().insert(id);
                }
            }
        }
    }

    /// Removes a node's properties from indexes associated with a removed label.
    pub(crate) fn on_label_removed(&mut self, id: NodeId, label: &str, properties: &PropertyMap) {
        if properties.is_empty() {
            return;
        }
        let Some(keys) = self.by_label.get_mut(label) else {
            return;
        };
        for (prop_key, buckets) in keys.iter_mut() {
            if let Some(val) = properties.get(prop_key) {
                if let Some(idx_key) = IndexKey::from_property_value(val) {
                    let should_prune = if let Some(set) = buckets.get_mut(&idx_key) {
                        set.remove(id);
                        set.is_empty()
                    } else {
                        false
                    };
                    if should_prune {
                        buckets.remove(&idx_key);
                    }
                }
            }
        }
    }

    /// Updates secondary indexes when a node's property `key` changes from `old_value` to `new_value`.
    pub(crate) fn on_property_changed(
        &mut self,
        id: NodeId,
        labels: &[String],
        key: &str,
        old_value: Option<&PropertyValue>,
        new_value: Option<&PropertyValue>,
    ) {
        if self.by_label.is_empty() || labels.is_empty() {
            return;
        }
        let old_key = old_value.and_then(IndexKey::from_property_value);
        let new_key = new_value.and_then(IndexKey::from_property_value);
        if old_key == new_key {
            return;
        }
        for label in labels {
            let Some(buckets) = self
                .by_label
                .get_mut(label.as_str())
                .and_then(|m| m.get_mut(key))
            else {
                continue;
            };
            if let Some(ref ok) = old_key {
                let should_prune = if let Some(set) = buckets.get_mut(ok) {
                    set.remove(id);
                    set.is_empty()
                } else {
                    false
                };
                if should_prune {
                    buckets.remove(ok);
                }
            }
            if let Some(ref nk) = new_key {
                buckets.entry(nk.clone()).or_default().insert(id);
            }
        }
    }

    /// Looks up candidate node IDs for `(label, key, value)` if a secondary index exists.
    ///
    /// Returns `None` if no index exists for `(label, key)`.
    /// Returns `Some((slice, needs_exact_verify))` if an index exists.
    pub(crate) fn lookup(&self, label: &str, key: &str, value: &PropertyValue) -> Option<(&[NodeId], bool)> {
        let buckets = self.by_label.get(label)?.get(key)?;
        let Some(idx_key) = IndexKey::from_property_value(value) else {
            return Some((&[], false));
        };
        let needs_verify = !idx_key.is_exact_bucket();
        let slice = buckets.get(&idx_key).map_or(&[][..], NodeIdSet::as_slice);
        Some((slice, needs_verify))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_id_set_swap_remove_updates_moved_position() {
        let mut set = NodeIdSet::default();
        let n0 = NodeId::new(0);
        let n1 = NodeId::new(1);
        let n2 = NodeId::new(2);
        assert!(set.insert(n0));
        assert!(set.insert(n1));
        assert!(set.insert(n2));
        assert!(!set.insert(n1));
        assert_eq!(set.len(), 3);

        // Removing middle element swaps n2 into index 1.
        assert!(set.remove(n1));
        assert_eq!(set.len(), 2);
        assert!(!set.remove(n1));

        // Now removing n2 must succeed via its updated position.
        assert!(set.remove(n2));
        assert_eq!(set.as_slice(), &[n0]);
        assert!(set.remove(n0));
        assert!(set.is_empty());
    }

    #[test]
    fn index_key_unifies_int_float_and_signed_zero() {
        assert_eq!(
            IndexKey::from_property_value(&PropertyValue::Int(42)),
            IndexKey::from_property_value(&PropertyValue::Float(42.0))
        );
        assert_eq!(
            IndexKey::from_property_value(&PropertyValue::Int(0)),
            IndexKey::from_property_value(&PropertyValue::Float(-0.0))
        );
        assert_eq!(
            IndexKey::from_property_value(&PropertyValue::Float(0.0)),
            IndexKey::from_property_value(&PropertyValue::Float(-0.0))
        );
        assert_eq!(
            IndexKey::from_property_value(&PropertyValue::Null),
            None
        );
        assert_eq!(
            IndexKey::from_property_value(&PropertyValue::Float(f64::NAN)),
            None
        );
        assert_eq!(
            IndexKey::from_property_value(&PropertyValue::List(vec![
                PropertyValue::Int(1),
                PropertyValue::Float(2.0),
            ])),
            IndexKey::from_property_value(&PropertyValue::List(vec![
                PropertyValue::Float(1.0),
                PropertyValue::Int(2),
            ]))
        );
    }
}
