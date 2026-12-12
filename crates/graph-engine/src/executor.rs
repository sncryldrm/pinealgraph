//! Pattern-matching, streaming traversal, aggregation, and mutation executor over `GraphStore`.

use crate::eval::{
    canonical_float, eval_expr, eval_expr_scalar, eval_non_negative_usize, eval_predicate,
    eval_to_property_value, materialize_binding, try_borrow_index_key, try_borrow_scalar,
    BindingValue, BorrowedScalar, CanonicalNumber, DistinctKey, ExecCtx, ExecRow, IndexKeyRef,
    ParamListRef,
};
use crate::plan::{
    physical_output_columns, AggregateExpr, IndexKind, PathSegmentRef, PatternSpec, PhysicalPlan,
    PlanExpr, RemoveSpec, ReturnSpec, SetSpec, ShortestPathMode, ShowKind, SortSpec,
};
use crate::registry::{
    ArgRef, ProcedureContext, ProcedureMode, ProcedureRegistry, ReadOnlyStoreAdapter,
};
use crate::result::{EvalValue, ExecutionStats, QueryParams, QueryResult};
use graph_core::{
    AdjEntry, Direction, EdgeId, GraphError, GraphStore, NodeId, PropertyMap, PropertyValue, Result,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Instant;

/// Fast non-cryptographic multiplicative hasher (FxHash-style) for internal aggregation group
/// tables and `COUNT(DISTINCT)` ID sets where SipHash overhead dominates hot loops.
#[derive(Debug, Default)]
struct FastHasher {
    state: u64,
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.state
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.state;
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let word = u64::from_ne_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]);
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
        }
        for &b in chunks.remainder() {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.state = h;
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.state = (self.state.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }
}

type FastHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
type FastHashSet<T> = HashSet<T, BuildHasherDefault<FastHasher>>;

/// Default maximum hop depth for unbounded variable-length patterns (`*` or `*min..`).
pub const DEFAULT_MAX_UNBOUNDED_HOPS: usize = 32;

/// Safety cap on total reconstructed paths for `allShortestPaths(...)` to prevent
/// exponential blowup on pathological dense diamond graphs.
const MAX_ALL_SHORTEST_PATHS: usize = 10_000;

/// Runtime configuration parameters for the query executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionConfig {
    /// Safety bound on hop depth when a variable-length pattern has no explicit upper bound (`*`).
    pub max_unbounded_hops: usize,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            max_unbounded_hops: DEFAULT_MAX_UNBOUNDED_HOPS,
        }
    }
}

/// Physical query plan executor operating strictly through `graph_core::GraphStore`.
#[derive(Debug, Clone, Default)]
pub struct Executor {
    config: ExecutionConfig,
}

impl Executor {
    /// Creates an executor with default configuration.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an executor with explicit configuration.
    #[inline]
    pub const fn with_config(config: ExecutionConfig) -> Self {
        Self { config }
    }

    /// Returns the active execution configuration.
    #[inline]
    pub const fn config(&self) -> ExecutionConfig {
        self.config
    }

    /// Executes a compiled `PhysicalPlan` against `store` and returns the query result.
    pub fn execute<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
    ) -> Result<QueryResult> {
        let empty = QueryParams::new();
        self.execute_with_params(store, plan, &empty)
    }

    /// Executes a compiled `PhysicalPlan` against `store` using named query `params`.
    pub fn execute_with_params<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        self.execute_with_registry(store, plan, params, ProcedureRegistry::default_builtins())
    }

    /// Executes a compiled `PhysicalPlan` against `store` using `params` and a custom [`ProcedureRegistry`].
    pub fn execute_with_registry<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        params: &QueryParams,
        registry: &ProcedureRegistry,
    ) -> Result<QueryResult> {
        let mut ctx = ExecCtx::new(params, self.config, registry);

        // Streaming zero-intermediate-row fast paths for read-only projections & SkipLimit!
        match plan {
            PhysicalPlan::Project { input, items } if is_streamable(input) => {
                let columns = items.iter().map(|i| i.output_name.clone()).collect();
                let rows = self.stream_project_rows(store, input, items, 0, None, &mut ctx)?;
                return Ok(QueryResult {
                    columns,
                    rows,
                    stats: ExecutionStats::default(),
                    profile: None,
                });
            }
            PhysicalPlan::SkipLimit { input, skip, limit } => {
                if let PhysicalPlan::Project {
                    input: proj_in,
                    items,
                } = input.as_ref()
                {
                    if is_streamable(proj_in) {
                        let skip_n = match skip {
                            Some(expr) => eval_non_negative_usize(store, expr, "SKIP", &mut ctx)?,
                            None => 0,
                        };
                        let limit_n = match limit {
                            Some(expr) => {
                                Some(eval_non_negative_usize(store, expr, "LIMIT", &mut ctx)?)
                            }
                            None => None,
                        };
                        let columns = items.iter().map(|i| i.output_name.clone()).collect();
                        let rows = self.stream_project_rows(
                            store, proj_in, items, skip_n, limit_n, &mut ctx,
                        )?;
                        return Ok(QueryResult {
                            columns,
                            rows,
                            stats: ExecutionStats::default(),
                            profile: None,
                        });
                    }
                }
            }
            PhysicalPlan::CreateOp { input, patterns }
                if is_streamable(input)
                    && patterns.len() == 1
                    && patterns[0].path_var.is_none() =>
            {
                let pat = &patterns[0];
                if pat.segments.is_empty() && pat.start.variable.is_none() {
                    let mut batch = Vec::new();
                    let mut scratch = ExecRow::default();
                    let _ = self.visit_plan(
                        store,
                        input,
                        None,
                        &mut ctx,
                        &mut scratch,
                        &mut |row, ctx| {
                            let mut props = PropertyMap::new();
                            for (k, expr) in &pat.start.properties {
                                let val = eval_expr_scalar(store, row, expr, ctx)?;
                                if !val.is_null() {
                                    props.insert(k.clone(), val);
                                }
                            }
                            batch.push((pat.start.labels.clone(), props));
                            Ok(ControlFlow::Continue(()))
                        },
                    )?;
                    let mut stats = ExecutionStats::default();
                    if !batch.is_empty() {
                        let ids = store.create_nodes_batch(batch)?;
                        stats.nodes_created += ids.len();
                    }
                    return Ok(QueryResult {
                        columns: Vec::new(),
                        rows: Vec::new(),
                        stats,
                        profile: None,
                    });
                } else if pat.segments.len() == 1 {
                    let (rel, next_node) = &pat.segments[0];
                    if pat.start.labels.is_empty()
                        && pat.start.properties.is_empty()
                        && next_node.labels.is_empty()
                        && next_node.properties.is_empty()
                        && rel.direction != Direction::Both
                        && rel.variable.is_none()
                        && !matches!(input.as_ref(), PhysicalPlan::SingleRow)
                    {
                        if let (Some(sv), Some(ev), Some(rel_type)) = (
                            pat.start.variable.as_deref(),
                            next_node.variable.as_deref(),
                            rel.rel_types.first(),
                        ) {
                            let mut batch = Vec::new();
                            let mut scratch = ExecRow::default();
                            let mut fallback = false;
                            let _ = self.visit_plan(
                                store,
                                input,
                                None,
                                &mut ctx,
                                &mut scratch,
                                &mut |row, ctx| {
                                    if row.get(sv).is_none() || row.get(ev).is_none() {
                                        fallback = true;
                                        return Ok(ControlFlow::Break(()));
                                    }
                                    let start_id = resolve_bound_node_id(row, sv)?;
                                    let end_id = resolve_bound_node_id(row, ev)?;
                                    let (src, dst) = if rel.direction == Direction::Outgoing {
                                        (start_id, end_id)
                                    } else {
                                        (end_id, start_id)
                                    };
                                    let mut props = PropertyMap::new();
                                    for (k, expr) in &rel.properties {
                                        let val = eval_expr_scalar(store, row, expr, ctx)?;
                                        if !val.is_null() {
                                            props.insert(k.clone(), val);
                                        }
                                    }
                                    batch.push((src, dst, rel_type.clone(), props));
                                    Ok(ControlFlow::Continue(()))
                                },
                            )?;
                            if !fallback {
                                let mut stats = ExecutionStats::default();
                                if !batch.is_empty() {
                                    let ids = store.create_edges_batch(batch)?;
                                    stats.edges_created += ids.len();
                                }
                                return Ok(QueryResult {
                                    columns: Vec::new(),
                                    rows: Vec::new(),
                                    stats,
                                    profile: None,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        let mut stats = ExecutionStats::default();
        let auto_tx =
            store.is_wal_enabled() && !store.in_transaction() && plan_needs_implicit_tx(plan);
        if auto_tx {
            store.begin_transaction()?;
        }
        let rows = match self.eval_plan(store, plan, None, &mut ctx, &mut stats) {
            Ok(rows) => {
                if auto_tx {
                    store.commit_transaction()?;
                }
                rows
            }
            Err(err) => {
                if auto_tx {
                    let _ = store.rollback_transaction();
                }
                return Err(err);
            }
        };
        let columns = physical_output_columns(plan);

        if columns.is_empty() {
            return Ok(QueryResult {
                columns,
                rows: Vec::new(),
                stats,
                profile: None,
            });
        }

        let projected_rows = rows.into_iter().map(|r| r.projected).collect();
        Ok(QueryResult {
            columns,
            rows: projected_rows,
            stats,
            profile: None,
        })
    }

    /// Executes a compiled `PhysicalPlan` with per-operator profiling enabled.
    pub fn profile<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
    ) -> Result<QueryResult> {
        let empty = QueryParams::new();
        self.profile_with_params(store, plan, &empty)
    }

    /// Executes a compiled `PhysicalPlan` with query `params` and per-operator profiling enabled.
    pub fn profile_with_params<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        params: &QueryParams,
    ) -> Result<QueryResult> {
        self.profile_with_registry(store, plan, params, ProcedureRegistry::default_builtins())
    }

    /// Executes a compiled `PhysicalPlan` with `params`, custom `registry`, and per-operator profiling.
    pub fn profile_with_registry<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        params: &QueryParams,
        registry: &ProcedureRegistry,
    ) -> Result<QueryResult> {
        let mut ctx = ExecCtx::new(params, self.config, registry);
        let mut stats = ExecutionStats::default();
        let auto_tx =
            store.is_wal_enabled() && !store.in_transaction() && plan_needs_implicit_tx(plan);
        if auto_tx {
            store.begin_transaction()?;
        }
        let (rows, prof_tree) =
            match self.eval_plan_profiled(store, plan, None, &mut ctx, &mut stats) {
                Ok(res) => {
                    if auto_tx {
                        store.commit_transaction()?;
                    }
                    res
                }
                Err(err) => {
                    if auto_tx {
                        let _ = store.rollback_transaction();
                    }
                    return Err(err);
                }
            };
        let columns = physical_output_columns(plan);
        let profile_str = Some(prof_tree.format());

        if columns.is_empty() {
            return Ok(QueryResult {
                columns,
                rows: Vec::new(),
                stats,
                profile: profile_str,
            });
        }

        let projected_rows = rows.into_iter().map(|r| r.projected).collect();
        Ok(QueryResult {
            columns,
            rows: projected_rows,
            stats,
            profile: profile_str,
        })
    }

    /// Early-stopping read-only existence probe used by `EXISTS(<pattern>)` and `EXISTS { ... }`.
    pub(crate) fn probe_exists<S: GraphStore>(
        &self,
        store: &S,
        probe_plan: &PhysicalPlan,
        arg_row: &ExecRow,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<bool> {
        let mut found = false;
        if is_streamable(probe_plan) {
            let mut scratch = ExecRow::with_capacity(arg_row.bindings.len() + 4);
            let _ = self.visit_plan(
                store,
                probe_plan,
                Some(arg_row),
                ctx,
                &mut scratch,
                &mut |_, _| {
                    found = true;
                    Ok(ControlFlow::Break(()))
                },
            )?;
            return Ok(found);
        }
        let rows = self.eval_readonly_plan(store, probe_plan, Some(arg_row), ctx)?;
        Ok(!rows.is_empty())
    }

    /// Read-only row count helper used by `COUNT { ... }` subquery expressions.
    pub(crate) fn count_readonly_rows<S: GraphStore>(
        &self,
        store: &S,
        sub_plan: &PhysicalPlan,
        arg_row: &ExecRow,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<usize> {
        if is_streamable(sub_plan) {
            let mut count: usize = 0;
            let mut scratch = ExecRow::with_capacity(arg_row.bindings.len() + 4);
            let _ = self.visit_plan(
                store,
                sub_plan,
                Some(arg_row),
                ctx,
                &mut scratch,
                &mut |_, _| {
                    count += 1;
                    Ok(ControlFlow::Continue(()))
                },
            )?;
            return Ok(count);
        }
        let rows = self.eval_readonly_plan(store, sub_plan, Some(arg_row), ctx)?;
        Ok(rows.len())
    }

    /// Read-only single-column collector used by `COLLECT { ... }` subquery expressions.
    pub(crate) fn collect_readonly_single_column<S: GraphStore>(
        &self,
        store: &S,
        sub_plan: &PhysicalPlan,
        arg_row: &ExecRow,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<EvalValue>> {
        let rows = self.eval_readonly_plan(store, sub_plan, Some(arg_row), ctx)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(
                row.projected
                    .into_iter()
                    .next()
                    .unwrap_or_else(EvalValue::null),
            );
        }
        Ok(out)
    }

    /// Streams a pure read-only scan/filter/expand/unwind pipeline straight into projected output rows
    /// without allocating intermediate `ExecRow` vectors, stopping immediately once `limit` rows
    /// have been emitted.
    fn stream_project_rows<S: GraphStore>(
        &self,
        store: &S,
        input: &PhysicalPlan,
        items: &[ReturnSpec],
        skip: usize,
        limit: Option<usize>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<Vec<EvalValue>>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(limit.unwrap_or(16).min(1024));
        let mut seen: usize = 0;
        let mut scratch = ExecRow::with_capacity(6);

        let _ = self.visit_plan(store, input, None, ctx, &mut scratch, &mut |row, ctx| {
            if seen < skip {
                seen += 1;
                return Ok(ControlFlow::Continue(()));
            }
            let mut projected = Vec::with_capacity(items.len());
            for item in items {
                projected.push(eval_expr(store, row, &item.expr, ctx)?);
            }
            out.push(projected);
            if let Some(lim) = limit {
                if out.len() >= lim {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Continue(()))
        })?;

        Ok(out)
    }

    /// Push-based zero-row-clone streaming visitor over read-only scan/filter/expand/unwind pipelines.
    fn visit_plan<S: GraphStore>(
        &self,
        store: &S,
        plan: &PhysicalPlan,
        arg: Option<&ExecRow>,
        ctx: &mut ExecCtx<'_>,
        scratch: &mut ExecRow,
        emit: &mut dyn FnMut(&mut ExecRow, &mut ExecCtx<'_>) -> Result<ControlFlow<()>>,
    ) -> Result<ControlFlow<()>> {
        match plan {
            PhysicalPlan::SingleRow => {
                scratch.bindings.clear();
                scratch.used_edges.clear();
                emit(scratch, ctx)
            }

            PhysicalPlan::Argument => {
                scratch.bindings.clear();
                scratch.used_edges.clear();
                if let Some(a) = arg {
                    scratch.bindings.extend(a.bindings.iter().cloned());
                }
                emit(scratch, ctx)
            }

            PhysicalPlan::AllNodesScan { var, early_limit } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let saved_len = scratch.bindings.len();
                scratch
                    .bindings
                    .push((var.clone(), BindingValue::Node(NodeId::new(0))));
                let mut count: usize = 0;
                let mut err: Option<GraphError> = None;
                let mut broke = false;

                store.for_each_node_id(&mut |nid| {
                    scratch.bindings[saved_len].1 = BindingValue::Node(nid);
                    match emit(scratch, ctx) {
                        Ok(ControlFlow::Continue(())) => {
                            count += 1;
                            if early_limit.is_some_and(|lim| count >= lim) {
                                broke = true;
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        }
                        Ok(ControlFlow::Break(())) => {
                            broke = true;
                            ControlFlow::Break(())
                        }
                        Err(e) => {
                            err = Some(e);
                            ControlFlow::Break(())
                        }
                    }
                });

                scratch.bindings.truncate(saved_len);
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(if broke {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }

            PhysicalPlan::LabelScan {
                var,
                label,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let saved_len = scratch.bindings.len();
                scratch
                    .bindings
                    .push((var.clone(), BindingValue::Node(NodeId::new(0))));
                let mut count: usize = 0;
                let mut err: Option<GraphError> = None;
                let mut broke = false;

                store.for_each_node_with_label(label, &mut |nid| {
                    scratch.bindings[saved_len].1 = BindingValue::Node(nid);
                    match emit(scratch, ctx) {
                        Ok(ControlFlow::Continue(())) => {
                            count += 1;
                            if early_limit.is_some_and(|lim| count >= lim) {
                                broke = true;
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        }
                        Ok(ControlFlow::Break(())) => {
                            broke = true;
                            ControlFlow::Break(())
                        }
                        Err(e) => {
                            err = Some(e);
                            ControlFlow::Break(())
                        }
                    }
                });

                scratch.bindings.truncate(saved_len);
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(if broke {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }

            PhysicalPlan::MultiLabelScan {
                var,
                labels,
                early_limit,
            } => {
                if *early_limit == Some(0) || labels.is_empty() {
                    return Ok(ControlFlow::Break(()));
                }
                let saved_len = scratch.bindings.len();
                scratch
                    .bindings
                    .push((var.clone(), BindingValue::Node(NodeId::new(0))));
                let mut seen: FastHashSet<NodeId> = FastHashSet::default();
                let mut count: usize = 0;
                let mut err: Option<GraphError> = None;
                let mut broke = false;

                for label in labels {
                    if broke || err.is_some() {
                        break;
                    }
                    store.for_each_node_with_label(label, &mut |nid| {
                        if !seen.insert(nid) {
                            return ControlFlow::Continue(());
                        }
                        scratch.bindings[saved_len].1 = BindingValue::Node(nid);
                        match emit(scratch, ctx) {
                            Ok(ControlFlow::Continue(())) => {
                                count += 1;
                                if early_limit.is_some_and(|lim| count >= lim) {
                                    broke = true;
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                }
                            }
                            Ok(ControlFlow::Break(())) => {
                                broke = true;
                                ControlFlow::Break(())
                            }
                            Err(e) => {
                                err = Some(e);
                                ControlFlow::Break(())
                            }
                        }
                    });
                }

                scratch.bindings.truncate(saved_len);
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(if broke {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }

            PhysicalPlan::PropertyIndexSeek {
                var,
                label,
                property,
                value,
                value_param,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let Some(seek_val) = resolve_seek_value(value, value_param.as_deref(), ctx.params)?
                else {
                    return Ok(ControlFlow::Continue(()));
                };
                let saved_len = scratch.bindings.len();
                scratch
                    .bindings
                    .push((var.clone(), BindingValue::Node(NodeId::new(0))));
                let mut count: usize = 0;
                let mut err: Option<GraphError> = None;
                let mut broke = false;

                store.for_each_node_by_property(label, property, seek_val, &mut |nid| {
                    scratch.bindings[saved_len].1 = BindingValue::Node(nid);
                    match emit(scratch, ctx) {
                        Ok(ControlFlow::Continue(())) => {
                            count += 1;
                            if early_limit.is_some_and(|lim| count >= lim) {
                                broke = true;
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        }
                        Ok(ControlFlow::Break(())) => {
                            broke = true;
                            ControlFlow::Break(())
                        }
                        Err(e) => {
                            err = Some(e);
                            ControlFlow::Break(())
                        }
                    }
                });

                scratch.bindings.truncate(saved_len);
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(if broke {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }

            PhysicalPlan::MultiPropertyIndexSeek {
                var,
                labels,
                property,
                value,
                value_param,
                early_limit,
            } => {
                if *early_limit == Some(0) || labels.is_empty() {
                    return Ok(ControlFlow::Break(()));
                }
                let Some(seek_val) = resolve_seek_value(value, value_param.as_deref(), ctx.params)?
                else {
                    return Ok(ControlFlow::Continue(()));
                };
                let saved_len = scratch.bindings.len();
                scratch
                    .bindings
                    .push((var.clone(), BindingValue::Node(NodeId::new(0))));
                let mut seen: FastHashSet<NodeId> = FastHashSet::default();
                let mut count: usize = 0;
                let mut err: Option<GraphError> = None;
                let mut broke = false;

                for label in labels {
                    if broke || err.is_some() {
                        break;
                    }
                    store.for_each_node_by_property(label, property, seek_val, &mut |nid| {
                        if !seen.insert(nid) {
                            return ControlFlow::Continue(());
                        }
                        scratch.bindings[saved_len].1 = BindingValue::Node(nid);
                        match emit(scratch, ctx) {
                            Ok(ControlFlow::Continue(())) => {
                                count += 1;
                                if early_limit.is_some_and(|lim| count >= lim) {
                                    broke = true;
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                }
                            }
                            Ok(ControlFlow::Break(())) => {
                                broke = true;
                                ControlFlow::Break(())
                            }
                            Err(e) => {
                                err = Some(e);
                                ControlFlow::Break(())
                            }
                        }
                    });
                }

                scratch.bindings.truncate(saved_len);
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(if broke {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }

            PhysicalPlan::PropertyIndexJoin {
                input,
                var,
                label,
                property,
                value_expr,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let mut count: usize = 0;
                let mut reused_var = Some(var.clone());

                self.visit_plan(store, input, arg, ctx, scratch, &mut |row, ctx| {
                    let mut owned_prop: Option<PropertyValue> = None;
                    let borrowed_ref: &PropertyValue = match try_borrow_index_key(
                        store,
                        row,
                        value_expr,
                        ctx.params,
                        &ctx.param_lists,
                    )? {
                        Some(IndexKeyRef::Skip) => return Ok(ControlFlow::Continue(())),
                        Some(IndexKeyRef::Ref(pv)) => pv,
                        Some(IndexKeyRef::Owned(pv)) => owned_prop.insert(pv),
                        None => match eval_to_index_key(store, row, value_expr, ctx)? {
                            Some(pv) => owned_prop.insert(pv),
                            None => return Ok(ControlFlow::Continue(())),
                        },
                    };

                    let saved_len = row.bindings.len();
                    let name = reused_var.take().unwrap_or_else(|| var.clone());
                    row.bindings
                        .push((name, BindingValue::Node(NodeId::new(0))));

                    let mut err: Option<GraphError> = None;
                    let mut stop = false;

                    store.for_each_node_by_property(label, property, borrowed_ref, &mut |nid| {
                        row.bindings[saved_len].1 = BindingValue::Node(nid);
                        match emit(row, ctx) {
                            Ok(cf) => {
                                count += 1;
                                if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                    stop = true;
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                }
                            }
                            Err(e) => {
                                err = Some(e);
                                ControlFlow::Break(())
                            }
                        }
                    });

                    if let Some((name, _)) = row.bindings.pop() {
                        if reused_var.is_none() {
                            reused_var = Some(name);
                        }
                    }
                    row.bindings.truncate(saved_len);

                    if let Some(e) = err {
                        return Err(e);
                    }
                    Ok(if stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                })
            }

            PhysicalPlan::PropertyRangeSeek {
                var,
                label,
                property,
                lower,
                upper,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let saved_len = scratch.bindings.len();
                scratch
                    .bindings
                    .push((var.clone(), BindingValue::Node(NodeId::new(0))));
                let mut count: usize = 0;
                let mut err: Option<GraphError> = None;
                let mut broke = false;

                store.for_each_node_by_property_range(
                    label,
                    property,
                    lower.as_std_bound(),
                    upper.as_std_bound(),
                    &mut |nid| {
                        scratch.bindings[saved_len].1 = BindingValue::Node(nid);
                        match emit(scratch, ctx) {
                            Ok(ControlFlow::Continue(())) => {
                                count += 1;
                                if early_limit.is_some_and(|lim| count >= lim) {
                                    broke = true;
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                }
                            }
                            Ok(ControlFlow::Break(())) => {
                                broke = true;
                                ControlFlow::Break(())
                            }
                            Err(e) => {
                                err = Some(e);
                                ControlFlow::Break(())
                            }
                        }
                    },
                );

                scratch.bindings.truncate(saved_len);
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(if broke {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            }

            PhysicalPlan::Filter {
                input,
                predicate,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let mut count: usize = 0;
                self.visit_plan(store, input, arg, ctx, scratch, &mut |row, ctx| {
                    if eval_predicate(store, row, predicate, ctx)? {
                        let cf = emit(row, ctx)?;
                        count += 1;
                        if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                    Ok(ControlFlow::Continue(()))
                })
            }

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
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let single_rel_type = if rel_types.len() == 1 {
                    Some(rel_types[0].as_str())
                } else {
                    None
                };
                let mut count: usize = 0;
                // Hoist binding name strings out of the outer loop so we perform ZERO String
                // heap clones across all scanned outer rows!
                let mut reused_to_name = if !*target_bound {
                    Some(to_var.clone())
                } else {
                    None
                };
                let mut reused_edge_name = edge_var.clone();

                self.visit_plan(store, input, arg, ctx, scratch, &mut |row, ctx| {
                    let Some(from_id) = resolve_node_var(row, from_var, "expand")? else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    let expected_target = if *target_bound {
                        match resolve_node_var(row, to_var, "expand target")? {
                            Some(nid) => Some(nid),
                            None => return Ok(ControlFlow::Continue(())),
                        }
                    } else {
                        None
                    };

                    // Check if edge_var is already bound (rare cross-MATCH case).
                    let expected_edge = match edge_var.as_deref() {
                        Some(ev) => match row.get(ev) {
                            Some(BindingValue::Edge(eid)) => Some(*eid),
                            Some(BindingValue::Eval(EvalValue::Edge(e))) => Some(e.id),
                            Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => {
                                return Ok(ControlFlow::Continue(()));
                            }
                            _ => None,
                        },
                        None => None,
                    };

                    let saved_len = row.bindings.len();
                    let saved_used_len = row.used_edges.len();

                    let to_slot = if !*target_bound {
                        let idx = row.bindings.len();
                        let name = reused_to_name.take().unwrap_or_else(|| to_var.clone());
                        row.bindings
                            .push((name, BindingValue::Node(NodeId::new(0))));
                        Some(idx)
                    } else {
                        None
                    };
                    let edge_slot = if expected_edge.is_none() {
                        if let Some(ev) = edge_var {
                            let idx = row.bindings.len();
                            let name = reused_edge_name.take().unwrap_or_else(|| ev.clone());
                            row.bindings
                                .push((name, BindingValue::Edge(EdgeId::new(0))));
                            Some(idx)
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    let mut err: Option<GraphError> = None;
                    let mut stop = false;

                    store.for_each_neighbor(from_id, *direction, single_rel_type, &mut |entry| {
                        if row.used_edges.contains(entry.edge_id) {
                            return ControlFlow::Continue(());
                        }
                        if let Some(exp_edge) = expected_edge {
                            if entry.edge_id != exp_edge {
                                return ControlFlow::Continue(());
                            }
                        }
                        if let Some(expected) = expected_target {
                            if entry.neighbor_id != expected {
                                return ControlFlow::Continue(());
                            }
                        }
                        if rel_types.len() > 1 {
                            let Some(edge) = store.get_edge(entry.edge_id) else {
                                return ControlFlow::Continue(());
                            };
                            if !rel_types.iter().any(|rt| rt == &edge.rel_type) {
                                return ControlFlow::Continue(());
                            }
                        }
                        if !to_labels.is_empty()
                            && !node_has_all_labels(store, entry.neighbor_id, to_labels)
                        {
                            return ControlFlow::Continue(());
                        }
                        if !edge_properties.is_empty() {
                            match edge_matches_properties(
                                store,
                                row,
                                entry.edge_id,
                                edge_properties,
                                ctx,
                            ) {
                                Ok(true) => {}
                                Ok(false) => return ControlFlow::Continue(()),
                                Err(e) => {
                                    err = Some(e);
                                    return ControlFlow::Break(());
                                }
                            }
                        }

                        if let Some(idx) = to_slot {
                            row.bindings[idx].1 = BindingValue::Node(entry.neighbor_id);
                        }
                        if let Some(idx) = edge_slot {
                            row.bindings[idx].1 = BindingValue::Edge(entry.edge_id);
                        }
                        row.used_edges.push(entry.edge_id);

                        if let Some(pf) = post_filter {
                            match eval_predicate(store, row, pf, ctx) {
                                Ok(true) => {}
                                Ok(false) => {
                                    row.used_edges.truncate(saved_used_len);
                                    return ControlFlow::Continue(());
                                }
                                Err(e) => {
                                    row.used_edges.truncate(saved_used_len);
                                    err = Some(e);
                                    return ControlFlow::Break(());
                                }
                            }
                        }

                        match emit(row, ctx) {
                            Ok(cf) => {
                                row.used_edges.truncate(saved_used_len);
                                count += 1;
                                if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                    stop = true;
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                }
                            }
                            Err(e) => {
                                row.used_edges.truncate(saved_used_len);
                                err = Some(e);
                                ControlFlow::Break(())
                            }
                        }
                    });

                    // Recycle pushed binding name strings back into hoisted slots (reverse push order).
                    if edge_slot.is_some() {
                        if let Some((name, _)) = row.bindings.pop() {
                            reused_edge_name = Some(name);
                        }
                    }
                    if to_slot.is_some() {
                        if let Some((name, _)) = row.bindings.pop() {
                            reused_to_name = Some(name);
                        }
                    }
                    row.bindings.truncate(saved_len);
                    row.used_edges.truncate(saved_used_len);

                    if let Some(e) = err {
                        return Err(e);
                    }
                    Ok(if stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                })
            }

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
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let effective_max = max_hops.unwrap_or(self.config.max_unbounded_hops);
                if *min_hops > effective_max {
                    return Ok(ControlFlow::Continue(()));
                }
                let single_rel_type = if rel_types.len() == 1 {
                    Some(rel_types[0].as_str())
                } else {
                    None
                };
                let mut count: usize = 0;

                self.visit_plan(store, input, arg, ctx, scratch, &mut |row, ctx| {
                    let Some(from_id) = resolve_node_var(row, from_var, "variable-length expand")?
                    else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    let expected_target = if *target_bound {
                        match resolve_node_var(row, to_var, "variable-length expand target")? {
                            Some(nid) => Some(nid),
                            None => return Ok(ControlFlow::Continue(())),
                        }
                    } else {
                        None
                    };

                    let saved_len = row.bindings.len();
                    let saved_used_len = row.used_edges.len();

                    let to_slot = if !*target_bound {
                        let idx = row.bindings.len();
                        row.bindings
                            .push((to_var.clone(), BindingValue::Node(NodeId::new(0))));
                        Some(idx)
                    } else {
                        None
                    };
                    let edge_slot = if let Some(ev) = edge_list_var {
                        let idx = row.bindings.len();
                        row.bindings
                            .push((ev.clone(), BindingValue::EdgeList(Vec::new())));
                        Some(idx)
                    } else {
                        None
                    };

                    let mut stop = false;

                    // Zero-hop match when min_hops == 0.
                    if *min_hops == 0 {
                        let target_ok = expected_target.map_or(true, |exp| exp == from_id);
                        if target_ok
                            && (to_labels.is_empty()
                                || node_has_all_labels(store, from_id, to_labels))
                        {
                            if let Some(idx) = to_slot {
                                row.bindings[idx].1 = BindingValue::Node(from_id);
                            }
                            if let Some(idx) = edge_slot {
                                row.bindings[idx].1 = BindingValue::EdgeList(Vec::new());
                            }
                            let pass = match post_filter {
                                Some(pf) => eval_expr(store, row, pf, ctx)?.as_bool() == Some(true),
                                None => true,
                            };
                            if pass {
                                let cf = emit(row, ctx)?;
                                count += 1;
                                if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                    stop = true;
                                }
                            }
                        }
                    }

                    if !stop && effective_max > 0 {
                        let initial_neighbors = collect_filtered_neighbors(
                            store,
                            row,
                            from_id,
                            *direction,
                            single_rel_type,
                            rel_types,
                            edge_properties,
                            ctx,
                        )?;
                        let mut stack: Vec<VarExpandFrame> = vec![VarExpandFrame {
                            neighbors: initial_neighbors,
                            next_idx: 0,
                        }];
                        let mut path_edges: Vec<EdgeId> = Vec::with_capacity(effective_max.min(64));

                        while let Some(top) = stack.last_mut() {
                            if top.next_idx >= top.neighbors.len() {
                                stack.pop();
                                if !stack.is_empty() {
                                    path_edges.pop();
                                }
                                continue;
                            }

                            let entry = top.neighbors[top.next_idx];
                            top.next_idx += 1;

                            if row.used_edges.contains(entry.edge_id)
                                || path_edges.contains(&entry.edge_id)
                            {
                                continue;
                            }

                            path_edges.push(entry.edge_id);
                            let depth = path_edges.len();

                            if depth >= *min_hops {
                                let target_ok =
                                    expected_target.map_or(true, |exp| exp == entry.neighbor_id);
                                if target_ok
                                    && (to_labels.is_empty()
                                        || node_has_all_labels(store, entry.neighbor_id, to_labels))
                                {
                                    if let Some(idx) = to_slot {
                                        row.bindings[idx].1 = BindingValue::Node(entry.neighbor_id);
                                    }
                                    if let Some(idx) = edge_slot {
                                        row.bindings[idx].1 =
                                            BindingValue::EdgeList(path_edges.clone());
                                    }
                                    row.used_edges.extend_from_slice(&path_edges);
                                    let pass = match post_filter {
                                        Some(pf) => match eval_expr(store, row, pf, ctx) {
                                            Ok(v) => v.as_bool() == Some(true),
                                            Err(e) => {
                                                row.bindings.truncate(saved_len);
                                                row.used_edges.truncate(saved_used_len);
                                                return Err(e);
                                            }
                                        },
                                        None => true,
                                    };
                                    if pass {
                                        let cf = match emit(row, ctx) {
                                            Ok(c) => c,
                                            Err(e) => {
                                                row.bindings.truncate(saved_len);
                                                row.used_edges.truncate(saved_used_len);
                                                return Err(e);
                                            }
                                        };
                                        count += 1;
                                        if cf.is_break()
                                            || early_limit.is_some_and(|lim| count >= lim)
                                        {
                                            row.used_edges.truncate(saved_used_len);
                                            stop = true;
                                            break;
                                        }
                                    }
                                    row.used_edges.truncate(saved_used_len);
                                }
                            }

                            if depth < effective_max {
                                let child_neighbors = collect_filtered_neighbors(
                                    store,
                                    row,
                                    entry.neighbor_id,
                                    *direction,
                                    single_rel_type,
                                    rel_types,
                                    edge_properties,
                                    ctx,
                                )?;
                                stack.push(VarExpandFrame {
                                    neighbors: child_neighbors,
                                    next_idx: 0,
                                });
                            } else {
                                path_edges.pop();
                            }
                        }
                    }

                    row.bindings.truncate(saved_len);
                    row.used_edges.truncate(saved_used_len);

                    Ok(if stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                })
            }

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
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let effective_max = max_hops.unwrap_or(self.config.max_unbounded_hops);
                if *min_hops > effective_max {
                    return Ok(ControlFlow::Continue(()));
                }
                let mut count: usize = 0;

                self.visit_plan(store, input, arg, ctx, scratch, &mut |row, ctx| {
                    let Some(from_id) = resolve_node_var(row, from_var, "shortestPath start")?
                    else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    let Some(to_id) = resolve_node_var(row, to_var, "shortestPath target")? else {
                        return Ok(ControlFlow::Continue(()));
                    };

                    let paths = match mode {
                        ShortestPathMode::Single => match bfs_shortest_path(
                            store,
                            row,
                            from_id,
                            to_id,
                            *direction,
                            rel_types,
                            *min_hops,
                            effective_max,
                            edge_properties,
                            ctx,
                        )? {
                            Some(p) => vec![p],
                            None => return Ok(ControlFlow::Continue(())),
                        },
                        ShortestPathMode::All => {
                            let path_cap = if post_filter.is_none() {
                                early_limit
                                    .map(|lim| {
                                        lim.saturating_sub(count).min(MAX_ALL_SHORTEST_PATHS)
                                    })
                                    .unwrap_or(MAX_ALL_SHORTEST_PATHS)
                            } else {
                                MAX_ALL_SHORTEST_PATHS
                            };
                            bfs_all_shortest_paths(
                                store,
                                row,
                                from_id,
                                to_id,
                                *direction,
                                rel_types,
                                *min_hops,
                                effective_max,
                                edge_properties,
                                path_cap,
                                ctx,
                            )?
                        }
                    };

                    let saved_len = row.bindings.len();
                    let saved_used_len = row.used_edges.len();
                    let mut stop = false;

                    for (nodes, edges) in paths {
                        if let Some(ev) = edge_list_var {
                            row.bindings
                                .push((ev.clone(), BindingValue::EdgeList(edges.clone())));
                        }
                        if let Some(pv) = path_var {
                            row.bindings.push((
                                pv.clone(),
                                BindingValue::Path {
                                    nodes,
                                    edges: edges.clone(),
                                },
                            ));
                        }
                        row.used_edges.extend_from_slice(&edges);

                        let pass = match post_filter {
                            Some(pf) => match eval_expr(store, row, pf, ctx) {
                                Ok(v) => v.as_bool() == Some(true),
                                Err(e) => {
                                    row.bindings.truncate(saved_len);
                                    row.used_edges.truncate(saved_used_len);
                                    return Err(e);
                                }
                            },
                            None => true,
                        };
                        if pass {
                            let cf = match emit(row, ctx) {
                                Ok(c) => c,
                                Err(e) => {
                                    row.bindings.truncate(saved_len);
                                    row.used_edges.truncate(saved_used_len);
                                    return Err(e);
                                }
                            };
                            count += 1;
                            if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                stop = true;
                            }
                        }

                        row.bindings.truncate(saved_len);
                        row.used_edges.truncate(saved_used_len);
                        if stop {
                            break;
                        }
                    }

                    Ok(if stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                })
            }

            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => self.visit_plan(store, input, arg, ctx, scratch, &mut |row, ctx| {
                let path = build_path_binding(store, row, path_var, start_var, segments)?;
                let saved_len = row.bindings.len();
                row.bindings.push((path_var.clone(), path));
                let cf = emit(row, ctx)?;
                row.bindings.truncate(saved_len);
                Ok(cf)
            }),

            PhysicalPlan::Unwind {
                input,
                expr,
                alias,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let mut count: usize = 0;

                self.visit_plan(store, input, arg, ctx, scratch, &mut |row, ctx| {
                    let saved_len = row.bindings.len();

                    // Zero-allocation lazy fast path for `UNWIND range(start, end [, step]) AS alias`.
                    if let Some(range_opt) = try_eval_lazy_range(store, row, expr, ctx)? {
                        let Some((start, end, step)) = range_opt else {
                            return Ok(ControlFlow::Continue(()));
                        };
                        row.bindings
                            .push((alias.clone(), BindingValue::Eval(EvalValue::null())));
                        let mut cur = start;
                        let mut stop = false;
                        if step > 0 {
                            while cur <= end {
                                row.bindings[saved_len].1 =
                                    BindingValue::Eval(EvalValue::from(cur));
                                let cf = match emit(row, ctx) {
                                    Ok(c) => c,
                                    Err(e) => {
                                        row.bindings.truncate(saved_len);
                                        return Err(e);
                                    }
                                };
                                count += 1;
                                if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                    stop = true;
                                    break;
                                }
                                match cur.checked_add(step) {
                                    Some(next) => cur = next,
                                    None => break,
                                }
                            }
                        } else {
                            while cur >= end {
                                row.bindings[saved_len].1 =
                                    BindingValue::Eval(EvalValue::from(cur));
                                let cf = match emit(row, ctx) {
                                    Ok(c) => c,
                                    Err(e) => {
                                        row.bindings.truncate(saved_len);
                                        return Err(e);
                                    }
                                };
                                count += 1;
                                if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                    stop = true;
                                    break;
                                }
                                match cur.checked_add(step) {
                                    Some(next) => cur = next,
                                    None => break,
                                }
                            }
                        }
                        row.bindings.truncate(saved_len);
                        return Ok(if stop {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        });
                    }

                    if let PlanExpr::Parameter(param_name) = expr {
                        let ev = ctx.params.get(param_name).ok_or_else(|| {
                            GraphError::Execution(format!("missing query parameter: ${param_name}"))
                        })?;
                        match ev {
                            EvalValue::Scalar(PropertyValue::Null) => {
                                return Ok(ControlFlow::Continue(()));
                            }
                            EvalValue::Scalar(PropertyValue::List(items)) => {
                                if items.is_empty() {
                                    return Ok(ControlFlow::Continue(()));
                                }
                                let items_slice = items.as_slice();
                                let list_id = if let Some(pos) = ctx
                                    .param_lists
                                    .iter()
                                    .position(|lr| lr.ptr_eq_prop(items_slice))
                                {
                                    pos as u32
                                } else {
                                    let id = ctx.param_lists.len() as u32;
                                    ctx.param_lists.push(ParamListRef::Prop(items_slice));
                                    id
                                };
                                row.bindings
                                    .push((alias.clone(), BindingValue::ParamElem(list_id, 0)));
                                let mut stop = false;
                                for idx in 0..items_slice.len() {
                                    row.bindings[saved_len].1 =
                                        BindingValue::ParamElem(list_id, idx as u32);
                                    let cf = match emit(row, ctx) {
                                        Ok(c) => c,
                                        Err(e) => {
                                            row.bindings.truncate(saved_len);
                                            return Err(e);
                                        }
                                    };
                                    count += 1;
                                    if cf.is_break() || early_limit.is_some_and(|lim| count >= lim)
                                    {
                                        stop = true;
                                        break;
                                    }
                                }
                                row.bindings.truncate(saved_len);
                                return Ok(if stop {
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                });
                            }
                            EvalValue::List(items) => {
                                if items.is_empty() {
                                    return Ok(ControlFlow::Continue(()));
                                }
                                let items_slice = items.as_slice();
                                let list_id = if let Some(pos) = ctx
                                    .param_lists
                                    .iter()
                                    .position(|lr| lr.ptr_eq_eval(items_slice))
                                {
                                    pos as u32
                                } else {
                                    let id = ctx.param_lists.len() as u32;
                                    ctx.param_lists.push(ParamListRef::Eval(items_slice));
                                    id
                                };
                                row.bindings
                                    .push((alias.clone(), BindingValue::ParamElem(list_id, 0)));
                                let mut stop = false;
                                for idx in 0..items_slice.len() {
                                    row.bindings[saved_len].1 =
                                        BindingValue::ParamElem(list_id, idx as u32);
                                    let cf = match emit(row, ctx) {
                                        Ok(c) => c,
                                        Err(e) => {
                                            row.bindings.truncate(saved_len);
                                            return Err(e);
                                        }
                                    };
                                    count += 1;
                                    if cf.is_break() || early_limit.is_some_and(|lim| count >= lim)
                                    {
                                        stop = true;
                                        break;
                                    }
                                }
                                row.bindings.truncate(saved_len);
                                return Ok(if stop {
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                });
                            }
                            other => {
                                row.bindings
                                    .push((alias.clone(), BindingValue::from_eval(other.clone())));
                                let cf = match emit(row, ctx) {
                                    Ok(c) => c,
                                    Err(e) => {
                                        row.bindings.truncate(saved_len);
                                        return Err(e);
                                    }
                                };
                                row.bindings.truncate(saved_len);
                                return Ok(
                                    if cf.is_break()
                                        || early_limit.is_some_and(|lim| count + 1 >= lim)
                                    {
                                        ControlFlow::Break(())
                                    } else {
                                        ControlFlow::Continue(())
                                    },
                                );
                            }
                        }
                    }

                    let val = eval_expr(store, row, expr, ctx)?;
                    if val.is_null() {
                        return Ok(ControlFlow::Continue(()));
                    }
                    row.bindings
                        .push((alias.clone(), BindingValue::Eval(EvalValue::null())));
                    let mut stop = false;
                    match val {
                        EvalValue::Scalar(PropertyValue::List(items)) => {
                            for elem in items {
                                row.bindings[saved_len].1 =
                                    BindingValue::Eval(EvalValue::Scalar(elem));
                                let cf = match emit(row, ctx) {
                                    Ok(c) => c,
                                    Err(e) => {
                                        row.bindings.truncate(saved_len);
                                        return Err(e);
                                    }
                                };
                                count += 1;
                                if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                    stop = true;
                                    break;
                                }
                            }
                        }
                        EvalValue::List(items) => {
                            for elem in items {
                                row.bindings[saved_len].1 = BindingValue::from_eval(elem);
                                let cf = match emit(row, ctx) {
                                    Ok(c) => c,
                                    Err(e) => {
                                        row.bindings.truncate(saved_len);
                                        return Err(e);
                                    }
                                };
                                count += 1;
                                if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                    stop = true;
                                    break;
                                }
                            }
                        }
                        other => {
                            row.bindings[saved_len].1 = BindingValue::from_eval(other);
                            let cf = match emit(row, ctx) {
                                Ok(c) => c,
                                Err(e) => {
                                    row.bindings.truncate(saved_len);
                                    return Err(e);
                                }
                            };
                            count += 1;
                            if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                                stop = true;
                            }
                        }
                    }
                    row.bindings.truncate(saved_len);
                    Ok(if stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                })
            }

            _ => Err(GraphError::Execution(
                "internal error: non-streamable operator passed to visit_plan".to_owned(),
            )),
        }
    }

    fn materialize_streamable<S: GraphStore>(
        &self,
        store: &S,
        plan: &PhysicalPlan,
        arg: Option<&ExecRow>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::new();
        let mut scratch = ExecRow::with_capacity(6);
        let _ = self.visit_plan(store, plan, arg, ctx, &mut scratch, &mut |row, _| {
            out.push(row.clone());
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(out)
    }

    fn eval_readonly_plan<S: GraphStore>(
        &self,
        store: &S,
        plan: &PhysicalPlan,
        arg: Option<&ExecRow>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        if is_streamable(plan) {
            return self.materialize_streamable(store, plan, arg, ctx);
        }
        match plan {
            PhysicalPlan::CartesianProduct { left, right } => {
                let left_rows = self.eval_readonly_plan(store, left, arg, ctx)?;
                if left_rows.is_empty() {
                    return Ok(Vec::new());
                }
                let right_rows = self.eval_readonly_plan(store, right, arg, ctx)?;
                if right_rows.is_empty() {
                    return Ok(Vec::new());
                }
                Ok(join_cartesian(left_rows, right_rows))
            }
            PhysicalPlan::Filter {
                input,
                predicate,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(Vec::new());
                }
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    if eval_expr(store, &row, predicate, ctx)?.as_bool() == Some(true) {
                        out.push(row);
                        if early_limit.is_some_and(|lim| out.len() >= lim) {
                            break;
                        }
                    }
                }
                Ok(out)
            }
            PhysicalPlan::PropertyIndexJoin {
                input,
                var,
                label,
                property,
                value_expr,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(Vec::new());
                }
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                exec_property_index_join(
                    store,
                    input_rows,
                    PropertyIndexJoinSpec {
                        var,
                        label,
                        property,
                        value_expr,
                        early_limit: *early_limit,
                    },
                    ctx,
                )
            }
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
            } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_var.as_deref(),
                    *direction,
                    rel_types,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )
            }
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
            } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_var_length_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )
            }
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
            } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_shortest_path(
                    store,
                    input_rows,
                    *mode,
                    from_var,
                    to_var,
                    path_var.as_deref(),
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )
            }
            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_bind_path(store, input_rows, path_var, start_var, segments)
            }
            PhysicalPlan::Unwind {
                input,
                expr,
                alias,
                early_limit,
            } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                exec_unwind(store, input_rows, expr, alias, *early_limit, ctx)
            }
            PhysicalPlan::OptionalMatch {
                input,
                inner,
                new_vars,
            } => {
                let outer_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                let mut out = Vec::with_capacity(outer_rows.len());
                for row in outer_rows {
                    let matched = self.eval_readonly_plan(store, inner, Some(&row), ctx)?;
                    if matched.is_empty() {
                        let mut padded = row;
                        for v in new_vars {
                            padded.set(v, BindingValue::Eval(EvalValue::null()));
                        }
                        out.push(padded);
                    } else {
                        out.extend(matched);
                    }
                }
                Ok(out)
            }
            PhysicalPlan::WithProject {
                input,
                items,
                keep_input_bindings,
            } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_with_project(store, input_rows, items, *keep_input_bindings, ctx)
            }
            PhysicalPlan::ResetScope { input, keep_vars } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let mut scoped = ExecRow::with_capacity(keep_vars.len());
                    for v in keep_vars {
                        if let Some(b) = row.get(v) {
                            scoped.set(v, b.clone());
                        }
                    }
                    out.push(scoped);
                }
                Ok(out)
            }
            PhysicalPlan::CallSubquery {
                input,
                subquery,
                output_columns,
                correlated,
            } => {
                if plan_has_mutations(subquery) {
                    return Err(GraphError::Execution(
                        "updating clauses are not allowed inside read-only subplans".to_owned(),
                    ));
                }
                let outer_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                if outer_rows.is_empty() {
                    return Ok(Vec::new());
                }
                if !*correlated {
                    let sub_rows = self.eval_readonly_plan(store, subquery, None, ctx)?;
                    if output_columns.is_empty() {
                        return Ok(outer_rows);
                    }
                    let mut out =
                        Vec::with_capacity(outer_rows.len().saturating_mul(sub_rows.len()));
                    for outer_row in &outer_rows {
                        for sub_row in &sub_rows {
                            let mut merged = outer_row.clone();
                            for (col, val) in output_columns.iter().zip(&sub_row.projected) {
                                merged.set(col, BindingValue::from_eval(val.clone()));
                            }
                            out.push(merged);
                        }
                    }
                    return Ok(out);
                }
                let mut out = Vec::with_capacity(outer_rows.len());
                for outer_row in outer_rows {
                    let sub_rows =
                        self.eval_readonly_plan(store, subquery, Some(&outer_row), ctx)?;
                    if output_columns.is_empty() {
                        out.push(outer_row);
                    } else {
                        for sub_row in sub_rows {
                            let mut merged = outer_row.clone();
                            for (col, val) in output_columns.iter().zip(sub_row.projected) {
                                merged.set(col, BindingValue::from_eval(val));
                            }
                            out.push(merged);
                        }
                    }
                }
                Ok(out)
            }
            PhysicalPlan::CallProcedure {
                input,
                name,
                args,
                yield_columns,
                where_clause,
                project_output,
                mode,
                ..
            } => {
                if *mode == ProcedureMode::Write {
                    return Err(GraphError::Execution(format!(
                        "write procedure `{name}` is not allowed inside a read-only subplan"
                    )));
                }
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                let mut ro_store = ReadOnlyStoreAdapter(store);
                let mut dummy_stats = ExecutionStats::default();
                self.exec_call_procedure(
                    &mut ro_store,
                    input_rows,
                    name,
                    args,
                    yield_columns,
                    where_clause.as_ref(),
                    *project_output,
                    ctx,
                    &mut dummy_stats,
                )
            }
            PhysicalPlan::ShowOp(kind) => Ok(exec_show(store, *kind)),
            PhysicalPlan::ShowTransactionsOp {
                ids,
                yield_columns,
                where_clause,
            } => self.exec_show_transactions(store, ids, yield_columns, where_clause.as_ref(), ctx),
            PhysicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                if is_streamable(input) {
                    return self
                        .exec_aggregate_streaming(store, input, arg, group_by, aggregates, ctx);
                }
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_aggregate(store, input_rows, group_by, aggregates, ctx)
            }
            PhysicalPlan::Project { input, items } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_project(store, input_rows, items, ctx)
            }
            PhysicalPlan::Distinct { input } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                let mut seen: HashSet<Vec<DistinctKey>> = HashSet::with_capacity(input_rows.len());
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let key: Vec<DistinctKey> =
                        row.projected.iter().map(DistinctKey::from_eval).collect();
                    if seen.insert(key) {
                        out.push(row);
                    }
                }
                Ok(out)
            }
            PhysicalPlan::Sort { input, items } => {
                let input_rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                self.exec_sort(store, input_rows, items, ctx)
            }
            PhysicalPlan::SkipLimit { input, skip, limit } => {
                let skip_n = match skip {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "SKIP", ctx)?),
                    None => None,
                };
                let limit_n = match limit {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "LIMIT", ctx)?),
                    None => None,
                };
                let mut rows = self.eval_readonly_plan(store, input, arg, ctx)?;
                if let Some(s) = skip_n {
                    if s >= rows.len() {
                        rows.clear();
                    } else if s > 0 {
                        rows.drain(..s);
                    }
                }
                if let Some(l) = limit_n {
                    rows.truncate(l);
                }
                Ok(rows)
            }
            PhysicalPlan::Union { left, right, all } => {
                let left_cols = physical_output_columns(left);
                let right_cols = physical_output_columns(right);
                if left_cols != right_cols {
                    return Err(GraphError::Execution(format!(
                        "all sub queries in a UNION must have the same return columns (left={left_cols:?}, right={right_cols:?})"
                    )));
                }
                let mut left_rows = self.eval_readonly_plan(store, left, arg, ctx)?;
                let right_rows = self.eval_readonly_plan(store, right, arg, ctx)?;
                left_rows.extend(right_rows);
                if *all {
                    return Ok(left_rows);
                }
                let mut seen: HashSet<Vec<DistinctKey>> = HashSet::with_capacity(left_rows.len());
                let mut deduped = Vec::with_capacity(left_rows.len());
                for row in left_rows {
                    let key: Vec<DistinctKey> =
                        row.projected.iter().map(DistinctKey::from_eval).collect();
                    if seen.insert(key) {
                        deduped.push(row);
                    }
                }
                Ok(deduped)
            }
            _ => Err(GraphError::Execution(
                "unsupported operator inside read-only subplan".to_owned(),
            )),
        }
    }

    fn eval_plan<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        arg: Option<&ExecRow>,
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        if matches!(plan, PhysicalPlan::SingleRow) {
            return Ok(vec![ExecRow::default()]);
        }
        if is_streamable(plan) {
            return self.materialize_streamable(store, plan, arg, ctx);
        }

        match plan {
            PhysicalPlan::Filter {
                input,
                predicate,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(Vec::new());
                }
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let val = eval_expr(store, &row, predicate, ctx)?;
                    if val.as_bool() == Some(true) {
                        out.push(row);
                        if early_limit.is_some_and(|lim| out.len() >= lim) {
                            break;
                        }
                    }
                }
                Ok(out)
            }

            PhysicalPlan::PropertyIndexJoin {
                input,
                var,
                label,
                property,
                value_expr,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(Vec::new());
                }
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                exec_property_index_join(
                    store,
                    input_rows,
                    PropertyIndexJoinSpec {
                        var,
                        label,
                        property,
                        value_expr,
                        early_limit: *early_limit,
                    },
                    ctx,
                )
            }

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
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_var.as_deref(),
                    *direction,
                    rel_types,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )
            }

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
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_var_length_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )
            }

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
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_shortest_path(
                    store,
                    input_rows,
                    *mode,
                    from_var,
                    to_var,
                    path_var.as_deref(),
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )
            }

            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_bind_path(store, input_rows, path_var, start_var, segments)
            }

            PhysicalPlan::CartesianProduct { left, right } => {
                let left_rows = self.eval_plan(store, left, arg, ctx, stats)?;
                if left_rows.is_empty() {
                    return Ok(Vec::new());
                }
                let right_rows = self.eval_plan(store, right, arg, ctx, stats)?;
                if right_rows.is_empty() {
                    return Ok(Vec::new());
                }
                Ok(join_cartesian(left_rows, right_rows))
            }

            PhysicalPlan::OptionalMatch {
                input,
                inner,
                new_vars,
            } => {
                let outer_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                let mut out = Vec::with_capacity(outer_rows.len());
                for row in outer_rows {
                    let matched = self.eval_readonly_plan(store, inner, Some(&row), ctx)?;
                    if matched.is_empty() {
                        let mut padded = row;
                        for v in new_vars {
                            padded.set(v, BindingValue::Eval(EvalValue::null()));
                        }
                        out.push(padded);
                    } else {
                        out.extend(matched);
                    }
                }
                Ok(out)
            }

            PhysicalPlan::WithProject {
                input,
                items,
                keep_input_bindings,
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_with_project(store, input_rows, items, *keep_input_bindings, ctx)
            }

            PhysicalPlan::ResetScope { input, keep_vars } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let mut scoped = ExecRow::with_capacity(keep_vars.len());
                    for v in keep_vars {
                        if let Some(b) = row.get(v) {
                            scoped.set(v, b.clone());
                        }
                    }
                    out.push(scoped);
                }
                Ok(out)
            }

            PhysicalPlan::Unwind {
                input,
                expr,
                alias,
                early_limit,
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                exec_unwind(store, input_rows, expr, alias, *early_limit, ctx)
            }

            PhysicalPlan::MergeOp {
                input,
                pattern,
                match_plan,
                on_create,
                on_match,
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_merge(
                    store, input_rows, pattern, match_plan, on_create, on_match, ctx, stats,
                )
            }

            PhysicalPlan::CreateOp { input, patterns } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_create(store, input_rows, patterns, ctx, stats)
            }

            PhysicalPlan::SetOp { input, items } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_set(store, input_rows, items, ctx, stats)
            }

            PhysicalPlan::RemoveOp { input, items } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_remove(store, input_rows, items, stats)
            }

            PhysicalPlan::DeleteOp {
                input,
                detach,
                exprs,
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_delete(store, input_rows, *detach, exprs, ctx, stats)
            }

            PhysicalPlan::CreateIndexOp {
                kind,
                name,
                label,
                property,
                if_not_exists,
            } => {
                exec_create_index(
                    store,
                    *kind,
                    name.as_deref(),
                    label,
                    property,
                    *if_not_exists,
                )?;
                Ok(Vec::new())
            }

            PhysicalPlan::DropIndexOp {
                kind,
                label,
                property,
                if_exists,
            } => {
                exec_drop_index(store, *kind, label, property, *if_exists)?;
                Ok(Vec::new())
            }

            PhysicalPlan::DropNamedIndexOp { name, if_exists } => {
                exec_drop_named_index(store, name, *if_exists)?;
                Ok(Vec::new())
            }

            PhysicalPlan::CreateConstraintOp {
                label,
                property,
                if_not_exists,
            } => {
                exec_create_constraint(store, label, property, *if_not_exists)?;
                Ok(Vec::new())
            }

            PhysicalPlan::DropConstraintOp {
                label,
                property,
                if_exists,
            } => {
                exec_drop_constraint(store, label, property, *if_exists)?;
                Ok(Vec::new())
            }

            PhysicalPlan::ForeachOp {
                input,
                variable,
                list,
                body,
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                for row in &input_rows {
                    let val = eval_expr(store, row, list, ctx)?;
                    if val.is_null() {
                        continue;
                    }
                    let Some(items) = val.to_list_items() else {
                        return Err(GraphError::TypeError(format!(
                            "FOREACH expects a List, got {}",
                            val.type_name()
                        )));
                    };
                    for elem in items {
                        let mut scoped = row.clone_bindings_only();
                        scoped.set(variable, BindingValue::from_eval(elem));
                        let _ = self.eval_plan(store, body, Some(&scoped), ctx, stats)?;
                    }
                }
                Ok(input_rows)
            }

            PhysicalPlan::CallSubquery {
                input,
                subquery,
                output_columns,
                correlated,
            } => {
                let outer_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                if outer_rows.is_empty() {
                    return Ok(Vec::new());
                }

                // Pure uncorrelated subquery: evaluate once and cross-join with outer rows.
                if !*correlated && !plan_has_mutations(subquery) {
                    let sub_rows = self.eval_plan(store, subquery, None, ctx, stats)?;
                    if output_columns.is_empty() {
                        return Ok(outer_rows);
                    }
                    let mut out =
                        Vec::with_capacity(outer_rows.len().saturating_mul(sub_rows.len()));
                    for outer_row in &outer_rows {
                        for sub_row in &sub_rows {
                            let mut merged = outer_row.clone();
                            for (col, val) in output_columns.iter().zip(&sub_row.projected) {
                                merged.set(col, BindingValue::from_eval(val.clone()));
                            }
                            out.push(merged);
                        }
                    }
                    return Ok(out);
                }

                let mut out = Vec::with_capacity(outer_rows.len());
                for outer_row in outer_rows {
                    let sub_arg = if *correlated { Some(&outer_row) } else { None };
                    let sub_rows = self.eval_plan(store, subquery, sub_arg, ctx, stats)?;
                    if output_columns.is_empty() {
                        out.push(outer_row);
                    } else {
                        for sub_row in sub_rows {
                            let mut merged = outer_row.clone();
                            for (col, val) in output_columns.iter().zip(sub_row.projected) {
                                merged.set(col, BindingValue::from_eval(val));
                            }
                            out.push(merged);
                        }
                    }
                }
                Ok(out)
            }

            PhysicalPlan::CallProcedure {
                input,
                name,
                args,
                yield_columns,
                where_clause,
                project_output,
                ..
            } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_call_procedure(
                    store,
                    input_rows,
                    name,
                    args,
                    yield_columns,
                    where_clause.as_ref(),
                    *project_output,
                    ctx,
                    stats,
                )
            }

            PhysicalPlan::ShowOp(kind) => Ok(exec_show(store, *kind)),
            PhysicalPlan::ShowTransactionsOp {
                ids,
                yield_columns,
                where_clause,
            } => self.exec_show_transactions(store, ids, yield_columns, where_clause.as_ref(), ctx),
            PhysicalPlan::TerminateTransactionsOp {
                ids,
                yield_columns,
                where_clause,
            } => self.exec_terminate_transactions(
                store,
                ids,
                yield_columns,
                where_clause.as_ref(),
                ctx,
            ),
            PhysicalPlan::BeginTransactionOp => {
                store.begin_transaction()?;
                Ok(Vec::new())
            }
            PhysicalPlan::CommitTransactionOp => {
                store.commit_transaction()?;
                Ok(Vec::new())
            }
            PhysicalPlan::RollbackTransactionOp => {
                store.rollback_transaction()?;
                Ok(Vec::new())
            }

            PhysicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                if is_streamable(input) {
                    return self
                        .exec_aggregate_streaming(store, input, arg, group_by, aggregates, ctx);
                }
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_aggregate(store, input_rows, group_by, aggregates, ctx)
            }

            PhysicalPlan::Project { input, items } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_project(store, input_rows, items, ctx)
            }

            PhysicalPlan::Distinct { input } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                let mut seen: HashSet<Vec<DistinctKey>> = HashSet::with_capacity(input_rows.len());
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let key: Vec<DistinctKey> =
                        row.projected.iter().map(DistinctKey::from_eval).collect();
                    if seen.insert(key) {
                        out.push(row);
                    }
                }
                Ok(out)
            }

            PhysicalPlan::Sort { input, items } => {
                let input_rows = self.eval_plan(store, input, arg, ctx, stats)?;
                self.exec_sort(store, input_rows, items, ctx)
            }

            PhysicalPlan::SkipLimit { input, skip, limit } => {
                let skip_n = match skip {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "SKIP", ctx)?),
                    None => None,
                };
                let limit_n = match limit {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "LIMIT", ctx)?),
                    None => None,
                };
                let mut rows = self.eval_plan(store, input, arg, ctx, stats)?;
                if let Some(s) = skip_n {
                    if s >= rows.len() {
                        rows.clear();
                    } else if s > 0 {
                        rows.drain(..s);
                    }
                }
                if let Some(l) = limit_n {
                    rows.truncate(l);
                }
                Ok(rows)
            }

            PhysicalPlan::Union { left, right, all } => {
                let left_cols = physical_output_columns(left);
                let right_cols = physical_output_columns(right);
                if left_cols != right_cols {
                    return Err(GraphError::Execution(format!(
                        "all sub queries in a UNION must have the same return columns (left={left_cols:?}, right={right_cols:?})"
                    )));
                }
                let mut left_rows = self.eval_plan(store, left, arg, ctx, stats)?;
                let right_rows = self.eval_plan(store, right, arg, ctx, stats)?;
                left_rows.extend(right_rows);
                if *all {
                    return Ok(left_rows);
                }
                let mut seen: HashSet<Vec<DistinctKey>> = HashSet::with_capacity(left_rows.len());
                let mut deduped = Vec::with_capacity(left_rows.len());
                for row in left_rows {
                    let key: Vec<DistinctKey> =
                        row.projected.iter().map(DistinctKey::from_eval).collect();
                    if seen.insert(key) {
                        deduped.push(row);
                    }
                }
                Ok(deduped)
            }

            // Streamable leaf variants already handled above.
            PhysicalPlan::SingleRow
            | PhysicalPlan::Argument
            | PhysicalPlan::AllNodesScan { .. }
            | PhysicalPlan::LabelScan { .. }
            | PhysicalPlan::MultiLabelScan { .. }
            | PhysicalPlan::PropertyIndexSeek { .. }
            | PhysicalPlan::MultiPropertyIndexSeek { .. }
            | PhysicalPlan::PropertyRangeSeek { .. } => {
                self.materialize_streamable(store, plan, arg, ctx)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_expand<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        from_var: &str,
        to_var: &str,
        edge_var: Option<&str>,
        direction: Direction,
        rel_types: &[String],
        to_labels: &[String],
        target_bound: bool,
        edge_properties: &[(String, PlanExpr)],
        post_filter: Option<&PlanExpr>,
        early_limit: Option<usize>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        if early_limit == Some(0) {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let single_rel_type = if rel_types.len() == 1 {
            Some(rel_types[0].as_str())
        } else {
            None
        };

        for mut row in input_rows {
            if early_limit.is_some_and(|lim| out.len() >= lim) {
                break;
            }
            let Some(from_id) = resolve_node_var(&row, from_var, "expand")? else {
                continue;
            };
            let expected_target = if target_bound {
                match resolve_node_var(&row, to_var, "expand target")? {
                    Some(nid) => Some(nid),
                    None => continue,
                }
            } else {
                None
            };

            let saved_len = row.bindings.len();
            let saved_used_len = row.used_edges.len();
            let to_slot = if !target_bound {
                let idx = row.bindings.len();
                row.bindings
                    .push((to_var.to_owned(), BindingValue::Node(NodeId::new(0))));
                Some(idx)
            } else {
                None
            };
            let edge_slot = if let Some(ev) = edge_var {
                let idx = row.bindings.len();
                row.bindings
                    .push((ev.to_owned(), BindingValue::Edge(EdgeId::new(0))));
                Some(idx)
            } else {
                None
            };

            let mut callback_err: Option<GraphError> = None;
            store.for_each_neighbor(from_id, direction, single_rel_type, &mut |entry| {
                if row.used_edges.contains(entry.edge_id) {
                    return ControlFlow::Continue(());
                }
                if let Some(expected) = expected_target {
                    if entry.neighbor_id != expected {
                        return ControlFlow::Continue(());
                    }
                }
                if rel_types.len() > 1 {
                    let Some(edge) = store.get_edge(entry.edge_id) else {
                        return ControlFlow::Continue(());
                    };
                    if !rel_types.iter().any(|rt| rt == &edge.rel_type) {
                        return ControlFlow::Continue(());
                    }
                }
                if !to_labels.is_empty()
                    && !node_has_all_labels(store, entry.neighbor_id, to_labels)
                {
                    return ControlFlow::Continue(());
                }
                if !edge_properties.is_empty() {
                    match edge_matches_properties(store, &row, entry.edge_id, edge_properties, ctx)
                    {
                        Ok(true) => {}
                        Ok(false) => return ControlFlow::Continue(()),
                        Err(e) => {
                            callback_err = Some(e);
                            return ControlFlow::Break(());
                        }
                    }
                }

                if let Some(idx) = to_slot {
                    row.bindings[idx].1 = BindingValue::Node(entry.neighbor_id);
                }
                if let Some(idx) = edge_slot {
                    row.bindings[idx].1 = BindingValue::Edge(entry.edge_id);
                }
                row.used_edges.push(entry.edge_id);

                if let Some(pf) = post_filter {
                    match eval_expr(store, &row, pf, ctx) {
                        Ok(v) if v.as_bool() == Some(true) => {}
                        Ok(_) => {
                            row.used_edges.truncate(saved_used_len);
                            return ControlFlow::Continue(());
                        }
                        Err(e) => {
                            row.used_edges.truncate(saved_used_len);
                            callback_err = Some(e);
                            return ControlFlow::Break(());
                        }
                    }
                }

                out.push(row.clone());
                row.used_edges.truncate(saved_used_len);

                if early_limit.is_some_and(|lim| out.len() >= lim) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });

            row.bindings.truncate(saved_len);
            if let Some(err) = callback_err {
                return Err(err);
            }
        }

        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_var_length_expand<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        from_var: &str,
        to_var: &str,
        edge_list_var: Option<&str>,
        direction: Direction,
        rel_types: &[String],
        min_hops: usize,
        max_hops: Option<usize>,
        to_labels: &[String],
        target_bound: bool,
        edge_properties: &[(String, PlanExpr)],
        post_filter: Option<&PlanExpr>,
        early_limit: Option<usize>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        if early_limit == Some(0) {
            return Ok(Vec::new());
        }
        let effective_max = max_hops.unwrap_or(self.config.max_unbounded_hops);
        if min_hops > effective_max {
            return Ok(Vec::new());
        }

        let single_rel_type = if rel_types.len() == 1 {
            Some(rel_types[0].as_str())
        } else {
            None
        };

        let mut out = Vec::new();

        'outer: for mut row in input_rows {
            if early_limit.is_some_and(|lim| out.len() >= lim) {
                break;
            }
            let Some(from_id) = resolve_node_var(&row, from_var, "variable-length expand")? else {
                continue;
            };
            let expected_target = if target_bound {
                match resolve_node_var(&row, to_var, "variable-length expand target")? {
                    Some(nid) => Some(nid),
                    None => continue,
                }
            } else {
                None
            };

            let saved_len = row.bindings.len();
            let saved_used_len = row.used_edges.len();
            let to_slot = if !target_bound {
                let idx = row.bindings.len();
                row.bindings
                    .push((to_var.to_owned(), BindingValue::Node(NodeId::new(0))));
                Some(idx)
            } else {
                None
            };
            let edge_slot = if let Some(ev) = edge_list_var {
                let idx = row.bindings.len();
                row.bindings
                    .push((ev.to_owned(), BindingValue::EdgeList(Vec::new())));
                Some(idx)
            } else {
                None
            };

            if min_hops == 0 {
                let target_ok = expected_target.map_or(true, |exp| exp == from_id);
                if target_ok
                    && (to_labels.is_empty() || node_has_all_labels(store, from_id, to_labels))
                {
                    if let Some(idx) = to_slot {
                        row.bindings[idx].1 = BindingValue::Node(from_id);
                    }
                    if let Some(idx) = edge_slot {
                        row.bindings[idx].1 = BindingValue::EdgeList(Vec::new());
                    }
                    let pass = match post_filter {
                        Some(pf) => eval_expr(store, &row, pf, ctx)?.as_bool() == Some(true),
                        None => true,
                    };
                    if pass {
                        out.push(row.clone());
                        if early_limit.is_some_and(|lim| out.len() >= lim) {
                            break 'outer;
                        }
                    }
                }
            }

            if effective_max == 0 {
                row.bindings.truncate(saved_len);
                continue;
            }

            let initial_neighbors = collect_filtered_neighbors(
                store,
                &row,
                from_id,
                direction,
                single_rel_type,
                rel_types,
                edge_properties,
                ctx,
            )?;
            let mut stack: Vec<VarExpandFrame> = vec![VarExpandFrame {
                neighbors: initial_neighbors,
                next_idx: 0,
            }];
            let mut path_edges: Vec<EdgeId> = Vec::with_capacity(effective_max.min(64));

            while let Some(top) = stack.last_mut() {
                if top.next_idx >= top.neighbors.len() {
                    stack.pop();
                    if !stack.is_empty() {
                        path_edges.pop();
                    }
                    continue;
                }

                let entry = top.neighbors[top.next_idx];
                top.next_idx += 1;

                if row.used_edges.contains(entry.edge_id) || path_edges.contains(&entry.edge_id) {
                    continue;
                }

                path_edges.push(entry.edge_id);
                let depth = path_edges.len();

                if depth >= min_hops {
                    let target_ok = expected_target.map_or(true, |exp| exp == entry.neighbor_id);
                    if target_ok
                        && (to_labels.is_empty()
                            || node_has_all_labels(store, entry.neighbor_id, to_labels))
                    {
                        if let Some(idx) = to_slot {
                            row.bindings[idx].1 = BindingValue::Node(entry.neighbor_id);
                        }
                        if let Some(idx) = edge_slot {
                            row.bindings[idx].1 = BindingValue::EdgeList(path_edges.clone());
                        }
                        row.used_edges.extend_from_slice(&path_edges);
                        let pass = match post_filter {
                            Some(pf) => eval_expr(store, &row, pf, ctx)?.as_bool() == Some(true),
                            None => true,
                        };
                        if pass {
                            out.push(row.clone());
                            if early_limit.is_some_and(|lim| out.len() >= lim) {
                                break 'outer;
                            }
                        }
                        row.used_edges.truncate(saved_used_len);
                    }
                }

                if depth < effective_max {
                    let child_neighbors = collect_filtered_neighbors(
                        store,
                        &row,
                        entry.neighbor_id,
                        direction,
                        single_rel_type,
                        rel_types,
                        edge_properties,
                        ctx,
                    )?;
                    stack.push(VarExpandFrame {
                        neighbors: child_neighbors,
                        next_idx: 0,
                    });
                } else {
                    path_edges.pop();
                }
            }
            row.bindings.truncate(saved_len);
        }

        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_shortest_path<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        mode: ShortestPathMode,
        from_var: &str,
        to_var: &str,
        path_var: Option<&str>,
        edge_list_var: Option<&str>,
        direction: Direction,
        rel_types: &[String],
        min_hops: usize,
        max_hops: Option<usize>,
        edge_properties: &[(String, PlanExpr)],
        post_filter: Option<&PlanExpr>,
        early_limit: Option<usize>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        if early_limit == Some(0) {
            return Ok(Vec::new());
        }
        let effective_max = max_hops.unwrap_or(self.config.max_unbounded_hops);
        if min_hops > effective_max {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        'outer: for row in input_rows {
            if early_limit.is_some_and(|lim| out.len() >= lim) {
                break;
            }
            let Some(from_id) = resolve_node_var(&row, from_var, "shortestPath start")? else {
                continue;
            };
            let Some(to_id) = resolve_node_var(&row, to_var, "shortestPath target")? else {
                continue;
            };
            let paths = match mode {
                ShortestPathMode::Single => match bfs_shortest_path(
                    store,
                    &row,
                    from_id,
                    to_id,
                    direction,
                    rel_types,
                    min_hops,
                    effective_max,
                    edge_properties,
                    ctx,
                )? {
                    Some(p) => vec![p],
                    None => continue,
                },
                ShortestPathMode::All => {
                    let path_cap = if post_filter.is_none() {
                        early_limit
                            .map(|lim| lim.saturating_sub(out.len()).min(MAX_ALL_SHORTEST_PATHS))
                            .unwrap_or(MAX_ALL_SHORTEST_PATHS)
                    } else {
                        MAX_ALL_SHORTEST_PATHS
                    };
                    bfs_all_shortest_paths(
                        store,
                        &row,
                        from_id,
                        to_id,
                        direction,
                        rel_types,
                        min_hops,
                        effective_max,
                        edge_properties,
                        path_cap,
                        ctx,
                    )?
                }
            };

            for (nodes, edges) in paths {
                let mut next_row = row.clone();
                if let Some(ev) = edge_list_var {
                    next_row.set(ev, BindingValue::EdgeList(edges.clone()));
                }
                if let Some(pv) = path_var {
                    next_row.set(
                        pv,
                        BindingValue::Path {
                            nodes,
                            edges: edges.clone(),
                        },
                    );
                }
                next_row.used_edges.extend_from_slice(&edges);

                let pass = match post_filter {
                    Some(pf) => eval_expr(store, &next_row, pf, ctx)?.as_bool() == Some(true),
                    None => true,
                };
                if pass {
                    out.push(next_row);
                    if early_limit.is_some_and(|lim| out.len() >= lim) {
                        break 'outer;
                    }
                }
            }
        }
        Ok(out)
    }

    fn exec_bind_path<S: GraphStore>(
        &self,
        store: &S,
        mut rows: Vec<ExecRow>,
        path_var: &str,
        start_var: &str,
        segments: &[PathSegmentRef],
    ) -> Result<Vec<ExecRow>> {
        for row in &mut rows {
            let path = build_path_binding(store, row, path_var, start_var, segments)?;
            row.set(path_var, path);
        }
        Ok(rows)
    }

    fn exec_create<S: GraphStore>(
        &self,
        store: &mut S,
        mut input_rows: Vec<ExecRow>,
        patterns: &[PatternSpec],
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        if input_rows.len() > 1 && patterns.len() == 1 && patterns[0].path_var.is_none() {
            let pat = &patterns[0];
            let start_var_unbound = match pat.start.variable.as_deref() {
                None => true,
                Some(v) => !input_rows.iter().any(|r| r.get(v).is_some()),
            };
            if pat.segments.is_empty() && start_var_unbound {
                let mut batch = Vec::with_capacity(input_rows.len());
                for row in &input_rows {
                    let mut props = PropertyMap::new();
                    for (k, expr) in &pat.start.properties {
                        let val = eval_expr_scalar(store, row, expr, ctx)?;
                        if !val.is_null() {
                            props.insert(k.clone(), val);
                        }
                    }
                    batch.push((pat.start.labels.clone(), props));
                }
                let ids = store.create_nodes_batch(batch)?;
                stats.nodes_created += ids.len();
                if let Some(var) = &pat.start.variable {
                    for (row, nid) in input_rows.iter_mut().zip(ids) {
                        row.set(var, BindingValue::Node(nid));
                    }
                }
                return Ok(input_rows);
            }

            if pat.segments.len() == 1 {
                let (rel, next_node) = &pat.segments[0];
                if pat.start.labels.is_empty()
                    && pat.start.properties.is_empty()
                    && next_node.labels.is_empty()
                    && next_node.properties.is_empty()
                    && rel.direction != Direction::Both
                {
                    if let (Some(sv), Some(ev), Some(rel_type)) = (
                        pat.start.variable.as_deref(),
                        next_node.variable.as_deref(),
                        rel.rel_types.first(),
                    ) {
                        let all_bound = input_rows
                            .iter()
                            .all(|r| r.get(sv).is_some() && r.get(ev).is_some());
                        if all_bound {
                            let mut batch = Vec::with_capacity(input_rows.len());
                            for row in &input_rows {
                                let start_id = resolve_bound_node_id(row, sv)?;
                                let end_id = resolve_bound_node_id(row, ev)?;
                                let (src, dst) = if rel.direction == Direction::Outgoing {
                                    (start_id, end_id)
                                } else {
                                    (end_id, start_id)
                                };
                                let mut props = PropertyMap::new();
                                for (k, expr) in &rel.properties {
                                    let val = eval_expr_scalar(store, row, expr, ctx)?;
                                    if !val.is_null() {
                                        props.insert(k.clone(), val);
                                    }
                                }
                                batch.push((src, dst, rel_type.clone(), props));
                            }
                            let ids = store.create_edges_batch(batch)?;
                            stats.edges_created += ids.len();
                            if let Some(rv) = &rel.variable {
                                for (row, eid) in input_rows.iter_mut().zip(ids) {
                                    row.set(rv, BindingValue::Edge(eid));
                                }
                            }
                            return Ok(input_rows);
                        }
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(input_rows.len());
        for mut row in input_rows {
            for pat in patterns {
                create_pattern_in_store(store, &mut row, pat, false, ctx, stats)?;
            }
            out.push(row);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_merge<S: GraphStore>(
        &self,
        store: &mut S,
        input_rows: Vec<ExecRow>,
        pattern: &PatternSpec,
        match_plan: &PhysicalPlan,
        on_create: &[SetSpec],
        on_match: &[SetSpec],
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        // Fast path for indexed single-node `MERGE (n:Label {key: val}) ...` avoiding
        // `materialize_streamable` scratch/row cloning on every upsert!
        if let PhysicalPlan::PropertyIndexSeek {
            var,
            label,
            property,
            value,
            value_param,
            early_limit,
        } = match_plan
        {
            if *early_limit != Some(0) {
                let mut out = Vec::with_capacity(input_rows.len());
                for mut row in input_rows {
                    let mut matched_ids: Vec<NodeId> = Vec::new();
                    if let Some(seek_val) =
                        resolve_seek_value(value, value_param.as_deref(), ctx.params)?
                    {
                        store.for_each_node_by_property(label, property, seek_val, &mut |nid| {
                            matched_ids.push(nid);
                            if early_limit.is_some_and(|lim| matched_ids.len() >= lim) {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        });
                    }

                    if matched_ids.is_empty() {
                        create_pattern_in_store(store, &mut row, pattern, true, ctx, stats)?;
                        if !on_create.is_empty() {
                            self.apply_set_to_row(store, &row, on_create, ctx, stats)?;
                        }
                        out.push(row);
                    } else if matched_ids.len() == 1 {
                        row.set(var, BindingValue::Node(matched_ids[0]));
                        if !on_match.is_empty() {
                            self.apply_set_to_row(store, &row, on_match, ctx, stats)?;
                        }
                        out.push(row);
                    } else {
                        for nid in matched_ids {
                            let mut next = row.clone();
                            next.set(var, BindingValue::Node(nid));
                            if !on_match.is_empty() {
                                self.apply_set_to_row(store, &next, on_match, ctx, stats)?;
                            }
                            out.push(next);
                        }
                    }
                }
                return Ok(out);
            }
        }

        let mut out = Vec::with_capacity(input_rows.len());
        for mut row in input_rows {
            let matched = self.eval_readonly_plan(store, match_plan, Some(&row), ctx)?;
            if !matched.is_empty() {
                if !on_match.is_empty() {
                    for mrow in &matched {
                        self.apply_set_to_row(store, mrow, on_match, ctx, stats)?;
                    }
                }
                out.extend(matched);
            } else {
                create_pattern_in_store(store, &mut row, pattern, true, ctx, stats)?;
                if !on_create.is_empty() {
                    self.apply_set_to_row(store, &row, on_create, ctx, stats)?;
                }
                out.push(row);
            }
        }
        Ok(out)
    }

    fn exec_set<S: GraphStore>(
        &self,
        store: &mut S,
        input_rows: Vec<ExecRow>,
        items: &[SetSpec],
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        for row in &input_rows {
            self.apply_set_to_row(store, row, items, ctx, stats)?;
        }
        Ok(input_rows)
    }

    fn apply_set_to_row<S: GraphStore>(
        &self,
        store: &mut S,
        row: &ExecRow,
        items: &[SetSpec],
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<()> {
        for item in items {
            match item {
                SetSpec::Property {
                    variable,
                    property,
                    value,
                } => {
                    let new_val = eval_expr_scalar(store, row, value, ctx)?;
                    match resolve_entity_target(row, variable, "SET")? {
                        EntityTarget::Null => {}
                        EntityTarget::Node(nid) => {
                            if new_val.is_null() {
                                store.remove_node_property(nid, property)?;
                            } else {
                                store.set_node_property(nid, property.clone(), new_val)?;
                            }
                            stats.properties_set += 1;
                        }
                        EntityTarget::Edge(eid) => {
                            if new_val.is_null() {
                                store.remove_edge_property(eid, property)?;
                            } else {
                                store.set_edge_property(eid, property.clone(), new_val)?;
                            }
                            stats.properties_set += 1;
                        }
                    }
                }
                SetSpec::AddLabel { variable, label } => match row.get(variable) {
                    Some(BindingValue::Node(nid)) => {
                        let nid = *nid;
                        let already_has = store
                            .get_node(nid)
                            .ok_or(GraphError::NodeNotFound(nid))?
                            .has_label(label);
                        store.add_node_label(nid, label.clone())?;
                        if !already_has {
                            stats.labels_added += 1;
                        }
                    }
                    Some(BindingValue::Eval(EvalValue::Node(n))) => {
                        let nid = n.id;
                        let already_has = store
                            .get_node(nid)
                            .ok_or(GraphError::NodeNotFound(nid))?
                            .has_label(label);
                        store.add_node_label(nid, label.clone())?;
                        if !already_has {
                            stats.labels_added += 1;
                        }
                    }
                    Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => {}
                    Some(other) => {
                        return Err(GraphError::TypeError(format!(
                            "cannot add label `:{label}` to {} `{variable}`",
                            other.type_name()
                        )));
                    }
                    None => {
                        return Err(GraphError::Execution(format!(
                            "unbound variable `{variable}` in SET"
                        )));
                    }
                },
                SetSpec::MergeProperties { variable, value } => {
                    let evaluated = eval_expr(store, row, value, ctx)?;
                    let Some(map) = extract_property_map(evaluated, "SET +=")? else {
                        continue;
                    };
                    match resolve_entity_target(row, variable, "SET +=")? {
                        EntityTarget::Null => {}
                        EntityTarget::Node(nid) => {
                            for (k, v) in map {
                                if v.is_null() {
                                    store.remove_node_property(nid, &k)?;
                                } else {
                                    let pv = eval_to_property_value(v)?;
                                    store.set_node_property(nid, k, pv)?;
                                }
                                stats.properties_set += 1;
                            }
                        }
                        EntityTarget::Edge(eid) => {
                            for (k, v) in map {
                                if v.is_null() {
                                    store.remove_edge_property(eid, &k)?;
                                } else {
                                    let pv = eval_to_property_value(v)?;
                                    store.set_edge_property(eid, k, pv)?;
                                }
                                stats.properties_set += 1;
                            }
                        }
                    }
                }
                SetSpec::ReplaceProperties { variable, value } => {
                    let evaluated = eval_expr(store, row, value, ctx)?;
                    let Some(map) = extract_property_map(evaluated, "SET =")? else {
                        continue;
                    };
                    match resolve_entity_target(row, variable, "SET =")? {
                        EntityTarget::Null => {}
                        EntityTarget::Node(nid) => {
                            let existing_keys: Vec<String> = store
                                .get_node(nid)
                                .ok_or(GraphError::NodeNotFound(nid))?
                                .properties
                                .keys()
                                .cloned()
                                .collect();
                            for k in existing_keys {
                                if !map.get(&k).is_some_and(|v| !v.is_null()) {
                                    store.remove_node_property(nid, &k)?;
                                    stats.properties_set += 1;
                                }
                            }
                            for (k, v) in map {
                                if !v.is_null() {
                                    let pv = eval_to_property_value(v)?;
                                    store.set_node_property(nid, k, pv)?;
                                    stats.properties_set += 1;
                                }
                            }
                        }
                        EntityTarget::Edge(eid) => {
                            let existing_keys: Vec<String> = store
                                .get_edge(eid)
                                .ok_or(GraphError::EdgeNotFound(eid))?
                                .properties
                                .keys()
                                .cloned()
                                .collect();
                            for k in existing_keys {
                                if !map.get(&k).is_some_and(|v| !v.is_null()) {
                                    store.remove_edge_property(eid, &k)?;
                                    stats.properties_set += 1;
                                }
                            }
                            for (k, v) in map {
                                if !v.is_null() {
                                    let pv = eval_to_property_value(v)?;
                                    store.set_edge_property(eid, k, pv)?;
                                    stats.properties_set += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn exec_remove<S: GraphStore>(
        &self,
        store: &mut S,
        input_rows: Vec<ExecRow>,
        items: &[RemoveSpec],
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        for row in &input_rows {
            for item in items {
                match item {
                    RemoveSpec::Property { variable, property } => {
                        match resolve_entity_target(row, variable, "REMOVE")? {
                            EntityTarget::Null => {}
                            EntityTarget::Node(nid) => {
                                store.remove_node_property(nid, property)?;
                                stats.properties_set += 1;
                            }
                            EntityTarget::Edge(eid) => {
                                store.remove_edge_property(eid, property)?;
                                stats.properties_set += 1;
                            }
                        }
                    }
                    RemoveSpec::Label { variable, label } => match row.get(variable) {
                        Some(BindingValue::Node(nid)) => {
                            store.remove_node_label(*nid, label)?;
                        }
                        Some(BindingValue::Eval(EvalValue::Node(n))) => {
                            store.remove_node_label(n.id, label)?;
                        }
                        Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => {}
                        Some(other) => {
                            return Err(GraphError::TypeError(format!(
                                "cannot REMOVE label `:{label}` from {} `{variable}`",
                                other.type_name()
                            )));
                        }
                        None => {
                            return Err(GraphError::Execution(format!(
                                "unbound variable `{variable}` in REMOVE"
                            )));
                        }
                    },
                }
            }
        }
        Ok(input_rows)
    }

    fn exec_delete<S: GraphStore>(
        &self,
        store: &mut S,
        input_rows: Vec<ExecRow>,
        detach: bool,
        exprs: &[PlanExpr],
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        let mut edges_to_delete: Vec<EdgeId> = Vec::new();
        let mut edge_seen: HashSet<EdgeId> = HashSet::new();
        let mut nodes_to_delete: Vec<NodeId> = Vec::new();
        let mut node_seen: HashSet<NodeId> = HashSet::new();

        for row in &input_rows {
            for expr in exprs {
                if let PlanExpr::Variable(var) = expr {
                    match row.get(var) {
                        Some(BindingValue::Node(nid)) => {
                            if node_seen.insert(*nid) {
                                nodes_to_delete.push(*nid);
                            }
                            continue;
                        }
                        Some(BindingValue::Edge(eid)) => {
                            if edge_seen.insert(*eid) {
                                edges_to_delete.push(*eid);
                            }
                            continue;
                        }
                        Some(BindingValue::EdgeList(eids)) => {
                            for &eid in eids {
                                if edge_seen.insert(eid) {
                                    edges_to_delete.push(eid);
                                }
                            }
                            continue;
                        }
                        Some(BindingValue::Path { nodes, edges }) => {
                            for &eid in edges {
                                if edge_seen.insert(eid) {
                                    edges_to_delete.push(eid);
                                }
                            }
                            for &nid in nodes {
                                if node_seen.insert(nid) {
                                    nodes_to_delete.push(nid);
                                }
                            }
                            continue;
                        }
                        Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => {
                            continue;
                        }
                        _ => {}
                    }
                }

                let val = eval_expr(store, row, expr, ctx)?;
                match val {
                    EvalValue::Scalar(PropertyValue::Null) => {}
                    EvalValue::Node(n) => {
                        if node_seen.insert(n.id) {
                            nodes_to_delete.push(n.id);
                        }
                    }
                    EvalValue::Edge(e) => {
                        if edge_seen.insert(e.id) {
                            edges_to_delete.push(e.id);
                        }
                    }
                    EvalValue::Path { nodes, edges } => {
                        for eid in edges {
                            if edge_seen.insert(eid) {
                                edges_to_delete.push(eid);
                            }
                        }
                        for nid in nodes {
                            if node_seen.insert(nid) {
                                nodes_to_delete.push(nid);
                            }
                        }
                    }
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "DELETE expects a node, relationship, or path, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
        }

        for eid in edges_to_delete {
            if store.get_edge(eid).is_some() {
                store.delete_edge(eid)?;
                stats.edges_deleted += 1;
            }
        }

        for nid in nodes_to_delete {
            if store.get_node(nid).is_none() {
                continue;
            }
            if detach {
                let mut incident_edges: HashSet<EdgeId> = HashSet::new();
                store.for_each_neighbor(nid, Direction::Both, None, &mut |entry| {
                    incident_edges.insert(entry.edge_id);
                    ControlFlow::Continue(())
                });
                store.detach_delete_node(nid)?;
                stats.nodes_deleted += 1;
                stats.edges_deleted += incident_edges.len();
            } else {
                store.delete_node(nid)?;
                stats.nodes_deleted += 1;
            }
        }

        Ok(input_rows)
    }

    fn exec_aggregate_streaming<S: GraphStore>(
        &self,
        store: &S,
        input: &PhysicalPlan,
        arg: Option<&ExecRow>,
        group_by: &[(String, PlanExpr)],
        aggregates: &[(String, AggregateExpr)],
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let mut state = AggregateState::new(group_by, aggregates);
        let mut scratch = ExecRow::with_capacity(6);
        let _ = self.visit_plan(store, input, arg, ctx, &mut scratch, &mut |row, ctx| {
            state.accumulate(store, row, ctx)?;
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(state.finish())
    }

    fn exec_aggregate<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        group_by: &[(String, PlanExpr)],
        aggregates: &[(String, AggregateExpr)],
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let mut state = AggregateState::new(group_by, aggregates);
        for row in &input_rows {
            state.accumulate(store, row, ctx)?;
        }
        Ok(state.finish())
    }

    fn exec_with_project<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        items: &[ReturnSpec],
        keep_input_bindings: bool,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::with_capacity(input_rows.len());
        for mut row in input_rows {
            let mut new_bindings: Vec<(String, BindingValue)> = Vec::with_capacity(items.len());
            let mut projected: Vec<EvalValue> = Vec::with_capacity(items.len());
            for item in items {
                // Fast-path direct variable pass-through: preserve lightweight NodeId/EdgeId/Path!
                let (binding_val, eval_val) = if let PlanExpr::Variable(src_var) = &item.expr {
                    let b = row
                        .get(src_var)
                        .ok_or_else(|| {
                            GraphError::Execution(format!("unbound variable `{src_var}`"))
                        })?
                        .clone();
                    let ev = materialize_binding(store, &b, ctx)?;
                    (b, ev)
                } else {
                    let ev = eval_expr(store, &row, &item.expr, ctx)?;
                    let b = BindingValue::from_eval(ev.clone());
                    (b, ev)
                };
                new_bindings.push((item.output_name.clone(), binding_val));
                projected.push(eval_val);
            }

            if keep_input_bindings {
                for (name, binding) in new_bindings {
                    row.set(&name, binding);
                }
                row.projected = projected;
                out.push(row);
            } else {
                let mut next = ExecRow::with_capacity(new_bindings.len());
                next.bindings = new_bindings;
                next.projected = projected;
                out.push(next);
            }
        }
        Ok(out)
    }

    fn exec_project<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        items: &[ReturnSpec],
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::with_capacity(input_rows.len());
        for mut row in input_rows {
            let mut projected = Vec::with_capacity(items.len());
            let mut new_aliases: Vec<(String, EvalValue)> = Vec::new();
            for item in items {
                let val = eval_expr(store, &row, &item.expr, ctx)?;
                if let Some(alias) = &item.alias {
                    new_aliases.push((alias.clone(), val.clone()));
                }
                projected.push(val);
            }
            for (alias, val) in new_aliases {
                row.set(&alias, BindingValue::from_eval(val));
            }
            row.projected = projected;
            out.push(row);
        }
        Ok(out)
    }

    fn exec_sort<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        items: &[SortSpec],
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let mut keyed: Vec<(Vec<EvalValue>, ExecRow)> = Vec::with_capacity(input_rows.len());
        for row in input_rows {
            let mut keys = Vec::with_capacity(items.len());
            for spec in items {
                keys.push(eval_expr(store, &row, &spec.expr, ctx)?);
            }
            keyed.push((keys, row));
        }

        keyed.sort_by(|(ka, _), (kb, _)| {
            for (idx, spec) in items.iter().enumerate() {
                let ord = ka[idx].cmp_order_by(&kb[idx]);
                if ord != Ordering::Equal {
                    return if spec.ascending { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        });

        Ok(keyed.into_iter().map(|(_, row)| row).collect())
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_call_procedure<S: GraphStore>(
        &self,
        store: &mut S,
        input_rows: Vec<ExecRow>,
        proc_name: &str,
        args: &[PlanExpr],
        yield_columns: &[(String, String)],
        where_clause: Option<&PlanExpr>,
        project_output: bool,
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        let proc = ctx
            .registry
            .get_procedure(proc_name)
            .cloned()
            .ok_or_else(|| GraphError::Execution(format!("unknown procedure `{proc_name}`")))?;
        let output = proc.output();
        let schema = output.columns();
        let is_void = output.is_void();

        let mut col_indices: Vec<(usize, &str)> = Vec::with_capacity(yield_columns.len());
        if !is_void {
            for (canonical, local) in yield_columns {
                let idx = schema
                    .iter()
                    .position(|&c| c == canonical.as_str())
                    .ok_or_else(|| {
                        GraphError::Execution(format!(
                            "procedure `{proc_name}` missing yielded column `{canonical}`"
                        ))
                    })?;
                col_indices.push((idx, local.as_str()));
            }
        }

        let mut out = Vec::new();
        let mut owned_args: Vec<Option<EvalValue>> = Vec::with_capacity(args.len());

        for outer_row in input_rows {
            owned_args.clear();
            for arg_expr in args {
                if let PlanExpr::Variable(var) = arg_expr {
                    if outer_row.get(var).is_some() {
                        owned_args.push(None);
                        continue;
                    }
                }
                owned_args.push(Some(eval_expr(store, &outer_row, arg_expr, ctx)?));
            }

            let proc_rows = {
                let mut arg_refs: Vec<ArgRef<'_>> = Vec::with_capacity(args.len());
                for (idx, arg_expr) in args.iter().enumerate() {
                    if let Some(val) = owned_args[idx].as_ref() {
                        arg_refs.push(ArgRef::from_eval(val));
                    } else if let PlanExpr::Variable(var) = arg_expr {
                        if let Some(binding) = outer_row.get(var) {
                            arg_refs.push(ArgRef::from_binding(binding, &ctx.param_lists));
                        } else {
                            arg_refs.push(ArgRef::Null);
                        }
                    }
                }
                let mut proc_ctx = ProcedureContext {
                    store,
                    registry: ctx.registry,
                    config: ctx.config,
                    stats,
                    regex_cache: &mut ctx.regex_cache,
                };
                proc.call(&mut proc_ctx, &arg_refs)?
            };

            if is_void {
                if !yield_columns.is_empty() {
                    return Err(GraphError::Execution(format!(
                        "void procedure `{proc_name}` does not yield columns"
                    )));
                }
                if !project_output {
                    let merged = outer_row;
                    if let Some(pred) = where_clause {
                        if !eval_predicate(store, &merged, pred, ctx)? {
                            continue;
                        }
                    }
                    out.push(merged);
                }
                continue;
            }

            let mut row_scratch: Vec<BindingValue> = Vec::with_capacity(schema.len());
            out.reserve(proc_rows.len());
            for proc_row in proc_rows {
                row_scratch.clear();
                for pv in proc_row {
                    row_scratch.push(pv.into_binding());
                }
                if project_output && where_clause.is_none() {
                    let mut projected = Vec::with_capacity(col_indices.len());
                    for &(schema_idx, _) in &col_indices {
                        let cell = match row_scratch.get(schema_idx) {
                            Some(b) => materialize_binding(store, b, ctx)?,
                            None => EvalValue::null(),
                        };
                        projected.push(cell);
                    }
                    let mut merged = outer_row.clone();
                    merged.projected = projected;
                    out.push(merged);
                    continue;
                }
                let mut merged = outer_row.clone();
                for &(schema_idx, local_name) in &col_indices {
                    if let Some(val) = row_scratch.get(schema_idx) {
                        merged.set(local_name, val.clone());
                    }
                }
                if let Some(pred) = where_clause {
                    if !eval_predicate(store, &merged, pred, ctx)? {
                        continue;
                    }
                }
                if project_output {
                    let mut projected = Vec::with_capacity(col_indices.len());
                    for &(schema_idx, _) in &col_indices {
                        let cell = match row_scratch.get(schema_idx) {
                            Some(b) => materialize_binding(store, b, ctx)?,
                            None => EvalValue::null(),
                        };
                        projected.push(cell);
                    }
                    merged.projected = projected;
                }
                out.push(merged);
            }
        }

        Ok(out)
    }
}

/// Returns `true` if `plan` can be executed through the zero-row-clone push visitor `visit_plan`.
fn is_streamable(plan: &PhysicalPlan) -> bool {
    match plan {
        PhysicalPlan::SingleRow
        | PhysicalPlan::Argument
        | PhysicalPlan::AllNodesScan { .. }
        | PhysicalPlan::LabelScan { .. }
        | PhysicalPlan::MultiLabelScan { .. }
        | PhysicalPlan::PropertyIndexSeek { .. }
        | PhysicalPlan::MultiPropertyIndexSeek { .. }
        | PhysicalPlan::PropertyRangeSeek { .. } => true,
        PhysicalPlan::Filter { input, .. }
        | PhysicalPlan::PropertyIndexJoin { input, .. }
        | PhysicalPlan::Expand { input, .. }
        | PhysicalPlan::VarLengthExpand { input, .. }
        | PhysicalPlan::ShortestPath { input, .. }
        | PhysicalPlan::BindPath { input, .. }
        | PhysicalPlan::Unwind { input, .. } => is_streamable(input),
        _ => false,
    }
}

#[derive(Debug)]
struct VarExpandFrame {
    neighbors: Vec<AdjEntry>,
    next_idx: usize,
}

#[derive(Debug)]
enum EntityTarget {
    Null,
    Node(NodeId),
    Edge(EdgeId),
}

fn resolve_entity_target(row: &ExecRow, variable: &str, op: &str) -> Result<EntityTarget> {
    match row.get(variable) {
        Some(BindingValue::Node(nid)) => Ok(EntityTarget::Node(*nid)),
        Some(BindingValue::Edge(eid)) => Ok(EntityTarget::Edge(*eid)),
        Some(BindingValue::Eval(EvalValue::Node(n))) => Ok(EntityTarget::Node(n.id)),
        Some(BindingValue::Eval(EvalValue::Edge(e))) => Ok(EntityTarget::Edge(e.id)),
        Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => Ok(EntityTarget::Null),
        Some(other) => Err(GraphError::TypeError(format!(
            "cannot apply {op} to {} `{variable}`",
            other.type_name()
        ))),
        None => Err(GraphError::Execution(format!(
            "unbound variable `{variable}` in {op}"
        ))),
    }
}

fn extract_property_map(val: EvalValue, op: &str) -> Result<Option<BTreeMap<String, EvalValue>>> {
    match val {
        EvalValue::Scalar(PropertyValue::Null) => Ok(None),
        EvalValue::Map(m) => Ok(Some(m)),
        EvalValue::Node(n) => Ok(Some(
            n.properties
                .into_iter()
                .map(|(k, v)| (k, EvalValue::Scalar(v)))
                .collect(),
        )),
        EvalValue::Edge(e) => Ok(Some(
            e.properties
                .into_iter()
                .map(|(k, v)| (k, EvalValue::Scalar(v)))
                .collect(),
        )),
        other => Err(GraphError::TypeError(format!(
            "{op} expects Map, Node, or Relationship, got {}",
            other.type_name()
        ))),
    }
}

#[inline]
fn resolve_node_var(row: &ExecRow, var: &str, context: &str) -> Result<Option<NodeId>> {
    match row.get(var) {
        Some(BindingValue::Node(nid)) => Ok(Some(*nid)),
        Some(BindingValue::Eval(EvalValue::Node(n))) => Ok(Some(n.id)),
        Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => Ok(None),
        Some(other) => Err(GraphError::TypeError(format!(
            "expected node for variable `{var}` during {context}, got {}",
            other.type_name()
        ))),
        None => Err(GraphError::Execution(format!(
            "unbound node variable `{var}` during {context}"
        ))),
    }
}

fn join_cartesian(left_rows: Vec<ExecRow>, right_rows: Vec<ExecRow>) -> Vec<ExecRow> {
    let mut out = Vec::with_capacity(left_rows.len().saturating_mul(right_rows.len()));
    for lrow in &left_rows {
        for rrow in &right_rows {
            if lrow.used_edges.any_overlap(&rrow.used_edges) {
                continue;
            }
            let mut merged = lrow.clone();
            for (k, v) in &rrow.bindings {
                merged.set(k, v.clone());
            }
            merged.used_edges.extend_from_used(&rrow.used_edges);
            out.push(merged);
        }
    }
    out
}

fn build_path_binding<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    path_var: &str,
    start_var: &str,
    segments: &[PathSegmentRef],
) -> Result<BindingValue> {
    let start_id = match row.get(start_var) {
        Some(BindingValue::Node(nid)) => *nid,
        Some(BindingValue::Eval(EvalValue::Node(n))) => n.id,
        _ => {
            return Err(GraphError::Execution(format!(
                "cannot construct path `{path_var}`: missing start node `{start_var}`"
            )));
        }
    };

    let mut nodes = vec![start_id];
    let mut edges = Vec::new();
    let mut curr = start_id;

    for seg in segments {
        match row.get(&seg.edge_var) {
            Some(BindingValue::Edge(eid)) => {
                let edge = store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                let next_node = edge.other_node(curr).ok_or_else(|| {
                    GraphError::Execution(format!(
                        "edge {eid} is not incident to node {curr} while building path `{path_var}`"
                    ))
                })?;
                edges.push(*eid);
                nodes.push(next_node);
                curr = next_node;
            }
            Some(BindingValue::EdgeList(eids)) => {
                if seg.reversed {
                    for &eid in eids.iter().rev() {
                        let edge = store.get_edge(eid).ok_or(GraphError::EdgeNotFound(eid))?;
                        let next_node = edge.other_node(curr).ok_or_else(|| {
                            GraphError::Execution(format!(
                                "edge {eid} is not incident to node {curr} while building path `{path_var}`"
                            ))
                        })?;
                        edges.push(eid);
                        nodes.push(next_node);
                        curr = next_node;
                    }
                } else {
                    for &eid in eids {
                        let edge = store.get_edge(eid).ok_or(GraphError::EdgeNotFound(eid))?;
                        let next_node = edge.other_node(curr).ok_or_else(|| {
                            GraphError::Execution(format!(
                                "edge {eid} is not incident to node {curr} while building path `{path_var}`"
                            ))
                        })?;
                        edges.push(eid);
                        nodes.push(next_node);
                        curr = next_node;
                    }
                }
            }
            _ => {
                return Err(GraphError::Execution(format!(
                    "missing edge binding `{}` while building path `{path_var}`",
                    seg.edge_var
                )));
            }
        }
    }

    Ok(BindingValue::Path { nodes, edges })
}

#[allow(clippy::too_many_arguments)]
fn bfs_shortest_path<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    from_id: NodeId,
    to_id: NodeId,
    direction: Direction,
    rel_types: &[String],
    min_hops: usize,
    max_hops: usize,
    edge_properties: &[(String, PlanExpr)],
    ctx: &mut ExecCtx<'_>,
) -> Result<Option<(Vec<NodeId>, Vec<EdgeId>)>> {
    if min_hops == 0 && from_id == to_id {
        return Ok(Some((vec![from_id], Vec::new())));
    }
    if max_hops == 0 {
        return Ok(None);
    }

    let single_rel_type = if rel_types.len() == 1 {
        Some(rel_types[0].as_str())
    } else {
        None
    };

    // Compact BFS parent tree: (parent_tree_idx, node_id, edge_used_to_reach_node, depth)
    let mut tree: Vec<(Option<usize>, NodeId, Option<EdgeId>, usize)> = Vec::with_capacity(64);
    tree.push((None, from_id, None, 0));
    let mut queue: VecDeque<usize> = VecDeque::with_capacity(64);
    queue.push_back(0);
    let mut visited: HashSet<NodeId> = HashSet::with_capacity(64);
    visited.insert(from_id);

    while let Some(curr_idx) = queue.pop_front() {
        let (_, curr_node, _, depth) = tree[curr_idx];
        if depth >= max_hops {
            continue;
        }
        let next_depth = depth + 1;

        let mut err: Option<GraphError> = None;
        let mut found_edge: Option<EdgeId> = None;

        store.for_each_neighbor(curr_node, direction, single_rel_type, &mut |entry| {
            if row.used_edges.contains(entry.edge_id) {
                return ControlFlow::Continue(());
            }
            if rel_types.len() > 1 {
                let Some(edge) = store.get_edge(entry.edge_id) else {
                    return ControlFlow::Continue(());
                };
                if !rel_types.iter().any(|rt| rt == &edge.rel_type) {
                    return ControlFlow::Continue(());
                }
            }
            if !edge_properties.is_empty() {
                match edge_matches_properties(store, row, entry.edge_id, edge_properties, ctx) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(e) => {
                        err = Some(e);
                        return ControlFlow::Break(());
                    }
                }
            }

            if entry.neighbor_id == to_id && next_depth >= min_hops {
                found_edge = Some(entry.edge_id);
                return ControlFlow::Break(());
            }

            if next_depth < max_hops && visited.insert(entry.neighbor_id) {
                let child_idx = tree.len();
                tree.push((
                    Some(curr_idx),
                    entry.neighbor_id,
                    Some(entry.edge_id),
                    next_depth,
                ));
                queue.push_back(child_idx);
            }
            ControlFlow::Continue(())
        });

        if let Some(e) = err {
            return Err(e);
        }

        if let Some(last_edge) = found_edge {
            let mut nodes = Vec::with_capacity(next_depth + 1);
            let mut edges = Vec::with_capacity(next_depth);
            nodes.push(to_id);
            edges.push(last_edge);
            let mut walk = Some(curr_idx);
            while let Some(idx) = walk {
                let (parent, nid, via_edge, _) = tree[idx];
                nodes.push(nid);
                if let Some(eid) = via_edge {
                    edges.push(eid);
                }
                walk = parent;
            }
            nodes.reverse();
            edges.reverse();
            return Ok(Some((nodes, edges)));
        }
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn bfs_all_shortest_paths<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    from_id: NodeId,
    to_id: NodeId,
    direction: Direction,
    rel_types: &[String],
    min_hops: usize,
    max_hops: usize,
    edge_properties: &[(String, PlanExpr)],
    max_paths: usize,
    ctx: &mut ExecCtx<'_>,
) -> Result<Vec<(Vec<NodeId>, Vec<EdgeId>)>> {
    if max_paths == 0 {
        return Ok(Vec::new());
    }
    if min_hops == 0 && from_id == to_id {
        return Ok(vec![(vec![from_id], Vec::new())]);
    }
    if max_hops == 0 {
        return Ok(Vec::new());
    }

    let single_rel_type = if rel_types.len() == 1 {
        Some(rel_types[0].as_str())
    } else {
        None
    };

    let mut dist: HashMap<NodeId, usize> = HashMap::with_capacity(64);
    let mut parents: HashMap<NodeId, Vec<(NodeId, EdgeId)>> = HashMap::with_capacity(64);
    let mut queue: VecDeque<NodeId> = VecDeque::with_capacity(64);
    dist.insert(from_id, 0);
    queue.push_back(from_id);

    let mut found_dist: Option<usize> = None;
    let mut target_parents: Vec<(NodeId, EdgeId)> = Vec::new();

    while let Some(u) = queue.pop_front() {
        let Some(&depth) = dist.get(&u) else {
            continue;
        };
        if found_dist.is_some_and(|fd| depth >= fd) {
            break;
        }
        if depth >= max_hops {
            continue;
        }
        let next_depth = depth + 1;
        let mut err: Option<GraphError> = None;

        store.for_each_neighbor(u, direction, single_rel_type, &mut |entry| {
            if row.used_edges.contains(entry.edge_id) {
                return ControlFlow::Continue(());
            }
            if rel_types.len() > 1 {
                let Some(edge) = store.get_edge(entry.edge_id) else {
                    return ControlFlow::Continue(());
                };
                if !rel_types.iter().any(|rt| rt == &edge.rel_type) {
                    return ControlFlow::Continue(());
                }
            }
            if !edge_properties.is_empty() {
                match edge_matches_properties(store, row, entry.edge_id, edge_properties, ctx) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Continue(()),
                    Err(e) => {
                        err = Some(e);
                        return ControlFlow::Break(());
                    }
                }
            }

            if entry.neighbor_id == to_id && next_depth >= min_hops {
                if found_dist.is_none() {
                    found_dist = Some(next_depth);
                }
                if found_dist == Some(next_depth) && !target_parents.contains(&(u, entry.edge_id)) {
                    target_parents.push((u, entry.edge_id));
                }
                return ControlFlow::Continue(());
            }

            if found_dist.is_some() {
                return ControlFlow::Continue(());
            }

            if next_depth < max_hops {
                match dist.get(&entry.neighbor_id).copied() {
                    None => {
                        dist.insert(entry.neighbor_id, next_depth);
                        parents
                            .entry(entry.neighbor_id)
                            .or_default()
                            .push((u, entry.edge_id));
                        queue.push_back(entry.neighbor_id);
                    }
                    Some(existing_d) if existing_d == next_depth => {
                        let list = parents.entry(entry.neighbor_id).or_default();
                        if !list.contains(&(u, entry.edge_id)) {
                            list.push((u, entry.edge_id));
                        }
                    }
                    Some(_) => {}
                }
            }

            ControlFlow::Continue(())
        });

        if let Some(e) = err {
            return Err(e);
        }
    }

    let Some(fd) = found_dist else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    let mut rev_nodes = Vec::with_capacity(fd + 1);
    let mut rev_edges = Vec::with_capacity(fd);
    rev_nodes.push(to_id);

    for (prev_node, eid) in target_parents {
        if out.len() >= max_paths {
            break;
        }
        rev_edges.push(eid);
        rev_nodes.push(prev_node);
        reconstruct_shortest_paths(
            from_id,
            prev_node,
            fd - 1,
            &parents,
            &mut rev_nodes,
            &mut rev_edges,
            &mut out,
            max_paths,
        );
        rev_nodes.pop();
        rev_edges.pop();
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn reconstruct_shortest_paths(
    from_id: NodeId,
    curr: NodeId,
    remaining_hops: usize,
    parents: &HashMap<NodeId, Vec<(NodeId, EdgeId)>>,
    rev_nodes: &mut Vec<NodeId>,
    rev_edges: &mut Vec<EdgeId>,
    out: &mut Vec<(Vec<NodeId>, Vec<EdgeId>)>,
    max_paths: usize,
) {
    if out.len() >= max_paths {
        return;
    }
    if remaining_hops == 0 {
        if curr == from_id {
            let mut nodes = rev_nodes.clone();
            nodes.reverse();
            let mut edges = rev_edges.clone();
            edges.reverse();
            out.push((nodes, edges));
        }
        return;
    }
    let Some(plist) = parents.get(&curr) else {
        return;
    };
    for &(prev_node, eid) in plist {
        if out.len() >= max_paths {
            return;
        }
        if rev_edges.contains(&eid) {
            continue;
        }
        rev_edges.push(eid);
        rev_nodes.push(prev_node);
        reconstruct_shortest_paths(
            from_id,
            prev_node,
            remaining_hops - 1,
            parents,
            rev_nodes,
            rev_edges,
            out,
            max_paths,
        );
        rev_nodes.pop();
        rev_edges.pop();
    }
}

fn create_pattern_in_store<S: GraphStore>(
    store: &mut S,
    row: &mut ExecRow,
    pat: &PatternSpec,
    allow_bound_redeclare: bool,
    ctx: &mut ExecCtx<'_>,
    stats: &mut ExecutionStats,
) -> Result<()> {
    let start_id =
        create_or_resolve_node(store, row, &pat.start, allow_bound_redeclare, ctx, stats)?;
    let mut prev_id = start_id;
    let mut path_nodes = if pat.path_var.is_some() {
        vec![start_id]
    } else {
        Vec::new()
    };
    let mut path_edges = Vec::new();

    for (rel, next_node) in &pat.segments {
        let next_id =
            create_or_resolve_node(store, row, next_node, allow_bound_redeclare, ctx, stats)?;
        let rel_type = rel.rel_types.first().cloned().ok_or_else(|| {
            GraphError::Planning(
                "CREATE/MERGE relationship must specify a relationship type".to_owned(),
            )
        })?;

        let mut props = PropertyMap::new();
        for (k, expr) in &rel.properties {
            let val = eval_expr_scalar(store, row, expr, ctx)?;
            if !val.is_null() {
                props.insert(k.clone(), val);
            }
        }

        let (src, dst) = match rel.direction {
            Direction::Outgoing => (prev_id, next_id),
            Direction::Incoming => (next_id, prev_id),
            Direction::Both => {
                if allow_bound_redeclare {
                    // Undirected MERGE creates an outgoing relationship when absent.
                    (prev_id, next_id)
                } else {
                    return Err(GraphError::Planning(
                        "CREATE relationships must be directed (`->` or `<-`)".to_owned(),
                    ));
                }
            }
        };

        let eid = store.create_edge(src, dst, rel_type, props)?;
        stats.edges_created += 1;

        if let Some(rv) = &rel.variable {
            row.set(rv, BindingValue::Edge(eid));
        }
        if pat.path_var.is_some() {
            path_edges.push(eid);
            path_nodes.push(next_id);
        }
        prev_id = next_id;
    }

    if let Some(pv) = &pat.path_var {
        row.set(
            pv,
            BindingValue::Path {
                nodes: path_nodes,
                edges: path_edges,
            },
        );
    }
    Ok(())
}

fn create_or_resolve_node<S: GraphStore>(
    store: &mut S,
    row: &mut ExecRow,
    spec: &crate::plan::NodeSpec,
    allow_bound_redeclare: bool,
    ctx: &mut ExecCtx<'_>,
    stats: &mut ExecutionStats,
) -> Result<NodeId> {
    if let Some(var) = &spec.variable {
        if let Some(existing) = row.get(var) {
            return match existing {
                BindingValue::Node(nid) => {
                    if !allow_bound_redeclare
                        && (!spec.labels.is_empty() || !spec.properties.is_empty())
                    {
                        return Err(GraphError::Execution(format!(
                            "cannot redeclare labels or properties on already-bound variable `{var}` in CREATE (use SET instead)"
                        )));
                    }
                    Ok(*nid)
                }
                BindingValue::Eval(EvalValue::Node(n)) => {
                    if !allow_bound_redeclare
                        && (!spec.labels.is_empty() || !spec.properties.is_empty())
                    {
                        return Err(GraphError::Execution(format!(
                            "cannot redeclare labels or properties on already-bound variable `{var}` in CREATE (use SET instead)"
                        )));
                    }
                    Ok(n.id)
                }
                other => Err(GraphError::TypeError(format!(
                    "variable `{var}` is already bound to {}, expected Node",
                    other.type_name()
                ))),
            };
        }
    }

    let mut props = PropertyMap::new();
    for (k, expr) in &spec.properties {
        let val = eval_expr_scalar(store, row, expr, ctx)?;
        if !val.is_null() {
            props.insert(k.clone(), val);
        }
    }

    let nid = store.create_node(spec.labels.clone(), props)?;
    stats.nodes_created += 1;

    if let Some(var) = &spec.variable {
        row.set(var, BindingValue::Node(nid));
    }

    Ok(nid)
}

#[inline]
fn node_has_all_labels<S: GraphStore>(store: &S, node_id: NodeId, labels: &[String]) -> bool {
    let Some(node) = store.get_node(node_id) else {
        return false;
    };
    labels.iter().all(|l| node.has_label(l))
}

fn edge_matches_properties<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    edge_id: EdgeId,
    edge_properties: &[(String, PlanExpr)],
    ctx: &mut ExecCtx<'_>,
) -> Result<bool> {
    let Some(edge) = store.get_edge(edge_id) else {
        return Ok(false);
    };
    for (key, expr) in edge_properties {
        let expected = eval_expr(store, row, expr, ctx)?;
        let actual = edge
            .property(key)
            .cloned()
            .map_or_else(EvalValue::null, EvalValue::Scalar);
        if actual.eq_cypher(&expected) != Some(true) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn collect_filtered_neighbors<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    node_id: NodeId,
    direction: Direction,
    single_rel_type: Option<&str>,
    rel_types: &[String],
    edge_properties: &[(String, PlanExpr)],
    ctx: &mut ExecCtx<'_>,
) -> Result<Vec<AdjEntry>> {
    let mut neighbors = Vec::new();
    let mut err: Option<GraphError> = None;

    store.for_each_neighbor(node_id, direction, single_rel_type, &mut |entry| {
        if rel_types.len() > 1 {
            let Some(edge) = store.get_edge(entry.edge_id) else {
                return ControlFlow::Continue(());
            };
            if !rel_types.iter().any(|rt| rt == &edge.rel_type) {
                return ControlFlow::Continue(());
            }
        }
        if !edge_properties.is_empty() {
            match edge_matches_properties(store, row, entry.edge_id, edge_properties, ctx) {
                Ok(true) => {}
                Ok(false) => return ControlFlow::Continue(()),
                Err(e) => {
                    err = Some(e);
                    return ControlFlow::Break(());
                }
            }
        }
        neighbors.push(entry);
        ControlFlow::Continue(())
    });

    if let Some(e) = err {
        return Err(e);
    }
    Ok(neighbors)
}

/// Evaluates `range(start, end [, step])` parameters lazily for `UNWIND` without materializing a `Vec`.
///
/// Returns `Ok(None)` if `expr` is not a `range(...)` call, `Ok(Some(None))` if any bound is `null`,
/// or `Ok(Some(Some((start, end, step))))` for direct iteration.
fn try_eval_lazy_range<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<Option<Option<(i64, i64, i64)>>> {
    let PlanExpr::FunctionCall {
        name,
        distinct: false,
        args,
    } = expr
    else {
        return Ok(None);
    };
    if !name.eq_ignore_ascii_case("range") || (args.len() != 2 && args.len() != 3) {
        return Ok(None);
    }

    let start_v = eval_expr(store, row, &args[0], ctx)?;
    let end_v = eval_expr(store, row, &args[1], ctx)?;
    let step_v = if args.len() == 3 {
        eval_expr(store, row, &args[2], ctx)?
    } else {
        EvalValue::from(1_i64)
    };
    if start_v.is_null() || end_v.is_null() || step_v.is_null() {
        return Ok(Some(None));
    }
    let Some(start) = start_v.as_i64() else {
        return Err(GraphError::TypeError(format!(
            "range() start expects Integer, got {}",
            start_v.type_name()
        )));
    };
    let Some(end) = end_v.as_i64() else {
        return Err(GraphError::TypeError(format!(
            "range() end expects Integer, got {}",
            end_v.type_name()
        )));
    };
    let Some(step) = step_v.as_i64() else {
        return Err(GraphError::TypeError(format!(
            "range() step expects Integer, got {}",
            step_v.type_name()
        )));
    };
    if step == 0 {
        return Err(GraphError::Execution(
            "range() step cannot be zero".to_owned(),
        ));
    }
    Ok(Some(Some((start, end, step))))
}

fn exec_unwind<S: GraphStore>(
    store: &S,
    input_rows: Vec<ExecRow>,
    expr: &PlanExpr,
    alias: &str,
    early_limit: Option<usize>,
    ctx: &mut ExecCtx<'_>,
) -> Result<Vec<ExecRow>> {
    if early_limit == Some(0) {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(early_limit.unwrap_or(input_rows.len()).min(1024));
    'outer: for row in input_rows {
        if let Some(range_opt) = try_eval_lazy_range(store, &row, expr, ctx)? {
            let Some((start, end, step)) = range_opt else {
                continue;
            };
            let mut cur = start;
            if step > 0 {
                while cur <= end {
                    let mut next = row.clone();
                    next.set(alias, BindingValue::Eval(EvalValue::from(cur)));
                    out.push(next);
                    if early_limit.is_some_and(|lim| out.len() >= lim) {
                        break 'outer;
                    }
                    match cur.checked_add(step) {
                        Some(n) => cur = n,
                        None => break,
                    }
                }
            } else {
                while cur >= end {
                    let mut next = row.clone();
                    next.set(alias, BindingValue::Eval(EvalValue::from(cur)));
                    out.push(next);
                    if early_limit.is_some_and(|lim| out.len() >= lim) {
                        break 'outer;
                    }
                    match cur.checked_add(step) {
                        Some(n) => cur = n,
                        None => break,
                    }
                }
            }
            continue;
        }

        let val = eval_expr(store, &row, expr, ctx)?;
        if val.is_null() {
            continue;
        }
        match val {
            EvalValue::Scalar(PropertyValue::List(items)) => {
                for elem in items {
                    let mut next = row.clone();
                    next.set(alias, BindingValue::Eval(EvalValue::Scalar(elem)));
                    out.push(next);
                    if early_limit.is_some_and(|lim| out.len() >= lim) {
                        break 'outer;
                    }
                }
            }
            EvalValue::List(items) => {
                for elem in items {
                    let mut next = row.clone();
                    next.set(alias, BindingValue::from_eval(elem));
                    out.push(next);
                    if early_limit.is_some_and(|lim| out.len() >= lim) {
                        break 'outer;
                    }
                }
            }
            other => {
                let mut next = row;
                next.set(alias, BindingValue::from_eval(other));
                out.push(next);
                if early_limit.is_some_and(|lim| out.len() >= lim) {
                    break 'outer;
                }
            }
        }
    }
    Ok(out)
}

fn exec_create_index<S: GraphStore>(
    store: &mut S,
    kind: IndexKind,
    name: Option<&str>,
    label: &str,
    property: &str,
    if_not_exists: bool,
) -> Result<()> {
    if let Some(index_name) = name {
        if store.has_named_index(index_name) {
            if !if_not_exists {
                return Err(GraphError::Execution(format!(
                    "index `{index_name}` already exists"
                )));
            }
            return Ok(());
        }
        return match kind {
            IndexKind::Exact => store.create_named_property_index(index_name, label, property),
            IndexKind::Range => store.create_named_range_index(index_name, label, property),
        };
    }
    match kind {
        IndexKind::Exact => {
            if store.has_property_index(label, property) {
                if !if_not_exists {
                    return Err(GraphError::Execution(format!(
                        "property index already exists on (:{label} {{{property}}})"
                    )));
                }
                return Ok(());
            }
            store.create_property_index(label, property)
        }
        IndexKind::Range => {
            if store.has_range_index(label, property) {
                if !if_not_exists {
                    return Err(GraphError::Execution(format!(
                        "range index already exists on (:{label} {{{property}}})"
                    )));
                }
                return Ok(());
            }
            store.create_range_index(label, property)
        }
    }
}

fn exec_drop_named_index<S: GraphStore>(store: &mut S, name: &str, if_exists: bool) -> Result<()> {
    let existed = store.drop_index_by_name(name)?;
    if !existed && !if_exists {
        return Err(GraphError::Execution(format!(
            "index `{name}` does not exist"
        )));
    }
    Ok(())
}

fn exec_drop_index<S: GraphStore>(
    store: &mut S,
    kind: IndexKind,
    label: &str,
    property: &str,
    if_exists: bool,
) -> Result<()> {
    let (existed, desc) = match kind {
        IndexKind::Exact => (
            store.drop_property_index(label, property)?,
            "property index",
        ),
        IndexKind::Range => (store.drop_range_index(label, property)?, "range index"),
    };
    if !existed && !if_exists {
        return Err(GraphError::Execution(format!(
            "{desc} does not exist on (:{label} {{{property}}})"
        )));
    }
    Ok(())
}

fn exec_create_constraint<S: GraphStore>(
    store: &mut S,
    label: &str,
    property: &str,
    _if_not_exists: bool,
) -> Result<()> {
    if store.has_unique_constraint(label, property) {
        return Ok(());
    }
    store.create_unique_constraint(label, property)
}

fn exec_drop_constraint<S: GraphStore>(
    store: &mut S,
    label: &str,
    property: &str,
    if_exists: bool,
) -> Result<()> {
    let existed = store.drop_unique_constraint(label, property)?;
    if !existed && !if_exists {
        return Err(GraphError::Execution(format!(
            "uniqueness constraint does not exist on (:{label} {{{property}}})"
        )));
    }
    Ok(())
}

fn exec_show<S: GraphStore>(store: &S, kind: ShowKind) -> Vec<ExecRow> {
    match kind {
        ShowKind::Indexes => {
            let mut merged: BTreeSet<(String, String)> = BTreeSet::new();
            for pair in store.list_property_indexes() {
                merged.insert(pair);
            }
            for pair in store.list_range_indexes() {
                merged.insert(pair);
            }
            merged
                .into_iter()
                .map(|(label, prop)| ExecRow {
                    bindings: Vec::new(),
                    used_edges: crate::eval::UsedEdges::default(),
                    projected: vec![EvalValue::from(label), EvalValue::from(prop)],
                })
                .collect()
        }
        ShowKind::Constraints => store
            .list_unique_constraints()
            .into_iter()
            .map(|(label, prop)| ExecRow {
                bindings: Vec::new(),
                used_edges: crate::eval::UsedEdges::default(),
                projected: vec![
                    EvalValue::from(label),
                    EvalValue::from(prop),
                    EvalValue::from("UNIQUE"),
                ],
            })
            .collect(),
        ShowKind::Labels => store
            .list_labels()
            .into_iter()
            .map(|(label, count)| ExecRow {
                bindings: Vec::new(),
                used_edges: crate::eval::UsedEdges::default(),
                projected: vec![EvalValue::from(label), EvalValue::from(count as i64)],
            })
            .collect(),
        ShowKind::RelationshipTypes => store
            .list_rel_types()
            .into_iter()
            .map(|(rt, count)| ExecRow {
                bindings: Vec::new(),
                used_edges: crate::eval::UsedEdges::default(),
                projected: vec![EvalValue::from(rt), EvalValue::from(count as i64)],
            })
            .collect(),
    }
}

static NEXT_TX_SEQ: AtomicU64 = AtomicU64::new(1);

fn eval_tx_id_filters<S: GraphStore>(
    store: &S,
    ids: &[PlanExpr],
    ctx: &mut ExecCtx<'_>,
) -> Result<Vec<String>> {
    let empty_row = ExecRow::default();
    let mut out = Vec::new();
    for expr in ids {
        let val = eval_expr(store, &empty_row, expr, ctx)?;
        match val {
            EvalValue::List(items) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        out.push(s.to_owned());
                    }
                }
            }
            other => {
                if let Some(s) = other.as_str() {
                    out.push(s.to_owned());
                }
            }
        }
    }
    Ok(out)
}

fn project_tx_rows<S: GraphStore, const N: usize>(
    store: &S,
    candidates: Vec<[(&'static str, EvalValue); N]>,
    yield_columns: &[(String, String)],
    where_clause: Option<&PlanExpr>,
    ctx: &mut ExecCtx<'_>,
) -> Result<Vec<ExecRow>> {
    let mut out = Vec::with_capacity(candidates.len());
    for record in candidates {
        let mut row = ExecRow::default();
        row.projected.reserve(yield_columns.len());
        for (canonical, local) in yield_columns {
            let val = record
                .iter()
                .find(|(k, _)| *k == canonical.as_str())
                .map(|(_, v)| v.clone())
                .unwrap_or_else(EvalValue::null);
            row.set(local, BindingValue::from_eval(val.clone()));
            row.projected.push(val);
        }
        if let Some(pred) = where_clause {
            if !eval_predicate(store, &row, pred, ctx)? {
                continue;
            }
        }
        out.push(row);
    }
    Ok(out)
}

impl Executor {
    fn exec_show_transactions<S: GraphStore>(
        &self,
        store: &S,
        ids: &[PlanExpr],
        yield_columns: &[(String, String)],
        where_clause: Option<&PlanExpr>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let seq = NEXT_TX_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let filter_ids = eval_tx_id_filters(store, ids, ctx)?;
        let tx_id = if store.in_transaction() {
            "graph-tx-explicit".to_owned()
        } else {
            format!("graph-tx-{seq}")
        };
        let mut candidates = vec![[
            ("database", EvalValue::from("graph")),
            ("transactionId", EvalValue::from(tx_id.as_str())),
            ("currentQueryId", EvalValue::from(format!("query-{seq}"))),
            ("status", EvalValue::from("Running")),
            ("startTime", EvalValue::from("1970-01-01T00:00:00Z")),
            ("currentQuery", EvalValue::from("SHOW TRANSACTIONS")),
        ]];
        if !filter_ids.is_empty() {
            candidates.retain(|rec| {
                rec[1]
                    .1
                    .as_str()
                    .is_some_and(|id| filter_ids.iter().any(|f| f == id))
            });
        }
        project_tx_rows(store, candidates, yield_columns, where_clause, ctx)
    }

    fn exec_terminate_transactions<S: GraphStore>(
        &self,
        store: &mut S,
        ids: &[PlanExpr],
        yield_columns: &[(String, String)],
        where_clause: Option<&PlanExpr>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<Vec<ExecRow>> {
        let target_ids = eval_tx_id_filters(store, ids, ctx)?;
        let mut candidates = Vec::with_capacity(target_ids.len());
        for id in target_ids {
            let msg = if id == "graph-tx-explicit" {
                if store.in_transaction() {
                    store.rollback_transaction()?;
                    "Transaction terminated."
                } else {
                    "Transaction not found."
                }
            } else if id.starts_with("graph-tx-") {
                "Transaction terminated."
            } else {
                "Transaction not found."
            };
            candidates.push([
                ("transactionId", EvalValue::from(id)),
                ("username", EvalValue::from("embedded")),
                ("message", EvalValue::from(msg)),
            ]);
        }
        project_tx_rows(store, candidates, yield_columns, where_clause, ctx)
    }
}

pub(crate) fn plan_has_mutations(plan: &PhysicalPlan) -> bool {
    match plan {
        PhysicalPlan::CreateOp { .. }
        | PhysicalPlan::MergeOp { .. }
        | PhysicalPlan::SetOp { .. }
        | PhysicalPlan::RemoveOp { .. }
        | PhysicalPlan::DeleteOp { .. }
        | PhysicalPlan::CreateIndexOp { .. }
        | PhysicalPlan::DropIndexOp { .. }
        | PhysicalPlan::DropNamedIndexOp { .. }
        | PhysicalPlan::CreateConstraintOp { .. }
        | PhysicalPlan::DropConstraintOp { .. }
        | PhysicalPlan::BeginTransactionOp
        | PhysicalPlan::CommitTransactionOp
        | PhysicalPlan::RollbackTransactionOp
        | PhysicalPlan::TerminateTransactionsOp { .. }
        | PhysicalPlan::ForeachOp { .. } => true,

        PhysicalPlan::SingleRow
        | PhysicalPlan::Argument
        | PhysicalPlan::AllNodesScan { .. }
        | PhysicalPlan::LabelScan { .. }
        | PhysicalPlan::MultiLabelScan { .. }
        | PhysicalPlan::PropertyIndexSeek { .. }
        | PhysicalPlan::MultiPropertyIndexSeek { .. }
        | PhysicalPlan::PropertyRangeSeek { .. }
        | PhysicalPlan::ShowOp(_)
        | PhysicalPlan::ShowTransactionsOp { .. } => false,

        PhysicalPlan::Filter { input, .. }
        | PhysicalPlan::PropertyIndexJoin { input, .. }
        | PhysicalPlan::Expand { input, .. }
        | PhysicalPlan::VarLengthExpand { input, .. }
        | PhysicalPlan::ShortestPath { input, .. }
        | PhysicalPlan::BindPath { input, .. }
        | PhysicalPlan::WithProject { input, .. }
        | PhysicalPlan::ResetScope { input, .. }
        | PhysicalPlan::Unwind { input, .. }
        | PhysicalPlan::Project { input, .. }
        | PhysicalPlan::Aggregate { input, .. }
        | PhysicalPlan::Distinct { input }
        | PhysicalPlan::Sort { input, .. }
        | PhysicalPlan::SkipLimit { input, .. } => plan_has_mutations(input),

        PhysicalPlan::CallProcedure { input, mode, .. } => {
            *mode == ProcedureMode::Write || plan_has_mutations(input)
        }

        PhysicalPlan::CartesianProduct { left, right }
        | PhysicalPlan::Union { left, right, .. } => {
            plan_has_mutations(left) || plan_has_mutations(right)
        }
        PhysicalPlan::OptionalMatch { input, inner, .. } => {
            plan_has_mutations(input) || plan_has_mutations(inner)
        }
        PhysicalPlan::CallSubquery {
            input, subquery, ..
        } => plan_has_mutations(input) || plan_has_mutations(subquery),
    }
}

fn plan_needs_implicit_tx(plan: &PhysicalPlan) -> bool {
    match plan {
        PhysicalPlan::MergeOp { .. }
        | PhysicalPlan::SetOp { .. }
        | PhysicalPlan::RemoveOp { .. }
        | PhysicalPlan::DeleteOp { .. }
        | PhysicalPlan::ForeachOp { .. } => true,

        PhysicalPlan::CreateOp { input, patterns } => {
            if plan_needs_implicit_tx(input) {
                return true;
            }
            if patterns.len() != 1 {
                return true;
            }
            let pat = &patterns[0];
            if pat.segments.is_empty() {
                return false;
            }
            if pat.segments.len() == 1
                && !matches!(input.as_ref(), PhysicalPlan::SingleRow)
                && pat.start.labels.is_empty()
                && pat.start.properties.is_empty()
                && pat.segments[0].1.labels.is_empty()
                && pat.segments[0].1.properties.is_empty()
            {
                return false;
            }
            true
        }

        PhysicalPlan::BeginTransactionOp
        | PhysicalPlan::CommitTransactionOp
        | PhysicalPlan::RollbackTransactionOp
        | PhysicalPlan::CreateIndexOp { .. }
        | PhysicalPlan::DropIndexOp { .. }
        | PhysicalPlan::DropNamedIndexOp { .. }
        | PhysicalPlan::CreateConstraintOp { .. }
        | PhysicalPlan::DropConstraintOp { .. }
        | PhysicalPlan::SingleRow
        | PhysicalPlan::Argument
        | PhysicalPlan::AllNodesScan { .. }
        | PhysicalPlan::LabelScan { .. }
        | PhysicalPlan::MultiLabelScan { .. }
        | PhysicalPlan::PropertyIndexSeek { .. }
        | PhysicalPlan::MultiPropertyIndexSeek { .. }
        | PhysicalPlan::PropertyRangeSeek { .. }
        | PhysicalPlan::ShowOp(_)
        | PhysicalPlan::ShowTransactionsOp { .. }
        | PhysicalPlan::TerminateTransactionsOp { .. } => false,

        PhysicalPlan::Filter { input, .. }
        | PhysicalPlan::PropertyIndexJoin { input, .. }
        | PhysicalPlan::Expand { input, .. }
        | PhysicalPlan::VarLengthExpand { input, .. }
        | PhysicalPlan::ShortestPath { input, .. }
        | PhysicalPlan::BindPath { input, .. }
        | PhysicalPlan::WithProject { input, .. }
        | PhysicalPlan::ResetScope { input, .. }
        | PhysicalPlan::Unwind { input, .. }
        | PhysicalPlan::Project { input, .. }
        | PhysicalPlan::Aggregate { input, .. }
        | PhysicalPlan::Distinct { input }
        | PhysicalPlan::Sort { input, .. }
        | PhysicalPlan::SkipLimit { input, .. } => plan_needs_implicit_tx(input),

        PhysicalPlan::CallProcedure {
            input,
            mode,
            manages_own_tx,
            ..
        } => (!*manages_own_tx && *mode == ProcedureMode::Write) || plan_needs_implicit_tx(input),

        PhysicalPlan::CartesianProduct { left, right }
        | PhysicalPlan::Union { left, right, .. } => {
            plan_needs_implicit_tx(left) || plan_needs_implicit_tx(right)
        }
        PhysicalPlan::OptionalMatch { input, inner, .. } => {
            plan_needs_implicit_tx(input) || plan_needs_implicit_tx(inner)
        }
        PhysicalPlan::CallSubquery {
            input, subquery, ..
        } => plan_needs_implicit_tx(input) || plan_needs_implicit_tx(subquery),
    }
}

#[inline]
fn resolve_seek_value<'a>(
    value: &'a PropertyValue,
    value_param: Option<&str>,
    params: &'a QueryParams,
) -> Result<Option<&'a PropertyValue>> {
    let Some(param_name) = value_param else {
        return Ok(Some(value));
    };
    let ev = params
        .get(param_name)
        .ok_or_else(|| GraphError::Execution(format!("missing query parameter: ${param_name}")))?;
    match ev {
        EvalValue::Scalar(pv) if !pv.is_null() => Ok(Some(pv)),
        _ => Ok(None),
    }
}

fn eval_to_index_key<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    value_expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<Option<PropertyValue>> {
    match eval_expr(store, row, value_expr, ctx)? {
        EvalValue::Scalar(PropertyValue::Null) => Ok(None),
        EvalValue::Scalar(pv) => Ok(Some(pv)),
        EvalValue::List(items) => Ok(eval_to_property_value(EvalValue::List(items)).ok()),
        EvalValue::Node(_) | EvalValue::Edge(_) | EvalValue::Path { .. } | EvalValue::Map(_) => {
            Ok(None)
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PropertyIndexJoinSpec<'a> {
    var: &'a str,
    label: &'a str,
    property: &'a str,
    value_expr: &'a PlanExpr,
    early_limit: Option<usize>,
}

fn exec_property_index_join<S: GraphStore>(
    store: &S,
    input_rows: Vec<ExecRow>,
    spec: PropertyIndexJoinSpec<'_>,
    ctx: &mut ExecCtx<'_>,
) -> Result<Vec<ExecRow>> {
    if spec.early_limit == Some(0) {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(input_rows.len());
    'outer: for row in input_rows {
        let Some(prop_val) = eval_to_index_key(store, &row, spec.value_expr, ctx)? else {
            continue;
        };
        let mut matched: Vec<NodeId> = Vec::new();
        store.for_each_node_by_property(spec.label, spec.property, &prop_val, &mut |nid| {
            matched.push(nid);
            if spec
                .early_limit
                .is_some_and(|lim| out.len() + matched.len() >= lim)
            {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        for nid in matched {
            let mut next = row.clone();
            next.set(spec.var, BindingValue::Node(nid));
            out.push(next);
            if spec.early_limit.is_some_and(|lim| out.len() >= lim) {
                break 'outer;
            }
        }
    }
    Ok(out)
}

fn resolve_bound_node_id(row: &ExecRow, var: &str) -> Result<NodeId> {
    match row.get(var) {
        Some(BindingValue::Node(nid)) => Ok(*nid),
        Some(BindingValue::Eval(EvalValue::Node(n))) => Ok(n.id),
        Some(other) => Err(GraphError::TypeError(format!(
            "variable `{var}` is already bound to {}, expected Node",
            other.type_name()
        ))),
        None => Err(GraphError::Execution(format!(
            "unbound node variable `{var}` in batch CREATE"
        ))),
    }
}

// --- Zero-Clone Streaming Aggregation Accumulators & Group Tables ---

#[derive(Debug, Clone, Copy)]
enum NumVal {
    Int(i64),
    Float(f64),
}

impl NumVal {
    #[inline]
    fn as_f64(self) -> f64 {
        match self {
            Self::Int(i) => i as f64,
            Self::Float(f) => f,
        }
    }

    #[inline]
    fn cmp_num(&self, other: &Self) -> Ordering {
        match (*self, *other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(&b),
            (a, b) => a.as_f64().total_cmp(&b.as_f64()),
        }
    }

    #[inline]
    fn to_eval(self) -> EvalValue {
        match self {
            Self::Int(i) => EvalValue::from(i),
            Self::Float(f) => EvalValue::from(f),
        }
    }
}

/// Specialized deduplication set for `COUNT(DISTINCT expr)` avoiding `Node`/`Edge` cloning.
#[derive(Debug)]
enum CountDistinctSet {
    Empty,
    Nodes(FastHashSet<NodeId>),
    Edges(FastHashSet<EdgeId>),
    General(FastHashSet<DistinctKey>),
}

impl CountDistinctSet {
    #[inline]
    fn insert_node(&mut self, id: NodeId) {
        match self {
            Self::Empty => {
                let mut set = FastHashSet::default();
                set.insert(id);
                *self = Self::Nodes(set);
            }
            Self::Nodes(set) => {
                set.insert(id);
            }
            Self::Edges(_) => {
                self.promote_to_general();
                if let Self::General(set) = self {
                    set.insert(DistinctKey::Node(id));
                }
            }
            Self::General(set) => {
                set.insert(DistinctKey::Node(id));
            }
        }
    }

    #[inline]
    fn insert_edge(&mut self, id: EdgeId) {
        match self {
            Self::Empty => {
                let mut set = FastHashSet::default();
                set.insert(id);
                *self = Self::Edges(set);
            }
            Self::Edges(set) => {
                set.insert(id);
            }
            Self::Nodes(_) => {
                self.promote_to_general();
                if let Self::General(set) = self {
                    set.insert(DistinctKey::Edge(id));
                }
            }
            Self::General(set) => {
                set.insert(DistinctKey::Edge(id));
            }
        }
    }

    fn insert_key(&mut self, key: DistinctKey) {
        match key {
            DistinctKey::Node(id) => self.insert_node(id),
            DistinctKey::Edge(id) => self.insert_edge(id),
            other => {
                self.promote_to_general();
                if let Self::General(set) = self {
                    set.insert(other);
                }
            }
        }
    }

    fn promote_to_general(&mut self) {
        let prev = std::mem::replace(self, Self::Empty);
        let general = match prev {
            Self::Empty => FastHashSet::default(),
            Self::Nodes(ns) => ns.into_iter().map(DistinctKey::Node).collect(),
            Self::Edges(es) => es.into_iter().map(DistinctKey::Edge).collect(),
            Self::General(g) => g,
        };
        *self = Self::General(general);
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Nodes(s) => s.len(),
            Self::Edges(s) => s.len(),
            Self::General(s) => s.len(),
        }
    }
}

#[derive(Debug)]
enum AggAccumulator {
    Count(usize),
    CountDistinct(CountDistinctSet),
    Sum {
        int_sum: i64,
        float_sum: f64,
        is_float: bool,
        distinct: Option<HashSet<DistinctKey>>,
    },
    Avg {
        sum: f64,
        count: usize,
        distinct: Option<HashSet<DistinctKey>>,
    },
    Min(Option<EvalValue>),
    Max(Option<EvalValue>),
    Collect {
        items: Vec<EvalValue>,
        distinct: Option<HashSet<DistinctKey>>,
    },
    StDev {
        count: usize,
        mean: f64,
        m2: f64,
        sample: bool,
        distinct: Option<HashSet<DistinctKey>>,
    },
    PercentileDisc {
        values: Vec<NumVal>,
        percentile: Option<Option<f64>>,
        distinct: Option<HashSet<DistinctKey>>,
    },
    PercentileCont {
        values: Vec<f64>,
        percentile: Option<Option<f64>>,
        distinct: Option<HashSet<DistinctKey>>,
    },
}

fn eval_percentile_param<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    expr: &PlanExpr,
    fn_name: &str,
    ctx: &mut ExecCtx<'_>,
) -> Result<Option<f64>> {
    let val = eval_expr(store, row, expr, ctx)?;
    if val.is_null() {
        return Ok(None);
    }
    let p = match val {
        EvalValue::Scalar(PropertyValue::Int(i)) => i as f64,
        EvalValue::Scalar(PropertyValue::Float(f)) => f,
        other => {
            return Err(GraphError::TypeError(format!(
                "{fn_name}() percentile expects Number, got {}",
                other.type_name()
            )));
        }
    };
    if !(0.0..=1.0).contains(&p) {
        return Err(GraphError::Execution(format!(
            "{fn_name}() percentile must be between 0.0 and 1.0, got {p}"
        )));
    }
    Ok(Some(p))
}

impl AggAccumulator {
    fn from_spec(spec: &AggregateExpr) -> Self {
        match spec {
            AggregateExpr::CountStar
            | AggregateExpr::Count {
                distinct: false, ..
            } => Self::Count(0),
            AggregateExpr::Count { distinct: true, .. } => {
                Self::CountDistinct(CountDistinctSet::Empty)
            }
            AggregateExpr::Sum { distinct, .. } => Self::Sum {
                int_sum: 0,
                float_sum: 0.0,
                is_float: false,
                distinct: if *distinct {
                    Some(HashSet::new())
                } else {
                    None
                },
            },
            AggregateExpr::Avg { distinct, .. } => Self::Avg {
                sum: 0.0,
                count: 0,
                distinct: if *distinct {
                    Some(HashSet::new())
                } else {
                    None
                },
            },
            AggregateExpr::Min { .. } => Self::Min(None),
            AggregateExpr::Max { .. } => Self::Max(None),
            AggregateExpr::Collect { distinct, .. } => Self::Collect {
                items: Vec::new(),
                distinct: if *distinct {
                    Some(HashSet::new())
                } else {
                    None
                },
            },
            AggregateExpr::StDev { distinct, .. } => Self::StDev {
                count: 0,
                mean: 0.0,
                m2: 0.0,
                sample: true,
                distinct: if *distinct {
                    Some(HashSet::new())
                } else {
                    None
                },
            },
            AggregateExpr::StDevP { distinct, .. } => Self::StDev {
                count: 0,
                mean: 0.0,
                m2: 0.0,
                sample: false,
                distinct: if *distinct {
                    Some(HashSet::new())
                } else {
                    None
                },
            },
            AggregateExpr::PercentileDisc { distinct, .. } => Self::PercentileDisc {
                values: Vec::new(),
                percentile: None,
                distinct: if *distinct {
                    Some(HashSet::new())
                } else {
                    None
                },
            },
            AggregateExpr::PercentileCont { distinct, .. } => Self::PercentileCont {
                values: Vec::new(),
                percentile: None,
                distinct: if *distinct {
                    Some(HashSet::new())
                } else {
                    None
                },
            },
        }
    }

    fn empty_group_value(spec: &AggregateExpr) -> EvalValue {
        match spec {
            AggregateExpr::CountStar | AggregateExpr::Count { .. } | AggregateExpr::Sum { .. } => {
                EvalValue::from(0_i64)
            }
            AggregateExpr::StDev { .. } | AggregateExpr::StDevP { .. } => EvalValue::from(0.0_f64),
            AggregateExpr::Avg { .. }
            | AggregateExpr::Min { .. }
            | AggregateExpr::Max { .. }
            | AggregateExpr::PercentileDisc { .. }
            | AggregateExpr::PercentileCont { .. } => EvalValue::null(),
            AggregateExpr::Collect { .. } => EvalValue::Scalar(PropertyValue::List(Vec::new())),
        }
    }

    #[inline]
    fn update<S: GraphStore>(
        &mut self,
        store: &S,
        row: &ExecRow,
        spec: &AggregateExpr,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<()> {
        match (self, spec) {
            (Self::Count(c), AggregateExpr::CountStar) => {
                *c += 1;
                Ok(())
            }
            (Self::Count(c), AggregateExpr::Count { expr, .. }) => {
                // Zero-clone fast path for bound Node/Edge/Path/EdgeList/Eval variables!
                if let PlanExpr::Variable(var) = expr {
                    let binding = row.get(var).ok_or_else(|| {
                        GraphError::Execution(format!("unbound variable `{var}`"))
                    })?;
                    match binding {
                        BindingValue::Node(_)
                        | BindingValue::Edge(_)
                        | BindingValue::EdgeList(_)
                        | BindingValue::Path { .. } => {
                            *c += 1;
                        }
                        BindingValue::ParamElem(lid, eidx) => {
                            let is_non_null = ctx
                                .param_lists
                                .get(*lid as usize)
                                .is_some_and(|lr| !lr.is_null_at(*eidx as usize));
                            if is_non_null {
                                *c += 1;
                            }
                        }
                        BindingValue::Eval(v) => {
                            if !v.is_null() {
                                *c += 1;
                            }
                        }
                    }
                    return Ok(());
                }
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    if matches!(borrowed, BorrowedScalar::Ref(_)) {
                        *c += 1;
                    }
                    return Ok(());
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if !v.is_null() {
                    *c += 1;
                }
                Ok(())
            }
            (Self::CountDistinct(set), AggregateExpr::Count { expr, .. }) => {
                // Zero-clone fast path for `COUNT(DISTINCT n)` / `COUNT(DISTINCT r)`!
                if let PlanExpr::Variable(var) = expr {
                    let binding = row.get(var).ok_or_else(|| {
                        GraphError::Execution(format!("unbound variable `{var}`"))
                    })?;
                    match binding {
                        BindingValue::Node(nid) => set.insert_node(*nid),
                        BindingValue::Edge(eid) => set.insert_edge(*eid),
                        BindingValue::EdgeList(eids) => {
                            let keys = eids
                                .iter()
                                .map(|eid| {
                                    DistinctKey::Number(CanonicalNumber::Int(eid.as_u64() as i64))
                                })
                                .collect();
                            set.insert_key(DistinctKey::List(keys));
                        }
                        BindingValue::Path { nodes, edges } => {
                            set.insert_key(DistinctKey::Path(nodes.clone(), edges.clone()));
                        }
                        BindingValue::ParamElem(lid, eidx) => {
                            if let Some(lr) = ctx.param_lists.get(*lid as usize).copied() {
                                match lr {
                                    ParamListRef::Prop(items) => {
                                        if let Some(pv) = items.get(*eidx as usize) {
                                            if !pv.is_null() {
                                                set.insert_key(DistinctKey::from_property(pv));
                                            }
                                        }
                                    }
                                    ParamListRef::Eval(items) => {
                                        if let Some(ev) = items.get(*eidx as usize) {
                                            if !ev.is_null() {
                                                set.insert_key(DistinctKey::from_eval(ev));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        BindingValue::Eval(v) => {
                            if !v.is_null() {
                                set.insert_key(DistinctKey::from_eval(v));
                            }
                        }
                    }
                    return Ok(());
                }
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    if let BorrowedScalar::Ref(pv) = borrowed {
                        set.insert_key(DistinctKey::from_property(pv));
                    }
                    return Ok(());
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if !v.is_null() {
                    set.insert_key(DistinctKey::from_eval(&v));
                }
                Ok(())
            }
            (
                Self::Sum {
                    int_sum,
                    float_sum,
                    is_float,
                    distinct,
                },
                AggregateExpr::Sum { expr, .. },
            ) => {
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    let BorrowedScalar::Ref(pv) = borrowed else {
                        return Ok(());
                    };
                    if let Some(set) = distinct {
                        if !set.insert(DistinctKey::from_property(pv)) {
                            return Ok(());
                        }
                    }
                    return match pv {
                        PropertyValue::Int(i) => {
                            if *is_float {
                                *float_sum += *i as f64;
                            } else {
                                *int_sum = int_sum.checked_add(*i).ok_or_else(|| {
                                    GraphError::Execution("integer overflow in sum()".to_owned())
                                })?;
                            }
                            Ok(())
                        }
                        PropertyValue::Float(f) => {
                            if !*is_float {
                                *float_sum = *int_sum as f64;
                                *is_float = true;
                            }
                            *float_sum += *f;
                            Ok(())
                        }
                        other => Err(GraphError::TypeError(format!(
                            "sum() expects Number, got {}",
                            other.type_name()
                        ))),
                    };
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if v.is_null() {
                    return Ok(());
                }
                if let Some(set) = distinct {
                    if !set.insert(DistinctKey::from_eval(&v)) {
                        return Ok(());
                    }
                }
                match v {
                    EvalValue::Scalar(PropertyValue::Int(i)) => {
                        if *is_float {
                            *float_sum += i as f64;
                        } else {
                            *int_sum = int_sum.checked_add(i).ok_or_else(|| {
                                GraphError::Execution("integer overflow in sum()".to_owned())
                            })?;
                        }
                        Ok(())
                    }
                    EvalValue::Scalar(PropertyValue::Float(f)) => {
                        if !*is_float {
                            *float_sum = *int_sum as f64;
                            *is_float = true;
                        }
                        *float_sum += f;
                        Ok(())
                    }
                    other => Err(GraphError::TypeError(format!(
                        "sum() expects Number, got {}",
                        other.type_name()
                    ))),
                }
            }
            (
                Self::Avg {
                    sum,
                    count,
                    distinct,
                },
                AggregateExpr::Avg { expr, .. },
            ) => {
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    let BorrowedScalar::Ref(pv) = borrowed else {
                        return Ok(());
                    };
                    if let Some(set) = distinct {
                        if !set.insert(DistinctKey::from_property(pv)) {
                            return Ok(());
                        }
                    }
                    let n = match pv {
                        PropertyValue::Int(i) => *i as f64,
                        PropertyValue::Float(f) => *f,
                        other => {
                            return Err(GraphError::TypeError(format!(
                                "avg() expects Number, got {}",
                                other.type_name()
                            )));
                        }
                    };
                    *sum += n;
                    *count += 1;
                    return Ok(());
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if v.is_null() {
                    return Ok(());
                }
                if let Some(set) = distinct {
                    if !set.insert(DistinctKey::from_eval(&v)) {
                        return Ok(());
                    }
                }
                let n = match v {
                    EvalValue::Scalar(PropertyValue::Int(i)) => i as f64,
                    EvalValue::Scalar(PropertyValue::Float(f)) => f,
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "avg() expects Number, got {}",
                            other.type_name()
                        )));
                    }
                };
                *sum += n;
                *count += 1;
                Ok(())
            }
            (Self::Min(cur), AggregateExpr::Min { expr }) => {
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    let BorrowedScalar::Ref(pv) = borrowed else {
                        return Ok(());
                    };
                    let replace = match cur {
                        None => true,
                        Some(EvalValue::Scalar(existing)) => {
                            pv.cmp_order_by(existing) == Ordering::Less
                        }
                        Some(existing) => {
                            EvalValue::Scalar(pv.clone()).cmp_order_by(existing) == Ordering::Less
                        }
                    };
                    if replace {
                        *cur = Some(EvalValue::Scalar(pv.clone()));
                    }
                    return Ok(());
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if !v.is_null() {
                    let replace = match cur {
                        None => true,
                        Some(existing) => v.cmp_order_by(existing) == Ordering::Less,
                    };
                    if replace {
                        *cur = Some(v);
                    }
                }
                Ok(())
            }
            (Self::Max(cur), AggregateExpr::Max { expr }) => {
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    let BorrowedScalar::Ref(pv) = borrowed else {
                        return Ok(());
                    };
                    let replace = match cur {
                        None => true,
                        Some(EvalValue::Scalar(existing)) => {
                            pv.cmp_order_by(existing) == Ordering::Greater
                        }
                        Some(existing) => {
                            EvalValue::Scalar(pv.clone()).cmp_order_by(existing)
                                == Ordering::Greater
                        }
                    };
                    if replace {
                        *cur = Some(EvalValue::Scalar(pv.clone()));
                    }
                    return Ok(());
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if !v.is_null() {
                    let replace = match cur {
                        None => true,
                        Some(existing) => v.cmp_order_by(existing) == Ordering::Greater,
                    };
                    if replace {
                        *cur = Some(v);
                    }
                }
                Ok(())
            }
            (Self::Collect { items, distinct }, AggregateExpr::Collect { expr, .. }) => {
                let v = eval_expr(store, row, expr, ctx)?;
                if v.is_null() {
                    return Ok(());
                }
                if let Some(set) = distinct {
                    if !set.insert(DistinctKey::from_eval(&v)) {
                        return Ok(());
                    }
                }
                items.push(v);
                Ok(())
            }
            (
                Self::StDev {
                    count,
                    mean,
                    m2,
                    sample,
                    distinct,
                },
                AggregateExpr::StDev { expr, .. } | AggregateExpr::StDevP { expr, .. },
            ) => {
                let fn_name = if *sample { "stDev" } else { "stDevP" };
                let x = if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    let BorrowedScalar::Ref(pv) = borrowed else {
                        return Ok(());
                    };
                    if let Some(set) = distinct {
                        if !set.insert(DistinctKey::from_property(pv)) {
                            return Ok(());
                        }
                    }
                    match pv {
                        PropertyValue::Int(i) => *i as f64,
                        PropertyValue::Float(f) => *f,
                        other => {
                            return Err(GraphError::TypeError(format!(
                                "{fn_name}() expects Number, got {}",
                                other.type_name()
                            )));
                        }
                    }
                } else {
                    let v = eval_expr(store, row, expr, ctx)?;
                    if v.is_null() {
                        return Ok(());
                    }
                    if let Some(set) = distinct {
                        if !set.insert(DistinctKey::from_eval(&v)) {
                            return Ok(());
                        }
                    }
                    match v {
                        EvalValue::Scalar(PropertyValue::Int(i)) => i as f64,
                        EvalValue::Scalar(PropertyValue::Float(f)) => f,
                        other => {
                            return Err(GraphError::TypeError(format!(
                                "{fn_name}() expects Number, got {}",
                                other.type_name()
                            )));
                        }
                    }
                };
                *count += 1;
                let delta = x - *mean;
                *mean += delta / (*count as f64);
                let delta2 = x - *mean;
                *m2 += delta * delta2;
                Ok(())
            }
            (
                Self::PercentileDisc {
                    values,
                    percentile,
                    distinct,
                },
                AggregateExpr::PercentileDisc {
                    expr,
                    percentile: p_expr,
                    ..
                },
            ) => {
                if percentile.is_none() {
                    *percentile = Some(eval_percentile_param(
                        store,
                        row,
                        p_expr,
                        "percentileDisc",
                        ctx,
                    )?);
                }
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    let BorrowedScalar::Ref(pv) = borrowed else {
                        return Ok(());
                    };
                    if let Some(set) = distinct {
                        if !set.insert(DistinctKey::from_property(pv)) {
                            return Ok(());
                        }
                    }
                    let num = match pv {
                        PropertyValue::Int(i) => NumVal::Int(*i),
                        PropertyValue::Float(f) => NumVal::Float(*f),
                        other => {
                            return Err(GraphError::TypeError(format!(
                                "percentileDisc() expects Number, got {}",
                                other.type_name()
                            )));
                        }
                    };
                    values.push(num);
                    return Ok(());
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if v.is_null() {
                    return Ok(());
                }
                if let Some(set) = distinct {
                    if !set.insert(DistinctKey::from_eval(&v)) {
                        return Ok(());
                    }
                }
                let num = match v {
                    EvalValue::Scalar(PropertyValue::Int(i)) => NumVal::Int(i),
                    EvalValue::Scalar(PropertyValue::Float(f)) => NumVal::Float(f),
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "percentileDisc() expects Number, got {}",
                            other.type_name()
                        )));
                    }
                };
                values.push(num);
                Ok(())
            }
            (
                Self::PercentileCont {
                    values,
                    percentile,
                    distinct,
                },
                AggregateExpr::PercentileCont {
                    expr,
                    percentile: p_expr,
                    ..
                },
            ) => {
                if percentile.is_none() {
                    *percentile = Some(eval_percentile_param(
                        store,
                        row,
                        p_expr,
                        "percentileCont",
                        ctx,
                    )?);
                }
                if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                    let BorrowedScalar::Ref(pv) = borrowed else {
                        return Ok(());
                    };
                    if let Some(set) = distinct {
                        if !set.insert(DistinctKey::from_property(pv)) {
                            return Ok(());
                        }
                    }
                    let num = match pv {
                        PropertyValue::Int(i) => *i as f64,
                        PropertyValue::Float(f) => *f,
                        other => {
                            return Err(GraphError::TypeError(format!(
                                "percentileCont() expects Number, got {}",
                                other.type_name()
                            )));
                        }
                    };
                    values.push(num);
                    return Ok(());
                }
                let v = eval_expr(store, row, expr, ctx)?;
                if v.is_null() {
                    return Ok(());
                }
                if let Some(set) = distinct {
                    if !set.insert(DistinctKey::from_eval(&v)) {
                        return Ok(());
                    }
                }
                let num = match v {
                    EvalValue::Scalar(PropertyValue::Int(i)) => i as f64,
                    EvalValue::Scalar(PropertyValue::Float(f)) => f,
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "percentileCont() expects Number, got {}",
                            other.type_name()
                        )));
                    }
                };
                values.push(num);
                Ok(())
            }
            _ => Err(GraphError::Execution(
                "internal error: aggregate accumulator mismatch".to_owned(),
            )),
        }
    }

    fn finish(self) -> EvalValue {
        match self {
            Self::Count(c) => EvalValue::from(c as i64),
            Self::CountDistinct(set) => EvalValue::from(set.len() as i64),
            Self::Sum {
                int_sum,
                float_sum,
                is_float,
                ..
            } => {
                if is_float {
                    EvalValue::from(float_sum)
                } else {
                    EvalValue::from(int_sum)
                }
            }
            Self::Avg { sum, count, .. } => {
                if count == 0 {
                    EvalValue::null()
                } else {
                    EvalValue::from(sum / count as f64)
                }
            }
            Self::Min(cur) | Self::Max(cur) => cur.unwrap_or_else(EvalValue::null),
            Self::Collect { items, .. } => EvalValue::from_list(items),
            Self::StDev {
                count, m2, sample, ..
            } => {
                if count <= 1 {
                    EvalValue::from(0.0_f64)
                } else {
                    let denom = if sample {
                        (count - 1) as f64
                    } else {
                        count as f64
                    };
                    EvalValue::from((m2 / denom).max(0.0).sqrt())
                }
            }
            Self::PercentileDisc {
                mut values,
                percentile,
                ..
            } => {
                let Some(Some(p)) = percentile else {
                    return EvalValue::null();
                };
                if values.is_empty() {
                    return EvalValue::null();
                }
                values.sort_by(NumVal::cmp_num);
                let n = values.len();
                let idx = if p == 0.0 {
                    0
                } else {
                    ((p * n as f64).ceil() as usize)
                        .saturating_sub(1)
                        .min(n - 1)
                };
                values[idx].to_eval()
            }
            Self::PercentileCont {
                mut values,
                percentile,
                ..
            } => {
                let Some(Some(p)) = percentile else {
                    return EvalValue::null();
                };
                if values.is_empty() {
                    return EvalValue::null();
                }
                values.sort_by(f64::total_cmp);
                let n = values.len();
                if n == 1 {
                    return EvalValue::from(values[0]);
                }
                let pos = p * (n - 1) as f64;
                let lo = (pos.floor() as usize).min(n - 1);
                let hi = (pos.ceil() as usize).min(n - 1);
                let frac = pos - (lo as f64);
                EvalValue::from(values[lo] + frac * (values[hi] - values[lo]))
            }
        }
    }
}

/// Specialized group-key table eliminating `Vec<DistinctKey>` and `String`/`Node` allocations
/// on the hot aggregation path, plus a 1-entry `(NodeId, group_idx)` temporal-locality cache
/// exploiting consecutive neighbor streams from `Expand`.
enum GroupKeyStore {
    NoGroup {
        accs: Vec<AggAccumulator>,
    },
    SingleKey {
        int_map: FastHashMap<i64, usize>,
        str_map: FastHashMap<String, usize>,
        node_map: FastHashMap<NodeId, usize>,
        other_map: FastHashMap<DistinctKey, usize>,
        last_node_group: Option<(NodeId, usize)>,
        values: Vec<BindingValue>,
        accs: Vec<Vec<AggAccumulator>>,
    },
    MultiKey {
        index: FastHashMap<Vec<DistinctKey>, usize>,
        scratch_key: Vec<DistinctKey>,
        values: Vec<Vec<BindingValue>>,
        accs: Vec<Vec<AggAccumulator>>,
    },
}

struct AggregateState<'a> {
    group_by: &'a [(String, PlanExpr)],
    aggregates: &'a [(String, AggregateExpr)],
    store: GroupKeyStore,
    saw_any_row: bool,
}

impl<'a> AggregateState<'a> {
    fn new(group_by: &'a [(String, PlanExpr)], aggregates: &'a [(String, AggregateExpr)]) -> Self {
        let store = match group_by.len() {
            0 => GroupKeyStore::NoGroup {
                accs: aggregates
                    .iter()
                    .map(|(_, agg)| AggAccumulator::from_spec(agg))
                    .collect(),
            },
            1 => GroupKeyStore::SingleKey {
                int_map: FastHashMap::default(),
                str_map: FastHashMap::default(),
                node_map: FastHashMap::default(),
                other_map: FastHashMap::default(),
                last_node_group: None,
                values: Vec::new(),
                accs: Vec::new(),
            },
            n => GroupKeyStore::MultiKey {
                index: FastHashMap::default(),
                scratch_key: Vec::with_capacity(n),
                values: Vec::new(),
                accs: Vec::new(),
            },
        };
        Self {
            group_by,
            aggregates,
            store,
            saw_any_row: false,
        }
    }

    #[inline]
    fn accumulate<S: GraphStore>(
        &mut self,
        store: &S,
        row: &ExecRow,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<()> {
        self.saw_any_row = true;

        match &mut self.store {
            GroupKeyStore::NoGroup { accs } => {
                for (agg_idx, (_name, agg)) in self.aggregates.iter().enumerate() {
                    accs[agg_idx].update(store, row, agg, ctx)?;
                }
                Ok(())
            }

            GroupKeyStore::SingleKey {
                int_map,
                str_map,
                node_map,
                other_map,
                last_node_group,
                values,
                accs,
            } => {
                let key_expr = &self.group_by[0].1;
                let g_idx = if let PlanExpr::Property { expr: target, key } = key_expr {
                    if let PlanExpr::Variable(var) = target.as_ref() {
                        if let Some(BindingValue::Node(nid)) = row.get(var) {
                            let nid = *nid;
                            if let Some((prev_nid, prev_idx)) = *last_node_group {
                                if prev_nid == nid {
                                    let row_accs = &mut accs[prev_idx];
                                    for (agg_idx, (_name, agg)) in
                                        self.aggregates.iter().enumerate()
                                    {
                                        row_accs[agg_idx].update(store, row, agg, ctx)?;
                                    }
                                    return Ok(());
                                }
                            }
                            let node = store.get_node(nid).ok_or(GraphError::NodeNotFound(nid))?;
                            let pv = node.property(key).unwrap_or(&PropertyValue::Null);
                            let idx = lookup_or_insert_single_scalar(
                                pv,
                                int_map,
                                str_map,
                                other_map,
                                values,
                                accs,
                                self.aggregates,
                            );
                            *last_node_group = Some((nid, idx));
                            idx
                        } else if let Some(borrowed) =
                            try_borrow_scalar(store, row, key_expr, ctx.params)?
                        {
                            match borrowed {
                                BorrowedScalar::Null => lookup_or_insert_single_scalar(
                                    &PropertyValue::Null,
                                    int_map,
                                    str_map,
                                    other_map,
                                    values,
                                    accs,
                                    self.aggregates,
                                ),
                                BorrowedScalar::Ref(pv) => lookup_or_insert_single_scalar(
                                    pv,
                                    int_map,
                                    str_map,
                                    other_map,
                                    values,
                                    accs,
                                    self.aggregates,
                                ),
                            }
                        } else {
                            resolve_general_single_key(
                                store,
                                row,
                                key_expr,
                                ctx,
                                int_map,
                                str_map,
                                node_map,
                                other_map,
                                values,
                                accs,
                                self.aggregates,
                            )?
                        }
                    } else {
                        resolve_general_single_key(
                            store,
                            row,
                            key_expr,
                            ctx,
                            int_map,
                            str_map,
                            node_map,
                            other_map,
                            values,
                            accs,
                            self.aggregates,
                        )?
                    }
                } else if let PlanExpr::Variable(var) = key_expr {
                    let binding = row.get(var).ok_or_else(|| {
                        GraphError::Execution(format!("unbound variable `{var}`"))
                    })?;
                    match binding {
                        BindingValue::Node(nid) => {
                            let nid = *nid;
                            if let Some((prev_nid, prev_idx)) = *last_node_group {
                                if prev_nid == nid {
                                    let row_accs = &mut accs[prev_idx];
                                    for (agg_idx, (_name, agg)) in
                                        self.aggregates.iter().enumerate()
                                    {
                                        row_accs[agg_idx].update(store, row, agg, ctx)?;
                                    }
                                    return Ok(());
                                }
                            }
                            let idx = if let Some(&idx) = node_map.get(&nid) {
                                idx
                            } else {
                                let idx = values.len();
                                node_map.insert(nid, idx);
                                values.push(BindingValue::Node(nid));
                                accs.push(
                                    self.aggregates
                                        .iter()
                                        .map(|(_, agg)| AggAccumulator::from_spec(agg))
                                        .collect(),
                                );
                                idx
                            };
                            *last_node_group = Some((nid, idx));
                            idx
                        }
                        BindingValue::Eval(EvalValue::Scalar(pv)) => {
                            lookup_or_insert_single_scalar(
                                pv,
                                int_map,
                                str_map,
                                other_map,
                                values,
                                accs,
                                self.aggregates,
                            )
                        }
                        other => {
                            let eval_v = materialize_binding(store, other, ctx)?;
                            let dk = DistinctKey::from_eval(&eval_v);
                            if let Some(&idx) = other_map.get(&dk) {
                                idx
                            } else {
                                let idx = values.len();
                                other_map.insert(dk, idx);
                                values.push(other.clone());
                                accs.push(
                                    self.aggregates
                                        .iter()
                                        .map(|(_, agg)| AggAccumulator::from_spec(agg))
                                        .collect(),
                                );
                                idx
                            }
                        }
                    }
                } else if let Some(borrowed) = try_borrow_scalar(store, row, key_expr, ctx.params)?
                {
                    match borrowed {
                        BorrowedScalar::Null => lookup_or_insert_single_scalar(
                            &PropertyValue::Null,
                            int_map,
                            str_map,
                            other_map,
                            values,
                            accs,
                            self.aggregates,
                        ),
                        BorrowedScalar::Ref(pv) => lookup_or_insert_single_scalar(
                            pv,
                            int_map,
                            str_map,
                            other_map,
                            values,
                            accs,
                            self.aggregates,
                        ),
                    }
                } else {
                    resolve_general_single_key(
                        store,
                        row,
                        key_expr,
                        ctx,
                        int_map,
                        str_map,
                        node_map,
                        other_map,
                        values,
                        accs,
                        self.aggregates,
                    )?
                };

                let row_accs = &mut accs[g_idx];
                for (agg_idx, (_name, agg)) in self.aggregates.iter().enumerate() {
                    row_accs[agg_idx].update(store, row, agg, ctx)?;
                }
                Ok(())
            }

            GroupKeyStore::MultiKey {
                index,
                scratch_key,
                values,
                accs,
            } => {
                scratch_key.clear();
                for (_name, expr) in self.group_by {
                    if let PlanExpr::Variable(var) = expr {
                        if let Some(binding) = row.get(var) {
                            match binding {
                                BindingValue::Node(nid) => {
                                    scratch_key.push(DistinctKey::Node(*nid));
                                    continue;
                                }
                                BindingValue::Edge(eid) => {
                                    scratch_key.push(DistinctKey::Edge(*eid));
                                    continue;
                                }
                                BindingValue::Eval(v) => {
                                    scratch_key.push(DistinctKey::from_eval(v));
                                    continue;
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(borrowed) = try_borrow_scalar(store, row, expr, ctx.params)? {
                        match borrowed {
                            BorrowedScalar::Null => scratch_key.push(DistinctKey::Null),
                            BorrowedScalar::Ref(pv) => {
                                scratch_key.push(DistinctKey::from_property(pv));
                            }
                        }
                    } else {
                        let v = eval_expr(store, row, expr, ctx)?;
                        scratch_key.push(DistinctKey::from_eval(&v));
                    }
                }

                let g_idx = if let Some(&idx) = index.get(scratch_key.as_slice()) {
                    idx
                } else {
                    let mut binding_keys = Vec::with_capacity(self.group_by.len());
                    for (_name, expr) in self.group_by {
                        if let PlanExpr::Variable(var) = expr {
                            if let Some(binding) = row.get(var) {
                                binding_keys.push(binding.clone());
                                continue;
                            }
                        }
                        let v = eval_expr(store, row, expr, ctx)?;
                        binding_keys.push(BindingValue::from_eval(v));
                    }
                    let idx = values.len();
                    index.insert(scratch_key.clone(), idx);
                    values.push(binding_keys);
                    accs.push(
                        self.aggregates
                            .iter()
                            .map(|(_, agg)| AggAccumulator::from_spec(agg))
                            .collect(),
                    );
                    idx
                };

                let row_accs = &mut accs[g_idx];
                for (agg_idx, (_name, agg)) in self.aggregates.iter().enumerate() {
                    row_accs[agg_idx].update(store, row, agg, ctx)?;
                }
                Ok(())
            }
        }
    }

    fn finish(self) -> Vec<ExecRow> {
        if !self.saw_any_row {
            if self.group_by.is_empty() {
                let mut row = ExecRow::with_capacity(self.aggregates.len());
                for (name, agg) in self.aggregates {
                    row.set(
                        name,
                        BindingValue::from_eval(AggAccumulator::empty_group_value(agg)),
                    );
                }
                return vec![row];
            }
            return Vec::new();
        }

        match self.store {
            GroupKeyStore::NoGroup { accs } => {
                let mut row = ExecRow::with_capacity(self.aggregates.len());
                for ((name, _), acc) in self.aggregates.iter().zip(accs) {
                    row.set(name, BindingValue::from_eval(acc.finish()));
                }
                vec![row]
            }
            GroupKeyStore::SingleKey { values, accs, .. } => {
                let grp_name = &self.group_by[0].0;
                let mut out = Vec::with_capacity(values.len());
                for (key_binding, row_accs) in values.into_iter().zip(accs) {
                    let mut row = ExecRow::with_capacity(1 + self.aggregates.len());
                    row.set(grp_name, key_binding);
                    for ((name, _), acc) in self.aggregates.iter().zip(row_accs) {
                        row.set(name, BindingValue::from_eval(acc.finish()));
                    }
                    out.push(row);
                }
                out
            }
            GroupKeyStore::MultiKey { values, accs, .. } => {
                let mut out = Vec::with_capacity(values.len());
                for (keys, row_accs) in values.into_iter().zip(accs) {
                    let mut row =
                        ExecRow::with_capacity(self.group_by.len() + self.aggregates.len());
                    for ((name, _), binding) in self.group_by.iter().zip(keys) {
                        row.set(name, binding);
                    }
                    for ((name, _), acc) in self.aggregates.iter().zip(row_accs) {
                        row.set(name, BindingValue::from_eval(acc.finish()));
                    }
                    out.push(row);
                }
                out
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_general_single_key<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    key_expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
    int_map: &mut FastHashMap<i64, usize>,
    str_map: &mut FastHashMap<String, usize>,
    node_map: &mut FastHashMap<NodeId, usize>,
    other_map: &mut FastHashMap<DistinctKey, usize>,
    values: &mut Vec<BindingValue>,
    accs: &mut Vec<Vec<AggAccumulator>>,
    aggregates: &[(String, AggregateExpr)],
) -> Result<usize> {
    let eval_v = eval_expr(store, row, key_expr, ctx)?;
    match &eval_v {
        EvalValue::Scalar(pv) => Ok(lookup_or_insert_single_scalar(
            pv, int_map, str_map, other_map, values, accs, aggregates,
        )),
        EvalValue::Node(n) => {
            let nid = n.id;
            if let Some(&idx) = node_map.get(&nid) {
                Ok(idx)
            } else {
                let idx = values.len();
                node_map.insert(nid, idx);
                values.push(BindingValue::Node(nid));
                accs.push(
                    aggregates
                        .iter()
                        .map(|(_, agg)| AggAccumulator::from_spec(agg))
                        .collect(),
                );
                Ok(idx)
            }
        }
        _ => {
            let dk = DistinctKey::from_eval(&eval_v);
            if let Some(&idx) = other_map.get(&dk) {
                Ok(idx)
            } else {
                let idx = values.len();
                other_map.insert(dk, idx);
                values.push(BindingValue::from_eval(eval_v));
                accs.push(
                    aggregates
                        .iter()
                        .map(|(_, agg)| AggAccumulator::from_spec(agg))
                        .collect(),
                );
                Ok(idx)
            }
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn lookup_or_insert_single_scalar(
    pv: &PropertyValue,
    int_map: &mut FastHashMap<i64, usize>,
    str_map: &mut FastHashMap<String, usize>,
    other_map: &mut FastHashMap<DistinctKey, usize>,
    values: &mut Vec<BindingValue>,
    accs: &mut Vec<Vec<AggAccumulator>>,
    aggregates: &[(String, AggregateExpr)],
) -> usize {
    match pv {
        PropertyValue::Int(i) => {
            if let Some(&idx) = int_map.get(i) {
                return idx;
            }
            let idx = values.len();
            int_map.insert(*i, idx);
            values.push(BindingValue::Eval(EvalValue::from(*i)));
            accs.push(
                aggregates
                    .iter()
                    .map(|(_, agg)| AggAccumulator::from_spec(agg))
                    .collect(),
            );
            idx
        }
        PropertyValue::Float(f) => match canonical_float(*f) {
            CanonicalNumber::Int(i) => {
                if let Some(&idx) = int_map.get(&i) {
                    return idx;
                }
                let idx = values.len();
                int_map.insert(i, idx);
                values.push(BindingValue::Eval(EvalValue::from(*f)));
                accs.push(
                    aggregates
                        .iter()
                        .map(|(_, agg)| AggAccumulator::from_spec(agg))
                        .collect(),
                );
                idx
            }
            CanonicalNumber::FloatBits(bits) => {
                let dk = DistinctKey::Number(CanonicalNumber::FloatBits(bits));
                if let Some(&idx) = other_map.get(&dk) {
                    return idx;
                }
                let idx = values.len();
                other_map.insert(dk, idx);
                values.push(BindingValue::Eval(EvalValue::from(*f)));
                accs.push(
                    aggregates
                        .iter()
                        .map(|(_, agg)| AggAccumulator::from_spec(agg))
                        .collect(),
                );
                idx
            }
        },
        PropertyValue::String(s) => {
            if let Some(&idx) = str_map.get(s.as_str()) {
                return idx;
            }
            let idx = values.len();
            str_map.insert(s.clone(), idx);
            values.push(BindingValue::Eval(EvalValue::from(s.clone())));
            accs.push(
                aggregates
                    .iter()
                    .map(|(_, agg)| AggAccumulator::from_spec(agg))
                    .collect(),
            );
            idx
        }
        other => {
            let dk = DistinctKey::from_property(other);
            if let Some(&idx) = other_map.get(&dk) {
                return idx;
            }
            let idx = values.len();
            other_map.insert(dk, idx);
            values.push(BindingValue::Eval(EvalValue::Scalar(other.clone())));
            accs.push(
                aggregates
                    .iter()
                    .map(|(_, agg)| AggAccumulator::from_spec(agg))
                    .collect(),
            );
            idx
        }
    }
}

// --- Execution Profiling (`PROFILE <query>`) ---

#[derive(Debug, Clone)]
struct ProfileNode {
    label: String,
    rows: usize,
    elapsed_us: u64,
    children: Vec<ProfileNode>,
}

impl ProfileNode {
    fn new(label: String, rows: usize, elapsed_us: u64, children: Vec<ProfileNode>) -> Self {
        Self {
            label,
            rows,
            elapsed_us,
            children,
        }
    }

    fn zero_skeleton(plan: &PhysicalPlan) -> Self {
        let label = plan.operator_summary();
        let children = match plan {
            PhysicalPlan::SingleRow
            | PhysicalPlan::Argument
            | PhysicalPlan::AllNodesScan { .. }
            | PhysicalPlan::LabelScan { .. }
            | PhysicalPlan::MultiLabelScan { .. }
            | PhysicalPlan::PropertyIndexSeek { .. }
            | PhysicalPlan::MultiPropertyIndexSeek { .. }
            | PhysicalPlan::PropertyRangeSeek { .. }
            | PhysicalPlan::CreateIndexOp { .. }
            | PhysicalPlan::DropIndexOp { .. }
            | PhysicalPlan::DropNamedIndexOp { .. }
            | PhysicalPlan::CreateConstraintOp { .. }
            | PhysicalPlan::DropConstraintOp { .. }
            | PhysicalPlan::ShowOp(_)
            | PhysicalPlan::ShowTransactionsOp { .. }
            | PhysicalPlan::TerminateTransactionsOp { .. }
            | PhysicalPlan::BeginTransactionOp
            | PhysicalPlan::CommitTransactionOp
            | PhysicalPlan::RollbackTransactionOp => Vec::new(),

            PhysicalPlan::Filter { input, .. }
            | PhysicalPlan::PropertyIndexJoin { input, .. }
            | PhysicalPlan::Expand { input, .. }
            | PhysicalPlan::VarLengthExpand { input, .. }
            | PhysicalPlan::ShortestPath { input, .. }
            | PhysicalPlan::BindPath { input, .. }
            | PhysicalPlan::WithProject { input, .. }
            | PhysicalPlan::ResetScope { input, .. }
            | PhysicalPlan::Unwind { input, .. }
            | PhysicalPlan::CreateOp { input, .. }
            | PhysicalPlan::SetOp { input, .. }
            | PhysicalPlan::RemoveOp { input, .. }
            | PhysicalPlan::DeleteOp { input, .. }
            | PhysicalPlan::CallProcedure { input, .. }
            | PhysicalPlan::Project { input, .. }
            | PhysicalPlan::Aggregate { input, .. }
            | PhysicalPlan::Distinct { input }
            | PhysicalPlan::Sort { input, .. }
            | PhysicalPlan::SkipLimit { input, .. } => vec![Self::zero_skeleton(input)],

            PhysicalPlan::CartesianProduct { left, right }
            | PhysicalPlan::Union { left, right, .. } => {
                vec![Self::zero_skeleton(left), Self::zero_skeleton(right)]
            }
            PhysicalPlan::OptionalMatch { input, inner, .. } => {
                vec![Self::zero_skeleton(input), Self::zero_skeleton(inner)]
            }
            PhysicalPlan::MergeOp {
                input, match_plan, ..
            } => vec![Self::zero_skeleton(input), Self::zero_skeleton(match_plan)],
            PhysicalPlan::ForeachOp { input, body, .. } => {
                vec![Self::zero_skeleton(input), Self::zero_skeleton(body)]
            }
            PhysicalPlan::CallSubquery {
                input, subquery, ..
            } => vec![Self::zero_skeleton(input), Self::zero_skeleton(subquery)],
        };
        Self {
            label,
            rows: 0,
            elapsed_us: 0,
            children,
        }
    }

    fn merge(&mut self, other: Self) {
        self.rows = self.rows.saturating_add(other.rows);
        self.elapsed_us = self.elapsed_us.saturating_add(other.elapsed_us);
        for (a, b) in self.children.iter_mut().zip(other.children) {
            a.merge(b);
        }
    }

    fn format(&self) -> String {
        let mut out = String::new();
        self.write_formatted(&mut out, 0);
        if out.ends_with('\n') {
            out.pop();
        }
        out
    }

    fn write_formatted(&self, out: &mut String, depth: usize) {
        let indent = "  ".repeat(depth);
        out.push_str(&format!(
            "{indent}{}  [rows={}, elapsed_us={}]\n",
            self.label, self.rows, self.elapsed_us
        ));
        for child in &self.children {
            child.write_formatted(out, depth + 1);
        }
    }
}

impl Executor {
    fn eval_readonly_plan_profiled<S: GraphStore>(
        &self,
        store: &S,
        plan: &PhysicalPlan,
        arg: Option<&ExecRow>,
        ctx: &mut ExecCtx<'_>,
    ) -> Result<(Vec<ExecRow>, ProfileNode)> {
        let label = plan.operator_summary();
        match plan {
            PhysicalPlan::SingleRow
            | PhysicalPlan::Argument
            | PhysicalPlan::AllNodesScan { .. }
            | PhysicalPlan::LabelScan { .. }
            | PhysicalPlan::MultiLabelScan { .. }
            | PhysicalPlan::PropertyIndexSeek { .. }
            | PhysicalPlan::MultiPropertyIndexSeek { .. }
            | PhysicalPlan::PropertyRangeSeek { .. } => {
                let start = Instant::now();
                let rows = self.materialize_streamable(store, plan, arg, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, rows.len(), elapsed_us, Vec::new());
                Ok((rows, prof))
            }
            PhysicalPlan::Filter {
                input,
                predicate,
                early_limit,
            } => {
                let (input_rows, in_prof) =
                    self.eval_readonly_plan_profiled(store, input, arg, ctx)?;
                let start = Instant::now();
                let mut out = Vec::new();
                if *early_limit != Some(0) {
                    out.reserve(input_rows.len());
                    for row in input_rows {
                        if eval_expr(store, &row, predicate, ctx)?.as_bool() == Some(true) {
                            out.push(row);
                            if early_limit.is_some_and(|lim| out.len() >= lim) {
                                break;
                            }
                        }
                    }
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }
            PhysicalPlan::PropertyIndexJoin {
                input,
                var,
                label: prop_label,
                property,
                value_expr,
                early_limit,
            } => {
                let (input_rows, in_prof) =
                    self.eval_readonly_plan_profiled(store, input, arg, ctx)?;
                let start = Instant::now();
                let out = exec_property_index_join(
                    store,
                    input_rows,
                    PropertyIndexJoinSpec {
                        var,
                        label: prop_label,
                        property,
                        value_expr,
                        early_limit: *early_limit,
                    },
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }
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
            } => {
                let (input_rows, in_prof) =
                    self.eval_readonly_plan_profiled(store, input, arg, ctx)?;
                let start = Instant::now();
                let out = self.exec_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_var.as_deref(),
                    *direction,
                    rel_types,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }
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
            } => {
                let (input_rows, in_prof) =
                    self.eval_readonly_plan_profiled(store, input, arg, ctx)?;
                let start = Instant::now();
                let out = self.exec_var_length_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }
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
            } => {
                let (input_rows, in_prof) =
                    self.eval_readonly_plan_profiled(store, input, arg, ctx)?;
                let start = Instant::now();
                let out = self.exec_shortest_path(
                    store,
                    input_rows,
                    *mode,
                    from_var,
                    to_var,
                    path_var.as_deref(),
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }
            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                let (input_rows, in_prof) =
                    self.eval_readonly_plan_profiled(store, input, arg, ctx)?;
                let start = Instant::now();
                let out = self.exec_bind_path(store, input_rows, path_var, start_var, segments)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }
            PhysicalPlan::Unwind {
                input,
                expr,
                alias,
                early_limit,
            } => {
                let (input_rows, in_prof) =
                    self.eval_readonly_plan_profiled(store, input, arg, ctx)?;
                let start = Instant::now();
                let out = exec_unwind(store, input_rows, expr, alias, *early_limit, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }
            PhysicalPlan::CartesianProduct { left, right } => {
                let (left_rows, left_prof) =
                    self.eval_readonly_plan_profiled(store, left, arg, ctx)?;
                let (right_rows, right_prof) = if left_rows.is_empty() {
                    (Vec::new(), ProfileNode::zero_skeleton(right))
                } else {
                    self.eval_readonly_plan_profiled(store, right, arg, ctx)?
                };
                let start = Instant::now();
                let out = if left_rows.is_empty() || right_rows.is_empty() {
                    Vec::new()
                } else {
                    join_cartesian(left_rows, right_rows)
                };
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof =
                    ProfileNode::new(label, out.len(), elapsed_us, vec![left_prof, right_prof]);
                Ok((out, prof))
            }
            _ => Err(GraphError::Execution(
                "unsupported operator inside read-only subplan".to_owned(),
            )),
        }
    }

    fn eval_plan_profiled<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        arg: Option<&ExecRow>,
        ctx: &mut ExecCtx<'_>,
        stats: &mut ExecutionStats,
    ) -> Result<(Vec<ExecRow>, ProfileNode)> {
        let label = plan.operator_summary();
        match plan {
            PhysicalPlan::SingleRow
            | PhysicalPlan::Argument
            | PhysicalPlan::AllNodesScan { .. }
            | PhysicalPlan::LabelScan { .. }
            | PhysicalPlan::MultiLabelScan { .. }
            | PhysicalPlan::PropertyIndexSeek { .. }
            | PhysicalPlan::MultiPropertyIndexSeek { .. }
            | PhysicalPlan::PropertyRangeSeek { .. } => {
                let start = Instant::now();
                let rows = self.materialize_streamable(store, plan, arg, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, rows.len(), elapsed_us, Vec::new());
                Ok((rows, prof))
            }

            PhysicalPlan::Filter {
                input,
                predicate,
                early_limit,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let mut out = Vec::new();
                if *early_limit != Some(0) {
                    out.reserve(input_rows.len());
                    for row in input_rows {
                        if eval_expr(store, &row, predicate, ctx)?.as_bool() == Some(true) {
                            out.push(row);
                            if early_limit.is_some_and(|lim| out.len() >= lim) {
                                break;
                            }
                        }
                    }
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::PropertyIndexJoin {
                input,
                var,
                label: prop_label,
                property,
                value_expr,
                early_limit,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = exec_property_index_join(
                    store,
                    input_rows,
                    PropertyIndexJoinSpec {
                        var,
                        label: prop_label,
                        property,
                        value_expr,
                        early_limit: *early_limit,
                    },
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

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
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_var.as_deref(),
                    *direction,
                    rel_types,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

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
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_var_length_expand(
                    store,
                    input_rows,
                    from_var,
                    to_var,
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    to_labels,
                    *target_bound,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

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
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_shortest_path(
                    store,
                    input_rows,
                    *mode,
                    from_var,
                    to_var,
                    path_var.as_deref(),
                    edge_list_var.as_deref(),
                    *direction,
                    rel_types,
                    *min_hops,
                    *max_hops,
                    edge_properties,
                    post_filter.as_ref(),
                    *early_limit,
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_bind_path(store, input_rows, path_var, start_var, segments)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::CartesianProduct { left, right } => {
                let (left_rows, left_prof) =
                    self.eval_plan_profiled(store, left, arg, ctx, stats)?;
                let (right_rows, right_prof) = if left_rows.is_empty() {
                    (Vec::new(), ProfileNode::zero_skeleton(right))
                } else {
                    self.eval_plan_profiled(store, right, arg, ctx, stats)?
                };
                let start = Instant::now();
                let out = if left_rows.is_empty() || right_rows.is_empty() {
                    Vec::new()
                } else {
                    join_cartesian(left_rows, right_rows)
                };
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof =
                    ProfileNode::new(label, out.len(), elapsed_us, vec![left_prof, right_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::OptionalMatch {
                input,
                inner,
                new_vars,
            } => {
                let (outer_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let mut inner_prof = ProfileNode::zero_skeleton(inner);
                let start = Instant::now();
                let mut out = Vec::with_capacity(outer_rows.len());
                for row in outer_rows {
                    let (matched, p) =
                        self.eval_readonly_plan_profiled(store, inner, Some(&row), ctx)?;
                    inner_prof.merge(p);
                    if matched.is_empty() {
                        let mut padded = row;
                        for v in new_vars {
                            padded.set(v, BindingValue::Eval(EvalValue::null()));
                        }
                        out.push(padded);
                    } else {
                        out.extend(matched);
                    }
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof =
                    ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof, inner_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::WithProject {
                input,
                items,
                keep_input_bindings,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out =
                    self.exec_with_project(store, input_rows, items, *keep_input_bindings, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::ResetScope { input, keep_vars } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let mut scoped = ExecRow::with_capacity(keep_vars.len());
                    for v in keep_vars {
                        if let Some(b) = row.get(v) {
                            scoped.set(v, b.clone());
                        }
                    }
                    out.push(scoped);
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::Unwind {
                input,
                expr,
                alias,
                early_limit,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = exec_unwind(store, input_rows, expr, alias, *early_limit, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::MergeOp {
                input,
                pattern,
                match_plan,
                on_create,
                on_match,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let mut mp_prof = ProfileNode::zero_skeleton(match_plan);
                let start = Instant::now();
                let mut out = Vec::with_capacity(input_rows.len());
                for mut row in input_rows {
                    let (matched, p) =
                        self.eval_readonly_plan_profiled(store, match_plan, Some(&row), ctx)?;
                    mp_prof.merge(p);
                    if !matched.is_empty() {
                        let updated = if on_match.is_empty() {
                            matched
                        } else {
                            self.exec_set(store, matched, on_match, ctx, stats)?
                        };
                        out.extend(updated);
                    } else {
                        create_pattern_in_store(store, &mut row, pattern, true, ctx, stats)?;
                        let mut created_rows = vec![row];
                        if !on_create.is_empty() {
                            created_rows =
                                self.exec_set(store, created_rows, on_create, ctx, stats)?;
                        }
                        out.extend(created_rows);
                    }
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof, mp_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::CreateOp { input, patterns } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_create(store, input_rows, patterns, ctx, stats)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::SetOp { input, items } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_set(store, input_rows, items, ctx, stats)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::RemoveOp { input, items } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_remove(store, input_rows, items, stats)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::DeleteOp {
                input,
                detach,
                exprs,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_delete(store, input_rows, *detach, exprs, ctx, stats)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::CreateIndexOp {
                kind,
                name,
                label: idx_label,
                property,
                if_not_exists,
            } => {
                let start = Instant::now();
                exec_create_index(
                    store,
                    *kind,
                    name.as_deref(),
                    idx_label,
                    property,
                    *if_not_exists,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::DropIndexOp {
                kind,
                label: idx_label,
                property,
                if_exists,
            } => {
                let start = Instant::now();
                exec_drop_index(store, *kind, idx_label, property, *if_exists)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::DropNamedIndexOp { name, if_exists } => {
                let start = Instant::now();
                exec_drop_named_index(store, name, *if_exists)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::CreateConstraintOp {
                label: c_label,
                property,
                if_not_exists,
            } => {
                let start = Instant::now();
                exec_create_constraint(store, c_label, property, *if_not_exists)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::DropConstraintOp {
                label: c_label,
                property,
                if_exists,
            } => {
                let start = Instant::now();
                exec_drop_constraint(store, c_label, property, *if_exists)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::ForeachOp {
                input,
                variable,
                list,
                body,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let mut body_prof = ProfileNode::zero_skeleton(body);
                let start = Instant::now();
                for row in &input_rows {
                    let val = eval_expr(store, row, list, ctx)?;
                    if val.is_null() {
                        continue;
                    }
                    let Some(items) = val.to_list_items() else {
                        return Err(GraphError::TypeError(format!(
                            "FOREACH expects a List, got {}",
                            val.type_name()
                        )));
                    };
                    for elem in items {
                        let mut scoped = row.clone_bindings_only();
                        scoped.set(variable, BindingValue::from_eval(elem));
                        let (_, p) =
                            self.eval_plan_profiled(store, body, Some(&scoped), ctx, stats)?;
                        body_prof.merge(p);
                    }
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(
                    label,
                    input_rows.len(),
                    elapsed_us,
                    vec![in_prof, body_prof],
                );
                Ok((input_rows, prof))
            }

            PhysicalPlan::CallSubquery {
                input,
                subquery,
                output_columns,
                correlated,
            } => {
                let (outer_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let mut sub_prof = ProfileNode::zero_skeleton(subquery);
                let start = Instant::now();
                let mut out = Vec::new();
                if !outer_rows.is_empty() {
                    if !*correlated && !plan_has_mutations(subquery) {
                        let (sub_rows, p) =
                            self.eval_plan_profiled(store, subquery, None, ctx, stats)?;
                        sub_prof.merge(p);
                        if output_columns.is_empty() {
                            out = outer_rows;
                        } else {
                            out.reserve(outer_rows.len().saturating_mul(sub_rows.len()));
                            for outer_row in &outer_rows {
                                for sub_row in &sub_rows {
                                    let mut merged = outer_row.clone();
                                    for (col, val) in output_columns.iter().zip(&sub_row.projected)
                                    {
                                        merged.set(col, BindingValue::from_eval(val.clone()));
                                    }
                                    out.push(merged);
                                }
                            }
                        }
                    } else {
                        out.reserve(outer_rows.len());
                        for outer_row in outer_rows {
                            let sub_arg = if *correlated { Some(&outer_row) } else { None };
                            let (sub_rows, p) =
                                self.eval_plan_profiled(store, subquery, sub_arg, ctx, stats)?;
                            sub_prof.merge(p);
                            if output_columns.is_empty() {
                                out.push(outer_row);
                            } else {
                                for sub_row in sub_rows {
                                    let mut merged = outer_row.clone();
                                    for (col, val) in output_columns.iter().zip(sub_row.projected) {
                                        merged.set(col, BindingValue::from_eval(val));
                                    }
                                    out.push(merged);
                                }
                            }
                        }
                    }
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof, sub_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::CallProcedure {
                input,
                name,
                args,
                yield_columns,
                where_clause,
                project_output,
                ..
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_call_procedure(
                    store,
                    input_rows,
                    name,
                    args,
                    yield_columns,
                    where_clause.as_ref(),
                    *project_output,
                    ctx,
                    stats,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::ShowOp(kind) => {
                let start = Instant::now();
                let rows = exec_show(store, *kind);
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, rows.len(), elapsed_us, Vec::new());
                Ok((rows, prof))
            }

            PhysicalPlan::ShowTransactionsOp {
                ids,
                yield_columns,
                where_clause,
            } => {
                let start = Instant::now();
                let rows = self.exec_show_transactions(
                    store,
                    ids,
                    yield_columns,
                    where_clause.as_ref(),
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, rows.len(), elapsed_us, Vec::new());
                Ok((rows, prof))
            }

            PhysicalPlan::TerminateTransactionsOp {
                ids,
                yield_columns,
                where_clause,
            } => {
                let start = Instant::now();
                let rows = self.exec_terminate_transactions(
                    store,
                    ids,
                    yield_columns,
                    where_clause.as_ref(),
                    ctx,
                )?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, rows.len(), elapsed_us, Vec::new());
                Ok((rows, prof))
            }

            PhysicalPlan::BeginTransactionOp => {
                let start = Instant::now();
                store.begin_transaction()?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::CommitTransactionOp => {
                let start = Instant::now();
                store.commit_transaction()?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::RollbackTransactionOp => {
                let start = Instant::now();
                store.rollback_transaction()?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, 0, elapsed_us, Vec::new());
                Ok((Vec::new(), prof))
            }

            PhysicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_aggregate(store, input_rows, group_by, aggregates, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::Project { input, items } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_project(store, input_rows, items, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::Distinct { input } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let mut seen: HashSet<Vec<DistinctKey>> = HashSet::with_capacity(input_rows.len());
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let key: Vec<DistinctKey> =
                        row.projected.iter().map(DistinctKey::from_eval).collect();
                    if seen.insert(key) {
                        out.push(row);
                    }
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::Sort { input, items } => {
                let (input_rows, in_prof) =
                    self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                let out = self.exec_sort(store, input_rows, items, ctx)?;
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, out.len(), elapsed_us, vec![in_prof]);
                Ok((out, prof))
            }

            PhysicalPlan::SkipLimit { input, skip, limit } => {
                let skip_n = match skip {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "SKIP", ctx)?),
                    None => None,
                };
                let limit_n = match limit {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "LIMIT", ctx)?),
                    None => None,
                };
                let (mut rows, in_prof) = self.eval_plan_profiled(store, input, arg, ctx, stats)?;
                let start = Instant::now();
                if let Some(s) = skip_n {
                    if s >= rows.len() {
                        rows.clear();
                    } else if s > 0 {
                        rows.drain(..s);
                    }
                }
                if let Some(l) = limit_n {
                    rows.truncate(l);
                }
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof = ProfileNode::new(label, rows.len(), elapsed_us, vec![in_prof]);
                Ok((rows, prof))
            }

            PhysicalPlan::Union { left, right, all } => {
                let left_cols = physical_output_columns(left);
                let right_cols = physical_output_columns(right);
                if left_cols != right_cols {
                    return Err(GraphError::Execution(format!(
                        "all sub queries in a UNION must have the same return columns (left={left_cols:?}, right={right_cols:?})"
                    )));
                }
                let (mut left_rows, left_prof) =
                    self.eval_plan_profiled(store, left, arg, ctx, stats)?;
                let (right_rows, right_prof) =
                    self.eval_plan_profiled(store, right, arg, ctx, stats)?;
                let start = Instant::now();
                left_rows.extend(right_rows);
                let out = if *all {
                    left_rows
                } else {
                    let mut seen: HashSet<Vec<DistinctKey>> =
                        HashSet::with_capacity(left_rows.len());
                    let mut deduped = Vec::with_capacity(left_rows.len());
                    for row in left_rows {
                        let key: Vec<DistinctKey> =
                            row.projected.iter().map(DistinctKey::from_eval).collect();
                        if seen.insert(key) {
                            deduped.push(row);
                        }
                    }
                    deduped
                };
                let elapsed_us = start.elapsed().as_micros() as u64;
                let prof =
                    ProfileNode::new(label, out.len(), elapsed_us, vec![left_prof, right_prof]);
                Ok((out, prof))
            }
        }
    }
}
