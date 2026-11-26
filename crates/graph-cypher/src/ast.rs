//! Abstract Syntax Tree (AST) definitions for the supported Cypher subset.

use graph_core::{Direction, PropertyValue};
use serde::{Deserialize, Serialize};

/// A parsed Cypher query consisting of one or more sequential clauses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Query {
    /// Ordered list of clauses making up the query.
    pub clauses: Vec<Clause>,
}

/// Top-level Cypher clause supported by the parser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Clause {
    /// `CREATE <pattern>, ...`
    Create(Vec<Pattern>),
    /// `MATCH <pattern>, ... [WHERE <expr>]`
    Match {
        /// One or more comma-separated graph patterns.
        patterns: Vec<Pattern>,
        /// Optional `WHERE` filter predicate attached to this `MATCH`.
        where_clause: Option<Expr>,
    },
    /// `SET <item>, ...`
    Set(Vec<SetItem>),
    /// `[DETACH] DELETE <expr>, ...`
    Delete {
        /// `true` for `DETACH DELETE`, `false` for plain `DELETE`.
        detach: bool,
        /// Expressions identifying nodes or edges to delete.
        exprs: Vec<Expr>,
    },
    /// `RETURN [DISTINCT] <items> [ORDER BY ...] [SKIP n] [LIMIT n]`
    Return(ReturnClause),
}

/// A graph path pattern with an optional path variable, a starting node, and zero or more hops.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pattern {
    /// Optional path variable binding (e.g. `p` in `p = (a)-[:KNOWS*1..3]->(b)`).
    pub path_var: Option<String>,
    /// Starting node pattern.
    pub start: NodePattern,
    /// Sequence of `(relationship, next_node)` hops extending from `start`.
    pub segments: Vec<(RelPattern, NodePattern)>,
}

/// A node pattern `(variable:Label1:Label2 { key: expr, ... })`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodePattern {
    /// Optional variable name bound to the matched or created node.
    pub variable: Option<String>,
    /// Zero or more labels required on (or attached to) the node.
    pub labels: Vec<String>,
    /// Inline property predicates (for `MATCH`) or initial properties (for `CREATE`).
    pub properties: Vec<(String, Expr)>,
}

/// A relationship pattern `-[r:TYPE1|TYPE2*min..max { key: expr }]->`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelPattern {
    /// Optional variable name bound to the relationship (or path edge list for variable length).
    pub variable: Option<String>,
    /// Zero or more allowed relationship types (`:A|B` matches either `A` or `B`; empty matches any).
    pub rel_types: Vec<String>,
    /// Traversal direction (`Outgoing`, `Incoming`, or `Both`).
    pub direction: Direction,
    /// Optional variable-length hop specification (`*`, `*2`, `*1..3`, `*..3`, `*2..`).
    pub length: Option<LengthRange>,
    /// Inline property predicates or initial properties.
    pub properties: Vec<(String, Expr)>,
}

/// Hop count bounds for a variable-length relationship pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LengthRange {
    /// Minimum number of hops (inclusive), or `None` if omitted.
    pub min: Option<usize>,
    /// Maximum number of hops (inclusive), or `None` if unbounded.
    pub max: Option<usize>,
}

/// A single update inside a `SET` clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SetItem {
    /// `var.prop = expr`
    Property {
        /// Target variable name.
        variable: String,
        /// Property key to set (setting `null` removes the property).
        property: String,
        /// Value expression to assign.
        value: Expr,
    },
    /// `var:Label`
    AddLabel {
        /// Target node variable name.
        variable: String,
        /// Label to add to the node.
        label: String,
    },
}

/// Projection, deduplication, ordering, and pagination specification for `RETURN`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReturnClause {
    /// Whether `DISTINCT` deduplication was requested.
    pub distinct: bool,
    /// One or more projected expressions.
    pub items: Vec<ReturnItem>,
    /// Optional `ORDER BY` sort keys.
    pub order_by: Vec<OrderByItem>,
    /// Optional `SKIP` row offset.
    pub skip: Option<usize>,
    /// Optional `LIMIT` row count.
    pub limit: Option<usize>,
}

/// A single projected column inside `RETURN`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReturnItem {
    /// Projected expression.
    pub expr: Expr,
    /// Optional explicit output column name (`AS alias`).
    pub alias: Option<String>,
}

/// A single sort specification inside `ORDER BY`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderByItem {
    /// Expression whose value determines sort order.
    pub expr: Expr,
    /// Ascending or descending order (defaults to `SortDirection::Asc`).
    pub direction: SortDirection,
}

/// Sort order for an `ORDER BY` item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SortDirection {
    /// Ascending order (`ASC` or omitted).
    Asc,
    /// Descending order (`DESC`).
    Desc,
}

/// Unary expression operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnaryOp {
    /// Logical negation (`NOT`).
    Not,
    /// Arithmetic negation (`-`).
    Neg,
}

/// Binary expression operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BinaryOp {
    /// Logical `OR`.
    Or,
    /// Logical `XOR`.
    Xor,
    /// Logical `AND`.
    And,
    /// Equality `=`.
    Eq,
    /// Inequality `<>` or `!=`.
    NotEq,
    /// Less than `<`.
    Lt,
    /// Less than or equal `<=`.
    LtEq,
    /// Greater than `>`.
    Gt,
    /// Greater than or equal `>=`.
    GtEq,
    /// List membership `IN`.
    In,
    /// Substring containment `CONTAINS`.
    Contains,
    /// Prefix match `STARTS WITH`.
    StartsWith,
    /// Suffix match `ENDS WITH`.
    EndsWith,
    /// Addition or string concatenation `+`.
    Add,
    /// Subtraction `-`.
    Sub,
    /// Multiplication `*`.
    Mul,
    /// Division `/`.
    Div,
    /// Modulo `%`.
    Mod,
}

/// Cypher expression AST node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    /// Constant scalar literal (`null`, bool, int, float, string).
    Literal(PropertyValue),
    /// Bound variable reference.
    Variable(String),
    /// Property access (`expr.key`).
    Property {
        /// Target entity expression.
        expr: Box<Expr>,
        /// Property key name.
        key: String,
    },
    /// List literal (`[e1, e2, ...]`).
    List(Vec<Expr>),
    /// Unary operation (`NOT expr`, `-expr`).
    Unary {
        /// Unary operator.
        op: UnaryOp,
        /// Operand expression.
        expr: Box<Expr>,
    },
    /// Binary operation (`left op right`).
    Binary {
        /// Left-hand operand.
        left: Box<Expr>,
        /// Binary operator.
        op: BinaryOp,
        /// Right-hand operand.
        right: Box<Expr>,
    },
    /// Null check (`expr IS NULL` or `expr IS NOT NULL`).
    IsNull {
        /// Tested expression.
        expr: Box<Expr>,
        /// `false` for `IS NULL`, `true` for `IS NOT NULL`.
        negated: bool,
    },
    /// Node label predicate (`expr:Label`).
    HasLabel {
        /// Node expression.
        expr: Box<Expr>,
        /// Label to test.
        label: String,
    },
    /// Function or aggregation invocation (`name([DISTINCT] arg1, ...)`).
    FunctionCall {
        /// Function name as written in the query.
        name: String,
        /// Whether `DISTINCT` modifier was supplied inside the call.
        distinct: bool,
        /// Positional argument expressions.
        args: Vec<Expr>,
    },
    /// Special `COUNT(*)` aggregation expression.
    CountStar,
}
