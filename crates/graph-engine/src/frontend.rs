//! Cypher AST frontend translating `graph_cypher::ast::Query` into `LogicalPlan`,
//! planning via `Planner`, and executing via `Executor` behind `QueryEngine`.

use crate::executor::{ExecutionConfig, Executor};
use crate::plan::{
    LengthSpec, LogicalPlan, NodeSpec, PatternSpec, PhysicalPlan, PlanBinaryOp, PlanExpr,
    PlanListPredicateKind, PlanMapProjectionItem, PlanReduceExpr, PlanUnaryOp, Planner, RelSpec,
    RemoveSpec, ReturnSpec, SetSpec, ShortestPathMode, SortSpec,
};
use crate::registry::{CypherFunction, CypherProcedure, GraphPlugin, ProcedureRegistry};
use crate::result::{EvalValue, ExecutionStats, QueryParams, QueryResult};
use graph_core::{GraphError, GraphStore, Result};
use graph_cypher::ast::{
    BinaryOp, Clause, Expr, LengthRange, ListPredicateKind, MapProjectionItem, NodePattern,
    OrderByItem, Pattern, Query, RelPattern, RemoveItem, ReturnClause, ReturnItem, SetItem,
    SortDirection, UnaryOp, WithClause,
};
use graph_cypher::parse_query;

/// Immutable, lock-free pre-parsed and pre-translated Cypher query reusable across
/// repeated executions with different [`QueryParams`] bindings without re-lexing or re-parsing.
#[derive(Debug, Clone)]
pub struct PreparedQuery {
    ast: Query,
    logical: LogicalPlan,
    explain: bool,
    profile: bool,
}

impl PreparedQuery {
    /// Constructs a [`PreparedQuery`] from an already-parsed AST and lowered logical plan.
    pub(crate) fn from_parts(ast: Query, logical: LogicalPlan) -> Self {
        let explain = ast.explain;
        let profile = ast.profile;
        Self {
            ast,
            logical,
            explain,
            profile,
        }
    }

    /// Returns the pre-parsed Cypher AST.
    #[inline]
    pub const fn ast(&self) -> &Query {
        &self.ast
    }

    /// Returns the pre-translated `LogicalPlan`.
    #[inline]
    pub const fn logical_plan(&self) -> &LogicalPlan {
        &self.logical
    }

    /// Returns `true` if the query was prefixed with `EXPLAIN`.
    #[inline]
    pub const fn is_explain(&self) -> bool {
        self.explain
    }

    /// Returns `true` if the query was prefixed with `PROFILE`.
    #[inline]
    pub const fn is_profile(&self) -> bool {
        self.profile
    }
}

/// High-level Cypher query engine combining parsing, cardinality-aware planning, and execution
/// strictly over any `graph_core::GraphStore`.
#[derive(Debug, Clone)]
pub struct QueryEngine {
    planner: Planner,
    executor: Executor,
    registry: ProcedureRegistry,
}

impl Default for QueryEngine {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl QueryEngine {
    /// Creates a new `QueryEngine` with default planning, execution settings, and built-in registry.
    #[inline]
    pub fn new() -> Self {
        Self {
            planner: Planner::new(),
            executor: Executor::new(),
            registry: ProcedureRegistry::with_builtins(),
        }
    }

    /// Creates a new `QueryEngine` with explicit execution configuration and built-in registry.
    #[inline]
    pub fn with_config(config: ExecutionConfig) -> Self {
        Self {
            planner: Planner::new(),
            executor: Executor::with_config(config),
            registry: ProcedureRegistry::with_builtins(),
        }
    }

    /// Creates a new `QueryEngine` using an explicit [`ProcedureRegistry`].
    #[inline]
    pub const fn with_registry(config: ExecutionConfig, registry: ProcedureRegistry) -> Self {
        Self {
            planner: Planner::new(),
            executor: Executor::with_config(config),
            registry,
        }
    }

    /// Returns the underlying execution configuration.
    #[inline]
    pub const fn config(&self) -> ExecutionConfig {
        self.executor.config()
    }

    /// Returns an immutable reference to the registered functions & procedures.
    #[inline]
    pub const fn registry(&self) -> &ProcedureRegistry {
        &self.registry
    }

    /// Returns a mutable reference to the registered functions & procedures.
    #[inline]
    pub fn registry_mut(&mut self) -> &mut ProcedureRegistry {
        &mut self.registry
    }

    /// Registers a custom [`CypherFunction`] into this engine.
    pub fn register_function<F: CypherFunction + 'static>(&mut self, func: F) -> Result<&mut Self> {
        self.registry.register_function(func)?;
        Ok(self)
    }

    /// Registers a custom [`CypherProcedure`] into this engine.
    pub fn register_procedure<P: CypherProcedure + 'static>(
        &mut self,
        proc: P,
    ) -> Result<&mut Self> {
        self.registry.register_procedure(proc)?;
        Ok(self)
    }

    /// Installs a [`GraphPlugin`] bundle into this engine.
    pub fn register_plugin<P: GraphPlugin>(&mut self, plugin: P) -> Result<&mut Self> {
        self.registry.register_plugin(plugin)?;
        Ok(self)
    }

    /// Builder-style helper installing a [`GraphPlugin`] and returning `Self`.
    pub fn with_plugin<P: GraphPlugin>(mut self, plugin: P) -> Result<Self> {
        self.registry.register_plugin(plugin)?;
        Ok(self)
    }

    /// Parses and translates a Cypher query once into an immutable, reusable [`PreparedQuery`],
    /// avoiding lexing, parsing, and AST-lowering overhead on repeated invocations.
    pub fn prepare(&self, cypher: &str) -> Result<PreparedQuery> {
        let ast = parse_query(cypher)?;
        let logical = query_to_logical(&ast)?;
        let explain = ast.explain;
        let profile = ast.profile;
        Ok(PreparedQuery {
            ast,
            logical,
            explain,
            profile,
        })
    }

    /// Compiles a [`PreparedQuery`] into an optimized [`PhysicalPlan`] against `store`
    /// using live cardinality statistics, secondary/range index metadata, and `params`.
    pub fn explain_prepared<S: GraphStore>(
        &self,
        store: &S,
        prepared: &PreparedQuery,
        params: &QueryParams,
    ) -> Result<PhysicalPlan> {
        self.planner
            .plan_with_registry(store, &prepared.logical, params, &self.registry)
    }

    /// Compiles a schema-cacheable [`PhysicalPlan`] template reusable across distinct
    /// [`QueryParams`] bindings, returning `Ok(None)` when planning depends on runtime `$params`.
    pub fn plan_template<S: GraphStore>(
        &self,
        store: &S,
        prepared: &PreparedQuery,
    ) -> Result<Option<PhysicalPlan>> {
        self.planner
            .plan_template_with_registry(store, &prepared.logical, &self.registry)
    }

    /// Plans and executes a [`PreparedQuery`] against `store` with the supplied `params`.
    ///
    /// Preserves `EXPLAIN` (returns `"plan"` column without executing mutations) and `PROFILE`
    /// prefixes embedded in the prepared query.
    pub fn execute_prepared<S: GraphStore>(
        &self,
        store: &mut S,
        prepared: &PreparedQuery,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let plan =
            self.planner
                .plan_with_registry(store, &prepared.logical, params, &self.registry)?;
        self.execute_prepared_plan(store, prepared, &plan, params)
    }

    /// Executes an already-planned [`PreparedQuery`] using a precompiled `plan` without
    /// re-running the planner.
    pub fn execute_prepared_plan<S: GraphStore>(
        &self,
        store: &mut S,
        prepared: &PreparedQuery,
        plan: &PhysicalPlan,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        if prepared.explain {
            return Ok(QueryResult {
                columns: vec!["plan".to_owned()],
                rows: vec![vec![EvalValue::from(plan.explain())]],
                stats: ExecutionStats::default(),
                profile: None,
            });
        }

        if prepared.profile {
            return self
                .executor
                .profile_with_registry(store, plan, params, &self.registry);
        }

        self.executor
            .execute_with_registry(store, plan, params, &self.registry)
    }

    /// Plans and executes a [`PreparedQuery`] against `store` with per-operator profiling enabled,
    /// regardless of whether the query string began with `PROFILE`.
    pub fn profile_prepared<S: GraphStore>(
        &self,
        store: &mut S,
        prepared: &PreparedQuery,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let plan =
            self.planner
                .plan_with_registry(store, &prepared.logical, params, &self.registry)?;
        self.profile_prepared_plan(store, &plan, params)
    }

    /// Executes an already-planned `PhysicalPlan` with per-operator profiling enabled without
    /// re-running the planner.
    pub fn profile_prepared_plan<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        self.executor
            .profile_with_registry(store, plan, params, &self.registry)
    }

    /// Parses a Cypher query string and translates it into a `LogicalPlan`.
    pub fn parse_to_logical(&self, cypher: &str) -> Result<LogicalPlan> {
        let ast = parse_query(cypher)?;
        query_to_logical(&ast)
    }

    /// Parses and compiles a Cypher query into an optimized `PhysicalPlan` using live store
    /// cardinality metadata and secondary index information.
    ///
    /// Works identically whether or not the query string begins with an `EXPLAIN` or `PROFILE` prefix.
    pub fn explain<S: GraphStore>(&self, store: &S, cypher: &str) -> Result<PhysicalPlan> {
        let empty = QueryParams::new();
        self.explain_with_params(store, cypher, &empty)
    }

    /// Parses and compiles a parameterized Cypher query into an optimized `PhysicalPlan`,
    /// folding known `$param` values into `PropertyIndexSeek`, `PropertyRangeSeek`, and `LIMIT` pushdown.
    pub fn explain_with_params<S: GraphStore>(
        &self,
        store: &S,
        cypher: &str,
        params: &QueryParams,
    ) -> Result<PhysicalPlan> {
        let logical = self.parse_to_logical(cypher)?;
        self.planner
            .plan_with_registry(store, &logical, params, &self.registry)
    }

    /// Executes an already-compiled `PhysicalPlan` against `store`.
    pub fn execute_plan<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
    ) -> Result<QueryResult> {
        let empty = QueryParams::new();
        self.execute_plan_with_params(store, plan, &empty)
    }

    /// Executes an already-compiled `PhysicalPlan` against `store` with query parameters.
    pub fn execute_plan_with_params<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        self.executor
            .execute_with_registry(store, plan, params, &self.registry)
    }

    /// Parses, plans, and executes a Cypher query against `store`.
    ///
    /// When the query is prefixed with `EXPLAIN`, mutations are NOT executed; instead a single
    /// `"plan"` column containing [`PhysicalPlan::explain`] is returned.
    /// When prefixed with `PROFILE`, the query is executed normally and [`QueryResult::profile`]
    /// is populated with per-operator actual row counts and timings.
    pub fn execute<S: GraphStore>(&self, store: &mut S, cypher: &str) -> Result<QueryResult> {
        let empty = QueryParams::new();
        self.execute_with_params(store, cypher, &empty)
    }

    /// Parses, plans, and executes a parameterized Cypher query against `store`.
    pub fn execute_with_params<S: GraphStore>(
        &self,
        store: &mut S,
        cypher: &str,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let prepared = self.prepare(cypher)?;
        self.execute_prepared(store, &prepared, params)
    }

    /// Parses, plans, and executes a Cypher query with per-operator profiling enabled,
    /// regardless of whether the query string begins with `PROFILE`.
    pub fn profile<S: GraphStore>(&self, store: &mut S, cypher: &str) -> Result<QueryResult> {
        let empty = QueryParams::new();
        self.profile_with_params(store, cypher, &empty)
    }

    /// Parses, plans, and executes a parameterized Cypher query with per-operator profiling enabled.
    pub fn profile_with_params<S: GraphStore>(
        &self,
        store: &mut S,
        cypher: &str,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let prepared = self.prepare(cypher)?;
        self.profile_prepared(store, &prepared, params)
    }
}

/// Translates a parsed `graph_cypher::ast::Query` into an engine `LogicalPlan`.
pub fn query_to_logical(query: &Query) -> Result<LogicalPlan> {
    let mut plan = single_query_to_logical(&query.clauses)?;

    let mut next_union = query.union.as_deref();
    while let Some(branch) = next_union {
        let right = single_query_to_logical(&branch.query.clauses)?;
        plan = LogicalPlan::Union {
            left: Box::new(plan),
            right: Box::new(right),
            all: branch.all,
        };
        next_union = branch.query.union.as_deref();
    }

    Ok(plan)
}

fn single_query_to_logical(clauses: &[Clause]) -> Result<LogicalPlan> {
    clauses_to_logical_over(LogicalPlan::SingleRow, clauses, false)
}

fn clauses_to_logical_over(
    base: LogicalPlan,
    clauses: &[Clause],
    foreach_only_mutations: bool,
) -> Result<LogicalPlan> {
    if clauses.is_empty() {
        return Err(GraphError::Planning("query contains no clauses".to_owned()));
    }

    let mut plan = base;
    let total = clauses.len();

    for (idx, clause) in clauses.iter().enumerate() {
        if foreach_only_mutations
            && !matches!(
                clause,
                Clause::Create(_)
                    | Clause::Merge { .. }
                    | Clause::Set(_)
                    | Clause::Remove(_)
                    | Clause::Delete { .. }
                    | Clause::Foreach { .. }
            )
        {
            return Err(GraphError::Planning(
                "FOREACH body may only contain updating clauses (CREATE, MERGE, SET, REMOVE, DELETE, FOREACH)"
                    .to_owned(),
            ));
        }

        match clause {
            Clause::CreateIndex {
                kind,
                name,
                label,
                property,
                if_not_exists,
            } => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "CREATE INDEX cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::CreateIndex {
                    kind: *kind,
                    name: name.clone(),
                    label: label.clone(),
                    property: property.clone(),
                    if_not_exists: *if_not_exists,
                });
            }
            Clause::DropIndex {
                kind,
                label,
                property,
                if_exists,
            } => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "DROP INDEX cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::DropIndex {
                    kind: *kind,
                    label: label.clone(),
                    property: property.clone(),
                    if_exists: *if_exists,
                });
            }
            Clause::DropNamedIndex { name, if_exists } => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "DROP INDEX cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::DropNamedIndex {
                    name: name.clone(),
                    if_exists: *if_exists,
                });
            }
            Clause::CreateConstraint {
                label,
                property,
                if_not_exists,
            } => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "CREATE CONSTRAINT cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::CreateConstraint {
                    label: label.clone(),
                    property: property.clone(),
                    if_not_exists: *if_not_exists,
                });
            }
            Clause::DropConstraint {
                label,
                property,
                if_exists,
            } => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "DROP CONSTRAINT cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::DropConstraint {
                    label: label.clone(),
                    property: property.clone(),
                    if_exists: *if_exists,
                });
            }
            Clause::Show(kind) => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "SHOW cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::Show(*kind));
            }
            Clause::ShowTransactions {
                ids,
                yield_items,
                yield_all,
                where_clause,
            } => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "SHOW TRANSACTIONS cannot be combined with other clauses".to_owned(),
                    ));
                }
                let mut converted_ids = Vec::with_capacity(ids.len());
                for id_expr in ids {
                    let pe = convert_expr(id_expr)?;
                    reject_agg_and_wildcard(&pe, "SHOW TRANSACTIONS")?;
                    converted_ids.push(pe);
                }
                let converted_where = match where_clause {
                    Some(expr) => {
                        let pe = convert_expr(expr)?;
                        reject_agg_and_wildcard(&pe, "SHOW TRANSACTIONS WHERE")?;
                        Some(pe)
                    }
                    None => None,
                };
                return Ok(LogicalPlan::ShowTransactions {
                    ids: converted_ids,
                    yield_items: yield_items.clone(),
                    yield_all: *yield_all,
                    where_clause: converted_where,
                });
            }
            Clause::TerminateTransactions {
                ids,
                yield_items,
                yield_all,
                where_clause,
            } => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "TERMINATE TRANSACTIONS cannot be combined with other clauses".to_owned(),
                    ));
                }
                let mut converted_ids = Vec::with_capacity(ids.len());
                for id_expr in ids {
                    let pe = convert_expr(id_expr)?;
                    reject_agg_and_wildcard(&pe, "TERMINATE TRANSACTIONS")?;
                    converted_ids.push(pe);
                }
                let converted_where = match where_clause {
                    Some(expr) => {
                        let pe = convert_expr(expr)?;
                        reject_agg_and_wildcard(&pe, "TERMINATE TRANSACTIONS WHERE")?;
                        Some(pe)
                    }
                    None => None,
                };
                return Ok(LogicalPlan::TerminateTransactions {
                    ids: converted_ids,
                    yield_items: yield_items.clone(),
                    yield_all: *yield_all,
                    where_clause: converted_where,
                });
            }
            Clause::BeginTransaction => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "BEGIN TRANSACTION cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::BeginTransaction);
            }
            Clause::CommitTransaction => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "COMMIT TRANSACTION cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::CommitTransaction);
            }
            Clause::RollbackTransaction => {
                if total != 1 {
                    return Err(GraphError::Planning(
                        "ROLLBACK TRANSACTION cannot be combined with other clauses".to_owned(),
                    ));
                }
                return Ok(LogicalPlan::RollbackTransaction);
            }
            Clause::Match {
                optional,
                patterns,
                where_clause,
            } => {
                let converted_patterns = patterns
                    .iter()
                    .map(convert_pattern)
                    .collect::<Result<Vec<_>>>()?;
                let predicate = match where_clause {
                    Some(expr) => {
                        let pe = convert_expr(expr)?;
                        reject_agg_and_wildcard(&pe, "WHERE clauses")?;
                        Some(pe)
                    }
                    None => None,
                };
                plan = if *optional {
                    LogicalPlan::OptionalMatch {
                        input: Box::new(plan),
                        patterns: converted_patterns,
                        predicate,
                    }
                } else {
                    LogicalPlan::Match {
                        input: Box::new(plan),
                        patterns: converted_patterns,
                        predicate,
                    }
                };
            }
            Clause::With(with) => {
                plan = convert_with(plan, with)?;
            }
            Clause::Unwind { expr, alias } => {
                let pe = convert_expr(expr)?;
                reject_agg_and_wildcard(&pe, "UNWIND clauses")?;
                plan = LogicalPlan::Unwind {
                    input: Box::new(plan),
                    expr: pe,
                    alias: alias.clone(),
                };
            }
            Clause::Merge {
                pattern,
                on_create,
                on_match,
            } => {
                let converted_pattern = convert_pattern(pattern)?;
                if let Some(mode) = converted_pattern.shortest_path {
                    return Err(GraphError::Planning(format!(
                        "{} is not allowed in MERGE clauses",
                        shortest_path_fn_label(mode)
                    )));
                }
                if pattern_spec_has_label_disjunction(&converted_pattern) {
                    return Err(GraphError::Planning(
                        "label disjunctions (':A|B') are not allowed in MERGE clauses".to_owned(),
                    ));
                }
                let converted_on_create = on_create
                    .iter()
                    .map(convert_set_item)
                    .collect::<Result<Vec<_>>>()?;
                let converted_on_match = on_match
                    .iter()
                    .map(convert_set_item)
                    .collect::<Result<Vec<_>>>()?;
                plan = LogicalPlan::Merge {
                    input: Box::new(plan),
                    pattern: converted_pattern,
                    on_create: converted_on_create,
                    on_match: converted_on_match,
                };
            }
            Clause::Create(patterns) => {
                let converted_patterns = patterns
                    .iter()
                    .map(convert_pattern)
                    .collect::<Result<Vec<_>>>()?;
                for pat in &converted_patterns {
                    if let Some(mode) = pat.shortest_path {
                        return Err(GraphError::Planning(format!(
                            "{} is not allowed in CREATE clauses",
                            shortest_path_fn_label(mode)
                        )));
                    }
                    if pattern_spec_has_label_disjunction(pat) {
                        return Err(GraphError::Planning(
                            "label disjunctions (':A|B') are not allowed in CREATE clauses"
                                .to_owned(),
                        ));
                    }
                }
                plan = LogicalPlan::Create {
                    input: Box::new(plan),
                    patterns: converted_patterns,
                };
            }
            Clause::Set(items) => {
                let specs = items
                    .iter()
                    .map(convert_set_item)
                    .collect::<Result<Vec<_>>>()?;
                plan = LogicalPlan::Set {
                    input: Box::new(plan),
                    items: specs,
                };
            }
            Clause::Remove(items) => {
                let specs = items.iter().map(convert_remove_item).collect();
                plan = LogicalPlan::Remove {
                    input: Box::new(plan),
                    items: specs,
                };
            }
            Clause::Delete { detach, exprs } => {
                let mut converted = Vec::with_capacity(exprs.len());
                for expr in exprs {
                    let pe = convert_expr(expr)?;
                    reject_agg_and_wildcard(&pe, "DELETE clauses")?;
                    converted.push(pe);
                }
                plan = LogicalPlan::Delete {
                    input: Box::new(plan),
                    detach: *detach,
                    exprs: converted,
                };
            }
            Clause::Foreach {
                variable,
                list,
                mutations,
            } => {
                let list_expr = convert_expr(list)?;
                reject_agg_and_wildcard(&list_expr, "FOREACH clauses")?;
                let body = clauses_to_logical_over(LogicalPlan::Argument, mutations, true)?;
                plan = LogicalPlan::Foreach {
                    input: Box::new(plan),
                    variable: variable.clone(),
                    list: list_expr,
                    body: Box::new(body),
                };
            }
            Clause::CallSubquery(subquery) => {
                let sub_plan = query_to_logical(subquery)?;
                plan = LogicalPlan::CallSubquery {
                    input: Box::new(plan),
                    subquery: Box::new(sub_plan),
                };
            }
            Clause::CallProcedure {
                name,
                args,
                yield_items,
                yield_all,
                where_clause,
            } => {
                let mut converted_args = Vec::with_capacity(args.len());
                for arg in args {
                    let pe = convert_expr(arg)?;
                    reject_agg_and_wildcard(&pe, "CALL procedure arguments")?;
                    converted_args.push(pe);
                }
                let converted_where = match where_clause {
                    Some(expr) => {
                        let pe = convert_expr(expr)?;
                        reject_agg_and_wildcard(&pe, "CALL WHERE clauses")?;
                        Some(pe)
                    }
                    None => None,
                };
                plan = LogicalPlan::CallProcedure {
                    input: Box::new(plan),
                    name: name.clone(),
                    args: converted_args,
                    yield_items: yield_items.clone(),
                    yield_all: *yield_all,
                    where_clause: converted_where,
                    project_output: idx + 1 == total,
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

const fn shortest_path_fn_label(mode: ShortestPathMode) -> &'static str {
    match mode {
        ShortestPathMode::Single => "shortestPath()",
        ShortestPathMode::All => "allShortestPaths()",
    }
}

fn reject_agg_and_wildcard(expr: &PlanExpr, context: &str) -> Result<()> {
    if expr.contains_aggregate() {
        return Err(GraphError::Planning(format!(
            "aggregate functions are not allowed in {context}"
        )));
    }
    if expr.contains_wildcard() {
        return Err(GraphError::Planning(format!(
            "wildcard `*` is not allowed in {context}"
        )));
    }
    Ok(())
}

fn convert_pattern(pat: &Pattern) -> Result<PatternSpec> {
    let start = convert_node_pattern(&pat.start)?;
    let mut segments = Vec::with_capacity(pat.segments.len());
    for (rel, node) in &pat.segments {
        segments.push((convert_rel_pattern(rel)?, convert_node_pattern(node)?));
    }
    Ok(PatternSpec {
        path_var: pat.path_var.clone(),
        shortest_path: pat.shortest_path,
        start,
        segments,
    })
}

fn pattern_spec_has_label_disjunction(pat: &PatternSpec) -> bool {
    !pat.start.label_disjunctions.is_empty()
        || pat
            .segments
            .iter()
            .any(|(_, node)| !node.label_disjunctions.is_empty())
}

fn convert_node_pattern(node: &NodePattern) -> Result<NodeSpec> {
    let mut properties = Vec::with_capacity(node.properties.len());
    for (key, expr) in &node.properties {
        let pe = convert_expr(expr)?;
        reject_agg_and_wildcard(&pe, "pattern properties")?;
        properties.push((key.clone(), pe));
    }
    Ok(NodeSpec {
        variable: node.variable.clone(),
        labels: node.labels.clone(),
        label_disjunctions: node.label_disjunctions.clone(),
        properties,
    })
}

fn convert_rel_pattern(rel: &RelPattern) -> Result<RelSpec> {
    let mut properties = Vec::with_capacity(rel.properties.len());
    for (key, expr) in &rel.properties {
        let pe = convert_expr(expr)?;
        reject_agg_and_wildcard(&pe, "relationship properties")?;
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
            let pe = convert_expr(value)?;
            reject_agg_and_wildcard(&pe, "SET clauses")?;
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
        SetItem::MergeProperties { variable, value } => {
            let pe = convert_expr(value)?;
            reject_agg_and_wildcard(&pe, "SET clauses")?;
            Ok(SetSpec::MergeProperties {
                variable: variable.clone(),
                value: pe,
            })
        }
        SetItem::ReplaceProperties { variable, value } => {
            let pe = convert_expr(value)?;
            reject_agg_and_wildcard(&pe, "SET clauses")?;
            Ok(SetSpec::ReplaceProperties {
                variable: variable.clone(),
                value: pe,
            })
        }
    }
}

fn convert_remove_item(item: &RemoveItem) -> RemoveSpec {
    match item {
        RemoveItem::Property { variable, property } => RemoveSpec::Property {
            variable: variable.clone(),
            property: property.clone(),
        },
        RemoveItem::Label { variable, label } => RemoveSpec::Label {
            variable: variable.clone(),
            label: label.clone(),
        },
    }
}

fn convert_with(input: LogicalPlan, with: &WithClause) -> Result<LogicalPlan> {
    if with.items.is_empty() {
        return Err(GraphError::Planning(
            "WITH clause must project at least one expression".to_owned(),
        ));
    }
    let items = with
        .items
        .iter()
        .map(convert_return_item)
        .collect::<Result<Vec<_>>>()?;
    let order_by = with
        .order_by
        .iter()
        .map(convert_order_by_item)
        .collect::<Result<Vec<_>>>()?;
    let skip = match &with.skip {
        Some(expr) => {
            let pe = convert_expr(expr)?;
            reject_agg_and_wildcard(&pe, "SKIP clauses")?;
            Some(pe)
        }
        None => None,
    };
    let limit = match &with.limit {
        Some(expr) => {
            let pe = convert_expr(expr)?;
            reject_agg_and_wildcard(&pe, "LIMIT clauses")?;
            Some(pe)
        }
        None => None,
    };
    let where_clause = match &with.where_clause {
        Some(expr) => {
            let pe = convert_expr(expr)?;
            reject_agg_and_wildcard(&pe, "WITH WHERE clauses")?;
            Some(pe)
        }
        None => None,
    };

    Ok(LogicalPlan::With {
        input: Box::new(input),
        distinct: with.distinct,
        items,
        order_by,
        skip,
        limit,
        where_clause,
    })
}

fn convert_return(input: LogicalPlan, ret: &ReturnClause) -> Result<LogicalPlan> {
    if ret.items.is_empty() {
        return Err(GraphError::Planning(
            "RETURN clause must project at least one expression".to_owned(),
        ));
    }
    let items = ret
        .items
        .iter()
        .map(convert_return_item)
        .collect::<Result<Vec<_>>>()?;
    let order_by = ret
        .order_by
        .iter()
        .map(convert_order_by_item)
        .collect::<Result<Vec<_>>>()?;
    let skip = match &ret.skip {
        Some(expr) => {
            let pe = convert_expr(expr)?;
            reject_agg_and_wildcard(&pe, "SKIP clauses")?;
            Some(pe)
        }
        None => None,
    };
    let limit = match &ret.limit {
        Some(expr) => {
            let pe = convert_expr(expr)?;
            reject_agg_and_wildcard(&pe, "LIMIT clauses")?;
            Some(pe)
        }
        None => None,
    };
    Ok(LogicalPlan::Project {
        input: Box::new(input),
        distinct: ret.distinct,
        items,
        order_by,
        skip,
        limit,
    })
}

fn convert_return_item(item: &ReturnItem) -> Result<ReturnSpec> {
    let expr = convert_expr(&item.expr)?;
    // Wildcard `*` is only permitted as the entire projection expression, never nested.
    if !matches!(expr, PlanExpr::Wildcard) && expr.contains_wildcard() {
        return Err(GraphError::Planning(
            "wildcard `*` cannot be nested inside another expression".to_owned(),
        ));
    }
    if matches!(expr, PlanExpr::Wildcard) && item.alias.is_some() {
        return Err(GraphError::Planning(
            "wildcard `*` cannot have an alias".to_owned(),
        ));
    }
    let output_name = item.alias.clone().unwrap_or_else(|| expr.to_string());
    Ok(ReturnSpec {
        expr,
        alias: item.alias.clone(),
        output_name,
    })
}

fn convert_order_by_item(item: &OrderByItem) -> Result<SortSpec> {
    let expr = convert_expr(&item.expr)?;
    if expr.contains_wildcard() {
        return Err(GraphError::Planning(
            "wildcard `*` is not allowed in ORDER BY clauses".to_owned(),
        ));
    }
    Ok(SortSpec {
        expr,
        ascending: matches!(item.direction, SortDirection::Asc),
    })
}

fn convert_expr(expr: &Expr) -> Result<PlanExpr> {
    match expr {
        Expr::Literal(v) => Ok(PlanExpr::Literal(v.clone())),
        Expr::Parameter(name) => Ok(PlanExpr::Parameter(name.clone())),
        Expr::Variable(name) => Ok(PlanExpr::Variable(name.clone())),
        Expr::Wildcard => Ok(PlanExpr::Wildcard),
        Expr::Property { expr: inner, key } => Ok(PlanExpr::Property {
            expr: Box::new(convert_expr(inner)?),
            key: key.clone(),
        }),
        Expr::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(convert_expr(item)?);
            }
            Ok(PlanExpr::List(out))
        }
        Expr::Map(entries) => {
            let mut out = Vec::with_capacity(entries.len());
            for (k, v) in entries {
                out.push((k.clone(), convert_expr(v)?));
            }
            Ok(PlanExpr::Map(out))
        }
        Expr::Unary { op, expr: inner } => Ok(PlanExpr::Unary {
            op: match op {
                UnaryOp::Not => PlanUnaryOp::Not,
                UnaryOp::Neg => PlanUnaryOp::Neg,
            },
            expr: Box::new(convert_expr(inner)?),
        }),
        Expr::Binary { left, op, right } => Ok(PlanExpr::Binary {
            left: Box::new(convert_expr(left)?),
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
                BinaryOp::RegexMatch => PlanBinaryOp::RegexMatch,
                BinaryOp::In => PlanBinaryOp::In,
                BinaryOp::Contains => PlanBinaryOp::Contains,
                BinaryOp::StartsWith => PlanBinaryOp::StartsWith,
                BinaryOp::EndsWith => PlanBinaryOp::EndsWith,
                BinaryOp::Add => PlanBinaryOp::Add,
                BinaryOp::Sub => PlanBinaryOp::Sub,
                BinaryOp::Mul => PlanBinaryOp::Mul,
                BinaryOp::Div => PlanBinaryOp::Div,
                BinaryOp::Mod => PlanBinaryOp::Mod,
                BinaryOp::Pow => PlanBinaryOp::Pow,
            },
            right: Box::new(convert_expr(right)?),
        }),
        Expr::IsNull {
            expr: inner,
            negated,
        } => Ok(PlanExpr::IsNull {
            expr: Box::new(convert_expr(inner)?),
            negated: *negated,
        }),
        Expr::HasLabel { expr: inner, label } => Ok(PlanExpr::HasLabel {
            expr: Box::new(convert_expr(inner)?),
            label: label.clone(),
        }),
        Expr::Index { expr: inner, index } => Ok(PlanExpr::Index {
            expr: Box::new(convert_expr(inner)?),
            index: Box::new(convert_expr(index)?),
        }),
        Expr::Slice {
            expr: inner,
            start,
            end,
        } => Ok(PlanExpr::Slice {
            expr: Box::new(convert_expr(inner)?),
            start: match start {
                Some(s) => Some(Box::new(convert_expr(s)?)),
                None => None,
            },
            end: match end {
                Some(e) => Some(Box::new(convert_expr(e)?)),
                None => None,
            },
        }),
        Expr::Case {
            operand,
            when_clauses,
            else_expr,
        } => {
            let op = match operand {
                Some(o) => Some(Box::new(convert_expr(o)?)),
                None => None,
            };
            let mut whens = Vec::with_capacity(when_clauses.len());
            for (w, t) in when_clauses {
                whens.push((convert_expr(w)?, convert_expr(t)?));
            }
            let el = match else_expr {
                Some(e) => Some(Box::new(convert_expr(e)?)),
                None => None,
            };
            Ok(PlanExpr::Case {
                operand: op,
                when_clauses: whens,
                else_expr: el,
            })
        }
        Expr::ListComprehension {
            variable,
            list,
            filter,
            map,
        } => Ok(PlanExpr::ListComprehension {
            variable: variable.clone(),
            list: Box::new(convert_expr(list)?),
            filter: match filter {
                Some(f) => Some(Box::new(convert_expr(f)?)),
                None => None,
            },
            map: match map {
                Some(m) => Some(Box::new(convert_expr(m)?)),
                None => None,
            },
        }),
        Expr::ListPredicate {
            kind,
            variable,
            list,
            predicate,
        } => Ok(PlanExpr::ListPredicate {
            kind: match kind {
                ListPredicateKind::All => PlanListPredicateKind::All,
                ListPredicateKind::Any => PlanListPredicateKind::Any,
                ListPredicateKind::None => PlanListPredicateKind::None,
                ListPredicateKind::Single => PlanListPredicateKind::Single,
            },
            variable: variable.clone(),
            list: Box::new(convert_expr(list)?),
            predicate: Box::new(convert_expr(predicate)?),
        }),
        Expr::Reduce {
            accumulator,
            init,
            variable,
            list,
            expr: step,
        } => Ok(PlanExpr::Reduce(Box::new(PlanReduceExpr {
            accumulator: accumulator.clone(),
            init: convert_expr(init)?,
            variable: variable.clone(),
            list: convert_expr(list)?,
            expr: convert_expr(step)?,
        }))),
        Expr::MapProjection { expr: base, items } => {
            let mut converted = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    MapProjectionItem::Property(key) => {
                        converted.push(PlanMapProjectionItem::Property(key.clone()));
                    }
                    MapProjectionItem::Entry { key, value } => {
                        converted.push(PlanMapProjectionItem::Entry {
                            key: key.clone(),
                            value: convert_expr(value)?,
                        });
                    }
                    MapProjectionItem::AllProperties => {
                        converted.push(PlanMapProjectionItem::AllProperties);
                    }
                }
            }
            Ok(PlanExpr::MapProjection {
                expr: Box::new(convert_expr(base)?),
                items: converted,
            })
        }
        Expr::ExistsPattern(pat) => Ok(PlanExpr::ExistsPattern(Box::new(convert_pattern(pat)?))),
        Expr::ExistsExpr(inner) => Ok(PlanExpr::ExistsExpr(Box::new(convert_expr(inner)?))),
        Expr::ExistsSubquery(subquery) => {
            let lp = query_to_logical(subquery)?;
            reject_subquery_mutations(&lp, "EXISTS")?;
            Ok(PlanExpr::ExistsSubquery(Box::new(lp)))
        }
        Expr::CountSubquery(subquery) => {
            let lp = query_to_logical(subquery)?;
            reject_subquery_mutations(&lp, "COUNT")?;
            Ok(PlanExpr::CountSubquery(Box::new(lp)))
        }
        Expr::CollectSubquery(subquery) => {
            let lp = query_to_logical(subquery)?;
            reject_subquery_mutations(&lp, "COLLECT")?;
            Ok(PlanExpr::CollectSubquery(Box::new(lp)))
        }
        Expr::FunctionCall {
            name,
            distinct,
            args,
        } => {
            let mut out = Vec::with_capacity(args.len());
            for arg in args {
                out.push(convert_expr(arg)?);
            }
            Ok(PlanExpr::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: out,
            })
        }
        Expr::CountStar => Ok(PlanExpr::CountStar),
    }
}

fn reject_subquery_mutations(plan: &LogicalPlan, kind: &str) -> Result<()> {
    if logical_plan_has_mutations(plan) {
        return Err(GraphError::Planning(format!(
            "updating clauses are not allowed inside {kind} {{ ... }} subquery expressions"
        )));
    }
    Ok(())
}

fn logical_plan_has_mutations(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::Create { .. }
        | LogicalPlan::Merge { .. }
        | LogicalPlan::Set { .. }
        | LogicalPlan::Remove { .. }
        | LogicalPlan::Delete { .. }
        | LogicalPlan::Foreach { .. }
        | LogicalPlan::CreateIndex { .. }
        | LogicalPlan::DropIndex { .. }
        | LogicalPlan::DropNamedIndex { .. }
        | LogicalPlan::CreateConstraint { .. }
        | LogicalPlan::DropConstraint { .. }
        | LogicalPlan::BeginTransaction
        | LogicalPlan::CommitTransaction
        | LogicalPlan::RollbackTransaction
        | LogicalPlan::TerminateTransactions { .. } => true,

        LogicalPlan::SingleRow
        | LogicalPlan::Argument
        | LogicalPlan::Show(_)
        | LogicalPlan::ShowTransactions { .. } => false,

        LogicalPlan::Match { input, .. }
        | LogicalPlan::OptionalMatch { input, .. }
        | LogicalPlan::With { input, .. }
        | LogicalPlan::Unwind { input, .. }
        | LogicalPlan::CallProcedure { input, .. }
        | LogicalPlan::Project { input, .. } => logical_plan_has_mutations(input),

        LogicalPlan::CallSubquery { input, subquery } => {
            logical_plan_has_mutations(input) || logical_plan_has_mutations(subquery)
        }
        LogicalPlan::Union { left, right, .. } => {
            logical_plan_has_mutations(left) || logical_plan_has_mutations(right)
        }
    }
}
