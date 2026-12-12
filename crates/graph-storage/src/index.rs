use graph_core::{Node, NodeId, PropertyMap, PropertyValue};
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Bound, ControlFlow};

/// Fast non-cryptographic multiplicative hasher (FxHash-style) for internal storage index maps
/// where SipHash overhead dominates `NodeId` and property bucket lookups.
#[derive(Debug, Default)]
pub(crate) struct FastHasher {
    state: u64,
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.state;
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_ne_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        }
        for &b in chunks.remainder() {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.state = h;
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.state = (self.state.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }
}

pub(crate) type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

/// Small-set optimized `NodeId` container: zero heap allocation for 0 or 1 element (the common
/// case for unique property buckets like `:Person(uid)`), upgrading to a contiguous `Vec<NodeId>`
/// + `FastHashMap<NodeId, usize>` position table for `>= 2` elements with O(1) swap-remove.
#[derive(Debug, Default)]
pub(crate) enum NodeIdSet {
    #[default]
    Empty,
    Single(NodeId),
    Many {
        ids: Vec<NodeId>,
        positions: FastHashMap<NodeId, usize>,
    },
}

impl NodeIdSet {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(_) => 1,
            Self::Many { ids, .. } => ids.len(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[NodeId] {
        match self {
            Self::Empty => &[],
            Self::Single(id) => std::slice::from_ref(id),
            Self::Many { ids, .. } => ids.as_slice(),
        }
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        match self {
            Self::Empty => {
                if additional > 1 {
                    let mut positions = FastHashMap::default();
                    positions.reserve(additional);
                    *self = Self::Many {
                        ids: Vec::with_capacity(additional),
                        positions,
                    };
                }
            }
            Self::Single(existing) => {
                if additional >= 1 {
                    let existing_id = *existing;
                    let cap = additional.saturating_add(1);
                    let mut ids = Vec::with_capacity(cap);
                    ids.push(existing_id);
                    let mut positions = FastHashMap::default();
                    positions.reserve(cap);
                    positions.insert(existing_id, 0);
                    *self = Self::Many { ids, positions };
                }
            }
            Self::Many { ids, positions } => {
                ids.reserve(additional);
                positions.reserve(additional);
            }
        }
    }

    /// Inserts `id` into the set. Returns `true` if newly inserted.
    pub(crate) fn insert(&mut self, id: NodeId) -> bool {
        match self {
            Self::Empty => {
                *self = Self::Single(id);
                true
            }
            Self::Single(existing) => {
                let existing_id = *existing;
                if existing_id == id {
                    return false;
                }
                let mut ids = Vec::with_capacity(4);
                ids.push(existing_id);
                ids.push(id);
                let mut positions = FastHashMap::default();
                positions.reserve(4);
                positions.insert(existing_id, 0);
                positions.insert(id, 1);
                *self = Self::Many { ids, positions };
                true
            }
            Self::Many { ids, positions } => match positions.entry(id) {
                Entry::Occupied(_) => false,
                Entry::Vacant(slot) => {
                    let idx = ids.len();
                    ids.push(id);
                    slot.insert(idx);
                    true
                }
            },
        }
    }

    /// Removes `id` in O(1) via swap-remove. Returns `true` if present.
    pub(crate) fn remove(&mut self, id: NodeId) -> bool {
        match self {
            Self::Empty => false,
            Self::Single(existing) => {
                if *existing == id {
                    *self = Self::Empty;
                    true
                } else {
                    false
                }
            }
            Self::Many { ids, positions } => {
                let Some(idx) = positions.remove(&id) else {
                    return false;
                };
                ids.swap_remove(idx);
                if ids.is_empty() {
                    *self = Self::Empty;
                } else if ids.len() == 1 {
                    *self = Self::Single(ids[0]);
                } else if let Some(&moved_id) = ids.get(idx) {
                    if let Some(pos) = positions.get_mut(&moved_id) {
                        *pos = idx;
                    }
                }
                true
            }
        }
    }
}

/// Label -> dense `NodeIdSet` index providing O(1) cardinality lookup, zero-alloc scans,
/// and O(1) swap-remove on label removal or node deletion.
#[derive(Debug, Default)]
pub(crate) struct LabelIndex {
    labels: FastHashMap<String, NodeIdSet>,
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

    pub(crate) fn insert_nodes_batch(&mut self, nodes: &[Node]) {
        if nodes.is_empty() {
            return;
        }
        if let Some(first_lbl) = nodes
            .first()
            .and_then(|n| (n.labels.len() == 1).then_some(n.labels[0].as_str()))
        {
            if nodes
                .iter()
                .all(|n| n.labels.len() == 1 && n.labels[0] == first_lbl)
            {
                let set = if let Some(existing) = self.labels.get_mut(first_lbl) {
                    existing
                } else {
                    self.labels.entry(first_lbl.to_owned()).or_default()
                };
                set.reserve(nodes.len());
                for node in nodes {
                    set.insert(node.id);
                }
                return;
            }
        }

        let mut label_counts: FastHashMap<&str, usize> = FastHashMap::default();
        for node in nodes {
            for label in &node.labels {
                *label_counts.entry(label.as_str()).or_insert(0) += 1;
            }
        }
        for (label, count) in label_counts {
            self.reserve_label(label, count);
        }
        for node in nodes {
            for label in &node.labels {
                self.insert(label, node.id);
            }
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
    by_label: FastHashMap<String, FastHashMap<String, FastHashMap<IndexKey, NodeIdSet>>>,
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
                slot.insert(FastHashMap::default());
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

    /// Batch-indexes `nodes`, avoiding repeated label map lookups when nodes share one label.
    pub(crate) fn index_nodes_batch(&mut self, nodes: &[Node]) {
        if self.by_label.is_empty() || nodes.is_empty() {
            return;
        }
        if let Some(first_lbl) = nodes
            .first()
            .and_then(|n| (n.labels.len() == 1).then_some(n.labels[0].as_str()))
        {
            if nodes
                .iter()
                .all(|n| n.labels.len() == 1 && n.labels[0] == first_lbl)
            {
                let Some(keys) = self.by_label.get_mut(first_lbl) else {
                    return;
                };
                for (prop_key, buckets) in keys.iter_mut() {
                    buckets.reserve(nodes.len());
                    for node in nodes {
                        if let Some(val) = node.properties.get(prop_key) {
                            if let Some(idx_key) = IndexKey::from_property_value(val) {
                                buckets.entry(idx_key).or_default().insert(node.id);
                            }
                        }
                    }
                }
                return;
            }
        }

        for node in nodes {
            self.index_node(node.id, &node.labels, &node.properties);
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
    pub(crate) fn lookup(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
    ) -> Option<(&[NodeId], bool)> {
        let buckets = self.by_label.get(label)?.get(key)?;
        let Some(idx_key) = IndexKey::from_property_value(value) else {
            return Some((&[], false));
        };
        let needs_verify = !idx_key.is_exact_bucket();
        let slice = buckets.get(&idx_key).map_or(&[][..], NodeIdSet::as_slice);
        Some((slice, needs_verify))
    }

    /// Returns all indexed property keys and their value buckets for `label`, if any.
    #[inline]
    pub(crate) fn keys_for_label(
        &self,
        label: &str,
    ) -> Option<&FastHashMap<String, FastHashMap<IndexKey, NodeIdSet>>> {
        self.by_label.get(label)
    }

    /// Returns the value buckets for `(label, key)`, if registered.
    #[inline]
    pub(crate) fn buckets_for(
        &self,
        label: &str,
        key: &str,
    ) -> Option<&FastHashMap<IndexKey, NodeIdSet>> {
        self.by_label.get(label).and_then(|keys| keys.get(key))
    }
}

/// Maximum `|i|` for which `i as f64` has no distinct colliding `i64` neighbor in IEEE-754.
/// Specifically, `2^53` collides with `2^53 + 1` and `-2^53` collides with `-2^53 - 1`,
/// while every integer with `|i| < 2^53` maps to a unique `f64` bucket.
const EXACT_INT_F64_BOUND: u64 = 1_u64 << 53;

/// Totally-ordered non-NaN `f64` wrapper with `-0.0` normalized to `+0.0`.
///
/// Ordered by [`f64::total_cmp`], which matches standard mathematical ordering across all
/// non-NaN values (including `-inf` and `+inf`) once `-0.0` is canonicalized to `+0.0`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OrderedF64(f64);

impl OrderedF64 {
    /// Creates an [`OrderedF64`], rejecting `NaN` and normalizing `-0.0` to `+0.0`.
    #[inline]
    pub(crate) fn new(v: f64) -> Option<Self> {
        if v.is_nan() {
            return None;
        }
        let normalized = if v == 0.0 { 0.0_f64 } else { v };
        Some(Self(normalized))
    }

    /// Converts an `i64` into its canonical [`OrderedF64`] bucket.
    #[inline]
    pub(crate) fn from_i64(i: i64) -> Self {
        if i == 0 {
            Self(0.0_f64)
        } else {
            Self(i as f64)
        }
    }

    /// Extracts an [`OrderedF64`] from a numeric `PropertyValue` (`Int` or non-NaN `Float`).
    #[inline]
    pub(crate) fn from_property_value(value: &PropertyValue) -> Option<Self> {
        match value {
            PropertyValue::Int(i) => Some(Self::from_i64(*i)),
            PropertyValue::Float(f) => Self::new(*f),
            _ => None,
        }
    }
}

impl PartialEq for OrderedF64 {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Ordered canonical scalar key compatible with Cypher `partial_cmp_cypher`.
///
/// Covers the three ordered scalar domains (`Bool`, `Number`, `String`). `Null`, `Float(NaN)`,
/// and `List` are excluded because Cypher range comparisons against them never evaluate to true.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum OrderedIndexKey {
    Bool(bool),
    Number(OrderedF64),
    String(String),
}

impl OrderedIndexKey {
    /// Converts a `PropertyValue` to its canonical [`OrderedIndexKey`], returning `None` for
    /// non-orderable values (`Null`, `Float(NaN)`, `List`).
    pub(crate) fn from_property_value(value: &PropertyValue) -> Option<Self> {
        match value {
            PropertyValue::Bool(b) => Some(Self::Bool(*b)),
            PropertyValue::Int(i) => Some(Self::Number(OrderedF64::from_i64(*i))),
            PropertyValue::Float(f) => OrderedF64::new(*f).map(Self::Number),
            PropertyValue::String(s) => Some(Self::String(s.clone())),
            PropertyValue::Null | PropertyValue::List(_) => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScalarDomain {
    Bool,
    Number,
    String,
}

#[inline]
fn value_scalar_domain(value: &PropertyValue) -> Option<ScalarDomain> {
    match value {
        PropertyValue::Bool(_) => Some(ScalarDomain::Bool),
        PropertyValue::Int(_) => Some(ScalarDomain::Number),
        PropertyValue::Float(f) if !f.is_nan() => Some(ScalarDomain::Number),
        PropertyValue::String(_) => Some(ScalarDomain::String),
        PropertyValue::Null | PropertyValue::Float(_) | PropertyValue::List(_) => None,
    }
}

/// Allocation-free check whether two optional `PropertyValue`s map to the exact same
/// [`OrderedIndexKey`] (or both map to `None`).
fn ordered_keys_equal(a: Option<&PropertyValue>, b: Option<&PropertyValue>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(av), Some(bv)) => match (av, bv) {
            (PropertyValue::Bool(x), PropertyValue::Bool(y)) => x == y,
            (PropertyValue::String(x), PropertyValue::String(y)) => x == y,
            (
                PropertyValue::Int(_) | PropertyValue::Float(_),
                PropertyValue::Int(_) | PropertyValue::Float(_),
            ) => OrderedF64::from_property_value(av) == OrderedF64::from_property_value(bv),
            _ => value_scalar_domain(av).is_none() && value_scalar_domain(bv).is_none(),
        },
        (Some(v), None) | (None, Some(v)) => value_scalar_domain(v).is_none(),
    }
}

#[inline]
fn bound_ref<T>(bound: &Bound<T>) -> Bound<&T> {
    match bound {
        Bound::Included(v) => Bound::Included(v),
        Bound::Excluded(v) => Bound::Excluded(v),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Returns `true` if the ordered range `(lower, upper)` is empty or inverted, preventing
/// panics in `BTreeMap::range` when `lower > upper` or `lower == upper` with both `Excluded`.
#[inline]
fn is_empty_bound_range<T: Ord + ?Sized>(lower: Bound<&T>, upper: Bound<&T>) -> bool {
    match (lower, upper) {
        (Bound::Included(l), Bound::Included(u)) => l > u,
        (Bound::Included(l), Bound::Excluded(u))
        | (Bound::Excluded(l), Bound::Included(u))
        | (Bound::Excluded(l), Bound::Excluded(u)) => l >= u,
        _ => false,
    }
}

/// Converts a numeric `PropertyValue` bound into a safe `BTreeMap<OrderedF64, _>` bound plus an
/// optional boundary key that requires exact `PropertyValue::partial_cmp_cypher` re-verification
/// (only needed for `Int(i)` with `|i| >= 2^53` where distinct `i64` values share an `f64` bucket).
fn numeric_btree_bound(
    bound: Bound<&PropertyValue>,
) -> Option<(Bound<OrderedF64>, Option<OrderedF64>)> {
    match bound {
        Bound::Unbounded => Some((Bound::Unbounded, None)),
        Bound::Included(PropertyValue::Float(f)) => {
            OrderedF64::new(*f).map(|n| (Bound::Included(n), None))
        }
        Bound::Excluded(PropertyValue::Float(f)) => {
            OrderedF64::new(*f).map(|n| (Bound::Excluded(n), None))
        }
        Bound::Included(PropertyValue::Int(i)) => {
            let n = OrderedF64::from_i64(*i);
            let verify = if i.unsigned_abs() >= EXACT_INT_F64_BOUND {
                Some(n)
            } else {
                None
            };
            Some((Bound::Included(n), verify))
        }
        Bound::Excluded(PropertyValue::Int(i)) => {
            let n = OrderedF64::from_i64(*i);
            if i.unsigned_abs() >= EXACT_INT_F64_BOUND {
                // Widen to Included so neighboring i64s in the same rounded f64 bucket
                // are inspected and filtered by exact `partial_cmp_cypher`.
                Some((Bound::Included(n), Some(n)))
            } else {
                Some((Bound::Excluded(n), None))
            }
        }
        _ => None,
    }
}

/// Separate typed `BTreeMap`s for a single `(label, property_key)` range index.
///
/// Keeping scalar domains separated ensures numeric range queries never bleed into string or
/// boolean keys and enables zero-allocation `&str` seeks on `strings`.
#[derive(Debug, Default)]
pub(crate) struct DomainRangeMap {
    bools: BTreeMap<bool, NodeIdSet>,
    numbers: BTreeMap<OrderedF64, NodeIdSet>,
    strings: BTreeMap<String, NodeIdSet>,
}

impl DomainRangeMap {
    /// Inserts an [`OrderedIndexKey`] mapping to `id`.
    pub(crate) fn insert_key(&mut self, key: OrderedIndexKey, id: NodeId) {
        match key {
            OrderedIndexKey::Bool(b) => {
                self.bools.entry(b).or_default().insert(id);
            }
            OrderedIndexKey::Number(n) => {
                self.numbers.entry(n).or_default().insert(id);
            }
            OrderedIndexKey::String(s) => {
                self.strings.entry(s).or_default().insert(id);
            }
        }
    }

    /// Inserts `(value, id)` into the appropriate scalar domain map, avoiding String allocation
    /// when the string key already exists.
    pub(crate) fn insert_value(&mut self, value: &PropertyValue, id: NodeId) {
        if let PropertyValue::String(s) = value {
            if let Some(set) = self.strings.get_mut(s.as_str()) {
                set.insert(id);
                return;
            }
        }
        if let Some(key) = OrderedIndexKey::from_property_value(value) {
            self.insert_key(key, id);
        }
    }

    /// Removes `(value, id)` from the appropriate scalar domain map without heap allocation,
    /// pruning empty buckets.
    pub(crate) fn remove_value(&mut self, value: &PropertyValue, id: NodeId) {
        match value {
            PropertyValue::Bool(b) => {
                let should_prune = if let Some(set) = self.bools.get_mut(b) {
                    set.remove(id);
                    set.is_empty()
                } else {
                    false
                };
                if should_prune {
                    self.bools.remove(b);
                }
            }
            PropertyValue::Int(i) => {
                let n = OrderedF64::from_i64(*i);
                let should_prune = if let Some(set) = self.numbers.get_mut(&n) {
                    set.remove(id);
                    set.is_empty()
                } else {
                    false
                };
                if should_prune {
                    self.numbers.remove(&n);
                }
            }
            PropertyValue::Float(f) => {
                if let Some(n) = OrderedF64::new(*f) {
                    let should_prune = if let Some(set) = self.numbers.get_mut(&n) {
                        set.remove(id);
                        set.is_empty()
                    } else {
                        false
                    };
                    if should_prune {
                        self.numbers.remove(&n);
                    }
                }
            }
            PropertyValue::String(s) => {
                let should_prune = if let Some(set) = self.strings.get_mut(s.as_str()) {
                    set.remove(id);
                    set.is_empty()
                } else {
                    false
                };
                if should_prune {
                    self.strings.remove(s.as_str());
                }
            }
            PropertyValue::Null | PropertyValue::List(_) => {}
        }
    }

    /// Visits matching `NodeId` slices in sorted key order for `(lower, upper)`.
    ///
    /// Returns `true` if the query was fully answered by the domain map (including empty results
    /// for incomparable/inverted/NaN/Null bounds), or `false` when both bounds are `Unbounded`
    /// so the caller falls back to a full label scan (preserving `List`/`NaN` parity).
    ///
    /// The second callback argument (`needs_verify`) is `true` only on boundary buckets for large
    /// integer bounds (`|i| >= 2^53`) that need exact `PropertyValue::partial_cmp_cypher` checks.
    pub(crate) fn for_each_in_range<F>(
        &self,
        lower: Bound<&PropertyValue>,
        upper: Bound<&PropertyValue>,
        mut visit_bucket: F,
    ) -> bool
    where
        F: FnMut(&[NodeId], bool) -> ControlFlow<()>,
    {
        if matches!((lower, upper), (Bound::Unbounded, Bound::Unbounded)) {
            return false;
        }

        let lower_domain = match lower {
            Bound::Unbounded => None,
            Bound::Included(v) | Bound::Excluded(v) => match value_scalar_domain(v) {
                Some(d) => Some(d),
                None => return true,
            },
        };
        let upper_domain = match upper {
            Bound::Unbounded => None,
            Bound::Included(v) | Bound::Excluded(v) => match value_scalar_domain(v) {
                Some(d) => Some(d),
                None => return true,
            },
        };

        let domain = match (lower_domain, upper_domain) {
            (Some(ld), Some(ud)) if ld != ud => return true,
            (Some(d), _) | (_, Some(d)) => d,
            (None, None) => return false,
        };

        match domain {
            ScalarDomain::Bool => {
                let lb = match lower {
                    Bound::Unbounded => Bound::Unbounded,
                    Bound::Included(PropertyValue::Bool(b)) => Bound::Included(*b),
                    Bound::Excluded(PropertyValue::Bool(b)) => Bound::Excluded(*b),
                    _ => return true,
                };
                let ub = match upper {
                    Bound::Unbounded => Bound::Unbounded,
                    Bound::Included(PropertyValue::Bool(b)) => Bound::Included(*b),
                    Bound::Excluded(PropertyValue::Bool(b)) => Bound::Excluded(*b),
                    _ => return true,
                };
                if is_empty_bound_range(bound_ref(&lb), bound_ref(&ub)) {
                    return true;
                }
                for (_, set) in self.bools.range((lb, ub)) {
                    if visit_bucket(set.as_slice(), false).is_break() {
                        break;
                    }
                }
            }
            ScalarDomain::String => {
                let lb: Bound<&str> = match lower {
                    Bound::Unbounded => Bound::Unbounded,
                    Bound::Included(PropertyValue::String(s)) => Bound::Included(s.as_str()),
                    Bound::Excluded(PropertyValue::String(s)) => Bound::Excluded(s.as_str()),
                    _ => return true,
                };
                let ub: Bound<&str> = match upper {
                    Bound::Unbounded => Bound::Unbounded,
                    Bound::Included(PropertyValue::String(s)) => Bound::Included(s.as_str()),
                    Bound::Excluded(PropertyValue::String(s)) => Bound::Excluded(s.as_str()),
                    _ => return true,
                };
                if is_empty_bound_range(lb, ub) {
                    return true;
                }
                for (_, set) in self.strings.range::<str, _>((lb, ub)) {
                    if visit_bucket(set.as_slice(), false).is_break() {
                        break;
                    }
                }
            }
            ScalarDomain::Number => {
                let Some((lb, verify_lower)) = numeric_btree_bound(lower) else {
                    return true;
                };
                let Some((ub, verify_upper)) = numeric_btree_bound(upper) else {
                    return true;
                };
                if is_empty_bound_range(bound_ref(&lb), bound_ref(&ub)) {
                    return true;
                }
                for (&bucket_key, set) in self.numbers.range((lb, ub)) {
                    let needs_verify =
                        verify_lower == Some(bucket_key) || verify_upper == Some(bucket_key);
                    if visit_bucket(set.as_slice(), needs_verify).is_break() {
                        break;
                    }
                }
            }
        }

        true
    }
}

/// Optional ordered range index mapping `(label, property_key) -> DomainRangeMap`.
#[derive(Debug, Default)]
pub(crate) struct RangeIndex {
    by_label: FastHashMap<String, FastHashMap<String, DomainRangeMap>>,
}

impl RangeIndex {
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

    /// Registers a new `(label, key)` range index if not already present.
    /// Returns `true` if the index was newly created and needs backfilling.
    pub(crate) fn register_index(&mut self, label: String, key: String) -> bool {
        let keys = self.by_label.entry(label).or_default();
        match keys.entry(key) {
            Entry::Occupied(_) => false,
            Entry::Vacant(slot) => {
                slot.insert(DomainRangeMap::default());
                true
            }
        }
    }

    /// Drops an existing `(label, key)` range index. Returns `true` if it existed.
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

    /// Inserts a single `(label, key, value) -> id` entry if that `(label, key)` is range-indexed.
    pub(crate) fn insert_single(
        &mut self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        id: NodeId,
    ) {
        let Some(domain) = self.by_label.get_mut(label).and_then(|m| m.get_mut(key)) else {
            return;
        };
        domain.insert_value(value, id);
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
            for (prop_key, domain) in keys.iter_mut() {
                if let Some(val) = properties.get(prop_key) {
                    domain.insert_value(val, id);
                }
            }
        }
    }

    /// Batch-indexes `nodes`, avoiding repeated label map lookups when nodes share one label.
    pub(crate) fn index_nodes_batch(&mut self, nodes: &[Node]) {
        if self.by_label.is_empty() || nodes.is_empty() {
            return;
        }
        if let Some(first_lbl) = nodes
            .first()
            .and_then(|n| (n.labels.len() == 1).then_some(n.labels[0].as_str()))
        {
            if nodes
                .iter()
                .all(|n| n.labels.len() == 1 && n.labels[0] == first_lbl)
            {
                let Some(keys) = self.by_label.get_mut(first_lbl) else {
                    return;
                };
                for (prop_key, domain) in keys.iter_mut() {
                    for node in nodes {
                        if let Some(val) = node.properties.get(prop_key) {
                            domain.insert_value(val, node.id);
                        }
                    }
                }
                return;
            }
        }

        for node in nodes {
            self.index_node(node.id, &node.labels, &node.properties);
        }
    }

    /// Removes a node from all range indexes covering its labels and properties.
    pub(crate) fn deindex_node(&mut self, id: NodeId, labels: &[String], properties: &PropertyMap) {
        if self.by_label.is_empty() || labels.is_empty() || properties.is_empty() {
            return;
        }
        for label in labels {
            let Some(keys) = self.by_label.get_mut(label.as_str()) else {
                continue;
            };
            for (prop_key, domain) in keys.iter_mut() {
                if let Some(val) = properties.get(prop_key) {
                    domain.remove_value(val, id);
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
        for (prop_key, domain) in keys.iter_mut() {
            if let Some(val) = properties.get(prop_key) {
                domain.insert_value(val, id);
            }
        }
    }

    /// Removes a node's properties from range indexes associated with a removed label.
    pub(crate) fn on_label_removed(&mut self, id: NodeId, label: &str, properties: &PropertyMap) {
        if properties.is_empty() {
            return;
        }
        let Some(keys) = self.by_label.get_mut(label) else {
            return;
        };
        for (prop_key, domain) in keys.iter_mut() {
            if let Some(val) = properties.get(prop_key) {
                domain.remove_value(val, id);
            }
        }
    }

    /// Updates range indexes when a node's property `key` changes from `old_value` to `new_value`.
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
        if ordered_keys_equal(old_value, new_value) {
            return;
        }
        for label in labels {
            let Some(domain) = self
                .by_label
                .get_mut(label.as_str())
                .and_then(|m| m.get_mut(key))
            else {
                continue;
            };
            if let Some(ov) = old_value {
                domain.remove_value(ov, id);
            }
            if let Some(nv) = new_value {
                domain.insert_value(nv, id);
            }
        }
    }

    /// Returns the [`DomainRangeMap`] for `(label, key)`, if a range index is registered.
    #[inline]
    pub(crate) fn get_domain(&self, label: &str, key: &str) -> Option<&DomainRangeMap> {
        self.by_label.get(label).and_then(|keys| keys.get(key))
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
    fn node_id_set_small_set_transitions_and_duplication() {
        let mut set = NodeIdSet::default();
        let n0 = NodeId::new(10);
        let n1 = NodeId::new(20);
        let n2 = NodeId::new(30);

        assert!(set.is_empty());
        assert_eq!(set.len(), 0);
        assert_eq!(set.as_slice(), &[]);
        assert!(!set.remove(n0));

        // Empty -> Single
        assert!(set.insert(n0));
        assert!(!set.insert(n0));
        assert_eq!(set.len(), 1);
        assert_eq!(set.as_slice(), &[n0]);
        assert!(!set.remove(n1));

        // Single -> Empty
        assert!(set.remove(n0));
        assert!(set.is_empty());

        // Empty -> Single -> Many via reserve
        set.reserve(3);
        assert!(set.insert(n0));
        assert!(set.insert(n1));
        assert!(set.insert(n2));
        assert_eq!(set.len(), 3);

        // Many -> Single -> Empty
        assert!(set.remove(n0));
        assert!(set.remove(n1));
        assert_eq!(set.len(), 1);
        assert_eq!(set.as_slice(), &[n2]);
        assert!(set.remove(n2));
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
        assert_eq!(IndexKey::from_property_value(&PropertyValue::Null), None);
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

    #[test]
    fn ordered_index_key_handles_nan_signed_zero_and_ordering() {
        assert_eq!(
            OrderedIndexKey::from_property_value(&PropertyValue::Null),
            None
        );
        assert_eq!(
            OrderedIndexKey::from_property_value(&PropertyValue::Float(f64::NAN)),
            None
        );
        assert_eq!(
            OrderedIndexKey::from_property_value(&PropertyValue::List(vec![PropertyValue::Int(1)])),
            None
        );
        assert_eq!(
            OrderedIndexKey::from_property_value(&PropertyValue::Float(-0.0)),
            OrderedIndexKey::from_property_value(&PropertyValue::Float(0.0))
        );
        assert_eq!(
            OrderedIndexKey::from_property_value(&PropertyValue::Int(0)),
            OrderedIndexKey::from_property_value(&PropertyValue::Float(-0.0))
        );
        assert!(
            OrderedIndexKey::from_property_value(&PropertyValue::Float(f64::NEG_INFINITY))
                < OrderedIndexKey::from_property_value(&PropertyValue::Int(-10))
        );
        assert!(
            OrderedIndexKey::from_property_value(&PropertyValue::Int(10))
                < OrderedIndexKey::from_property_value(&PropertyValue::Float(f64::INFINITY))
        );
        assert!(
            OrderedIndexKey::from_property_value(&PropertyValue::Bool(false))
                < OrderedIndexKey::from_property_value(&PropertyValue::Bool(true))
        );
        assert!(
            OrderedIndexKey::from_property_value(&PropertyValue::from("Adam"))
                < OrderedIndexKey::from_property_value(&PropertyValue::from("Adela"))
        );
    }

    #[test]
    fn range_index_separates_domains_and_handles_empty_or_inverted_bounds() {
        let mut idx = RangeIndex::default();
        assert!(idx.register_index("Item".to_owned(), "v".to_owned()));
        assert!(!idx.register_index("Item".to_owned(), "v".to_owned()));

        idx.insert_single("Item", "v", &PropertyValue::Bool(false), NodeId::new(0));
        idx.insert_single("Item", "v", &PropertyValue::Bool(true), NodeId::new(1));
        idx.insert_single("Item", "v", &PropertyValue::Int(10), NodeId::new(2));
        idx.insert_single("Item", "v", &PropertyValue::Float(20.5), NodeId::new(3));
        idx.insert_single("Item", "v", &PropertyValue::from("Adam"), NodeId::new(4));
        idx.insert_single("Item", "v", &PropertyValue::from("Adela"), NodeId::new(5));
        idx.insert_single("Item", "v", &PropertyValue::from("Aeon"), NodeId::new(6));

        let Some(domain) = idx.get_domain("Item", "v") else {
            panic!("expected Item.v range domain");
        };

        // String prefix range ["Ad", "Ae") returns only Adam and Adela, never Bool or Number.
        let mut str_hits = Vec::new();
        let low = PropertyValue::from("Ad");
        let high = PropertyValue::from("Ae");
        assert!(domain.for_each_in_range(
            Bound::Included(&low),
            Bound::Excluded(&high),
            |ids, verify| {
                assert!(!verify);
                str_hits.extend_from_slice(ids);
                ControlFlow::Continue(())
            }
        ));
        assert_eq!(str_hits, vec![NodeId::new(4), NodeId::new(5)]);

        // Inverted & equal-excluded ranges must NEVER panic and must return empty.
        let mut empty_hits = Vec::new();
        assert!(domain.for_each_in_range(
            Bound::Included(&high),
            Bound::Included(&low),
            |ids, _| {
                empty_hits.extend_from_slice(ids);
                ControlFlow::Continue(())
            }
        ));
        let twenty = PropertyValue::Int(20);
        assert!(domain.for_each_in_range(
            Bound::Excluded(&twenty),
            Bound::Excluded(&twenty),
            |ids, _| {
                empty_hits.extend_from_slice(ids);
                ControlFlow::Continue(())
            }
        ));
        // Mixed-domain bounds return empty.
        assert!(domain.for_each_in_range(
            Bound::Included(&twenty),
            Bound::Included(&high),
            |ids, _| {
                empty_hits.extend_from_slice(ids);
                ControlFlow::Continue(())
            }
        ));
        assert!(empty_hits.is_empty());

        // Unbounded..Unbounded signals fallback.
        assert!(
            !domain.for_each_in_range(Bound::Unbounded, Bound::Unbounded, |_, _| {
                ControlFlow::Continue(())
            })
        );
    }
}
