//! Zero-lock, zero-clone extension SDK for custom Cypher scalar functions (`CypherFunction`),
//! read/write/transaction-managing procedures (`CypherProcedure`), and composable `GraphPlugin`
//! bundles registered into [`ProcedureRegistry`].

use crate::eval::{BindingValue, ParamListRef};
use crate::executor::{plan_has_mutations, ExecutionConfig, Executor};
use crate::frontend::{query_to_logical, PreparedQuery};
use crate::plan::{PhysicalPlan, Planner};
use crate::result::{EvalValue, ExecutionStats, QueryParams, QueryResult};
use graph_core::{EdgeId, GraphError, GraphStore, NodeId, PropertyValue, Result};
use graph_cypher::parse_query;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::ops::{Bound, ControlFlow};
use std::sync::{Arc, OnceLock};

/// Execution mode declaring whether a [`CypherProcedure`] only reads or mutates the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProcedureMode {
    /// Read-only procedure (safe inside `EXISTS { ... }`, `COUNT { ... }`, and read subplans).
    #[default]
    Read,
    /// Mutating procedure requiring write access to `&mut dyn GraphStore`.
    Write,
}

/// Output column specification for a [`CypherProcedure`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcedureOutput {
    /// Ordered canonical column names yielded by the procedure (`YIELD ...`).
    Columns(&'static [&'static str]),
    /// Void procedure returning zero columns (`CALL proc()` passes upstream rows 1:1 when chained).
    Void,
}

impl ProcedureOutput {
    /// Returns the canonical column names, or an empty slice for [`ProcedureOutput::Void`].
    #[inline]
    pub const fn columns(&self) -> &'static [&'static str] {
        match self {
            Self::Columns(cols) => cols,
            Self::Void => &[],
        }
    }

    /// Returns `true` when this procedure yields no columns (`ProcedureOutput::Void`).
    #[inline]
    pub const fn is_void(&self) -> bool {
        matches!(self, Self::Void)
    }
}

/// Zero-clone borrowed argument view passed into [`CypherFunction`] and [`CypherProcedure`] calls.
#[derive(Debug, Clone, Copy)]
pub enum ArgRef<'a> {
    /// Cypher `null`.
    Null,
    /// Boolean scalar.
    Bool(bool),
    /// 64-bit signed integer scalar.
    Int(i64),
    /// 64-bit floating-point scalar.
    Float(f64),
    /// Borrowed UTF-8 string slice.
    Str(&'a str),
    /// Borrowed `PropertyValue` (primarily scalar lists `PropertyValue::List`).
    Prop(&'a PropertyValue),
    /// Borrowed rich `EvalValue` (maps, heterogeneous lists, etc.).
    Eval(&'a EvalValue),
    /// Zero-clone node identifier handle (read properties/labels via `ctx.store().get_node(id)`).
    Node(NodeId),
    /// Zero-clone edge identifier handle (read type/endpoints via `ctx.store().get_edge(id)`).
    Edge(EdgeId),
    /// Borrowed slice of edge identifiers for path/relationship lists.
    EdgeList(&'a [EdgeId]),
    /// Borrowed graph path slice.
    Path {
        /// Ordered node identifiers along the path.
        nodes: &'a [NodeId],
        /// Ordered edge identifiers along the path.
        edges: &'a [EdgeId],
    },
}

impl<'a> ArgRef<'a> {
    /// Wraps a borrowed `PropertyValue` without cloning.
    #[inline]
    pub fn from_prop(p: &'a PropertyValue) -> Self {
        match p {
            PropertyValue::Null => Self::Null,
            PropertyValue::Bool(b) => Self::Bool(*b),
            PropertyValue::Int(i) => Self::Int(*i),
            PropertyValue::Float(f) => Self::Float(*f),
            PropertyValue::String(s) => Self::Str(s.as_str()),
            PropertyValue::List(_) => Self::Prop(p),
        }
    }

    /// Wraps a borrowed `EvalValue` without cloning.
    #[inline]
    pub fn from_eval(v: &'a EvalValue) -> Self {
        match v {
            EvalValue::Scalar(p) => Self::from_prop(p),
            EvalValue::Node(n) => Self::Node(n.id),
            EvalValue::Edge(e) => Self::Edge(e.id),
            other => Self::Eval(other),
        }
    }

    /// Wraps a runtime `BindingValue` without cloning using `param_lists` for `UNWIND $param` elements.
    #[inline]
    pub(crate) fn from_binding(
        binding: &'a BindingValue,
        param_lists: &'a [ParamListRef<'a>],
    ) -> Self {
        match binding {
            BindingValue::Node(id) => Self::Node(*id),
            BindingValue::Edge(id) => Self::Edge(*id),
            BindingValue::EdgeList(ids) => Self::EdgeList(ids.as_slice()),
            BindingValue::Path { nodes, edges } => Self::Path {
                nodes: nodes.as_slice(),
                edges: edges.as_slice(),
            },
            BindingValue::ParamElem(list_id, elem_idx) => {
                let Some(list_ref) = param_lists.get(*list_id as usize) else {
                    return Self::Null;
                };
                if let Some(eval_ref) = list_ref.get_eval_ref(*elem_idx as usize) {
                    return Self::from_eval(eval_ref);
                }
                if let Some(prop_ref) = list_ref.get_prop(*elem_idx as usize) {
                    return Self::from_prop(prop_ref);
                }
                Self::Null
            }
            BindingValue::Eval(v) => Self::from_eval(v),
        }
    }

    /// Returns `true` if the argument is Cypher `null`.
    #[inline]
    pub fn is_null(&self) -> bool {
        match self {
            Self::Null => true,
            Self::Prop(p) => p.is_null(),
            Self::Eval(e) => e.is_null(),
            _ => false,
        }
    }

    /// Returns a human-readable Cypher type name for diagnostics.
    #[inline]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "Null",
            Self::Bool(_) => "Boolean",
            Self::Int(_) => "Integer",
            Self::Float(_) => "Float",
            Self::Str(_) => "String",
            Self::Prop(p) => p.type_name(),
            Self::Eval(e) => e.type_name(),
            Self::Node(_) => "Node",
            Self::Edge(_) => "Relationship",
            Self::EdgeList(_) => "List<Relationship>",
            Self::Path { .. } => "Path",
        }
    }

    /// Returns the boolean value if this argument is `Boolean`.
    #[inline]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Prop(PropertyValue::Bool(b)) => Some(*b),
            Self::Eval(EvalValue::Scalar(PropertyValue::Bool(b))) => Some(*b),
            _ => None,
        }
    }

    /// Returns the integer value if this argument is `Integer`.
    #[inline]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Prop(PropertyValue::Int(i)) => Some(*i),
            Self::Eval(EvalValue::Scalar(PropertyValue::Int(i))) => Some(*i),
            _ => None,
        }
    }

    /// Returns the numeric value coerced to `f64` if this argument is `Integer` or `Float`.
    #[inline]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(f) => Some(*f),
            Self::Int(i) => Some(*i as f64),
            Self::Prop(PropertyValue::Float(f)) => Some(*f),
            Self::Prop(PropertyValue::Int(i)) => Some(*i as f64),
            Self::Eval(EvalValue::Scalar(PropertyValue::Float(f))) => Some(*f),
            Self::Eval(EvalValue::Scalar(PropertyValue::Int(i))) => Some(*i as f64),
            _ => None,
        }
    }

    /// Returns the borrowed string slice if this argument is `String`.
    #[inline]
    pub fn as_str(&self) -> Option<&'a str> {
        match self {
            Self::Str(s) => Some(s),
            Self::Prop(PropertyValue::String(s)) => Some(s.as_str()),
            Self::Eval(EvalValue::Scalar(PropertyValue::String(s))) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Returns the `NodeId` if this argument represents a graph node.
    #[inline]
    pub fn as_node_id(&self) -> Option<NodeId> {
        match self {
            Self::Node(id) => Some(*id),
            Self::Eval(EvalValue::Node(n)) => Some(n.id),
            _ => None,
        }
    }

    /// Returns the `EdgeId` if this argument represents a graph relationship.
    #[inline]
    pub fn as_edge_id(&self) -> Option<EdgeId> {
        match self {
            Self::Edge(id) => Some(*id),
            Self::Eval(EvalValue::Edge(e)) => Some(e.id),
            _ => None,
        }
    }

    /// Returns the borrowed map if this argument is `EvalValue::Map`.
    #[inline]
    pub fn as_map(&self) -> Option<&'a BTreeMap<String, EvalValue>> {
        match self {
            Self::Eval(EvalValue::Map(m)) => Some(m),
            _ => None,
        }
    }

    /// Returns `true` if this argument represents a list (`PropertyValue::List`, `EvalValue::List`, or `EdgeList`).
    #[inline]
    pub fn is_list(&self) -> bool {
        matches!(
            self,
            Self::Prop(PropertyValue::List(_))
                | Self::EdgeList(_)
                | Self::Eval(EvalValue::List(_) | EvalValue::Scalar(PropertyValue::List(_)))
        )
    }

    /// Materializes this argument into an owned [`EvalValue`] using `store` for nodes/edges.
    pub fn to_eval(&self, store: &dyn GraphStore) -> Result<EvalValue> {
        match self {
            Self::Null => Ok(EvalValue::null()),
            Self::Bool(b) => Ok(EvalValue::from(*b)),
            Self::Int(i) => Ok(EvalValue::from(*i)),
            Self::Float(f) => Ok(EvalValue::from(*f)),
            Self::Str(s) => Ok(EvalValue::from(*s)),
            Self::Prop(p) => Ok(EvalValue::Scalar((*p).clone())),
            Self::Eval(v) => Ok((*v).clone()),
            Self::Node(id) => store
                .get_node(*id)
                .cloned()
                .map(EvalValue::Node)
                .ok_or(GraphError::NodeNotFound(*id)),
            Self::Edge(id) => store
                .get_edge(*id)
                .cloned()
                .map(EvalValue::Edge)
                .ok_or(GraphError::EdgeNotFound(*id)),
            Self::EdgeList(ids) => {
                let items = ids
                    .iter()
                    .map(|eid| PropertyValue::Int(eid.as_u64() as i64))
                    .collect();
                Ok(EvalValue::Scalar(PropertyValue::List(items)))
            }
            Self::Path { nodes, edges } => Ok(EvalValue::Path {
                nodes: nodes.to_vec(),
                edges: edges.to_vec(),
            }),
        }
    }

    /// Converts this argument into a lightweight runtime `BindingValue` without touching entity payloads.
    pub(crate) fn to_binding(self) -> BindingValue {
        match self {
            Self::Null => BindingValue::Eval(EvalValue::null()),
            Self::Bool(b) => BindingValue::Eval(EvalValue::from(b)),
            Self::Int(i) => BindingValue::Eval(EvalValue::from(i)),
            Self::Float(f) => BindingValue::Eval(EvalValue::from(f)),
            Self::Str(s) => BindingValue::Eval(EvalValue::from(s)),
            Self::Prop(p) => BindingValue::Eval(EvalValue::Scalar(p.clone())),
            Self::Eval(v) => BindingValue::from_eval(v.clone()),
            Self::Node(id) => BindingValue::Node(id),
            Self::Edge(id) => BindingValue::Edge(id),
            Self::EdgeList(ids) => BindingValue::EdgeList(ids.to_vec()),
            Self::Path { nodes, edges } => BindingValue::Path {
                nodes: nodes.to_vec(),
                edges: edges.to_vec(),
            },
        }
    }
}

/// Output cell returned in each row of a [`CypherProcedure`] invocation.
#[derive(Debug, Clone)]
pub enum ProcedureValue {
    /// Lightweight node handle materialized lazily on projection.
    Node(NodeId),
    /// Lightweight relationship handle materialized lazily on projection.
    Edge(EdgeId),
    /// Ordered edge identifier list.
    EdgeList(Vec<EdgeId>),
    /// Graph path represented by node and edge IDs.
    Path {
        /// Ordered node IDs along the path.
        nodes: Vec<NodeId>,
        /// Ordered edge IDs along the path.
        edges: Vec<EdgeId>,
    },
    /// Any scalar, map, or heterogeneous list value.
    Eval(EvalValue),
}

impl ProcedureValue {
    #[inline]
    pub(crate) fn into_binding(self) -> BindingValue {
        match self {
            Self::Node(id) => BindingValue::Node(id),
            Self::Edge(id) => BindingValue::Edge(id),
            Self::EdgeList(ids) => BindingValue::EdgeList(ids),
            Self::Path { nodes, edges } => BindingValue::Path { nodes, edges },
            Self::Eval(v) => BindingValue::from_eval(v),
        }
    }
}

impl From<EvalValue> for ProcedureValue {
    #[inline]
    fn from(v: EvalValue) -> Self {
        Self::Eval(v)
    }
}

impl From<PropertyValue> for ProcedureValue {
    #[inline]
    fn from(v: PropertyValue) -> Self {
        Self::Eval(EvalValue::Scalar(v))
    }
}

impl From<NodeId> for ProcedureValue {
    #[inline]
    fn from(id: NodeId) -> Self {
        Self::Node(id)
    }
}

impl From<EdgeId> for ProcedureValue {
    #[inline]
    fn from(id: EdgeId) -> Self {
        Self::Edge(id)
    }
}

impl From<i64> for ProcedureValue {
    #[inline]
    fn from(v: i64) -> Self {
        Self::Eval(EvalValue::from(v))
    }
}

impl From<f64> for ProcedureValue {
    #[inline]
    fn from(v: f64) -> Self {
        Self::Eval(EvalValue::from(v))
    }
}

impl From<bool> for ProcedureValue {
    #[inline]
    fn from(v: bool) -> Self {
        Self::Eval(EvalValue::from(v))
    }
}

impl From<String> for ProcedureValue {
    #[inline]
    fn from(v: String) -> Self {
        Self::Eval(EvalValue::from(v))
    }
}

impl From<&str> for ProcedureValue {
    #[inline]
    fn from(v: &str) -> Self {
        Self::Eval(EvalValue::from(v))
    }
}

fn compile_regex_cached<'c>(
    cache: &'c mut HashMap<String, Regex>,
    pattern: &str,
) -> Result<&'c Regex> {
    if !cache.contains_key(pattern) {
        let compiled = Regex::new(pattern).map_err(|err| {
            GraphError::Execution(format!("invalid regex pattern `{pattern}`: {err}"))
        })?;
        cache.insert(pattern.to_owned(), compiled);
    }
    cache
        .get(pattern)
        .ok_or_else(|| GraphError::Execution("regex cache lookup failed".to_owned()))
}

/// Execution context provided to scalar [`CypherFunction`] implementations.
pub struct FunctionContext<'a> {
    pub(crate) store: &'a dyn GraphStore,
    pub(crate) regex_cache: &'a mut HashMap<String, Regex>,
}

impl fmt::Debug for FunctionContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FunctionContext")
            .field("node_count", &self.store.node_count())
            .field("cached_regexes", &self.regex_cache.len())
            .finish()
    }
}

impl<'a> FunctionContext<'a> {
    /// Returns a read-only handle to the active graph store.
    #[inline]
    pub fn store(&self) -> &dyn GraphStore {
        self.store
    }

    /// Compiles and caches `pattern` in the execution-local regex cache without locks.
    pub fn compile_regex(&mut self, pattern: &str) -> Result<&Regex> {
        compile_regex_cached(self.regex_cache, pattern)
    }
}

/// Execution context provided to [`CypherProcedure`] implementations, allowing direct
/// storage access, mutation telemetry updates, and nested Cypher execution with zero locks.
pub struct ProcedureContext<'a> {
    pub(crate) store: &'a mut dyn GraphStore,
    pub(crate) registry: &'a ProcedureRegistry,
    pub(crate) config: ExecutionConfig,
    pub(crate) stats: &'a mut ExecutionStats,
    pub(crate) regex_cache: &'a mut HashMap<String, Regex>,
}

impl fmt::Debug for ProcedureContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcedureContext")
            .field("node_count", &self.store.node_count())
            .field("stats", &self.stats)
            .field("cached_regexes", &self.regex_cache.len())
            .finish()
    }
}

impl<'a> ProcedureContext<'a> {
    /// Returns a read-only handle to the active graph store.
    #[inline]
    pub fn store(&self) -> &dyn GraphStore {
        self.store
    }

    /// Returns a mutable handle to the active graph store (e.g., for direct batched mutations).
    #[inline]
    pub fn store_mut(&mut self) -> &mut dyn GraphStore {
        self.store
    }

    /// Returns a mutable handle to cumulative execution mutation statistics.
    #[inline]
    pub fn stats_mut(&mut self) -> &mut ExecutionStats {
        self.stats
    }

    /// Returns the active [`ProcedureRegistry`] visible to nested Cypher queries.
    #[inline]
    pub fn registry(&self) -> &ProcedureRegistry {
        self.registry
    }

    /// Returns the active execution configuration.
    #[inline]
    pub const fn config(&self) -> ExecutionConfig {
        self.config
    }

    /// Compiles and caches `pattern` in the execution-local regex cache without locks.
    pub fn compile_regex(&mut self, pattern: &str) -> Result<&Regex> {
        compile_regex_cached(self.regex_cache, pattern)
    }

    /// Parses and translates a nested Cypher query once into a reusable [`PreparedQuery`].
    pub fn prepare(&self, cypher: &str) -> Result<PreparedQuery> {
        let ast = parse_query(cypher)?;
        let logical = query_to_logical(&ast)?;
        Ok(PreparedQuery::from_parts(ast, logical))
    }

    /// Compiles a parameter-independent [`PhysicalPlan`] template for repeated batch execution.
    pub fn plan_template(&self, prepared: &PreparedQuery) -> Result<Option<PhysicalPlan>> {
        Planner::new().plan_template_with_registry(
            &self.store,
            prepared.logical_plan(),
            self.registry,
        )
    }

    /// Executes a nested Cypher query (reads or writes) with `params`, merging mutation stats.
    pub fn execute_cypher(&mut self, cypher: &str, params: &QueryParams) -> Result<QueryResult> {
        let prepared = self.prepare(cypher)?;
        self.execute_prepared(&prepared, params)
    }

    /// Executes a read-only Cypher fragment, rejecting queries containing mutations.
    pub fn execute_cypher_readonly(
        &mut self,
        cypher: &str,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let prepared = self.prepare(cypher)?;
        let plan = Planner::new().plan_with_registry(
            &self.store,
            prepared.logical_plan(),
            params,
            self.registry,
        )?;
        if plan_has_mutations(&plan) {
            return Err(GraphError::Execution(
                "read-only procedure context cannot execute mutating Cypher".to_owned(),
            ));
        }
        self.execute_prepared_plan(&plan, params)
    }

    /// Plans and executes a pre-parsed [`PreparedQuery`] against the store with `params`.
    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedQuery,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let plan = Planner::new().plan_with_registry(
            &self.store,
            prepared.logical_plan(),
            params,
            self.registry,
        )?;
        self.execute_prepared_plan(&plan, params)
    }

    /// Executes an already-compiled [`PhysicalPlan`] template against the store with `params`.
    pub fn execute_prepared_plan(
        &mut self,
        plan: &PhysicalPlan,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        let res = Executor::with_config(self.config).execute_with_registry(
            &mut self.store,
            plan,
            params,
            self.registry,
        )?;
        self.stats.nodes_created += res.stats.nodes_created;
        self.stats.edges_created += res.stats.edges_created;
        self.stats.properties_set += res.stats.properties_set;
        self.stats.labels_added += res.stats.labels_added;
        self.stats.nodes_deleted += res.stats.nodes_deleted;
        self.stats.edges_deleted += res.stats.edges_deleted;
        Ok(res)
    }
}

/// Custom Cypher scalar function callable inline from expressions (including dotted namespaces).
pub trait CypherFunction: Send + Sync {
    /// Canonical Cypher function name (lookup is case-insensitive), e.g. `"apoc.coll.toSet"`.
    fn name(&self) -> &str;

    /// Evaluates the function with zero-clone [`ArgRef`] inputs.
    fn call(&self, ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue>;
}

/// Custom Cypher procedure callable via `CALL name(...) [YIELD ...]`.
pub trait CypherProcedure: Send + Sync {
    /// Canonical Cypher procedure name (lookup is case-insensitive), e.g. `"apoc.create.addLabels"`.
    fn name(&self) -> &str;

    /// Whether this procedure only reads or also writes to the store.
    fn mode(&self) -> ProcedureMode {
        ProcedureMode::Read
    }

    /// Output schema declaration (canonical column list or [`ProcedureOutput::Void`]).
    fn output(&self) -> ProcedureOutput;

    /// Returns `true` if this procedure opens/commits its own transactions internally
    /// (e.g., `apoc.periodic.iterate`), opting out of automatic outer implicit transaction wrapping.
    fn manages_own_transactions(&self) -> bool {
        false
    }

    /// Executes the procedure and returns output rows aligned with `self.output().columns()`.
    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>>;
}

/// Reusable bundle of custom Cypher functions and procedures registered via `QueryEngine::register_plugin`.
pub trait GraphPlugin {
    /// Descriptive plugin name for diagnostics.
    fn name(&self) -> &str;

    /// Registers all functions and procedures provided by this plugin.
    fn register(&self, registry: &mut ProcedureRegistry) -> Result<()>;
}

/// Ergonomic closure-backed [`CypherFunction`] adapter.
pub struct FnFunction<F> {
    name: String,
    func: F,
}

impl<F> fmt::Debug for FnFunction<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnFunction")
            .field("name", &self.name)
            .finish()
    }
}

impl<F> FnFunction<F>
where
    F: Fn(&mut FunctionContext<'_>, &[ArgRef<'_>]) -> Result<EvalValue> + Send + Sync,
{
    /// Creates a closure-backed [`CypherFunction`] named `name`.
    pub fn new(name: impl Into<String>, func: F) -> Self {
        Self {
            name: name.into(),
            func,
        }
    }
}

impl<F> CypherFunction for FnFunction<F>
where
    F: Fn(&mut FunctionContext<'_>, &[ArgRef<'_>]) -> Result<EvalValue> + Send + Sync,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn call(&self, ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        (self.func)(ctx, args)
    }
}

/// Ergonomic closure-backed [`CypherProcedure`] adapter.
pub struct FnProcedure<F> {
    name: String,
    mode: ProcedureMode,
    output: ProcedureOutput,
    func: F,
}

impl<F> fmt::Debug for FnProcedure<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FnProcedure")
            .field("name", &self.name)
            .field("mode", &self.mode)
            .field("output", &self.output)
            .finish()
    }
}

impl<F> FnProcedure<F>
where
    F: Fn(&mut ProcedureContext<'_>, &[ArgRef<'_>]) -> Result<Vec<Vec<ProcedureValue>>>
        + Send
        + Sync,
{
    /// Creates a closure-backed [`CypherProcedure`] named `name`.
    pub fn new(
        name: impl Into<String>,
        mode: ProcedureMode,
        output: ProcedureOutput,
        func: F,
    ) -> Self {
        Self {
            name: name.into(),
            mode,
            output,
            func,
        }
    }
}

impl<F> CypherProcedure for FnProcedure<F>
where
    F: Fn(&mut ProcedureContext<'_>, &[ArgRef<'_>]) -> Result<Vec<Vec<ProcedureValue>>>
        + Send
        + Sync,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn mode(&self) -> ProcedureMode {
        self.mode
    }

    fn output(&self) -> ProcedureOutput {
        self.output.clone()
    }

    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>> {
        (self.func)(ctx, args)
    }
}

/// Immutable-by-construction registry of custom and built-in Cypher functions and procedures.
///
/// Uses `Arc<dyn CypherFunction>` / `Arc<dyn CypherProcedure>` purely for cheap immutable vtable
/// cloning with zero locks (`RwLock`/`Mutex`), zero reference cycles, and case-insensitive lookup.
#[derive(Clone, Default)]
pub struct ProcedureRegistry {
    functions: HashMap<String, Arc<dyn CypherFunction>>,
    procedures: HashMap<String, Arc<dyn CypherProcedure>>,
}

impl fmt::Debug for ProcedureRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcedureRegistry")
            .field("functions", &self.list_functions())
            .field("procedures", &self.list_procedures())
            .finish()
    }
}

static DEFAULT_BUILTIN_REGISTRY: OnceLock<ProcedureRegistry> = OnceLock::new();

impl ProcedureRegistry {
    /// Creates an empty [`ProcedureRegistry`] with no built-in procedures or functions registered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`ProcedureRegistry`] pre-populated with all built-in `algo.*`, `db.*`, and
    /// built-in plugin procedures/functions.
    pub fn with_builtins() -> Self {
        let mut reg = Self::new();
        let _ = reg.register_plugin(crate::algo::AlgoAndDbPlugin);
        let _ = reg.register_plugin(crate::apoc::ApocPlugin);
        reg
    }

    /// Returns a shared static reference to the built-in registry (used by standalone `Planner`/`Executor`).
    pub(crate) fn default_builtins() -> &'static Self {
        DEFAULT_BUILTIN_REGISTRY.get_or_init(Self::with_builtins)
    }

    /// Registers a custom [`CypherFunction`], rejecting duplicate names (case-insensitive).
    pub fn register_function<F: CypherFunction + 'static>(&mut self, func: F) -> Result<&mut Self> {
        let key = func.name().to_ascii_lowercase();
        if self.functions.contains_key(&key) {
            return Err(GraphError::InvalidArgument(format!(
                "function `{}` is already registered",
                func.name()
            )));
        }
        self.functions.insert(key, Arc::new(func));
        Ok(self)
    }

    /// Registers a custom [`CypherProcedure`], rejecting duplicate names (case-insensitive).
    pub fn register_procedure<P: CypherProcedure + 'static>(
        &mut self,
        proc: P,
    ) -> Result<&mut Self> {
        let key = proc.name().to_ascii_lowercase();
        if self.procedures.contains_key(&key) {
            return Err(GraphError::InvalidArgument(format!(
                "procedure `{}` is already registered",
                proc.name()
            )));
        }
        self.procedures.insert(key, Arc::new(proc));
        Ok(self)
    }

    /// Installs a [`GraphPlugin`] bundle into this registry.
    pub fn register_plugin<P: GraphPlugin>(&mut self, plugin: P) -> Result<&mut Self> {
        plugin.register(self)?;
        Ok(self)
    }

    /// Looks up a registered function case-insensitively.
    #[inline]
    pub fn get_function(&self, name: &str) -> Option<&Arc<dyn CypherFunction>> {
        self.functions.get(&name.to_ascii_lowercase())
    }

    /// Looks up a registered procedure case-insensitively.
    #[inline]
    pub fn get_procedure(&self, name: &str) -> Option<&Arc<dyn CypherProcedure>> {
        self.procedures.get(&name.to_ascii_lowercase())
    }

    /// Returns `true` if a function with `name` (case-insensitive) is registered.
    #[inline]
    pub fn has_function(&self, name: &str) -> bool {
        self.functions.contains_key(&name.to_ascii_lowercase())
    }

    /// Returns `true` if a procedure with `name` (case-insensitive) is registered.
    #[inline]
    pub fn has_procedure(&self, name: &str) -> bool {
        self.procedures.contains_key(&name.to_ascii_lowercase())
    }

    /// Lists all registered canonical function names in sorted order.
    pub fn list_functions(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .functions
            .values()
            .map(|f| f.name().to_owned())
            .collect();
        names.sort();
        names
    }

    /// Lists all registered canonical procedure names in sorted order.
    pub fn list_procedures(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .procedures
            .values()
            .map(|p| p.name().to_owned())
            .collect();
        names.sort();
        names
    }
}

/// Read-only `GraphStore` adapter used inside `eval_readonly_plan` so `ProcedureMode::Read`
/// procedures receive `&mut dyn GraphStore` safely while any attempted store mutation fails fast.
pub(crate) struct ReadOnlyStoreAdapter<'a>(pub(crate) &'a dyn GraphStore);

impl GraphStore for ReadOnlyStoreAdapter<'_> {
    fn get_node(&self, id: NodeId) -> Option<&graph_core::Node> {
        self.0.get_node(id)
    }

    fn get_edge(&self, id: EdgeId) -> Option<&graph_core::Edge> {
        self.0.get_edge(id)
    }

    fn node_count(&self) -> usize {
        self.0.node_count()
    }

    fn edge_count(&self) -> usize {
        self.0.edge_count()
    }

    fn label_count(&self, label: &str) -> usize {
        self.0.label_count(label)
    }

    fn degree(&self, node: NodeId, direction: graph_core::Direction) -> usize {
        self.0.degree(node, direction)
    }

    fn all_node_ids(&self) -> Vec<NodeId> {
        self.0.all_node_ids()
    }

    fn all_edge_ids(&self) -> Vec<EdgeId> {
        self.0.all_edge_ids()
    }

    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        self.0.nodes_by_label(label)
    }

    fn neighbors(
        &self,
        node: NodeId,
        direction: graph_core::Direction,
        rel_type: Option<&str>,
    ) -> Vec<graph_core::AdjEntry> {
        self.0.neighbors(node, direction, rel_type)
    }

    fn for_each_node_id(&self, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        self.0.for_each_node_id(f);
    }

    fn for_each_node_with_label(&self, label: &str, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        self.0.for_each_node_with_label(label, f);
    }

    fn for_each_neighbor(
        &self,
        node: NodeId,
        direction: graph_core::Direction,
        rel_type: Option<&str>,
        f: &mut dyn FnMut(graph_core::AdjEntry) -> ControlFlow<()>,
    ) {
        self.0.for_each_neighbor(node, direction, rel_type, f);
    }

    fn has_property_index(&self, label: &str, key: &str) -> bool {
        self.0.has_property_index(label, key)
    }

    fn list_labels(&self) -> Vec<(String, usize)> {
        self.0.list_labels()
    }

    fn list_rel_types(&self) -> Vec<(String, usize)> {
        self.0.list_rel_types()
    }

    fn list_property_indexes(&self) -> Vec<(String, String)> {
        self.0.list_property_indexes()
    }

    fn has_named_index(&self, name: &str) -> bool {
        self.0.has_named_index(name)
    }

    fn list_named_indexes(&self) -> Vec<(String, String, String, String)> {
        self.0.list_named_indexes()
    }

    fn has_range_index(&self, label: &str, key: &str) -> bool {
        self.0.has_range_index(label, key)
    }

    fn list_range_indexes(&self) -> Vec<(String, String)> {
        self.0.list_range_indexes()
    }

    fn for_each_node_by_property_range(
        &self,
        label: &str,
        key: &str,
        lower: Bound<&PropertyValue>,
        upper: Bound<&PropertyValue>,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        self.0
            .for_each_node_by_property_range(label, key, lower, upper, f);
    }

    fn has_unique_constraint(&self, label: &str, key: &str) -> bool {
        self.0.has_unique_constraint(label, key)
    }

    fn list_unique_constraints(&self) -> Vec<(String, String)> {
        self.0.list_unique_constraints()
    }

    fn for_each_node_by_property(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        self.0.for_each_node_by_property(label, key, value, f);
    }

    fn schema_version(&self) -> u64 {
        self.0.schema_version()
    }

    fn is_wal_enabled(&self) -> bool {
        self.0.is_wal_enabled()
    }

    fn in_transaction(&self) -> bool {
        self.0.in_transaction()
    }

    fn create_node(
        &mut self,
        _labels: Vec<String>,
        _properties: graph_core::PropertyMap,
    ) -> Result<NodeId> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn create_edge(
        &mut self,
        _src: NodeId,
        _dst: NodeId,
        _rel_type: String,
        _properties: graph_core::PropertyMap,
    ) -> Result<EdgeId> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn set_node_property(
        &mut self,
        _id: NodeId,
        _key: String,
        _value: PropertyValue,
    ) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn remove_node_property(&mut self, _id: NodeId, _key: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn add_node_label(&mut self, _id: NodeId, _label: String) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn remove_node_label(&mut self, _id: NodeId, _label: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn set_edge_property(
        &mut self,
        _id: EdgeId,
        _key: String,
        _value: PropertyValue,
    ) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn remove_edge_property(&mut self, _id: EdgeId, _key: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn delete_edge(&mut self, _id: EdgeId) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn delete_node(&mut self, _id: NodeId) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn detach_delete_node(&mut self, _id: NodeId) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn create_property_index(&mut self, _label: &str, _key: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn drop_property_index(&mut self, _label: &str, _key: &str) -> Result<bool> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn create_range_index(&mut self, _label: &str, _key: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn drop_range_index(&mut self, _label: &str, _key: &str) -> Result<bool> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn create_named_property_index(&mut self, _name: &str, _label: &str, _key: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn create_named_range_index(&mut self, _name: &str, _label: &str, _key: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn drop_index_by_name(&mut self, _name: &str) -> Result<bool> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn create_unique_constraint(&mut self, _label: &str, _key: &str) -> Result<()> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }

    fn drop_unique_constraint(&mut self, _label: &str, _key: &str) -> Result<bool> {
        Err(GraphError::Execution(
            "cannot mutate store inside a read-only subplan".to_owned(),
        ))
    }
}
