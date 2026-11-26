use serde::{Deserialize, Serialize};
use std::fmt;

/// Dense, monotonically increasing identifier for a node in the property graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeId(pub u64);

impl NodeId {
    /// Creates a new `NodeId`.
    #[inline]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the underlying `u64` identifier.
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl From<u64> for NodeId {
    #[inline]
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<NodeId> for u64 {
    #[inline]
    fn from(value: NodeId) -> Self {
        value.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({})", self.0)
    }
}

/// Dense, monotonically increasing identifier for an edge in the property graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EdgeId(pub u64);

impl EdgeId {
    /// Creates a new `EdgeId`.
    #[inline]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the underlying `u64` identifier.
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl From<u64> for EdgeId {
    #[inline]
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<EdgeId> for u64 {
    #[inline]
    fn from(value: EdgeId) -> Self {
        value.0
    }
}

impl fmt::Display for EdgeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EdgeId({})", self.0)
    }
}

/// Traversal direction relative to a source node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    /// Follow edges where the current node is `src`.
    Outgoing,
    /// Follow edges where the current node is `dst`.
    Incoming,
    /// Follow incident edges in either direction.
    Both,
}

impl Direction {
    /// Returns the opposite direction (`Both` remains `Both`).
    #[inline]
    pub const fn reverse(self) -> Self {
        match self {
            Self::Outgoing => Self::Incoming,
            Self::Incoming => Self::Outgoing,
            Self::Both => Self::Both,
        }
    }
}

/// Compact adjacency entry referencing an incident edge and adjacent node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AdjEntry {
    /// Identifier of the incident edge.
    pub edge_id: EdgeId,
    /// Identifier of the adjacent node on the other end of the edge.
    pub neighbor_id: NodeId,
    /// Orientation of the edge relative to the queried node (`Outgoing` or `Incoming`).
    pub direction: Direction,
}

impl AdjEntry {
    /// Creates a new adjacency entry.
    #[inline]
    pub const fn new(edge_id: EdgeId, neighbor_id: NodeId, direction: Direction) -> Self {
        Self {
            edge_id,
            neighbor_id,
            direction,
        }
    }
}
