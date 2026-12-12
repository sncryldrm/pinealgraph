//! Logical/physical Cypher query planner and pattern-matching executor over `GraphStore`.

mod algo;
pub mod apoc;
mod eval;
pub mod executor;
pub mod frontend;
pub mod plan;
pub mod registry;
pub mod result;

#[cfg(test)]
mod stage1_tests;

pub use apoc::ApocPlugin;
pub use executor::{ExecutionConfig, Executor, DEFAULT_MAX_UNBOUNDED_HOPS};
pub use frontend::{query_to_logical, PreparedQuery, QueryEngine};
pub use graph_core;
pub use graph_cypher;
pub use plan::{
    AggregateExpr, IndexKind, LengthSpec, LogicalPlan, NodeSpec, PathSegmentRef, PatternSpec,
    PhysicalPlan, PlanBinaryOp, PlanExpr, PlanListPredicateKind, PlanMapProjectionItem,
    PlanReduceExpr, PlanUnaryOp, Planner, RangeBound, RelSpec, RemoveSpec, ReturnSpec, SetSpec,
    ShortestPathMode, ShowKind, SortSpec, YieldItem,
};
pub use registry::{
    ArgRef, CypherFunction, CypherProcedure, FnFunction, FnProcedure, FunctionContext, GraphPlugin,
    ProcedureContext, ProcedureMode, ProcedureOutput, ProcedureRegistry, ProcedureValue,
};
pub use result::{EvalValue, ExecutionStats, QueryParams, QueryResult};
