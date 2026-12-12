//! Abstract Syntax Tree (AST) definitions for the supported Cypher subset.

use graph_core::{Direction, PropertyValue};
use serde::{Deserialize, Serialize};

/// A parsed Cypher query consisting of one or more sequential clauses,
/// optionally prefixed with `EXPLAIN` or `PROFILE` and/or chained with `UNION [ALL]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Query {
    /// Whether the query was prefixed with `EXPLAIN`.
    pub explain: bool,
    /// Whether the query was prefixed with `PROFILE`.
    pub profile: bool,
    /// Ordered list of clauses making up the query (or first `UNION` branch).
    pub clauses: Vec<Clause>,
    /// Optional chained `UNION` or `UNION ALL` branch.
    pub union: Option<Box<UnionBranch>>,
}

/// A chained `UNION` or `UNION ALL` branch attached to a [`Query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnionBranch {
    /// `true` for `UNION ALL` (keeps duplicates), `false` for `UNION` (deduplicates).
    pub all: bool,
    /// Subsequent query branch (which may itself chain further `UNION` branches).
    pub query: Query,
}

/// Top-level Cypher clause supported by the parser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Clause {
    /// `CREATE <pattern>, ...`
    Create(Vec<Pattern>),
    /// `[OPTIONAL] MATCH <pattern>, ... [WHERE <expr>]`
    Match {
        /// `true` for `OPTIONAL MATCH`, `false` for mandatory `MATCH`.
        optional: bool,
        /// One or more comma-separated graph patterns.
        patterns: Vec<Pattern>,
        /// Optional `WHERE` filter predicate attached to this `MATCH`.
        where_clause: Option<Expr>,
    },
    /// `WITH [DISTINCT] <items> [ORDER BY ...] [SKIP <expr>] [LIMIT <expr>] [WHERE <expr>]`
    With(WithClause),
    /// `UNWIND <expr> AS <alias>`
    Unwind {
        /// List expression to expand into rows.
        expr: Expr,
        /// Variable name bound to each unwound list element.
        alias: String,
    },
    /// `MERGE <pattern> [ON CREATE SET ...] [ON MATCH SET ...]`
    Merge {
        /// Graph pattern to match or create.
        pattern: Pattern,
        /// Updates applied when the pattern is newly created.
        on_create: Vec<SetItem>,
        /// Updates applied when the pattern matched existing graph elements.
        on_match: Vec<SetItem>,
    },
    /// `SET <item>, ...`
    Set(Vec<SetItem>),
    /// `REMOVE <item>, ...`
    Remove(Vec<RemoveItem>),
    /// `[DETACH] DELETE <expr>, ...`
    Delete {
        /// `true` for `DETACH DELETE`, `false` for plain `DELETE`.
        detach: bool,
        /// Expressions identifying nodes or edges to delete.
        exprs: Vec<Expr>,
    },
    /// `RETURN [DISTINCT] <items> [ORDER BY ...] [SKIP <expr>] [LIMIT <expr>]`
    Return(ReturnClause),
    /// `CREATE [RANGE] INDEX [name] [IF NOT EXISTS] FOR (n:Label) ON (n.prop)`
    CreateIndex {
        /// Whether this is an exact-match or ordered range index.
        kind: IndexKind,
        /// Optional explicit index name.
        #[serde(default)]
        name: Option<String>,
        /// Node label being indexed.
        label: String,
        /// Property key being indexed.
        property: String,
        /// Whether `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// `DROP [RANGE] INDEX [name] [IF EXISTS] FOR (n:Label) ON (n.prop)`
    DropIndex {
        /// Whether this is an exact-match or ordered range index.
        kind: IndexKind,
        /// Node label whose index is being dropped.
        label: String,
        /// Property key whose index is being dropped.
        property: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// `DROP INDEX <name> [IF EXISTS]`
    DropNamedIndex {
        /// Registered index name to drop.
        name: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// `CREATE CONSTRAINT [name] [IF NOT EXISTS] FOR (n:Label) REQUIRE n.prop IS UNIQUE`
    CreateConstraint {
        /// Node label constrained for uniqueness.
        label: String,
        /// Property key required to be unique per label.
        property: String,
        /// Whether `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// `DROP CONSTRAINT [name] [IF EXISTS] FOR (n:Label) REQUIRE n.prop IS UNIQUE`
    DropConstraint {
        /// Node label whose constraint is being dropped.
        label: String,
        /// Property key whose constraint is being dropped.
        property: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// `FOREACH (<variable> IN <list> | <updating_clauses...>)`
    Foreach {
        /// Loop variable bound to each element of `list`.
        variable: String,
        /// List expression to iterate over.
        list: Expr,
        /// One or more updating clauses (`CREATE`, `MERGE`, `SET`, `REMOVE`, `[DETACH] DELETE`, or nested `FOREACH`).
        mutations: Vec<Clause>,
    },
    /// `CALL { <subquery> }`
    CallSubquery(Box<Query>),
    /// `CALL <proc.name>(<args...>) [YIELD (* | item [AS alias], ...) [WHERE <expr>]]`
    CallProcedure {
        /// Dot-separated procedure name (e.g. `"algo.pageRank"`, `"db.stats"`).
        name: String,
        /// Positional argument expressions.
        args: Vec<Expr>,
        /// Explicitly yielded procedure columns (empty when `YIELD` is omitted or `yield_all` is `true`).
        yield_items: Vec<YieldItem>,
        /// `true` when `YIELD *` was supplied.
        yield_all: bool,
        /// Optional `WHERE` predicate filtering yielded rows.
        where_clause: Option<Expr>,
    },
    /// `SHOW INDEXES`, `SHOW CONSTRAINTS`, `SHOW LABELS`, or `SHOW RELATIONSHIP TYPES`
    Show(ShowKind),
    /// `SHOW TRANSACTIONS [ids...] [YIELD (* | item [AS alias], ...) [WHERE <expr>]]`
    ShowTransactions {
        /// Optional transaction ID filter expressions.
        ids: Vec<Expr>,
        /// Explicitly yielded columns (empty when `YIELD` is omitted or `yield_all` is `true`).
        yield_items: Vec<YieldItem>,
        /// `true` when `YIELD *` was supplied.
        yield_all: bool,
        /// Optional `WHERE` filter predicate on yielded rows.
        where_clause: Option<Expr>,
    },
    /// `TERMINATE TRANSACTIONS <ids...> [YIELD (* | item [AS alias], ...) [WHERE <expr>]]`
    TerminateTransactions {
        /// One or more transaction ID expressions to terminate.
        ids: Vec<Expr>,
        /// Explicitly yielded columns (empty when `YIELD` is omitted or `yield_all` is `true`).
        yield_items: Vec<YieldItem>,
        /// `true` when `YIELD *` was supplied.
        yield_all: bool,
        /// Optional `WHERE` filter predicate on yielded rows.
        where_clause: Option<Expr>,
    },
    /// `BEGIN [TRANSACTION]`
    BeginTransaction,
    /// `COMMIT [TRANSACTION]`
    CommitTransaction,
    /// `ROLLBACK [TRANSACTION]`
    RollbackTransaction,
}

/// Kind of secondary property index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IndexKind {
    /// Exact-match (equality) property index (`CREATE INDEX ...`).
    Exact,
    /// Ordered range property index (`CREATE RANGE INDEX ...`).
    Range,
}

/// A single output column projected by a `CALL ... YIELD` procedure clause.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct YieldItem {
    /// Procedure output column name.
    pub name: String,
    /// Optional local variable alias (`AS alias`).
    pub alias: Option<String>,
}

/// Introspection target for a `SHOW` metadata clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShowKind {
    /// `SHOW INDEXES`
    Indexes,
    /// `SHOW LABELS`
    Labels,
    /// `SHOW RELATIONSHIP TYPES`
    RelationshipTypes,
    /// `SHOW CONSTRAINTS`
    Constraints,
}

/// Shortest-path search mode wrapping a graph [`Pattern`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ShortestPathMode {
    /// `shortestPath(...)`: returns a single shortest path between endpoints.
    Single,
    /// `allShortestPaths(...)`: returns all shortest paths of minimal length between endpoints.
    All,
}

/// A graph path pattern with an optional path variable, optional `shortestPath(...)` /
/// `allShortestPaths(...)` modifier, a starting node, and zero or more hops.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pattern {
    /// Optional path variable binding (e.g. `p` in `p = (a)-[:KNOWS*1..3]->(b)`).
    pub path_var: Option<String>,
    /// Optional shortest-path wrapper (`shortestPath(...)` or `allShortestPaths(...)`).
    pub shortest_path: Option<ShortestPathMode>,
    /// Starting node pattern.
    pub start: NodePattern,
    /// Sequence of `(relationship, next_node)` hops extending from `start`.
    pub segments: Vec<(RelPattern, NodePattern)>,
}

/// A node pattern `(variable:Label1:Label2|Label3 { key: expr, ... })`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodePattern {
    /// Optional variable name bound to the matched or created node.
    pub variable: Option<String>,
    /// Zero or more conjunctive labels required on (or attached to) the node (`:A:B`).
    pub labels: Vec<String>,
    /// Zero or more disjunctive label groups (`:A|B`), each satisfied when the node has any label in the group.
    #[serde(default)]
    pub label_disjunctions: Vec<Vec<String>>,
    /// Inline property predicates (for `MATCH`/`MERGE`) or initial properties (for `CREATE`).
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

/// A single update inside a `SET` clause (or `ON CREATE SET` / `ON MATCH SET`).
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
    /// `var += expr` (merges map properties onto the target entity).
    MergeProperties {
        /// Target entity variable name.
        variable: String,
        /// Map expression whose entries are merged onto the entity.
        value: Expr,
    },
    /// `var = expr` (replaces all properties on the target entity).
    ReplaceProperties {
        /// Target entity variable name.
        variable: String,
        /// Map expression replacing the entity's properties.
        value: Expr,
    },
}

/// A single removal operation inside a `REMOVE` clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RemoveItem {
    /// `REMOVE var.prop`
    Property {
        /// Target entity variable name.
        variable: String,
        /// Property key to remove.
        property: String,
    },
    /// `REMOVE var:Label`
    Label {
        /// Target node variable name.
        variable: String,
        /// Label to remove from the node.
        label: String,
    },
}

/// Pipeline projection, deduplication, ordering, pagination, and post-filter specification for `WITH`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WithClause {
    /// Whether `DISTINCT` deduplication was requested.
    pub distinct: bool,
    /// One or more projected expressions (including `*` as [`Expr::Wildcard`]).
    pub items: Vec<ReturnItem>,
    /// Optional `ORDER BY` sort keys.
    pub order_by: Vec<OrderByItem>,
    /// Optional `SKIP` row offset expression.
    pub skip: Option<Expr>,
    /// Optional `LIMIT` row count expression.
    pub limit: Option<Expr>,
    /// Optional `WHERE` predicate applied after projection/aggregation.
    pub where_clause: Option<Expr>,
}

/// Projection, deduplication, ordering, and pagination specification for `RETURN`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReturnClause {
    /// Whether `DISTINCT` deduplication was requested.
    pub distinct: bool,
    /// One or more projected expressions (including `*` as [`Expr::Wildcard`]).
    pub items: Vec<ReturnItem>,
    /// Optional `ORDER BY` sort keys.
    pub order_by: Vec<OrderByItem>,
    /// Optional `SKIP` row offset expression.
    pub skip: Option<Expr>,
    /// Optional `LIMIT` row count expression.
    pub limit: Option<Expr>,
}

/// A single projected column inside `RETURN` or `WITH`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReturnItem {
    /// Projected expression (or [`Expr::Wildcard`] for `*`).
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
    /// Ascending order (`ASC`, `ASCENDING`, or omitted).
    Asc,
    /// Descending order (`DESC` or `DESCENDING`).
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
    /// Regular expression match `=~`.
    RegexMatch,
    /// List membership `IN`.
    In,
    /// Substring containment `CONTAINS`.
    Contains,
    /// Prefix match `STARTS WITH`.
    StartsWith,
    /// Suffix match `ENDS WITH`.
    EndsWith,
    /// Addition or string/list concatenation `+`.
    Add,
    /// Subtraction `-`.
    Sub,
    /// Multiplication `*`.
    Mul,
    /// Division `/`.
    Div,
    /// Modulo `%`.
    Mod,
    /// Exponentiation `^`.
    Pow,
}

/// A single entry inside a map projection (`expr { .prop, key: val, .* }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MapProjectionItem {
    /// Property shorthand (`.prop`), projecting `expr.prop` under key `"prop"`.
    Property(String),
    /// Explicit computed key-value entry (`key: expr`).
    Entry {
        /// Output map key name.
        key: String,
        /// Value expression for this key.
        value: Expr,
    },
    /// Wildcard (`.*`), including all properties from the base entity or map.
    AllProperties,
}

/// Quantifier kind for a Cypher list predicate expression (`ALL`, `ANY`, `NONE`, `SINGLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ListPredicateKind {
    /// `ALL(x IN list WHERE predicate)`
    All,
    /// `ANY(x IN list WHERE predicate)`
    Any,
    /// `NONE(x IN list WHERE predicate)`
    None,
    /// `SINGLE(x IN list WHERE predicate)`
    Single,
}

/// Cypher expression AST node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    /// Constant scalar literal (`null`, bool, int, float, string).
    Literal(PropertyValue),
    /// Query parameter reference (`$name`, `$min_age`, `` $`quoted param` ``).
    Parameter(String),
    /// Bound variable reference.
    Variable(String),
    /// Projection wildcard `*` (valid inside `RETURN *` and `WITH *`).
    Wildcard,
    /// Property access (`expr.key`).
    Property {
        /// Target entity or map expression.
        expr: Box<Expr>,
        /// Property key name.
        key: String,
    },
    /// List literal (`[e1, e2, ...]`).
    List(Vec<Expr>),
    /// First-class map literal (`{k1: e1, k2: e2, ...}`).
    Map(Vec<(String, Expr)>),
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
    /// List or map element subscript (`expr[index]`).
    Index {
        /// Target list or map expression.
        expr: Box<Expr>,
        /// Index or key expression.
        index: Box<Expr>,
    },
    /// List slice (`expr[start..end]`, `expr[..end]`, `expr[start..]`, `expr[..]`).
    Slice {
        /// Target list expression.
        expr: Box<Expr>,
        /// Optional inclusive start index expression.
        start: Option<Box<Expr>>,
        /// Optional exclusive end index expression.
        end: Option<Box<Expr>>,
    },
    /// Conditional `CASE [operand] WHEN ... THEN ... [ELSE ...] END` expression.
    Case {
        /// Optional simple-CASE test operand (`None` for searched `CASE WHEN ...`).
        operand: Option<Box<Expr>>,
        /// One or more `(when_expr, then_expr)` branches.
        when_clauses: Vec<(Expr, Expr)>,
        /// Optional `ELSE` fallback expression.
        else_expr: Option<Box<Expr>>,
    },
    /// List comprehension (`[x IN list [WHERE filter] [| map]]`).
    ListComprehension {
        /// Loop variable bound to each element of `list`.
        variable: String,
        /// Source list expression.
        list: Box<Expr>,
        /// Optional `WHERE` filter predicate.
        filter: Option<Box<Expr>>,
        /// Optional `|` projection expression.
        map: Option<Box<Expr>>,
    },
    /// Quantified list predicate (`ALL`/`ANY`/`NONE`/`SINGLE(x IN list WHERE predicate)`).
    ListPredicate {
        /// Quantifier kind.
        kind: ListPredicateKind,
        /// Loop variable bound to each element of `list`.
        variable: String,
        /// Source list expression.
        list: Box<Expr>,
        /// Boolean predicate evaluated per element.
        predicate: Box<Expr>,
    },
    /// List reduction (`REDUCE(acc = init, x IN list | expr)`).
    Reduce {
        /// Accumulator variable name.
        accumulator: String,
        /// Initial value expression for the accumulator.
        init: Box<Expr>,
        /// Loop variable bound to each element of `list`.
        variable: String,
        /// Source list expression.
        list: Box<Expr>,
        /// Step expression evaluated per element to produce the next accumulator value.
        expr: Box<Expr>,
    },
    /// Map projection (`expr { .prop, key: val, .* }`).
    MapProjection {
        /// Base entity or map expression being projected.
        expr: Box<Expr>,
        /// Projection items evaluated against `expr`.
        items: Vec<MapProjectionItem>,
    },
    /// Pattern existence predicate (`EXISTS((a)-[:KNOWS]->(b))`).
    ExistsPattern(Box<Pattern>),
    /// Expression existence predicate (`EXISTS(n.prop)`).
    ExistsExpr(Box<Expr>),
    /// Subquery existence predicate (`EXISTS { <query> }` or `EXISTS { <pattern> [WHERE <expr>] }`).
    ExistsSubquery(Box<Query>),
    /// Subquery row-counting expression (`COUNT { <query> }` or `COUNT { <pattern> [WHERE <expr>] }`).
    CountSubquery(Box<Query>),
    /// Subquery list-collecting expression (`COLLECT { <query> }`).
    CollectSubquery(Box<Query>),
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
