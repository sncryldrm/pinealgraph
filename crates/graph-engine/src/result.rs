//! Query execution result types, runtime values, execution statistics, and ASCII table formatting.

use graph_core::{Edge, EdgeId, Node, NodeId, PropertyValue};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

/// Runtime value produced by Cypher expression evaluation and returned in query result cells.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EvalValue {
    /// Scalar or scalar-list property value (including `PropertyValue::Null`).
    Scalar(PropertyValue),
    /// Full materialized graph node.
    Node(Node),
    /// Full materialized graph edge.
    Edge(Edge),
    /// Matched graph path represented by ordered node and edge identifiers.
    Path {
        /// Ordered node identifiers visited along the path.
        nodes: Vec<NodeId>,
        /// Ordered edge identifiers traversed along the path.
        edges: Vec<EdgeId>,
    },
    /// First-class Cypher map literal or `properties(...)` result.
    Map(BTreeMap<String, EvalValue>),
    /// Heterogeneous list containing non-scalar values (e.g. nodes, relationships, maps, or paths).
    List(Vec<EvalValue>),
}

impl EvalValue {
    /// Convenience constant-like constructor for Cypher `null`.
    #[inline]
    pub const fn null() -> Self {
        Self::Scalar(PropertyValue::Null)
    }

    /// Constructs a Cypher list value, collapsing to `Scalar(PropertyValue::List)` when all
    /// elements are scalar property values (preserving compatibility with property storage).
    pub fn from_list(items: Vec<Self>) -> Self {
        if items.iter().all(|v| matches!(v, Self::Scalar(_))) {
            let scalars = items
                .into_iter()
                .filter_map(|v| match v {
                    Self::Scalar(p) => Some(p),
                    _ => None,
                })
                .collect();
            Self::Scalar(PropertyValue::List(scalars))
        } else {
            Self::List(items)
        }
    }

    /// Returns `true` if this value is `EvalValue::Scalar(PropertyValue::Null)`.
    #[inline]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Scalar(PropertyValue::Null))
    }

    /// Returns `true` if this value is either a scalar list or heterogeneous `EvalValue::List`.
    #[inline]
    pub const fn is_list(&self) -> bool {
        matches!(self, Self::List(_) | Self::Scalar(PropertyValue::List(_)))
    }

    /// Returns the underlying `PropertyValue` if this is `EvalValue::Scalar`.
    #[inline]
    pub const fn as_scalar(&self) -> Option<&PropertyValue> {
        match self {
            Self::Scalar(v) => Some(v),
            _ => None,
        }
    }

    /// Returns the underlying `Node` if this is `EvalValue::Node`.
    #[inline]
    pub const fn as_node(&self) -> Option<&Node> {
        match self {
            Self::Node(n) => Some(n),
            _ => None,
        }
    }

    /// Returns the underlying `Edge` if this is `EvalValue::Edge`.
    #[inline]
    pub const fn as_edge(&self) -> Option<&Edge> {
        match self {
            Self::Edge(e) => Some(e),
            _ => None,
        }
    }

    /// Returns `(nodes, edges)` slices if this is `EvalValue::Path`.
    #[inline]
    pub fn as_path(&self) -> Option<(&[NodeId], &[EdgeId])> {
        match self {
            Self::Path { nodes, edges } => Some((nodes.as_slice(), edges.as_slice())),
            _ => None,
        }
    }

    /// Returns the underlying map if this is `EvalValue::Map`.
    #[inline]
    pub const fn as_map(&self) -> Option<&BTreeMap<String, EvalValue>> {
        match self {
            Self::Map(m) => Some(m),
            _ => None,
        }
    }

    /// Converts either a scalar list or heterogeneous list into a `Vec<EvalValue>`.
    pub fn to_list_items(&self) -> Option<Vec<Self>> {
        match self {
            Self::List(items) => Some(items.clone()),
            Self::Scalar(PropertyValue::List(items)) => {
                Some(items.iter().cloned().map(Self::Scalar).collect())
            }
            _ => None,
        }
    }

    /// Returns the contained `bool`, if this is a boolean scalar.
    #[inline]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Scalar(v) => v.as_bool(),
            _ => None,
        }
    }

    /// Returns the contained `i64`, if this is an integer scalar.
    #[inline]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Scalar(v) => v.as_i64(),
            _ => None,
        }
    }

    /// Returns the contained `f64`, if this is a floating-point scalar.
    #[inline]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Scalar(v) => v.as_f64(),
            _ => None,
        }
    }

    /// Returns the contained string slice, if this is a string scalar.
    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Scalar(v) => v.as_str(),
            _ => None,
        }
    }

    /// Returns a static Cypher-friendly type name for error diagnostics.
    #[inline]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::Scalar(v) => v.type_name(),
            Self::Node(_) => "Node",
            Self::Edge(_) => "Relationship",
            Self::Path { .. } => "Path",
            Self::Map(_) => "Map",
            Self::List(_) => "List",
        }
    }

    /// Cypher three-valued equality (`None` represents `null`).
    pub fn eq_cypher(&self, other: &Self) -> Option<bool> {
        if self.is_null() || other.is_null() {
            return None;
        }
        match (self, other) {
            (Self::Scalar(a), Self::Scalar(b)) => a.eq_cypher(b),
            (Self::Node(a), Self::Node(b)) => Some(a.id == b.id),
            (Self::Edge(a), Self::Edge(b)) => Some(a.id == b.id),
            (
                Self::Path {
                    nodes: na,
                    edges: ea,
                },
                Self::Path {
                    nodes: nb,
                    edges: eb,
                },
            ) => Some(na == nb && ea == eb),
            (Self::Map(a), Self::Map(b)) => {
                if a.len() != b.len() {
                    return Some(false);
                }
                let mut saw_null = false;
                for (k, va) in a {
                    let Some(vb) = b.get(k) else {
                        return Some(false);
                    };
                    match va.eq_cypher(vb) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => saw_null = true,
                    }
                }
                if saw_null {
                    None
                } else {
                    Some(true)
                }
            }
            (Self::List(a), Self::List(b)) => eq_eval_lists(a, b),
            (Self::List(a), Self::Scalar(PropertyValue::List(b))) => eq_eval_prop_lists(a, b),
            (Self::Scalar(PropertyValue::List(a)), Self::List(b)) => eq_eval_prop_lists(b, a),
            _ => Some(false),
        }
    }

    /// Deterministic total ordering used by `ORDER BY`.
    ///
    /// Type precedence follows Cypher conventions:
    /// `Node < Relationship < Path < Map < List < String < Bool < Number < Null`.
    pub fn cmp_order_by(&self, other: &Self) -> Ordering {
        let rank = |v: &Self| -> u8 {
            match v {
                Self::Node(_) => 0,
                Self::Edge(_) => 1,
                Self::Path { .. } => 2,
                Self::Map(_) => 3,
                Self::List(_) | Self::Scalar(PropertyValue::List(_)) => 4,
                Self::Scalar(PropertyValue::String(_)) => 5,
                Self::Scalar(PropertyValue::Bool(_)) => 6,
                Self::Scalar(PropertyValue::Int(_) | PropertyValue::Float(_)) => 7,
                Self::Scalar(PropertyValue::Null) => 8,
            }
        };

        let r_self = rank(self);
        let r_other = rank(other);
        if r_self != r_other {
            return r_self.cmp(&r_other);
        }

        match (self, other) {
            (Self::Node(a), Self::Node(b)) => a.id.cmp(&b.id),
            (Self::Edge(a), Self::Edge(b)) => a.id.cmp(&b.id),
            (
                Self::Path {
                    nodes: na,
                    edges: ea,
                },
                Self::Path {
                    nodes: nb,
                    edges: eb,
                },
            ) => na.cmp(nb).then_with(|| ea.cmp(eb)),
            (Self::Map(a), Self::Map(b)) => {
                for ((ka, va), (kb, vb)) in a.iter().zip(b.iter()) {
                    let ord = ka.cmp(kb).then_with(|| va.cmp_order_by(vb));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.len().cmp(&b.len())
            }
            (Self::List(a), Self::List(b)) => cmp_eval_lists(a, b),
            (Self::List(a), Self::Scalar(PropertyValue::List(b))) => cmp_eval_prop_lists(a, b),
            (Self::Scalar(PropertyValue::List(a)), Self::List(b)) => {
                cmp_eval_prop_lists(b, a).reverse()
            }
            (Self::Scalar(a), Self::Scalar(b)) => a.cmp_order_by(b),
            _ => Ordering::Equal,
        }
    }
}

fn eq_eval_lists(a: &[EvalValue], b: &[EvalValue]) -> Option<bool> {
    if a.len() != b.len() {
        return Some(false);
    }
    let mut saw_null = false;
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        match lhs.eq_cypher(rhs) {
            Some(false) => return Some(false),
            Some(true) => {}
            None => saw_null = true,
        }
    }
    if saw_null {
        None
    } else {
        Some(true)
    }
}

fn eq_eval_prop_lists(a: &[EvalValue], b: &[PropertyValue]) -> Option<bool> {
    if a.len() != b.len() {
        return Some(false);
    }
    let mut saw_null = false;
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        let eq = match lhs {
            EvalValue::Scalar(p) => p.eq_cypher(rhs),
            EvalValue::List(inner) => match rhs {
                PropertyValue::List(rhs_inner) => eq_eval_prop_lists(inner, rhs_inner),
                PropertyValue::Null => None,
                _ => Some(false),
            },
            _ => {
                if rhs.is_null() {
                    None
                } else {
                    Some(false)
                }
            }
        };
        match eq {
            Some(false) => return Some(false),
            Some(true) => {}
            None => saw_null = true,
        }
    }
    if saw_null {
        None
    } else {
        Some(true)
    }
}

fn cmp_eval_lists(a: &[EvalValue], b: &[EvalValue]) -> Ordering {
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        let ord = lhs.cmp_order_by(rhs);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn cmp_eval_prop_lists(a: &[EvalValue], b: &[PropertyValue]) -> Ordering {
    for (lhs, rhs) in a.iter().zip(b.iter()) {
        let ord = match lhs {
            EvalValue::Scalar(p) => p.cmp_order_by(rhs),
            _ => lhs.cmp_order_by(&EvalValue::Scalar(rhs.clone())),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

impl From<Vec<EvalValue>> for EvalValue {
    #[inline]
    fn from(items: Vec<EvalValue>) -> Self {
        Self::from_list(items)
    }
}

impl From<Vec<PropertyValue>> for EvalValue {
    #[inline]
    fn from(items: Vec<PropertyValue>) -> Self {
        Self::Scalar(PropertyValue::List(items))
    }
}

impl From<BTreeMap<String, EvalValue>> for EvalValue {
    #[inline]
    fn from(map: BTreeMap<String, EvalValue>) -> Self {
        Self::Map(map)
    }
}

impl From<PropertyValue> for EvalValue {
    #[inline]
    fn from(value: PropertyValue) -> Self {
        Self::Scalar(value)
    }
}

impl From<Node> for EvalValue {
    #[inline]
    fn from(node: Node) -> Self {
        Self::Node(node)
    }
}

impl From<Edge> for EvalValue {
    #[inline]
    fn from(edge: Edge) -> Self {
        Self::Edge(edge)
    }
}

impl From<bool> for EvalValue {
    #[inline]
    fn from(value: bool) -> Self {
        Self::Scalar(PropertyValue::Bool(value))
    }
}

impl From<i64> for EvalValue {
    #[inline]
    fn from(value: i64) -> Self {
        Self::Scalar(PropertyValue::Int(value))
    }
}

impl From<f64> for EvalValue {
    #[inline]
    fn from(value: f64) -> Self {
        Self::Scalar(PropertyValue::Float(value))
    }
}

impl From<String> for EvalValue {
    #[inline]
    fn from(value: String) -> Self {
        Self::Scalar(PropertyValue::String(value))
    }
}

impl From<&str> for EvalValue {
    #[inline]
    fn from(value: &str) -> Self {
        Self::Scalar(PropertyValue::String(value.to_owned()))
    }
}

fn format_property_map(f: &mut fmt::Formatter<'_>, props: &graph_core::PropertyMap) -> fmt::Result {
    write!(f, "{{")?;
    for (idx, (k, v)) in props.iter().enumerate() {
        if idx > 0 {
            write!(f, ", ")?;
        }
        write!(f, "{k}: {v}")?;
    }
    write!(f, "}}")
}

impl fmt::Display for EvalValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scalar(v) => write!(f, "{v}"),
            Self::Node(n) => {
                write!(f, "(#{}", n.id.as_u64())?;
                for label in &n.labels {
                    write!(f, ":{label}")?;
                }
                if !n.properties.is_empty() {
                    write!(f, " ")?;
                    format_property_map(f, &n.properties)?;
                }
                write!(f, ")")
            }
            Self::Edge(e) => {
                write!(
                    f,
                    "(#{} -[:{} #{}]-> #{}",
                    e.src.as_u64(),
                    e.rel_type,
                    e.id.as_u64(),
                    e.dst.as_u64()
                )?;
                if !e.properties.is_empty() {
                    write!(f, " ")?;
                    format_property_map(f, &e.properties)?;
                }
                write!(f, ")")
            }
            Self::Path { nodes, edges } => {
                write!(f, "Path(")?;
                for (idx, nid) in nodes.iter().enumerate() {
                    if idx > 0 {
                        if let Some(eid) = edges.get(idx - 1) {
                            write!(f, "-[#{}]-", eid.as_u64())?;
                        } else {
                            write!(f, "--")?;
                        }
                    }
                    write!(f, "(#{})", nid.as_u64())?;
                }
                write!(f, ")")
            }
            Self::Map(map) => {
                write!(f, "{{")?;
                for (idx, (k, v)) in map.iter().enumerate() {
                    if idx > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            Self::List(items) => {
                write!(f, "[")?;
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
        }
    }
}

/// Mutation counters recorded during query execution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionStats {
    /// Number of nodes created by `CREATE`.
    pub nodes_created: usize,
    /// Number of edges created by `CREATE`.
    pub edges_created: usize,
    /// Number of property assignments/removals applied by `SET`.
    pub properties_set: usize,
    /// Number of new labels added by `SET`.
    pub labels_added: usize,
    /// Number of nodes deleted by `DELETE` / `DETACH DELETE`.
    pub nodes_deleted: usize,
    /// Number of edges deleted by `DELETE` / `DETACH DELETE`.
    pub edges_deleted: usize,
}

impl ExecutionStats {
    /// Returns `true` if no mutations were recorded.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.nodes_created == 0
            && self.edges_created == 0
            && self.properties_set == 0
            && self.labels_added == 0
            && self.nodes_deleted == 0
            && self.edges_deleted == 0
    }

    /// Adds all counters from `other` into `self`.
    pub fn merge(&mut self, other: &Self) {
        self.nodes_created += other.nodes_created;
        self.edges_created += other.edges_created;
        self.properties_set += other.properties_set;
        self.labels_added += other.labels_added;
        self.nodes_deleted += other.nodes_deleted;
        self.edges_deleted += other.edges_deleted;
    }

    /// Formats a concise human-readable summary of non-zero mutation counters.
    pub fn format_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.nodes_created > 0 {
            parts.push(format!("nodes_created={}", self.nodes_created));
        }
        if self.edges_created > 0 {
            parts.push(format!("edges_created={}", self.edges_created));
        }
        if self.properties_set > 0 {
            parts.push(format!("properties_set={}", self.properties_set));
        }
        if self.labels_added > 0 {
            parts.push(format!("labels_added={}", self.labels_added));
        }
        if self.nodes_deleted > 0 {
            parts.push(format!("nodes_deleted={}", self.nodes_deleted));
        }
        if self.edges_deleted > 0 {
            parts.push(format!("edges_deleted={}", self.edges_deleted));
        }
        parts.join(", ")
    }
}

/// Named query parameter bindings passed into parameterized Cypher queries (`$name`).
///
/// Supports scalars, lists, nested maps (`$batch: [{...}]`), nodes, and relationships.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct QueryParams(BTreeMap<String, EvalValue>);

impl QueryParams {
    /// Creates an empty parameter map.
    #[inline]
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Inserts or replaces a parameter value, accepting any type convertible to [`EvalValue`]
    /// (including [`PropertyValue`], primitives, `Vec<EvalValue>`, or `BTreeMap<String, EvalValue>`).
    #[inline]
    pub fn insert(
        &mut self,
        key: impl Into<String>,
        value: impl Into<EvalValue>,
    ) -> Option<EvalValue> {
        self.0.insert(key.into(), value.into())
    }

    /// Returns a reference to the bound parameter value for `key`, if present.
    #[inline]
    pub fn get(&self, key: &str) -> Option<&EvalValue> {
        self.0.get(key)
    }

    /// Removes and returns the bound parameter value for `key`, if present.
    #[inline]
    pub fn remove(&mut self, key: &str) -> Option<EvalValue> {
        self.0.remove(key)
    }

    /// Returns `true` if `key` is bound in this parameter map.
    #[inline]
    pub fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Returns `true` if no parameters are bound.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of bound parameters.
    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Iterates over `(&String, &EvalValue)` parameter bindings in key order.
    #[inline]
    pub fn iter(&self) -> std::collections::btree_map::Iter<'_, String, EvalValue> {
        self.0.iter()
    }

    /// Iterates over parameter names in key order.
    #[inline]
    pub fn keys(&self) -> std::collections::btree_map::Keys<'_, String, EvalValue> {
        self.0.keys()
    }

    /// Iterates over parameter values in key order.
    #[inline]
    pub fn values(&self) -> std::collections::btree_map::Values<'_, String, EvalValue> {
        self.0.values()
    }

    /// Clears all parameter bindings.
    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Merges all entries from `other` into `self`, overwriting colliding keys.
    #[inline]
    pub fn extend_from(&mut self, other: &Self) {
        for (k, v) in &other.0 {
            self.0.insert(k.clone(), v.clone());
        }
    }

    /// Returns a reference to the underlying map.
    #[inline]
    pub const fn as_map(&self) -> &BTreeMap<String, EvalValue> {
        &self.0
    }

    /// Unwraps the underlying parameter map.
    #[inline]
    pub fn into_inner(self) -> BTreeMap<String, EvalValue> {
        self.0
    }
}

impl From<BTreeMap<String, EvalValue>> for QueryParams {
    #[inline]
    fn from(map: BTreeMap<String, EvalValue>) -> Self {
        Self(map)
    }
}

impl From<BTreeMap<String, PropertyValue>> for QueryParams {
    #[inline]
    fn from(map: BTreeMap<String, PropertyValue>) -> Self {
        Self(
            map.into_iter()
                .map(|(k, v)| (k, EvalValue::Scalar(v)))
                .collect(),
        )
    }
}

impl FromIterator<(String, EvalValue)> for QueryParams {
    #[inline]
    fn from_iter<T: IntoIterator<Item = (String, EvalValue)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl IntoIterator for QueryParams {
    type Item = (String, EvalValue);
    type IntoIter = std::collections::btree_map::IntoIter<String, EvalValue>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a QueryParams {
    type Item = (&'a String, &'a EvalValue);
    type IntoIter = std::collections::btree_map::Iter<'a, String, EvalValue>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Complete result of executing a Cypher query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    /// Projected column names (empty for mutation-only queries without `RETURN`).
    pub columns: Vec<String>,
    /// Result rows matching `columns` order.
    pub rows: Vec<Vec<EvalValue>>,
    /// Mutation counters produced during query execution.
    pub stats: ExecutionStats,
    /// Formatted execution profile tree populated for `PROFILE` queries (or `QueryEngine::profile`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl QueryResult {
    /// Returns the formatted execution profile tree when executed with `PROFILE`.
    #[inline]
    pub fn profile_plan(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// Formats the query result as an aligned ASCII table with row count and mutation summary.
    pub fn format_table(&self) -> String {
        self.format_table_with_stats(&self.stats)
    }

    /// Formats the query result as an aligned ASCII table using explicit mutation `stats`
    /// (zero-clone helper for multi-statement scripts).
    pub fn format_table_with_stats(&self, stats: &ExecutionStats) -> String {
        let mut out = String::new();

        if self.columns.is_empty() {
            if stats.is_empty() {
                out.push_str("(0 rows)");
            } else {
                out.push_str(&format!("OK ({})", stats.format_summary()));
            }
            return out;
        }

        let col_count = self.columns.len();
        let mut widths: Vec<usize> = self.columns.iter().map(|c| c.chars().count()).collect();

        let rendered_rows: Vec<Vec<String>> = self
            .rows
            .iter()
            .map(|row| {
                let mut cells = Vec::with_capacity(col_count);
                for idx in 0..col_count {
                    let text = row
                        .get(idx)
                        .map_or_else(|| "null".to_owned(), ToString::to_string);
                    let w = text.chars().count();
                    if let Some(max_w) = widths.get_mut(idx) {
                        if w > *max_w {
                            *max_w = w;
                        }
                    }
                    cells.push(text);
                }
                cells
            })
            .collect();

        let border = {
            let mut line = String::from("+");
            for &w in &widths {
                line.push('-');
                for _ in 0..w {
                    line.push('-');
                }
                line.push_str("-+");
            }
            line
        };

        out.push_str(&border);
        out.push('\n');

        out.push('|');
        for (idx, col) in self.columns.iter().enumerate() {
            let w = widths.get(idx).copied().unwrap_or(0);
            let pad = w.saturating_sub(col.chars().count());
            out.push(' ');
            out.push_str(col);
            for _ in 0..pad {
                out.push(' ');
            }
            out.push_str(" |");
        }
        out.push('\n');
        out.push_str(&border);
        out.push('\n');

        for row in &rendered_rows {
            out.push('|');
            for (idx, cell) in row.iter().enumerate() {
                let w = widths.get(idx).copied().unwrap_or(0);
                let pad = w.saturating_sub(cell.chars().count());
                out.push(' ');
                out.push_str(cell);
                for _ in 0..pad {
                    out.push(' ');
                }
                out.push_str(" |");
            }
            out.push('\n');
        }

        if !rendered_rows.is_empty() {
            out.push_str(&border);
            out.push('\n');
        }

        let row_word = if self.rows.len() == 1 { "row" } else { "rows" };
        out.push_str(&format!("({} {row_word})", self.rows.len()));
        if !stats.is_empty() {
            out.push_str(&format!(" [{}]", stats.format_summary()));
        }

        out
    }
}
