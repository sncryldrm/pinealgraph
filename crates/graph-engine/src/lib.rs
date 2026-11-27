//! Logical/physical Cypher query planner and pattern-matching executor over `GraphStore`.

mod eval;
pub mod executor;
pub mod frontend;
pub mod plan;
pub mod result;

#[cfg(test)]
mod stage1_tests;

pub use executor::{ExecutionConfig, Executor, DEFAULT_MAX_UNBOUNDED_HOPS};
pub use frontend::{query_to_logical, QueryEngine};
pub use graph_core;
pub use graph_cypher;
pub use plan::{
    AggregateExpr, LengthSpec, LogicalPlan, NodeSpec, PathSegmentRef, PatternSpec, PhysicalPlan,
    PlanBinaryOp, PlanExpr, PlanListPredicateKind, PlanMapProjectionItem, PlanReduceExpr,
    PlanUnaryOp, Planner, RelSpec, RemoveSpec, ReturnSpec, SetSpec, ShortestPathMode, ShowKind,
    SortSpec,
};
pub use result::{EvalValue, ExecutionStats, QueryParams, QueryResult};
