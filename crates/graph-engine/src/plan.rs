//! Internal expression IR, logical & physical query plans, and cardinality-aware planner.

use crate::algo::resolve_columns_yield;
use crate::registry::{ProcedureMode, ProcedureRegistry};
use crate::result::{EvalValue, QueryParams};
use graph_core::{Direction, GraphError, GraphStore, PropertyValue, Result};
pub use graph_cypher::ast::{IndexKind, ShortestPathMode, ShowKind, YieldItem};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Bound;

/// Lower or upper bound for an ordered range index seek ([`PhysicalPlan::PropertyRangeSeek`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RangeBound {
    /// Unbounded in this direction.
    Unbounded,
    /// Inclusive bound (`>=` for lower, `<=` for upper).
    Included(PropertyValue),
    /// Exclusive bound (`>` for lower, `<` for upper).
    Excluded(PropertyValue),
}

impl RangeBound {
    /// Converts this owned range bound into a borrowed [`std::ops::Bound`] for `GraphStore`.
    #[inline]
    pub const fn as_std_bound(&self) -> Bound<&PropertyValue> {
        match self {
            Self::Unbounded => Bound::Unbounded,
            Self::Included(v) => Bound::Included(v),
            Self::Excluded(v) => Bound::Excluded(v),
        }
    }
}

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
    /// Regular expression match (`=~`).
    RegexMatch,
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
    /// Exponentiation (`^`).
    Pow,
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
            Self::RegexMatch => "=~",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Pow => "^",
            Self::In => "IN",
            Self::Contains => "CONTAINS",
            Self::StartsWith => "STARTS WITH",
            Self::EndsWith => "ENDS WITH",
        };
        write!(f, "{sym}")
    }
}

/// Single entry inside a [`PlanExpr::MapProjection`] (`expr { .prop, key: val, .* }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PlanMapProjectionItem {
    /// Property shorthand (`.prop`).
    Property(String),
    /// Explicit computed key-value entry (`key: expr`).
    Entry {
        /// Output map key.
        key: String,
        /// Value expression.
        value: PlanExpr,
    },
    /// Wildcard (`.*`) copying all properties from the base entity or map.
    AllProperties,
}

impl fmt::Display for PlanMapProjectionItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Property(prop) => write!(f, ".{prop}"),
            Self::Entry { key, value } => write!(f, "{key}: {value}"),
            Self::AllProperties => write!(f, ".*"),
        }
    }
}

/// Quantifier kind for list predicate expressions (`ALL`, `ANY`, `NONE`, `SINGLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlanListPredicateKind {
    /// `ALL(x IN list WHERE predicate)`
    All,
    /// `ANY(x IN list WHERE predicate)`
    Any,
    /// `NONE(x IN list WHERE predicate)`
    None,
    /// `SINGLE(x IN list WHERE predicate)`
    Single,
}

impl fmt::Display for PlanListPredicateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => write!(f, "ALL"),
            Self::Any => write!(f, "ANY"),
            Self::None => write!(f, "NONE"),
            Self::Single => write!(f, "SINGLE"),
        }
    }
}

/// Returns `true` if `name` identifies a Cypher aggregate function (case-insensitive).
#[inline]
pub fn is_aggregate_function_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("count")
        || name.eq_ignore_ascii_case("sum")
        || name.eq_ignore_ascii_case("avg")
        || name.eq_ignore_ascii_case("min")
        || name.eq_ignore_ascii_case("max")
        || name.eq_ignore_ascii_case("collect")
        || name.eq_ignore_ascii_case("stdev")
        || name.eq_ignore_ascii_case("stdevp")
        || name.eq_ignore_ascii_case("percentiledisc")
        || name.eq_ignore_ascii_case("percentilecont")
}

/// Payload for [`PlanExpr::Reduce`], boxed to keep [`PlanExpr`] compact on the stack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanReduceExpr {
    /// Accumulator variable name.
    pub accumulator: String,
    /// Initial value expression.
    pub init: PlanExpr,
    /// Loop variable name.
    pub variable: String,
    /// Source list expression.
    pub list: PlanExpr,
    /// Fold step expression.
    pub expr: PlanExpr,
}

/// Engine-internal expression representation decoupled from parser AST details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PlanExpr {
    /// Constant scalar or list literal.
    Literal(PropertyValue),
    /// Named query parameter (`$name`).
    Parameter(String),
    /// Reference to a bound variable (node, edge, path, or projected/aggregated alias).
    Variable(String),
    /// Projection wildcard `*` (expanded during planning of `RETURN *` and `WITH *`).
    Wildcard,
    /// Property access (`expr.key`).
    Property {
        /// Target expression expected to evaluate to a node, edge, or map.
        expr: Box<PlanExpr>,
        /// Property key name.
        key: String,
    },
    /// List literal expression (`[e1, e2, ...]`).
    List(Vec<PlanExpr>),
    /// First-class map literal expression (`{k1: e1, k2: e2, ...}`).
    Map(Vec<(String, PlanExpr)>),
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
    /// List or map element subscript (`expr[index]`).
    Index {
        /// Target list, map, or entity expression.
        expr: Box<PlanExpr>,
        /// Integer index or string key expression.
        index: Box<PlanExpr>,
    },
    /// List slice (`expr[start..end]`).
    Slice {
        /// Target list expression.
        expr: Box<PlanExpr>,
        /// Optional inclusive start index.
        start: Option<Box<PlanExpr>>,
        /// Optional exclusive end index.
        end: Option<Box<PlanExpr>>,
    },
    /// Simple or searched `CASE` expression.
    Case {
        /// Optional simple-CASE test operand (`None` for searched `CASE`).
        operand: Option<Box<PlanExpr>>,
        /// Ordered `(when, then)` branches.
        when_clauses: Vec<(PlanExpr, PlanExpr)>,
        /// Optional `ELSE` fallback expression.
        else_expr: Option<Box<PlanExpr>>,
    },
    /// List comprehension (`[x IN list [WHERE filter] [| map]]`).
    ListComprehension {
        /// Loop variable name.
        variable: String,
        /// Source list expression.
        list: Box<PlanExpr>,
        /// Optional filter predicate.
        filter: Option<Box<PlanExpr>>,
        /// Optional projection expression.
        map: Option<Box<PlanExpr>>,
    },
    /// Quantified list predicate (`ALL`/`ANY`/`NONE`/`SINGLE(x IN list WHERE predicate)`).
    ListPredicate {
        /// Quantifier kind.
        kind: PlanListPredicateKind,
        /// Loop variable name.
        variable: String,
        /// Source list expression.
        list: Box<PlanExpr>,
        /// Element boolean predicate.
        predicate: Box<PlanExpr>,
    },
    /// List reduction (`REDUCE(acc = init, x IN list | expr)`).
    Reduce(Box<PlanReduceExpr>),
    /// Map projection (`expr { .prop, key: val, .* }`).
    MapProjection {
        /// Base node, relationship, or map expression.
        expr: Box<PlanExpr>,
        /// Ordered projection entries.
        items: Vec<PlanMapProjectionItem>,
    },
    /// Pattern existence probe (`EXISTS((a)-[:R]->(b))`).
    ExistsPattern(Box<PatternSpec>),
    /// Expression non-null check (`EXISTS(n.prop)`).
    ExistsExpr(Box<PlanExpr>),
    /// Subquery existence predicate (`EXISTS { <query> }`).
    ExistsSubquery(Box<LogicalPlan>),
    /// Subquery row-counting expression (`COUNT { <query> }`).
    CountSubquery(Box<LogicalPlan>),
    /// Subquery list-collecting expression (`COLLECT { <query> }`).
    CollectSubquery(Box<LogicalPlan>),
    /// Function or aggregate invocation (`name([DISTINCT] arg1, ...)`).
    FunctionCall {
        /// Function name (matched case-insensitively during planning/execution).
        name: String,
        /// Whether `DISTINCT` modifier was specified.
        distinct: bool,
        /// Argument expressions.
        args: Vec<PlanExpr>,
    },
    /// `COUNT(*)` aggregate expression.
    CountStar,
}

impl PlanExpr {
    /// Collects all outer variable names referenced anywhere within this expression.
    pub fn referenced_vars(&self) -> BTreeSet<String> {
        let mut vars = BTreeSet::new();
        self.collect_vars(&mut vars);
        vars
    }

    fn collect_vars(&self, out: &mut BTreeSet<String>) {
        match self {
            Self::Literal(_) | Self::Parameter(_) | Self::CountStar | Self::Wildcard => {}
            Self::Variable(name) => {
                out.insert(name.clone());
            }
            Self::Property { expr, .. }
            | Self::Unary { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::HasLabel { expr, .. }
            | Self::ExistsExpr(expr) => expr.collect_vars(out),
            Self::List(items) => {
                for item in items {
                    item.collect_vars(out);
                }
            }
            Self::Map(entries) => {
                for (_, val) in entries {
                    val.collect_vars(out);
                }
            }
            Self::Binary { left, right, .. } => {
                left.collect_vars(out);
                right.collect_vars(out);
            }
            Self::Index { expr, index } => {
                expr.collect_vars(out);
                index.collect_vars(out);
            }
            Self::Slice { expr, start, end } => {
                expr.collect_vars(out);
                if let Some(s) = start {
                    s.collect_vars(out);
                }
                if let Some(e) = end {
                    e.collect_vars(out);
                }
            }
            Self::Case {
                operand,
                when_clauses,
                else_expr,
            } => {
                if let Some(op) = operand {
                    op.collect_vars(out);
                }
                for (w, t) in when_clauses {
                    w.collect_vars(out);
                    t.collect_vars(out);
                }
                if let Some(el) = else_expr {
                    el.collect_vars(out);
                }
            }
            Self::ListComprehension {
                variable,
                list,
                filter,
                map,
            } => {
                list.collect_vars(out);
                let mut inner = BTreeSet::new();
                if let Some(f) = filter {
                    f.collect_vars(&mut inner);
                }
                if let Some(m) = map {
                    m.collect_vars(&mut inner);
                }
                inner.remove(variable);
                out.extend(inner);
            }
            Self::ListPredicate {
                variable,
                list,
                predicate,
                ..
            } => {
                list.collect_vars(out);
                let mut inner = BTreeSet::new();
                predicate.collect_vars(&mut inner);
                inner.remove(variable);
                out.extend(inner);
            }
            Self::Reduce(red) => {
                red.init.collect_vars(out);
                red.list.collect_vars(out);
                let mut inner = BTreeSet::new();
                red.expr.collect_vars(&mut inner);
                inner.remove(&red.accumulator);
                inner.remove(&red.variable);
                out.extend(inner);
            }
            Self::MapProjection { expr, items } => {
                expr.collect_vars(out);
                for item in items {
                    if let PlanMapProjectionItem::Entry { value, .. } = item {
                        value.collect_vars(out);
                    }
                }
            }
            Self::ExistsPattern(pat) => {
                collect_pattern_vars(pat, out);
            }
            Self::ExistsSubquery(lp) | Self::CountSubquery(lp) | Self::CollectSubquery(lp) => {
                collect_logical_plan_vars(lp, out);
            }
            Self::FunctionCall { args, .. } => {
                for arg in args {
                    arg.collect_vars(out);
                }
            }
        }
    }

    /// Returns `true` if this expression is or contains any aggregate function.
    pub fn contains_aggregate(&self) -> bool {
        match self {
            Self::CountStar => true,
            Self::FunctionCall { name, args, .. } => {
                is_aggregate_function_name(name) || args.iter().any(Self::contains_aggregate)
            }
            Self::Literal(_)
            | Self::Parameter(_)
            | Self::Variable(_)
            | Self::Wildcard
            | Self::ExistsPattern(_)
            | Self::ExistsSubquery(_)
            | Self::CountSubquery(_)
            | Self::CollectSubquery(_) => false,
            Self::Property { expr, .. }
            | Self::Unary { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::HasLabel { expr, .. }
            | Self::ExistsExpr(expr) => expr.contains_aggregate(),
            Self::List(items) => items.iter().any(Self::contains_aggregate),
            Self::Map(entries) => entries.iter().any(|(_, v)| v.contains_aggregate()),
            Self::Binary { left, right, .. } => {
                left.contains_aggregate() || right.contains_aggregate()
            }
            Self::Index { expr, index } => expr.contains_aggregate() || index.contains_aggregate(),
            Self::Slice { expr, start, end } => {
                expr.contains_aggregate()
                    || start.as_deref().is_some_and(Self::contains_aggregate)
                    || end.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::Case {
                operand,
                when_clauses,
                else_expr,
            } => {
                operand.as_deref().is_some_and(Self::contains_aggregate)
                    || when_clauses
                        .iter()
                        .any(|(w, t)| w.contains_aggregate() || t.contains_aggregate())
                    || else_expr.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::ListComprehension {
                list, filter, map, ..
            } => {
                list.contains_aggregate()
                    || filter.as_deref().is_some_and(Self::contains_aggregate)
                    || map.as_deref().is_some_and(Self::contains_aggregate)
            }
            Self::ListPredicate {
                list, predicate, ..
            } => list.contains_aggregate() || predicate.contains_aggregate(),
            Self::Reduce(red) => {
                red.init.contains_aggregate()
                    || red.list.contains_aggregate()
                    || red.expr.contains_aggregate()
            }
            Self::MapProjection { expr, items } => {
                expr.contains_aggregate()
                    || items.iter().any(|item| match item {
                        PlanMapProjectionItem::Entry { value, .. } => value.contains_aggregate(),
                        PlanMapProjectionItem::Property(_)
                        | PlanMapProjectionItem::AllProperties => false,
                    })
            }
        }
    }

    /// Returns `true` if this expression is or contains [`PlanExpr::Wildcard`].
    pub fn contains_wildcard(&self) -> bool {
        match self {
            Self::Wildcard => true,
            Self::Literal(_)
            | Self::Parameter(_)
            | Self::Variable(_)
            | Self::CountStar
            | Self::ExistsPattern(_)
            | Self::ExistsSubquery(_)
            | Self::CountSubquery(_)
            | Self::CollectSubquery(_) => false,
            Self::Property { expr, .. }
            | Self::Unary { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::HasLabel { expr, .. }
            | Self::ExistsExpr(expr) => expr.contains_wildcard(),
            Self::List(items) => items.iter().any(Self::contains_wildcard),
            Self::Map(entries) => entries.iter().any(|(_, v)| v.contains_wildcard()),
            Self::Binary { left, right, .. } => {
                left.contains_wildcard() || right.contains_wildcard()
            }
            Self::Index { expr, index } => expr.contains_wildcard() || index.contains_wildcard(),
            Self::Slice { expr, start, end } => {
                expr.contains_wildcard()
                    || start.as_deref().is_some_and(Self::contains_wildcard)
                    || end.as_deref().is_some_and(Self::contains_wildcard)
            }
            Self::Case {
                operand,
                when_clauses,
                else_expr,
            } => {
                operand.as_deref().is_some_and(Self::contains_wildcard)
                    || when_clauses
                        .iter()
                        .any(|(w, t)| w.contains_wildcard() || t.contains_wildcard())
                    || else_expr.as_deref().is_some_and(Self::contains_wildcard)
            }
            Self::ListComprehension {
                list, filter, map, ..
            } => {
                list.contains_wildcard()
                    || filter.as_deref().is_some_and(Self::contains_wildcard)
                    || map.as_deref().is_some_and(Self::contains_wildcard)
            }
            Self::ListPredicate {
                list, predicate, ..
            } => list.contains_wildcard() || predicate.contains_wildcard(),
            Self::Reduce(red) => {
                red.init.contains_wildcard()
                    || red.list.contains_wildcard()
                    || red.expr.contains_wildcard()
            }
            Self::MapProjection { expr, items } => {
                expr.contains_wildcard()
                    || items.iter().any(|item| match item {
                        PlanMapProjectionItem::Entry { value, .. } => value.contains_wildcard(),
                        PlanMapProjectionItem::Property(_)
                        | PlanMapProjectionItem::AllProperties => false,
                    })
            }
            Self::FunctionCall { args, .. } => args.iter().any(Self::contains_wildcard),
        }
    }

    /// Returns `true` if this expression references any `$parameter`.
    pub fn contains_parameter(&self) -> bool {
        match self {
            Self::Parameter(_) => true,
            Self::Literal(_)
            | Self::Variable(_)
            | Self::CountStar
            | Self::Wildcard
            | Self::ExistsPattern(_)
            | Self::ExistsSubquery(_)
            | Self::CountSubquery(_)
            | Self::CollectSubquery(_) => false,
            Self::Property { expr, .. }
            | Self::Unary { expr, .. }
            | Self::IsNull { expr, .. }
            | Self::HasLabel { expr, .. }
            | Self::ExistsExpr(expr) => expr.contains_parameter(),
            Self::List(items) => items.iter().any(Self::contains_parameter),
            Self::Map(entries) => entries.iter().any(|(_, v)| v.contains_parameter()),
            Self::Binary { left, right, .. } => {
                left.contains_parameter() || right.contains_parameter()
            }
            Self::Index { expr, index } => expr.contains_parameter() || index.contains_parameter(),
            Self::Slice { expr, start, end } => {
                expr.contains_parameter()
                    || start.as_deref().is_some_and(Self::contains_parameter)
                    || end.as_deref().is_some_and(Self::contains_parameter)
            }
            Self::Case {
                operand,
                when_clauses,
                else_expr,
            } => {
                operand.as_deref().is_some_and(Self::contains_parameter)
                    || when_clauses
                        .iter()
                        .any(|(w, t)| w.contains_parameter() || t.contains_parameter())
                    || else_expr.as_deref().is_some_and(Self::contains_parameter)
            }
            Self::ListComprehension {
                list, filter, map, ..
            } => {
                list.contains_parameter()
                    || filter.as_deref().is_some_and(Self::contains_parameter)
                    || map.as_deref().is_some_and(Self::contains_parameter)
            }
            Self::ListPredicate {
                list, predicate, ..
            } => list.contains_parameter() || predicate.contains_parameter(),
            Self::Reduce(red) => {
                red.init.contains_parameter()
                    || red.list.contains_parameter()
                    || red.expr.contains_parameter()
            }
            Self::MapProjection { expr, items } => {
                expr.contains_parameter()
                    || items.iter().any(|item| match item {
                        PlanMapProjectionItem::Entry { value, .. } => value.contains_parameter(),
                        PlanMapProjectionItem::Property(_)
                        | PlanMapProjectionItem::AllProperties => false,
                    })
            }
            Self::FunctionCall { args, .. } => args.iter().any(Self::contains_parameter),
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

    /// Combines two optional predicates with `AND`.
    pub fn combine_opt(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(lhs), Some(rhs)) => Some(Self::Binary {
                left: Box::new(lhs),
                op: PlanBinaryOp::And,
                right: Box::new(rhs),
            }),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        }
    }

    /// Evaluates constant literal expressions at planning time (for index seeks & LIMIT pushdown).
    pub fn try_eval_const(&self) -> Option<PropertyValue> {
        let empty = QueryParams::new();
        self.try_eval_const_with_params(&empty)
    }

    /// Evaluates constant literal or parameter expressions at planning time using `params`.
    pub fn try_eval_const_with_params(&self, params: &QueryParams) -> Option<PropertyValue> {
        match self {
            Self::Literal(v) => Some(v.clone()),
            Self::Parameter(name) => params.get(name).and_then(EvalValue::as_scalar).cloned(),
            Self::Unary {
                op: PlanUnaryOp::Neg,
                expr,
            } => match expr.try_eval_const_with_params(params)? {
                PropertyValue::Int(i) => i.checked_neg().map(PropertyValue::Int),
                PropertyValue::Float(f) => Some(PropertyValue::Float(-f)),
                _ => None,
            },
            Self::Unary {
                op: PlanUnaryOp::Pos,
                expr,
            } => match expr.try_eval_const_with_params(params)? {
                PropertyValue::Int(i) => Some(PropertyValue::Int(i)),
                PropertyValue::Float(f) => Some(PropertyValue::Float(f)),
                _ => None,
            },
            Self::Binary { left, op, right } => {
                let l = left.try_eval_const_with_params(params)?;
                let r = right.try_eval_const_with_params(params)?;
                match (l, r, op) {
                    (PropertyValue::Int(a), PropertyValue::Int(b), PlanBinaryOp::Add) => {
                        a.checked_add(b).map(PropertyValue::Int)
                    }
                    (PropertyValue::Int(a), PropertyValue::Int(b), PlanBinaryOp::Sub) => {
                        a.checked_sub(b).map(PropertyValue::Int)
                    }
                    (PropertyValue::Int(a), PropertyValue::Int(b), PlanBinaryOp::Mul) => {
                        a.checked_mul(b).map(PropertyValue::Int)
                    }
                    _ => None,
                }
            }
            Self::List(items) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(item.try_eval_const_with_params(params)?);
                }
                Some(PropertyValue::List(vals))
            }
            _ => None,
        }
    }
}

fn collect_pattern_vars(pat: &PatternSpec, out: &mut BTreeSet<String>) {
    if let Some(pv) = &pat.path_var {
        out.insert(pv.clone());
    }
    if let Some(nv) = &pat.start.variable {
        out.insert(nv.clone());
    }
    for (_, prop_expr) in &pat.start.properties {
        prop_expr.collect_vars(out);
    }
    for (rel, node) in &pat.segments {
        if let Some(rv) = &rel.variable {
            out.insert(rv.clone());
        }
        for (_, prop_expr) in &rel.properties {
            prop_expr.collect_vars(out);
        }
        if let Some(nv) = &node.variable {
            out.insert(nv.clone());
        }
        for (_, prop_expr) in &node.properties {
            prop_expr.collect_vars(out);
        }
    }
}

fn collect_set_vars(spec: &SetSpec, out: &mut BTreeSet<String>) {
    match spec {
        SetSpec::Property {
            variable, value, ..
        } => {
            out.insert(variable.clone());
            value.collect_vars(out);
        }
        SetSpec::AddLabel { variable, .. } => {
            out.insert(variable.clone());
        }
        SetSpec::MergeProperties { variable, value }
        | SetSpec::ReplaceProperties { variable, value } => {
            out.insert(variable.clone());
            value.collect_vars(out);
        }
    }
}

fn collect_logical_plan_vars(plan: &LogicalPlan, out: &mut BTreeSet<String>) {
    match plan {
        LogicalPlan::SingleRow
        | LogicalPlan::Argument
        | LogicalPlan::CreateIndex { .. }
        | LogicalPlan::DropIndex { .. }
        | LogicalPlan::DropNamedIndex { .. }
        | LogicalPlan::CreateConstraint { .. }
        | LogicalPlan::DropConstraint { .. }
        | LogicalPlan::Show(_)
        | LogicalPlan::ShowTransactions { .. }
        | LogicalPlan::TerminateTransactions { .. }
        | LogicalPlan::BeginTransaction
        | LogicalPlan::CommitTransaction
        | LogicalPlan::RollbackTransaction => {}
        LogicalPlan::Match {
            input,
            patterns,
            predicate,
        }
        | LogicalPlan::OptionalMatch {
            input,
            patterns,
            predicate,
        } => {
            collect_logical_plan_vars(input, out);
            for pat in patterns {
                collect_pattern_vars(pat, out);
            }
            if let Some(pred) = predicate {
                pred.collect_vars(out);
            }
        }
        LogicalPlan::With {
            input,
            items,
            order_by,
            skip,
            limit,
            where_clause,
            ..
        } => {
            collect_logical_plan_vars(input, out);
            for item in items {
                item.expr.collect_vars(out);
            }
            for s in order_by {
                s.expr.collect_vars(out);
            }
            if let Some(e) = skip {
                e.collect_vars(out);
            }
            if let Some(e) = limit {
                e.collect_vars(out);
            }
            if let Some(e) = where_clause {
                e.collect_vars(out);
            }
        }
        LogicalPlan::Unwind { input, expr, .. } => {
            collect_logical_plan_vars(input, out);
            expr.collect_vars(out);
        }
        LogicalPlan::Merge {
            input,
            pattern,
            on_create,
            on_match,
        } => {
            collect_logical_plan_vars(input, out);
            collect_pattern_vars(pattern, out);
            for s in on_create {
                collect_set_vars(s, out);
            }
            for s in on_match {
                collect_set_vars(s, out);
            }
        }
        LogicalPlan::Create { input, patterns } => {
            collect_logical_plan_vars(input, out);
            for pat in patterns {
                collect_pattern_vars(pat, out);
            }
        }
        LogicalPlan::Set { input, items } => {
            collect_logical_plan_vars(input, out);
            for s in items {
                collect_set_vars(s, out);
            }
        }
        LogicalPlan::Remove { input, items } => {
            collect_logical_plan_vars(input, out);
            for item in items {
                match item {
                    RemoveSpec::Property { variable, .. } | RemoveSpec::Label { variable, .. } => {
                        out.insert(variable.clone());
                    }
                }
            }
        }
        LogicalPlan::Delete { input, exprs, .. } => {
            collect_logical_plan_vars(input, out);
            for e in exprs {
                e.collect_vars(out);
            }
        }
        LogicalPlan::Foreach {
            input, list, body, ..
        } => {
            collect_logical_plan_vars(input, out);
            list.collect_vars(out);
            collect_logical_plan_vars(body, out);
        }
        LogicalPlan::CallSubquery { input, subquery } => {
            collect_logical_plan_vars(input, out);
            collect_logical_plan_vars(subquery, out);
        }
        LogicalPlan::CallProcedure {
            input,
            args,
            where_clause,
            ..
        } => {
            collect_logical_plan_vars(input, out);
            for a in args {
                a.collect_vars(out);
            }
            if let Some(w) = where_clause {
                w.collect_vars(out);
            }
        }
        LogicalPlan::Project {
            input,
            items,
            order_by,
            skip,
            limit,
            ..
        } => {
            collect_logical_plan_vars(input, out);
            for item in items {
                item.expr.collect_vars(out);
            }
            for s in order_by {
                s.expr.collect_vars(out);
            }
            if let Some(e) = skip {
                e.collect_vars(out);
            }
            if let Some(e) = limit {
                e.collect_vars(out);
            }
        }
        LogicalPlan::Union { left, right, .. } => {
            collect_logical_plan_vars(left, out);
            collect_logical_plan_vars(right, out);
        }
    }
}

impl fmt::Display for PlanExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Literal(v) => write!(f, "{v}"),
            Self::Parameter(name) => write!(f, "${name}"),
            Self::Variable(name) => write!(f, "{name}"),
            Self::Wildcard => write!(f, "*"),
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
            Self::Map(entries) => {
                write!(f, "{{")?;
                for (idx, (k, v)) in entries.iter().enumerate() {
                    if idx > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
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
            Self::Index { expr, index } => write!(f, "{expr}[{index}]"),
            Self::Slice { expr, start, end } => {
                write!(f, "{expr}[")?;
                if let Some(s) = start {
                    write!(f, "{s}")?;
                }
                write!(f, "..")?;
                if let Some(e) = end {
                    write!(f, "{e}")?;
                }
                write!(f, "]")
            }
            Self::Case {
                operand,
                when_clauses,
                else_expr,
            } => {
                write!(f, "CASE")?;
                if let Some(op) = operand {
                    write!(f, " {op}")?;
                }
                for (w, t) in when_clauses {
                    write!(f, " WHEN {w} THEN {t}")?;
                }
                if let Some(el) = else_expr {
                    write!(f, " ELSE {el}")?;
                }
                write!(f, " END")
            }
            Self::ListComprehension {
                variable,
                list,
                filter,
                map,
            } => {
                write!(f, "[{variable} IN {list}")?;
                if let Some(fl) = filter {
                    write!(f, " WHERE {fl}")?;
                }
                if let Some(m) = map {
                    write!(f, " | {m}")?;
                }
                write!(f, "]")
            }
            Self::ListPredicate {
                kind,
                variable,
                list,
                predicate,
            } => write!(f, "{kind}({variable} IN {list} WHERE {predicate})"),
            Self::Reduce(red) => write!(
                f,
                "REDUCE({} = {}, {} IN {} | {})",
                red.accumulator, red.init, red.variable, red.list, red.expr
            ),
            Self::MapProjection { expr, items } => {
                write!(f, "{expr} {{")?;
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "}}")
            }
            Self::ExistsPattern(_) => write!(f, "EXISTS(<pattern>)"),
            Self::ExistsExpr(expr) => write!(f, "EXISTS({expr})"),
            Self::ExistsSubquery(_) => write!(f, "EXISTS {{ ... }}"),
            Self::CountSubquery(_) => write!(f, "COUNT {{ ... }}"),
            Self::CollectSubquery(_) => write!(f, "COLLECT {{ ... }}"),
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

/// Node pattern specification used in `MATCH`, `OPTIONAL MATCH`, `MERGE`, and `CREATE`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeSpec {
    /// Optional user-specified variable binding name.
    pub variable: Option<String>,
    /// Conjunctive labels attached to the node pattern (`:A:B`).
    pub labels: Vec<String>,
    /// Disjunctive label groups (`:A|B`), each satisfied if the node has any label in the group.
    #[serde(default)]
    pub label_disjunctions: Vec<Vec<String>>,
    /// Inline property key-expression pairs.
    pub properties: Vec<(String, PlanExpr)>,
}

/// Relationship pattern specification used in `MATCH`, `OPTIONAL MATCH`, `MERGE`, and `CREATE`.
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

/// A connected pattern chain (`[p =] [shortestPath(|allShortestPaths(](n0)-[r0]-(n1)...[)]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatternSpec {
    /// Optional path variable (`p = ...`).
    pub path_var: Option<String>,
    /// Optional BFS shortest-path mode (`shortestPath(...)` or `allShortestPaths(...)`).
    pub shortest_path: Option<ShortestPathMode>,
    /// Starting node of the chain.
    pub start: NodeSpec,
    /// Subsequent `(relationship, node)` segments.
    pub segments: Vec<(RelSpec, NodeSpec)>,
}

/// Mutation specification for `SET` clauses (including `MERGE ... ON CREATE/MATCH SET`).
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
    /// `var += map_expr` (merges map entries into target node/edge properties; nulls remove keys).
    MergeProperties {
        /// Target node or edge variable name.
        variable: String,
        /// Map or entity expression providing properties to merge.
        value: PlanExpr,
    },
    /// `var = map_expr` (replaces all properties on target node/edge with non-null map entries).
    ReplaceProperties {
        /// Target node or edge variable name.
        variable: String,
        /// Map or entity expression providing replacement properties.
        value: PlanExpr,
    },
}

/// Removal specification for `REMOVE` clauses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RemoveSpec {
    /// `REMOVE var.property`
    Property {
        /// Target node or edge variable name.
        variable: String,
        /// Property key to remove.
        property: String,
    },
    /// `REMOVE var:Label`
    Label {
        /// Target node variable name.
        variable: String,
        /// Label to remove.
        label: String,
    },
}

/// Single projection item in a `RETURN` or `WITH` clause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReturnSpec {
    /// Projected expression.
    pub expr: PlanExpr,
    /// Optional explicit alias (`AS alias`).
    pub alias: Option<String>,
    /// Final column header or bound variable name.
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
    /// `SUM([DISTINCT] expr)` — sums numeric non-null evaluations of `expr`.
    Sum {
        /// Numeric expression to sum.
        expr: PlanExpr,
        /// Whether duplicate values are deduplicated per group.
        distinct: bool,
    },
    /// `AVG([DISTINCT] expr)` — arithmetic mean of numeric non-null evaluations of `expr`.
    Avg {
        /// Numeric expression to average.
        expr: PlanExpr,
        /// Whether duplicate values are deduplicated per group.
        distinct: bool,
    },
    /// `MIN(expr)` — minimum non-null evaluation of `expr`.
    Min {
        /// Expression whose minimum value is computed.
        expr: PlanExpr,
    },
    /// `MAX(expr)` — maximum non-null evaluation of `expr`.
    Max {
        /// Expression whose maximum value is computed.
        expr: PlanExpr,
    },
    /// `COLLECT([DISTINCT] expr)` — gathers non-null evaluations of `expr` into a list.
    Collect {
        /// Expression whose values are collected.
        expr: PlanExpr,
        /// Whether duplicate values are deduplicated per group.
        distinct: bool,
    },
    /// `stDev([DISTINCT] expr)` — sample standard deviation (`n - 1` denominator; `0.0` if `n <= 1`).
    StDev {
        /// Numeric expression whose sample standard deviation is computed.
        expr: PlanExpr,
        /// Whether duplicate values are deduplicated per group.
        distinct: bool,
    },
    /// `stDevP([DISTINCT] expr)` — population standard deviation (`n` denominator; `0.0` if `n <= 1`).
    StDevP {
        /// Numeric expression whose population standard deviation is computed.
        expr: PlanExpr,
        /// Whether duplicate values are deduplicated per group.
        distinct: bool,
    },
    /// `percentileDisc([DISTINCT] expr, percentile)` — nearest-rank discrete percentile.
    PercentileDisc {
        /// Numeric expression to rank.
        expr: PlanExpr,
        /// Percentile fraction in `[0.0, 1.0]`.
        percentile: PlanExpr,
        /// Whether duplicate values are deduplicated per group.
        distinct: bool,
    },
    /// `percentileCont([DISTINCT] expr, percentile)` — linearly interpolated continuous percentile.
    PercentileCont {
        /// Numeric expression to interpolate.
        expr: PlanExpr,
        /// Percentile fraction in `[0.0, 1.0]`.
        percentile: PlanExpr,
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
            Self::Sum { expr, distinct } => {
                if *distinct {
                    write!(f, "sum(DISTINCT {expr})")
                } else {
                    write!(f, "sum({expr})")
                }
            }
            Self::Avg { expr, distinct } => {
                if *distinct {
                    write!(f, "avg(DISTINCT {expr})")
                } else {
                    write!(f, "avg({expr})")
                }
            }
            Self::Min { expr } => write!(f, "min({expr})"),
            Self::Max { expr } => write!(f, "max({expr})"),
            Self::Collect { expr, distinct } => {
                if *distinct {
                    write!(f, "collect(DISTINCT {expr})")
                } else {
                    write!(f, "collect({expr})")
                }
            }
            Self::StDev { expr, distinct } => {
                if *distinct {
                    write!(f, "stDev(DISTINCT {expr})")
                } else {
                    write!(f, "stDev({expr})")
                }
            }
            Self::StDevP { expr, distinct } => {
                if *distinct {
                    write!(f, "stDevP(DISTINCT {expr})")
                } else {
                    write!(f, "stDevP({expr})")
                }
            }
            Self::PercentileDisc {
                expr,
                percentile,
                distinct,
            } => {
                if *distinct {
                    write!(f, "percentileDisc(DISTINCT {expr}, {percentile})")
                } else {
                    write!(f, "percentileDisc({expr}, {percentile})")
                }
            }
            Self::PercentileCont {
                expr,
                percentile,
                distinct,
            } => {
                if *distinct {
                    write!(f, "percentileCont(DISTINCT {expr}, {percentile})")
                } else {
                    write!(f, "percentileCont({expr}, {percentile})")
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
    /// Emits the enclosing outer binding row inside `FOREACH` or correlated `CALL { ... }`.
    Argument,
    /// Graph pattern matching with an optional `WHERE` filter predicate.
    Match {
        /// Upstream plan providing any previously bound variables.
        input: Box<LogicalPlan>,
        /// Patterns to match.
        patterns: Vec<PatternSpec>,
        /// Optional `WHERE` predicate.
        predicate: Option<PlanExpr>,
    },
    /// Left-outer graph pattern matching (`OPTIONAL MATCH`).
    OptionalMatch {
        /// Upstream plan providing incoming rows.
        input: Box<LogicalPlan>,
        /// Optional patterns to match against each incoming row.
        patterns: Vec<PatternSpec>,
        /// Optional `WHERE` predicate attached to the `OPTIONAL MATCH`.
        predicate: Option<PlanExpr>,
    },
    /// Pipeline projection, aggregation, ordering, pagination, and post-filter (`WITH`).
    With {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// Whether `WITH DISTINCT` was requested.
        distinct: bool,
        /// Projected items (may include `*`).
        items: Vec<ReturnSpec>,
        /// Optional ordering specifications.
        order_by: Vec<SortSpec>,
        /// Optional `SKIP` expression.
        skip: Option<PlanExpr>,
        /// Optional `LIMIT` expression.
        limit: Option<PlanExpr>,
        /// Optional post-`WITH` `WHERE` predicate.
        where_clause: Option<PlanExpr>,
    },
    /// Expands a list expression into rows (`UNWIND expr AS alias`).
    Unwind {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// List expression to unwind.
        expr: PlanExpr,
        /// Variable bound to each unwound item.
        alias: String,
    },
    /// Match-or-create pattern (`MERGE ... [ON CREATE SET ...] [ON MATCH SET ...]`).
    Merge {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// Pattern to match or create.
        pattern: PatternSpec,
        /// Mutations applied when the pattern is newly created.
        on_create: Vec<SetSpec>,
        /// Mutations applied when the pattern already matched.
        on_match: Vec<SetSpec>,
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
    /// Property and label removals (`REMOVE`).
    Remove {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// Removals to apply per matched row.
        items: Vec<RemoveSpec>,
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
    /// Secondary property index creation DDL (exact or ordered range).
    CreateIndex {
        /// Exact-match or ordered range index kind.
        kind: IndexKind,
        /// Optional explicit index name.
        #[serde(default)]
        name: Option<String>,
        /// Node label to index.
        label: String,
        /// Property key to index.
        property: String,
        /// Whether `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// Secondary property index removal DDL (exact or ordered range).
    DropIndex {
        /// Exact-match or ordered range index kind.
        kind: IndexKind,
        /// Node label whose index is dropped.
        label: String,
        /// Property key whose index is dropped.
        property: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// Named property/range index removal DDL (`DROP INDEX <name> [IF EXISTS]`).
    DropNamedIndex {
        /// Index name to drop.
        name: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// Uniqueness constraint creation DDL (`CREATE CONSTRAINT ... IS UNIQUE`).
    CreateConstraint {
        /// Constrained node label.
        label: String,
        /// Constrained property key.
        property: String,
        /// Whether `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// Uniqueness constraint removal DDL (`DROP CONSTRAINT ...`).
    DropConstraint {
        /// Constrained node label.
        label: String,
        /// Constrained property key.
        property: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// `FOREACH (var IN list | mutations...)` side-effecting loop passing outer rows through.
    Foreach {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// Loop variable bound to each element of `list`.
        variable: String,
        /// List expression evaluated per outer row.
        list: PlanExpr,
        /// Sequence of updating clauses compiled over `LogicalPlan::Argument`.
        body: Box<LogicalPlan>,
    },
    /// `CALL { <subquery> }` correlated or uncorrelated subquery join.
    CallSubquery {
        /// Upstream plan.
        input: Box<LogicalPlan>,
        /// Nested query plan (may be a `Union` and/or start with importing `WITH`).
        subquery: Box<LogicalPlan>,
    },
    /// `CALL <proc.name>(<args...>) [YIELD ... [WHERE ...]]` built-in procedure invocation.
    CallProcedure {
        /// Upstream plan (`SingleRow` when standalone, or preceding pipeline when chained).
        input: Box<LogicalPlan>,
        /// Dot-separated procedure name (matched case-insensitively).
        name: String,
        /// Positional argument expressions.
        args: Vec<PlanExpr>,
        /// Explicit `YIELD` items (empty when omitted or `yield_all` is `true`).
        yield_items: Vec<YieldItem>,
        /// Whether `YIELD *` was supplied.
        yield_all: bool,
        /// Optional `WHERE` predicate filtering yielded rows.
        where_clause: Option<PlanExpr>,
        /// When `true` (standalone/final `CALL`), projects yielded columns directly as query output.
        project_output: bool,
    },
    /// `SHOW INDEXES`, `SHOW CONSTRAINTS`, `SHOW LABELS`, or `SHOW RELATIONSHIP TYPES`.
    Show(ShowKind),
    /// `SHOW TRANSACTIONS [ids...] [YIELD ... [WHERE ...]]`
    ShowTransactions {
        /// Optional transaction ID filter expressions.
        ids: Vec<PlanExpr>,
        /// Explicit `YIELD` items.
        yield_items: Vec<YieldItem>,
        /// Whether `YIELD *` was supplied.
        yield_all: bool,
        /// Optional `WHERE` predicate.
        where_clause: Option<PlanExpr>,
    },
    /// `TERMINATE TRANSACTIONS <ids...> [YIELD ... [WHERE ...]]`
    TerminateTransactions {
        /// Target transaction ID expressions.
        ids: Vec<PlanExpr>,
        /// Explicit `YIELD` items.
        yield_items: Vec<YieldItem>,
        /// Whether `YIELD *` was supplied.
        yield_all: bool,
        /// Optional `WHERE` predicate.
        where_clause: Option<PlanExpr>,
    },
    /// Begins an explicit ACID transaction (`BEGIN [TRANSACTION]`).
    BeginTransaction,
    /// Commits the active ACID transaction (`COMMIT [TRANSACTION]`).
    CommitTransaction,
    /// Rolls back the active ACID transaction (`ROLLBACK [TRANSACTION]`).
    RollbackTransaction,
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
        /// Optional `SKIP` expression.
        skip: Option<PlanExpr>,
        /// Optional `LIMIT` expression.
        limit: Option<PlanExpr>,
    },
    /// Combines two query branches (`UNION` / `UNION ALL`).
    Union {
        /// Left query branch.
        left: Box<LogicalPlan>,
        /// Right query branch.
        right: Box<LogicalPlan>,
        /// `true` for `UNION ALL`, `false` for deduplicating `UNION`.
        all: bool,
    },
}

/// Physical execution plan tree chosen by the cardinality-aware planner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PhysicalPlan {
    /// Emits one empty binding row.
    SingleRow,
    /// Emits the current outer argument row inside `OptionalMatch`, `MergeOp`, or `EXISTS(...)`.
    Argument,
    /// Full scan over all live nodes in the store.
    AllNodesScan {
        /// Variable bound to each scanned node.
        var: String,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Index scan over all live nodes carrying `label`.
    LabelScan {
        /// Variable bound to each scanned node.
        var: String,
        /// Label to scan.
        label: String,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Deduplicated multi-label scan over live nodes carrying any label in `labels` (`:A|B`).
    MultiLabelScan {
        /// Variable bound to each scanned node.
        var: String,
        /// Disjunctive labels to scan.
        labels: Vec<String>,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Direct lookup via a secondary `(label, property)` equality index.
    PropertyIndexSeek {
        /// Variable bound to each matching node.
        var: String,
        /// Indexed label.
        label: String,
        /// Indexed property key.
        property: String,
        /// Constant equality target value (used when `value_param` is `None`).
        value: PropertyValue,
        /// Optional runtime `$parameter` name for schema-cached template plans.
        value_param: Option<String>,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Deduplicated lookup across multiple indexed labels for `:A|B` disjunctions.
    MultiPropertyIndexSeek {
        /// Variable bound to each matching node.
        var: String,
        /// Indexed disjunctive labels.
        labels: Vec<String>,
        /// Indexed property key.
        property: String,
        /// Constant equality target value (used when `value_param` is `None`).
        value: PropertyValue,
        /// Optional runtime `$parameter` name for schema-cached template plans.
        value_param: Option<String>,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Runtime correlated lookup via a secondary `(label, property)` equality index driven by
    /// upstream bound expressions (e.g., `UNWIND $rows AS r MATCH (a:Person {uid: r[0]})`).
    PropertyIndexJoin {
        /// Upstream driving plan providing bindings referenced by `value_expr`.
        input: Box<PhysicalPlan>,
        /// Variable bound to each matching node.
        var: String,
        /// Indexed label.
        label: String,
        /// Indexed property key.
        property: String,
        /// Runtime expression evaluated per upstream row for the index key.
        value_expr: PlanExpr,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Ordered range scan via a secondary `(label, property)` range index.
    PropertyRangeSeek {
        /// Variable bound to each matching node.
        var: String,
        /// Indexed label.
        label: String,
        /// Indexed property key.
        property: String,
        /// Lower bound of the range scan.
        lower: RangeBound,
        /// Upper bound of the range scan.
        upper: RangeBound,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Row-level predicate filter.
    Filter {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Filter predicate (only rows evaluating to `Bool(true)` pass).
        predicate: PlanExpr,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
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
        /// Fused post-expand predicate evaluated inline inside the neighbor loop.
        post_filter: Option<PlanExpr>,
        /// Optional pushed-down early-stop row limit (applied AFTER `post_filter`).
        early_limit: Option<usize>,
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
        /// Fused post-expand predicate evaluated inline on candidate endpoints.
        post_filter: Option<PlanExpr>,
        /// Optional pushed-down early-stop row limit (applied AFTER `post_filter`).
        early_limit: Option<usize>,
    },
    /// Breadth-first shortest path search between already-bound endpoints
    /// (`shortestPath(...)` or `allShortestPaths(...)`).
    ShortestPath {
        /// Upstream plan providing bound `from_var` and `to_var` endpoints.
        input: Box<PhysicalPlan>,
        /// Single shortest path or all shortest paths of minimal length.
        mode: ShortestPathMode,
        /// Bound start node variable.
        from_var: String,
        /// Bound target node variable.
        to_var: String,
        /// Optional path variable bound to the shortest `Path`.
        path_var: Option<String>,
        /// Optional edge-list variable bound to the traversed edges.
        edge_list_var: Option<String>,
        /// Traversal direction from `from_var` toward `to_var`.
        direction: Direction,
        /// Allowed relationship types (empty matches any type).
        rel_types: Vec<String>,
        /// Minimum hop count.
        min_hops: usize,
        /// Optional maximum hop count (`None` uses executor safety limit).
        max_hops: Option<usize>,
        /// Inline edge property checks applied to every traversed hop.
        edge_properties: Vec<(String, PlanExpr)>,
        /// Fused post-match predicate.
        post_filter: Option<PlanExpr>,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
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
    /// Left-outer apply for `OPTIONAL MATCH`.
    OptionalMatch {
        /// Outer input subplan.
        input: Box<PhysicalPlan>,
        /// Inner subplan executed per outer row with `PhysicalPlan::Argument`.
        inner: Box<PhysicalPlan>,
        /// Newly introduced user-visible variables set to `Null` when `inner` matches 0 rows.
        new_vars: Vec<String>,
    },
    /// Intermediate projection for `WITH` preserving lightweight `NodeId`/`EdgeId` entity bindings.
    WithProject {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Projected `WITH` items.
        items: Vec<ReturnSpec>,
        /// When `true`, keeps pre-`WITH` bindings temporarily so downstream `Sort` can reference them.
        keep_input_bindings: bool,
    },
    /// Restricts row bindings to the variables exported by `WITH` and clears `used_edges`.
    ResetScope {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Variable names that remain in scope after `WITH`.
        keep_vars: Vec<String>,
    },
    /// Expands a list expression into rows (`UNWIND`).
    Unwind {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Expression evaluating to a list (or scalar/null).
        expr: PlanExpr,
        /// Variable name bound to each element.
        alias: String,
        /// Optional pushed-down early-stop row limit.
        early_limit: Option<usize>,
    },
    /// Match-or-create execution for `MERGE`.
    MergeOp {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Pattern to create when `match_plan` yields 0 rows.
        pattern: PatternSpec,
        /// Probe subplan (with `PhysicalPlan::Argument` leaf) tested per incoming row.
        match_plan: Box<PhysicalPlan>,
        /// `ON CREATE SET` mutations.
        on_create: Vec<SetSpec>,
        /// `ON MATCH SET` mutations.
        on_match: Vec<SetSpec>,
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
    /// Applies property and label removals per input row.
    RemoveOp {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Removals to apply.
        items: Vec<RemoveSpec>,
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
    /// Creates a secondary property index (exact or ordered range) via `GraphStore`.
    CreateIndexOp {
        /// Exact-match or ordered range index kind.
        kind: IndexKind,
        /// Optional explicit index name.
        #[serde(default)]
        name: Option<String>,
        /// Node label to index.
        label: String,
        /// Property key to index.
        property: String,
        /// Whether `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// Drops a secondary property index (exact or ordered range) via `GraphStore`.
    DropIndexOp {
        /// Exact-match or ordered range index kind.
        kind: IndexKind,
        /// Node label whose index is dropped.
        label: String,
        /// Property key whose index is dropped.
        property: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// Drops a named index (`DROP INDEX <name> [IF EXISTS]`).
    DropNamedIndexOp {
        /// Index name to drop.
        name: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// Creates a uniqueness constraint via `GraphStore`.
    CreateConstraintOp {
        /// Constrained node label.
        label: String,
        /// Constrained property key.
        property: String,
        /// Whether `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// Drops a uniqueness constraint via `GraphStore`.
    DropConstraintOp {
        /// Constrained node label.
        label: String,
        /// Constrained property key.
        property: String,
        /// Whether `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// Executes side-effecting updating clauses for each list element, passing outer rows downstream.
    ForeachOp {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Loop variable name bound in the inner scoped row.
        variable: String,
        /// List expression evaluated per outer row.
        list: PlanExpr,
        /// Compiled updating body rooted at `PhysicalPlan::Argument`.
        body: Box<PhysicalPlan>,
    },
    /// Executes an inner subquery (`CALL { ... }`) and joins its output rows with each outer row.
    CallSubquery {
        /// Upstream plan.
        input: Box<PhysicalPlan>,
        /// Compiled subquery plan.
        subquery: Box<PhysicalPlan>,
        /// Output columns returned by `subquery` (empty for side-effect-only unit subqueries).
        output_columns: Vec<String>,
        /// Whether `subquery` imports variables from `input` via an initial `WITH`.
        correlated: bool,
    },
    /// Executes a procedure (`CALL algo.* / db.* / apoc.* / custom.*`) per incoming row.
    CallProcedure {
        /// Upstream plan (`SingleRow` when standalone, or upstream rows when chained).
        input: Box<PhysicalPlan>,
        /// Procedure name (matched case-insensitively).
        name: String,
        /// Positional argument expressions evaluated per incoming row.
        args: Vec<PlanExpr>,
        /// Ordered `(canonical_procedure_col, local_bound_name)` yield mappings.
        yield_columns: Vec<(String, String)>,
        /// Optional `WHERE` predicate applied to each yielded row.
        where_clause: Option<PlanExpr>,
        /// When `true` (final/standalone `CALL`), populates `row.projected` for output.
        project_output: bool,
        /// Execution mode (`Read` vs `Write`) captured from the registry at plan time.
        #[serde(default)]
        mode: ProcedureMode,
        /// Whether this procedure yields no columns (`ProcedureOutput::Void`).
        #[serde(default)]
        is_void: bool,
        /// Whether this procedure opens/commits its own internal transactions (e.g. `apoc.periodic.iterate`).
        #[serde(default)]
        manages_own_tx: bool,
    },
    /// Introspects metadata via `GraphStore` (`SHOW INDEXES` / `CONSTRAINTS` / `LABELS` / `RELATIONSHIP TYPES`).
    ShowOp(ShowKind),
    /// Lists active transactions (`SHOW TRANSACTIONS`).
    ShowTransactionsOp {
        /// Optional transaction ID filter expressions.
        ids: Vec<PlanExpr>,
        /// `(canonical_column, local_output_name)` pairs.
        yield_columns: Vec<(String, String)>,
        /// Optional `WHERE` predicate filtering yielded rows.
        where_clause: Option<PlanExpr>,
    },
    /// Terminates active transactions (`TERMINATE TRANSACTIONS`).
    TerminateTransactionsOp {
        /// Target transaction ID expressions.
        ids: Vec<PlanExpr>,
        /// `(canonical_column, local_output_name)` pairs.
        yield_columns: Vec<(String, String)>,
        /// Optional `WHERE` predicate filtering yielded rows.
        where_clause: Option<PlanExpr>,
    },
    /// Begins an explicit ACID transaction via `GraphStore::begin_transaction`.
    BeginTransactionOp,
    /// Commits the active ACID transaction via `GraphStore::commit_transaction`.
    CommitTransactionOp,
    /// Rolls back the active ACID transaction via `GraphStore::rollback_transaction`.
    RollbackTransactionOp,
    /// Evaluates `RETURN` projection expressions and builds output columns.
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
        /// Optional `SKIP` expression.
        skip: Option<PlanExpr>,
        /// Optional `LIMIT` expression.
        limit: Option<PlanExpr>,
    },
    /// Combines rows from two query branches (`UNION` / `UNION ALL`).
    Union {
        /// Left query branch.
        left: Box<PhysicalPlan>,
        /// Right query branch.
        right: Box<PhysicalPlan>,
        /// `true` for `UNION ALL`, `false` for deduplicating `UNION`.
        all: bool,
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

    /// Formats a single-line summary for this operator node (shared by `EXPLAIN` and `PROFILE`).
    pub(crate) fn operator_summary(&self) -> String {
        match self {
            Self::SingleRow => "SingleRow".to_owned(),
            Self::Argument => "Argument".to_owned(),
            Self::AllNodesScan { var, early_limit } => {
                let lim = format_limit_tag(*early_limit);
                format!("AllNodesScan ({var}){lim}")
            }
            Self::LabelScan {
                var,
                label,
                early_limit,
            } => {
                let lim = format_limit_tag(*early_limit);
                format!("LabelScan ({var}:{label}){lim}")
            }
            Self::MultiLabelScan {
                var,
                labels,
                early_limit,
            } => {
                let lim = format_limit_tag(*early_limit);
                format!("MultiLabelScan ({var}:{}){lim}", labels.join("|"))
            }
            Self::PropertyIndexSeek {
                var,
                label,
                property,
                value,
                value_param,
                early_limit,
            } => {
                let lim = format_limit_tag(*early_limit);
                if let Some(pname) = value_param {
                    format!("PropertyIndexSeek ({var}:{label} {{{property} = ${pname}}}){lim}")
                } else {
                    format!("PropertyIndexSeek ({var}:{label} {{{property} = {value}}}){lim}")
                }
            }
            Self::MultiPropertyIndexSeek {
                var,
                labels,
                property,
                value,
                value_param,
                early_limit,
            } => {
                let lim = format_limit_tag(*early_limit);
                let lspec = labels.join("|");
                if let Some(pname) = value_param {
                    format!("MultiPropertyIndexSeek ({var}:{lspec} {{{property} = ${pname}}}){lim}")
                } else {
                    format!("MultiPropertyIndexSeek ({var}:{lspec} {{{property} = {value}}}){lim}")
                }
            }
            Self::PropertyIndexJoin {
                var,
                label,
                property,
                value_expr,
                early_limit,
                ..
            } => {
                let lim = format_limit_tag(*early_limit);
                format!("PropertyIndexJoin ({var}:{label} {{{property} = {value_expr}}}){lim}")
            }
            Self::PropertyRangeSeek {
                var,
                label,
                property,
                lower,
                upper,
                early_limit,
            } => {
                let range = format_range_bounds(lower, upper);
                let lim = format_limit_tag(*early_limit);
                format!("PropertyRangeSeek ({var}:{label} {{{property} in {range}}}){lim}")
            }
            Self::Filter {
                predicate,
                early_limit,
                ..
            } => {
                let lim = format_limit_tag(*early_limit);
                format!("Filter {predicate}{lim}")
            }
            Self::Expand {
                from_var,
                to_var,
                edge_var,
                direction,
                rel_types,
                to_labels,
                target_bound,
                post_filter,
                early_limit,
                ..
            } => {
                let arrow = format_rel_arrow(*direction, edge_var.as_deref(), rel_types, None);
                let labels = format_labels(to_labels);
                let bound_tag = if *target_bound { " [bound]" } else { "" };
                let filter_tag = format_filter_tag(post_filter.as_ref());
                let lim_tag = format_limit_tag(*early_limit);
                format!(
                    "Expand ({from_var}){arrow}({to_var}{labels}){bound_tag}{filter_tag}{lim_tag}"
                )
            }
            Self::VarLengthExpand {
                from_var,
                to_var,
                edge_list_var,
                direction,
                rel_types,
                min_hops,
                max_hops,
                to_labels,
                target_bound,
                post_filter,
                early_limit,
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
                let filter_tag = format_filter_tag(post_filter.as_ref());
                let lim_tag = format_limit_tag(*early_limit);
                format!(
                    "VarLengthExpand ({from_var}){arrow}({to_var}{labels}){bound_tag}{filter_tag}{lim_tag}"
                )
            }
            Self::ShortestPath {
                mode,
                from_var,
                to_var,
                path_var,
                edge_list_var,
                direction,
                rel_types,
                min_hops,
                max_hops,
                post_filter,
                early_limit,
                ..
            } => {
                let op_name = match mode {
                    ShortestPathMode::Single => "ShortestPath",
                    ShortestPathMode::All => "AllShortestPaths",
                };
                let arrow = format_rel_arrow(
                    *direction,
                    edge_list_var.as_deref(),
                    rel_types,
                    Some((*min_hops, *max_hops)),
                );
                let pfx = path_var
                    .as_deref()
                    .map_or_else(String::new, |p| format!("{p} = "));
                let filter_tag = format_filter_tag(post_filter.as_ref());
                let lim_tag = format_limit_tag(*early_limit);
                format!("{op_name} {pfx}({from_var}){arrow}({to_var}){filter_tag}{lim_tag}")
            }
            Self::BindPath {
                path_var,
                start_var,
                segments,
                ..
            } => format!(
                "BindPath {path_var} = ({start_var}, {} hops)",
                segments.len()
            ),
            Self::CartesianProduct { .. } => "CartesianProduct".to_owned(),
            Self::OptionalMatch { new_vars, .. } => {
                format!("OptionalMatch nullable=[{}]", new_vars.join(", "))
            }
            Self::WithProject { items, .. } => {
                let cols: Vec<&str> = items.iter().map(|i| i.output_name.as_str()).collect();
                format!("With [{}]", cols.join(", "))
            }
            Self::ResetScope { keep_vars, .. } => format!("Scope [{}]", keep_vars.join(", ")),
            Self::Unwind {
                expr,
                alias,
                early_limit,
                ..
            } => {
                let lim = format_limit_tag(*early_limit);
                format!("Unwind {expr} AS {alias}{lim}")
            }
            Self::MergeOp {
                on_create,
                on_match,
                ..
            } => format!(
                "MergeOp (on_create={}, on_match={})",
                on_create.len(),
                on_match.len()
            ),
            Self::CreateOp { patterns, .. } => format!(
                "CreateOp ({} pattern{})",
                patterns.len(),
                if patterns.len() == 1 { "" } else { "s" }
            ),
            Self::SetOp { items, .. } => format!("SetOp ({} items)", items.len()),
            Self::RemoveOp { items, .. } => format!("RemoveOp ({} items)", items.len()),
            Self::DeleteOp { detach, exprs, .. } => {
                let kind = if *detach { "DETACH DELETE" } else { "DELETE" };
                let targets: Vec<String> = exprs.iter().map(ToString::to_string).collect();
                format!("DeleteOp {kind} [{}]", targets.join(", "))
            }
            Self::CreateIndexOp {
                kind,
                name,
                label,
                property,
                if_not_exists,
            } => {
                let kind_tag = match kind {
                    IndexKind::Exact => "",
                    IndexKind::Range => " RANGE",
                };
                let name_tag = match name {
                    Some(n) => format!(" {n}"),
                    None => String::new(),
                };
                let ine = if *if_not_exists { " IF NOT EXISTS" } else { "" };
                format!("CreateIndexOp{kind_tag}{name_tag}{ine} (:{label} {{{property}}})")
            }
            Self::DropIndexOp {
                kind,
                label,
                property,
                if_exists,
            } => {
                let kind_tag = match kind {
                    IndexKind::Exact => "",
                    IndexKind::Range => " RANGE",
                };
                let ie = if *if_exists { " IF EXISTS" } else { "" };
                format!("DropIndexOp{kind_tag}{ie} (:{label} {{{property}}})")
            }
            Self::DropNamedIndexOp { name, if_exists } => {
                let ie = if *if_exists { " IF EXISTS" } else { "" };
                format!("DropNamedIndexOp {name}{ie}")
            }
            Self::CreateConstraintOp {
                label,
                property,
                if_not_exists,
            } => {
                let ine = if *if_not_exists { " IF NOT EXISTS" } else { "" };
                format!("CreateConstraintOp{ine} (:{label} {{{property}}} IS UNIQUE)")
            }
            Self::DropConstraintOp {
                label,
                property,
                if_exists,
            } => {
                let ie = if *if_exists { " IF EXISTS" } else { "" };
                format!("DropConstraintOp{ie} (:{label} {{{property}}} IS UNIQUE)")
            }
            Self::ForeachOp { variable, list, .. } => {
                format!("ForeachOp ({variable} IN {list})")
            }
            Self::CallSubquery {
                output_columns,
                correlated,
                ..
            } => {
                let tag = if *correlated { " [correlated]" } else { "" };
                format!("CallSubquery [{}]{tag}", output_columns.join(", "))
            }
            Self::CallProcedure {
                name,
                args,
                yield_columns,
                where_clause,
                ..
            } => {
                let args_s: Vec<String> = args.iter().map(ToString::to_string).collect();
                let yields_s: Vec<&str> = yield_columns
                    .iter()
                    .map(|(_, local)| local.as_str())
                    .collect();
                let filter_tag = format_filter_tag(where_clause.as_ref());
                format!(
                    "CallProcedure {name}({}) YIELD [{}]{filter_tag}",
                    args_s.join(", "),
                    yields_s.join(", ")
                )
            }
            Self::ShowOp(kind) => match kind {
                ShowKind::Indexes => "ShowIndexes".to_owned(),
                ShowKind::Constraints => "ShowConstraints".to_owned(),
                ShowKind::Labels => "ShowLabels".to_owned(),
                ShowKind::RelationshipTypes => "ShowRelationshipTypes".to_owned(),
            },
            Self::ShowTransactionsOp { yield_columns, .. } => {
                let cols: Vec<&str> = yield_columns.iter().map(|(_, l)| l.as_str()).collect();
                format!("ShowTransactionsOp [{}]", cols.join(", "))
            }
            Self::TerminateTransactionsOp { yield_columns, .. } => {
                let cols: Vec<&str> = yield_columns.iter().map(|(_, l)| l.as_str()).collect();
                format!("TerminateTransactionsOp [{}]", cols.join(", "))
            }
            Self::BeginTransactionOp => "BeginTransaction".to_owned(),
            Self::CommitTransactionOp => "CommitTransaction".to_owned(),
            Self::RollbackTransactionOp => "RollbackTransaction".to_owned(),
            Self::Project { items, .. } => {
                let cols: Vec<&str> = items.iter().map(|i| i.output_name.as_str()).collect();
                format!("Project [{}]", cols.join(", "))
            }
            Self::Aggregate {
                group_by,
                aggregates,
                ..
            } => {
                let groups: Vec<String> =
                    group_by.iter().map(|(k, e)| format!("{k}={e}")).collect();
                let aggs: Vec<String> =
                    aggregates.iter().map(|(k, a)| format!("{k}={a}")).collect();
                format!(
                    "Aggregate group_by=[{}] aggs=[{}]",
                    groups.join(", "),
                    aggs.join(", ")
                )
            }
            Self::Distinct { .. } => "Distinct".to_owned(),
            Self::Sort { items, .. } => {
                let keys: Vec<String> = items
                    .iter()
                    .map(|s| format!("{} {}", s.expr, if s.ascending { "ASC" } else { "DESC" }))
                    .collect();
                format!("Sort [{}]", keys.join(", "))
            }
            Self::SkipLimit { skip, limit, .. } => {
                let skip_s = skip
                    .as_ref()
                    .map_or_else(|| "None".to_owned(), |e| format!("Some({e})"));
                let lim_s = limit
                    .as_ref()
                    .map_or_else(|| "None".to_owned(), |e| format!("Some({e})"));
                format!("SkipLimit skip={skip_s} limit={lim_s}")
            }
            Self::Union { all, .. } => {
                if *all {
                    "UnionAll".to_owned()
                } else {
                    "Union".to_owned()
                }
            }
        }
    }

    fn write_explain(&self, out: &mut String, depth: usize) {
        let indent = "  ".repeat(depth);
        out.push_str(&indent);
        out.push_str(&self.operator_summary());
        out.push('\n');

        match self {
            Self::SingleRow
            | Self::Argument
            | Self::AllNodesScan { .. }
            | Self::LabelScan { .. }
            | Self::MultiLabelScan { .. }
            | Self::PropertyIndexSeek { .. }
            | Self::MultiPropertyIndexSeek { .. }
            | Self::PropertyRangeSeek { .. }
            | Self::CreateIndexOp { .. }
            | Self::DropIndexOp { .. }
            | Self::DropNamedIndexOp { .. }
            | Self::CreateConstraintOp { .. }
            | Self::DropConstraintOp { .. }
            | Self::ShowOp(_)
            | Self::ShowTransactionsOp { .. }
            | Self::TerminateTransactionsOp { .. }
            | Self::BeginTransactionOp
            | Self::CommitTransactionOp
            | Self::RollbackTransactionOp => {}

            Self::Filter { input, .. }
            | Self::PropertyIndexJoin { input, .. }
            | Self::Expand { input, .. }
            | Self::VarLengthExpand { input, .. }
            | Self::ShortestPath { input, .. }
            | Self::BindPath { input, .. }
            | Self::WithProject { input, .. }
            | Self::ResetScope { input, .. }
            | Self::Unwind { input, .. }
            | Self::CreateOp { input, .. }
            | Self::SetOp { input, .. }
            | Self::RemoveOp { input, .. }
            | Self::DeleteOp { input, .. }
            | Self::CallProcedure { input, .. }
            | Self::Project { input, .. }
            | Self::Aggregate { input, .. }
            | Self::Distinct { input }
            | Self::Sort { input, .. }
            | Self::SkipLimit { input, .. } => {
                input.write_explain(out, depth + 1);
            }

            Self::CartesianProduct { left, right } | Self::Union { left, right, .. } => {
                left.write_explain(out, depth + 1);
                right.write_explain(out, depth + 1);
            }
            Self::OptionalMatch { input, inner, .. } => {
                input.write_explain(out, depth + 1);
                inner.write_explain(out, depth + 1);
            }
            Self::MergeOp {
                input, match_plan, ..
            } => {
                input.write_explain(out, depth + 1);
                match_plan.write_explain(out, depth + 1);
            }
            Self::ForeachOp { input, body, .. } => {
                input.write_explain(out, depth + 1);
                body.write_explain(out, depth + 1);
            }
            Self::CallSubquery {
                input, subquery, ..
            } => {
                input.write_explain(out, depth + 1);
                subquery.write_explain(out, depth + 1);
            }
        }
    }
}

fn format_range_bounds(lower: &RangeBound, upper: &RangeBound) -> String {
    let (l_delim, l_val) = match lower {
        RangeBound::Unbounded => ('(', String::new()),
        RangeBound::Included(v) => ('[', v.to_string()),
        RangeBound::Excluded(v) => ('(', v.to_string()),
    };
    let (eq_str, u_val, u_delim) = match upper {
        RangeBound::Unbounded => ("", String::new(), ')'),
        RangeBound::Included(v) => ("=", v.to_string(), ']'),
        RangeBound::Excluded(v) => ("", v.to_string(), ')'),
    };
    format!("{l_delim}{l_val}..{eq_str}{u_val}{u_delim}")
}

fn format_filter_tag(filter: Option<&PlanExpr>) -> String {
    match filter {
        Some(f) => format!(" [filter={f}]"),
        None => String::new(),
    }
}

fn format_limit_tag(limit: Option<usize>) -> String {
    match limit {
        Some(n) => format!(" [limit={n}]"),
        None => String::new(),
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
        let empty = QueryParams::new();
        self.plan_with_params(store, logical, &empty)
    }

    /// Compiles a `LogicalPlan` into an optimized `PhysicalPlan`, resolving known query
    /// parameters (`$name`) during index-seek selection and `LIMIT` pushdown.
    pub fn plan_with_params<S: GraphStore>(
        &self,
        store: &S,
        logical: &LogicalPlan,
        params: &QueryParams,
    ) -> Result<PhysicalPlan> {
        self.plan_with_registry(
            store,
            logical,
            params,
            ProcedureRegistry::default_builtins(),
        )
    }

    /// Compiles a `LogicalPlan` into an optimized `PhysicalPlan` using a custom [`ProcedureRegistry`].
    pub fn plan_with_registry<S: GraphStore>(
        &self,
        store: &S,
        logical: &LogicalPlan,
        params: &QueryParams,
        registry: &ProcedureRegistry,
    ) -> Result<PhysicalPlan> {
        let mut ctx = PlanBuildContext::new(registry);
        let (plan, _bound_vars) = self.plan_node(store, logical, None, params, &mut ctx)?;
        Ok(optimize_physical_plan_with_params(plan, params))
    }

    /// Compiles a parameter-independent [`PhysicalPlan`] template reusable across distinct
    /// [`QueryParams`] bindings for the same schema version, using runtime `value_param` seeks
    /// for `var.prop = $param` predicates. Returns `Ok(None)` when planning depends on runtime
    /// parameter values (e.g., parameterized `LIMIT`/`SKIP` or range-indexed comparisons).
    pub fn plan_template<S: GraphStore>(
        &self,
        store: &S,
        logical: &LogicalPlan,
    ) -> Result<Option<PhysicalPlan>> {
        self.plan_template_with_registry(store, logical, ProcedureRegistry::default_builtins())
    }

    /// Compiles a parameter-independent [`PhysicalPlan`] template using a custom [`ProcedureRegistry`].
    pub fn plan_template_with_registry<S: GraphStore>(
        &self,
        store: &S,
        logical: &LogicalPlan,
        registry: &ProcedureRegistry,
    ) -> Result<Option<PhysicalPlan>> {
        let empty = QueryParams::new();
        let mut ctx = PlanBuildContext {
            template_mode: true,
            ..PlanBuildContext::new(registry)
        };
        let (plan, _bound_vars) = self.plan_node(store, logical, None, &empty, &mut ctx)?;
        if ctx.template_blocked {
            return Ok(None);
        }
        Ok(Some(optimize_physical_plan_with_params(plan, &empty)))
    }

    /// Builds an early-stopping (`limit=1`) physical probe plan for `EXISTS(<pattern>)`
    /// using the set of variables already bound in the enclosing row.
    pub(crate) fn plan_exists_probe<S: GraphStore>(
        &self,
        store: &S,
        pattern: &PatternSpec,
        bound_vars: &BTreeSet<String>,
        params: &QueryParams,
    ) -> Result<PhysicalPlan> {
        let mut ctx = PlanBuildContext::new(ProcedureRegistry::default_builtins());
        let (plan, _) = self.plan_match_over(
            store,
            PhysicalPlan::Argument,
            bound_vars.clone(),
            bound_vars.is_empty(),
            std::slice::from_ref(pattern),
            None,
            params,
            &mut ctx,
        )?;
        let mut opt = optimize_physical_plan_with_params(plan, params);
        try_push_early_limit(&mut opt, 1);
        Ok(opt)
    }

    /// Compiles a correlated or uncorrelated subquery expression (`EXISTS { ... }`,
    /// `COUNT { ... }`, `COLLECT { ... }`) using the enclosing row's bound variables and `registry`.
    pub(crate) fn plan_subquery_expr_with_registry<S: GraphStore>(
        &self,
        store: &S,
        subquery: &LogicalPlan,
        bound_vars: &BTreeSet<String>,
        params: &QueryParams,
        limit_one: bool,
        registry: &ProcedureRegistry,
    ) -> Result<PhysicalPlan> {
        let rewritten = replace_all_single_row_with_argument(subquery);
        let mut ctx = PlanBuildContext::new(registry);
        let (plan, _) = self.plan_node(store, &rewritten, Some(bound_vars), params, &mut ctx)?;
        let mut opt = optimize_physical_plan_with_params(plan, params);
        if limit_one {
            try_push_early_limit(&mut opt, 1);
        }
        Ok(opt)
    }

    fn plan_node<S: GraphStore>(
        &self,
        store: &S,
        logical: &LogicalPlan,
        arg_bound: Option<&BTreeSet<String>>,
        params: &QueryParams,
        ctx: &mut PlanBuildContext<'_>,
    ) -> Result<(PhysicalPlan, BTreeSet<String>)> {
        match logical {
            LogicalPlan::SingleRow => Ok((PhysicalPlan::SingleRow, BTreeSet::new())),

            LogicalPlan::Argument => Ok((
                PhysicalPlan::Argument,
                arg_bound.cloned().unwrap_or_default(),
            )),

            LogicalPlan::Match {
                input,
                patterns,
                predicate,
            } => {
                let (base_plan, bound_vars) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                let is_single = matches!(base_plan, PhysicalPlan::SingleRow)
                    || (matches!(base_plan, PhysicalPlan::Argument) && bound_vars.is_empty());
                self.plan_match_over(
                    store,
                    base_plan,
                    bound_vars,
                    is_single,
                    patterns,
                    predicate.as_ref(),
                    params,
                    ctx,
                )
            }

            LogicalPlan::OptionalMatch {
                input,
                patterns,
                predicate,
            } => {
                let (outer_plan, outer_bound) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                let (inner_plan, inner_bound) = self.plan_match_over(
                    store,
                    PhysicalPlan::Argument,
                    outer_bound.clone(),
                    outer_bound.is_empty(),
                    patterns,
                    predicate.as_ref(),
                    params,
                    ctx,
                )?;
                let new_vars: Vec<String> = inner_bound
                    .iter()
                    .filter(|v| !v.starts_with("__") && !outer_bound.contains(*v))
                    .cloned()
                    .collect();
                let mut out_bound = outer_bound;
                for v in &new_vars {
                    out_bound.insert(v.clone());
                }
                Ok((
                    PhysicalPlan::OptionalMatch {
                        input: Box::new(outer_plan),
                        inner: Box::new(inner_plan),
                        new_vars,
                    },
                    out_bound,
                ))
            }

            LogicalPlan::With {
                input,
                distinct,
                items,
                order_by,
                skip,
                limit,
                where_clause,
            } => self.plan_with(
                store,
                input,
                *distinct,
                items,
                order_by,
                skip.as_ref(),
                limit.as_ref(),
                where_clause.as_ref(),
                arg_bound,
                params,
                ctx,
            ),

            LogicalPlan::Unwind { input, expr, alias } => {
                let (input_plan, mut bound_vars) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                bound_vars.insert(alias.clone());
                Ok((
                    PhysicalPlan::Unwind {
                        input: Box::new(input_plan),
                        expr: expr.clone(),
                        alias: alias.clone(),
                        early_limit: None,
                    },
                    bound_vars,
                ))
            }

            LogicalPlan::Merge {
                input,
                pattern,
                on_create,
                on_match,
            } => {
                let (input_plan, mut bound_vars) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                validate_merge_pattern(pattern)?;
                let (match_plan, _) = self.plan_match_over(
                    store,
                    PhysicalPlan::Argument,
                    bound_vars.clone(),
                    bound_vars.is_empty(),
                    std::slice::from_ref(pattern),
                    None,
                    params,
                    ctx,
                )?;
                collect_pattern_defined_vars(pattern, &mut bound_vars);
                Ok((
                    PhysicalPlan::MergeOp {
                        input: Box::new(input_plan),
                        pattern: pattern.clone(),
                        match_plan: Box::new(match_plan),
                        on_create: on_create.clone(),
                        on_match: on_match.clone(),
                    },
                    bound_vars,
                ))
            }

            LogicalPlan::Create { input, patterns } => {
                let (input_plan, mut bound_vars) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                validate_create_patterns(patterns)?;
                for pat in patterns {
                    collect_pattern_defined_vars(pat, &mut bound_vars);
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
                let (input_plan, bound_vars) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                Ok((
                    PhysicalPlan::SetOp {
                        input: Box::new(input_plan),
                        items: items.clone(),
                    },
                    bound_vars,
                ))
            }

            LogicalPlan::Remove { input, items } => {
                let (input_plan, bound_vars) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                Ok((
                    PhysicalPlan::RemoveOp {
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
                let (input_plan, bound_vars) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                Ok((
                    PhysicalPlan::DeleteOp {
                        input: Box::new(input_plan),
                        detach: *detach,
                        exprs: exprs.clone(),
                    },
                    bound_vars,
                ))
            }

            LogicalPlan::CreateIndex {
                kind,
                name,
                label,
                property,
                if_not_exists,
            } => Ok((
                PhysicalPlan::CreateIndexOp {
                    kind: *kind,
                    name: name.clone(),
                    label: label.clone(),
                    property: property.clone(),
                    if_not_exists: *if_not_exists,
                },
                BTreeSet::new(),
            )),

            LogicalPlan::DropIndex {
                kind,
                label,
                property,
                if_exists,
            } => Ok((
                PhysicalPlan::DropIndexOp {
                    kind: *kind,
                    label: label.clone(),
                    property: property.clone(),
                    if_exists: *if_exists,
                },
                BTreeSet::new(),
            )),

            LogicalPlan::DropNamedIndex { name, if_exists } => Ok((
                PhysicalPlan::DropNamedIndexOp {
                    name: name.clone(),
                    if_exists: *if_exists,
                },
                BTreeSet::new(),
            )),

            LogicalPlan::CreateConstraint {
                label,
                property,
                if_not_exists,
            } => Ok((
                PhysicalPlan::CreateConstraintOp {
                    label: label.clone(),
                    property: property.clone(),
                    if_not_exists: *if_not_exists,
                },
                BTreeSet::new(),
            )),

            LogicalPlan::DropConstraint {
                label,
                property,
                if_exists,
            } => Ok((
                PhysicalPlan::DropConstraintOp {
                    label: label.clone(),
                    property: property.clone(),
                    if_exists: *if_exists,
                },
                BTreeSet::new(),
            )),

            LogicalPlan::Foreach {
                input,
                variable,
                list,
                body,
            } => {
                let (input_plan, outer_bound) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                let mut inner_bound = outer_bound.clone();
                inner_bound.insert(variable.clone());
                let (body_plan, _) =
                    self.plan_node(store, body, Some(&inner_bound), params, ctx)?;
                Ok((
                    PhysicalPlan::ForeachOp {
                        input: Box::new(input_plan),
                        variable: variable.clone(),
                        list: list.clone(),
                        body: Box::new(body_plan),
                    },
                    outer_bound,
                ))
            }

            LogicalPlan::CallSubquery { input, subquery } => {
                let (input_plan, outer_bound) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                let (sub_plan, output_columns, correlated) =
                    self.plan_call_subquery(store, subquery, &outer_bound, params, ctx)?;
                let mut out_bound = outer_bound;
                for col in &output_columns {
                    out_bound.insert(col.clone());
                }
                Ok((
                    PhysicalPlan::CallSubquery {
                        input: Box::new(input_plan),
                        subquery: Box::new(sub_plan),
                        output_columns,
                        correlated,
                    },
                    out_bound,
                ))
            }

            LogicalPlan::CallProcedure {
                input,
                name,
                args,
                yield_items,
                yield_all,
                where_clause,
                project_output,
            } => {
                let (input_plan, mut out_bound) =
                    self.plan_node(store, input, arg_bound, params, ctx)?;
                let proc = ctx
                    .registry
                    .get_procedure(name)
                    .ok_or_else(|| GraphError::Planning(format!("unknown procedure `{name}`")))?;
                let output = proc.output();
                let yield_columns = resolve_columns_yield(
                    output.columns(),
                    &format!("procedure `{name}`"),
                    yield_items,
                    *yield_all,
                )?;
                for (_, local) in &yield_columns {
                    out_bound.insert(local.clone());
                }
                Ok((
                    PhysicalPlan::CallProcedure {
                        input: Box::new(input_plan),
                        name: name.clone(),
                        args: args.clone(),
                        yield_columns,
                        where_clause: where_clause.clone(),
                        project_output: *project_output,
                        mode: proc.mode(),
                        is_void: output.is_void(),
                        manages_own_tx: proc.manages_own_transactions(),
                    },
                    out_bound,
                ))
            }

            LogicalPlan::Show(kind) => Ok((PhysicalPlan::ShowOp(*kind), BTreeSet::new())),
            LogicalPlan::ShowTransactions {
                ids,
                yield_items,
                yield_all,
                where_clause,
            } => {
                const SCHEMA: &[&str] = &[
                    "database",
                    "transactionId",
                    "currentQueryId",
                    "status",
                    "startTime",
                    "currentQuery",
                ];
                let yield_columns =
                    resolve_columns_yield(SCHEMA, "SHOW TRANSACTIONS", yield_items, *yield_all)?;
                Ok((
                    PhysicalPlan::ShowTransactionsOp {
                        ids: ids.clone(),
                        yield_columns,
                        where_clause: where_clause.clone(),
                    },
                    BTreeSet::new(),
                ))
            }
            LogicalPlan::TerminateTransactions {
                ids,
                yield_items,
                yield_all,
                where_clause,
            } => {
                const SCHEMA: &[&str] = &["transactionId", "username", "message"];
                let yield_columns = resolve_columns_yield(
                    SCHEMA,
                    "TERMINATE TRANSACTIONS",
                    yield_items,
                    *yield_all,
                )?;
                Ok((
                    PhysicalPlan::TerminateTransactionsOp {
                        ids: ids.clone(),
                        yield_columns,
                        where_clause: where_clause.clone(),
                    },
                    BTreeSet::new(),
                ))
            }
            LogicalPlan::BeginTransaction => {
                Ok((PhysicalPlan::BeginTransactionOp, BTreeSet::new()))
            }
            LogicalPlan::CommitTransaction => {
                Ok((PhysicalPlan::CommitTransactionOp, BTreeSet::new()))
            }
            LogicalPlan::RollbackTransaction => {
                Ok((PhysicalPlan::RollbackTransactionOp, BTreeSet::new()))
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
                skip.as_ref(),
                limit.as_ref(),
                arg_bound,
                params,
                ctx,
            ),

            LogicalPlan::Union { left, right, all } => {
                let (left_plan, left_bound) =
                    self.plan_node(store, left, arg_bound, params, ctx)?;
                let (right_plan, _right_bound) =
                    self.plan_node(store, right, arg_bound, params, ctx)?;
                let left_cols = physical_output_columns(&left_plan);
                let right_cols = physical_output_columns(&right_plan);
                if left_cols.is_empty() || right_cols.is_empty() {
                    return Err(GraphError::Planning(
                        "all branches of UNION must end with a RETURN clause".to_owned(),
                    ));
                }
                if left_cols != right_cols {
                    return Err(GraphError::Planning(format!(
                        "all sub queries in a UNION must have the same return columns (left={left_cols:?}, right={right_cols:?})"
                    )));
                }
                Ok((
                    PhysicalPlan::Union {
                        left: Box::new(left_plan),
                        right: Box::new(right_plan),
                        all: *all,
                    },
                    left_bound,
                ))
            }
        }
    }

    fn plan_call_subquery<S: GraphStore>(
        &self,
        store: &S,
        subquery: &LogicalPlan,
        outer_bound: &BTreeSet<String>,
        params: &QueryParams,
        ctx: &mut PlanBuildContext<'_>,
    ) -> Result<(PhysicalPlan, Vec<String>, bool)> {
        if let LogicalPlan::Union { left, right, all } = subquery {
            let (left_plan, left_cols, left_corr) =
                self.plan_call_subquery(store, left, outer_bound, params, ctx)?;
            let (right_plan, right_cols, right_corr) =
                self.plan_call_subquery(store, right, outer_bound, params, ctx)?;
            if left_cols.is_empty() || right_cols.is_empty() {
                return Err(GraphError::Planning(
                    "all branches of UNION must end with a RETURN clause".to_owned(),
                ));
            }
            if left_cols != right_cols {
                return Err(GraphError::Planning(format!(
                    "all sub queries in a UNION must have the same return columns (left={left_cols:?}, right={right_cols:?})"
                )));
            }
            return Ok((
                PhysicalPlan::Union {
                    left: Box::new(left_plan),
                    right: Box::new(right_plan),
                    all: *all,
                },
                left_cols,
                left_corr || right_corr,
            ));
        }

        let is_correlated = starts_with_importing_with(subquery, outer_bound);
        let (plan, _) = if is_correlated {
            let rewritten = replace_bottom_single_row_with_argument(subquery);
            self.plan_node(store, &rewritten, Some(outer_bound), params, ctx)?
        } else {
            self.plan_node(store, subquery, None, params, ctx)?
        };
        let cols = physical_output_columns(&plan);
        Ok((plan, cols, is_correlated))
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_match_over<S: GraphStore>(
        &self,
        store: &S,
        base_plan: PhysicalPlan,
        mut bound_vars: BTreeSet<String>,
        mut is_initial_single_row: bool,
        patterns: &[PatternSpec],
        where_predicate: Option<&PlanExpr>,
        params: &QueryParams,
        ctx: &mut PlanBuildContext<'_>,
    ) -> Result<(PhysicalPlan, BTreeSet<String>)> {
        let mut current_plan = base_plan;

        if patterns.is_empty() {
            if let Some(pred) = where_predicate {
                current_plan = PhysicalPlan::Filter {
                    input: Box::new(current_plan),
                    predicate: pred.clone(),
                    early_limit: None,
                };
            }
            return Ok((current_plan, bound_vars));
        }

        // 1. Collect normalized nodes, edges, shortestPath specs, and inline property predicates.
        let mut node_infos: BTreeMap<String, PlannedNodeInfo> = BTreeMap::new();
        let mut edges: Vec<PlannedEdge> = Vec::new();
        let mut path_defs: Vec<PlannedPathDef> = Vec::new();
        let mut shortest_path_defs: Vec<PlannedShortestPath> = Vec::new();
        let mut remaining_predicates: Vec<PlanExpr> = Vec::new();

        for pattern in patterns {
            if let Some(mode) = pattern.shortest_path {
                if pattern.segments.len() != 1 {
                    let fn_name = match mode {
                        ShortestPathMode::Single => "shortestPath()",
                        ShortestPathMode::All => "allShortestPaths()",
                    };
                    return Err(GraphError::Planning(format!(
                        "{fn_name} requires a pattern with exactly one relationship"
                    )));
                }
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
                let (rel, next_node) = &pattern.segments[0];
                let end_var = match &next_node.variable {
                    Some(v) => v.clone(),
                    None => ctx.next_anon_node(),
                };
                register_node_info(
                    &mut node_infos,
                    &end_var,
                    next_node,
                    &mut remaining_predicates,
                );
                let mut dedup_types = Vec::with_capacity(rel.rel_types.len());
                for rt in &rel.rel_types {
                    if !dedup_types.iter().any(|existing| existing == rt) {
                        dedup_types.push(rt.clone());
                    }
                }
                let (min_hops, max_hops) = match rel.length {
                    Some(len) => (len.min, len.max),
                    None => (1, Some(1)),
                };
                shortest_path_defs.push(PlannedShortestPath {
                    mode,
                    path_var: pattern.path_var.clone(),
                    from_var: start_var,
                    to_var: end_var,
                    edge_list_var: rel.variable.clone(),
                    direction: rel.direction,
                    rel_types: dedup_types,
                    min_hops,
                    max_hops,
                    edge_properties: rel.properties.clone(),
                });
                continue;
            }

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
                } else if !is_initial_single_row
                    && !bound_vars.is_empty()
                    && find_dynamic_index_join_anchor(
                        store,
                        &nodes,
                        &node_infos,
                        &remaining_predicates,
                        &bound_vars,
                    )
                    .is_some()
                {
                    1
                } else {
                    nodes
                        .iter()
                        .map(|n| {
                            estimate_anchor(
                                store,
                                n,
                                &node_infos,
                                &remaining_predicates,
                                params,
                                ctx.template_mode,
                            )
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
                let mut sb = bound_vars.clone();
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
            } else if !is_initial_single_row && !bound_vars.is_empty() {
                if let Some((anchor_var, label, property, value_expr, consumed_pred_idx)) =
                    find_dynamic_index_join_anchor(
                        store,
                        &comp_nodes,
                        &node_infos,
                        &remaining_predicates,
                        &bound_vars,
                    )
                {
                    if consumed_pred_idx < remaining_predicates.len() {
                        remaining_predicates.remove(consumed_pred_idx);
                    }
                    remove_redundant_has_label(&mut remaining_predicates, &anchor_var, &label);
                    add_extra_label_filters(
                        &node_infos,
                        &anchor_var,
                        Some(&label),
                        None,
                        &mut remaining_predicates,
                    );
                    let prev = std::mem::replace(&mut current_plan, PhysicalPlan::SingleRow);
                    let mut p = PhysicalPlan::PropertyIndexJoin {
                        input: Box::new(prev),
                        var: anchor_var.clone(),
                        label,
                        property,
                        value_expr,
                        early_limit: None,
                    };
                    let mut sb = bound_vars.clone();
                    sb.insert(anchor_var);
                    p = pushdown_applicable_filters(p, &sb, &mut remaining_predicates);
                    (p, sb, true)
                } else {
                    let anchor_choice = select_best_anchor(
                        store,
                        &comp_nodes,
                        &node_infos,
                        &remaining_predicates,
                        params,
                        ctx.template_mode,
                    );
                    if ctx.template_mode
                        && !matches!(anchor_choice.scan, AnchorScan::PropertyIndexSeek { .. })
                        && comp_has_param_range_on_range_prop(
                            store,
                            &comp_nodes,
                            &node_infos,
                            &remaining_predicates,
                        )
                    {
                        ctx.template_blocked = true;
                    }
                    let anchor_var = anchor_choice.var.clone();
                    let mut p = materialize_anchor_scan(
                        anchor_choice.scan,
                        &anchor_var,
                        &node_infos,
                        &mut remaining_predicates,
                    );
                    let mut sb = BTreeSet::new();
                    sb.insert(anchor_var);
                    p = pushdown_applicable_filters(p, &sb, &mut remaining_predicates);
                    (p, sb, false)
                }
            } else {
                let anchor_choice = select_best_anchor(
                    store,
                    &comp_nodes,
                    &node_infos,
                    &remaining_predicates,
                    params,
                    ctx.template_mode,
                );
                if ctx.template_mode
                    && !matches!(anchor_choice.scan, AnchorScan::PropertyIndexSeek { .. })
                    && comp_has_param_range_on_range_prop(
                        store,
                        &comp_nodes,
                        &node_infos,
                        &remaining_predicates,
                    )
                {
                    ctx.template_blocked = true;
                }
                let anchor_var = anchor_choice.var.clone();
                let mut p = materialize_anchor_scan(
                    anchor_choice.scan,
                    &anchor_var,
                    &node_infos,
                    &mut remaining_predicates,
                );
                let mut sb = BTreeSet::new();
                sb.insert(anchor_var);
                p = pushdown_applicable_filters(p, &sb, &mut remaining_predicates);
                (p, sb, false)
            };

            // Iteratively expand all edges belonging to this connected component.
            loop {
                let next_edge_idx =
                    pick_next_edge(&edges, &comp_set, &sub_bound, &node_infos, store);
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

                for l in &to_labels {
                    remove_redundant_has_label(&mut remaining_predicates, &to_var, l);
                }
                add_extra_label_disjunction_filters(
                    &node_infos,
                    &to_var,
                    None,
                    &mut remaining_predicates,
                );

                let rel_types = edges[edge_idx].rel_types.clone();
                let edge_var = edges[edge_idx].edge_var.clone();
                let edge_properties = edges[edge_idx].properties.clone();
                let length = edges[edge_idx].length;

                edges[edge_idx].expanded = true;
                edges[edge_idx].expanded_reversed = !expand_from_left;

                sub_bound.insert(to_var.clone());
                if let Some(ev) = &edge_var {
                    sub_bound.insert(ev.clone());
                }

                // Fuse predicates that are newly evaluable right into Expand / VarLengthExpand!
                let post_filter =
                    extract_applicable_predicate(&sub_bound, &mut remaining_predicates);

                subplan = match length {
                    None => PhysicalPlan::Expand {
                        input: Box::new(subplan),
                        from_var,
                        to_var,
                        edge_var,
                        direction: dir,
                        rel_types,
                        to_labels,
                        target_bound,
                        edge_properties,
                        post_filter,
                        early_limit: None,
                    },
                    Some(len_spec) => PhysicalPlan::VarLengthExpand {
                        input: Box::new(subplan),
                        from_var,
                        to_var,
                        edge_list_var: edge_var,
                        direction: dir,
                        rel_types,
                        min_hops: len_spec.min,
                        max_hops: len_spec.max,
                        to_labels,
                        target_bound,
                        edge_properties,
                        post_filter,
                        early_limit: None,
                    },
                };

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

                // Push down any predicates that newly reference path_var.
                subplan =
                    pushdown_applicable_filters(subplan, &sub_bound, &mut remaining_predicates);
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
                current_plan = pushdown_applicable_filters(
                    current_plan,
                    &bound_vars,
                    &mut remaining_predicates,
                );
            }
        }

        // Emit ShortestPath operators once both endpoints are bound.
        for sp in shortest_path_defs {
            if let Some(pv) = &sp.path_var {
                bound_vars.insert(pv.clone());
            }
            if let Some(ev) = &sp.edge_list_var {
                bound_vars.insert(ev.clone());
            }
            let post_filter = extract_applicable_predicate(&bound_vars, &mut remaining_predicates);
            current_plan = PhysicalPlan::ShortestPath {
                input: Box::new(current_plan),
                mode: sp.mode,
                from_var: sp.from_var,
                to_var: sp.to_var,
                path_var: sp.path_var,
                edge_list_var: sp.edge_list_var,
                direction: sp.direction,
                rel_types: sp.rel_types,
                min_hops: sp.min_hops,
                max_hops: sp.max_hops,
                edge_properties: sp.edge_properties,
                post_filter,
                early_limit: None,
            };
        }

        // Attach any leftover predicates (e.g., constant predicates like `1 = 2`, or EXISTS with local vars).
        if let Some(rest) = PlanExpr::and_all(remaining_predicates) {
            current_plan = PhysicalPlan::Filter {
                input: Box::new(current_plan),
                predicate: rest,
                early_limit: None,
            };
        }

        Ok((current_plan, bound_vars))
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_with<S: GraphStore>(
        &self,
        store: &S,
        input: &LogicalPlan,
        distinct: bool,
        items: &[ReturnSpec],
        order_by: &[SortSpec],
        skip: Option<&PlanExpr>,
        limit: Option<&PlanExpr>,
        where_clause: Option<&PlanExpr>,
        arg_bound: Option<&BTreeSet<String>>,
        params: &QueryParams,
        ctx: &mut PlanBuildContext<'_>,
    ) -> Result<(PhysicalPlan, BTreeSet<String>)> {
        let (mut plan, bound_vars) = self.plan_node(store, input, arg_bound, params, ctx)?;
        let expanded_items = expand_wildcards(items, &bound_vars, "WITH")?;

        let has_aggregate = expanded_items.iter().any(|i| i.expr.contains_aggregate())
            || order_by.iter().any(|s| s.expr.contains_aggregate());

        let (proj_items, sort_items) = if has_aggregate {
            build_aggregate_stage(&mut plan, &expanded_items, order_by, ctx)?
        } else {
            (expanded_items, order_by.to_vec())
        };

        let keep_vars: Vec<String> = proj_items.iter().map(|i| i.output_name.clone()).collect();
        let needs_deferred_scope = !sort_items.is_empty() && !distinct && !has_aggregate;

        plan = PhysicalPlan::WithProject {
            input: Box::new(plan),
            items: proj_items,
            keep_input_bindings: needs_deferred_scope,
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
            if ctx.template_mode
                && (skip.is_some_and(PlanExpr::contains_parameter)
                    || limit.is_some_and(PlanExpr::contains_parameter))
            {
                ctx.template_blocked = true;
            }
            plan = PhysicalPlan::SkipLimit {
                input: Box::new(plan),
                skip: skip.cloned(),
                limit: limit.cloned(),
            };
        }

        if needs_deferred_scope {
            plan = PhysicalPlan::ResetScope {
                input: Box::new(plan),
                keep_vars: keep_vars.clone(),
            };
        }

        if let Some(pred) = where_clause {
            plan = PhysicalPlan::Filter {
                input: Box::new(plan),
                predicate: pred.clone(),
                early_limit: None,
            };
        }

        let new_bound: BTreeSet<String> = keep_vars.into_iter().collect();
        Ok((plan, new_bound))
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_project<S: GraphStore>(
        &self,
        store: &S,
        input: &LogicalPlan,
        distinct: bool,
        items: &[ReturnSpec],
        order_by: &[SortSpec],
        skip: Option<&PlanExpr>,
        limit: Option<&PlanExpr>,
        arg_bound: Option<&BTreeSet<String>>,
        params: &QueryParams,
        ctx: &mut PlanBuildContext<'_>,
    ) -> Result<(PhysicalPlan, BTreeSet<String>)> {
        let (mut plan, bound_vars) = self.plan_node(store, input, arg_bound, params, ctx)?;
        let expanded_items = expand_wildcards(items, &bound_vars, "RETURN")?;

        let has_aggregate = expanded_items.iter().any(|i| i.expr.contains_aggregate())
            || order_by.iter().any(|s| s.expr.contains_aggregate());

        let (proj_items, sort_items) = if has_aggregate {
            build_aggregate_stage(&mut plan, &expanded_items, order_by, ctx)?
        } else {
            (expanded_items, order_by.to_vec())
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
            if ctx.template_mode
                && (skip.is_some_and(PlanExpr::contains_parameter)
                    || limit.is_some_and(PlanExpr::contains_parameter))
            {
                ctx.template_blocked = true;
            }
            plan = PhysicalPlan::SkipLimit {
                input: Box::new(plan),
                skip: skip.cloned(),
                limit: limit.cloned(),
            };
        }

        Ok((plan, bound_vars))
    }
}

fn expand_wildcards(
    items: &[ReturnSpec],
    bound_vars: &BTreeSet<String>,
    clause_name: &str,
) -> Result<Vec<ReturnSpec>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if matches!(item.expr, PlanExpr::Wildcard) {
            let visible: Vec<&String> =
                bound_vars.iter().filter(|v| !v.starts_with("__")).collect();
            if visible.is_empty() {
                return Err(GraphError::Planning(format!(
                    "{clause_name} * cannot be used when no variables are in scope"
                )));
            }
            for var in visible {
                out.push(ReturnSpec {
                    expr: PlanExpr::Variable(var.clone()),
                    alias: None,
                    output_name: var.clone(),
                });
            }
        } else {
            out.push(item.clone());
        }
    }
    Ok(out)
}

fn build_aggregate_stage(
    plan: &mut PhysicalPlan,
    items: &[ReturnSpec],
    order_by: &[SortSpec],
    ctx: &mut PlanBuildContext<'_>,
) -> Result<(Vec<ReturnSpec>, Vec<SortSpec>)> {
    let mut group_by: Vec<(String, PlanExpr)> = Vec::new();
    let mut aggregates: Vec<(String, AggregateExpr)> = Vec::new();
    let mut rewritten_items = Vec::with_capacity(items.len());

    for item in items {
        if item.expr.contains_aggregate() {
            let rewritten_expr =
                rewrite_aggregate_expr(&item.expr, &mut group_by, &mut aggregates, ctx)?;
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

    let aliases: BTreeSet<String> = items.iter().filter_map(|i| i.alias.clone()).collect();

    let mut rewritten_sort = Vec::with_capacity(order_by.len());
    for s in order_by {
        let expr =
            rewrite_sort_after_aggregate(&s.expr, &aliases, &mut group_by, &mut aggregates, ctx)?;
        rewritten_sort.push(SortSpec {
            expr,
            ascending: s.ascending,
        });
    }

    let prev = std::mem::replace(plan, PhysicalPlan::SingleRow);
    *plan = PhysicalPlan::Aggregate {
        input: Box::new(prev),
        group_by,
        aggregates,
    };

    Ok((rewritten_items, rewritten_sort))
}

/// Returns `true` if a single-branch `CALL { ... }` subquery begins with an importing `WITH`
/// clause referencing any variable bound in the enclosing outer scope (or `*`).
fn starts_with_importing_with(plan: &LogicalPlan, outer_bound: &BTreeSet<String>) -> bool {
    if outer_bound.is_empty() {
        return false;
    }
    match plan {
        LogicalPlan::With {
            input,
            items,
            where_clause,
            ..
        } if matches!(input.as_ref(), LogicalPlan::SingleRow) => {
            items.iter().any(|item| {
                matches!(item.expr, PlanExpr::Wildcard)
                    || item
                        .expr
                        .referenced_vars()
                        .iter()
                        .any(|v| outer_bound.contains(v))
            }) || where_clause
                .as_ref()
                .is_some_and(|w| w.referenced_vars().iter().any(|v| outer_bound.contains(v)))
        }
        LogicalPlan::Match { input, .. }
        | LogicalPlan::OptionalMatch { input, .. }
        | LogicalPlan::With { input, .. }
        | LogicalPlan::Unwind { input, .. }
        | LogicalPlan::Merge { input, .. }
        | LogicalPlan::Create { input, .. }
        | LogicalPlan::Set { input, .. }
        | LogicalPlan::Remove { input, .. }
        | LogicalPlan::Delete { input, .. }
        | LogicalPlan::Foreach { input, .. }
        | LogicalPlan::CallSubquery { input, .. }
        | LogicalPlan::CallProcedure { input, .. }
        | LogicalPlan::Project { input, .. } => starts_with_importing_with(input, outer_bound),
        LogicalPlan::SingleRow
        | LogicalPlan::Argument
        | LogicalPlan::CreateIndex { .. }
        | LogicalPlan::DropIndex { .. }
        | LogicalPlan::DropNamedIndex { .. }
        | LogicalPlan::CreateConstraint { .. }
        | LogicalPlan::DropConstraint { .. }
        | LogicalPlan::Show(_)
        | LogicalPlan::ShowTransactions { .. }
        | LogicalPlan::TerminateTransactions { .. }
        | LogicalPlan::BeginTransaction
        | LogicalPlan::CommitTransaction
        | LogicalPlan::RollbackTransaction
        | LogicalPlan::Union { .. } => false,
    }
}

/// Replaces the bottom-most `LogicalPlan::SingleRow` leaf of a single-branch query with
/// `LogicalPlan::Argument` so an importing `WITH` receives the enclosing outer row.
fn replace_bottom_single_row_with_argument(plan: &LogicalPlan) -> LogicalPlan {
    replace_single_row_with_argument_inner(plan, false)
}

/// Replaces every bottom-most `LogicalPlan::SingleRow` leaf (including across `Union` branches)
/// with `LogicalPlan::Argument` so correlated subquery expressions (`EXISTS {}`, `COUNT {}`,
/// `COLLECT {}`) receive the enclosing outer row.
fn replace_all_single_row_with_argument(plan: &LogicalPlan) -> LogicalPlan {
    replace_single_row_with_argument_inner(plan, true)
}

fn replace_single_row_with_argument_inner(plan: &LogicalPlan, recurse_union: bool) -> LogicalPlan {
    match plan {
        LogicalPlan::SingleRow => LogicalPlan::Argument,
        LogicalPlan::Match {
            input,
            patterns,
            predicate,
        } => LogicalPlan::Match {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            patterns: patterns.clone(),
            predicate: predicate.clone(),
        },
        LogicalPlan::OptionalMatch {
            input,
            patterns,
            predicate,
        } => LogicalPlan::OptionalMatch {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            patterns: patterns.clone(),
            predicate: predicate.clone(),
        },
        LogicalPlan::With {
            input,
            distinct,
            items,
            order_by,
            skip,
            limit,
            where_clause,
        } => LogicalPlan::With {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            distinct: *distinct,
            items: items.clone(),
            order_by: order_by.clone(),
            skip: skip.clone(),
            limit: limit.clone(),
            where_clause: where_clause.clone(),
        },
        LogicalPlan::Unwind { input, expr, alias } => LogicalPlan::Unwind {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            expr: expr.clone(),
            alias: alias.clone(),
        },
        LogicalPlan::Merge {
            input,
            pattern,
            on_create,
            on_match,
        } => LogicalPlan::Merge {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            pattern: pattern.clone(),
            on_create: on_create.clone(),
            on_match: on_match.clone(),
        },
        LogicalPlan::Create { input, patterns } => LogicalPlan::Create {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            patterns: patterns.clone(),
        },
        LogicalPlan::Set { input, items } => LogicalPlan::Set {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            items: items.clone(),
        },
        LogicalPlan::Remove { input, items } => LogicalPlan::Remove {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            items: items.clone(),
        },
        LogicalPlan::Delete {
            input,
            detach,
            exprs,
        } => LogicalPlan::Delete {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            detach: *detach,
            exprs: exprs.clone(),
        },
        LogicalPlan::Foreach {
            input,
            variable,
            list,
            body,
        } => LogicalPlan::Foreach {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            variable: variable.clone(),
            list: list.clone(),
            body: body.clone(),
        },
        LogicalPlan::CallSubquery { input, subquery } => LogicalPlan::CallSubquery {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            subquery: subquery.clone(),
        },
        LogicalPlan::CallProcedure {
            input,
            name,
            args,
            yield_items,
            yield_all,
            where_clause,
            project_output,
        } => LogicalPlan::CallProcedure {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            name: name.clone(),
            args: args.clone(),
            yield_items: yield_items.clone(),
            yield_all: *yield_all,
            where_clause: where_clause.clone(),
            project_output: *project_output,
        },
        LogicalPlan::Project {
            input,
            distinct,
            items,
            order_by,
            skip,
            limit,
        } => LogicalPlan::Project {
            input: Box::new(replace_single_row_with_argument_inner(input, recurse_union)),
            distinct: *distinct,
            items: items.clone(),
            order_by: order_by.clone(),
            skip: skip.clone(),
            limit: limit.clone(),
        },
        LogicalPlan::Union { left, right, all } if recurse_union => LogicalPlan::Union {
            left: Box::new(replace_single_row_with_argument_inner(left, true)),
            right: Box::new(replace_single_row_with_argument_inner(right, true)),
            all: *all,
        },
        other => other.clone(),
    }
}

/// Post-planning physical optimization pass:
/// 1. Fuses `Filter` directly into `Expand`, `VarLengthExpand`, and `ShortestPath`.
/// 2. Combines stacked `Filter` nodes.
/// 3. Pushes `early_limit` down from `SkipLimit` through 1-to-1 operators into the nearest
///    filter-complete scan / expand / unwind / filter operator (never past unfused filters, `Sort`,
///    `Distinct`, `Aggregate`, or mutations).
fn optimize_physical_plan_with_params(plan: PhysicalPlan, params: &QueryParams) -> PhysicalPlan {
    let plan = match plan {
        PhysicalPlan::Filter {
            input,
            predicate,
            early_limit,
        } => {
            let opt_in = optimize_physical_plan_with_params(*input, params);
            match opt_in {
                PhysicalPlan::Expand {
                    input: exp_in,
                    from_var,
                    to_var,
                    edge_var,
                    direction,
                    rel_types,
                    to_labels,
                    target_bound,
                    edge_properties,
                    post_filter,
                    early_limit: exp_lim,
                } => PhysicalPlan::Expand {
                    input: exp_in,
                    from_var,
                    to_var,
                    edge_var,
                    direction,
                    rel_types,
                    to_labels,
                    target_bound,
                    edge_properties,
                    post_filter: PlanExpr::combine_opt(post_filter, Some(predicate)),
                    early_limit: combine_limits(exp_lim, early_limit),
                },
                PhysicalPlan::VarLengthExpand {
                    input: exp_in,
                    from_var,
                    to_var,
                    edge_list_var,
                    direction,
                    rel_types,
                    min_hops,
                    max_hops,
                    to_labels,
                    target_bound,
                    edge_properties,
                    post_filter,
                    early_limit: exp_lim,
                } => PhysicalPlan::VarLengthExpand {
                    input: exp_in,
                    from_var,
                    to_var,
                    edge_list_var,
                    direction,
                    rel_types,
                    min_hops,
                    max_hops,
                    to_labels,
                    target_bound,
                    edge_properties,
                    post_filter: PlanExpr::combine_opt(post_filter, Some(predicate)),
                    early_limit: combine_limits(exp_lim, early_limit),
                },
                PhysicalPlan::ShortestPath {
                    input: sp_in,
                    mode,
                    from_var,
                    to_var,
                    path_var,
                    edge_list_var,
                    direction,
                    rel_types,
                    min_hops,
                    max_hops,
                    edge_properties,
                    post_filter,
                    early_limit: sp_lim,
                } => PhysicalPlan::ShortestPath {
                    input: sp_in,
                    mode,
                    from_var,
                    to_var,
                    path_var,
                    edge_list_var,
                    direction,
                    rel_types,
                    min_hops,
                    max_hops,
                    edge_properties,
                    post_filter: PlanExpr::combine_opt(post_filter, Some(predicate)),
                    early_limit: combine_limits(sp_lim, early_limit),
                },
                PhysicalPlan::Filter {
                    input: inner_in,
                    predicate: inner_pred,
                    early_limit: inner_lim,
                } => PhysicalPlan::Filter {
                    input: inner_in,
                    predicate: PlanExpr::Binary {
                        left: Box::new(inner_pred),
                        op: PlanBinaryOp::And,
                        right: Box::new(predicate),
                    },
                    early_limit: combine_limits(inner_lim, early_limit),
                },
                other => PhysicalPlan::Filter {
                    input: Box::new(other),
                    predicate,
                    early_limit,
                },
            }
        }

        PhysicalPlan::PropertyIndexJoin {
            input,
            var,
            label,
            property,
            value_expr,
            early_limit,
        } => PhysicalPlan::PropertyIndexJoin {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            var,
            label,
            property,
            value_expr,
            early_limit,
        },

        PhysicalPlan::Expand {
            input,
            from_var,
            to_var,
            edge_var,
            direction,
            rel_types,
            to_labels,
            target_bound,
            edge_properties,
            post_filter,
            early_limit,
        } => PhysicalPlan::Expand {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            from_var,
            to_var,
            edge_var,
            direction,
            rel_types,
            to_labels,
            target_bound,
            edge_properties,
            post_filter,
            early_limit,
        },

        PhysicalPlan::VarLengthExpand {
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
            edge_properties,
            post_filter,
            early_limit,
        } => PhysicalPlan::VarLengthExpand {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            from_var,
            to_var,
            edge_list_var,
            direction,
            rel_types,
            min_hops,
            max_hops,
            to_labels,
            target_bound,
            edge_properties,
            post_filter,
            early_limit,
        },

        PhysicalPlan::ShortestPath {
            input,
            mode,
            from_var,
            to_var,
            path_var,
            edge_list_var,
            direction,
            rel_types,
            min_hops,
            max_hops,
            edge_properties,
            post_filter,
            early_limit,
        } => PhysicalPlan::ShortestPath {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            mode,
            from_var,
            to_var,
            path_var,
            edge_list_var,
            direction,
            rel_types,
            min_hops,
            max_hops,
            edge_properties,
            post_filter,
            early_limit,
        },

        PhysicalPlan::BindPath {
            input,
            path_var,
            start_var,
            segments,
        } => PhysicalPlan::BindPath {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            path_var,
            start_var,
            segments,
        },

        PhysicalPlan::CartesianProduct { left, right } => PhysicalPlan::CartesianProduct {
            left: Box::new(optimize_physical_plan_with_params(*left, params)),
            right: Box::new(optimize_physical_plan_with_params(*right, params)),
        },

        PhysicalPlan::OptionalMatch {
            input,
            inner,
            new_vars,
        } => PhysicalPlan::OptionalMatch {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            inner: Box::new(optimize_physical_plan_with_params(*inner, params)),
            new_vars,
        },

        PhysicalPlan::WithProject {
            input,
            items,
            keep_input_bindings,
        } => PhysicalPlan::WithProject {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            items,
            keep_input_bindings,
        },

        PhysicalPlan::ResetScope { input, keep_vars } => PhysicalPlan::ResetScope {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            keep_vars,
        },

        PhysicalPlan::Unwind {
            input,
            expr,
            alias,
            early_limit,
        } => PhysicalPlan::Unwind {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            expr,
            alias,
            early_limit,
        },

        PhysicalPlan::MergeOp {
            input,
            pattern,
            match_plan,
            on_create,
            on_match,
        } => PhysicalPlan::MergeOp {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            pattern,
            match_plan: Box::new(optimize_physical_plan_with_params(*match_plan, params)),
            on_create,
            on_match,
        },

        PhysicalPlan::CreateOp { input, patterns } => PhysicalPlan::CreateOp {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            patterns,
        },

        PhysicalPlan::SetOp { input, items } => PhysicalPlan::SetOp {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            items,
        },

        PhysicalPlan::RemoveOp { input, items } => PhysicalPlan::RemoveOp {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            items,
        },

        PhysicalPlan::DeleteOp {
            input,
            detach,
            exprs,
        } => PhysicalPlan::DeleteOp {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            detach,
            exprs,
        },

        PhysicalPlan::ForeachOp {
            input,
            variable,
            list,
            body,
        } => PhysicalPlan::ForeachOp {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            variable,
            list,
            body: Box::new(optimize_physical_plan_with_params(*body, params)),
        },

        PhysicalPlan::CallSubquery {
            input,
            subquery,
            output_columns,
            correlated,
        } => PhysicalPlan::CallSubquery {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            subquery: Box::new(optimize_physical_plan_with_params(*subquery, params)),
            output_columns,
            correlated,
        },

        PhysicalPlan::CallProcedure {
            input,
            name,
            args,
            yield_columns,
            where_clause,
            project_output,
            mode,
            is_void,
            manages_own_tx,
        } => PhysicalPlan::CallProcedure {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            name,
            args,
            yield_columns,
            where_clause,
            project_output,
            mode,
            is_void,
            manages_own_tx,
        },

        PhysicalPlan::Project { input, items } => PhysicalPlan::Project {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            items,
        },

        PhysicalPlan::Aggregate {
            input,
            group_by,
            aggregates,
        } => PhysicalPlan::Aggregate {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            group_by,
            aggregates,
        },

        PhysicalPlan::Distinct { input } => PhysicalPlan::Distinct {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
        },

        PhysicalPlan::Sort { input, items } => PhysicalPlan::Sort {
            input: Box::new(optimize_physical_plan_with_params(*input, params)),
            items,
        },

        PhysicalPlan::SkipLimit { input, skip, limit } => {
            let mut opt_in = optimize_physical_plan_with_params(*input, params);
            if let Some(needed) = try_static_needed(skip.as_ref(), limit.as_ref(), params) {
                try_push_early_limit(&mut opt_in, needed);
            }
            PhysicalPlan::SkipLimit {
                input: Box::new(opt_in),
                skip,
                limit,
            }
        }

        PhysicalPlan::Union { left, right, all } => PhysicalPlan::Union {
            left: Box::new(optimize_physical_plan_with_params(*left, params)),
            right: Box::new(optimize_physical_plan_with_params(*right, params)),
            all,
        },

        leaf => leaf,
    };

    plan
}

fn combine_limits(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn try_static_needed(
    skip: Option<&PlanExpr>,
    limit: Option<&PlanExpr>,
    params: &QueryParams,
) -> Option<usize> {
    let lim_val = limit?.try_eval_const_with_params(params)?.as_i64()?;
    if lim_val < 0 {
        return None;
    }
    let skip_val = match skip {
        None => 0_i64,
        Some(se) => {
            let v = se.try_eval_const_with_params(params)?.as_i64()?;
            if v < 0 {
                return None;
            }
            v
        }
    };
    Some((skip_val as usize).saturating_add(lim_val as usize))
}

/// Pushes an early-stop row limit down through strictly 1-to-1 operators (`Project`, `WithProject`,
/// `ResetScope`, `BindPath`) into the first operator whose output rows have already passed all
/// filters (`Expand`, `VarLengthExpand`, `ShortestPath`, `Unwind`, `Filter`, or leaf scans).
///
/// Correctness invariant: NEVER pushes `needed` below an unfused `Filter`, `Sort`, `Distinct`,
/// `Aggregate`, `CartesianProduct`, `OptionalMatch`, `Union`, `CallSubquery`, or mutation operator.
fn try_push_early_limit(plan: &mut PhysicalPlan, needed: usize) {
    match plan {
        PhysicalPlan::Project { input, .. }
        | PhysicalPlan::WithProject { input, .. }
        | PhysicalPlan::ResetScope { input, .. }
        | PhysicalPlan::BindPath { input, .. } => {
            try_push_early_limit(input, needed);
        }
        PhysicalPlan::AllNodesScan { early_limit, .. }
        | PhysicalPlan::LabelScan { early_limit, .. }
        | PhysicalPlan::MultiLabelScan { early_limit, .. }
        | PhysicalPlan::PropertyIndexSeek { early_limit, .. }
        | PhysicalPlan::MultiPropertyIndexSeek { early_limit, .. }
        | PhysicalPlan::PropertyRangeSeek { early_limit, .. }
        | PhysicalPlan::PropertyIndexJoin { early_limit, .. }
        | PhysicalPlan::Filter { early_limit, .. }
        | PhysicalPlan::Expand { early_limit, .. }
        | PhysicalPlan::VarLengthExpand { early_limit, .. }
        | PhysicalPlan::ShortestPath { early_limit, .. }
        | PhysicalPlan::Unwind { early_limit, .. } => {
            *early_limit = combine_limits(*early_limit, Some(needed));
        }
        // Pipeline breakers, mutations, and multi-row join/union operators stop pushdown.
        PhysicalPlan::SingleRow
        | PhysicalPlan::Argument
        | PhysicalPlan::CartesianProduct { .. }
        | PhysicalPlan::OptionalMatch { .. }
        | PhysicalPlan::MergeOp { .. }
        | PhysicalPlan::CreateOp { .. }
        | PhysicalPlan::SetOp { .. }
        | PhysicalPlan::RemoveOp { .. }
        | PhysicalPlan::DeleteOp { .. }
        | PhysicalPlan::CreateIndexOp { .. }
        | PhysicalPlan::DropIndexOp { .. }
        | PhysicalPlan::DropNamedIndexOp { .. }
        | PhysicalPlan::CreateConstraintOp { .. }
        | PhysicalPlan::DropConstraintOp { .. }
        | PhysicalPlan::ForeachOp { .. }
        | PhysicalPlan::CallSubquery { .. }
        | PhysicalPlan::CallProcedure { .. }
        | PhysicalPlan::ShowOp(_)
        | PhysicalPlan::ShowTransactionsOp { .. }
        | PhysicalPlan::TerminateTransactionsOp { .. }
        | PhysicalPlan::BeginTransactionOp
        | PhysicalPlan::CommitTransactionOp
        | PhysicalPlan::RollbackTransactionOp
        | PhysicalPlan::Aggregate { .. }
        | PhysicalPlan::Distinct { .. }
        | PhysicalPlan::Sort { .. }
        | PhysicalPlan::SkipLimit { .. }
        | PhysicalPlan::Union { .. } => {}
    }
}

pub(crate) fn physical_output_columns(plan: &PhysicalPlan) -> Vec<String> {
    match plan {
        PhysicalPlan::Project { items, .. } => {
            items.iter().map(|i| i.output_name.clone()).collect()
        }
        PhysicalPlan::ShowOp(ShowKind::Indexes) => vec!["label".to_owned(), "property".to_owned()],
        PhysicalPlan::ShowOp(ShowKind::Constraints) => {
            vec!["label".to_owned(), "property".to_owned(), "type".to_owned()]
        }
        PhysicalPlan::ShowOp(ShowKind::Labels) => vec!["label".to_owned(), "count".to_owned()],
        PhysicalPlan::ShowOp(ShowKind::RelationshipTypes) => {
            vec!["relationshipType".to_owned(), "count".to_owned()]
        }
        PhysicalPlan::ShowTransactionsOp { yield_columns, .. }
        | PhysicalPlan::TerminateTransactionsOp { yield_columns, .. } => yield_columns
            .iter()
            .map(|(_, local)| local.clone())
            .collect(),
        PhysicalPlan::CallProcedure {
            yield_columns,
            project_output: true,
            is_void: false,
            ..
        } => yield_columns
            .iter()
            .map(|(_, local)| local.clone())
            .collect(),
        PhysicalPlan::Distinct { input }
        | PhysicalPlan::Sort { input, .. }
        | PhysicalPlan::SkipLimit { input, .. }
        | PhysicalPlan::PropertyIndexJoin { input, .. } => physical_output_columns(input),
        PhysicalPlan::Union { left, .. } => physical_output_columns(left),
        _ => Vec::new(),
    }
}

fn collect_pattern_defined_vars(pat: &PatternSpec, out: &mut BTreeSet<String>) {
    if let Some(pv) = &pat.path_var {
        out.insert(pv.clone());
    }
    if let Some(nv) = &pat.start.variable {
        out.insert(nv.clone());
    }
    for (rel, node) in &pat.segments {
        if let Some(rv) = &rel.variable {
            out.insert(rv.clone());
        }
        if let Some(nv) = &node.variable {
            out.insert(nv.clone());
        }
    }
}

#[derive(Debug)]
struct PlanBuildContext<'a> {
    anon_node_seq: usize,
    anon_edge_seq: usize,
    agg_seq: usize,
    grp_seq: usize,
    template_mode: bool,
    template_blocked: bool,
    registry: &'a ProcedureRegistry,
}

impl<'a> PlanBuildContext<'a> {
    fn new(registry: &'a ProcedureRegistry) -> Self {
        Self {
            anon_node_seq: 0,
            anon_edge_seq: 0,
            agg_seq: 0,
            grp_seq: 0,
            template_mode: false,
            template_blocked: false,
            registry,
        }
    }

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
    label_disjunctions: Vec<Vec<String>>,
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
struct PlannedShortestPath {
    mode: ShortestPathMode,
    path_var: Option<String>,
    from_var: String,
    to_var: String,
    edge_list_var: Option<String>,
    direction: Direction,
    rel_types: Vec<String>,
    min_hops: usize,
    max_hops: Option<usize>,
    edge_properties: Vec<(String, PlanExpr)>,
}

#[derive(Debug)]
enum AnchorScan {
    PropertyIndexSeek {
        label: String,
        property: String,
        value: PropertyValue,
        value_param: Option<String>,
        consumed_pred_idx: Option<usize>,
    },
    MultiPropertyIndexSeek {
        labels: Vec<String>,
        property: String,
        value: PropertyValue,
        value_param: Option<String>,
        consumed_pred_idx: Option<usize>,
    },
    PropertyRangeSeek {
        label: String,
        property: String,
        lower: RangeBound,
        upper: RangeBound,
        consumed_pred_indices: BTreeSet<usize>,
    },
    LabelScan {
        label: String,
    },
    MultiLabelScan {
        labels: Vec<String>,
    },
    AllNodesScan,
}

#[derive(Debug)]
struct AnchorCandidate {
    var: String,
    scan: AnchorScan,
    /// Lower tier is strictly preferred:
    /// 0 = PropertyIndexSeek, 1 = PropertyRangeSeek, 2 = LabelScan, 3 = AllNodesScan.
    tier: u8,
    /// Estimated rows touched.
    cardinality: usize,
    /// Tie-breaker: higher selectivity (equality predicate on anchor) lowers rank.
    has_eq_filter: bool,
}

impl AnchorCandidate {
    fn rank_key(&self) -> (u8, usize, bool) {
        (self.tier, self.cardinality, !self.has_eq_filter)
    }

    fn rank_cost(&self) -> usize {
        match self.tier {
            0 => 1,
            1 => 2 + (self.cardinality / 1000).min(7),
            2 => self.cardinality.saturating_add(10),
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
    for group in &spec.label_disjunctions {
        if !group.is_empty() && !info.label_disjunctions.iter().any(|g| g == group) {
            info.label_disjunctions.push(group.clone());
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

fn extract_var_prop_eq<'a>(
    expr: &'a PlanExpr,
    params: &QueryParams,
) -> Option<(&'a str, &'a str, PropertyValue)> {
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
            if let Some(val) = right.try_eval_const_with_params(params) {
                if !val.is_null() {
                    return Some((var.as_str(), key.as_str(), val));
                }
            }
        }
    }

    if let PlanExpr::Property { expr: target, key } = right.as_ref() {
        if let PlanExpr::Variable(var) = target.as_ref() {
            if let Some(val) = left.try_eval_const_with_params(params) {
                if !val.is_null() {
                    return Some((var.as_str(), key.as_str(), val));
                }
            }
        }
    }

    None
}

fn materialize_anchor_scan(
    scan: AnchorScan,
    anchor_var: &str,
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    remaining_predicates: &mut Vec<PlanExpr>,
) -> PhysicalPlan {
    match scan {
        AnchorScan::PropertyIndexSeek {
            label,
            property,
            value,
            value_param,
            consumed_pred_idx,
        } => {
            if let Some(idx) = consumed_pred_idx {
                if idx < remaining_predicates.len() {
                    remaining_predicates.remove(idx);
                }
            }
            remove_redundant_has_label(remaining_predicates, anchor_var, &label);
            add_extra_label_filters(
                node_infos,
                anchor_var,
                Some(&label),
                None,
                remaining_predicates,
            );
            PhysicalPlan::PropertyIndexSeek {
                var: anchor_var.to_owned(),
                label,
                property,
                value,
                value_param,
                early_limit: None,
            }
        }
        AnchorScan::MultiPropertyIndexSeek {
            labels,
            property,
            value,
            value_param,
            consumed_pred_idx,
        } => {
            if let Some(idx) = consumed_pred_idx {
                if idx < remaining_predicates.len() {
                    remaining_predicates.remove(idx);
                }
            }
            add_extra_label_filters(
                node_infos,
                anchor_var,
                None,
                Some(&labels),
                remaining_predicates,
            );
            PhysicalPlan::MultiPropertyIndexSeek {
                var: anchor_var.to_owned(),
                labels,
                property,
                value,
                value_param,
                early_limit: None,
            }
        }
        AnchorScan::PropertyRangeSeek {
            label,
            property,
            lower,
            upper,
            consumed_pred_indices,
        } => {
            if !consumed_pred_indices.is_empty() {
                let mut idx: usize = 0;
                remaining_predicates.retain(|_| {
                    let keep = !consumed_pred_indices.contains(&idx);
                    idx += 1;
                    keep
                });
            }
            remove_redundant_has_label(remaining_predicates, anchor_var, &label);
            add_extra_label_filters(
                node_infos,
                anchor_var,
                Some(&label),
                None,
                remaining_predicates,
            );
            PhysicalPlan::PropertyRangeSeek {
                var: anchor_var.to_owned(),
                label,
                property,
                lower,
                upper,
                early_limit: None,
            }
        }
        AnchorScan::LabelScan { label } => {
            remove_redundant_has_label(remaining_predicates, anchor_var, &label);
            add_extra_label_filters(
                node_infos,
                anchor_var,
                Some(&label),
                None,
                remaining_predicates,
            );
            PhysicalPlan::LabelScan {
                var: anchor_var.to_owned(),
                label,
                early_limit: None,
            }
        }
        AnchorScan::MultiLabelScan { labels } => {
            add_extra_label_filters(
                node_infos,
                anchor_var,
                None,
                Some(&labels),
                remaining_predicates,
            );
            PhysicalPlan::MultiLabelScan {
                var: anchor_var.to_owned(),
                labels,
                early_limit: None,
            }
        }
        AnchorScan::AllNodesScan => {
            add_extra_label_filters(node_infos, anchor_var, None, None, remaining_predicates);
            PhysicalPlan::AllNodesScan {
                var: anchor_var.to_owned(),
                early_limit: None,
            }
        }
    }
}

fn extract_var_prop_dynamic_eq<'a>(
    expr: &'a PlanExpr,
    target_var: &str,
    bound_vars: &BTreeSet<String>,
) -> Option<(&'a str, &'a PlanExpr)> {
    let PlanExpr::Binary {
        left,
        op: PlanBinaryOp::Eq,
        right,
    } = expr
    else {
        return None;
    };

    let check =
        |prop_side: &'a PlanExpr, val_side: &'a PlanExpr| -> Option<(&'a str, &'a PlanExpr)> {
            let PlanExpr::Property { expr: target, key } = prop_side else {
                return None;
            };
            let PlanExpr::Variable(var) = target.as_ref() else {
                return None;
            };
            if var != target_var {
                return None;
            }
            let refs = val_side.referenced_vars();
            if !refs.is_empty() && refs.iter().all(|rv| bound_vars.contains(rv)) {
                Some((key.as_str(), val_side))
            } else {
                None
            }
        };

    check(left.as_ref(), right.as_ref()).or_else(|| check(right.as_ref(), left.as_ref()))
}

fn find_dynamic_index_join_anchor<S: GraphStore>(
    store: &S,
    comp_nodes: &[String],
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    predicates: &[PlanExpr],
    bound_vars: &BTreeSet<String>,
) -> Option<(String, String, String, PlanExpr, usize)> {
    let mut best: Option<(usize, String, String, String, PlanExpr, usize)> = None;
    for var in comp_nodes {
        let labels = node_infos
            .get(var)
            .map(|i| i.labels.as_slice())
            .unwrap_or(&[]);
        if labels.is_empty() {
            continue;
        }
        for (pred_idx, pred) in predicates.iter().enumerate() {
            let Some((key, val_expr)) = extract_var_prop_dynamic_eq(pred, var, bound_vars) else {
                continue;
            };
            for label in labels {
                if store.has_property_index(label, key) {
                    let lcount = store.label_count(label);
                    let replace = match &best {
                        None => true,
                        Some((best_lcount, ..)) => lcount < *best_lcount,
                    };
                    if replace {
                        best = Some((
                            lcount,
                            var.clone(),
                            label.clone(),
                            key.to_owned(),
                            val_expr.clone(),
                            pred_idx,
                        ));
                    }
                }
            }
        }
    }
    best.map(|(_, var, label, key, val_expr, pred_idx)| (var, label, key, val_expr, pred_idx))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ScalarDomain {
    Bool,
    Number,
    String,
}

fn range_scalar_domain(val: &PropertyValue) -> Option<ScalarDomain> {
    match val {
        PropertyValue::Bool(_) => Some(ScalarDomain::Bool),
        PropertyValue::Int(_) => Some(ScalarDomain::Number),
        PropertyValue::Float(f) if !f.is_nan() => Some(ScalarDomain::Number),
        PropertyValue::String(_) => Some(ScalarDomain::String),
        _ => None,
    }
}

/// Computes the tightest lexicographic exclusive upper bound for a `STARTS WITH` string prefix
/// by incrementing the last non-`char::MAX` scalar value (skipping UTF-16 surrogates), or `None`
/// if `prefix` is empty or consists solely of `char::MAX`.
fn next_string_prefix(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(c) = chars.pop() {
        if c == char::MAX {
            continue;
        }
        let next_u32 = u32::from(c) + 1;
        let next_char = char::from_u32(next_u32).or_else(|| char::from_u32(0xE000));
        if let Some(nc) = next_char {
            chars.push(nc);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

#[derive(Debug)]
struct ExtractedRangePred<'a> {
    var: &'a str,
    key: &'a str,
    domain: ScalarDomain,
    lower: RangeBound,
    upper: RangeBound,
}

fn extract_var_prop_range<'a>(
    expr: &'a PlanExpr,
    params: &QueryParams,
) -> Option<ExtractedRangePred<'a>> {
    let PlanExpr::Binary { left, op, right } = expr else {
        return None;
    };

    if matches!(op, PlanBinaryOp::StartsWith) {
        if let PlanExpr::Property { expr: target, key } = left.as_ref() {
            if let PlanExpr::Variable(var) = target.as_ref() {
                if let Some(PropertyValue::String(prefix)) =
                    right.try_eval_const_with_params(params)
                {
                    let upper = match next_string_prefix(&prefix) {
                        Some(next) => RangeBound::Excluded(PropertyValue::String(next)),
                        None => RangeBound::Unbounded,
                    };
                    return Some(ExtractedRangePred {
                        var: var.as_str(),
                        key: key.as_str(),
                        domain: ScalarDomain::String,
                        lower: RangeBound::Included(PropertyValue::String(prefix)),
                        upper,
                    });
                }
            }
        }
        return None;
    }

    if !matches!(
        op,
        PlanBinaryOp::Eq
            | PlanBinaryOp::Lt
            | PlanBinaryOp::Lte
            | PlanBinaryOp::Gt
            | PlanBinaryOp::Gte
    ) {
        return None;
    }

    let (var, key, effective_op, val) =
        if let PlanExpr::Property { expr: target, key } = left.as_ref() {
            if let PlanExpr::Variable(var) = target.as_ref() {
                let val = right.try_eval_const_with_params(params)?;
                (var.as_str(), key.as_str(), *op, val)
            } else {
                return None;
            }
        } else if let PlanExpr::Property { expr: target, key } = right.as_ref() {
            if let PlanExpr::Variable(var) = target.as_ref() {
                let val = left.try_eval_const_with_params(params)?;
                let flipped = match op {
                    PlanBinaryOp::Eq => PlanBinaryOp::Eq,
                    PlanBinaryOp::Lt => PlanBinaryOp::Gt,
                    PlanBinaryOp::Lte => PlanBinaryOp::Gte,
                    PlanBinaryOp::Gt => PlanBinaryOp::Lt,
                    PlanBinaryOp::Gte => PlanBinaryOp::Lte,
                    _ => return None,
                };
                (var.as_str(), key.as_str(), flipped, val)
            } else {
                return None;
            }
        } else {
            return None;
        };

    let domain = range_scalar_domain(&val)?;
    let (lower, upper) = match effective_op {
        PlanBinaryOp::Eq => (RangeBound::Included(val.clone()), RangeBound::Included(val)),
        PlanBinaryOp::Gt => (RangeBound::Excluded(val), RangeBound::Unbounded),
        PlanBinaryOp::Gte => (RangeBound::Included(val), RangeBound::Unbounded),
        PlanBinaryOp::Lt => (RangeBound::Unbounded, RangeBound::Excluded(val)),
        PlanBinaryOp::Lte => (RangeBound::Unbounded, RangeBound::Included(val)),
        _ => return None,
    };

    Some(ExtractedRangePred {
        var,
        key,
        domain,
        lower,
        upper,
    })
}

fn tighten_lower(current: &mut RangeBound, incoming: RangeBound) {
    if matches!(incoming, RangeBound::Unbounded) {
        return;
    }
    if matches!(current, RangeBound::Unbounded) {
        *current = incoming;
        return;
    }
    let (cur_v, cur_excl) = match current {
        RangeBound::Included(v) => (v, false),
        RangeBound::Excluded(v) => (v, true),
        RangeBound::Unbounded => return,
    };
    let (inc_v, inc_excl) = match &incoming {
        RangeBound::Included(v) => (v, false),
        RangeBound::Excluded(v) => (v, true),
        RangeBound::Unbounded => return,
    };
    match inc_v.partial_cmp_cypher(cur_v) {
        Some(Ordering::Greater) => *current = incoming,
        Some(Ordering::Equal) if inc_excl && !cur_excl => *current = incoming,
        _ => {}
    }
}

fn tighten_upper(current: &mut RangeBound, incoming: RangeBound) {
    if matches!(incoming, RangeBound::Unbounded) {
        return;
    }
    if matches!(current, RangeBound::Unbounded) {
        *current = incoming;
        return;
    }
    let (cur_v, cur_excl) = match current {
        RangeBound::Included(v) => (v, false),
        RangeBound::Excluded(v) => (v, true),
        RangeBound::Unbounded => return,
    };
    let (inc_v, inc_excl) = match &incoming {
        RangeBound::Included(v) => (v, false),
        RangeBound::Excluded(v) => (v, true),
        RangeBound::Unbounded => return,
    };
    match inc_v.partial_cmp_cypher(cur_v) {
        Some(Ordering::Less) => *current = incoming,
        Some(Ordering::Equal) if inc_excl && !cur_excl => *current = incoming,
        _ => {}
    }
}

#[derive(Debug)]
struct CombinedRange {
    lower: RangeBound,
    upper: RangeBound,
    consumed: BTreeSet<usize>,
}

#[derive(Debug)]
struct BestRangeCandidate {
    score: (u8, usize),
    label: String,
    property: String,
    lower: RangeBound,
    upper: RangeBound,
    consumed_pred_indices: BTreeSet<usize>,
    est_card: usize,
}

fn extract_var_prop_eq_or_param<'a>(
    expr: &'a PlanExpr,
    params: &QueryParams,
    allow_param_seek: bool,
) -> Option<(&'a str, &'a str, PropertyValue, Option<String>)> {
    if let Some((var, key, val)) = extract_var_prop_eq(expr, params) {
        return Some((var, key, val, None));
    }
    if !allow_param_seek {
        return None;
    }
    let PlanExpr::Binary {
        left,
        op: PlanBinaryOp::Eq,
        right,
    } = expr
    else {
        return None;
    };
    if let (PlanExpr::Property { expr: target, key }, PlanExpr::Parameter(pname)) =
        (left.as_ref(), right.as_ref())
    {
        if let PlanExpr::Variable(var) = target.as_ref() {
            return Some((
                var.as_str(),
                key.as_str(),
                PropertyValue::Null,
                Some(pname.clone()),
            ));
        }
    }
    if let (PlanExpr::Parameter(pname), PlanExpr::Property { expr: target, key }) =
        (left.as_ref(), right.as_ref())
    {
        if let PlanExpr::Variable(var) = target.as_ref() {
            return Some((
                var.as_str(),
                key.as_str(),
                PropertyValue::Null,
                Some(pname.clone()),
            ));
        }
    }
    None
}

fn comp_has_param_range_on_range_prop<S: GraphStore>(
    store: &S,
    comp_nodes: &[String],
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    predicates: &[PlanExpr],
) -> bool {
    for pred in predicates {
        let PlanExpr::Binary { left, op, right } = pred else {
            continue;
        };
        if !matches!(
            op,
            PlanBinaryOp::Eq
                | PlanBinaryOp::Lt
                | PlanBinaryOp::Lte
                | PlanBinaryOp::Gt
                | PlanBinaryOp::Gte
                | PlanBinaryOp::StartsWith
        ) {
            continue;
        }
        let check = |prop_side: &PlanExpr, val_side: &PlanExpr| -> bool {
            let PlanExpr::Property { expr: target, key } = prop_side else {
                return false;
            };
            let PlanExpr::Variable(var) = target.as_ref() else {
                return false;
            };
            if !comp_nodes.iter().any(|n| n == var) || !val_side.contains_parameter() {
                return false;
            }
            node_infos.get(var).is_some_and(|info| {
                info.labels
                    .iter()
                    .any(|lbl| store.has_range_index(lbl, key))
            })
        };
        if check(left.as_ref(), right.as_ref())
            || (*op != PlanBinaryOp::StartsWith && check(right.as_ref(), left.as_ref()))
        {
            return true;
        }
    }
    false
}

fn estimate_anchor<S: GraphStore>(
    store: &S,
    var: &str,
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    predicates: &[PlanExpr],
    params: &QueryParams,
    allow_param_seek: bool,
) -> AnchorCandidate {
    let labels = node_infos
        .get(var)
        .map(|i| i.labels.as_slice())
        .unwrap_or(&[]);

    let mut eq_preds: Vec<(usize, &str, PropertyValue, Option<String>)> = Vec::new();
    for (idx, pred) in predicates.iter().enumerate() {
        if let Some((pvar, key, val, pname)) =
            extract_var_prop_eq_or_param(pred, params, allow_param_seek)
        {
            if pvar == var {
                eq_preds.push((idx, key, val, pname));
            }
        }
    }
    let has_eq_filter = !eq_preds.is_empty();

    // Tier 0: Exact secondary property index seek (`PropertyIndexSeek`).
    let mut best_seek: Option<(usize, String, String, PropertyValue, Option<String>, usize)> = None;
    for label in labels {
        let lcount = store.label_count(label);
        for (pred_idx, key, val, pname) in &eq_preds {
            if store.has_property_index(label, key) {
                let replace = match &best_seek {
                    None => true,
                    Some((best_lcount, ..)) => lcount < *best_lcount,
                };
                if replace {
                    best_seek = Some((
                        lcount,
                        label.clone(),
                        (*key).to_owned(),
                        val.clone(),
                        pname.clone(),
                        *pred_idx,
                    ));
                }
            }
        }
    }

    if let Some((lcount, label, property, value, value_param, pred_idx)) = best_seek {
        return AnchorCandidate {
            var: var.to_owned(),
            scan: AnchorScan::PropertyIndexSeek {
                label,
                property,
                value,
                value_param,
                consumed_pred_idx: Some(pred_idx),
            },
            tier: 0,
            cardinality: lcount.min(1),
            has_eq_filter: true,
        };
    }

    // Tier 0 (disjunctive): Multi-label property index seek when every label in a disjunction
    // group carries a matching equality index (`(n:A|B {prop: val})`).
    if labels.is_empty() {
        struct BestMultiSeek {
            total_count: usize,
            labels: Vec<String>,
            property: String,
            value: PropertyValue,
            value_param: Option<String>,
            pred_idx: usize,
        }
        let disjunctions = node_infos
            .get(var)
            .map(|i| i.label_disjunctions.as_slice())
            .unwrap_or(&[]);
        let mut best_multi_seek: Option<BestMultiSeek> = None;
        for group in disjunctions {
            if group.is_empty() {
                continue;
            }
            let total_count: usize = group.iter().map(|l| store.label_count(l)).sum();
            for (pred_idx, key, val, pname) in &eq_preds {
                if group.iter().all(|l| store.has_property_index(l, key)) {
                    let replace = match &best_multi_seek {
                        None => true,
                        Some(best) => total_count < best.total_count,
                    };
                    if replace {
                        best_multi_seek = Some(BestMultiSeek {
                            total_count,
                            labels: group.clone(),
                            property: (*key).to_owned(),
                            value: val.clone(),
                            value_param: pname.clone(),
                            pred_idx: *pred_idx,
                        });
                    }
                }
            }
        }
        if let Some(best) = best_multi_seek {
            return AnchorCandidate {
                var: var.to_owned(),
                scan: AnchorScan::MultiPropertyIndexSeek {
                    labels: best.labels,
                    property: best.property,
                    value: best.value,
                    value_param: best.value_param,
                    consumed_pred_idx: Some(best.pred_idx),
                },
                tier: 0,
                cardinality: best.total_count.min(1),
                has_eq_filter: true,
            };
        }
    }

    // Tier 1: Ordered range index seek (`PropertyRangeSeek`) combining `>`, `>=`, `<`, `<=`,
    // `STARTS WITH`, and `=` (when no exact index exists) per `(property, domain)`.
    if !labels.is_empty() {
        let mut combined_ranges: BTreeMap<(&str, ScalarDomain), CombinedRange> = BTreeMap::new();
        for (idx, pred) in predicates.iter().enumerate() {
            if let Some(rp) = extract_var_prop_range(pred, params) {
                if rp.var == var {
                    let entry = combined_ranges
                        .entry((rp.key, rp.domain))
                        .or_insert_with(|| CombinedRange {
                            lower: RangeBound::Unbounded,
                            upper: RangeBound::Unbounded,
                            consumed: BTreeSet::new(),
                        });
                    tighten_lower(&mut entry.lower, rp.lower);
                    tighten_upper(&mut entry.upper, rp.upper);
                    entry.consumed.insert(idx);
                }
            }
        }

        let mut best_range: Option<BestRangeCandidate> = None;

        for label in labels {
            let lcount = store.label_count(label);
            for ((prop, _domain), combined) in &combined_ranges {
                if !store.has_range_index(label, prop) {
                    continue;
                }
                if matches!(combined.lower, RangeBound::Unbounded)
                    && matches!(combined.upper, RangeBound::Unbounded)
                {
                    continue;
                }
                let is_point = match (&combined.lower, &combined.upper) {
                    (RangeBound::Included(a), RangeBound::Included(b)) => {
                        a.eq_cypher(b) == Some(true)
                    }
                    _ => false,
                };
                let is_two_sided = !matches!(combined.lower, RangeBound::Unbounded)
                    && !matches!(combined.upper, RangeBound::Unbounded);
                let (kind_rank, est_card) = if is_point {
                    (0_u8, lcount.min(1))
                } else if is_two_sided {
                    (1_u8, if lcount == 0 { 0 } else { (lcount / 4).max(2) })
                } else {
                    (2_u8, if lcount == 0 { 0 } else { (lcount / 2).max(3) })
                };
                let score = (kind_rank, lcount);
                let replace = match &best_range {
                    None => true,
                    Some(best) => score < best.score,
                };
                if replace {
                    best_range = Some(BestRangeCandidate {
                        score,
                        label: label.clone(),
                        property: (*prop).to_owned(),
                        lower: combined.lower.clone(),
                        upper: combined.upper.clone(),
                        consumed_pred_indices: combined.consumed.clone(),
                        est_card,
                    });
                }
            }
        }

        if let Some(best) = best_range {
            return AnchorCandidate {
                var: var.to_owned(),
                scan: AnchorScan::PropertyRangeSeek {
                    label: best.label,
                    property: best.property,
                    lower: best.lower,
                    upper: best.upper,
                    consumed_pred_indices: best.consumed_pred_indices,
                },
                tier: 1,
                cardinality: best.est_card,
                has_eq_filter: has_eq_filter || best.score.0 == 0,
            };
        }
    }

    // Tier 2: Smallest label scan (`LabelScan`).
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
            tier: 2,
            cardinality: best_count,
            has_eq_filter,
        };
    }

    // Tier 2b: Smallest disjunctive label scan (`MultiLabelScan` for `:A|B`).
    if let Some(disjunctions) = node_infos.get(var).map(|i| i.label_disjunctions.as_slice()) {
        if let Some((best_group, best_count)) = disjunctions
            .iter()
            .filter(|g| !g.is_empty())
            .map(|g| (g, g.iter().map(|l| store.label_count(l)).sum::<usize>()))
            .min_by_key(|(_, count)| *count)
        {
            return AnchorCandidate {
                var: var.to_owned(),
                scan: AnchorScan::MultiLabelScan {
                    labels: best_group.clone(),
                },
                tier: 2,
                cardinality: best_count,
                has_eq_filter,
            };
        }
    }

    // Tier 3: Full store scan (`AllNodesScan`).
    AnchorCandidate {
        var: var.to_owned(),
        scan: AnchorScan::AllNodesScan,
        tier: 3,
        cardinality: store.node_count(),
        has_eq_filter,
    }
}

fn select_best_anchor<S: GraphStore>(
    store: &S,
    comp_nodes: &[String],
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    predicates: &[PlanExpr],
    params: &QueryParams,
    allow_param_seek: bool,
) -> AnchorCandidate {
    let mut best: Option<AnchorCandidate> = None;
    for var in comp_nodes {
        let candidate =
            estimate_anchor(store, var, node_infos, predicates, params, allow_param_seek);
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
            tier: 3,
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
    already_enforced_disjunction: Option<&[String]>,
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
    add_extra_label_disjunction_filters(node_infos, var, already_enforced_disjunction, predicates);
}

fn add_extra_label_disjunction_filters(
    node_infos: &BTreeMap<String, PlannedNodeInfo>,
    var: &str,
    already_enforced_disjunction: Option<&[String]>,
    predicates: &mut Vec<PlanExpr>,
) {
    let Some(info) = node_infos.get(var) else {
        return;
    };
    for group in &info.label_disjunctions {
        if group.is_empty() || already_enforced_disjunction == Some(group.as_slice()) {
            continue;
        }
        let mut iter = group.iter().map(|label| PlanExpr::HasLabel {
            expr: Box::new(PlanExpr::Variable(var.to_owned())),
            label: label.clone(),
        });
        if let Some(first) = iter.next() {
            let or_expr = iter.fold(first, |acc, next| PlanExpr::Binary {
                left: Box::new(acc),
                op: PlanBinaryOp::Or,
                right: Box::new(next),
            });
            if !predicates.iter().any(|p| p == &or_expr) {
                predicates.push(or_expr);
            }
        }
    }
}

fn extract_applicable_predicate(
    bound_vars: &BTreeSet<String>,
    remaining_predicates: &mut Vec<PlanExpr>,
) -> Option<PlanExpr> {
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
    PlanExpr::and_all(pushed)
}

fn pushdown_applicable_filters(
    plan: PhysicalPlan,
    bound_vars: &BTreeSet<String>,
    remaining_predicates: &mut Vec<PlanExpr>,
) -> PhysicalPlan {
    match extract_applicable_predicate(bound_vars, remaining_predicates) {
        Some(predicate) => PhysicalPlan::Filter {
            input: Box::new(plan),
            predicate,
            early_limit: None,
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

        let is_var_len = u8::from(edge.length.is_some());
        let not_cycle_close = u8::from(!both_bound);
        let target_card = node_infos
            .get(target_var)
            .and_then(|info| info.labels.iter().map(|l| store.label_count(l)).min())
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

fn validate_merge_pattern(pat: &PatternSpec) -> Result<()> {
    for (rel, _node) in &pat.segments {
        if rel.length.is_some() {
            return Err(GraphError::Planning(
                "variable-length relationships are not allowed in MERGE".to_owned(),
            ));
        }
        if rel.rel_types.len() != 1 {
            return Err(GraphError::Planning(
                "MERGE relationships must specify exactly one relationship type".to_owned(),
            ));
        }
    }
    Ok(())
}

fn find_or_insert_group_key(
    group_by: &mut Vec<(String, PlanExpr)>,
    expr: &PlanExpr,
    ctx: &mut PlanBuildContext<'_>,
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
    ctx: &mut PlanBuildContext<'_>,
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
    ctx: &mut PlanBuildContext<'_>,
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
        } if is_aggregate_function_name(name) => {
            if args.iter().any(PlanExpr::contains_aggregate) {
                return Err(GraphError::Planning(
                    "nested aggregate functions are not allowed".to_owned(),
                ));
            }
            let agg = if name.eq_ignore_ascii_case("percentiledisc")
                || name.eq_ignore_ascii_case("percentilecont")
            {
                if args.len() != 2 {
                    return Err(GraphError::Planning(format!(
                        "{name}() expects 2 arguments, got {}",
                        args.len()
                    )));
                }
                if name.eq_ignore_ascii_case("percentiledisc") {
                    AggregateExpr::PercentileDisc {
                        expr: args[0].clone(),
                        percentile: args[1].clone(),
                        distinct: *distinct,
                    }
                } else {
                    AggregateExpr::PercentileCont {
                        expr: args[0].clone(),
                        percentile: args[1].clone(),
                        distinct: *distinct,
                    }
                }
            } else {
                if args.len() != 1 {
                    return Err(GraphError::Planning(format!(
                        "{name}() expects 1 argument, got {}",
                        args.len()
                    )));
                }
                let inner = args[0].clone();
                if name.eq_ignore_ascii_case("count") {
                    AggregateExpr::Count {
                        expr: inner,
                        distinct: *distinct,
                    }
                } else if name.eq_ignore_ascii_case("sum") {
                    AggregateExpr::Sum {
                        expr: inner,
                        distinct: *distinct,
                    }
                } else if name.eq_ignore_ascii_case("avg") {
                    AggregateExpr::Avg {
                        expr: inner,
                        distinct: *distinct,
                    }
                } else if name.eq_ignore_ascii_case("min") {
                    AggregateExpr::Min { expr: inner }
                } else if name.eq_ignore_ascii_case("max") {
                    AggregateExpr::Max { expr: inner }
                } else if name.eq_ignore_ascii_case("stdev") {
                    AggregateExpr::StDev {
                        expr: inner,
                        distinct: *distinct,
                    }
                } else if name.eq_ignore_ascii_case("stdevp") {
                    AggregateExpr::StDevP {
                        expr: inner,
                        distinct: *distinct,
                    }
                } else {
                    AggregateExpr::Collect {
                        expr: inner,
                        distinct: *distinct,
                    }
                }
            };
            let key = find_or_insert_aggregate(aggregates, agg, ctx);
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
        PlanExpr::Map(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                out.push((
                    k.clone(),
                    rewrite_aggregate_expr(v, group_by, aggregates, ctx)?,
                ));
            }
            Ok(PlanExpr::Map(out))
        }
        PlanExpr::Index { expr: inner, index } => Ok(PlanExpr::Index {
            expr: Box::new(rewrite_aggregate_expr(inner, group_by, aggregates, ctx)?),
            index: Box::new(rewrite_aggregate_expr(index, group_by, aggregates, ctx)?),
        }),
        PlanExpr::Slice {
            expr: inner,
            start,
            end,
        } => Ok(PlanExpr::Slice {
            expr: Box::new(rewrite_aggregate_expr(inner, group_by, aggregates, ctx)?),
            start: match start {
                Some(s) => Some(Box::new(rewrite_aggregate_expr(
                    s, group_by, aggregates, ctx,
                )?)),
                None => None,
            },
            end: match end {
                Some(e) => Some(Box::new(rewrite_aggregate_expr(
                    e, group_by, aggregates, ctx,
                )?)),
                None => None,
            },
        }),
        PlanExpr::Case {
            operand,
            when_clauses,
            else_expr,
        } => {
            let op = match operand {
                Some(o) => Some(Box::new(rewrite_aggregate_expr(
                    o, group_by, aggregates, ctx,
                )?)),
                None => None,
            };
            let mut whens = Vec::with_capacity(when_clauses.len());
            for (w, t) in when_clauses {
                whens.push((
                    rewrite_aggregate_expr(w, group_by, aggregates, ctx)?,
                    rewrite_aggregate_expr(t, group_by, aggregates, ctx)?,
                ));
            }
            let el = match else_expr {
                Some(e) => Some(Box::new(rewrite_aggregate_expr(
                    e, group_by, aggregates, ctx,
                )?)),
                None => None,
            };
            Ok(PlanExpr::Case {
                operand: op,
                when_clauses: whens,
                else_expr: el,
            })
        }
        PlanExpr::ListComprehension {
            variable,
            list,
            filter,
            map,
        } => Ok(PlanExpr::ListComprehension {
            variable: variable.clone(),
            list: Box::new(rewrite_aggregate_expr(list, group_by, aggregates, ctx)?),
            filter: match filter {
                Some(f) => Some(Box::new(rewrite_aggregate_expr(
                    f, group_by, aggregates, ctx,
                )?)),
                None => None,
            },
            map: match map {
                Some(m) => Some(Box::new(rewrite_aggregate_expr(
                    m, group_by, aggregates, ctx,
                )?)),
                None => None,
            },
        }),
        PlanExpr::ListPredicate {
            kind,
            variable,
            list,
            predicate,
        } => Ok(PlanExpr::ListPredicate {
            kind: *kind,
            variable: variable.clone(),
            list: Box::new(rewrite_aggregate_expr(list, group_by, aggregates, ctx)?),
            predicate: Box::new(rewrite_aggregate_expr(
                predicate, group_by, aggregates, ctx,
            )?),
        }),
        PlanExpr::Reduce(red) => Ok(PlanExpr::Reduce(Box::new(PlanReduceExpr {
            accumulator: red.accumulator.clone(),
            init: rewrite_aggregate_expr(&red.init, group_by, aggregates, ctx)?,
            variable: red.variable.clone(),
            list: rewrite_aggregate_expr(&red.list, group_by, aggregates, ctx)?,
            expr: rewrite_aggregate_expr(&red.expr, group_by, aggregates, ctx)?,
        }))),
        PlanExpr::MapProjection { expr: base, items } => {
            let mut rewritten = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    PlanMapProjectionItem::Property(k) => {
                        rewritten.push(PlanMapProjectionItem::Property(k.clone()));
                    }
                    PlanMapProjectionItem::AllProperties => {
                        rewritten.push(PlanMapProjectionItem::AllProperties);
                    }
                    PlanMapProjectionItem::Entry { key, value } => {
                        rewritten.push(PlanMapProjectionItem::Entry {
                            key: key.clone(),
                            value: rewrite_aggregate_expr(value, group_by, aggregates, ctx)?,
                        });
                    }
                }
            }
            Ok(PlanExpr::MapProjection {
                expr: Box::new(rewrite_aggregate_expr(base, group_by, aggregates, ctx)?),
                items: rewritten,
            })
        }
        PlanExpr::ExistsExpr(inner) => Ok(PlanExpr::ExistsExpr(Box::new(rewrite_aggregate_expr(
            inner, group_by, aggregates, ctx,
        )?))),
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
        PlanExpr::Literal(_)
        | PlanExpr::Parameter(_)
        | PlanExpr::Variable(_)
        | PlanExpr::Wildcard
        | PlanExpr::ExistsPattern(_)
        | PlanExpr::ExistsSubquery(_)
        | PlanExpr::CountSubquery(_)
        | PlanExpr::CollectSubquery(_) => Ok(expr.clone()),
    }
}

fn rewrite_sort_after_aggregate(
    expr: &PlanExpr,
    aliases: &BTreeSet<String>,
    group_by: &mut Vec<(String, PlanExpr)>,
    aggregates: &mut Vec<(String, AggregateExpr)>,
    ctx: &mut PlanBuildContext<'_>,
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
        PlanExpr::FunctionCall {
            name,
            distinct,
            args,
        } => {
            let mut out = Vec::with_capacity(args.len());
            for arg in args {
                out.push(rewrite_sort_after_aggregate(
                    arg, aliases, group_by, aggregates, ctx,
                )?);
            }
            Ok(PlanExpr::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: out,
            })
        }
        PlanExpr::Property { expr: inner, key } => Ok(PlanExpr::Property {
            expr: Box::new(rewrite_sort_after_aggregate(
                inner, aliases, group_by, aggregates, ctx,
            )?),
            key: key.clone(),
        }),
        PlanExpr::Case {
            operand,
            when_clauses,
            else_expr,
        } => {
            let op = match operand {
                Some(o) => Some(Box::new(rewrite_sort_after_aggregate(
                    o, aliases, group_by, aggregates, ctx,
                )?)),
                None => None,
            };
            let mut whens = Vec::with_capacity(when_clauses.len());
            for (w, t) in when_clauses {
                whens.push((
                    rewrite_sort_after_aggregate(w, aliases, group_by, aggregates, ctx)?,
                    rewrite_sort_after_aggregate(t, aliases, group_by, aggregates, ctx)?,
                ));
            }
            let el = match else_expr {
                Some(e) => Some(Box::new(rewrite_sort_after_aggregate(
                    e, aliases, group_by, aggregates, ctx,
                )?)),
                None => None,
            };
            Ok(PlanExpr::Case {
                operand: op,
                when_clauses: whens,
                else_expr: el,
            })
        }
        _ => Ok(expr.clone()),
    }
}
