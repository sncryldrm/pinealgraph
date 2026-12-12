use crate::id::{EdgeId, NodeId};
use thiserror::Error;

/// Unified error type shared across storage, parser, planner, and executor crates.
#[derive(Debug, Error)]
pub enum GraphError {
    /// Referenced node does not exist (or was deleted).
    #[error("node not found: {0}")]
    NodeNotFound(NodeId),

    /// Referenced edge does not exist (or was deleted).
    #[error("edge not found: {0}")]
    EdgeNotFound(EdgeId),

    /// Attempted to `DELETE` a node that still has incident edges.
    #[error("cannot delete node {0} because it still has incident edges (use DETACH DELETE)")]
    NodeHasIncidentEdges(NodeId),

    /// Uniqueness constraint violation on `(label, property)`.
    #[error(
        "uniqueness constraint violation on (:{label} {{{property}}}): duplicate value {value}"
    )]
    ConstraintViolation {
        /// Constrained label name.
        label: String,
        /// Constrained property key.
        property: String,
        /// String representation of the colliding property value.
        value: String,
    },

    /// Invalid input or configuration parameter.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Underlying filesystem or I/O error.
    #[error("storage I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Corrupted WAL header or frame detected during recovery.
    #[error("WAL corruption at byte offset {offset}: {reason}")]
    WalCorruption {
        /// Byte offset in the WAL file where corruption was detected.
        offset: u64,
        /// Human-readable description of the validation failure.
        reason: String,
    },

    /// Binary or JSON serialization/deserialization failure.
    #[error("serialization error: {0}")]
    Serialization(String),

    /// Cypher lexical or syntactic error with source coordinates.
    #[error("parse error at line {line}, column {column}: {message}")]
    Parse {
        /// 1-based line number.
        line: usize,
        /// 1-based column number.
        column: usize,
        /// Error description.
        message: String,
    },

    /// Logical/physical query planning or semantic validation error.
    #[error("query planning error: {0}")]
    Planning(String),

    /// Runtime query execution error.
    #[error("query execution error: {0}")]
    Execution(String),

    /// Expression or property type mismatch.
    #[error("type error: {0}")]
    TypeError(String),

    /// Explicit transaction lifecycle or state error.
    #[error("transaction error: {0}")]
    TransactionError(String),
}

/// Convenience `Result` alias parameterized by `GraphError`.
pub type Result<T> = std::result::Result<T, GraphError>;
