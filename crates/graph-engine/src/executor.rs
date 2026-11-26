//! Pattern-matching, expression evaluation, aggregation, and mutation executor over `GraphStore`.

use crate::plan::{
    AggregateExpr, PathSegmentRef, PatternSpec, PhysicalPlan, PlanBinaryOp, PlanExpr, PlanUnaryOp,
    ReturnSpec, SetSpec, SortSpec,
};
use crate::result::{EvalValue, ExecutionStats, QueryResult};
use graph_core::{
    AdjEntry, Direction, EdgeId, GraphError, GraphStore, NodeId, PropertyMap, PropertyValue, Result,
};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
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
        let mut stats = ExecutionStats::default();
        let rows = self.eval_plan(store, plan, &mut stats)?;
        let columns = extract_output_columns(plan);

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

    fn eval_plan<S: GraphStore>(
        &self,
        store: &mut S,
        plan: &PhysicalPlan,
        stats: &mut ExecutionStats,
    ) -> Result<Vec<ExecRow>> {
        match plan {
            PhysicalPlan::SingleRow => Ok(vec![ExecRow::default()]),

            PhysicalPlan::AllNodesScan { var } => {
                let mut rows = Vec::with_capacity(store.node_count());
                store.for_each_node_id(&mut |nid| {
                    let mut row = ExecRow::with_capacity(2);
                    row.set(var, BindingValue::Node(nid));
                    rows.push(row);
                    ControlFlow::Continue(())
                });
                Ok(rows)
            }

            PhysicalPlan::LabelScan { var, label } => {
                let mut rows = Vec::with_capacity(store.label_count(label));
                store.for_each_node_with_label(label, &mut |nid| {
                    let mut row = ExecRow::with_capacity(2);
                    row.set(var, BindingValue::Node(nid));
                    rows.push(row);
                    ControlFlow::Continue(())
                });
                Ok(rows)
            }

            PhysicalPlan::PropertyIndexSeek {
                var,
                label,
                property,
                value,
            } => {
                let mut rows = Vec::new();
                store.for_each_node_by_property(label, property, value, &mut |nid| {
                    let mut row = ExecRow::with_capacity(2);
                    row.set(var, BindingValue::Node(nid));
                    rows.push(row);
                    ControlFlow::Continue(())
                });
                Ok(rows)
            }

            PhysicalPlan::Filter { input, predicate } => {
                // Fast path: fuse Filter directly into leaf scans with a single reusable scratch
                // row so rejected nodes incur zero heap allocations.
                match input.as_ref() {
                    PhysicalPlan::AllNodesScan { var } => {
                        return eval_filtered_all_nodes(store, var, predicate);
                    }
                    PhysicalPlan::LabelScan { var, label } => {
                        return eval_filtered_label_scan(store, var, label, predicate);
                    }
                    PhysicalPlan::PropertyIndexSeek {
                        var,
                        label,
                        property,
                        value,
                    } => {
                        return eval_filtered_property_seek(
                            store, var, label, property, value, predicate,
                        );
                    }
                    _ => {}
                }
                let input_rows = self.eval_plan(store, input, stats)?;
                let mut out = Vec::with_capacity(input_rows.len());
                for row in input_rows {
                    let val = eval_expr(store, &row, predicate)?;
                    if val.as_bool() == Some(true) {
                        out.push(row);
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
            } => {
                let input_rows = self.eval_plan(store, input, stats)?;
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
            } => {
                let input_rows = self.eval_plan(store, input, stats)?;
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
                )
            }

            PhysicalPlan::BindPath {
                input,
                path_var,
                start_var,
                segments,
            } => {
                let input_rows = self.eval_plan(store, input, stats)?;
                self.exec_bind_path(store, input_rows, path_var, start_var, segments)
            }

            PhysicalPlan::CartesianProduct { left, right } => {
                let left_rows = self.eval_plan(store, left, stats)?;
                if left_rows.is_empty() {
                    return Ok(Vec::new());
                }
                let right_rows = self.eval_plan(store, right, stats)?;
                if right_rows.is_empty() {
                    return Ok(Vec::new());
                }
                let mut out = Vec::with_capacity(left_rows.len().saturating_mul(right_rows.len()));
                for lrow in &left_rows {
                    for rrow in &right_rows {
                        // Cypher edge-isomorphism within a single MATCH clause.
                        if lrow
                            .used_edges
                            .iter()
                            .any(|eid| rrow.used_edges.contains(eid))
                        {
                            continue;
                        }
                        let mut merged = lrow.clone();
                        for (k, v) in &rrow.bindings {
                            merged.set(k, v.clone());
                        }
                        merged.used_edges.extend_from_slice(&rrow.used_edges);
                        out.push(merged);
                    }
                }
                Ok(out)
            }

            PhysicalPlan::CreateOp { input, patterns } => {
                let input_rows = self.eval_plan(store, input, stats)?;
                self.exec_create(store, input_rows, patterns, stats)
            }

            PhysicalPlan::SetOp { input, items } => {
                let input_rows = self.eval_plan(store, input, stats)?;
                self.exec_set(store, input_rows, items, stats)
            }

            PhysicalPlan::DeleteOp {
                input,
                detach,
                exprs,
            } => {
                let input_rows = self.eval_plan(store, input, stats)?;
                self.exec_delete(store, input_rows, *detach, exprs, stats)
            }

            PhysicalPlan::Aggregate {
                input,
                group_by,
                aggregates,
            } => {
                let input_rows = self.eval_plan(store, input, stats)?;
                self.exec_aggregate(store, input_rows, group_by, aggregates)
            }

            PhysicalPlan::Project { input, items } => {
                let input_rows = self.eval_plan(store, input, stats)?;
                self.exec_project(store, input_rows, items)
            }

            PhysicalPlan::Distinct { input } => {
                let input_rows = self.eval_plan(store, input, stats)?;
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
                let input_rows = self.eval_plan(store, input, stats)?;
                self.exec_sort(store, input_rows, items)
            }

            PhysicalPlan::SkipLimit { input, skip, limit } => {
                let mut rows = self.eval_plan(store, input, stats)?;
                if let Some(s) = *skip {
                    if s >= rows.len() {
                        rows.clear();
                    } else if s > 0 {
                        rows.drain(..s);
                    }
                }
                if let Some(l) = *limit {
                    rows.truncate(l);
                }
                Ok(rows)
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
    ) -> Result<Vec<ExecRow>> {
        let mut out = Vec::new();
        let single_rel_type = if rel_types.len() == 1 {
            Some(rel_types[0].as_str())
        } else {
            None
        };

        for row in input_rows {
            let from_id = match row.get(from_var) {
                Some(BindingValue::Node(nid)) => *nid,
                Some(BindingValue::Eval(EvalValue::Node(n))) => n.id,
                Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => continue,
                Some(other) => {
                    return Err(GraphError::TypeError(format!(
                        "expected node for variable `{from_var}`, got {}",
                        other.type_name()
                    )));
                }
                None => {
                    return Err(GraphError::Execution(format!(
                        "unbound node variable `{from_var}` during expand"
                    )));
                }
            };

            let expected_target = if target_bound {
                match row.get(to_var) {
                    Some(BindingValue::Node(nid)) => Some(*nid),
                    Some(BindingValue::Eval(EvalValue::Node(n))) => Some(n.id),
                    Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => continue,
                    Some(other) => {
                        return Err(GraphError::TypeError(format!(
                            "expected node for bound target `{to_var}`, got {}",
                            other.type_name()
                        )));
                    }
                    None => {
                        return Err(GraphError::Execution(format!(
                            "expected `{to_var}` to be bound during expand"
                        )));
                    }
                }
            } else {
                None
            };

            let mut callback_err: Option<GraphError> = None;
            store.for_each_neighbor(from_id, direction, single_rel_type, &mut |entry| {
                // Cypher edge-isomorphism: cannot reuse an edge already matched in this pattern.
                if row.used_edges.contains(&entry.edge_id) {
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

                if !to_labels.is_empty() && !node_has_all_labels(store, entry.neighbor_id, to_labels)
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

                let mut next_row = row.clone();
                if !target_bound {
                    next_row.set(to_var, BindingValue::Node(entry.neighbor_id));
                }
                if let Some(ev) = edge_var {
                    next_row.set(ev, BindingValue::Edge(entry.edge_id));
                }
                next_row.used_edges.push(entry.edge_id);
                out.push(next_row);
                ControlFlow::Continue(())
            });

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
    ) -> Result<Vec<ExecRow>> {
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

        for row in input_rows {
            let from_id = match row.get(from_var) {
                Some(BindingValue::Node(nid)) => *nid,
                Some(BindingValue::Eval(EvalValue::Node(n))) => n.id,
                Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => continue,
                Some(other) => {
                    return Err(GraphError::TypeError(format!(
                        "expected node for variable `{from_var}`, got {}",
                        other.type_name()
                    )));
                }
                None => {
                    return Err(GraphError::Execution(format!(
                        "unbound node variable `{from_var}` during variable-length expand"
                    )));
                }
            };

            let expected_target = if target_bound {
                match row.get(to_var) {
                    Some(BindingValue::Node(nid)) => Some(*nid),
                    Some(BindingValue::Eval(EvalValue::Node(n))) => Some(n.id),
                    Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => continue,
                    Some(other) => {
                        return Err(GraphError::TypeError(format!(
                            "expected node for bound target `{to_var}`, got {}",
                            other.type_name()
                        )));
                    }
                    None => {
                        return Err(GraphError::Execution(format!(
                            "expected `{to_var}` to be bound during variable-length expand"
                        )));
                    }
                }
            } else {
                None
            };

            // Zero-hop match when min_hops == 0.
            if min_hops == 0 {
                let target_ok = expected_target.map_or(true, |exp| exp == from_id);
                if target_ok
                    && (to_labels.is_empty() || node_has_all_labels(store, from_id, to_labels))
                {
                    let mut next_row = row.clone();
                    if !target_bound {
                        next_row.set(to_var, BindingValue::Node(from_id));
                    }
                    if let Some(ev) = edge_list_var {
                        next_row.set(ev, BindingValue::EdgeList(Vec::new()));
                    }
                    out.push(next_row);
                }
            }

            if effective_max == 0 {
                continue;
            }

            // Iterative DFS with invariant: `path_edges.len() + 1 == stack.len()`.
            let initial_neighbors =
                collect_filtered_neighbors(store, &row, from_id, direction, single_rel_type, rel_types, edge_properties)?;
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

                // Edge-isomorphism: never reuse any edge from earlier pattern or current path.
                if row.used_edges.contains(&entry.edge_id) || path_edges.contains(&entry.edge_id) {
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
                        let mut next_row = row.clone();
                        if !target_bound {
                            next_row.set(to_var, BindingValue::Node(entry.neighbor_id));
                        }
                        if let Some(ev) = edge_list_var {
                            next_row.set(ev, BindingValue::EdgeList(path_edges.clone()));
                        }
                        next_row.used_edges.extend_from_slice(&path_edges);
                        out.push(next_row);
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
                                let edge =
                                    store.get_edge(eid).ok_or(GraphError::EdgeNotFound(eid))?;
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
                                let edge =
                                    store.get_edge(eid).ok_or(GraphError::EdgeNotFound(eid))?;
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

            row.set(path_var, BindingValue::Path { nodes, edges });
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
                let start_id = create_or_resolve_node(store, &mut row, &pat.start, stats)?;
                let mut prev_id = start_id;
                let mut path_nodes = if pat.path_var.is_some() {
                    vec![start_id]
                } else {
                    Vec::new()
                };
                let mut path_edges = Vec::new();

                for (rel, next_node) in &pat.segments {
                    let next_id = create_or_resolve_node(store, &mut row, next_node, stats)?;
                    let rel_type = rel.rel_types.first().cloned().ok_or_else(|| {
                        GraphError::Planning(
                            "CREATE relationship must specify a relationship type".to_owned(),
                        )
                    })?;

                    let mut props = PropertyMap::new();
                    for (k, expr) in &rel.properties {
                        let val = eval_expr_scalar(store, &row, expr)?;
                        if !val.is_null() {
                            props.insert(k.clone(), val);
                        }
                    }

                    let (src, dst) = match rel.direction {
                        Direction::Outgoing => (prev_id, next_id),
                        Direction::Incoming => (next_id, prev_id),
                        Direction::Both => {
                            return Err(GraphError::Planning(
                                "CREATE relationships must be directed (`->` or `<-`)".to_owned(),
                            ));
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
            }
            out.push(row);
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
                        match row.get(variable) {
                            Some(BindingValue::Node(nid)) => {
                                let nid = *nid;
                                if new_val.is_null() {
                                    store.remove_node_property(nid, property)?;
                                } else {
                                    store.set_node_property(nid, property.clone(), new_val)?;
                                }
                                stats.properties_set += 1;
                            }
                            Some(BindingValue::Edge(eid)) => {
                                let eid = *eid;
                                if new_val.is_null() {
                                    store.remove_edge_property(eid, property)?;
                                } else {
                                    store.set_edge_property(eid, property.clone(), new_val)?;
                                }
                                stats.properties_set += 1;
                            }
                            Some(BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null))) => {
                                // Cypher no-op on null variable.
                            }
                            Some(other) => {
                                return Err(GraphError::TypeError(format!(
                                    "cannot SET property `{property}` on {} `{variable}`",
                                    other.type_name()
                                )));
                            }
                            None => {
                                return Err(GraphError::Execution(format!(
                                    "unbound variable `{variable}` in SET"
                                )));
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
                // Fast-path direct variable lookup to avoid cloning entities before deletion.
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

        // Delete edges first so `DELETE r, n` succeeds when `r` was the only incident edge on `n`.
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

    fn exec_aggregate<S: GraphStore>(
        &self,
        store: &S,
        input_rows: Vec<ExecRow>,
        group_by: &[(String, PlanExpr)],
        aggregates: &[(String, AggregateExpr)],
    ) -> Result<Vec<ExecRow>> {
        // Cypher rule: ungrouped aggregation (e.g., `RETURN count(*)`) over 0 rows produces 1 row.
        if input_rows.is_empty() {
            if group_by.is_empty() {
                let mut row = ExecRow::with_capacity(aggregates.len());
                for (name, _agg) in aggregates {
                    row.set(name, BindingValue::Eval(EvalValue::from(0_i64)));
                }
                return Ok(vec![row]);
            }
            return Ok(Vec::new());
        }

        let mut group_index: HashMap<Vec<DistinctKey>, usize> = HashMap::new();
        let mut group_values: Vec<Vec<EvalValue>> = Vec::new();
        let mut group_accs: Vec<Vec<AggAccumulator>> = Vec::new();

        for row in &input_rows {
            let mut eval_keys = Vec::with_capacity(group_by.len());
            let mut hash_keys = Vec::with_capacity(group_by.len());
            for (_name, expr) in group_by {
                let v = eval_expr(store, row, expr)?;
                hash_keys.push(DistinctKey::from_eval(&v));
                eval_keys.push(v);
            }

            let g_idx = if let Some(&idx) = group_index.get(&hash_keys) {
                idx
            } else {
                let idx = group_values.len();
                group_index.insert(hash_keys, idx);
                group_values.push(eval_keys);
                let accs = aggregates
                    .iter()
                    .map(|(_, agg)| match agg {
                        AggregateExpr::CountStar => AggAccumulator::Count(0),
                        AggregateExpr::Count { distinct: false, .. } => AggAccumulator::Count(0),
                        AggregateExpr::Count { distinct: true, .. } => {
                            AggAccumulator::CountDistinct(HashSet::new())
                        }
                    })
                    .collect();
                group_accs.push(accs);
                idx
            };

            for (agg_idx, (_name, agg)) in aggregates.iter().enumerate() {
                match agg {
                    AggregateExpr::CountStar => {
                        if let AggAccumulator::Count(c) = &mut group_accs[g_idx][agg_idx] {
                            *c += 1;
                        }
                    }
                    AggregateExpr::Count { expr, distinct } => {
                        let v = eval_expr(store, row, expr)?;
                        if !v.is_null() {
                            if *distinct {
                                if let AggAccumulator::CountDistinct(set) =
                                    &mut group_accs[g_idx][agg_idx]
                                {
                                    set.insert(DistinctKey::from_eval(&v));
                                }
                            } else if let AggAccumulator::Count(c) = &mut group_accs[g_idx][agg_idx]
                            {
                                *c += 1;
                            }
                        }
                    }
                }
            }
        }

        let mut out = Vec::with_capacity(group_values.len());
        for (keys, accs) in group_values.into_iter().zip(group_accs) {
            let mut row = ExecRow::with_capacity(group_by.len() + aggregates.len());
            for ((name, _), val) in group_by.iter().zip(keys) {
                row.set(name, BindingValue::Eval(val));
            }
            for ((name, _), acc) in aggregates.iter().zip(accs) {
                let count = match acc {
                    AggAccumulator::Count(c) => c as i64,
                    AggAccumulator::CountDistinct(set) => set.len() as i64,
                };
                row.set(name, BindingValue::Eval(EvalValue::from(count)));
            }
            out.push(row);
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
                row.set(&alias, BindingValue::Eval(val));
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

#[derive(Debug)]
struct VarExpandFrame {
    neighbors: Vec<AdjEntry>,
    next_idx: usize,
}

#[derive(Debug)]
enum AggAccumulator {
    Count(usize),
    CountDistinct(HashSet<DistinctKey>),
}

#[derive(Debug, Clone)]
enum BindingValue {
    Node(NodeId),
    Edge(EdgeId),
    EdgeList(Vec<EdgeId>),
    Path {
        nodes: Vec<NodeId>,
        edges: Vec<EdgeId>,
    },
    Eval(EvalValue),
}

impl BindingValue {
    const fn type_name(&self) -> &'static str {
        match self {
            Self::Node(_) => "Node",
            Self::Edge(_) => "Relationship",
            Self::EdgeList(_) => "List<Relationship>",
            Self::Path { .. } => "Path",
            Self::Eval(v) => v.type_name(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ExecRow {
    bindings: Vec<(String, BindingValue)>,
    used_edges: Vec<EdgeId>,
    projected: Vec<EvalValue>,
}

impl ExecRow {
    fn with_capacity(cap: usize) -> Self {
        Self {
            bindings: Vec::with_capacity(cap),
            used_edges: Vec::new(),
            projected: Vec::new(),
        }
    }

    #[inline]
    fn get(&self, name: &str) -> Option<&BindingValue> {
        self.bindings
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }

    fn set(&mut self, name: &str, value: BindingValue) {
        if let Some((_, existing)) = self.bindings.iter_mut().find(|(k, _)| k == name) {
            *existing = value;
        } else {
            self.bindings.push((name.to_owned(), value));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CanonicalNumber {
    Int(i64),
    FloatBits(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DistinctKey {
    Null,
    Bool(bool),
    Number(CanonicalNumber),
    String(String),
    List(Vec<DistinctKey>),
    Node(NodeId),
    Edge(EdgeId),
    Path(Vec<NodeId>, Vec<EdgeId>),
}

impl DistinctKey {
    fn from_property(v: &PropertyValue) -> Self {
        match v {
            PropertyValue::Null => Self::Null,
            PropertyValue::Bool(b) => Self::Bool(*b),
            PropertyValue::Int(i) => Self::Number(CanonicalNumber::Int(*i)),
            PropertyValue::Float(f) => Self::Number(canonical_float(*f)),
            PropertyValue::String(s) => Self::String(s.clone()),
            PropertyValue::List(items) => {
                Self::List(items.iter().map(Self::from_property).collect())
            }
        }
    }

    fn from_eval(v: &EvalValue) -> Self {
        match v {
            EvalValue::Scalar(p) => Self::from_property(p),
            EvalValue::Node(n) => Self::Node(n.id),
            EvalValue::Edge(e) => Self::Edge(e.id),
            EvalValue::Path { nodes, edges } => Self::Path(nodes.clone(), edges.clone()),
        }
    }
}

fn canonical_float(v: f64) -> CanonicalNumber {
    if v.is_nan() {
        return CanonicalNumber::FloatBits(f64::NAN.to_bits());
    }
    if v == 0.0 {
        return CanonicalNumber::Int(0);
    }
    if v.is_finite()
        && v.fract() == 0.0
        && (-9_223_372_036_854_775_808.0_f64..9_223_372_036_854_775_808.0_f64).contains(&v)
    {
        let as_int = v as i64;
        if (as_int as f64) == v {
            return CanonicalNumber::Int(as_int);
        }
    }
    CanonicalNumber::FloatBits(v.to_bits())
}

fn extract_output_columns(plan: &PhysicalPlan) -> Vec<String> {
    match plan {
        PhysicalPlan::Project { items, .. } => items.iter().map(|i| i.output_name.clone()).collect(),
        PhysicalPlan::Distinct { input }
        | PhysicalPlan::Sort { input, .. }
        | PhysicalPlan::SkipLimit { input, .. } => extract_output_columns(input),
        _ => Vec::new(),
    }
}

fn eval_filtered_all_nodes<S: GraphStore>(
    store: &S,
    var: &str,
    predicate: &PlanExpr,
) -> Result<Vec<ExecRow>> {
    let mut out = Vec::new();
    let mut scratch = ExecRow::with_capacity(2);
    scratch.bindings.push((var.to_owned(), BindingValue::Node(NodeId::new(0))));
    let mut err: Option<GraphError> = None;

    store.for_each_node_id(&mut |nid| {
        scratch.bindings[0].1 = BindingValue::Node(nid);
        match eval_expr(store, &scratch, predicate) {
            Ok(v) if v.as_bool() == Some(true) => {
                out.push(scratch.clone());
                ControlFlow::Continue(())
            }
            Ok(_) => ControlFlow::Continue(()),
            Err(e) => {
                err = Some(e);
                ControlFlow::Break(())
            }
        }
    });

    if let Some(e) = err {
        return Err(e);
    }
    Ok(out)
}

fn eval_filtered_label_scan<S: GraphStore>(
    store: &S,
    var: &str,
    label: &str,
    predicate: &PlanExpr,
) -> Result<Vec<ExecRow>> {
    let mut out = Vec::new();
    let mut scratch = ExecRow::with_capacity(2);
    scratch.bindings.push((var.to_owned(), BindingValue::Node(NodeId::new(0))));
    let mut err: Option<GraphError> = None;

    store.for_each_node_with_label(label, &mut |nid| {
        scratch.bindings[0].1 = BindingValue::Node(nid);
        match eval_expr(store, &scratch, predicate) {
            Ok(v) if v.as_bool() == Some(true) => {
                out.push(scratch.clone());
                ControlFlow::Continue(())
            }
            Ok(_) => ControlFlow::Continue(()),
            Err(e) => {
                err = Some(e);
                ControlFlow::Break(())
            }
        }
    });

    if let Some(e) = err {
        return Err(e);
    }
    Ok(out)
}

fn eval_filtered_property_seek<S: GraphStore>(
    store: &S,
    var: &str,
    label: &str,
    property: &str,
    value: &PropertyValue,
    predicate: &PlanExpr,
) -> Result<Vec<ExecRow>> {
    let mut out = Vec::new();
    let mut scratch = ExecRow::with_capacity(2);
    scratch.bindings.push((var.to_owned(), BindingValue::Node(NodeId::new(0))));
    let mut err: Option<GraphError> = None;

    store.for_each_node_by_property(label, property, value, &mut |nid| {
        scratch.bindings[0].1 = BindingValue::Node(nid);
        match eval_expr(store, &scratch, predicate) {
            Ok(v) if v.as_bool() == Some(true) => {
                out.push(scratch.clone());
                ControlFlow::Continue(())
            }
            Ok(_) => ControlFlow::Continue(()),
            Err(e) => {
                err = Some(e);
                ControlFlow::Break(())
            }
        }
    });

    if let Some(e) = err {
        return Err(e);
    }
    Ok(out)
}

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

fn create_or_resolve_node<S: GraphStore>(
    store: &mut S,
    row: &mut ExecRow,
    spec: &crate::plan::NodeSpec,
    stats: &mut ExecutionStats,
) -> Result<NodeId> {
    if let Some(var) = &spec.variable {
        if let Some(existing) = row.get(var) {
            return match existing {
                BindingValue::Node(nid) => {
                    if !spec.labels.is_empty() || !spec.properties.is_empty() {
                        return Err(GraphError::Execution(format!(
                            "cannot redeclare labels or properties on already-bound variable `{var}` in CREATE (use SET instead)"
                        )));
                    }
                    Ok(*nid)
                }
                BindingValue::Eval(EvalValue::Node(n)) => {
                    if !spec.labels.is_empty() || !spec.properties.is_empty() {
                        return Err(GraphError::Execution(format!(
                            "cannot redeclare labels or properties on already-bound variable `{var}` in CREATE (use SET instead)"
                        )));
                    }
                    Ok(n.id)
                }
                other => Err(GraphError::TypeError(format!(
                    "variable `{var}` is already bound to {}, expected Node in CREATE",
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

fn materialize_binding<S: GraphStore>(store: &S, binding: &BindingValue) -> Result<EvalValue> {
    match binding {
        BindingValue::Node(nid) => store
            .get_node(*nid)
            .cloned()
            .map(EvalValue::Node)
            .ok_or(GraphError::NodeNotFound(*nid)),
        BindingValue::Edge(eid) => store
            .get_edge(*eid)
            .cloned()
            .map(EvalValue::Edge)
            .ok_or(GraphError::EdgeNotFound(*eid)),
        BindingValue::EdgeList(eids) => {
            let ids = eids
                .iter()
                .map(|eid| PropertyValue::Int(eid.as_u64() as i64))
                .collect();
            Ok(EvalValue::Scalar(PropertyValue::List(ids)))
        }
        BindingValue::Path { nodes, edges } => Ok(EvalValue::Path {
            nodes: nodes.clone(),
            edges: edges.clone(),
        }),
        BindingValue::Eval(v) => Ok(v.clone()),
    }
}

fn eval_expr_scalar<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    expr: &PlanExpr,
) -> Result<PropertyValue> {
    match eval_expr(store, row, expr)? {
        EvalValue::Scalar(v) => Ok(v),
        other => Err(GraphError::TypeError(format!(
            "property value must be a scalar or list, got {}",
            other.type_name()
        ))),
    }
}

/// Evaluates a `PlanExpr` in the context of `store` and `row` following Cypher three-valued semantics.
fn eval_expr<S: GraphStore>(store: &S, row: &ExecRow, expr: &PlanExpr) -> Result<EvalValue> {
    match expr {
        PlanExpr::Literal(v) => Ok(EvalValue::Scalar(v.clone())),

        PlanExpr::Variable(name) => {
            let binding = row.get(name).ok_or_else(|| {
                GraphError::Execution(format!("unbound variable `{name}`"))
            })?;
            materialize_binding(store, binding)
        }

        PlanExpr::Property { expr: target, key } => {
            // Hot-path: avoid cloning the entire Node/Edge when reading `var.key`.
            if let PlanExpr::Variable(var) = target.as_ref() {
                if let Some(binding) = row.get(var) {
                    return match binding {
                        BindingValue::Node(nid) => {
                            let node = store
                                .get_node(*nid)
                                .ok_or(GraphError::NodeNotFound(*nid))?;
                            Ok(node
                                .property(key)
                                .cloned()
                                .map_or_else(EvalValue::null, EvalValue::Scalar))
                        }
                        BindingValue::Edge(eid) => {
                            let edge = store
                                .get_edge(*eid)
                                .ok_or(GraphError::EdgeNotFound(*eid))?;
                            Ok(edge
                                .property(key)
                                .cloned()
                                .map_or_else(EvalValue::null, EvalValue::Scalar))
                        }
                        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => {
                            Ok(EvalValue::null())
                        }
                        BindingValue::Eval(EvalValue::Node(n)) => Ok(n
                            .property(key)
                            .cloned()
                            .map_or_else(EvalValue::null, EvalValue::Scalar)),
                        BindingValue::Eval(EvalValue::Edge(e)) => Ok(e
                            .property(key)
                            .cloned()
                            .map_or_else(EvalValue::null, EvalValue::Scalar)),
                        other => Err(GraphError::TypeError(format!(
                            "cannot access property `{key}` on {}",
                            other.type_name()
                        ))),
                    };
                }
            }

            let val = eval_expr(store, row, target)?;
            match val {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => Ok(n
                    .property(key)
                    .cloned()
                    .map_or_else(EvalValue::null, EvalValue::Scalar)),
                EvalValue::Edge(e) => Ok(e
                    .property(key)
                    .cloned()
                    .map_or_else(EvalValue::null, EvalValue::Scalar)),
                other => Err(GraphError::TypeError(format!(
                    "cannot access property `{key}` on {}",
                    other.type_name()
                ))),
            }
        }

        PlanExpr::List(items) => {
            let mut vals = Vec::with_capacity(items.len());
            for item in items {
                vals.push(eval_expr_scalar(store, row, item)?);
            }
            Ok(EvalValue::Scalar(PropertyValue::List(vals)))
        }

        PlanExpr::Unary { op, expr: inner } => {
            let val = eval_expr(store, row, inner)?;
            eval_unary(*op, val)
        }

        PlanExpr::Binary { left, op, right } => eval_binary(store, row, left, *op, right),

        PlanExpr::IsNull {
            expr: inner,
            negated,
        } => {
            let val = eval_expr(store, row, inner)?;
            let is_null = val.is_null();
            Ok(EvalValue::from(if *negated { !is_null } else { is_null }))
        }

        PlanExpr::HasLabel {
            expr: target,
            label,
        } => {
            if let PlanExpr::Variable(var) = target.as_ref() {
                if let Some(binding) = row.get(var) {
                    return match binding {
                        BindingValue::Node(nid) => {
                            let node = store
                                .get_node(*nid)
                                .ok_or(GraphError::NodeNotFound(*nid))?;
                            Ok(EvalValue::from(node.has_label(label)))
                        }
                        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => {
                            Ok(EvalValue::null())
                        }
                        BindingValue::Eval(EvalValue::Node(n)) => {
                            Ok(EvalValue::from(n.has_label(label)))
                        }
                        other => Err(GraphError::TypeError(format!(
                            "cannot check label `:{label}` on {}",
                            other.type_name()
                        ))),
                    };
                }
            }
            match eval_expr(store, row, target)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => Ok(EvalValue::from(n.has_label(label))),
                other => Err(GraphError::TypeError(format!(
                    "cannot check label `:{label}` on {}",
                    other.type_name()
                ))),
            }
        }

        PlanExpr::FunctionCall { name, args, .. } => eval_function(store, row, name, args),

        PlanExpr::CountStar => Err(GraphError::Execution(
            "COUNT(*) cannot be evaluated outside an Aggregate operator".to_owned(),
        )),
    }
}

fn eval_unary(op: PlanUnaryOp, val: EvalValue) -> Result<EvalValue> {
    if val.is_null() {
        return Ok(EvalValue::null());
    }
    match op {
        PlanUnaryOp::Not => match val.as_bool() {
            Some(b) => Ok(EvalValue::from(!b)),
            None => Err(GraphError::TypeError(format!(
                "NOT requires Boolean, got {}",
                val.type_name()
            ))),
        },
        PlanUnaryOp::Neg => match val {
            EvalValue::Scalar(PropertyValue::Int(i)) => i
                .checked_neg()
                .map(EvalValue::from)
                .ok_or_else(|| GraphError::Execution("integer overflow in negation".to_owned())),
            EvalValue::Scalar(PropertyValue::Float(f)) => Ok(EvalValue::from(-f)),
            other => Err(GraphError::TypeError(format!(
                "unary `-` requires Number, got {}",
                other.type_name()
            ))),
        },
        PlanUnaryOp::Pos => match val {
            EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i)),
            EvalValue::Scalar(PropertyValue::Float(f)) => Ok(EvalValue::from(f)),
            other => Err(GraphError::TypeError(format!(
                "unary `+` requires Number, got {}",
                other.type_name()
            ))),
        },
    }
}

fn expect_bool_or_null(val: &EvalValue, op_name: &str) -> Result<Option<bool>> {
    match val {
        EvalValue::Scalar(PropertyValue::Null) => Ok(None),
        EvalValue::Scalar(PropertyValue::Bool(b)) => Ok(Some(*b)),
        other => Err(GraphError::TypeError(format!(
            "{op_name} requires Boolean operands, got {}",
            other.type_name()
        ))),
    }
}

fn eval_binary<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    left_expr: &PlanExpr,
    op: PlanBinaryOp,
    right_expr: &PlanExpr,
) -> Result<EvalValue> {
    // Three-valued boolean logic.
    match op {
        PlanBinaryOp::And => {
            let l = expect_bool_or_null(&eval_expr(store, row, left_expr)?, "AND")?;
            if l == Some(false) {
                return Ok(EvalValue::from(false));
            }
            let r = expect_bool_or_null(&eval_expr(store, row, right_expr)?, "AND")?;
            return Ok(match (l, r) {
                (Some(true), Some(true)) => EvalValue::from(true),
                (Some(false), _) | (_, Some(false)) => EvalValue::from(false),
                _ => EvalValue::null(),
            });
        }
        PlanBinaryOp::Or => {
            let l = expect_bool_or_null(&eval_expr(store, row, left_expr)?, "OR")?;
            if l == Some(true) {
                return Ok(EvalValue::from(true));
            }
            let r = expect_bool_or_null(&eval_expr(store, row, right_expr)?, "OR")?;
            return Ok(match (l, r) {
                (Some(true), _) | (_, Some(true)) => EvalValue::from(true),
                (Some(false), Some(false)) => EvalValue::from(false),
                _ => EvalValue::null(),
            });
        }
        PlanBinaryOp::Xor => {
            let l = expect_bool_or_null(&eval_expr(store, row, left_expr)?, "XOR")?;
            let r = expect_bool_or_null(&eval_expr(store, row, right_expr)?, "XOR")?;
            return Ok(match (l, r) {
                (Some(a), Some(b)) => EvalValue::from(a ^ b),
                _ => EvalValue::null(),
            });
        }
        _ => {}
    }

    let lhs = eval_expr(store, row, left_expr)?;
    let rhs = eval_expr(store, row, right_expr)?;

    match op {
        PlanBinaryOp::Eq => Ok(match lhs.eq_cypher(&rhs) {
            Some(b) => EvalValue::from(b),
            None => EvalValue::null(),
        }),
        PlanBinaryOp::Neq => Ok(match lhs.eq_cypher(&rhs) {
            Some(b) => EvalValue::from(!b),
            None => EvalValue::null(),
        }),
        PlanBinaryOp::Lt | PlanBinaryOp::Lte | PlanBinaryOp::Gt | PlanBinaryOp::Gte => {
            if lhs.is_null() || rhs.is_null() {
                return Ok(EvalValue::null());
            }
            let (EvalValue::Scalar(a), EvalValue::Scalar(b)) = (&lhs, &rhs) else {
                return Ok(EvalValue::null());
            };
            let Some(ord) = a.partial_cmp_cypher(b) else {
                return Ok(EvalValue::null());
            };
            let matched = match op {
                PlanBinaryOp::Lt => ord == Ordering::Less,
                PlanBinaryOp::Lte => matches!(ord, Ordering::Less | Ordering::Equal),
                PlanBinaryOp::Gt => ord == Ordering::Greater,
                PlanBinaryOp::Gte => matches!(ord, Ordering::Greater | Ordering::Equal),
                _ => false,
            };
            Ok(EvalValue::from(matched))
        }
        PlanBinaryOp::In => eval_in(&lhs, &rhs),
        PlanBinaryOp::Contains | PlanBinaryOp::StartsWith | PlanBinaryOp::EndsWith => {
            if lhs.is_null() || rhs.is_null() {
                return Ok(EvalValue::null());
            }
            let (Some(a), Some(b)) = (lhs.as_str(), rhs.as_str()) else {
                return Ok(EvalValue::null());
            };
            let matched = match op {
                PlanBinaryOp::Contains => a.contains(b),
                PlanBinaryOp::StartsWith => a.starts_with(b),
                PlanBinaryOp::EndsWith => a.ends_with(b),
                _ => false,
            };
            Ok(EvalValue::from(matched))
        }
        PlanBinaryOp::Add => eval_add(&lhs, &rhs),
        PlanBinaryOp::Sub => eval_arithmetic_sub(&lhs, &rhs),
        PlanBinaryOp::Mul => eval_arithmetic_mul(&lhs, &rhs),
        PlanBinaryOp::Div => eval_arithmetic_div(&lhs, &rhs),
        PlanBinaryOp::Mod => eval_arithmetic_mod(&lhs, &rhs),
        PlanBinaryOp::And | PlanBinaryOp::Or | PlanBinaryOp::Xor => {
            // Already handled above.
            Ok(EvalValue::null())
        }
    }
}

fn eval_in(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if rhs.is_null() {
        return Ok(EvalValue::null());
    }
    let EvalValue::Scalar(PropertyValue::List(items)) = rhs else {
        return Err(GraphError::TypeError(format!(
            "IN right-hand side must be a List, got {}",
            rhs.type_name()
        )));
    };
    if items.is_empty() {
        return Ok(EvalValue::from(false));
    }
    let mut saw_null = false;
    for item in items {
        match lhs.eq_cypher(&EvalValue::Scalar(item.clone())) {
            Some(true) => return Ok(EvalValue::from(true)),
            Some(false) => {}
            None => saw_null = true,
        }
    }
    if saw_null {
        Ok(EvalValue::null())
    } else {
        Ok(EvalValue::from(false))
    }
}

fn eval_add(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    match (lhs, rhs) {
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Int(b))) => a
            .checked_add(*b)
            .map(EvalValue::from)
            .ok_or_else(|| GraphError::Execution("integer overflow in addition".to_owned())),
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            Ok(EvalValue::from(a + b))
        }
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            Ok(EvalValue::from((*a as f64) + b))
        }
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            Ok(EvalValue::from(a + (*b as f64)))
        }
        (
            EvalValue::Scalar(PropertyValue::String(a)),
            EvalValue::Scalar(PropertyValue::String(b)),
        ) => Ok(EvalValue::from(format!("{a}{b}"))),
        (EvalValue::Scalar(PropertyValue::String(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            Ok(EvalValue::from(format!("{a}{b}")))
        }
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::String(b))) => {
            Ok(EvalValue::from(format!("{a}{b}")))
        }
        (
            EvalValue::Scalar(PropertyValue::String(a)),
            EvalValue::Scalar(PropertyValue::Float(b)),
        ) => Ok(EvalValue::from(format!("{a}{b}"))),
        (
            EvalValue::Scalar(PropertyValue::Float(a)),
            EvalValue::Scalar(PropertyValue::String(b)),
        ) => Ok(EvalValue::from(format!("{a}{b}"))),
        (
            EvalValue::Scalar(PropertyValue::String(a)),
            EvalValue::Scalar(PropertyValue::Bool(b)),
        ) => Ok(EvalValue::from(format!("{a}{b}"))),
        (
            EvalValue::Scalar(PropertyValue::Bool(a)),
            EvalValue::Scalar(PropertyValue::String(b)),
        ) => Ok(EvalValue::from(format!("{a}{b}"))),
        (EvalValue::Scalar(PropertyValue::List(a)), EvalValue::Scalar(PropertyValue::List(b))) => {
            let mut combined = Vec::with_capacity(a.len() + b.len());
            combined.extend_from_slice(a);
            combined.extend_from_slice(b);
            Ok(EvalValue::Scalar(PropertyValue::List(combined)))
        }
        _ => Err(GraphError::TypeError(format!(
            "cannot apply `+` to {} and {}",
            lhs.type_name(),
            rhs.type_name()
        ))),
    }
}

fn eval_arithmetic_sub(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    match (lhs, rhs) {
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Int(b))) => a
            .checked_sub(*b)
            .map(EvalValue::from)
            .ok_or_else(|| GraphError::Execution("integer overflow in subtraction".to_owned())),
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            Ok(EvalValue::from(a - b))
        }
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            Ok(EvalValue::from((*a as f64) - b))
        }
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            Ok(EvalValue::from(a - (*b as f64)))
        }
        _ => Err(GraphError::TypeError(format!(
            "cannot apply `-` to {} and {}",
            lhs.type_name(),
            rhs.type_name()
        ))),
    }
}

fn eval_arithmetic_mul(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    match (lhs, rhs) {
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Int(b))) => a
            .checked_mul(*b)
            .map(EvalValue::from)
            .ok_or_else(|| GraphError::Execution("integer overflow in multiplication".to_owned())),
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            Ok(EvalValue::from(a * b))
        }
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            Ok(EvalValue::from((*a as f64) * b))
        }
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            Ok(EvalValue::from(a * (*b as f64)))
        }
        _ => Err(GraphError::TypeError(format!(
            "cannot apply `*` to {} and {}",
            lhs.type_name(),
            rhs.type_name()
        ))),
    }
}

fn eval_arithmetic_div(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    match (lhs, rhs) {
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            if *b == 0 {
                return Err(GraphError::Execution("division by zero".to_owned()));
            }
            a.checked_div(*b)
                .map(EvalValue::from)
                .ok_or_else(|| GraphError::Execution("integer overflow in division".to_owned()))
        }
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            if *b == 0.0 {
                return Err(GraphError::Execution("division by zero".to_owned()));
            }
            Ok(EvalValue::from(a / b))
        }
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            if *b == 0.0 {
                return Err(GraphError::Execution("division by zero".to_owned()));
            }
            Ok(EvalValue::from((*a as f64) / b))
        }
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            if *b == 0 {
                return Err(GraphError::Execution("division by zero".to_owned()));
            }
            Ok(EvalValue::from(a / (*b as f64)))
        }
        _ => Err(GraphError::TypeError(format!(
            "cannot apply `/` to {} and {}",
            lhs.type_name(),
            rhs.type_name()
        ))),
    }
}

fn eval_arithmetic_mod(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    match (lhs, rhs) {
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            if *b == 0 {
                return Err(GraphError::Execution("modulo by zero".to_owned()));
            }
            a.checked_rem(*b)
                .map(EvalValue::from)
                .ok_or_else(|| GraphError::Execution("integer overflow in modulo".to_owned()))
        }
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            if *b == 0.0 {
                return Err(GraphError::Execution("modulo by zero".to_owned()));
            }
            Ok(EvalValue::from(a % b))
        }
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Float(b))) => {
            if *b == 0.0 {
                return Err(GraphError::Execution("modulo by zero".to_owned()));
            }
            Ok(EvalValue::from((*a as f64) % b))
        }
        (EvalValue::Scalar(PropertyValue::Float(a)), EvalValue::Scalar(PropertyValue::Int(b))) => {
            if *b == 0 {
                return Err(GraphError::Execution("modulo by zero".to_owned()));
            }
            Ok(EvalValue::from(a % (*b as f64)))
        }
        _ => Err(GraphError::TypeError(format!(
            "cannot apply `%` to {} and {}",
            lhs.type_name(),
            rhs.type_name()
        ))),
    }
}

fn eval_function<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    name: &str,
    args: &[PlanExpr],
) -> Result<EvalValue> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "id" => {
            expect_arity("id", args, 1)?;
            // Fast path: read NodeId / EdgeId directly without cloning Node/Edge.
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(binding) = row.get(var) {
                    return match binding {
                        BindingValue::Node(nid) => Ok(EvalValue::from(nid.as_u64() as i64)),
                        BindingValue::Edge(eid) => Ok(EvalValue::from(eid.as_u64() as i64)),
                        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => {
                            Ok(EvalValue::null())
                        }
                        BindingValue::Eval(EvalValue::Node(n)) => {
                            Ok(EvalValue::from(n.id.as_u64() as i64))
                        }
                        BindingValue::Eval(EvalValue::Edge(e)) => {
                            Ok(EvalValue::from(e.id.as_u64() as i64))
                        }
                        other => Err(GraphError::TypeError(format!(
                            "id() expects Node or Relationship, got {}",
                            other.type_name()
                        ))),
                    };
                }
            }
            match eval_expr(store, row, &args[0])? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => Ok(EvalValue::from(n.id.as_u64() as i64)),
                EvalValue::Edge(e) => Ok(EvalValue::from(e.id.as_u64() as i64)),
                other => Err(GraphError::TypeError(format!(
                    "id() expects Node or Relationship, got {}",
                    other.type_name()
                ))),
            }
        }
        "labels" => {
            expect_arity("labels", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::Node(nid)) = row.get(var) {
                    let node = store
                        .get_node(*nid)
                        .ok_or(GraphError::NodeNotFound(*nid))?;
                    let list = node
                        .labels
                        .iter()
                        .cloned()
                        .map(PropertyValue::String)
                        .collect();
                    return Ok(EvalValue::Scalar(PropertyValue::List(list)));
                }
            }
            match eval_expr(store, row, &args[0])? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => {
                    let list = n
                        .labels
                        .into_iter()
                        .map(PropertyValue::String)
                        .collect();
                    Ok(EvalValue::Scalar(PropertyValue::List(list)))
                }
                other => Err(GraphError::TypeError(format!(
                    "labels() expects Node, got {}",
                    other.type_name()
                ))),
            }
        }
        "type" => {
            expect_arity("type", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::Edge(eid)) = row.get(var) {
                    let edge = store
                        .get_edge(*eid)
                        .ok_or(GraphError::EdgeNotFound(*eid))?;
                    return Ok(EvalValue::from(edge.rel_type.clone()));
                }
            }
            match eval_expr(store, row, &args[0])? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Edge(e) => Ok(EvalValue::from(e.rel_type)),
                other => Err(GraphError::TypeError(format!(
                    "type() expects Relationship, got {}",
                    other.type_name()
                ))),
            }
        }
        "size" => {
            expect_arity("size", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::EdgeList(eids)) = row.get(var) {
                    return Ok(EvalValue::from(eids.len() as i64));
                }
            }
            match eval_expr(store, row, &args[0])? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::List(items)) => {
                    Ok(EvalValue::from(items.len() as i64))
                }
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    Ok(EvalValue::from(s.chars().count() as i64))
                }
                EvalValue::Path { edges, .. } => Ok(EvalValue::from(edges.len() as i64)),
                other => Err(GraphError::TypeError(format!(
                    "size() expects List, String, or Path, got {}",
                    other.type_name()
                ))),
            }
        }
        "length" => {
            expect_arity("length", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::EdgeList(eids)) = row.get(var) {
                    return Ok(EvalValue::from(eids.len() as i64));
                }
            }
            match eval_expr(store, row, &args[0])? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Path { edges, .. } => Ok(EvalValue::from(edges.len() as i64)),
                other => Err(GraphError::TypeError(format!(
                    "length() expects Path, got {}",
                    other.type_name()
                ))),
            }
        }
        "tolower" => {
            expect_arity("toLower", args, 1)?;
            match eval_expr(store, row, &args[0])? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    Ok(EvalValue::from(s.to_lowercase()))
                }
                other => Err(GraphError::TypeError(format!(
                    "toLower() expects String, got {}",
                    other.type_name()
                ))),
            }
        }
        "toupper" => {
            expect_arity("toUpper", args, 1)?;
            match eval_expr(store, row, &args[0])? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    Ok(EvalValue::from(s.to_uppercase()))
                }
                other => Err(GraphError::TypeError(format!(
                    "toUpper() expects String, got {}",
                    other.type_name()
                ))),
            }
        }
        "coalesce" => {
            if args.is_empty() {
                return Err(GraphError::Execution(
                    "coalesce() requires at least 1 argument".to_owned(),
                ));
            }
            for arg in args {
                let v = eval_expr(store, row, arg)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(EvalValue::null())
        }
        "count" => Err(GraphError::Execution(
            "count() cannot be evaluated outside an Aggregate operator".to_owned(),
        )),
        _ => Err(GraphError::Execution(format!(
            "unknown function `{name}`"
        ))),
    }
}

fn expect_arity(name: &str, args: &[PlanExpr], expected: usize) -> Result<()> {
    if args.len() != expected {
        return Err(GraphError::Execution(format!(
            "{name}() expects {expected} argument(s), got {}",
            args.len()
        )));
    }
    Ok(())
}
