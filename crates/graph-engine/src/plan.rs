//! Internal expression IR, logical & physical query plans, and cardinality-aware planner.

use graph_core::{Direction, GraphError, GraphStore, PropertyValue, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Unary operators supported by the query engine expression IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlanUnaryOp {
    /// Boolean negation (`NOT`).
    Not,
    /// Arithmetic negation (`-x`).
    Neg,
    /// Unary plus (`+x`).
    Pos,
}

impl fmt::Display for PlanUnaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Not => write!(f, "NOT"),
            Self::Neg => write!(f, "-"),
            Self::Pos => write!(f, "+"),
        }
    }
}

/// Binary operators supported by the query engine expression IR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlanBinaryOp {
    /// Logical disjunction (`OR`).
    Or,
    /// Logical exclusive disjunction (`XOR`).
    Xor,
    /// Logical conjunction (`AND`).
    And,
    /// Equality (`=`).
    Eq,
    /// Inequality (`<>` / `!=`).
    Neq,
    /// Less than (`<`).
    Lt,
    /// Less than or equal (`<=`).
    Lte,
    /// Greater than (`>`).
    Gt,
    /// Greater than or equal (`>=`).
    Gte,
    /// Addition or string/list concatenation (`+`).
    Add,
    /// Subtraction (`-`).
    Sub,
    /// Multiplication (`*`).
    Mul,
    /// Division (`/`).
    Div,
    /// Modulo (`%`).
    Mod,
    /// List membership (`IN`).
    In,
    /// Substring check (`CONTAINS`).
    Contains,
    /// Prefix check (`STARTS WITH`).
    StartsWith,
    /// Suffix check (`ENDS WITH`).
    EndsWith,
}

impl fmt::Display for PlanBinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sym = match self {
            Self::Or => "OR",
            Self::Xor => "XOR",
            Self::And => "AND",
            Self::Eq => "=",
            Self::Neq => "<>",
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::In => "IN",
            Self::Contains => "CONTAINS",
            Self::StartsWith => "STARTS WITH",
            Self::EndsWith => "ENDS WITH",
        };
        write!(f, "{sym}")
    }
}

/// Engine-internal expression representation decoupled from parser AST details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PlanExpr {
    /// Constant scalar or list literal.
    Literal(PropertyValue),
    /// Reference to a bound variable (node, edge, path, or projected/aggregated alias).
    Variable(String),
    /// Property access (`expr.key`).
    Property {
        /// Target expression expected to evaluate to a node or edge.
        expr: Box<PlanExpr>,
        /// Property key name.
        key: String,
    },
    /// List literal expression (`[e1, e2, ...]`).
    List(Vec<PlanExpr>),
    /// Unary operation.
    Unary {
        /// Operator kind.
        op: PlanUnaryOp,
        /// Operand expression.
        expr: Box<PlanExpr>,
    },
    /// Binary operation.
    Binary {
        /// Left operand.
        left: Box<PlanExpr>,
        /// Operator kind.
        op: PlanBinaryOp,
        /// Right operand.
        right: Box<PlanExpr>,
    },
    /// Nullity check (`IS NULL` or `IS NOT NULL`).
    IsNull {
        /// Operand expression.
        expr: Box<PlanExpr>,
        /// `false` for `IS NULL`, `true` for `IS NOT NULL`.
        negated: bool,
    },
    /// Label predicate (`n:Label`).
    HasLabel {
        /// Target node expression.
        expr: Box<PlanExpr>,
        /// Label name to check.
        label: String,
    },
    /// Function invocation (`id(n)`, `labels(n)`, `type(r)`, `size(x)`, `toLower(s)`, `toUpper(s)`, `count(x)`).
    FunctionCall {
        /// Function name (matched case-insensitively during planning/execution).
        name: String,
        /// Whether `DISTINCT` modifier was specified (e.g., `count(DISTINCT x)`).
        distinct: bool,
        /// Argument expressions.
        args: Vec<PlanExpr>,
    },
    /// `COUNT(*)` aggregate expression.
    CountStar,
}

impl PlanExpr {
    /// Collects all variable names referenced anywhere within this expression.
    pub fn referenced_vars(&self) -> BTreeSet<String> {
        let mut vars = BTreeSet::new();
        self.collect_vars(&mut vars);
        vars
    }

    fn collect_vars(&self, out: &mut BTreeSet<String>) {
        match self {
            Self::Literal(_) | Self::CountStar => {}
            Self::Variable(name) => {
                out.insert(name.clone());
            }
            Self::Property { expr, .. }
            | Self::Unary { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::HasLabel { expr, .. } => expr.collect_vars(out),
            Self::List(items) => {
                for item in items {
                    item.collect_vars(out);
                }
            }
            Self::Binary { left, right, .. } => {
                left.collect_vars(out);
                right.collect_vars(out);
            }
            Self::FunctionCall { args, .. } => {
                for arg in args {
                    arg.collect_vars(out);
                }
            }
        }
    }

    /// Returns `true` if this expression is or contains an aggregate function (`COUNT`).
    pub fn contains_aggregate(&self) -> bool {
        match self {
            Self::CountStar => true,
            Self::FunctionCall { name, args, .. } => {
                name.eq_ignore_ascii_case("count") || args.iter().any(Self::contains_aggregate)
            }
            Self::Literal(_) | Self::Variable(_) => false,
            Self::Property { expr, .. }
            | Self::Unary { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::HasLabel { expr, .. } => expr.contains_aggregate(),
            Self::List(items) => items.iter().any(Self::contains_aggregate),
            Self::Binary { left, right, .. } => {
                left.contains_aggregate() || right.contains_aggregate()
            }
        }
    }

    /// Splits a top-level `AND` tree into individual conjunct predicates.
    pub fn split_conjuncts(&self) -> Vec<Self> {
        let mut out = Vec::new();
        self.push_conjuncts(&mut out);
        out
    }

    fn push_conjuncts(&self, out: &mut Vec<Self>) {
        if let Self::Binary {
            left,
            op: PlanBinaryOp::And,
            right,
        } = self
        {
            left.push_conjuncts(out);
            right.push_conjuncts(out);
        } else {
            out.push(self.clone());
        }
    }

    /// Combines a sequence of predicates with `AND`.
    pub fn and_all(exprs: Vec<Self>) -> Option<Self> {
        let mut iter = exprs.into_iter();
        let first = iter.next()?;
        Some(iter.fold(first, |acc, next| Self::Binary {
            left: Box::new(acc),
            op: PlanBinaryOp::And,
            right: Box::new(next),
        }))
    }

    /// Evaluates constant literal expressions at planning time (for index seeks).
    pub fn try_eval_const(&self) -> Option<PropertyValue> {
        match self {
            Self::Literal(v) => Some(v.clone()),
            Self::Unary {
                op: PlanUnaryOp::Neg,
                expr,
            } => match expr.try_eval_const()? {
                PropertyValue::Int(i) => i.checked_neg().map(PropertyValue::Int),
                PropertyValue::Float(f) => Some(PropertyValue::Float(-f)),
                _ => None,
            },
            Self::Unary {
                op: PlanUnaryOp::Pos,
                expr,
            } => match expr.try_eval_const()? {
                PropertyValue::Int(i) => Some(PropertyValue::Int(i)),
                PropertyValue::Float(f) => Some(PropertyValue::Float(f)),
                _ => None,
            },
            Self::List(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(item.try_eval_const()?);
                }
                Some(PropertyValue::List(vals))
            }
            _ => None,
        }
    }
}

impl fmt::Display for PlanExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(v) => write!(f, "{v}"),
            Self::Variable(name) => write!(f, "{name}"),
            Self::Property { expr, key } => write!(f, "{expr}.{key}"),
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
            Self::Unary { op, expr } => match op {
                PlanUnaryOp::Not => write!(f, "(NOT {expr})"),
                PlanUnaryOp::Neg => write!(f, "(-{expr})"),
                PlanUnaryOp::Pos => write!(f, "(+{expr})"),
            },
            Self::Binary { left, op, right } => write!(f, "({left} {op} {right})"),
            Self::IsNull { expr, negated } => {
                if *negated {
                    write!(f, "({expr} IS NOT NULL)")
                } else {
                    write!(f, "({expr} IS NULL)")
                }
            }
            Self::HasLabel { expr, label } => write!(f, "{expr}:{label}"),
            Self::FunctionCall {
                name,
                distinct,
                args,
            } => {
                write!(f, "{name}(")?;
                if *distinct {
                    write!(f, "DISTINCT ")?;
                }
                for (idx, arg) in args.iter().enumerate() {
                    if idx > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{arg}")?;
                }
                write!(f, ")")
            }
            Self::CountStar => write!(f, "count(*)"),
        }
    }
}

/// Variable-length path hop bounds (`*min..max`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LengthSpec {
    /// Minimum number of hops (Cypher defaults to `1` when omitted).
    pub min: usize,
    /// Optional maximum number of hops (`None` means unbounded up to executor safety limit).
    pub max: Option<usize>,
}

impl LengthSpec {
    /// Creates a new `LengthSpec`.
    #[inline]
    pub const fn new(min: usize, max: Option<usize>) -> Self {
        Self { min, max }
    }
}

/// Node pattern specification used in `MATCH` and `CREATE` logical operators.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeSpec {
    /// Optional user-specified variable binding name.
    pub variable: Option<String>,
    /// Labels attached to the node pattern.
    pub labels: Vec<String>,
    /// Inline property key-expression pairs.
    pub properties: Vec<(String, PlanExpr)>,
}

/// Relationship pattern specification used in `MATCH` and `CREATE` logical operators.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelSpec {
    /// Optional user-specified edge (or edge-list) variable binding name.
    pub variable: Option<String>,
    /// Allowed relationship types (empty matches any relationship type in `MATCH`).
    pub rel_types: Vec<String>,
    /// Traversal direction from the left node to the right node of the pattern segment.
    pub direction: Direction,
    /// Optional variable-length hop bounds.
    pub length: Option<LengthSpec>,
    /// Inline property key-expression pairs.
    pub properties: Vec<(String, PlanExpr)>,
}

/// A connected pattern chain (`[p =] (n0)-[r0]-(n1)-[r1]-(n2)...`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatternSpec {
    /// Optional path variable (`p = ...`).
    pub path_var: Option<String>,
    /// Starting node of the chain.
    pub start: NodeSpec,
    /// Subsequent `(relationship, node)` segments.
    pub segments: Vec<(RelSpec, NodeSpec)>,
}

/// Mutation specification for `SET` clauses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SetSpec {
    /// `var.property = value` (setting `Null` removes the property).
    Property {
        /// Target node or edge variable name.
        variable: String,
        /// Property key name.
        property: String,
        /// Value expression.
        value: PlanExpr,
    },
    /// `var:Label` (adds label to target node).
    AddLabel {
        /// Target node variable name.
        variable: String,
        /// Label to add.
        label: String,
    },
}

/// Single projection item in a `RETURN` clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReturnSpec {
    /// Projected expression.
    pub expr: PlanExpr,
    /// Optional explicit alias (`AS alias`).
    pub alias: Option<String>,
    /// Final column header name.
    pub output_name: String,
}

/// Ordering item in an `ORDER BY` clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SortSpec {
    /// Sort key expression.
    pub expr: PlanExpr,
    /// `true` for `ASC`, `false` for `DESC`.
    pub ascending: bool,
}

/// Aggregate computation inside `PhysicalPlan::Aggregate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AggregateExpr {
    /// `COUNT(*)` — counts all rows in the group.
    CountStar,
    /// `COUNT([DISTINCT] expr)` — counts non-null evaluations of `expr`.
    Count {
        /// Expression to evaluate and count when non-null.
        expr: PlanExpr,
        /// Whether duplicate values are deduplicated per group.
        distinct: bool,
    },
}

impl fmt::Display for AggregateExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CountStar => write!(f, "count(*)"),
            Self::Count { expr, distinct } => {
                if *distinct {
                    write!(f, "count(DISTINCT {expr})")
                } else {
                    write!(f, "count({expr})")
                }
            }
        }
    }
}

/// Metadata describing how to materialize a `p = (...)` path variable after all segments bind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathSegmentRef {
    /// Edge binding variable name (either single edge or variable-length edge list).
    pub edge_var: String,
    /// Target node variable name at the end of this segment in original pattern order.
    pub to_node_var: String,
    /// Whether this segment was expanded in reverse direction during planning.
    pub reversed: bool,
}

/// Logical query plan tree produced by the Cypher frontend or constructed directly in tests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LogicalPlan {
    /// Emits a single empty binding row (seed for standalone `CREATE` / `RETURN`).
    SingleRow,
    /// Graph pattern matching with an optional `WHERE` filter predicate.
    Match {
        /// Upstream plan providing any previously bound variables.
        input: Box<LogicalPlan>,
        /// Patterns to match.
        patterns: Vec<PatternSpec>,
        /// Optional `WHERE` predicate.
        predicate: Option<PlanExpr>,
    },
    /// Graph creation of nodes and relationships.
    Create {
        /// Upstream plan providing bound variables (or `SingleRow`).
        input: Box<LogicalPlan>,
        /// Patterns to create.
        patterns: Vec<PatternSpec>,
    },
    /// Property and label updates.
    Set {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// Mutations to apply per matched row.
        items: Vec<SetSpec>,
    },
    /// Node and/or edge deletion.
    Delete {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// `true` for `DETACH DELETE`, `false` for `DELETE`.
        detach: bool,
        /// Expressions identifying nodes/edges to delete.
        exprs: Vec<PlanExpr>,
    },
    /// `RETURN` projection with optional `DISTINCT`, `ORDER BY`, `SKIP`, and `LIMIT`.
    Project {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// Whether `RETURN DISTINCT` was requested.
        distinct: bool,
        /// Projected return items.
        items: Vec<ReturnSpec>,
        /// Ordering specifications.
        order_by: Vec<SortSpec>,
        /// Optional number of leading rows to skip.
        skip: Option<usize>,
        /// Optional maximum number of rows to emit.
        limit: Option<usize>,
    },
}

/// Physical execution plan tree chosen by the cardinality-aware planner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PhysicalPlan {
    /// Emits one empty binding row.
    SingleRow,
    /// Full scan over all live nodes in the store.
    AllNodesScan {
        /// Variable bound to each scanned node.
        var: String,
    },
    /// Index scan over all live nodes carrying `label`.
    LabelScan {
        /// Variable bound to each scanned node.
        var: String,
        /// Label to scan.
        label: String,
    },
    /// Direct lookup via a secondary `(label, property)` equality index.
    PropertyIndexSeek {
        /// Variable bound to each matching node.
        var: String,
        /// Indexed label.
        label: String,
        /// Indexed property key.
        property: String,
        /// Constant equality target value.
        value: PropertyValue,
    },
    /// Row-level predicate filter.
    Filter {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Filter predicate (only rows evaluating to `Bool(true)` pass).
        predicate: PlanExpr,
    },
    /// Single-hop adjacency expansion from an already-bound node.
    Expand {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Already-bound source node variable.
        from_var: String,
        /// Destination node variable.
        to_var: String,
        /// Optional edge variable binding (may be an internal anonymous name for path/uniqueness tracking).
        edge_var: Option<String>,
        /// Traversal direction relative to `from_var`.
        direction: Direction,
        /// Allowed relationship types (empty matches any type).
        rel_types: Vec<String>,
        /// Required labels on the destination node.
        to_labels: Vec<String>,
        /// `true` if `to_var` is already bound in `input` (cycle/join check).
        target_bound: bool,
        /// Inline edge property equality checks evaluated during expansion.
        edge_properties: Vec<(String, PlanExpr)>,
    },
    /// Variable-length `*min..max` traversal with edge-isomorphism cycle safety.
    VarLengthExpand {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Already-bound source node variable.
        from_var: String,
        /// Destination node variable.
        to_var: String,
        /// Optional binding variable for the traversed edge list.
        edge_list_var: Option<String>,
        /// Traversal direction relative to `from_var`.
        direction: Direction,
        /// Allowed relationship types (empty matches any type).
        rel_types: Vec<String>,
        /// Minimum hop count.
        min_hops: usize,
        /// Optional maximum hop count (`None` uses executor safety limit).
        max_hops: Option<usize>,
        /// Required labels on the destination node.
        to_labels: Vec<String>,
        /// `true` if `to_var` is already bound in `input`.
        target_bound: bool,
        /// Inline edge property checks applied to every traversed hop.
        edge_properties: Vec<(String, PlanExpr)>,
    },
    /// Materializes a named path variable from already-bound nodes and edges.
    BindPath {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Target path variable name.
        path_var: String,
        /// Starting node variable in original pattern order.
        start_var: String,
        /// Ordered path segments in original pattern order.
        segments: Vec<PathSegmentRef>,
    },
    /// Cartesian product joining two independent subplans.
    CartesianProduct {
        /// Left input subplan.
        left: Box<PhysicalPlan>,
        /// Right input subplan.
        right: Box<PhysicalPlan>,
    },
    /// Creates nodes and edges per input row.
    CreateOp {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Patterns to materialize in storage.
        patterns: Vec<PatternSpec>,
    },
    /// Applies property and label mutations per input row.
    SetOp {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Mutations to apply.
        items: Vec<SetSpec>,
    },
    /// Deletes nodes and/or edges referenced by input rows.
    DeleteOp {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// `true` for `DETACH DELETE`, `false` for `DELETE`.
        detach: bool,
        /// Target node/edge expressions.
        exprs: Vec<PlanExpr>,
    },
    /// Evaluates projection expressions and builds output columns.
    Project {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Projection items.
        items: Vec<ReturnSpec>,
    },
    /// Groups rows by `group_by` keys and computes aggregate expressions.
    Aggregate {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// `(binding_name, expr)` grouping keys.
        group_by: Vec<(String, PlanExpr)>,
        /// `(binding_name, aggregate)` aggregate computations.
        aggregates: Vec<(String, AggregateExpr)>,
    },
    /// Deduplicates projected rows while preserving order.
    Distinct {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
    },
    /// Orders rows according to `items`.
    Sort {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Sort key specifications.
        items: Vec<SortSpec>,
    },
    /// Applies `SKIP` and/or `LIMIT` slicing.
    SkipLimit {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Optional number of leading rows to drop.
        skip: Option<usize>,
        /// Optional maximum row count to retain.
        limit: Option<usize>,
    },
}

impl PhysicalPlan {
    /// Produces a human-readable indented tree explanation of this physical plan.
    pub fn explain(&self) -> String {
        let mut out = String::new();
        self.write_explain(&mut out, 0);
        if out.ends_with('\n') {
            out.pop();
        }
        out
    }

    fn write_explain(&self, out: &mut String, depth: usize) {
        let indent = "  ".repeat(depth);
        match self {
            Self::SingleRow => {
                out.push_str(&format!("{indent}SingleRow\n"));
            }
            Self::AllNodesScan { var } => {
                out.push_str(&format!("{indent}AllNodesScan ({var})\n"));
            }
            Self::LabelScan { var, label } => {
                out.push_str(&format!("{indent}LabelScan ({var}:{label})\n"));
            }
            Self::PropertyIndexSeek {
                var,
                label,
                property,
                value,
            } => {
                out.push_str(&format!(
                    "{indent}PropertyIndexSeek ({var}:{label} {{{property} = {value}}})\n"
                ));
            }
            Self::Filter { input, predicate } => {
                out.push_str(&format!("{indent}Filter {predicate}\n"));
                input.write_explain(out, depth + 1);
            }
            Self::Expand {
                input,
                from_var,
                to_var,
                edge_var,
                direction,
                rel_types,
                to_labels,
                target_bound,
                ..
            } => {
                let arrow = format_rel_arrow(*direction, edge_var.as_deref(), rel_types, None);
                let labels = format_labels(to_labels);
                let bound_tag = if *target_bound { " [bound]" } else { "" };
                out.push_str(&format!(
                    "{indent}Expand ({from_var}){arrow}({to_var}{labels}){bound_tag}\n"
                ));
                input.write_explain(out, depth + 1);
            }
            Self::VarLengthExpand {
                input,
                from_var,
                to_var,
                edge_list_var,
                direction,
                rel_types,
                min_hops,
                max_hops,
                to_labels,
                target_bound,
                ..
            } => {
                let arrow = format_rel_arrow(
                    *direction,
                    edge_list_var.as_deref(),
                    rel_types,
                    Some((*min_hops, *max_hops)),
                );
                let labels = format_labels(to_labels);
                let bound_tag = if *target_bound { " [bound]" } else { "" };
                out.push_str(&format!(
                    "{indent}VarLengthExpand ({from_var}){arrow}({to_var}{labels}){bound_tag}\n"
                ));
                input.write_explain(out, depth + 1);
            }
            Self::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                out.push_str(&format!(
                    "{indent}BindPath {path_var} = ({start_var}, {} hops)\n",
                    segments.len()
                ));
                input.write_explain(out, depth + 1);
            }
            Self::CartesianProduct { left, right } => {
                out.push_str(&format!("{indent}CartesianProduct\n"));
                left.write_explain(out, depth + 1);
                right.write_explain(out, depth + 1);
            }
            Self::CreateOp { input, patterns } => {
                out.push_str(&format!(
                    "{indent}CreateOp ({} pattern{})\n",
                    patterns.len(),
                    if patterns.len() == 1 { "" } else { "s" }
                ));
                input.write_explain(out, depth + 1);
            }
            Self::SetOp { input, items } => {
                out.push_str(&format!("{indent}SetOp ({} items)\n", items.len()));
                input.write_explain(out, depth + 1);
            }
            Self::DeleteOp {
                input,
                detach,
                exprs,
            } => {
                let kind = if *detach { "DETACH DELETE" } else { "DELETE" };
                let targets: Vec<String> = exprs.iter().map(ToString::to_string).collect();
                out.push_str(&format!("{indent}DeleteOp {kind} [{}]\n", targets.join(", ")));
                input.write_explain(out, depth + 1);
            }
            Self::Project { input, items } => {
                let cols: Vec<&str> = items.iter().map(|i| i.output_name.as_str()).collect();
                out.push_str(&format!("{indent}Project [{}]\n", cols.join(", ")));
                input.write_explain(out, depth + 1);
            }
            Self::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                let groups: Vec<String> = group_by
                    .iter()
                    .map(|(k, e)| format!("{k}={e}"))
                    .collect();
                let aggs: Vec<String> = aggregates
                    .iter()
                    .map(|(k, a)| format!("{k}={a}"))
                    .collect();
                out.push_str(&format!(
                    "{indent}Aggregate group_by=[{}] aggs=[{}]\n",
                    groups.join(", "),
                    aggs.join(", ")
                ));
                input.write_explain(out, depth + 1);
            }
            Self::Distinct { input } => {
                out.push_str(&format!("{indent}Distinct\n"));
                input.write_explain(out, depth + 1);
            }
            Self::Sort { input, items } => {
                let keys: Vec<String> = items
                    .iter()
                    .map(|s| format!("{} {}", s.expr, if s.ascending { "ASC" } else { "DESC" }))
                    .collect();
                out.push_str(&format!("{indent}Sort [{}]\n", keys.join(", ")));
                input.write_explain(out, depth + 1);
            }
            Self::SkipLimit { input, skip, limit } => {
                out.push_str(&format!(
                    "{indent}SkipLimit skip={skip:?} limit={limit:?}\n"
                ));
                input.write_explain(out, depth + 1);
            }
        }
    }
}

fn format_labels(labels: &[String]) -> String {
    let mut s = String::new();
    for l in labels {
        s.push(':');
        s.push_str(l);
    }
    s
}

fn format_rel_arrow(
    dir: Direction,
    var: Option<&str>,
    rel_types: &[String],
    var_len: Option<(usize, Option<usize>)>,
) -> String {
    let mut inner = String::new();
    if let Some(v) = var {
        if !v.starts_with("__") {
            inner.push_str(v);
        }
    }
    if !rel_types.is_empty() {
        inner.push(':');
        inner.push_str(&rel_types.join("|"));
    }
    if let Some((min, max)) = var_len {
        inner.push('*');
        inner.push_str(&min.to_string());
        inner.push_str("..");
        if let Some(m) = max {
            inner.push_str(&m.to_string());
        }
    }
    let bracket = if inner.is_empty() {
        String::new()
    } else {
        format!("[{inner}]")
    };
    match dir {
        Direction::Outgoing => format!("-{bracket}->"),
        Direction::Incoming => format!("<-{bracket}-"),
        Direction::Both => format!("-{bracket}-"),
    }
}

/// Cardinality-aware logical-to-physical query planner.
#[derive(Debug, Clone, Default)]
pub struct Planner;

impl Planner {
    /// Creates a new `Planner`.
    #[inline]
    pub const fn new() -> Self {
        Self
    }

    /// Compiles a `LogicalPlan` into an optimized `PhysicalPlan` using live cardinality
    /// statistics and secondary index metadata from `store`.
    pub fn plan<S: GraphStore>(&self, store: &S, logical: &LogicalPlan) -> Result<PhysicalPlan> {
        let mut ctx = PlanBuildContext::default();
        let (plan, _bound_vars) = self.plan_node(store, logical, &mut ctx)?;
        Ok(plan)
    }

    fn plan_node<S: GraphStore>(
        &self,
        store: &S,
        logical: &LogicalPlan,
        ctx: &mut PlanBuildContext,
    ) -> Result<(PhysicalPlan, BTreeSet<String>)> {
        match logical {
            LogicalPlan::SingleRow => Ok((PhysicalPlan::SingleRow, BTreeSet::new())),
            LogicalPlan::Match {
                input,
                patterns,
                predicate,
            } => self.plan_match(store, input, patterns, predicate.as_ref(), ctx),
            LogicalPlan::Create { input, patterns } => {
                let (input_plan, mut bound_vars) = self.plan_node(store, input, ctx)?;
                validate_create_patterns(patterns)?;
                for pat in patterns {
                    if let Some(pv) = &pat.path_var {
                        bound_vars.insert(pv.clone());
                    }
                    if let Some(nv) = &pat.start.variable {
                        bound_vars.insert(nv.clone());
                    }
                    for (rel, node) in &pat.segments {
                        if let Some(rv) = &rel.variable {
                            bound_vars.insert(rv.clone());
                        }
                        if let Some(nv) = &node.variable {
                            bound_vars.insert(nv.clone());
                        }
                    }
                }
                Ok((
                    PhysicalPlan::CreateOp {
                        input: Box::new(input_plan),
                        patterns: patterns.clone(),
                    },
                    bound_vars,
                ))
            }
            LogicalPlan::Set { input, items } => {
                let (input_plan, bound_vars) = self.plan_node(store, input, ctx)?;
                Ok((
                    PhysicalPlan::SetOp {
                        input: Box::new(input_plan),
                        items: items.clone(),
                    },
                    bound_vars,
                ))
            }
            LogicalPlan::Delete {
                input,
                detach,
                exprs,
            } => {
                let (input_plan, bound_vars) = self.plan_node(store, input, ctx)?;
                Ok((
                    PhysicalPlan::DeleteOp {
                        input: Box::new(input_plan),
                        detach: *detach,
                        exprs: exprs.clone(),
                    },
                    bound_vars,
                ))
            }
            LogicalPlan::Project {
                input,
                distinct,
                items,
                order_by,
                skip,
                limit,
            } => self.plan_project(
                store,
                input,
                *distinct,
                items,
                order_by,
                *skip,
                *limit,
                ctx,
            ),
        }
    }

    fn plan_match<S: GraphStore>(
        &self,
        store: &S,
        input: &LogicalPlan,
        patterns: &[PatternSpec],
        where_predicate: Option<&PlanExpr>,
        ctx: &mut PlanBuildContext,
    ) -> Result<(PhysicalPlan, BTreeSet<String>)> {
        let (mut current_plan, mut bound_vars) = self.plan_node(store, input, ctx)?;
        let mut is_initial_single_row = matches!(current_plan, PhysicalPlan::SingleRow);

        if patterns.is_empty() {
            if let Some(pred) = where_predicate {
                current_plan = PhysicalPlan::Filter {
                    input: Box::new(current_plan),
                    predicate: pred.clone(),
                };
            }
            return Ok((current_plan, bound_vars));
        }

        // 1. Collect normalized nodes, edges, and inline property predicates across all patterns.
        let mut node_infos: BTreeMap<String, PlannedNodeInfo> = BTreeMap::new();
        let mut edges: Vec<PlannedEdge> = Vec::new();
        let mut path_defs: Vec<PlannedPathDef> = Vec::new();
        let mut remaining_predicates: Vec<PlanExpr> = Vec::new();

        for pattern in patterns {
            let start_var = match &pattern.start.variable {
                Some(v) => v.clone(),
                None => ctx.next_anon_node(),
            };
            register_node_info(
                &mut node_infos,
                &start_var,
                &pattern.start,
                &mut remaining_predicates,
            );

            let mut seg_edge_indices = Vec::with_capacity(pattern.segments.len());
            let mut prev_var = start_var.clone();

            for (rel, next_node) in &pattern.segments {
                let next_var = match &next_node.variable {
                    Some(v) => v.clone(),
                    None => ctx.next_anon_node(),
                };
                register_node_info(
                    &mut node_infos,
                    &next_var,
                    next_node,
                    &mut remaining_predicates,
                );

                // Always assign a binding var when needed for path reconstruction or explicit var.
                let edge_var = match &rel.variable {
                    Some(v) => Some(v.clone()),
                    None if pattern.path_var.is_some() => Some(ctx.next_anon_edge()),
                    None => None,
                };

                let mut dedup_types = Vec::with_capacity(rel.rel_types.len());
                for rt in &rel.rel_types {
                    if !dedup_types.iter().any(|existing| existing == rt) {
                        dedup_types.push(rt.clone());
                    }
                }

                let edge_idx = edges.len();
                edges.push(PlannedEdge {
                    left: prev_var.clone(),
                    right: next_var.clone(),
                    edge_var,
                    direction: rel.direction,
                    rel_types: dedup_types,
                    length: rel.length,
                    properties: rel.properties.clone(),
                    expanded: false,
                    expanded_reversed: false,
                });
                seg_edge_indices.push((edge_idx, next_var.clone()));
                prev_var = next_var;
            }

            if let Some(path_var) = &pattern.path_var {
                path_defs.push(PlannedPathDef {
                    path_var: path_var.clone(),
                    start_var,
                    segments: seg_edge_indices,
                    emitted: false,
                });
            }
        }

        // Split WHERE clause into independent conjuncts for filter pushdown & index seeks.
        if let Some(pred) = where_predicate {
            for conjunct in pred.split_conjuncts() {
                // If the conjunct is a direct `v:Label`, record it on `node_infos` so
                // cardinality-aware anchor selection and `PropertyIndexSeek` can leverage it!
                if let PlanExpr::HasLabel { expr, label } = &conjunct {
                    if let PlanExpr::Variable(v) = expr.as_ref() {
                        if let Some(info) = node_infos.get_mut(v) {
                            if !info.labels.iter().any(|l| l == label) {
                                info.labels.push(label.clone());
                            }
                        }
                    }
                }
                remaining_predicates.push(conjunct);
            }
        }

        // Partition pattern nodes into connected components.
        let components = build_connected_components(&node_infos, &edges);

        // Order components: components sharing already-bound variables first, then lowest anchor cost.
        let mut component_plans: Vec<(bool, usize, Vec<String>)> = components
            .into_iter()
            .map(|nodes| {
                let connects_existing = nodes.iter().any(|n| bound_vars.contains(n));
                let est = if connects_existing {
                    0
                } else {
                    nodes
                        .iter()
                        .map(|n| {
                            estimate_anchor(store, n, &node_infos, &remaining_predicates)
                                .rank_cost()
                        })
                        .min()
                        .unwrap_or(usize::MAX)
                };
                (connects_existing, est, nodes)
            })
            .collect();
        component_plans.sort_by_key(|(connects, est, _)| (!*connects, *est));

        for (_connects_existing, _est, comp_nodes) in component_plans {
            let comp_set: BTreeSet<String> = comp_nodes.iter().cloned().collect();
            let already_bound_in_comp: Vec<String> = comp_nodes
                .iter()
                .filter(|n| bound_vars.contains(*n))
                .cloned()
                .collect();

            let (mut subplan, mut sub_bound, attach_directly) = if !already_bound_in_comp.is_empty()
            {
                // Expand directly on top of the current plan using already-bound variables.
                let mut sb = bound_vars.clone();
                // Push down label checks for already-bound variables that gained labels in this MATCH.
                let mut p = std::mem::replace(&mut current_plan, PhysicalPlan::SingleRow);
                for v in &already_bound_in_comp {
                    if let Some(info) = node_infos.get(v) {
                        for label in &info.labels {
                            remaining_predicates.push(PlanExpr::HasLabel {
                                expr: Box::new(PlanExpr::Variable(v.clone())),
                                label: label.clone(),
                            });
                        }
                    }
                }
                p = pushdown_applicable_filters(p, &sb, &mut remaining_predicates);
                for n in &already_bound_in_comp {
                    sb.insert(n.clone());
                }
                (p, sb, true)
            } else {
                // Choose cardinality-optimal anchor for this new independent component.
                let anchor_choice = select_best_anchor(
                    store,
                    &comp_nodes,
                    &node_infos,
                    &remaining_predicates,
                );
                let anchor_var = anchor_choice.var.clone();
                let mut p = match anchor_choice.scan {
                    AnchorScan::PropertyIndexSeek {
                        label,
                        property,
                        value,
                        consumed_pred_idx,
                    } => {
                        if let Some(idx) = consumed_pred_idx {
                            if idx < remaining_predicates.len() {
                                remaining_predicates.remove(idx);
                            }
                        }
                        // Remove redundant HasLabel for the seek label if present.
                        remove_redundant_has_label(&mut remaining_predicates, &anchor_var, &label);
                        // Ensure any additional labels on anchor_var are checked.
                        add_extra_label_filters(
                            &node_infos,
                            &anchor_var,
                            Some(&label),
                            &mut remaining_predicates,
                        );
                        PhysicalPlan::PropertyIndexSeek {
                            var: anchor_var.clone(),
                            label,
                            property,
                            value,
                        }
                    }
                    AnchorScan::LabelScan { label } => {
                        remove_redundant_has_label(&mut remaining_predicates, &anchor_var, &label);
                        add_extra_label_filters(
                            &node_infos,
                            &anchor_var,
                            Some(&label),
                            &mut remaining_predicates,
                        );
                        PhysicalPlan::LabelScan {
                            var: anchor_var.clone(),
                            label,
                        }
                    }
                    AnchorScan::AllNodesScan => PhysicalPlan::AllNodesScan {
                        var: anchor_var.clone(),
                    },
                };

                let mut sb = BTreeSet::new();
                sb.insert(anchor_var);
                p = pushdown_applicable_filters(p, &sb, &mut remaining_predicates);
                (p, sb, false)
            };

            // Iteratively expand all edges belonging to this connected component.
            loop {
                let next_edge_idx = pick_next_edge(&edges, &comp_set, &sub_bound, &node_infos, store);
                let Some((edge_idx, expand_from_left)) = next_edge_idx else {
                    break;
                };

                let (from_var, to_var, dir) = {
                    let e = &edges[edge_idx];
                    if expand_from_left {
                        (e.left.clone(), e.right.clone(), e.direction)
                    } else {
                        (e.right.clone(), e.left.clone(), e.direction.reverse())
                    }
                };

                let target_bound = sub_bound.contains(&to_var);
                let to_labels = node_infos
                    .get(&to_var)
                    .map(|i| i.labels.clone())
                    .unwrap_or_default();

                // Remove redundant HasLabel predicates for labels enforced directly by Expand.
                for l in &to_labels {
                    remove_redundant_has_label(&mut remaining_predicates, &to_var, l);
                }

                let rel_types = edges[edge_idx].rel_types.clone();
                let edge_var = edges[edge_idx].edge_var.clone();
                let edge_properties = edges[edge_idx].properties.clone();
                let length = edges[edge_idx].length;

                edges[edge_idx].expanded = true;
                edges[edge_idx].expanded_reversed = !expand_from_left;

                subplan = match length {
                    None => PhysicalPlan::Expand {
                        input: Box::new(subplan),
                        from_var,
                        to_var: to_var.clone(),
                        edge_var: edge_var.clone(),
                        direction: dir,
                        rel_types,
                        to_labels,
                        target_bound,
                        edge_properties,
                    },
                    Some(len_spec) => PhysicalPlan::VarLengthExpand {
                        input: Box::new(subplan),
                        from_var,
                        to_var: to_var.clone(),
                        edge_list_var: edge_var.clone(),
                        direction: dir,
                        rel_types,
                        min_hops: len_spec.min,
                        max_hops: len_spec.max,
                        to_labels,
                        target_bound,
                        edge_properties,
                    },
                };

                sub_bound.insert(to_var);
                if let Some(ev) = edge_var {
                    sub_bound.insert(ev);
                }

                // Emit BindPath for any path whose segments are now all expanded.
                for pd in &mut path_defs {
                    if !pd.emitted
                        && sub_bound.contains(&pd.start_var)
                        && pd.segments.iter().all(|(eidx, _)| edges[*eidx].expanded)
                    {
                        let mut seg_refs = Vec::with_capacity(pd.segments.len());
                        for (eidx, next_node) in &pd.segments {
                            let e = &edges[*eidx];
                            if let Some(ev) = &e.edge_var {
                                seg_refs.push(PathSegmentRef {
                                    edge_var: ev.clone(),
                                    to_node_var: next_node.clone(),
                                    reversed: e.expanded_reversed,
                                });
                            }
                        }
                        subplan = PhysicalPlan::BindPath {
                            input: Box::new(subplan),
                            path_var: pd.path_var.clone(),
                            start_var: pd.start_var.clone(),
                            segments: seg_refs,
                        };
                        sub_bound.insert(pd.path_var.clone());
                        pd.emitted = true;
                    }
                }

                // Push down any filters that are now fully bound.
                subplan = pushdown_applicable_filters(subplan, &sub_bound, &mut remaining_predicates);
            }

            // Handle single-node path definitions `p = (a)` if any.
            for pd in &mut path_defs {
                if !pd.emitted && pd.segments.is_empty() && sub_bound.contains(&pd.start_var) {
                    subplan = PhysicalPlan::BindPath {
                        input: Box::new(subplan),
                        path_var: pd.path_var.clone(),
                        start_var: pd.start_var.clone(),
                        segments: Vec::new(),
                    };
                    sub_bound.insert(pd.path_var.clone());
                    pd.emitted = true;
                }
            }

            if attach_directly {
                current_plan = subplan;
                bound_vars.extend(sub_bound);
                is_initial_single_row = false;
            } else if is_initial_single_row {
                current_plan = subplan;
                bound_vars = sub_bound;
                is_initial_single_row = false;
            } else {
                current_plan = PhysicalPlan::CartesianProduct {
                    left: Box::new(current_plan),
                    right: Box::new(subplan),
                };
                bound_vars.extend(sub_bound);
                current_plan =
                    pushdown_applicable_filters(current_plan, &bound_vars, &mut remaining_predicates);
            }
        }

        // Attach any leftover predicates (e.g., constant predicates like `1 = 2`).
        if let Some(rest) = PlanExpr::and_all(remaining_predicates) {
            current_plan = PhysicalPlan::Filter {
                input: Box::new(current_plan),
                predicate: rest,
            };
        }

        Ok((current_plan, bound_vars))
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_project<S: GraphStore>(
        &self,
        store: &S,
        input: &LogicalPlan,
        distinct: bool,
        items: &[ReturnSpec],
        order_by: &[SortSpec],
        skip: Option<usize>,
        limit: Option<usize>,
        ctx: &mut PlanBuildContext,
    ) -> Result<(PhysicalPlan, BTreeSet<String>)> {
        let (mut plan, bound_vars) = self.plan_node(store, input, ctx)?;

        let has_aggregate = items.iter().any(|i| i.expr.contains_aggregate())
            || order_by.iter().any(|s| s.expr.contains_aggregate());

        let (proj_items, sort_items) = if has_aggregate {
            let mut group_by: Vec<(String, PlanExpr)> = Vec::new();
            let mut aggregates: Vec<(String, AggregateExpr)> = Vec::new();
            let mut rewritten_items = Vec::with_capacity(items.len());

            for item in items {
                if item.expr.contains_aggregate() {
                    let rewritten_expr = rewrite_aggregate_expr(
                        &item.expr,
                        &mut group_by,
                        &mut aggregates,
                        ctx,
                    )?;
                    rewritten_items.push(ReturnSpec {
                        expr: rewritten_expr,
                        alias: item.alias.clone(),
                        output_name: item.output_name.clone(),
                    });
                } else {
                    let grp_key = find_or_insert_group_key(&mut group_by, &item.expr, ctx);
                    rewritten_items.push(ReturnSpec {
                        expr: PlanExpr::Variable(grp_key),
                        alias: item.alias.clone(),
                        output_name: item.output_name.clone(),
                    });
                }
            }

            // Collect explicit alias names so ORDER BY can reference them directly.
            let aliases: BTreeSet<String> = items
                .iter()
                .filter_map(|i| i.alias.clone())
                .collect();

            let mut rewritten_sort = Vec::with_capacity(order_by.len());
            for s in order_by {
                let expr = rewrite_sort_after_aggregate(
                    &s.expr,
                    &aliases,
                    &mut group_by,
                    &mut aggregates,
                    ctx,
                )?;
                rewritten_sort.push(SortSpec {
                    expr,
                    ascending: s.ascending,
                });
            }

            plan = PhysicalPlan::Aggregate {
                input: Box::new(plan),
                group_by,
                aggregates,
            };

            (rewritten_items, rewritten_sort)
        } else {
            (items.to_vec(), order_by.to_vec())
        };

        plan = PhysicalPlan::Project {
            input: Box::new(plan),
            items: proj_items,
        };

        if distinct {
            plan = PhysicalPlan::Distinct {
                input: Box::new(plan),
            };
        }

        if !sort_items.is_empty() {
            plan = PhysicalPlan::Sort {
                input: Box::new(plan),
                items: sort_items,
            };
        }

        if skip.is_some() || limit.is_some() {
            plan = PhysicalPlan::SkipLimit {
                input: Box::new(plan),
                skip,
                limit,
            };
        }

        Ok((plan, bound_vars))
    }
}

#[derive(Debug, Default)]
struct PlanBuildContext {
    anon_node_seq: usize,
    anon_edge_seq: usize,
    agg_seq: usize,
    grp_seq: usize,
}

impl PlanBuildContext {
    fn next_anon_node(&mut self) -> String {
        let id = self.anon_node_seq;
        self.anon_node_seq += 1;
        format!("__node_{id}")
    }

    fn next_anon_edge(&mut self) -> String {
        let id = self.anon_edge_seq;
        self.anon_edge_seq += 1;
        format!("__edge_{id}")
    }

    fn next_agg(&mut self) -> String {
        let id = self.agg_seq;
        self.agg_seq += 1;
        format!("__agg_{id}")
    }

    fn next_grp(&mut self) -> String {
        let id = self.grp_seq;
        self.grp_seq += 1;
        format!("__grp_{id}")
    }
}

#[derive(Debug, Default)]
struct PlannedNodeInfo {
    labels: Vec<String>,
}

#[derive(Debug)]
struct PlannedEdge {
    left: String,
    right: String,
    edge_var: Option<String>,
    direction: Direction,
    rel_types: Vec<String>,
    length: Option<LengthSpec>,
    properties: Vec<(String, PlanExpr)>,
    expanded: bool,
    expanded_reversed: bool,
}

#[derive(Debug)]
struct PlannedPathDef {
    path_var: String,
    start_var: String,
    segments: Vec<(usize, String)>,
    emitted: bool,
}

#[derive(Debug)]
enum AnchorScan {
    PropertyIndexSeek {
        label: String,
        property: String,
        value: PropertyValue,
        consumed_pred_idx: Option<usize>,
    },
    LabelScan {
        label: String,
    },
    AllNodesScan,
}

#[derive(Debug)]
struct AnchorCandidate {
    var: String,
    scan: AnchorScan,
    /// Lower tier is strictly preferred: 0 = PropertyIndexSeek, 1 = LabelScan, 2 = AllNodesScan.
    tier: u8,
    /// Estimated rows touched.
    cardinality: usize,
    /// Tie-breaker: higher selectivity (more single-var predicates) lowers rank.
    has_eq_filter: bool,
}

impl AnchorCandidate {
    fn rank_key(&self) -> (u8, usize, bool) {
        (self.tier, self.cardinality, !self.has_eq_filter)
    }

    fn rank_cost(&self) -> usize {
        match self.tier {
            0 => 1,
            1 => self.cardinality.saturating_add(10),
            _ => self.cardinality.saturating_add(1_000_000),
        }
    }
}

fn register_node_info(
    node_infos: &mut BTreeMap<String, PlannedNodeInfo>,
    var: &str,
    spec: &NodeSpec,
    predicates: &mut Vec<PlanExpr>,
) {
    let info = node_infos.entry(var.to_owned()).or_default();
    for label in &spec.labels {
        if !info.labels.iter().any(|l| l == label) {
            info.labels.push(label.clone());
        }
    }
    for (prop_key, prop_expr) in &spec.properties {
        predicates.push(PlanExpr::Binary {
            left: Box::new(PlanExpr::Property {
                expr: Box::new(PlanExpr::Variable(var.to_owned())),
                key: prop_key.clone(),
            }),
            op: PlanBinaryOp::Eq,
            right: Box::new(prop_expr.clone()),
        });
    }
}

fn build_connected_components(
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    edges: &[PlannedEdge],
) -> Vec<Vec<String>> {
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for var in node_infos.keys() {
        adj.entry(var.as_str()).or_default();
    }
    for edge in edges {
        adj.entry(edge.left.as_str())
            .or_default()
            .push(edge.right.as_str());
        adj.entry(edge.right.as_str())
            .or_default()
            .push(edge.left.as_str());
    }

    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut components = Vec::new();

    for var in node_infos.keys() {
        if visited.contains(var.as_str()) {
            continue;
        }
        let mut comp = Vec::new();
        let mut stack = vec![var.as_str()];
        visited.insert(var.as_str());
        while let Some(curr) = stack.pop() {
            comp.push(curr.to_owned());
            if let Some(neighbors) = adj.get(curr) {
                for &n in neighbors {
                    if visited.insert(n) {
                        stack.push(n);
                    }
                }
            }
        }
        comp.sort();
        components.push(comp);
    }

    components
}

fn extract_var_prop_eq(expr: &PlanExpr) -> Option<(&str, &str, PropertyValue)> {
    let PlanExpr::Binary {
        left,
        op: PlanBinaryOp::Eq,
        right,
    } = expr
    else {
        return None;
    };

    if let PlanExpr::Property { expr: target, key } = left.as_ref() {
        if let PlanExpr::Variable(var) = target.as_ref() {
            if let Some(val) = right.try_eval_const() {
                if !val.is_null() {
                    return Some((var.as_str(), key.as_str(), val));
                }
            }
        }
    }

    if let PlanExpr::Property { expr: target, key } = right.as_ref() {
        if let PlanExpr::Variable(var) = target.as_ref() {
            if let Some(val) = left.try_eval_const() {
                if !val.is_null() {
                    return Some((var.as_str(), key.as_str(), val));
                }
            }
        }
    }

    None
}

fn estimate_anchor<S: GraphStore>(
    store: &S,
    var: &str,
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    predicates: &[PlanExpr],
) -> AnchorCandidate {
    let labels = node_infos
        .get(var)
        .map(|i| i.labels.as_slice())
        .unwrap_or(&[]);

    // Collect equality predicates targeting `var`.
    let mut eq_preds: Vec<(usize, &str, PropertyValue)> = Vec::new();
    for (idx, pred) in predicates.iter().enumerate() {
        if let Some((pvar, key, val)) = extract_var_prop_eq(pred) {
            if pvar == var {
                eq_preds.push((idx, key, val));
            }
        }
    }
    let has_eq_filter = !eq_preds.is_empty();

    // 1. Check for secondary PropertyIndexSeek across all `(label, eq_prop)` pairs.
    let mut best_seek: Option<(usize, String, String, PropertyValue, usize)> = None;
    for label in labels {
        let lcount = store.label_count(label);
        for (pred_idx, key, val) in &eq_preds {
            if store.has_property_index(label, key) {
                let replace = match &best_seek {
                    None => true,
                    Some((best_lcount, _, _, _, _)) => lcount < *best_lcount,
                };
                if replace {
                    best_seek = Some((
                        lcount,
                        label.clone(),
                        (*key).to_owned(),
                        val.clone(),
                        *pred_idx,
                    ));
                }
            }
        }
    }

    if let Some((lcount, label, property, value, pred_idx)) = best_seek {
        return AnchorCandidate {
            var: var.to_owned(),
            scan: AnchorScan::PropertyIndexSeek {
                label,
                property,
                value,
                consumed_pred_idx: Some(pred_idx),
            },
            tier: 0,
            cardinality: lcount.min(1),
            has_eq_filter: true,
        };
    }

    // 2. Otherwise pick the label with the smallest `store.label_count(label)`.
    if let Some((best_label, best_count)) = labels
        .iter()
        .map(|l| (l, store.label_count(l)))
        .min_by_key(|(_, count)| *count)
    {
        return AnchorCandidate {
            var: var.to_owned(),
            scan: AnchorScan::LabelScan {
                label: best_label.clone(),
            },
            tier: 1,
            cardinality: best_count,
            has_eq_filter,
        };
    }

    // 3. Fallback: full node scan.
    AnchorCandidate {
        var: var.to_owned(),
        scan: AnchorScan::AllNodesScan,
        tier: 2,
        cardinality: store.node_count(),
        has_eq_filter,
    }
}

fn select_best_anchor<S: GraphStore>(
    store: &S,
    comp_nodes: &[String],
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    predicates: &[PlanExpr],
) -> AnchorCandidate {
    let mut best: Option<AnchorCandidate> = None;
    for var in comp_nodes {
        let candidate = estimate_anchor(store, var, node_infos, predicates);
        let is_better = match &best {
            None => true,
            Some(current) => candidate.rank_key() < current.rank_key(),
        };
        if is_better {
            best = Some(candidate);
        }
    }
    match best {
        Some(c) => c,
        None => AnchorCandidate {
            var: String::new(),
            scan: AnchorScan::AllNodesScan,
            tier: 2,
            cardinality: 0,
            has_eq_filter: false,
        },
    }
}

fn remove_redundant_has_label(predicates: &mut Vec<PlanExpr>, var: &str, label: &str) {
    predicates.retain(|pred| {
        !matches!(
            pred,
            PlanExpr::HasLabel { expr, label: l }
                if l == label && matches!(expr.as_ref(), PlanExpr::Variable(v) if v == var)
        )
    });
}

fn add_extra_label_filters(
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    var: &str,
    already_enforced: Option<&str>,
    predicates: &mut Vec<PlanExpr>,
) {
    if let Some(info) = node_infos.get(var) {
        for label in &info.labels {
            if already_enforced == Some(label.as_str()) {
                continue;
            }
            let has_label_expr = PlanExpr::HasLabel {
                expr: Box::new(PlanExpr::Variable(var.to_owned())),
                label: label.clone(),
            };
            if !predicates.iter().any(|p| p == &has_label_expr) {
                predicates.push(has_label_expr);
            }
        }
    }
}

fn pushdown_applicable_filters(
    plan: PhysicalPlan,
    bound_vars: &BTreeSet<String>,
    remaining_predicates: &mut Vec<PlanExpr>,
) -> PhysicalPlan {
    let mut pushed = Vec::new();
    let mut kept = Vec::new();

    for pred in remaining_predicates.drain(..) {
        let vars = pred.referenced_vars();
        if !vars.is_empty() && vars.iter().all(|v| bound_vars.contains(v)) {
            pushed.push(pred);
        } else {
            kept.push(pred);
        }
    }

    *remaining_predicates = kept;

    match PlanExpr::and_all(pushed) {
        Some(predicate) => PhysicalPlan::Filter {
            input: Box::new(plan),
            predicate,
        },
        None => plan,
    }
}

fn pick_next_edge<S: GraphStore>(
    edges: &[PlannedEdge],
    comp_set: &BTreeSet<String>,
    bound_vars: &BTreeSet<String>,
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    store: &S,
) -> Option<(usize, bool)> {
    let mut best: Option<((u8, u8, usize), usize, bool)> = None;

    for (idx, edge) in edges.iter().enumerate() {
        if edge.expanded || !comp_set.contains(&edge.left) || !comp_set.contains(&edge.right) {
            continue;
        }
        let left_bound = bound_vars.contains(&edge.left);
        let right_bound = bound_vars.contains(&edge.right);
        if !left_bound && !right_bound {
            continue;
        }

        let (expand_from_left, target_var, both_bound) = if left_bound && right_bound {
            (true, &edge.right, true)
        } else if left_bound {
            (true, &edge.right, false)
        } else {
            (false, &edge.left, false)
        };

        // Prefer: (1) fixed-length over var-length, (2) cycle-closing edges (both bound),
        // (3) targets with smaller label cardinality.
        let is_var_len = u8::from(edge.length.is_some());
        let not_cycle_close = u8::from(!both_bound);
        let target_card = node_infos
            .get(target_var)
            .and_then(|info| {
                info.labels
                    .iter()
                    .map(|l| store.label_count(l))
                    .min()
            })
            .unwrap_or_else(|| store.node_count());

        let score = (is_var_len, not_cycle_close, target_card);
        let better = match best {
            None => true,
            Some((best_score, _, _)) => score < best_score,
        };
        if better {
            best = Some((score, idx, expand_from_left));
        }
    }

    best.map(|(_, idx, from_left)| (idx, from_left))
}

fn validate_create_patterns(patterns: &[PatternSpec]) -> Result<()> {
    for pat in patterns {
        for (rel, _node) in &pat.segments {
            if rel.direction == Direction::Both {
                return Err(GraphError::Planning(
                    "CREATE relationships must be directed (`->` or `<-`)".to_owned(),
                ));
            }
            if rel.length.is_some() {
                return Err(GraphError::Planning(
                    "variable-length relationships are not allowed in CREATE".to_owned(),
                ));
            }
            if rel.rel_types.len() != 1 {
                return Err(GraphError::Planning(
                    "CREATE relationships must specify exactly one relationship type".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn find_or_insert_group_key(
    group_by: &mut Vec<(String, PlanExpr)>,
    expr: &PlanExpr,
    ctx: &mut PlanBuildContext,
) -> String {
    if let Some((existing_name, _)) = group_by.iter().find(|(_, e)| e == expr) {
        return existing_name.clone();
    }
    let name = ctx.next_grp();
    group_by.push((name.clone(), expr.clone()));
    name
}

fn find_or_insert_aggregate(
    aggregates: &mut Vec<(String, AggregateExpr)>,
    agg: AggregateExpr,
    ctx: &mut PlanBuildContext,
) -> String {
    if let Some((existing_name, _)) = aggregates.iter().find(|(_, a)| a == &agg) {
        return existing_name.clone();
    }
    let name = ctx.next_agg();
    aggregates.push((name.clone(), agg));
    name
}

fn rewrite_aggregate_expr(
    expr: &PlanExpr,
    group_by: &mut Vec<(String, PlanExpr)>,
    aggregates: &mut Vec<(String, AggregateExpr)>,
    ctx: &mut PlanBuildContext,
) -> Result<PlanExpr> {
    match expr {
        PlanExpr::CountStar => {
            let key = find_or_insert_aggregate(aggregates, AggregateExpr::CountStar, ctx);
            Ok(PlanExpr::Variable(key))
        }
        PlanExpr::FunctionCall {
            name,
            distinct,
            args,
        } if name.eq_ignore_ascii_case("count") => {
            if args.len() != 1 {
                return Err(GraphError::Planning(format!(
                    "count() expects 1 argument, got {}",
                    args.len()
                )));
            }
            if args[0].contains_aggregate() {
                return Err(GraphError::Planning(
                    "nested aggregate functions are not allowed".to_owned(),
                ));
            }
            let key = find_or_insert_aggregate(
                aggregates,
                AggregateExpr::Count {
                    expr: args[0].clone(),
                    distinct: *distinct,
                },
                ctx,
            );
            Ok(PlanExpr::Variable(key))
        }
        other if !other.contains_aggregate() => {
            if other.referenced_vars().is_empty() {
                Ok(other.clone())
            } else {
                let grp_key = find_or_insert_group_key(group_by, other, ctx);
                Ok(PlanExpr::Variable(grp_key))
            }
        }
        PlanExpr::Unary { op, expr: inner } => Ok(PlanExpr::Unary {
            op: *op,
            expr: Box::new(rewrite_aggregate_expr(inner, group_by, aggregates, ctx)?),
        }),
        PlanExpr::Binary { left, op, right } => Ok(PlanExpr::Binary {
            left: Box::new(rewrite_aggregate_expr(left, group_by, aggregates, ctx)?),
            op: *op,
            right: Box::new(rewrite_aggregate_expr(right, group_by, aggregates, ctx)?),
        }),
        PlanExpr::IsNull {
            expr: inner,
            negated,
        } => Ok(PlanExpr::IsNull {
            expr: Box::new(rewrite_aggregate_expr(inner, group_by, aggregates, ctx)?),
            negated: *negated,
        }),
        PlanExpr::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(rewrite_aggregate_expr(item, group_by, aggregates, ctx)?);
            }
            Ok(PlanExpr::List(out))
        }
        PlanExpr::FunctionCall {
            name,
            distinct,
            args,
        } => {
            let mut out = Vec::with_capacity(args.len());
            for arg in args {
                out.push(rewrite_aggregate_expr(arg, group_by, aggregates, ctx)?);
            }
            Ok(PlanExpr::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: out,
            })
        }
        PlanExpr::Property { expr: inner, key } => Ok(PlanExpr::Property {
            expr: Box::new(rewrite_aggregate_expr(inner, group_by, aggregates, ctx)?),
            key: key.clone(),
        }),
        PlanExpr::HasLabel { expr: inner, label } => Ok(PlanExpr::HasLabel {
            expr: Box::new(rewrite_aggregate_expr(inner, group_by, aggregates, ctx)?),
            label: label.clone(),
        }),
        PlanExpr::Literal(_) | PlanExpr::Variable(_) => Ok(expr.clone()),
    }
}

fn rewrite_sort_after_aggregate(
    expr: &PlanExpr,
    aliases: &BTreeSet<String>,
    group_by: &mut Vec<(String, PlanExpr)>,
    aggregates: &mut Vec<(String, AggregateExpr)>,
    ctx: &mut PlanBuildContext,
) -> Result<PlanExpr> {
    if let PlanExpr::Variable(name) = expr {
        if aliases.contains(name) {
            return Ok(expr.clone());
        }
    }
    if let Some((grp_name, _)) = group_by.iter().find(|(_, e)| e == expr) {
        return Ok(PlanExpr::Variable(grp_name.clone()));
    }
    if expr.contains_aggregate() {
        return rewrite_aggregate_expr(expr, group_by, aggregates, ctx);
    }
    match expr {
        PlanExpr::Unary { op, expr: inner } => Ok(PlanExpr::Unary {
            op: *op,
            expr: Box::new(rewrite_sort_after_aggregate(
                inner, aliases, group_by, aggregates, ctx,
            )?),
        }),
        PlanExpr::Binary { left, op, right } => Ok(PlanExpr::Binary {
            left: Box::new(rewrite_sort_after_aggregate(
                left, aliases, group_by, aggregates, ctx,
            )?),
            op: *op,
            right: Box::new(rewrite_sort_after_aggregate(
                right, aliases, group_by, aggregates, ctx,
            )?),
        }),
        _ => Ok(expr.clone()),
    }
}
