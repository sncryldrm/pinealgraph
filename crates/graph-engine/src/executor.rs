//! Pattern-matching, streaming traversal, aggregation, and mutation executor over `GraphStore`.

use crate::eval::{
    eval_expr, eval_expr_scalar, eval_non_negative_usize, eval_to_property_value,
    materialize_binding, BindingValue, DistinctKey, ExecRow,
};
use crate::plan::{
    physical_output_columns, AggregateExpr, PathSegmentRef, PatternSpec, PhysicalPlan, PlanExpr,
    RemoveSpec, ReturnSpec, SetSpec, SortSpec,
};
use crate::result::{EvalValue, ExecutionStats, QueryResult};
use graph_core::{
    AdjEntry, Direction, EdgeId, GraphError, GraphStore, NodeId, PropertyMap, PropertyValue, Result,
};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::ControlFlow;

/// Default maximum hop depth for unbounded variable-length patterns (`*` or `*min..`).
pub const DEFAULT_MAX_UNBOUNDED_HOPS: usize = 32;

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
        // Streaming zero-intermediate-row fast paths for read-only projections & SkipLimit!
        match plan {
            PhysicalPlan::Project { input, items } if is_streamable(input) => {
                let columns = items.iter().map(|i| i.output_name.clone()).collect();
                let rows = self.stream_project_rows(store, input, items, 0, None)?;
                return Ok(QueryResult {
                    columns,
                    rows,
                    stats: ExecutionStats::default(),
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
                            Some(expr) => eval_non_negative_usize(store, expr, "SKIP")?,
                            None => 0,
                        };
                        let limit_n = match limit {
                            Some(expr) => Some(eval_non_negative_usize(store, expr, "LIMIT")?),
                            None => None,
                        };
                        let columns = items.iter().map(|i| i.output_name.clone()).collect();
                        let rows = self.stream_project_rows(store, proj_in, items, skip_n, limit_n)?;
                        return Ok(QueryResult {
                            columns,
                            rows,
                            stats: ExecutionStats::default(),
                        });
                    }
                }
            }
            _ => {}
        }

        let mut stats = ExecutionStats::default();
        let rows = self.eval_plan(store, plan, None, &mut stats)?;
        let columns = physical_output_columns(plan);

        if columns.is_empty() {
            return Ok(QueryResult {
                columns,
                rows: Vec::new(),
                stats,
            });
        }

        let projected_rows = rows.into_iter().map(|r| r.projected).collect();
        Ok(QueryResult {
            columns,
            rows: projected_rows,
            stats,
        })
    }

    /// Early-stopping read-only existence probe used by `EXISTS(<pattern>)`.
    pub(crate) fn probe_exists<S: GraphStore>(
        &self,
        store: &S,
        probe_plan: &PhysicalPlan,
        arg_row: &ExecRow,
    ) -> Result<bool> {
        let mut found = false;
        if is_streamable(probe_plan) {
            let mut scratch = ExecRow::with_capacity(arg_row.bindings.len() + 4);
            let _ = self.visit_plan(store, probe_plan, Some(arg_row), &mut scratch, &mut |_| {
                found = true;
                Ok(ControlFlow::Break(()))
            })?;
            return Ok(found);
        }
        let rows = self.eval_readonly_plan(store, probe_plan, Some(arg_row))?;
        Ok(!rows.is_empty())
    }

    /// Streams a pure read-only scan/filter/expand pipeline straight into projected output rows
    /// without allocating intermediate `ExecRow` vectors, stopping immediately once `limit` rows
    /// have been emitted.
    fn stream_project_rows<S: GraphStore>(
        &self,
        store: &S,
        input: &PhysicalPlan,
        items: &[ReturnSpec],
        skip: usize,
        limit: Option<usize>,
    ) -> Result<Vec<Vec<EvalValue>>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(limit.unwrap_or(16).min(1024));
        let mut seen: usize = 0;
        let mut scratch = ExecRow::with_capacity(6);

        let _ = self.visit_plan(store, input, None, &mut scratch, &mut |row| {
            if seen < skip {
                seen += 1;
                return Ok(ControlFlow::Continue(()));
            }
            let mut projected = Vec::with_capacity(items.len());
            for item in items {
                projected.push(eval_expr(store, row, &item.expr)?);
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

    /// Push-based zero-row-clone streaming visitor over read-only scan/filter/expand pipelines.
    fn visit_plan<S: GraphStore>(
        &self,
        store: &S,
        plan: &PhysicalPlan,
        arg: Option<&ExecRow>,
        scratch: &mut ExecRow,
        emit: &mut dyn FnMut(&mut ExecRow) -> Result<ControlFlow<()>>,
    ) -> Result<ControlFlow<()>> {
        match plan {
            PhysicalPlan::SingleRow => {
                scratch.bindings.clear();
                scratch.used_edges.clear();
                emit(scratch)
            }

            PhysicalPlan::Argument => {
                scratch.bindings.clear();
                scratch.used_edges.clear();
                if let Some(a) = arg {
                    scratch.bindings.extend(a.bindings.iter().cloned());
                }
                emit(scratch)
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
                    match emit(scratch) {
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
                    match emit(scratch) {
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

            PhysicalPlan::PropertyIndexSeek {
                var,
                label,
                property,
                value,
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

                store.for_each_node_by_property(label, property, value, &mut |nid| {
                    scratch.bindings[saved_len].1 = BindingValue::Node(nid);
                    match emit(scratch) {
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

            PhysicalPlan::Filter {
                input,
                predicate,
                early_limit,
            } => {
                if *early_limit == Some(0) {
                    return Ok(ControlFlow::Break(()));
                }
                let mut count: usize = 0;
                self.visit_plan(store, input, arg, scratch, &mut |row| {
                    let val = eval_expr(store, row, predicate)?;
                    if val.as_bool() == Some(true) {
                        let cf = emit(row)?;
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

                self.visit_plan(store, input, arg, scratch, &mut |row| {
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
                        row.bindings
                            .push((to_var.clone(), BindingValue::Node(NodeId::new(0))));
                        Some(idx)
                    } else {
                        None
                    };
                    let edge_slot = if expected_edge.is_none() {
                        if let Some(ev) = edge_var {
                            let idx = row.bindings.len();
                            row.bindings
                                .push((ev.clone(), BindingValue::Edge(EdgeId::new(0))));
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
                            match edge_matches_properties(store, row, entry.edge_id, edge_properties)
                            {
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
                            match eval_expr(store, row, pf) {
                                Ok(v) if v.as_bool() == Some(true) => {}
                                Ok(_) => {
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

                        match emit(row) {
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

                self.visit_plan(store, input, arg, scratch, &mut |row| {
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
                                Some(pf) => eval_expr(store, row, pf)?.as_bool() == Some(true),
                                None => true,
                            };
                            if pass {
                                let cf = emit(row)?;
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
                                        Some(pf) => match eval_expr(store, row, pf) {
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
                                        let cf = match emit(row) {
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

                self.visit_plan(store, input, arg, scratch, &mut |row| {
                    let Some(from_id) = resolve_node_var(row, from_var, "shortestPath start")?
                    else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    let Some(to_id) = resolve_node_var(row, to_var, "shortestPath target")? else {
                        return Ok(ControlFlow::Continue(()));
                    };

                    let Some((nodes, edges)) = bfs_shortest_path(
                        store,
                        row,
                        from_id,
                        to_id,
                        *direction,
                        rel_types,
                        *min_hops,
                        effective_max,
                        edge_properties,
                    )?
                    else {
                        return Ok(ControlFlow::Continue(()));
                    };

                    let saved_len = row.bindings.len();
                    let saved_used_len = row.used_edges.len();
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
                        Some(pf) => eval_expr(store, row, pf)?.as_bool() == Some(true),
                        None => true,
                    };
                    let mut stop = false;
                    if pass {
                        let cf = emit(row)?;
                        count += 1;
                        if cf.is_break() || early_limit.is_some_and(|lim| count >= lim) {
                            stop = true;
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

            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => self.visit_plan(store, input, arg, scratch, &mut |row| {
                let path = build_path_binding(store, row, path_var, start_var, segments)?;
                let saved_len = row.bindings.len();
                row.bindings.push((path_var.clone(), path));
                let cf = emit(row)?;
                row.bindings.truncate(saved_len);
                Ok(cf)
            }),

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
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::new();
        let mut scratch = ExecRow::with_capacity(6);
        let _ = self.visit_plan(store, plan, arg, &mut scratch, &mut |row| {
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
    ) -> Result<Vec<ExecRow>> {
        if is_streamable(plan) {
            return self.materialize_streamable(store, plan, arg);
        }
        match plan {
            PhysicalPlan::CartesianProduct { left, right } => {
                let left_rows = self.eval_readonly_plan(store, left, arg)?;
                if left_rows.is_empty() {
                    return Ok(Vec::new());
                }
                let right_rows = self.eval_readonly_plan(store, right, arg)?;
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
                let input_rows = self.eval_readonly_plan(store, input, arg)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    if eval_expr(store, &row, predicate)?.as_bool() == Some(true) {
                        out.push(row);
                        if early_limit.is_some_and(|lim| out.len() >= lim) {
                            break;
                        }
                    }
                }
                Ok(out)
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
                let input_rows = self.eval_readonly_plan(store, input, arg)?;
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
                let input_rows = self.eval_readonly_plan(store, input, arg)?;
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
                )
            }
            PhysicalPlan::ShortestPath {
                input,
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
                let input_rows = self.eval_readonly_plan(store, input, arg)?;
                self.exec_shortest_path(
                    store,
                    input_rows,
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
                )
            }
            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                let input_rows = self.eval_readonly_plan(store, input, arg)?;
                self.exec_bind_path(store, input_rows, path_var, start_var, segments)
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
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        if is_streamable(plan) {
            return self.materialize_streamable(store, plan, arg);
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
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let val = eval_expr(store, &row, predicate)?;
                    if val.as_bool() == Some(true) {
                        out.push(row);
                        if early_limit.is_some_and(|lim| out.len() >= lim) {
                            break;
                        }
                    }
                }
                Ok(out)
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
                let input_rows = self.eval_plan(store, input, arg, stats)?;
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
                let input_rows = self.eval_plan(store, input, arg, stats)?;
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
                )
            }

            PhysicalPlan::ShortestPath {
                input,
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
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_shortest_path(
                    store,
                    input_rows,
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
                )
            }

            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_bind_path(store, input_rows, path_var, start_var, segments)
            }

            PhysicalPlan::CartesianProduct { left, right } => {
                let left_rows = self.eval_plan(store, left, arg, stats)?;
                if left_rows.is_empty() {
                    return Ok(Vec::new());
                }
                let right_rows = self.eval_plan(store, right, arg, stats)?;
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
                let outer_rows = self.eval_plan(store, input, arg, stats)?;
                let mut out = Vec::with_capacity(outer_rows.len());
                for row in outer_rows {
                    let matched = self.eval_readonly_plan(store, inner, Some(&row))?;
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
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_with_project(store, input_rows, items, *keep_input_bindings)
            }

            PhysicalPlan::ResetScope { input, keep_vars } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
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

            PhysicalPlan::Unwind { input, expr, alias } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let val = eval_expr(store, &row, expr)?;
                    if val.is_null() {
                        continue;
                    }
                    if let Some(items) = val.to_list_items() {
                        for elem in items {
                            let mut next = row.clone();
                            next.set(alias, BindingValue::from_eval(elem));
                            out.push(next);
                        }
                    } else {
                        let mut next = row;
                        next.set(alias, BindingValue::from_eval(val));
                        out.push(next);
                    }
                }
                Ok(out)
            }

            PhysicalPlan::MergeOp {
                input,
                pattern,
                match_plan,
                on_create,
                on_match,
            } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_merge(store, input_rows, pattern, match_plan, on_create, on_match, stats)
            }

            PhysicalPlan::CreateOp { input, patterns } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_create(store, input_rows, patterns, stats)
            }

            PhysicalPlan::SetOp { input, items } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_set(store, input_rows, items, stats)
            }

            PhysicalPlan::RemoveOp { input, items } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_remove(store, input_rows, items, stats)
            }

            PhysicalPlan::DeleteOp {
                input,
                detach,
                exprs,
            } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_delete(store, input_rows, *detach, exprs, stats)
            }

            PhysicalPlan::CreateIndexOp {
                label,
                property,
                if_not_exists,
            } => {
                if store.has_property_index(label, property) {
                    if !if_not_exists {
                        return Err(GraphError::Execution(format!(
                            "property index already exists on (:{label} {{{property}}})"
                        )));
                    }
                    return Ok(Vec::new());
                }
                store.create_property_index(label, property)?;
                Ok(Vec::new())
            }

            PhysicalPlan::DropIndexOp {
                label,
                property,
                if_exists,
            } => {
                let existed = store.drop_property_index(label, property)?;
                if !existed && !if_exists {
                    return Err(GraphError::Execution(format!(
                        "property index does not exist on (:{label} {{{property}}})"
                    )));
                }
                Ok(Vec::new())
            }

            PhysicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                if is_streamable(input) {
                    return self.exec_aggregate_streaming(store, input, arg, group_by, aggregates);
                }
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_aggregate(store, input_rows, group_by, aggregates)
            }

            PhysicalPlan::Project { input, items } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_project(store, input_rows, items)
            }

            PhysicalPlan::Distinct { input } => {
                let input_rows = self.eval_plan(store, input, arg, stats)?;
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
                let input_rows = self.eval_plan(store, input, arg, stats)?;
                self.exec_sort(store, input_rows, items)
            }

            PhysicalPlan::SkipLimit { input, skip, limit } => {
                let skip_n = match skip {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "SKIP")?),
                    None => None,
                };
                let limit_n = match limit {
                    Some(expr) => Some(eval_non_negative_usize(store, expr, "LIMIT")?),
                    None => None,
                };
                let mut rows = self.eval_plan(store, input, arg, stats)?;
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
                let mut left_rows = self.eval_plan(store, left, arg, stats)?;
                let right_rows = self.eval_plan(store, right, arg, stats)?;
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
            | PhysicalPlan::PropertyIndexSeek { .. } => {
                self.materialize_streamable(store, plan, arg)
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
                    match edge_matches_properties(store, &row, entry.edge_id, edge_properties) {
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
                    match eval_expr(store, &row, pf) {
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
                        Some(pf) => eval_expr(store, &row, pf)?.as_bool() == Some(true),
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
                            Some(pf) => eval_expr(store, &row, pf)?.as_bool() == Some(true),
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
    ) -> Result<Vec<ExecRow>> {
        if early_limit == Some(0) {
            return Ok(Vec::new());
        }
        let effective_max = max_hops.unwrap_or(self.config.max_unbounded_hops);
        if min_hops > effective_max {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        for mut row in input_rows {
            if early_limit.is_some_and(|lim| out.len() >= lim) {
                break;
            }
            let Some(from_id) = resolve_node_var(&row, from_var, "shortestPath start")? else {
                continue;
            };
            let Some(to_id) = resolve_node_var(&row, to_var, "shortestPath target")? else {
                continue;
            };
            let Some((nodes, edges)) = bfs_shortest_path(
                store,
                &row,
                from_id,
                to_id,
                direction,
                rel_types,
                min_hops,
                effective_max,
                edge_properties,
            )?
            else {
                continue;
            };

            if let Some(ev) = edge_list_var {
                row.set(ev, BindingValue::EdgeList(edges.clone()));
            }
            if let Some(pv) = path_var {
                row.set(
                    pv,
                    BindingValue::Path {
                        nodes,
                        edges: edges.clone(),
                    },
                );
            }
            row.used_edges.extend_from_slice(&edges);

            let pass = match post_filter {
                Some(pf) => eval_expr(store, &row, pf)?.as_bool() == Some(true),
                None => true,
            };
            if pass {
                out.push(row);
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
        input_rows: Vec<ExecRow>,
        patterns: &[PatternSpec],
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::with_capacity(input_rows.len());
        for mut row in input_rows {
            for pat in patterns {
                create_pattern_in_store(store, &mut row, pat, false, stats)?;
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
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::with_capacity(input_rows.len());
        for mut row in input_rows {
            let matched = self.eval_readonly_plan(store, match_plan, Some(&row))?;
            if !matched.is_empty() {
                let updated = if on_match.is_empty() {
                    matched
                } else {
                    self.exec_set(store, matched, on_match, stats)?
                };
                out.extend(updated);
            } else {
                create_pattern_in_store(store, &mut row, pattern, true, stats)?;
                let mut created_rows = vec![row];
                if !on_create.is_empty() {
                    created_rows = self.exec_set(store, created_rows, on_create, stats)?;
                }
                out.extend(created_rows);
            }
        }
        Ok(out)
    }

    fn exec_set<S: GraphStore>(
        &self,
        store: &mut S,
        input_rows: Vec<ExecRow>,
        items: &[SetSpec],
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        for row in &input_rows {
            for item in items {
                match item {
                    SetSpec::Property {
                        variable,
                        property,
                        value,
                    } => {
                        let new_val = eval_expr_scalar(store, row, value)?;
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
                        let evaluated = eval_expr(store, row, value)?;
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
                        let evaluated = eval_expr(store, row, value)?;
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
        }
        Ok(input_rows)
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

                let val = eval_expr(store, row, expr)?;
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
    ) -> Result<Vec<ExecRow>> {
        let mut state = AggregateState::new(group_by, aggregates);
        let mut scratch = ExecRow::with_capacity(6);
        let _ = self.visit_plan(store, input, arg, &mut scratch, &mut |row| {
            state.accumulate(store, row)?;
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
    ) -> Result<Vec<ExecRow>> {
        let mut state = AggregateState::new(group_by, aggregates);
        for row in &input_rows {
            state.accumulate(store, row)?;
        }
        Ok(state.finish())
    }

    fn exec_with_project<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        items: &[ReturnSpec],
        keep_input_bindings: bool,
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
                    let ev = materialize_binding(store, &b)?;
                    (b, ev)
                } else {
                    let ev = eval_expr(store, &row, &item.expr)?;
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
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::with_capacity(input_rows.len());
        for mut row in input_rows {
            let mut projected = Vec::with_capacity(items.len());
            let mut new_aliases: Vec<(String, EvalValue)> = Vec::new();
            for item in items {
                let val = eval_expr(store, &row, &item.expr)?;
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
    ) -> Result<Vec<ExecRow>> {
        let mut keyed: Vec<(Vec<EvalValue>, ExecRow)> = Vec::with_capacity(input_rows.len());
        for row in input_rows {
            let mut keys = Vec::with_capacity(items.len());
            for spec in items {
                keys.push(eval_expr(store, &row, &spec.expr)?);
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
}

/// Returns `true` if `plan` can be executed through the zero-row-clone push visitor `visit_plan`.
fn is_streamable(plan: &PhysicalPlan) -> bool {
    match plan {
        PhysicalPlan::SingleRow
        | PhysicalPlan::Argument
        | PhysicalPlan::AllNodesScan { .. }
        | PhysicalPlan::LabelScan { .. }
        | PhysicalPlan::PropertyIndexSeek { .. } => true,
        PhysicalPlan::Filter { input, .. }
        | PhysicalPlan::Expand { input, .. }
        | PhysicalPlan::VarLengthExpand { input, .. }
        | PhysicalPlan::ShortestPath { input, .. }
        | PhysicalPlan::BindPath { input, .. } => is_streamable(input),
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

fn extract_property_map(
    val: EvalValue,
    op: &str,
) -> Result<Option<BTreeMap<String, EvalValue>>> {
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
                match edge_matches_properties(store, row, entry.edge_id, edge_properties) {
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

fn create_pattern_in_store<S: GraphStore>(
    store: &mut S,
    row: &mut ExecRow,
    pat: &PatternSpec,
    allow_bound_redeclare: bool,
    stats: &mut ExecutionStats,
) -> Result<()> {
    let start_id = create_or_resolve_node(store, row, &pat.start, allow_bound_redeclare, stats)?;
    let mut prev_id = start_id;
    let mut path_nodes = if pat.path_var.is_some() {
        vec![start_id]
    } else {
        Vec::new()
    };
    let mut path_edges = Vec::new();

    for (rel, next_node) in &pat.segments {
        let next_id =
            create_or_resolve_node(store, row, next_node, allow_bound_redeclare, stats)?;
        let rel_type = rel.rel_types.first().cloned().ok_or_else(|| {
            GraphError::Planning(
                "CREATE/MERGE relationship must specify a relationship type".to_owned(),
            )
        })?;

        let mut props = PropertyMap::new();
        for (k, expr) in &rel.properties {
            let val = eval_expr_scalar(store, row, expr)?;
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
        let val = eval_expr_scalar(store, row, expr)?;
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
) -> Result<bool> {
    let Some(edge) = store.get_edge(edge_id) else {
        return Ok(false);
    };
    for (key, expr) in edge_properties {
        let expected = eval_expr(store, row, expr)?;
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

fn collect_filtered_neighbors<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    node_id: NodeId,
    direction: Direction,
    single_rel_type: Option<&str>,
    rel_types: &[String],
    edge_properties: &[(String, PlanExpr)],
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
            match edge_matches_properties(store, row, entry.edge_id, edge_properties) {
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

// --- Aggregation Accumulators ---

#[derive(Debug)]
enum AggAccumulator {
    Count(usize),
    CountDistinct(HashSet<DistinctKey>),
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
}

impl AggAccumulator {
    fn from_spec(spec: &AggregateExpr) -> Self {
        match spec {
            AggregateExpr::CountStar | AggregateExpr::Count { distinct: false, .. } => {
                Self::Count(0)
            }
            AggregateExpr::Count { distinct: true, .. } => Self::CountDistinct(HashSet::new()),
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
        }
    }

    fn empty_group_value(spec: &AggregateExpr) -> EvalValue {
        match spec {
            AggregateExpr::CountStar | AggregateExpr::Count { .. } | AggregateExpr::Sum { .. } => {
                EvalValue::from(0_i64)
            }
            AggregateExpr::Avg { .. } | AggregateExpr::Min { .. } | AggregateExpr::Max { .. } => {
                EvalValue::null()
            }
            AggregateExpr::Collect { .. } => EvalValue::Scalar(PropertyValue::List(Vec::new())),
        }
    }

    fn update<S: GraphStore>(
        &mut self,
        store: &S,
        row: &ExecRow,
        spec: &AggregateExpr,
    ) -> Result<()> {
        match (self, spec) {
            (Self::Count(c), AggregateExpr::CountStar) => {
                *c += 1;
                Ok(())
            }
            (Self::Count(c), AggregateExpr::Count { expr, .. }) => {
                let v = eval_expr(store, row, expr)?;
                if !v.is_null() {
                    *c += 1;
                }
                Ok(())
            }
            (Self::CountDistinct(set), AggregateExpr::Count { expr, .. }) => {
                let v = eval_expr(store, row, expr)?;
                if !v.is_null() {
                    set.insert(DistinctKey::from_eval(&v));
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
                let v = eval_expr(store, row, expr)?;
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
                let v = eval_expr(store, row, expr)?;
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
                let v = eval_expr(store, row, expr)?;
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
                let v = eval_expr(store, row, expr)?;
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
                let v = eval_expr(store, row, expr)?;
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
        }
    }
}

struct AggregateState<'a> {
    group_by: &'a [(String, PlanExpr)],
    aggregates: &'a [(String, AggregateExpr)],
    group_index: HashMap<Vec<DistinctKey>, usize>,
    group_values: Vec<Vec<EvalValue>>,
    group_accs: Vec<Vec<AggAccumulator>>,
    saw_any_row: bool,
}

impl<'a> AggregateState<'a> {
    fn new(
        group_by: &'a [(String, PlanExpr)],
        aggregates: &'a [(String, AggregateExpr)],
    ) -> Self {
        Self {
            group_by,
            aggregates,
            group_index: HashMap::new(),
            group_values: Vec::new(),
            group_accs: Vec::new(),
            saw_any_row: false,
        }
    }

    fn accumulate<S: GraphStore>(&mut self, store: &S, row: &ExecRow) -> Result<()> {
        self.saw_any_row = true;
        let mut eval_keys = Vec::with_capacity(self.group_by.len());
        let mut hash_keys = Vec::with_capacity(self.group_by.len());
        for (_name, expr) in self.group_by {
            let v = eval_expr(store, row, expr)?;
            hash_keys.push(DistinctKey::from_eval(&v));
            eval_keys.push(v);
        }

        let g_idx = if let Some(&idx) = self.group_index.get(&hash_keys) {
            idx
        } else {
            let idx = self.group_values.len();
            self.group_index.insert(hash_keys, idx);
            self.group_values.push(eval_keys);
            let accs = self
                .aggregates
                .iter()
                .map(|(_, agg)| AggAccumulator::from_spec(agg))
                .collect();
            self.group_accs.push(accs);
            idx
        };

        for (agg_idx, (_name, agg)) in self.aggregates.iter().enumerate() {
            self.group_accs[g_idx][agg_idx].update(store, row, agg)?;
        }
        Ok(())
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

        let mut out = Vec::with_capacity(self.group_values.len());
        for (keys, accs) in self.group_values.into_iter().zip(self.group_accs) {
            let mut row = ExecRow::with_capacity(self.group_by.len() + self.aggregates.len());
            for ((name, _), val) in self.group_by.iter().zip(keys) {
                row.set(name, BindingValue::from_eval(val));
            }
            for ((name, _), acc) in self.aggregates.iter().zip(accs) {
                row.set(name, BindingValue::from_eval(acc.finish()));
            }
            out.push(row);
        }
        out
    }
}
