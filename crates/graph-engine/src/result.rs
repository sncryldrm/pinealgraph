//! Query execution result types, runtime values, execution statistics, and ASCII table formatting.

use graph_core::{Edge, EdgeId, Node, NodeId, PropertyValue};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt;

/// Runtime value produced by Cypher expression evaluation and returned in query result cells.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EvalValue {
    /// Scalar or list property value (including `PropertyValue::Null`).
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
}

impl EvalValue {
    /// Convenience constant-like constructor for Cypher `null`.
    #[inline]
    pub const fn null() -> Self {
        Self::Scalar(PropertyValue::Null)
    }

    /// Returns `true` if this value is `EvalValue::Scalar(PropertyValue::Null)`.
    #[inline]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Scalar(PropertyValue::Null))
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
            _ => Some(false),
        }
    }

    /// Deterministic total ordering used by `ORDER BY`.
    ///
    /// Type precedence follows Cypher conventions: `Node < Relationship < Path < Scalar`.
    pub fn cmp_order_by(&self, other: &Self) -> Ordering {
        let rank = |v: &Self| -> u8 {
            match v {
                Self::Node(_) => 0,
                Self::Edge(_) => 1,
                Self::Path { .. } => 2,
                Self::Scalar(_) => 3,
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
            (Self::Scalar(a), Self::Scalar(b)) => a.cmp_order_by(b),
            _ => Ordering::Equal,
        }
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

fn format_property_map(
    f: &mut fmt::Formatter<'_>,
    props: &graph_core::PropertyMap,
) -> fmt::Result {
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

/// Complete result of executing a Cypher query.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    /// Projected column names (empty for mutation-only queries without `RETURN`).
    pub columns: Vec<String>,
    /// Result rows matching `columns` order.
    pub rows: Vec<Vec<EvalValue>>,
    /// Mutation counters produced during query execution.
    pub stats: ExecutionStats,
}

impl QueryResult {
    /// Formats the query result as an aligned ASCII table with row count and mutation summary.
    pub fn format_table(&self) -> String {
        let mut out = String::new();

        if self.columns.is_empty() {
            if self.stats.is_empty() {
                out.push_str("(0 rows)");
            } else {
                out.push_str(&format!("OK ({})", self.stats.format_summary()));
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
        if !self.stats.is_empty() {
            out.push_str(&format!(" [{}]", self.stats.format_summary()));
        }

        out
    }
}
