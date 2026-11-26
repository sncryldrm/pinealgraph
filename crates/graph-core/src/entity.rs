use crate::id::{EdgeId, NodeId};
use crate::value::{PropertyMap, PropertyValue};
use serde::{Deserialize, Serialize};

/// A property graph node identified by a dense `NodeId`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    /// Unique dense node identifier.
    pub id: NodeId,
    /// Labels attached to this node (e.g., `"Person"`, `"Company"`).
    pub labels: Vec<String>,
    /// Key-value properties attached to this node.
    pub properties: PropertyMap,
}

impl Node {
    /// Creates a new `Node` with deduplicated labels preserving order.
    pub fn new(id: NodeId, labels: Vec<String>, properties: PropertyMap) -> Self {
        let mut deduped = Vec::with_capacity(labels.len());
        for label in labels {
            if !deduped.iter().any(|existing| existing == &label) {
                deduped.push(label);
            }
        }
        Self {
            id,
            labels: deduped,
            properties,
        }
    }

    /// Returns `true` if the node carries the given label.
    #[inline]
    pub fn has_label(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }

    /// Returns a reference to the property value for `key`, if present.
    #[inline]
    pub fn property(&self, key: &str) -> Option<&PropertyValue> {
        self.properties.get(key)
    }
}

/// A directed property graph edge connecting `src` to `dst`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    /// Unique dense edge identifier.
    pub id: EdgeId,
    /// Source node identifier.
    pub src: NodeId,
    /// Destination node identifier.
    pub dst: NodeId,
    /// Relationship type (e.g., `"KNOWS"`, `"WORKS_AT"`).
    pub rel_type: String,
    /// Key-value properties attached to this edge.
    pub properties: PropertyMap,
}

impl Edge {
    /// Creates a new `Edge`.
    pub fn new(
        id: EdgeId,
        src: NodeId,
        dst: NodeId,
        rel_type: String,
        properties: PropertyMap,
    ) -> Self {
        Self {
            id,
            src,
            dst,
            rel_type,
            properties,
        }
    }

    /// Returns a reference to the property value for `key`, if present.
    #[inline]
    pub fn property(&self, key: &str) -> Option<&PropertyValue> {
        self.properties.get(key)
    }

    /// Given one endpoint of the edge, returns the opposite endpoint.
    #[inline]
    pub fn other_node(&self, node: NodeId) -> Option<NodeId> {
        if self.src == node {
            Some(self.dst)
        } else if self.dst == node {
            Some(self.src)
        } else {
            None
        }
    }
}
