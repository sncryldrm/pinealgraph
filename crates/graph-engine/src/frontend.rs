//! Cypher AST frontend translating `graph_cypher::ast::Query` into `LogicalPlan`,
//! planning via `Planner`, and executing via `Executor` behind `QueryEngine`.

use crate::executor::{ExecutionConfig, Executor};
use crate::plan::{
    LengthSpec, LogicalPlan, NodeSpec, PatternSpec, PhysicalPlan, PlanBinaryOp, PlanExpr,
    PlanUnaryOp, Planner, RelSpec, ReturnSpec, SetSpec, SortSpec,
};
use crate::result::QueryResult;
use graph_core::{GraphError, GraphStore, Result};
use graph_cypher::ast::{
    BinaryOp, Clause, Expr, LengthRange, NodePattern, OrderByItem, Pattern, Query, RelPattern,
    ReturnClause, ReturnItem, SetItem, SortDirection, UnaryOp,
};
use graph_cypher::parse_query;

/// High-level Cypher query engine combining parsing, cardinality-aware planning, and execution
/// strictly over any `graph_core::GraphStore`.
#[derive(Debug, Clone, Default)]
pub struct QueryEngine {
    planner: Planner,
    executor: Executor,
}

impl QueryEngine {
    /// Creates a new `QueryEngine` with default planning and execution settings.
    #[inline]
    pub fn new() -> Self {
        Self {
            planner: Planner::new(),
            executor: Executor::new(),
        }
    }

    /// Creates a new `QueryEngine` with explicit execution configuration (e.g., unbounded hop limit).
    #[inline]
    pub const fn with_config(config: ExecutionConfig) -> Self {
        Self {
            planner: Planner::new(),
            executor: Executor::with_config(config),
        }
    }

    /// Returns the underlying execution configuration.
    #[inline]
    pub const fn config(&self) -> ExecutionConfig {
        self.executor.config()
    }

    /// Parses a Cypher query string and translates it into a `LogicalPlan`.
    pub fn parse_to_logical(&self, cypher: &str) -> Result<LogicalPlan> {
        let ast = parse_query(cypher)?;
        query_to_logical(&ast)
    }

    /// Parses and compiles a Cypher query into an optimized `PhysicalPlan` using live store
    /// cardinality metadata and secondary index information.
    pub fn explain<S: GraphStore>(&self, store: &S, cypher: &str) -> Result<PhysicalPlan> {
        let logical = self.parse_to_logical(cypher)?;
        self.planner.plan(store, &logical)
    }

    /// Executes an already-compiled `PhysicalPlan` against `store`.
    pub fn execute_plan<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
    ) -> Result<QueryResult> {
        self.executor.execute(store, plan)
    }

    /// Parses, plans, and executes a Cypher query against `store`.
    pub fn execute<S: GraphStore>(&self, store: &mut S, cypher: &str) -> Result<QueryResult> {
        let plan = self.explain(store, cypher)?;
        self.executor.execute(store, &plan)
    }
}

/// Translates a parsed `graph_cypher::ast::Query` into an engine `LogicalPlan`.
pub fn query_to_logical(query: &Query) -> Result<LogicalPlan> {
    if query.clauses.is_empty() {
        return Err(GraphError::Planning("query contains no clauses".to_owned()));
    }

    let mut plan = LogicalPlan::SingleRow;
    let total = query.clauses.len();

    for (idx, clause) in query.clauses.iter().enumerate() {
        match clause {
            Clause::Match {
                patterns,
                where_clause,
            } => {
                let converted_patterns = patterns
                    .iter()
                    .map(convert_pattern)
                    .collect::<Result<Vec<_>>>()?;
                let predicate = match where_clause {
                    Some(expr) => {
                        let pe = convert_expr(expr);
                        if pe.contains_aggregate() {
                            return Err(GraphError::Planning(
                                "aggregate functions are not allowed in WHERE clauses".to_owned(),
                            ));
                        }
                        Some(pe)
                    }
                    None => None,
                };
                plan = LogicalPlan::Match {
                    input: Box::new(plan),
                    patterns: converted_patterns,
                    predicate,
                };
            }
            Clause::Create(patterns) => {
                let converted_patterns = patterns
                    .iter()
                    .map(convert_pattern)
                    .collect::<Result<Vec<_>>>()?;
                plan = LogicalPlan::Create {
                    input: Box::new(plan),
                    patterns: converted_patterns,
                };
            }
            Clause::Set(items) => {
                let mut specs = Vec::with_capacity(items.len());
                for item in items {
                    let spec = convert_set_item(item)?;
                    specs.push(spec);
                }
                plan = LogicalPlan::Set {
                    input: Box::new(plan),
                    items: specs,
                };
            }
            Clause::Delete { detach, exprs } => {
                let mut converted = Vec::with_capacity(exprs.len());
                for expr in exprs {
                    let pe = convert_expr(expr);
                    if pe.contains_aggregate() {
                        return Err(GraphError::Planning(
                            "aggregate functions are not allowed in DELETE clauses".to_owned(),
                        ));
                    }
                    converted.push(pe);
                }
                plan = LogicalPlan::Delete {
                    input: Box::new(plan),
                    detach: *detach,
                    exprs: converted,
                };
            }
            Clause::Return(ret) => {
                if idx + 1 != total {
                    return Err(GraphError::Planning(
                        "RETURN must be the final clause of a query".to_owned(),
                    ));
                }
                plan = convert_return(plan, ret)?;
            }
        }
    }

    Ok(plan)
}

fn convert_pattern(pat: &Pattern) -> Result<PatternSpec> {
    let start = convert_node_pattern(&pat.start)?;
    let mut segments = Vec::with_capacity(pat.segments.len());
    for (rel, node) in &pat.segments {
        segments.push((convert_rel_pattern(rel)?, convert_node_pattern(node)?));
    }
    Ok(PatternSpec {
        path_var: pat.path_var.clone(),
        start,
        segments,
    })
}

fn convert_node_pattern(node: &NodePattern) -> Result<NodeSpec> {
    let mut properties = Vec::with_capacity(node.properties.len());
    for (key, expr) in &node.properties {
        let pe = convert_expr(expr);
        if pe.contains_aggregate() {
            return Err(GraphError::Planning(
                "aggregate functions are not allowed in pattern properties".to_owned(),
            ));
        }
        properties.push((key.clone(), pe));
    }
    Ok(NodeSpec {
        variable: node.variable.clone(),
        labels: node.labels.clone(),
        properties,
    })
}

fn convert_rel_pattern(rel: &RelPattern) -> Result<RelSpec> {
    let mut properties = Vec::with_capacity(rel.properties.len());
    for (key, expr) in &rel.properties {
        let pe = convert_expr(expr);
        if pe.contains_aggregate() {
            return Err(GraphError::Planning(
                "aggregate functions are not allowed in relationship properties".to_owned(),
            ));
        }
        properties.push((key.clone(), pe));
    }
    let length = rel.length.map(convert_length_range);
    Ok(RelSpec {
        variable: rel.variable.clone(),
        rel_types: rel.rel_types.clone(),
        direction: rel.direction,
        length,
        properties,
    })
}

fn convert_length_range(range: LengthRange) -> LengthSpec {
    LengthSpec {
        min: range.min.unwrap_or(1),
        max: range.max,
    }
}

fn convert_set_item(item: &SetItem) -> Result<SetSpec> {
    match item {
        SetItem::Property {
            variable,
            property,
            value,
        } => {
            let pe = convert_expr(value);
            if pe.contains_aggregate() {
                return Err(GraphError::Planning(
                    "aggregate functions are not allowed in SET clauses".to_owned(),
                ));
            }
            Ok(SetSpec::Property {
                variable: variable.clone(),
                property: property.clone(),
                value: pe,
            })
        }
        SetItem::AddLabel { variable, label } => Ok(SetSpec::AddLabel {
            variable: variable.clone(),
            label: label.clone(),
        }),
    }
}

fn convert_return(input: LogicalPlan, ret: &ReturnClause) -> Result<LogicalPlan> {
    if ret.items.is_empty() {
        return Err(GraphError::Planning(
            "RETURN clause must project at least one expression".to_owned(),
        ));
    }
    let items = ret.items.iter().map(convert_return_item).collect();
    let order_by = ret.order_by.iter().map(convert_order_by_item).collect();
    Ok(LogicalPlan::Project {
        input: Box::new(input),
        distinct: ret.distinct,
        items,
        order_by,
        skip: ret.skip,
        limit: ret.limit,
    })
}

fn convert_return_item(item: &ReturnItem) -> ReturnSpec {
    let expr = convert_expr(&item.expr);
    let output_name = item
        .alias
        .clone()
        .unwrap_or_else(|| expr.to_string());
    ReturnSpec {
        expr,
        alias: item.alias.clone(),
        output_name,
    }
}

fn convert_order_by_item(item: &OrderByItem) -> SortSpec {
    SortSpec {
        expr: convert_expr(&item.expr),
        ascending: matches!(item.direction, SortDirection::Asc),
    }
}

fn convert_expr(expr: &Expr) -> PlanExpr {
    match expr {
        Expr::Literal(v) => PlanExpr::Literal(v.clone()),
        Expr::Variable(name) => PlanExpr::Variable(name.clone()),
        Expr::Property { expr: inner, key } => PlanExpr::Property {
            expr: Box::new(convert_expr(inner)),
            key: key.clone(),
        },
        Expr::List(items) => PlanExpr::List(items.iter().map(convert_expr).collect()),
        Expr::Unary { op, expr: inner } => PlanExpr::Unary {
            op: match op {
                UnaryOp::Not => PlanUnaryOp::Not,
                UnaryOp::Neg => PlanUnaryOp::Neg,
            },
            expr: Box::new(convert_expr(inner)),
        },
        Expr::Binary { left, op, right } => PlanExpr::Binary {
            left: Box::new(convert_expr(left)),
            op: match op {
                BinaryOp::Or => PlanBinaryOp::Or,
                BinaryOp::Xor => PlanBinaryOp::Xor,
                BinaryOp::And => PlanBinaryOp::And,
                BinaryOp::Eq => PlanBinaryOp::Eq,
                BinaryOp::NotEq => PlanBinaryOp::Neq,
                BinaryOp::Lt => PlanBinaryOp::Lt,
                BinaryOp::LtEq => PlanBinaryOp::Lte,
                BinaryOp::Gt => PlanBinaryOp::Gt,
                BinaryOp::GtEq => PlanBinaryOp::Gte,
                BinaryOp::In => PlanBinaryOp::In,
                BinaryOp::Contains => PlanBinaryOp::Contains,
                BinaryOp::StartsWith => PlanBinaryOp::StartsWith,
                BinaryOp::EndsWith => PlanBinaryOp::EndsWith,
                BinaryOp::Add => PlanBinaryOp::Add,
                BinaryOp::Sub => PlanBinaryOp::Sub,
                BinaryOp::Mul => PlanBinaryOp::Mul,
                BinaryOp::Div => PlanBinaryOp::Div,
                BinaryOp::Mod => PlanBinaryOp::Mod,
            },
            right: Box::new(convert_expr(right)),
        },
        Expr::IsNull {
            expr: inner,
            negated,
        } => PlanExpr::IsNull {
            expr: Box::new(convert_expr(inner)),
            negated: *negated,
        },
        Expr::HasLabel {
            expr: inner,
            label,
        } => PlanExpr::HasLabel {
            expr: Box::new(convert_expr(inner)),
            label: label.clone(),
        },
        Expr::FunctionCall {
            name,
            distinct,
            args,
        } => PlanExpr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: args.iter().map(convert_expr).collect(),
        },
        Expr::CountStar => PlanExpr::CountStar,
    }
}
