//! Runtime row representation, zero-allocation expression evaluation, canonical `DistinctKey`,
//! and all Cypher built-in scalar, entity, path, list, string, and math functions.

use crate::executor::{ExecutionConfig, Executor};
use crate::plan::{
    is_aggregate_function_name, physical_output_columns, LogicalPlan, PlanBinaryOp, PlanExpr,
    PlanListPredicateKind, PlanMapProjectionItem, PlanUnaryOp, Planner,
};
use crate::registry::{ArgRef, FunctionContext, ProcedureRegistry};
use crate::result::{EvalValue, QueryParams};
use graph_core::{EdgeId, GraphError, GraphStore, NodeId, PropertyValue, Result};
use regex::Regex;
use std::cmp::Ordering;
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Borrowed slice of `$param` list elements for zero-clone `UNWIND $param`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ParamListRef<'a> {
    Prop(&'a [PropertyValue]),
    Eval(&'a [EvalValue]),
}

impl<'a> ParamListRef<'a> {
    #[inline]
    pub(crate) fn ptr_eq_prop(self, s: &[PropertyValue]) -> bool {
        matches!(self, Self::Prop(p) if std::ptr::eq(p.as_ptr(), s.as_ptr()) && p.len() == s.len())
    }

    #[inline]
    pub(crate) fn ptr_eq_eval(self, s: &[EvalValue]) -> bool {
        matches!(self, Self::Eval(e) if std::ptr::eq(e.as_ptr(), s.as_ptr()) && e.len() == s.len())
    }

    #[inline]
    pub(crate) fn is_null_at(self, idx: usize) -> bool {
        match self {
            Self::Prop(items) => items.get(idx).map_or(true, PropertyValue::is_null),
            Self::Eval(items) => items.get(idx).map_or(true, EvalValue::is_null),
        }
    }

    #[inline]
    pub(crate) fn get_prop(self, idx: usize) -> Option<&'a PropertyValue> {
        match self {
            Self::Prop(items) => items.get(idx),
            Self::Eval(items) => items.get(idx).and_then(EvalValue::as_scalar),
        }
    }

    #[inline]
    pub(crate) fn get_eval_ref(self, idx: usize) -> Option<&'a EvalValue> {
        match self {
            Self::Prop(_) => None,
            Self::Eval(items) => items.get(idx),
        }
    }

    #[inline]
    pub(crate) fn clone_eval(self, idx: usize) -> Option<EvalValue> {
        match self {
            Self::Prop(items) => items.get(idx).cloned().map(EvalValue::Scalar),
            Self::Eval(items) => items.get(idx).cloned(),
        }
    }
}

/// Per-execution runtime context holding query parameters, executor config, a lock-free
/// compiled regex cache, and borrowed `$param` list slices for zero-clone `UNWIND`.
#[derive(Debug)]
pub(crate) struct ExecCtx<'a> {
    pub(crate) params: &'a QueryParams,
    pub(crate) param_lists: Vec<ParamListRef<'a>>,
    pub(crate) regex_cache: HashMap<String, Regex>,
    pub(crate) config: ExecutionConfig,
    pub(crate) registry: &'a ProcedureRegistry,
}

impl<'a> ExecCtx<'a> {
    #[inline]
    pub(crate) fn new(
        params: &'a QueryParams,
        config: ExecutionConfig,
        registry: &'a ProcedureRegistry,
    ) -> Self {
        Self {
            params,
            param_lists: Vec::new(),
            regex_cache: HashMap::new(),
            config,
            registry,
        }
    }
}

/// Stack-inline edge-isomorphism tracker avoiding heap allocations for up to 4 hops.
#[derive(Debug, Clone)]
pub(crate) struct UsedEdges {
    inline: [EdgeId; 4],
    inline_len: u8,
    overflow: Vec<EdgeId>,
}

impl Default for UsedEdges {
    #[inline]
    fn default() -> Self {
        Self {
            inline: [EdgeId::new(0); 4],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }
}

impl UsedEdges {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        usize::from(self.inline_len) + self.overflow.len()
    }

    #[inline]
    pub(crate) fn contains(&self, id: EdgeId) -> bool {
        let il = usize::from(self.inline_len);
        if il == 0 {
            return false;
        }
        self.inline[..il].contains(&id)
            || (!self.overflow.is_empty() && self.overflow.contains(&id))
    }

    #[inline]
    pub(crate) fn push(&mut self, id: EdgeId) {
        let il = usize::from(self.inline_len);
        if il < 4 {
            self.inline[il] = id;
            self.inline_len += 1;
        } else {
            self.overflow.push(id);
        }
    }

    #[inline]
    pub(crate) fn truncate(&mut self, len: usize) {
        if len <= 4 {
            self.inline_len = len as u8;
            self.overflow.clear();
        } else {
            self.overflow.truncate(len - 4);
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.inline_len = 0;
        self.overflow.clear();
    }

    #[inline]
    pub(crate) fn extend_from_slice(&mut self, ids: &[EdgeId]) {
        for &id in ids {
            self.push(id);
        }
    }

    #[inline]
    pub(crate) fn extend_from_used(&mut self, other: &Self) {
        for &id in &other.inline[..usize::from(other.inline_len)] {
            self.push(id);
        }
        for &id in &other.overflow {
            self.push(id);
        }
    }

    #[inline]
    pub(crate) fn any_overlap(&self, other: &Self) -> bool {
        let inline_slice = &self.inline[..usize::from(self.inline_len)];
        if inline_slice.iter().any(|&id| other.contains(id)) {
            return true;
        }
        self.overflow.iter().any(|&id| other.contains(id))
    }
}

#[derive(Debug, Clone)]
pub(crate) enum BindingValue {
    Node(NodeId),
    Edge(EdgeId),
    EdgeList(Vec<EdgeId>),
    Path {
        nodes: Vec<NodeId>,
        edges: Vec<EdgeId>,
    },
    /// Zero-clone reference into `ExecCtx::param_lists[list_id][elem_idx]` for `UNWIND $param`.
    ParamElem(u32, u32),
    Eval(EvalValue),
}

impl BindingValue {
    #[inline]
    pub(crate) const fn type_name(&self) -> &'static str {
        match self {
            Self::Node(_) => "Node",
            Self::Edge(_) => "Relationship",
            Self::EdgeList(_) => "List<Relationship>",
            Self::Path { .. } => "Path",
            Self::ParamElem(..) => "ParameterElement",
            Self::Eval(v) => v.type_name(),
        }
    }

    /// Converts an `EvalValue` back into a lightweight `BindingValue`, preserving entity IDs
    /// so `WITH`, `UNWIND`, and `GROUP BY` keep live `NodeId`/`EdgeId` references.
    #[inline]
    pub(crate) fn from_eval(val: EvalValue) -> Self {
        match val {
            EvalValue::Node(n) => Self::Node(n.id),
            EvalValue::Edge(e) => Self::Edge(e.id),
            EvalValue::Path { nodes, edges } => Self::Path { nodes, edges },
            other => Self::Eval(other),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ExecRow {
    pub(crate) bindings: Vec<(String, BindingValue)>,
    pub(crate) used_edges: UsedEdges,
    pub(crate) projected: Vec<EvalValue>,
}

impl ExecRow {
    #[inline]
    pub(crate) fn with_capacity(cap: usize) -> Self {
        Self {
            bindings: Vec::with_capacity(cap),
            used_edges: UsedEdges::default(),
            projected: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn get(&self, name: &str) -> Option<&BindingValue> {
        self.bindings
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }

    pub(crate) fn set(&mut self, name: &str, value: BindingValue) {
        if let Some((_, existing)) = self.bindings.iter_mut().rev().find(|(k, _)| k == name) {
            *existing = value;
        } else {
            self.bindings.push((name.to_owned(), value));
        }
    }

    /// Clones only the variable bindings (with fresh empty `used_edges` and `projected`),
    /// used when seeding inner subplans (`OPTIONAL MATCH`, `MERGE`, `EXISTS`).
    pub(crate) fn clone_bindings_only(&self) -> Self {
        Self {
            bindings: self.bindings.clone(),
            used_edges: UsedEdges::default(),
            projected: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum CanonicalNumber {
    Int(i64),
    FloatBits(u64),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DistinctKey {
    Null,
    Bool(bool),
    Number(CanonicalNumber),
    String(String),
    List(Vec<DistinctKey>),
    Map(Vec<(String, DistinctKey)>),
    Node(NodeId),
    Edge(EdgeId),
    Path(Vec<NodeId>, Vec<EdgeId>),
}

impl DistinctKey {
    pub(crate) fn from_property(v: &PropertyValue) -> Self {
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

    pub(crate) fn from_eval(v: &EvalValue) -> Self {
        match v {
            EvalValue::Scalar(p) => Self::from_property(p),
            EvalValue::Node(n) => Self::Node(n.id),
            EvalValue::Edge(e) => Self::Edge(e.id),
            EvalValue::Path { nodes, edges } => Self::Path(nodes.clone(), edges.clone()),
            EvalValue::Map(map) => Self::Map(
                map.iter()
                    .map(|(k, val)| (k.clone(), Self::from_eval(val)))
                    .collect(),
            ),
            EvalValue::List(items) => Self::List(items.iter().map(Self::from_eval).collect()),
        }
    }
}

pub(crate) fn canonical_float(v: f64) -> CanonicalNumber {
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

pub(crate) fn materialize_binding<S: GraphStore>(
    store: &S,
    binding: &BindingValue,
    ctx: &ExecCtx<'_>,
) -> Result<EvalValue> {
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
        BindingValue::ParamElem(list_id, elem_idx) => Ok(ctx
            .param_lists
            .get(*list_id as usize)
            .and_then(|items| items.clone_eval(*elem_idx as usize))
            .unwrap_or_else(EvalValue::null)),
        BindingValue::Eval(v) => Ok(v.clone()),
    }
}

/// Zero-copy borrowed key handle for `PropertyIndexJoin` that never borrows from `ExecRow`
/// or `ExecCtx`, allowing `emit(row, ctx)` to mutate both inside the index callback.
pub(crate) enum IndexKeyRef<'a> {
    Skip,
    Ref(&'a PropertyValue),
    Owned(PropertyValue),
}

pub(crate) fn try_borrow_index_key<'a, S: GraphStore>(
    store: &'a S,
    row: &ExecRow,
    expr: &'a PlanExpr,
    params: &'a QueryParams,
    param_lists: &[ParamListRef<'a>],
) -> Result<Option<IndexKeyRef<'a>>> {
    match expr {
        PlanExpr::Literal(pv) => {
            if pv.is_null() {
                Ok(Some(IndexKeyRef::Skip))
            } else {
                Ok(Some(IndexKeyRef::Ref(pv)))
            }
        }
        PlanExpr::Parameter(name) => {
            let val = params.get(name).ok_or_else(|| {
                GraphError::Execution(format!("missing query parameter: ${name}"))
            })?;
            match val {
                EvalValue::Scalar(pv) if !pv.is_null() => Ok(Some(IndexKeyRef::Ref(pv))),
                _ => Ok(Some(IndexKeyRef::Skip)),
            }
        }
        PlanExpr::Variable(var) => {
            let Some(binding) = row.get(var) else {
                return Ok(None);
            };
            match binding {
                BindingValue::ParamElem(lid, eidx) => {
                    let Some(list_ref) = param_lists.get(*lid as usize) else {
                        return Ok(Some(IndexKeyRef::Skip));
                    };
                    if let Some(pv) = list_ref.get_prop(*eidx as usize) {
                        if pv.is_null() {
                            Ok(Some(IndexKeyRef::Skip))
                        } else {
                            Ok(Some(IndexKeyRef::Ref(pv)))
                        }
                    } else {
                        Ok(Some(IndexKeyRef::Skip))
                    }
                }
                BindingValue::Eval(EvalValue::Scalar(pv)) => {
                    if pv.is_null() {
                        Ok(Some(IndexKeyRef::Skip))
                    } else {
                        Ok(Some(IndexKeyRef::Owned(pv.clone())))
                    }
                }
                BindingValue::Node(_)
                | BindingValue::Edge(_)
                | BindingValue::EdgeList(_)
                | BindingValue::Path { .. }
                | BindingValue::Eval(_) => Ok(Some(IndexKeyRef::Skip)),
            }
        }
        PlanExpr::Index {
            expr: target,
            index,
        } => {
            let PlanExpr::Variable(var) = target.as_ref() else {
                return Ok(None);
            };
            let Some(BindingValue::ParamElem(lid, eidx)) = row.get(var) else {
                return Ok(None);
            };
            let Some(list_ref) = param_lists.get(*lid as usize) else {
                return Ok(Some(IndexKeyRef::Skip));
            };
            match (list_ref, index.as_ref()) {
                (ParamListRef::Prop(items), PlanExpr::Literal(PropertyValue::Int(raw_idx))) => {
                    match items.get(*eidx as usize) {
                        Some(PropertyValue::Null) | None => Ok(Some(IndexKeyRef::Skip)),
                        Some(PropertyValue::List(elems)) => {
                            let len = elems.len() as i64;
                            let pos = if *raw_idx < 0 {
                                len + *raw_idx
                            } else {
                                *raw_idx
                            };
                            if pos < 0 || pos >= len {
                                Ok(Some(IndexKeyRef::Skip))
                            } else {
                                let elem = &elems[pos as usize];
                                if elem.is_null() {
                                    Ok(Some(IndexKeyRef::Skip))
                                } else {
                                    Ok(Some(IndexKeyRef::Ref(elem)))
                                }
                            }
                        }
                        _ => Ok(None),
                    }
                }
                (ParamListRef::Eval(items), PlanExpr::Literal(PropertyValue::Int(raw_idx))) => {
                    match items.get(*eidx as usize) {
                        Some(EvalValue::Scalar(PropertyValue::List(elems))) => {
                            let len = elems.len() as i64;
                            let pos = if *raw_idx < 0 {
                                len + *raw_idx
                            } else {
                                *raw_idx
                            };
                            if pos < 0 || pos >= len {
                                Ok(Some(IndexKeyRef::Skip))
                            } else {
                                let elem = &elems[pos as usize];
                                if elem.is_null() {
                                    Ok(Some(IndexKeyRef::Skip))
                                } else {
                                    Ok(Some(IndexKeyRef::Ref(elem)))
                                }
                            }
                        }
                        Some(EvalValue::List(elems)) => {
                            let len = elems.len() as i64;
                            let pos = if *raw_idx < 0 {
                                len + *raw_idx
                            } else {
                                *raw_idx
                            };
                            if pos < 0 || pos >= len {
                                Ok(Some(IndexKeyRef::Skip))
                            } else if let Some(pv) = elems[pos as usize].as_scalar() {
                                if pv.is_null() {
                                    Ok(Some(IndexKeyRef::Skip))
                                } else {
                                    Ok(Some(IndexKeyRef::Ref(pv)))
                                }
                            } else {
                                Ok(Some(IndexKeyRef::Skip))
                            }
                        }
                        Some(EvalValue::Scalar(PropertyValue::Null)) | None => {
                            Ok(Some(IndexKeyRef::Skip))
                        }
                        _ => Ok(None),
                    }
                }
                (ParamListRef::Eval(items), PlanExpr::Literal(PropertyValue::String(key))) => {
                    match items.get(*eidx as usize) {
                        Some(EvalValue::Map(map)) => match map.get(key) {
                            Some(EvalValue::Scalar(pv)) if !pv.is_null() => {
                                Ok(Some(IndexKeyRef::Ref(pv)))
                            }
                            _ => Ok(Some(IndexKeyRef::Skip)),
                        },
                        Some(EvalValue::Scalar(PropertyValue::Null)) | None => {
                            Ok(Some(IndexKeyRef::Skip))
                        }
                        _ => Ok(None),
                    }
                }
                _ => Ok(None),
            }
        }
        PlanExpr::Property { expr: target, key } => {
            let PlanExpr::Variable(var) = target.as_ref() else {
                return Ok(None);
            };
            let Some(binding) = row.get(var) else {
                return Ok(None);
            };
            match binding {
                BindingValue::Node(nid) => {
                    let node = store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                    Ok(Some(match node.property(key) {
                        Some(p) if !p.is_null() => IndexKeyRef::Ref(p),
                        _ => IndexKeyRef::Skip,
                    }))
                }
                BindingValue::Edge(eid) => {
                    let edge = store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                    Ok(Some(match edge.property(key) {
                        Some(p) if !p.is_null() => IndexKeyRef::Ref(p),
                        _ => IndexKeyRef::Skip,
                    }))
                }
                BindingValue::ParamElem(lid, eidx) => {
                    let Some(list_ref) = param_lists.get(*lid as usize) else {
                        return Ok(Some(IndexKeyRef::Skip));
                    };
                    match list_ref.get_eval_ref(*eidx as usize) {
                        Some(EvalValue::Map(map)) => Ok(Some(match map.get(key) {
                            Some(EvalValue::Scalar(pv)) if !pv.is_null() => IndexKeyRef::Ref(pv),
                            _ => IndexKeyRef::Skip,
                        })),
                        Some(EvalValue::Node(node)) => Ok(Some(match node.property(key) {
                            Some(pv) if !pv.is_null() => IndexKeyRef::Ref(pv),
                            _ => IndexKeyRef::Skip,
                        })),
                        Some(EvalValue::Edge(edge)) => Ok(Some(match edge.property(key) {
                            Some(pv) if !pv.is_null() => IndexKeyRef::Ref(pv),
                            _ => IndexKeyRef::Skip,
                        })),
                        Some(EvalValue::Scalar(PropertyValue::Null)) | None => {
                            Ok(Some(IndexKeyRef::Skip))
                        }
                        _ => Ok(None),
                    }
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

pub(crate) fn eval_to_property_value(val: EvalValue) -> Result<PropertyValue> {
    match val {
        EvalValue::Scalar(v) => Ok(v),
        EvalValue::List(items) => {
            let mut pvs = Vec::with_capacity(items.len());
            for item in items {
                pvs.push(eval_to_property_value(item)?);
            }
            Ok(PropertyValue::List(pvs))
        }
        other => Err(GraphError::TypeError(format!(
            "property value must be a scalar or scalar list, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) fn eval_expr_scalar<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<PropertyValue> {
    eval_to_property_value(eval_expr(store, row, expr, ctx)?)
}

/// Evaluates a `SKIP` or `LIMIT` expression into a non-negative `usize`.
pub(crate) fn eval_non_negative_usize<S: GraphStore>(
    store: &S,
    expr: &PlanExpr,
    clause_name: &str,
    ctx: &mut ExecCtx<'_>,
) -> Result<usize> {
    let empty = ExecRow::default();
    let val = eval_expr(store, &empty, expr, ctx)?;
    match val {
        EvalValue::Scalar(PropertyValue::Int(n)) => {
            if n < 0 {
                return Err(GraphError::Execution(format!(
                    "{clause_name} must be a non-negative integer, got {n}"
                )));
            }
            Ok(n as usize)
        }
        other => Err(GraphError::TypeError(format!(
            "{clause_name} expects an Integer, got {}",
            other.type_name()
        ))),
    }
}

pub(crate) enum BorrowedScalar<'a> {
    Null,
    Ref(&'a PropertyValue),
}

/// Allocation-free borrow of `Literal`, `$param`, scalar `Variable`, or `var.prop` directly
/// from `store`, `row`, `params`, or `PlanExpr`, eliminating heap clones in hot predicates
/// and streaming aggregations.
#[inline]
pub(crate) fn try_borrow_scalar<'a, S: GraphStore>(
    store: &'a S,
    row: &'a ExecRow,
    expr: &'a PlanExpr,
    params: &'a QueryParams,
) -> Result<Option<BorrowedScalar<'a>>> {
    match expr {
        PlanExpr::Literal(v) => {
            if v.is_null() {
                Ok(Some(BorrowedScalar::Null))
            } else {
                Ok(Some(BorrowedScalar::Ref(v)))
            }
        }
        PlanExpr::Parameter(name) => {
            let v = params.get(name).ok_or_else(|| {
                GraphError::Execution(format!("missing query parameter: ${name}"))
            })?;
            match v {
                EvalValue::Scalar(pv) if pv.is_null() => Ok(Some(BorrowedScalar::Null)),
                EvalValue::Scalar(pv) => Ok(Some(BorrowedScalar::Ref(pv))),
                _ => Ok(None),
            }
        }
        PlanExpr::Variable(var) => {
            let Some(binding) = row.get(var) else {
                return Ok(None);
            };
            match binding {
                BindingValue::Eval(EvalValue::Scalar(p)) => {
                    if p.is_null() {
                        Ok(Some(BorrowedScalar::Null))
                    } else {
                        Ok(Some(BorrowedScalar::Ref(p)))
                    }
                }
                _ => Ok(None),
            }
        }
        PlanExpr::Property { expr: target, key } => {
            let PlanExpr::Variable(var) = target.as_ref() else {
                return Ok(None);
            };
            let Some(binding) = row.get(var) else {
                return Ok(None);
            };
            match binding {
                BindingValue::Node(nid) => {
                    let node = store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                    Ok(Some(match node.property(key) {
                        Some(p) if !p.is_null() => BorrowedScalar::Ref(p),
                        _ => BorrowedScalar::Null,
                    }))
                }
                BindingValue::Edge(eid) => {
                    let edge = store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                    Ok(Some(match edge.property(key) {
                        Some(p) if !p.is_null() => BorrowedScalar::Ref(p),
                        _ => BorrowedScalar::Null,
                    }))
                }
                BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => {
                    Ok(Some(BorrowedScalar::Null))
                }
                BindingValue::Eval(EvalValue::Node(n)) => Ok(Some(match n.property(key) {
                    Some(p) if !p.is_null() => BorrowedScalar::Ref(p),
                    _ => BorrowedScalar::Null,
                })),
                BindingValue::Eval(EvalValue::Edge(e)) => Ok(Some(match e.property(key) {
                    Some(p) if !p.is_null() => BorrowedScalar::Ref(p),
                    _ => BorrowedScalar::Null,
                })),
                BindingValue::Eval(EvalValue::Map(m)) => match m.get(key) {
                    None => Ok(Some(BorrowedScalar::Null)),
                    Some(EvalValue::Scalar(p)) if p.is_null() => Ok(Some(BorrowedScalar::Null)),
                    Some(EvalValue::Scalar(p)) => Ok(Some(BorrowedScalar::Ref(p))),
                    Some(_) => Ok(None),
                },
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Allocation-free boolean predicate evaluator avoiding 88-byte `EvalValue` return moves
/// on hot `Filter` and fused `Expand.post_filter` paths while preserving exact Cypher 3VL.
#[inline]
pub(crate) fn eval_predicate<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<bool> {
    match expr {
        PlanExpr::Binary { left, op, right } => match op {
            PlanBinaryOp::And => {
                if is_guaranteed_bool_or_null(left) && is_guaranteed_bool_or_null(right) {
                    if !eval_predicate(store, row, left, ctx)? {
                        return Ok(false);
                    }
                    return eval_predicate(store, row, right, ctx);
                }
                Ok(eval_expr(store, row, expr, ctx)?.as_bool() == Some(true))
            }
            PlanBinaryOp::Eq
            | PlanBinaryOp::Neq
            | PlanBinaryOp::Lt
            | PlanBinaryOp::Lte
            | PlanBinaryOp::Gt
            | PlanBinaryOp::Gte
            | PlanBinaryOp::Contains
            | PlanBinaryOp::StartsWith
            | PlanBinaryOp::EndsWith
            | PlanBinaryOp::RegexMatch => {
                let params = ctx.params;
                if let (Some(lb), Some(rb)) = (
                    try_borrow_scalar(store, row, left, params)?,
                    try_borrow_scalar(store, row, right, params)?,
                ) {
                    return eval_borrowed_predicate(lb, *op, rb, ctx);
                }
                Ok(eval_expr(store, row, expr, ctx)?.as_bool() == Some(true))
            }
            _ => Ok(eval_expr(store, row, expr, ctx)?.as_bool() == Some(true)),
        },
        PlanExpr::IsNull {
            expr: inner,
            negated,
        } => {
            if let Some(borrowed) = try_borrow_scalar(store, row, inner, ctx.params)? {
                let is_null = matches!(borrowed, BorrowedScalar::Null);
                return Ok(if *negated { !is_null } else { is_null });
            }
            let val = eval_expr(store, row, inner, ctx)?;
            let is_null = val.is_null();
            Ok(if *negated { !is_null } else { is_null })
        }
        PlanExpr::HasLabel {
            expr: target,
            label,
        } => {
            if let PlanExpr::Variable(var) = target.as_ref() {
                if let Some(BindingValue::Node(nid)) = row.get(var) {
                    let node = store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                    return Ok(node.has_label(label));
                }
            }
            Ok(eval_expr(store, row, expr, ctx)?.as_bool() == Some(true))
        }
        _ => Ok(eval_expr(store, row, expr, ctx)?.as_bool() == Some(true)),
    }
}

#[inline]
fn is_guaranteed_bool_or_null(expr: &PlanExpr) -> bool {
    match expr {
        PlanExpr::Binary {
            op:
                PlanBinaryOp::Eq
                | PlanBinaryOp::Neq
                | PlanBinaryOp::Lt
                | PlanBinaryOp::Lte
                | PlanBinaryOp::Gt
                | PlanBinaryOp::Gte
                | PlanBinaryOp::Contains
                | PlanBinaryOp::StartsWith
                | PlanBinaryOp::EndsWith
                | PlanBinaryOp::RegexMatch,
            ..
        }
        | PlanExpr::IsNull { .. }
        | PlanExpr::HasLabel { .. } => true,
        PlanExpr::Binary {
            left,
            op: PlanBinaryOp::And,
            right,
        } => is_guaranteed_bool_or_null(left) && is_guaranteed_bool_or_null(right),
        _ => false,
    }
}

#[inline]
fn eval_borrowed_predicate(
    lhs: BorrowedScalar<'_>,
    op: PlanBinaryOp,
    rhs: BorrowedScalar<'_>,
    ctx: &mut ExecCtx<'_>,
) -> Result<bool> {
    let (BorrowedScalar::Ref(a), BorrowedScalar::Ref(b)) = (lhs, rhs) else {
        return Ok(false);
    };
    match op {
        PlanBinaryOp::Eq => Ok(a.eq_cypher(b) == Some(true)),
        PlanBinaryOp::Neq => Ok(a.eq_cypher(b) == Some(false)),
        PlanBinaryOp::Lt | PlanBinaryOp::Lte | PlanBinaryOp::Gt | PlanBinaryOp::Gte => {
            let Some(ord) = a.partial_cmp_cypher(b) else {
                return Ok(false);
            };
            Ok(match op {
                PlanBinaryOp::Lt => ord == Ordering::Less,
                PlanBinaryOp::Lte => matches!(ord, Ordering::Less | Ordering::Equal),
                PlanBinaryOp::Gt => ord == Ordering::Greater,
                PlanBinaryOp::Gte => matches!(ord, Ordering::Greater | Ordering::Equal),
                _ => false,
            })
        }
        PlanBinaryOp::Contains | PlanBinaryOp::StartsWith | PlanBinaryOp::EndsWith => {
            let (Some(sa), Some(sb)) = (a.as_str(), b.as_str()) else {
                return Ok(false);
            };
            Ok(match op {
                PlanBinaryOp::Contains => sa.contains(sb),
                PlanBinaryOp::StartsWith => sa.starts_with(sb),
                PlanBinaryOp::EndsWith => sa.ends_with(sb),
                _ => false,
            })
        }
        PlanBinaryOp::RegexMatch => {
            let (Some(sa), Some(pattern)) = (a.as_str(), b.as_str()) else {
                return Ok(false);
            };
            eval_regex_strs_bool(sa, pattern, ctx)
        }
        _ => Ok(false),
    }
}

/// Evaluates a `PlanExpr` in the context of `store`, `row`, and `ctx` following Cypher three-valued semantics.
pub(crate) fn eval_expr<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    match expr {
        PlanExpr::Literal(v) => Ok(EvalValue::Scalar(v.clone())),

        PlanExpr::Parameter(name) => ctx
            .params
            .get(name)
            .cloned()
            .ok_or_else(|| GraphError::Execution(format!("missing query parameter: ${name}"))),

        PlanExpr::Variable(name) => {
            let binding = row
                .get(name)
                .ok_or_else(|| GraphError::Execution(format!("unbound variable `{name}`")))?;
            materialize_binding(store, binding, ctx)
        }

        PlanExpr::Wildcard => Err(GraphError::Planning(
            "wildcard `*` cannot be evaluated as an expression".to_owned(),
        )),

        PlanExpr::Property { expr: target, key } => {
            if let PlanExpr::Variable(var) = target.as_ref() {
                if let Some(binding) = row.get(var) {
                    return match binding {
                        BindingValue::Node(nid) => {
                            let node =
                                store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                            Ok(node
                                .property(key)
                                .cloned()
                                .map_or_else(EvalValue::null, EvalValue::Scalar))
                        }
                        BindingValue::Edge(eid) => {
                            let edge =
                                store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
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
                        BindingValue::Eval(EvalValue::Map(m)) => {
                            Ok(m.get(key).cloned().unwrap_or_else(EvalValue::null))
                        }
                        BindingValue::ParamElem(lid, eidx) => {
                            let list_ref = ctx.param_lists.get(*lid as usize).copied();
                            match list_ref {
                                None => Ok(EvalValue::null()),
                                Some(ParamListRef::Prop(items)) => {
                                    match items.get(*eidx as usize) {
                                        None | Some(PropertyValue::Null) => Ok(EvalValue::null()),
                                        Some(pv) => Err(GraphError::TypeError(format!(
                                            "cannot access property `{key}` on {}",
                                            EvalValue::Scalar(pv.clone()).type_name()
                                        ))),
                                    }
                                }
                                Some(ParamListRef::Eval(items)) => {
                                    match items.get(*eidx as usize) {
                                        None | Some(EvalValue::Scalar(PropertyValue::Null)) => {
                                            Ok(EvalValue::null())
                                        }
                                        Some(EvalValue::Map(m)) => {
                                            Ok(m.get(key).cloned().unwrap_or_else(EvalValue::null))
                                        }
                                        Some(EvalValue::Node(n)) => Ok(n
                                            .property(key)
                                            .cloned()
                                            .map_or_else(EvalValue::null, EvalValue::Scalar)),
                                        Some(EvalValue::Edge(e)) => Ok(e
                                            .property(key)
                                            .cloned()
                                            .map_or_else(EvalValue::null, EvalValue::Scalar)),
                                        Some(other) => Err(GraphError::TypeError(format!(
                                            "cannot access property `{key}` on {}",
                                            other.type_name()
                                        ))),
                                    }
                                }
                            }
                        }
                        other => Err(GraphError::TypeError(format!(
                            "cannot access property `{key}` on {}",
                            other.type_name()
                        ))),
                    };
                }
            }

            let val = eval_expr(store, row, target, ctx)?;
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
                EvalValue::Map(mut m) => Ok(m.remove(key).unwrap_or_else(EvalValue::null)),
                other => Err(GraphError::TypeError(format!(
                    "cannot access property `{key}` on {}",
                    other.type_name()
                ))),
            }
        }

        PlanExpr::List(items) => {
            let mut vals = Vec::with_capacity(items.len());
            for item in items {
                vals.push(eval_expr(store, row, item, ctx)?);
            }
            Ok(EvalValue::from_list(vals))
        }

        PlanExpr::Map(entries) => {
            let mut map = BTreeMap::new();
            for (k, v_expr) in entries {
                let v = eval_expr(store, row, v_expr, ctx)?;
                map.insert(k.clone(), v);
            }
            Ok(EvalValue::Map(map))
        }

        PlanExpr::Unary { op, expr: inner } => {
            let val = eval_expr(store, row, inner, ctx)?;
            eval_unary(*op, val)
        }

        PlanExpr::Binary { left, op, right } => eval_binary(store, row, left, *op, right, ctx),

        PlanExpr::IsNull {
            expr: inner,
            negated,
        } => {
            if let Some(borrowed) = try_borrow_scalar(store, row, inner, ctx.params)? {
                let is_null = matches!(borrowed, BorrowedScalar::Null);
                return Ok(EvalValue::from(if *negated { !is_null } else { is_null }));
            }
            let val = eval_expr(store, row, inner, ctx)?;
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
                            let node =
                                store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                            Ok(EvalValue::from(node.has_label(label)))
                        }
                        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => {
                            Ok(EvalValue::null())
                        }
                        BindingValue::ParamElem(lid, eidx) => {
                            let list_ref = ctx.param_lists.get(*lid as usize).copied();
                            match list_ref {
                                None => Ok(EvalValue::null()),
                                Some(ParamListRef::Prop(items)) => {
                                    match items.get(*eidx as usize) {
                                        None | Some(PropertyValue::Null) => Ok(EvalValue::null()),
                                        Some(pv) => Err(GraphError::TypeError(format!(
                                            "cannot check label `:{label}` on {}",
                                            EvalValue::Scalar(pv.clone()).type_name()
                                        ))),
                                    }
                                }
                                Some(ParamListRef::Eval(items)) => {
                                    match items.get(*eidx as usize) {
                                        None | Some(EvalValue::Scalar(PropertyValue::Null)) => {
                                            Ok(EvalValue::null())
                                        }
                                        Some(EvalValue::Node(n)) => {
                                            Ok(EvalValue::from(n.has_label(label)))
                                        }
                                        Some(other) => Err(GraphError::TypeError(format!(
                                            "cannot check label `:{label}` on {}",
                                            other.type_name()
                                        ))),
                                    }
                                }
                            }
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
            match eval_expr(store, row, target, ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => Ok(EvalValue::from(n.has_label(label))),
                other => Err(GraphError::TypeError(format!(
                    "cannot check label `:{label}` on {}",
                    other.type_name()
                ))),
            }
        }

        PlanExpr::Index {
            expr: target,
            index,
        } => eval_index(store, row, target, index, ctx),

        PlanExpr::Slice {
            expr: target,
            start,
            end,
        } => eval_slice(store, row, target, start.as_deref(), end.as_deref(), ctx),

        PlanExpr::Case {
            operand,
            when_clauses,
            else_expr,
        } => eval_case(
            store,
            row,
            operand.as_deref(),
            when_clauses,
            else_expr.as_deref(),
            ctx,
        ),

        PlanExpr::ListComprehension {
            variable,
            list,
            filter,
            map,
        } => eval_list_comprehension(
            store,
            row,
            variable,
            list,
            filter.as_deref(),
            map.as_deref(),
            ctx,
        ),

        PlanExpr::ListPredicate {
            kind,
            variable,
            list,
            predicate,
        } => eval_list_predicate(store, row, *kind, variable, list, predicate, ctx),

        PlanExpr::Reduce(red) => eval_reduce(
            store,
            row,
            &red.accumulator,
            &red.init,
            &red.variable,
            &red.list,
            &red.expr,
            ctx,
        ),

        PlanExpr::MapProjection { expr: base, items } => {
            eval_map_projection(store, row, base, items, ctx)
        }

        PlanExpr::ExistsPattern(pat) => eval_exists_pattern(store, row, pat, ctx),

        PlanExpr::ExistsExpr(inner) => {
            if let Some(borrowed) = try_borrow_scalar(store, row, inner, ctx.params)? {
                return Ok(EvalValue::from(!matches!(borrowed, BorrowedScalar::Null)));
            }
            let val = eval_expr(store, row, inner, ctx)?;
            Ok(EvalValue::from(!val.is_null()))
        }

        PlanExpr::ExistsSubquery(subquery) => eval_exists_subquery(store, row, subquery, ctx),

        PlanExpr::CountSubquery(subquery) => eval_count_subquery(store, row, subquery, ctx),

        PlanExpr::CollectSubquery(subquery) => eval_collect_subquery(store, row, subquery, ctx),

        PlanExpr::FunctionCall { name, args, .. } => eval_function(store, row, name, args, ctx),

        PlanExpr::CountStar => Err(GraphError::Execution(
            "COUNT(*) cannot be evaluated outside an Aggregate operator".to_owned(),
        )),
    }
}

fn eval_index<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    target_expr: &PlanExpr,
    index_expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    if let PlanExpr::Variable(var) = target_expr {
        if let Some(BindingValue::ParamElem(lid, eidx)) = row.get(var) {
            if let Some(list_ref) = ctx.param_lists.get(*lid as usize).copied() {
                match list_ref {
                    ParamListRef::Prop(items) => {
                        if let Some(PropertyValue::List(elems)) = items.get(*eidx as usize) {
                            let items_len = elems.len();
                            let index = eval_expr(store, row, index_expr, ctx)?;
                            if index.is_null() {
                                return Ok(EvalValue::null());
                            }
                            let Some(i) = index.as_i64() else {
                                return Err(GraphError::TypeError(format!(
                                    "list index must be an Integer, got {}",
                                    index.type_name()
                                )));
                            };
                            let len = items_len as i64;
                            let pos = if i < 0 { len + i } else { i };
                            return if pos < 0 || pos >= len {
                                Ok(EvalValue::null())
                            } else {
                                let elem = ctx
                                    .param_lists
                                    .get(*lid as usize)
                                    .and_then(|lr| lr.get_prop(*eidx as usize))
                                    .and_then(|pv| pv.as_list())
                                    .and_then(|list| list.get(pos as usize))
                                    .cloned()
                                    .unwrap_or(PropertyValue::Null);
                                Ok(EvalValue::Scalar(elem))
                            };
                        }
                    }
                    ParamListRef::Eval(items) => match items.get(*eidx as usize) {
                        Some(EvalValue::Scalar(PropertyValue::List(elems))) => {
                            let items_len = elems.len();
                            let index = eval_expr(store, row, index_expr, ctx)?;
                            if index.is_null() {
                                return Ok(EvalValue::null());
                            }
                            let Some(i) = index.as_i64() else {
                                return Err(GraphError::TypeError(format!(
                                    "list index must be an Integer, got {}",
                                    index.type_name()
                                )));
                            };
                            let len = items_len as i64;
                            let pos = if i < 0 { len + i } else { i };
                            return if pos < 0 || pos >= len {
                                Ok(EvalValue::null())
                            } else {
                                let elem = ctx
                                    .param_lists
                                    .get(*lid as usize)
                                    .and_then(|lr| lr.get_prop(*eidx as usize))
                                    .and_then(|pv| pv.as_list())
                                    .and_then(|list| list.get(pos as usize))
                                    .cloned()
                                    .unwrap_or(PropertyValue::Null);
                                Ok(EvalValue::Scalar(elem))
                            };
                        }
                        Some(EvalValue::List(elems)) => {
                            let items_len = elems.len();
                            let index = eval_expr(store, row, index_expr, ctx)?;
                            if index.is_null() {
                                return Ok(EvalValue::null());
                            }
                            let Some(i) = index.as_i64() else {
                                return Err(GraphError::TypeError(format!(
                                    "list index must be an Integer, got {}",
                                    index.type_name()
                                )));
                            };
                            let len = items_len as i64;
                            let pos = if i < 0 { len + i } else { i };
                            return if pos < 0 || pos >= len {
                                Ok(EvalValue::null())
                            } else {
                                let elem = ctx
                                    .param_lists
                                    .get(*lid as usize)
                                    .and_then(|lr| lr.get_eval_ref(*eidx as usize))
                                    .and_then(|ev| match ev {
                                        EvalValue::List(list) => list.get(pos as usize).cloned(),
                                        _ => None,
                                    })
                                    .unwrap_or_else(EvalValue::null);
                                Ok(elem)
                            };
                        }
                        Some(EvalValue::Map(_)) => {
                            let index = eval_expr(store, row, index_expr, ctx)?;
                            if index.is_null() {
                                return Ok(EvalValue::null());
                            }
                            let Some(key) = index.as_str() else {
                                return Err(GraphError::TypeError(format!(
                                    "map subscript key must be a String, got {}",
                                    index.type_name()
                                )));
                            };
                            let val = ctx
                                .param_lists
                                .get(*lid as usize)
                                .and_then(|lr| lr.get_eval_ref(*eidx as usize))
                                .and_then(EvalValue::as_map)
                                .and_then(|m| m.get(key).cloned())
                                .unwrap_or_else(EvalValue::null);
                            return Ok(val);
                        }
                        _ => {}
                    },
                }
            }
        }
    }

    let target = eval_expr(store, row, target_expr, ctx)?;
    let index = eval_expr(store, row, index_expr, ctx)?;
    if target.is_null() || index.is_null() {
        return Ok(EvalValue::null());
    }
    match target {
        EvalValue::Scalar(PropertyValue::List(items)) => {
            let Some(i) = index.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "list index must be an Integer, got {}",
                    index.type_name()
                )));
            };
            let len = items.len() as i64;
            let pos = if i < 0 { len + i } else { i };
            if pos < 0 || pos >= len {
                Ok(EvalValue::null())
            } else {
                Ok(EvalValue::Scalar(items[pos as usize].clone()))
            }
        }
        EvalValue::List(items) => {
            let Some(i) = index.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "list index must be an Integer, got {}",
                    index.type_name()
                )));
            };
            let len = items.len() as i64;
            let pos = if i < 0 { len + i } else { i };
            if pos < 0 || pos >= len {
                Ok(EvalValue::null())
            } else {
                Ok(items[pos as usize].clone())
            }
        }
        EvalValue::Map(mut map) => {
            let Some(key) = index.as_str() else {
                return Err(GraphError::TypeError(format!(
                    "map subscript key must be a String, got {}",
                    index.type_name()
                )));
            };
            Ok(map.remove(key).unwrap_or_else(EvalValue::null))
        }
        EvalValue::Node(n) => {
            let Some(key) = index.as_str() else {
                return Err(GraphError::TypeError(format!(
                    "node subscript key must be a String, got {}",
                    index.type_name()
                )));
            };
            Ok(n.property(key)
                .cloned()
                .map_or_else(EvalValue::null, EvalValue::Scalar))
        }
        EvalValue::Edge(e) => {
            let Some(key) = index.as_str() else {
                return Err(GraphError::TypeError(format!(
                    "relationship subscript key must be a String, got {}",
                    index.type_name()
                )));
            };
            Ok(e.property(key)
                .cloned()
                .map_or_else(EvalValue::null, EvalValue::Scalar))
        }
        other => Err(GraphError::TypeError(format!(
            "cannot subscript {}",
            other.type_name()
        ))),
    }
}

fn eval_slice<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    target_expr: &PlanExpr,
    start_expr: Option<&PlanExpr>,
    end_expr: Option<&PlanExpr>,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let target = eval_expr(store, row, target_expr, ctx)?;
    if target.is_null() {
        return Ok(EvalValue::null());
    }
    let Some(items) = target.to_list_items() else {
        return Err(GraphError::TypeError(format!(
            "cannot slice {}, expected List",
            target.type_name()
        )));
    };
    let len = items.len() as i64;

    let start_pos: usize = match start_expr {
        None => 0,
        Some(se) => {
            let v = eval_expr(store, row, se, ctx)?;
            if v.is_null() {
                return Ok(EvalValue::null());
            }
            let Some(s) = v.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "slice start must be an Integer, got {}",
                    v.type_name()
                )));
            };
            let resolved = if s < 0 { len + s } else { s };
            resolved.clamp(0, len) as usize
        }
    };

    let end_pos: usize = match end_expr {
        None => items.len(),
        Some(ee) => {
            let v = eval_expr(store, row, ee, ctx)?;
            if v.is_null() {
                return Ok(EvalValue::null());
            }
            let Some(e) = v.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "slice end must be an Integer, got {}",
                    v.type_name()
                )));
            };
            let resolved = if e < 0 { len + e } else { e };
            resolved.clamp(0, len) as usize
        }
    };

    if start_pos >= end_pos {
        return Ok(EvalValue::Scalar(PropertyValue::List(Vec::new())));
    }
    Ok(EvalValue::from_list(items[start_pos..end_pos].to_vec()))
}

fn eval_case<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    operand: Option<&PlanExpr>,
    when_clauses: &[(PlanExpr, PlanExpr)],
    else_expr: Option<&PlanExpr>,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    if let Some(op_expr) = operand {
        // Simple CASE: CASE operand WHEN val THEN res ...
        let op_val = eval_expr(store, row, op_expr, ctx)?;
        if !op_val.is_null() {
            for (when_e, then_e) in when_clauses {
                let w_val = eval_expr(store, row, when_e, ctx)?;
                if op_val.eq_cypher(&w_val) == Some(true) {
                    return eval_expr(store, row, then_e, ctx);
                }
            }
        }
    } else {
        // Searched CASE: CASE WHEN cond THEN res ...
        for (when_e, then_e) in when_clauses {
            let w_val = eval_expr(store, row, when_e, ctx)?;
            if expect_bool_or_null(&w_val, "CASE WHEN")? == Some(true) {
                return eval_expr(store, row, then_e, ctx);
            }
        }
    }

    match else_expr {
        Some(el) => eval_expr(store, row, el, ctx),
        None => Ok(EvalValue::null()),
    }
}

fn eval_list_comprehension<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    variable: &str,
    list_expr: &PlanExpr,
    filter: Option<&PlanExpr>,
    map: Option<&PlanExpr>,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let list_val = eval_expr(store, row, list_expr, ctx)?;
    if list_val.is_null() {
        return Ok(EvalValue::null());
    }
    let Some(items) = list_val.to_list_items() else {
        return Err(GraphError::TypeError(format!(
            "list comprehension expects a List, got {}",
            list_val.type_name()
        )));
    };

    let mut inner_row = row.clone_bindings_only();
    let var_slot = inner_row.bindings.len();
    inner_row
        .bindings
        .push((variable.to_owned(), BindingValue::Eval(EvalValue::null())));

    let mut out = Vec::with_capacity(items.len());
    for elem in items {
        inner_row.bindings[var_slot].1 = BindingValue::from_eval(elem.clone());
        if let Some(f) = filter {
            let pass = eval_expr(store, &inner_row, f, ctx)?;
            if expect_bool_or_null(&pass, "list comprehension WHERE")? != Some(true) {
                continue;
            }
        }
        if let Some(m) = map {
            out.push(eval_expr(store, &inner_row, m, ctx)?);
        } else {
            out.push(elem);
        }
    }

    Ok(EvalValue::from_list(out))
}

#[allow(clippy::too_many_arguments)]
fn eval_list_predicate<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    kind: PlanListPredicateKind,
    variable: &str,
    list_expr: &PlanExpr,
    predicate: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let list_val = eval_expr(store, row, list_expr, ctx)?;
    if list_val.is_null() {
        return Ok(EvalValue::null());
    }
    let Some(items) = list_val.to_list_items() else {
        return Err(GraphError::TypeError(format!(
            "{kind}() expects a List, got {}",
            list_val.type_name()
        )));
    };

    let mut inner_row = row.clone_bindings_only();
    let var_slot = inner_row.bindings.len();
    inner_row
        .bindings
        .push((variable.to_owned(), BindingValue::Eval(EvalValue::null())));

    let mut saw_null = false;
    let mut true_count: usize = 0;

    for elem in items {
        inner_row.bindings[var_slot].1 = BindingValue::from_eval(elem);
        let val = eval_expr(store, &inner_row, predicate, ctx)?;
        let cond = expect_bool_or_null(&val, &kind.to_string())?;
        match kind {
            PlanListPredicateKind::All => match cond {
                Some(false) => return Ok(EvalValue::from(false)),
                None => saw_null = true,
                Some(true) => {}
            },
            PlanListPredicateKind::Any => match cond {
                Some(true) => return Ok(EvalValue::from(true)),
                None => saw_null = true,
                Some(false) => {}
            },
            PlanListPredicateKind::None => match cond {
                Some(true) => return Ok(EvalValue::from(false)),
                None => saw_null = true,
                Some(false) => {}
            },
            PlanListPredicateKind::Single => match cond {
                Some(true) => {
                    true_count += 1;
                    if true_count > 1 {
                        return Ok(EvalValue::from(false));
                    }
                }
                None => saw_null = true,
                Some(false) => {}
            },
        }
    }

    match kind {
        PlanListPredicateKind::All => {
            if saw_null {
                Ok(EvalValue::null())
            } else {
                Ok(EvalValue::from(true))
            }
        }
        PlanListPredicateKind::Any => {
            if saw_null {
                Ok(EvalValue::null())
            } else {
                Ok(EvalValue::from(false))
            }
        }
        PlanListPredicateKind::None => {
            if saw_null {
                Ok(EvalValue::null())
            } else {
                Ok(EvalValue::from(true))
            }
        }
        PlanListPredicateKind::Single => {
            if saw_null {
                Ok(EvalValue::null())
            } else {
                Ok(EvalValue::from(true_count == 1))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_reduce<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    accumulator: &str,
    init_expr: &PlanExpr,
    variable: &str,
    list_expr: &PlanExpr,
    step_expr: &PlanExpr,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let list_val = eval_expr(store, row, list_expr, ctx)?;
    if list_val.is_null() {
        return Ok(EvalValue::null());
    }
    let Some(items) = list_val.to_list_items() else {
        return Err(GraphError::TypeError(format!(
            "REDUCE() expects a List, got {}",
            list_val.type_name()
        )));
    };

    let init_val = eval_expr(store, row, init_expr, ctx)?;
    if items.is_empty() {
        return Ok(init_val);
    }

    let mut inner_row = row.clone_bindings_only();
    let acc_slot = inner_row.bindings.len();
    inner_row
        .bindings
        .push((accumulator.to_owned(), BindingValue::from_eval(init_val)));
    let var_slot = inner_row.bindings.len();
    inner_row
        .bindings
        .push((variable.to_owned(), BindingValue::Eval(EvalValue::null())));

    for elem in items {
        inner_row.bindings[var_slot].1 = BindingValue::from_eval(elem);
        let next = eval_expr(store, &inner_row, step_expr, ctx)?;
        inner_row.bindings[acc_slot].1 = BindingValue::from_eval(next);
    }

    materialize_binding(store, &inner_row.bindings[acc_slot].1, ctx)
}

fn eval_map_projection<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    base_expr: &PlanExpr,
    items: &[PlanMapProjectionItem],
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    // Zero-clone fast path when projecting directly off a bound node or relationship variable.
    if let PlanExpr::Variable(var) = base_expr {
        if let Some(binding) = row.get(var) {
            match binding {
                BindingValue::Node(nid) => {
                    let node = store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                    let mut out = BTreeMap::new();
                    for item in items {
                        match item {
                            PlanMapProjectionItem::AllProperties => {
                                for (k, v) in &node.properties {
                                    out.insert(k.clone(), EvalValue::Scalar(v.clone()));
                                }
                            }
                            PlanMapProjectionItem::Property(key) => {
                                let v = node
                                    .property(key)
                                    .cloned()
                                    .map_or_else(EvalValue::null, EvalValue::Scalar);
                                out.insert(key.clone(), v);
                            }
                            PlanMapProjectionItem::Entry { key, value } => {
                                let v = eval_expr(store, row, value, ctx)?;
                                out.insert(key.clone(), v);
                            }
                        }
                    }
                    return Ok(EvalValue::Map(out));
                }
                BindingValue::Edge(eid) => {
                    let edge = store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                    let mut out = BTreeMap::new();
                    for item in items {
                        match item {
                            PlanMapProjectionItem::AllProperties => {
                                for (k, v) in &edge.properties {
                                    out.insert(k.clone(), EvalValue::Scalar(v.clone()));
                                }
                            }
                            PlanMapProjectionItem::Property(key) => {
                                let v = edge
                                    .property(key)
                                    .cloned()
                                    .map_or_else(EvalValue::null, EvalValue::Scalar);
                                out.insert(key.clone(), v);
                            }
                            PlanMapProjectionItem::Entry { key, value } => {
                                let v = eval_expr(store, row, value, ctx)?;
                                out.insert(key.clone(), v);
                            }
                        }
                    }
                    return Ok(EvalValue::Map(out));
                }
                BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => {
                    return Ok(EvalValue::null());
                }
                _ => {}
            }
        }
    }

    let base = eval_expr(store, row, base_expr, ctx)?;
    if base.is_null() {
        return Ok(EvalValue::null());
    }
    match base {
        EvalValue::Node(node) => {
            let mut out = BTreeMap::new();
            for item in items {
                match item {
                    PlanMapProjectionItem::AllProperties => {
                        for (k, v) in &node.properties {
                            out.insert(k.clone(), EvalValue::Scalar(v.clone()));
                        }
                    }
                    PlanMapProjectionItem::Property(key) => {
                        let v = node
                            .property(key)
                            .cloned()
                            .map_or_else(EvalValue::null, EvalValue::Scalar);
                        out.insert(key.clone(), v);
                    }
                    PlanMapProjectionItem::Entry { key, value } => {
                        let v = eval_expr(store, row, value, ctx)?;
                        out.insert(key.clone(), v);
                    }
                }
            }
            Ok(EvalValue::Map(out))
        }
        EvalValue::Edge(edge) => {
            let mut out = BTreeMap::new();
            for item in items {
                match item {
                    PlanMapProjectionItem::AllProperties => {
                        for (k, v) in &edge.properties {
                            out.insert(k.clone(), EvalValue::Scalar(v.clone()));
                        }
                    }
                    PlanMapProjectionItem::Property(key) => {
                        let v = edge
                            .property(key)
                            .cloned()
                            .map_or_else(EvalValue::null, EvalValue::Scalar);
                        out.insert(key.clone(), v);
                    }
                    PlanMapProjectionItem::Entry { key, value } => {
                        let v = eval_expr(store, row, value, ctx)?;
                        out.insert(key.clone(), v);
                    }
                }
            }
            Ok(EvalValue::Map(out))
        }
        EvalValue::Map(map) => {
            let mut out = BTreeMap::new();
            for item in items {
                match item {
                    PlanMapProjectionItem::AllProperties => {
                        for (k, v) in &map {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    PlanMapProjectionItem::Property(key) => {
                        let v = map.get(key).cloned().unwrap_or_else(EvalValue::null);
                        out.insert(key.clone(), v);
                    }
                    PlanMapProjectionItem::Entry { key, value } => {
                        let v = eval_expr(store, row, value, ctx)?;
                        out.insert(key.clone(), v);
                    }
                }
            }
            Ok(EvalValue::Map(out))
        }
        other => Err(GraphError::TypeError(format!(
            "map projection expects Node, Relationship, or Map, got {}",
            other.type_name()
        ))),
    }
}

fn collect_visible_bound_vars(row: &ExecRow) -> BTreeSet<String> {
    let mut bound_vars = BTreeSet::new();
    for (k, _) in &row.bindings {
        if !k.starts_with("__") {
            bound_vars.insert(k.clone());
        }
    }
    bound_vars
}

fn eval_exists_pattern<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    pat: &crate::plan::PatternSpec,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let bound_vars = collect_visible_bound_vars(row);
    let probe_plan = Planner::new().plan_exists_probe(store, pat, &bound_vars, ctx.params)?;
    let found = Executor::with_config(ctx.config).probe_exists(store, &probe_plan, row, ctx)?;
    Ok(EvalValue::from(found))
}

fn eval_exists_subquery<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    subquery: &LogicalPlan,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let bound_vars = collect_visible_bound_vars(row);
    let sub_plan = Planner::new().plan_subquery_expr_with_registry(
        store,
        subquery,
        &bound_vars,
        ctx.params,
        true,
        ctx.registry,
    )?;
    let found = Executor::with_config(ctx.config).probe_exists(store, &sub_plan, row, ctx)?;
    Ok(EvalValue::from(found))
}

fn eval_count_subquery<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    subquery: &LogicalPlan,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let bound_vars = collect_visible_bound_vars(row);
    let sub_plan = Planner::new().plan_subquery_expr_with_registry(
        store,
        subquery,
        &bound_vars,
        ctx.params,
        false,
        ctx.registry,
    )?;
    let count =
        Executor::with_config(ctx.config).count_readonly_rows(store, &sub_plan, row, ctx)?;
    Ok(EvalValue::from(count as i64))
}

fn eval_collect_subquery<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    subquery: &LogicalPlan,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let bound_vars = collect_visible_bound_vars(row);
    let sub_plan = Planner::new().plan_subquery_expr_with_registry(
        store,
        subquery,
        &bound_vars,
        ctx.params,
        false,
        ctx.registry,
    )?;
    let cols = physical_output_columns(&sub_plan);
    if cols.len() != 1 {
        return Err(GraphError::Planning(format!(
            "COLLECT {{ ... }} subquery must return exactly 1 column, got {}",
            cols.len()
        )));
    }
    let values = Executor::with_config(ctx.config)
        .collect_readonly_single_column(store, &sub_plan, row, ctx)?;
    Ok(EvalValue::from_list(values))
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
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    // Three-valued short-circuit boolean logic.
    match op {
        PlanBinaryOp::And => {
            let l = expect_bool_or_null(&eval_expr(store, row, left_expr, ctx)?, "AND")?;
            if l == Some(false) {
                return Ok(EvalValue::from(false));
            }
            let r = expect_bool_or_null(&eval_expr(store, row, right_expr, ctx)?, "AND")?;
            return Ok(match (l, r) {
                (Some(true), Some(true)) => EvalValue::from(true),
                (Some(false), _) | (_, Some(false)) => EvalValue::from(false),
                _ => EvalValue::null(),
            });
        }
        PlanBinaryOp::Or => {
            let l = expect_bool_or_null(&eval_expr(store, row, left_expr, ctx)?, "OR")?;
            if l == Some(true) {
                return Ok(EvalValue::from(true));
            }
            let r = expect_bool_or_null(&eval_expr(store, row, right_expr, ctx)?, "OR")?;
            return Ok(match (l, r) {
                (Some(true), _) | (_, Some(true)) => EvalValue::from(true),
                (Some(false), Some(false)) => EvalValue::from(false),
                _ => EvalValue::null(),
            });
        }
        PlanBinaryOp::Xor => {
            let l = expect_bool_or_null(&eval_expr(store, row, left_expr, ctx)?, "XOR")?;
            let r = expect_bool_or_null(&eval_expr(store, row, right_expr, ctx)?, "XOR")?;
            return Ok(match (l, r) {
                (Some(a), Some(b)) => EvalValue::from(a ^ b),
                _ => EvalValue::null(),
            });
        }
        _ => {}
    }

    // Zero-allocation fast path for scalar comparisons & string predicates on `var.prop` / literals / `$param`.
    if matches!(
        op,
        PlanBinaryOp::Eq
            | PlanBinaryOp::Neq
            | PlanBinaryOp::Lt
            | PlanBinaryOp::Lte
            | PlanBinaryOp::Gt
            | PlanBinaryOp::Gte
            | PlanBinaryOp::Contains
            | PlanBinaryOp::StartsWith
            | PlanBinaryOp::EndsWith
            | PlanBinaryOp::RegexMatch
    ) {
        let params = ctx.params;
        if let (Some(lb), Some(rb)) = (
            try_borrow_scalar(store, row, left_expr, params)?,
            try_borrow_scalar(store, row, right_expr, params)?,
        ) {
            return eval_borrowed_comparison(lb, op, rb, ctx);
        }
    }

    let lhs = eval_expr(store, row, left_expr, ctx)?;
    let rhs = eval_expr(store, row, right_expr, ctx)?;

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
        PlanBinaryOp::RegexMatch => eval_regex_match(&lhs, &rhs, ctx),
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
        PlanBinaryOp::Pow => eval_arithmetic_pow(&lhs, &rhs),
        PlanBinaryOp::And | PlanBinaryOp::Or | PlanBinaryOp::Xor => Ok(EvalValue::null()),
    }
}

#[inline]
fn eval_borrowed_comparison(
    lhs: BorrowedScalar<'_>,
    op: PlanBinaryOp,
    rhs: BorrowedScalar<'_>,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let (BorrowedScalar::Ref(a), BorrowedScalar::Ref(b)) = (lhs, rhs) else {
        return Ok(EvalValue::null());
    };
    match op {
        PlanBinaryOp::Eq => Ok(match a.eq_cypher(b) {
            Some(v) => EvalValue::from(v),
            None => EvalValue::null(),
        }),
        PlanBinaryOp::Neq => Ok(match a.eq_cypher(b) {
            Some(v) => EvalValue::from(!v),
            None => EvalValue::null(),
        }),
        PlanBinaryOp::Lt | PlanBinaryOp::Lte | PlanBinaryOp::Gt | PlanBinaryOp::Gte => {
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
        PlanBinaryOp::Contains | PlanBinaryOp::StartsWith | PlanBinaryOp::EndsWith => {
            let (Some(sa), Some(sb)) = (a.as_str(), b.as_str()) else {
                return Ok(EvalValue::null());
            };
            let matched = match op {
                PlanBinaryOp::Contains => sa.contains(sb),
                PlanBinaryOp::StartsWith => sa.starts_with(sb),
                PlanBinaryOp::EndsWith => sa.ends_with(sb),
                _ => false,
            };
            Ok(EvalValue::from(matched))
        }
        PlanBinaryOp::RegexMatch => {
            let (Some(sa), Some(pattern)) = (a.as_str(), b.as_str()) else {
                return Ok(EvalValue::null());
            };
            eval_regex_strs(sa, pattern, ctx)
        }
        _ => Ok(EvalValue::null()),
    }
}

fn eval_regex_match(lhs: &EvalValue, rhs: &EvalValue, ctx: &mut ExecCtx<'_>) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    let (Some(text), Some(pattern)) = (lhs.as_str(), rhs.as_str()) else {
        return Ok(EvalValue::null());
    };
    eval_regex_strs(text, pattern, ctx)
}

fn eval_regex_strs_bool(text: &str, pattern: &str, ctx: &mut ExecCtx<'_>) -> Result<bool> {
    if let Some(re) = ctx.regex_cache.get(pattern) {
        return Ok(re.is_match(text));
    }
    let anchored = format!("^(?:{pattern})$");
    let re = Regex::new(&anchored).map_err(|err| {
        GraphError::Execution(format!("invalid regular expression `{pattern}`: {err}"))
    })?;
    let matched = re.is_match(text);
    if ctx.regex_cache.len() < 256 {
        ctx.regex_cache.insert(pattern.to_owned(), re);
    }
    Ok(matched)
}

fn eval_regex_strs(text: &str, pattern: &str, ctx: &mut ExecCtx<'_>) -> Result<EvalValue> {
    Ok(EvalValue::from(eval_regex_strs_bool(text, pattern, ctx)?))
}

fn eval_in(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if rhs.is_null() {
        return Ok(EvalValue::null());
    }
    match rhs {
        EvalValue::Scalar(PropertyValue::List(items)) => {
            if items.is_empty() {
                return Ok(EvalValue::from(false));
            }
            let mut saw_null = false;
            for item in items {
                let eq = match lhs {
                    EvalValue::Scalar(p) => p.eq_cypher(item),
                    other => other.eq_cypher(&EvalValue::Scalar(item.clone())),
                };
                match eq {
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
        EvalValue::List(items) => {
            if items.is_empty() {
                return Ok(EvalValue::from(false));
            }
            let mut saw_null = false;
            for item in items {
                match lhs.eq_cypher(item) {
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
        other => Err(GraphError::TypeError(format!(
            "IN right-hand side must be a List, got {}",
            other.type_name()
        ))),
    }
}

fn eval_add(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    if lhs.is_list() && rhs.is_list() {
        let mut combined = lhs.to_list_items().unwrap_or_default();
        combined.extend(rhs.to_list_items().unwrap_or_default());
        return Ok(EvalValue::from_list(combined));
    }
    if lhs.is_list() {
        let mut combined = lhs.to_list_items().unwrap_or_default();
        combined.push(rhs.clone());
        return Ok(EvalValue::from_list(combined));
    }
    if rhs.is_list() {
        let tail = rhs.to_list_items().unwrap_or_default();
        let mut combined = Vec::with_capacity(tail.len() + 1);
        combined.push(lhs.clone());
        combined.extend(tail);
        return Ok(EvalValue::from_list(combined));
    }
    match (lhs, rhs) {
        (EvalValue::Scalar(PropertyValue::Int(a)), EvalValue::Scalar(PropertyValue::Int(b))) => a
            .checked_add(*b)
            .map(EvalValue::from)
            .ok_or_else(|| GraphError::Execution("integer overflow in addition".to_owned())),
        (
            EvalValue::Scalar(PropertyValue::Float(a)),
            EvalValue::Scalar(PropertyValue::Float(b)),
        ) => Ok(EvalValue::from(a + b)),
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
        (
            EvalValue::Scalar(PropertyValue::Float(a)),
            EvalValue::Scalar(PropertyValue::Float(b)),
        ) => Ok(EvalValue::from(a - b)),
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
        (
            EvalValue::Scalar(PropertyValue::Float(a)),
            EvalValue::Scalar(PropertyValue::Float(b)),
        ) => Ok(EvalValue::from(a * b)),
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
        (
            EvalValue::Scalar(PropertyValue::Float(a)),
            EvalValue::Scalar(PropertyValue::Float(b)),
        ) => {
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
        (
            EvalValue::Scalar(PropertyValue::Float(a)),
            EvalValue::Scalar(PropertyValue::Float(b)),
        ) => {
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

fn eval_arithmetic_pow(lhs: &EvalValue, rhs: &EvalValue) -> Result<EvalValue> {
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    let a = match lhs {
        EvalValue::Scalar(PropertyValue::Int(i)) => *i as f64,
        EvalValue::Scalar(PropertyValue::Float(f)) => *f,
        other => {
            return Err(GraphError::TypeError(format!(
                "cannot apply `^` to {} and {}",
                other.type_name(),
                rhs.type_name()
            )));
        }
    };
    let b = match rhs {
        EvalValue::Scalar(PropertyValue::Int(i)) => *i as f64,
        EvalValue::Scalar(PropertyValue::Float(f)) => *f,
        other => {
            return Err(GraphError::TypeError(format!(
                "cannot apply `^` to {} and {}",
                lhs.type_name(),
                other.type_name()
            )));
        }
    };
    Ok(EvalValue::from(a.powf(b)))
}

fn eval_function<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    name: &str,
    args: &[PlanExpr],
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    if is_aggregate_function_name(name) {
        return Err(GraphError::Execution(format!(
            "{name}() cannot be evaluated outside an Aggregate operator"
        )));
    }

    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        // --- Entity & Metadata Functions ---
        "id" => {
            expect_arity("id", args, 1)?;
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
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => Ok(EvalValue::from(n.id.as_u64() as i64)),
                EvalValue::Edge(e) => Ok(EvalValue::from(e.id.as_u64() as i64)),
                other => Err(GraphError::TypeError(format!(
                    "id() expects Node or Relationship, got {}",
                    other.type_name()
                ))),
            }
        }
        "elementid" => {
            expect_arity("elementId", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(binding) = row.get(var) {
                    return match binding {
                        BindingValue::Node(nid) => {
                            Ok(EvalValue::from(format!("node:{}", nid.as_u64())))
                        }
                        BindingValue::Edge(eid) => {
                            Ok(EvalValue::from(format!("rel:{}", eid.as_u64())))
                        }
                        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => {
                            Ok(EvalValue::null())
                        }
                        BindingValue::Eval(EvalValue::Node(n)) => {
                            Ok(EvalValue::from(format!("node:{}", n.id.as_u64())))
                        }
                        BindingValue::Eval(EvalValue::Edge(e)) => {
                            Ok(EvalValue::from(format!("rel:{}", e.id.as_u64())))
                        }
                        other => Err(GraphError::TypeError(format!(
                            "elementId() expects Node or Relationship, got {}",
                            other.type_name()
                        ))),
                    };
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => Ok(EvalValue::from(format!("node:{}", n.id.as_u64()))),
                EvalValue::Edge(e) => Ok(EvalValue::from(format!("rel:{}", e.id.as_u64()))),
                other => Err(GraphError::TypeError(format!(
                    "elementId() expects Node or Relationship, got {}",
                    other.type_name()
                ))),
            }
        }
        "labels" => {
            expect_arity("labels", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::Node(nid)) = row.get(var) {
                    let node = store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                    let list = node
                        .labels
                        .iter()
                        .cloned()
                        .map(PropertyValue::String)
                        .collect();
                    return Ok(EvalValue::Scalar(PropertyValue::List(list)));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => {
                    let list = n.labels.into_iter().map(PropertyValue::String).collect();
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
                    let edge = store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                    return Ok(EvalValue::from(edge.rel_type.clone()));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Edge(e) => Ok(EvalValue::from(e.rel_type)),
                other => Err(GraphError::TypeError(format!(
                    "type() expects Relationship, got {}",
                    other.type_name()
                ))),
            }
        }
        "keys" => {
            expect_arity("keys", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(binding) = row.get(var) {
                    match binding {
                        BindingValue::Node(nid) => {
                            let node =
                                store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                            let keys = node
                                .properties
                                .keys()
                                .cloned()
                                .map(PropertyValue::String)
                                .collect();
                            return Ok(EvalValue::Scalar(PropertyValue::List(keys)));
                        }
                        BindingValue::Edge(eid) => {
                            let edge =
                                store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                            let keys = edge
                                .properties
                                .keys()
                                .cloned()
                                .map(PropertyValue::String)
                                .collect();
                            return Ok(EvalValue::Scalar(PropertyValue::List(keys)));
                        }
                        _ => {}
                    }
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => {
                    let keys = n
                        .properties
                        .into_keys()
                        .map(PropertyValue::String)
                        .collect();
                    Ok(EvalValue::Scalar(PropertyValue::List(keys)))
                }
                EvalValue::Edge(e) => {
                    let keys = e
                        .properties
                        .into_keys()
                        .map(PropertyValue::String)
                        .collect();
                    Ok(EvalValue::Scalar(PropertyValue::List(keys)))
                }
                EvalValue::Map(m) => {
                    let keys = m.into_keys().map(PropertyValue::String).collect();
                    Ok(EvalValue::Scalar(PropertyValue::List(keys)))
                }
                other => Err(GraphError::TypeError(format!(
                    "keys() expects Node, Relationship, or Map, got {}",
                    other.type_name()
                ))),
            }
        }
        "properties" => {
            expect_arity("properties", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(binding) = row.get(var) {
                    match binding {
                        BindingValue::Node(nid) => {
                            let node =
                                store.get_node(*nid).ok_or(GraphError::NodeNotFound(*nid))?;
                            let map = node
                                .properties
                                .iter()
                                .map(|(k, v)| (k.clone(), EvalValue::Scalar(v.clone())))
                                .collect();
                            return Ok(EvalValue::Map(map));
                        }
                        BindingValue::Edge(eid) => {
                            let edge =
                                store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                            let map = edge
                                .properties
                                .iter()
                                .map(|(k, v)| (k.clone(), EvalValue::Scalar(v.clone())))
                                .collect();
                            return Ok(EvalValue::Map(map));
                        }
                        _ => {}
                    }
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Node(n) => {
                    let map = n
                        .properties
                        .into_iter()
                        .map(|(k, v)| (k, EvalValue::Scalar(v)))
                        .collect();
                    Ok(EvalValue::Map(map))
                }
                EvalValue::Edge(e) => {
                    let map = e
                        .properties
                        .into_iter()
                        .map(|(k, v)| (k, EvalValue::Scalar(v)))
                        .collect();
                    Ok(EvalValue::Map(map))
                }
                EvalValue::Map(m) => Ok(EvalValue::Map(m)),
                other => Err(GraphError::TypeError(format!(
                    "properties() expects Node, Relationship, or Map, got {}",
                    other.type_name()
                ))),
            }
        }

        // --- Size & Path Functions ---
        "size" => {
            expect_arity("size", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::EdgeList(eids)) = row.get(var) {
                    return Ok(EvalValue::from(eids.len() as i64));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::List(items)) => {
                    Ok(EvalValue::from(items.len() as i64))
                }
                EvalValue::List(items) => Ok(EvalValue::from(items.len() as i64)),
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
        "isempty" => {
            expect_arity("isEmpty", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::EdgeList(eids)) = row.get(var) {
                    return Ok(EvalValue::from(eids.is_empty()));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::List(items)) => {
                    Ok(EvalValue::from(items.is_empty()))
                }
                EvalValue::List(items) => Ok(EvalValue::from(items.is_empty())),
                EvalValue::Scalar(PropertyValue::String(s)) => Ok(EvalValue::from(s.is_empty())),
                EvalValue::Map(m) => Ok(EvalValue::from(m.is_empty())),
                other => Err(GraphError::TypeError(format!(
                    "isEmpty() expects List, String, or Map, got {}",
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
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Path { edges, .. } => Ok(EvalValue::from(edges.len() as i64)),
                other => Err(GraphError::TypeError(format!(
                    "length() expects Path, got {}",
                    other.type_name()
                ))),
            }
        }
        "nodes" => {
            expect_arity("nodes", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::Path { nodes, .. }) = row.get(var) {
                    let mut out = Vec::with_capacity(nodes.len());
                    for &nid in nodes {
                        let node = store.get_node(nid).ok_or(GraphError::NodeNotFound(nid))?;
                        out.push(EvalValue::Node(node.clone()));
                    }
                    return Ok(EvalValue::from_list(out));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Path { nodes, .. } => {
                    let mut out = Vec::with_capacity(nodes.len());
                    for nid in nodes {
                        let node = store.get_node(nid).ok_or(GraphError::NodeNotFound(nid))?;
                        out.push(EvalValue::Node(node.clone()));
                    }
                    Ok(EvalValue::from_list(out))
                }
                other => Err(GraphError::TypeError(format!(
                    "nodes() expects Path, got {}",
                    other.type_name()
                ))),
            }
        }
        "relationships" => {
            expect_arity("relationships", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::Path { edges, .. }) = row.get(var) {
                    let mut out = Vec::with_capacity(edges.len());
                    for &eid in edges {
                        let edge = store.get_edge(eid).ok_or(GraphError::EdgeNotFound(eid))?;
                        out.push(EvalValue::Edge(edge.clone()));
                    }
                    return Ok(EvalValue::from_list(out));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Path { edges, .. } => {
                    let mut out = Vec::with_capacity(edges.len());
                    for eid in edges {
                        let edge = store.get_edge(eid).ok_or(GraphError::EdgeNotFound(eid))?;
                        out.push(EvalValue::Edge(edge.clone()));
                    }
                    Ok(EvalValue::from_list(out))
                }
                other => Err(GraphError::TypeError(format!(
                    "relationships() expects Path, got {}",
                    other.type_name()
                ))),
            }
        }
        "startnode" => {
            expect_arity("startNode", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::Edge(eid)) = row.get(var) {
                    let edge = store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                    let node = store
                        .get_node(edge.src)
                        .ok_or(GraphError::NodeNotFound(edge.src))?;
                    return Ok(EvalValue::Node(node.clone()));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Edge(e) => {
                    let node = store
                        .get_node(e.src)
                        .ok_or(GraphError::NodeNotFound(e.src))?;
                    Ok(EvalValue::Node(node.clone()))
                }
                other => Err(GraphError::TypeError(format!(
                    "startNode() expects Relationship, got {}",
                    other.type_name()
                ))),
            }
        }
        "endnode" => {
            expect_arity("endNode", args, 1)?;
            if let PlanExpr::Variable(var) = &args[0] {
                if let Some(BindingValue::Edge(eid)) = row.get(var) {
                    let edge = store.get_edge(*eid).ok_or(GraphError::EdgeNotFound(*eid))?;
                    let node = store
                        .get_node(edge.dst)
                        .ok_or(GraphError::NodeNotFound(edge.dst))?;
                    return Ok(EvalValue::Node(node.clone()));
                }
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Edge(e) => {
                    let node = store
                        .get_node(e.dst)
                        .ok_or(GraphError::NodeNotFound(e.dst))?;
                    Ok(EvalValue::Node(node.clone()))
                }
                other => Err(GraphError::TypeError(format!(
                    "endNode() expects Relationship, got {}",
                    other.type_name()
                ))),
            }
        }

        // --- List Functions ---
        "head" => {
            expect_arity("head", args, 1)?;
            let val = eval_expr(store, row, &args[0], ctx)?;
            if val.is_null() {
                return Ok(EvalValue::null());
            }
            match val {
                EvalValue::Scalar(PropertyValue::List(items)) => Ok(items
                    .into_iter()
                    .next()
                    .map_or_else(EvalValue::null, EvalValue::Scalar)),
                EvalValue::List(items) => {
                    Ok(items.into_iter().next().unwrap_or_else(EvalValue::null))
                }
                other => Err(GraphError::TypeError(format!(
                    "head() expects List, got {}",
                    other.type_name()
                ))),
            }
        }
        "last" => {
            expect_arity("last", args, 1)?;
            let val = eval_expr(store, row, &args[0], ctx)?;
            if val.is_null() {
                return Ok(EvalValue::null());
            }
            match val {
                EvalValue::Scalar(PropertyValue::List(items)) => Ok(items
                    .into_iter()
                    .last()
                    .map_or_else(EvalValue::null, EvalValue::Scalar)),
                EvalValue::List(items) => {
                    Ok(items.into_iter().last().unwrap_or_else(EvalValue::null))
                }
                other => Err(GraphError::TypeError(format!(
                    "last() expects List, got {}",
                    other.type_name()
                ))),
            }
        }
        "tail" => {
            expect_arity("tail", args, 1)?;
            let val = eval_expr(store, row, &args[0], ctx)?;
            if val.is_null() {
                return Ok(EvalValue::null());
            }
            match val {
                EvalValue::Scalar(PropertyValue::List(items)) => {
                    let tail = if items.len() <= 1 {
                        Vec::new()
                    } else {
                        items.into_iter().skip(1).collect()
                    };
                    Ok(EvalValue::Scalar(PropertyValue::List(tail)))
                }
                EvalValue::List(items) => {
                    let tail = if items.len() <= 1 {
                        Vec::new()
                    } else {
                        items.into_iter().skip(1).collect()
                    };
                    Ok(EvalValue::from_list(tail))
                }
                other => Err(GraphError::TypeError(format!(
                    "tail() expects List, got {}",
                    other.type_name()
                ))),
            }
        }
        "range" => {
            expect_arity_range("range", args, 2, 3)?;
            let start_v = eval_expr(store, row, &args[0], ctx)?;
            let end_v = eval_expr(store, row, &args[1], ctx)?;
            let step_v = if args.len() == 3 {
                eval_expr(store, row, &args[2], ctx)?
            } else {
                EvalValue::from(1_i64)
            };
            if start_v.is_null() || end_v.is_null() || step_v.is_null() {
                return Ok(EvalValue::null());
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
            let mut items = Vec::new();
            let mut cur = start;
            if step > 0 {
                while cur <= end {
                    items.push(PropertyValue::Int(cur));
                    match cur.checked_add(step) {
                        Some(next) => cur = next,
                        None => break,
                    }
                }
            } else {
                while cur >= end {
                    items.push(PropertyValue::Int(cur));
                    match cur.checked_add(step) {
                        Some(next) => cur = next,
                        None => break,
                    }
                }
            }
            Ok(EvalValue::Scalar(PropertyValue::List(items)))
        }
        "reverse" => {
            expect_arity("reverse", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    let rev: String = s.chars().rev().collect();
                    Ok(EvalValue::from(rev))
                }
                EvalValue::Scalar(PropertyValue::List(mut items)) => {
                    items.reverse();
                    Ok(EvalValue::Scalar(PropertyValue::List(items)))
                }
                EvalValue::List(mut items) => {
                    items.reverse();
                    Ok(EvalValue::from_list(items))
                }
                other => Err(GraphError::TypeError(format!(
                    "reverse() expects List or String, got {}",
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
                let v = eval_expr(store, row, arg, ctx)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(EvalValue::null())
        }

        // --- Type Conversion Functions ---
        "tointeger" => {
            expect_arity("toInteger", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i)),
                EvalValue::Scalar(PropertyValue::Float(f)) => {
                    if f.is_finite() {
                        Ok(EvalValue::from(f as i64))
                    } else {
                        Ok(EvalValue::null())
                    }
                }
                EvalValue::Scalar(PropertyValue::Bool(b)) => {
                    Ok(EvalValue::from(if b { 1_i64 } else { 0_i64 }))
                }
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    let trimmed = s.trim();
                    if let Ok(i) = trimmed.parse::<i64>() {
                        Ok(EvalValue::from(i))
                    } else if let Ok(f) = trimmed.parse::<f64>() {
                        if f.is_finite() {
                            Ok(EvalValue::from(f as i64))
                        } else {
                            Ok(EvalValue::null())
                        }
                    } else {
                        Ok(EvalValue::null())
                    }
                }
                other => Err(GraphError::TypeError(format!(
                    "toInteger() cannot convert {}",
                    other.type_name()
                ))),
            }
        }
        "tointegerornull" => {
            expect_arity("toIntegerOrNull", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i)),
                EvalValue::Scalar(PropertyValue::Float(f)) if f.is_finite() => {
                    Ok(EvalValue::from(f as i64))
                }
                EvalValue::Scalar(PropertyValue::Bool(b)) => {
                    Ok(EvalValue::from(if b { 1_i64 } else { 0_i64 }))
                }
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    let trimmed = s.trim();
                    if let Ok(i) = trimmed.parse::<i64>() {
                        Ok(EvalValue::from(i))
                    } else if let Ok(f) = trimmed.parse::<f64>() {
                        if f.is_finite() {
                            Ok(EvalValue::from(f as i64))
                        } else {
                            Ok(EvalValue::null())
                        }
                    } else {
                        Ok(EvalValue::null())
                    }
                }
                _ => Ok(EvalValue::null()),
            }
        }
        "tofloat" => {
            expect_arity("toFloat", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::Float(f)) => Ok(EvalValue::from(f)),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i as f64)),
                EvalValue::Scalar(PropertyValue::String(s)) => match s.trim().parse::<f64>() {
                    Ok(f) if f.is_finite() => Ok(EvalValue::from(f)),
                    _ => Ok(EvalValue::null()),
                },
                other => Err(GraphError::TypeError(format!(
                    "toFloat() cannot convert {}",
                    other.type_name()
                ))),
            }
        }
        "tofloatornull" => {
            expect_arity("toFloatOrNull", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Float(f)) => Ok(EvalValue::from(f)),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i as f64)),
                EvalValue::Scalar(PropertyValue::String(s)) => match s.trim().parse::<f64>() {
                    Ok(f) if f.is_finite() => Ok(EvalValue::from(f)),
                    _ => Ok(EvalValue::null()),
                },
                _ => Ok(EvalValue::null()),
            }
        }
        "tostring" => {
            expect_arity("toString", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::String(s)) => Ok(EvalValue::from(s)),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i.to_string())),
                EvalValue::Scalar(PropertyValue::Float(f)) => Ok(EvalValue::from(f.to_string())),
                EvalValue::Scalar(PropertyValue::Bool(b)) => Ok(EvalValue::from(b.to_string())),
                other => Err(GraphError::TypeError(format!(
                    "toString() cannot convert {}",
                    other.type_name()
                ))),
            }
        }
        "tostringornull" => {
            expect_arity("toStringOrNull", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::String(s)) => Ok(EvalValue::from(s)),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i.to_string())),
                EvalValue::Scalar(PropertyValue::Float(f)) => Ok(EvalValue::from(f.to_string())),
                EvalValue::Scalar(PropertyValue::Bool(b)) => Ok(EvalValue::from(b.to_string())),
                _ => Ok(EvalValue::null()),
            }
        }
        "toboolean" => {
            expect_arity("toBoolean", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::Bool(b)) => Ok(EvalValue::from(b)),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i != 0)),
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.eq_ignore_ascii_case("true") {
                        Ok(EvalValue::from(true))
                    } else if trimmed.eq_ignore_ascii_case("false") {
                        Ok(EvalValue::from(false))
                    } else {
                        Ok(EvalValue::null())
                    }
                }
                other => Err(GraphError::TypeError(format!(
                    "toBoolean() cannot convert {}",
                    other.type_name()
                ))),
            }
        }
        "tobooleanornull" => {
            expect_arity("toBooleanOrNull", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Bool(b)) => Ok(EvalValue::from(b)),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i != 0)),
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.eq_ignore_ascii_case("true") {
                        Ok(EvalValue::from(true))
                    } else if trimmed.eq_ignore_ascii_case("false") {
                        Ok(EvalValue::from(false))
                    } else {
                        Ok(EvalValue::null())
                    }
                }
                _ => Ok(EvalValue::null()),
            }
        }

        // --- String Functions ---
        "tolower" => {
            expect_arity("toLower", args, 1)?;
            eval_string_unary(store, row, &args[0], "toLower", |s| s.to_lowercase(), ctx)
        }
        "toupper" => {
            expect_arity("toUpper", args, 1)?;
            eval_string_unary(store, row, &args[0], "toUpper", |s| s.to_uppercase(), ctx)
        }
        "trim" => {
            expect_arity("trim", args, 1)?;
            eval_string_unary(store, row, &args[0], "trim", |s| s.trim().to_owned(), ctx)
        }
        "ltrim" => {
            expect_arity("ltrim", args, 1)?;
            eval_string_unary(
                store,
                row,
                &args[0],
                "ltrim",
                |s| s.trim_start().to_owned(),
                ctx,
            )
        }
        "rtrim" => {
            expect_arity("rtrim", args, 1)?;
            eval_string_unary(
                store,
                row,
                &args[0],
                "rtrim",
                |s| s.trim_end().to_owned(),
                ctx,
            )
        }
        "replace" => {
            expect_arity("replace", args, 3)?;
            let orig = eval_expr(store, row, &args[0], ctx)?;
            let search = eval_expr(store, row, &args[1], ctx)?;
            let repl = eval_expr(store, row, &args[2], ctx)?;
            if orig.is_null() || search.is_null() || repl.is_null() {
                return Ok(EvalValue::null());
            }
            let (Some(o), Some(s), Some(r)) = (orig.as_str(), search.as_str(), repl.as_str())
            else {
                return Err(GraphError::TypeError(
                    "replace() expects three String arguments".to_owned(),
                ));
            };
            Ok(EvalValue::from(o.replace(s, r)))
        }
        "split" => {
            expect_arity("split", args, 2)?;
            let orig = eval_expr(store, row, &args[0], ctx)?;
            let delim = eval_expr(store, row, &args[1], ctx)?;
            if orig.is_null() || delim.is_null() {
                return Ok(EvalValue::null());
            }
            let (Some(o), Some(d)) = (orig.as_str(), delim.as_str()) else {
                return Err(GraphError::TypeError(
                    "split() expects two String arguments".to_owned(),
                ));
            };
            let parts = o
                .split(d)
                .map(|part| PropertyValue::String(part.to_owned()))
                .collect();
            Ok(EvalValue::Scalar(PropertyValue::List(parts)))
        }
        "substring" => {
            expect_arity_range("substring", args, 2, 3)?;
            let orig = eval_expr(store, row, &args[0], ctx)?;
            let start_v = eval_expr(store, row, &args[1], ctx)?;
            let len_v = if args.len() == 3 {
                Some(eval_expr(store, row, &args[2], ctx)?)
            } else {
                None
            };
            if orig.is_null() || start_v.is_null() || len_v.as_ref().is_some_and(EvalValue::is_null)
            {
                return Ok(EvalValue::null());
            }
            let Some(s) = orig.as_str() else {
                return Err(GraphError::TypeError(format!(
                    "substring() expects String, got {}",
                    orig.type_name()
                )));
            };
            let Some(start) = start_v.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "substring() start expects Integer, got {}",
                    start_v.type_name()
                )));
            };
            if start < 0 {
                return Err(GraphError::Execution(format!(
                    "substring() start index must be non-negative, got {start}"
                )));
            }
            let start_idx = start as usize;
            let result: String = match len_v {
                None => s.chars().skip(start_idx).collect(),
                Some(lv) => {
                    let Some(len) = lv.as_i64() else {
                        return Err(GraphError::TypeError(format!(
                            "substring() length expects Integer, got {}",
                            lv.type_name()
                        )));
                    };
                    if len < 0 {
                        return Err(GraphError::Execution(format!(
                            "substring() length must be non-negative, got {len}"
                        )));
                    }
                    s.chars().skip(start_idx).take(len as usize).collect()
                }
            };
            Ok(EvalValue::from(result))
        }
        "left" => {
            expect_arity("left", args, 2)?;
            let orig = eval_expr(store, row, &args[0], ctx)?;
            let len_v = eval_expr(store, row, &args[1], ctx)?;
            if orig.is_null() || len_v.is_null() {
                return Ok(EvalValue::null());
            }
            let Some(s) = orig.as_str() else {
                return Err(GraphError::TypeError(format!(
                    "left() expects String, got {}",
                    orig.type_name()
                )));
            };
            let Some(len) = len_v.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "left() length expects Integer, got {}",
                    len_v.type_name()
                )));
            };
            if len < 0 {
                return Err(GraphError::Execution(format!(
                    "left() length must be non-negative, got {len}"
                )));
            }
            let out: String = s.chars().take(len as usize).collect();
            Ok(EvalValue::from(out))
        }
        "right" => {
            expect_arity("right", args, 2)?;
            let orig = eval_expr(store, row, &args[0], ctx)?;
            let len_v = eval_expr(store, row, &args[1], ctx)?;
            if orig.is_null() || len_v.is_null() {
                return Ok(EvalValue::null());
            }
            let Some(s) = orig.as_str() else {
                return Err(GraphError::TypeError(format!(
                    "right() expects String, got {}",
                    orig.type_name()
                )));
            };
            let Some(len) = len_v.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "right() length expects Integer, got {}",
                    len_v.type_name()
                )));
            };
            if len < 0 {
                return Err(GraphError::Execution(format!(
                    "right() length must be non-negative, got {len}"
                )));
            }
            let total = s.chars().count();
            let out: String = s.chars().skip(total.saturating_sub(len as usize)).collect();
            Ok(EvalValue::from(out))
        }

        // --- Math & Utility Functions ---
        "abs" => {
            expect_arity("abs", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::Int(i)) => i
                    .checked_abs()
                    .map(EvalValue::from)
                    .ok_or_else(|| GraphError::Execution("integer overflow in abs()".to_owned())),
                EvalValue::Scalar(PropertyValue::Float(f)) => Ok(EvalValue::from(f.abs())),
                other => Err(GraphError::TypeError(format!(
                    "abs() expects Number, got {}",
                    other.type_name()
                ))),
            }
        }
        "ceil" => {
            expect_arity("ceil", args, 1)?;
            eval_float_math(store, row, &args[0], "ceil", f64::ceil, ctx)
        }
        "floor" => {
            expect_arity("floor", args, 1)?;
            eval_float_math(store, row, &args[0], "floor", f64::floor, ctx)
        }
        "round" => {
            expect_arity_range("round", args, 1, 3)?;
            let val = eval_expr(store, row, &args[0], ctx)?;
            if val.is_null() {
                return Ok(EvalValue::null());
            }
            let num = expect_number(&val, "round")?;
            if args.len() == 1 {
                return Ok(EvalValue::from(num.round()));
            }
            let prec_v = eval_expr(store, row, &args[1], ctx)?;
            if prec_v.is_null() {
                return Ok(EvalValue::null());
            }
            let Some(prec) = prec_v.as_i64() else {
                return Err(GraphError::TypeError(format!(
                    "round() precision expects Integer, got {}",
                    prec_v.type_name()
                )));
            };
            let clamped = prec.clamp(-308, 308) as i32;
            let factor = 10_f64.powi(clamped);
            let scaled = num * factor;
            let rounded = if args.len() == 3 {
                let mode_v = eval_expr(store, row, &args[2], ctx)?;
                if mode_v.is_null() {
                    return Ok(EvalValue::null());
                }
                let Some(mode) = mode_v.as_str() else {
                    return Err(GraphError::TypeError(format!(
                        "round() mode expects String, got {}",
                        mode_v.type_name()
                    )));
                };
                apply_rounding_mode(scaled, mode)?
            } else {
                scaled.round()
            };
            Ok(EvalValue::from(rounded / factor))
        }
        "sqrt" => {
            expect_arity("sqrt", args, 1)?;
            eval_float_math(store, row, &args[0], "sqrt", f64::sqrt, ctx)
        }
        "sign" => {
            expect_arity("sign", args, 1)?;
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::Int(i)) => Ok(EvalValue::from(i.signum())),
                EvalValue::Scalar(PropertyValue::Float(f)) => {
                    if f.is_nan() || f == 0.0 {
                        Ok(EvalValue::from(0_i64))
                    } else if f > 0.0 {
                        Ok(EvalValue::from(1_i64))
                    } else {
                        Ok(EvalValue::from(-1_i64))
                    }
                }
                other => Err(GraphError::TypeError(format!(
                    "sign() expects Number, got {}",
                    other.type_name()
                ))),
            }
        }
        "e" => {
            expect_arity("e", args, 0)?;
            Ok(EvalValue::from(std::f64::consts::E))
        }
        "pi" => {
            expect_arity("pi", args, 0)?;
            Ok(EvalValue::from(std::f64::consts::PI))
        }
        "log" => {
            expect_arity("log", args, 1)?;
            eval_float_math(store, row, &args[0], "log", f64::ln, ctx)
        }
        "log10" => {
            expect_arity("log10", args, 1)?;
            eval_float_math(store, row, &args[0], "log10", f64::log10, ctx)
        }
        "exp" => {
            expect_arity("exp", args, 1)?;
            eval_float_math(store, row, &args[0], "exp", f64::exp, ctx)
        }
        "sin" => {
            expect_arity("sin", args, 1)?;
            eval_float_math(store, row, &args[0], "sin", f64::sin, ctx)
        }
        "cos" => {
            expect_arity("cos", args, 1)?;
            eval_float_math(store, row, &args[0], "cos", f64::cos, ctx)
        }
        "tan" => {
            expect_arity("tan", args, 1)?;
            eval_float_math(store, row, &args[0], "tan", f64::tan, ctx)
        }
        "acos" => {
            expect_arity("acos", args, 1)?;
            eval_float_math(store, row, &args[0], "acos", f64::acos, ctx)
        }
        "asin" => {
            expect_arity("asin", args, 1)?;
            eval_float_math(store, row, &args[0], "asin", f64::asin, ctx)
        }
        "atan" => {
            expect_arity("atan", args, 1)?;
            eval_float_math(store, row, &args[0], "atan", f64::atan, ctx)
        }
        "atan2" => {
            expect_arity("atan2", args, 2)?;
            let y_val = eval_expr(store, row, &args[0], ctx)?;
            let x_val = eval_expr(store, row, &args[1], ctx)?;
            if y_val.is_null() || x_val.is_null() {
                return Ok(EvalValue::null());
            }
            let y = expect_number(&y_val, "atan2")?;
            let x = expect_number(&x_val, "atan2")?;
            Ok(EvalValue::from(y.atan2(x)))
        }
        "radians" => {
            expect_arity("radians", args, 1)?;
            eval_float_math(store, row, &args[0], "radians", f64::to_radians, ctx)
        }
        "degrees" => {
            expect_arity("degrees", args, 1)?;
            eval_float_math(store, row, &args[0], "degrees", f64::to_degrees, ctx)
        }
        "timestamp" => {
            expect_arity("timestamp", args, 0)?;
            let ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            Ok(EvalValue::from(ms))
        }
        "randomuuid" => {
            expect_arity("randomUUID", args, 0)?;
            Ok(EvalValue::from(generate_uuid_v4()))
        }
        "date" => {
            expect_arity_range("date", args, 0, 1)?;
            if args.is_empty() {
                let secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let days = secs.div_euclid(86_400);
                let (year, month, day) = civil_from_days(days);
                return Ok(EvalValue::from(format!("{year:04}-{month:02}-{day:02}")));
            }
            match eval_expr(store, row, &args[0], ctx)? {
                EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
                EvalValue::Scalar(PropertyValue::String(s)) => {
                    let formatted = validate_iso_date(&s)?;
                    Ok(EvalValue::from(formatted))
                }
                other => Err(GraphError::TypeError(format!(
                    "date() expects String, got {}",
                    other.type_name()
                ))),
            }
        }

        // --- Vector Similarity Functions ---
        "cosinesimilarity" => {
            expect_arity("cosineSimilarity", args, 2)?;
            eval_vector_binary(
                store,
                row,
                &args[0],
                &args[1],
                "cosineSimilarity",
                ctx,
                |a, b| {
                    let mut dot = 0.0_f64;
                    let mut norm_a_sq = 0.0_f64;
                    let mut norm_b_sq = 0.0_f64;
                    for (&x, &y) in a.iter().zip(b.iter()) {
                        dot += x * y;
                        norm_a_sq += x * x;
                        norm_b_sq += y * y;
                    }
                    if norm_a_sq == 0.0 || norm_b_sq == 0.0 {
                        0.0_f64
                    } else {
                        dot / (norm_a_sq.sqrt() * norm_b_sq.sqrt())
                    }
                },
            )
        }
        "euclideandistance" => {
            expect_arity("euclideanDistance", args, 2)?;
            eval_vector_binary(
                store,
                row,
                &args[0],
                &args[1],
                "euclideanDistance",
                ctx,
                |a, b| {
                    let mut sum_sq = 0.0_f64;
                    for (&x, &y) in a.iter().zip(b.iter()) {
                        let diff = x - y;
                        sum_sq += diff * diff;
                    }
                    sum_sq.sqrt()
                },
            )
        }
        "dotproduct" => {
            expect_arity("dotProduct", args, 2)?;
            eval_vector_binary(store, row, &args[0], &args[1], "dotProduct", ctx, |a, b| {
                let mut dot = 0.0_f64;
                for (&x, &y) in a.iter().zip(b.iter()) {
                    dot += x * y;
                }
                dot
            })
        }

        _ => {
            if let Some(func) = ctx.registry.get_function(&lower).cloned() {
                let mut evaluated_owned: Vec<Option<EvalValue>> = Vec::with_capacity(args.len());
                for arg in args {
                    if let PlanExpr::Variable(var) = arg {
                        if row.get(var).is_some() {
                            evaluated_owned.push(None);
                            continue;
                        }
                    }
                    evaluated_owned.push(Some(eval_expr(store, row, arg, ctx)?));
                }
                let mut arg_refs: Vec<ArgRef<'_>> = Vec::with_capacity(args.len());
                for (i, arg) in args.iter().enumerate() {
                    if let Some(val) = evaluated_owned[i].as_ref() {
                        arg_refs.push(ArgRef::from_eval(val));
                    } else if let PlanExpr::Variable(var) = arg {
                        if let Some(binding) = row.get(var) {
                            arg_refs.push(ArgRef::from_binding(binding, &ctx.param_lists));
                        } else {
                            arg_refs.push(ArgRef::Null);
                        }
                    }
                }
                let mut fn_ctx = FunctionContext {
                    store,
                    regex_cache: &mut ctx.regex_cache,
                };
                return func.call(&mut fn_ctx, &arg_refs);
            }
            Err(GraphError::Execution(format!("unknown function `{name}`")))
        }
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Generates an RFC-4122 version-4 UUID string using `SystemTime`, an atomic monotonic counter,
/// and OS-seeded `RandomState` entropy without external crates or `unsafe`.
fn generate_uuid_v4() -> String {
    static UUID_COUNTER: AtomicU64 = AtomicU64::new(1);

    let seq = UUID_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let nanos_lo = nanos as u64;
    let nanos_hi = (nanos >> 64) as u64;

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(seq);
    h1.write_u64(nanos_lo);
    h1.write_u64(0x243f_6a88_85a3_08d3);
    let hi = splitmix64(h1.finish() ^ seq.rotate_left(17));

    let mut h2 = RandomState::new().build_hasher();
    h2.write_u64(seq.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    h2.write_u64(nanos_lo ^ nanos_hi);
    h2.write_u64(0x1319_8a2e_0370_7344);
    let lo = splitmix64(h2.finish() ^ hi.rotate_right(29));

    let hi_bytes = hi.to_be_bytes();
    let lo_bytes = lo.to_be_bytes();
    let mut b = [0_u8; 16];
    b[..8].copy_from_slice(&hi_bytes);
    b[8..].copy_from_slice(&lo_bytes);

    // RFC-4122 version 4 (`0100xxxx`) and variant 1 (`10xxxxxx`).
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3],
        b[4], b[5],
        b[6], b[7],
        b[8], b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Converts days since Unix epoch (`1970-01-01`) into proleptic Gregorian `(year, month, day)`.
const fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

const fn is_leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

const fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn validate_iso_date(raw: &str) -> Result<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return Err(GraphError::Execution(format!(
            "invalid date string `{raw}` (expected YYYY-MM-DD)"
        )));
    }
    let parse_digits = |slice: &[u8]| -> Option<u32> {
        let mut acc = 0_u32;
        for &ch in slice {
            if !ch.is_ascii_digit() {
                return None;
            }
            acc = acc * 10 + u32::from(ch - b'0');
        }
        Some(acc)
    };
    let (Some(year), Some(month), Some(day)) = (
        parse_digits(&bytes[0..4]),
        parse_digits(&bytes[5..7]),
        parse_digits(&bytes[8..10]),
    ) else {
        return Err(GraphError::Execution(format!(
            "invalid date string `{raw}` (expected YYYY-MM-DD)"
        )));
    };
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return Err(GraphError::Execution(format!(
            "invalid calendar date `{raw}`"
        )));
    }
    Ok(format!("{year:04}-{month:02}-{day:02}"))
}

fn eval_string_unary<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    arg: &PlanExpr,
    name: &str,
    f: impl FnOnce(&str) -> String,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    match eval_expr(store, row, arg, ctx)? {
        EvalValue::Scalar(PropertyValue::Null) => Ok(EvalValue::null()),
        EvalValue::Scalar(PropertyValue::String(s)) => Ok(EvalValue::from(f(&s))),
        other => Err(GraphError::TypeError(format!(
            "{name}() expects String, got {}",
            other.type_name()
        ))),
    }
}

fn apply_rounding_mode(scaled: f64, mode: &str) -> Result<f64> {
    if !scaled.is_finite() {
        return Ok(scaled);
    }
    match mode.to_ascii_uppercase().as_str() {
        "HALF_UP" => Ok(scaled.round()),
        "HALF_DOWN" => {
            let frac = scaled.fract().abs();
            if (frac - 0.5).abs() < f64::EPSILON {
                Ok(scaled.trunc())
            } else {
                Ok(scaled.round())
            }
        }
        "HALF_EVEN" => Ok(scaled.round_ties_even()),
        "UP" => {
            if scaled >= 0.0 {
                Ok(scaled.ceil())
            } else {
                Ok(scaled.floor())
            }
        }
        "DOWN" => Ok(scaled.trunc()),
        "CEILING" => Ok(scaled.ceil()),
        "FLOOR" => Ok(scaled.floor()),
        other => Err(GraphError::Execution(format!(
            "unsupported round() mode `{other}`"
        ))),
    }
}

fn eval_float_math<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    arg: &PlanExpr,
    name: &str,
    f: impl FnOnce(f64) -> f64,
    ctx: &mut ExecCtx<'_>,
) -> Result<EvalValue> {
    let val = eval_expr(store, row, arg, ctx)?;
    if val.is_null() {
        return Ok(EvalValue::null());
    }
    let num = expect_number(&val, name)?;
    Ok(EvalValue::from(f(num)))
}

fn expect_number(val: &EvalValue, fn_name: &str) -> Result<f64> {
    match val {
        EvalValue::Scalar(PropertyValue::Int(i)) => Ok(*i as f64),
        EvalValue::Scalar(PropertyValue::Float(f)) => Ok(*f),
        other => Err(GraphError::TypeError(format!(
            "{fn_name}() expects Number, got {}",
            other.type_name()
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

fn expect_arity_range(name: &str, args: &[PlanExpr], min: usize, max: usize) -> Result<()> {
    if args.len() < min || args.len() > max {
        return Err(GraphError::Execution(format!(
            "{name}() expects {min}..={max} arguments, got {}",
            args.len()
        )));
    }
    Ok(())
}

fn extract_numeric_vector(val: &EvalValue, fn_name: &str) -> Result<Vec<f64>> {
    match val {
        EvalValue::Scalar(PropertyValue::List(items)) => {
            if items.is_empty() {
                return Err(GraphError::TypeError(format!(
                    "{fn_name}() requires non-empty numeric lists"
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    PropertyValue::Int(i) => out.push(*i as f64),
                    PropertyValue::Float(f) => out.push(*f),
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "{fn_name}() expects numeric list elements, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        EvalValue::List(items) => {
            if items.is_empty() {
                return Err(GraphError::TypeError(format!(
                    "{fn_name}() requires non-empty numeric lists"
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    EvalValue::Scalar(PropertyValue::Int(i)) => out.push(*i as f64),
                    EvalValue::Scalar(PropertyValue::Float(f)) => out.push(*f),
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "{fn_name}() expects numeric list elements, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        other => Err(GraphError::TypeError(format!(
            "{fn_name}() expects List of Numbers, got {}",
            other.type_name()
        ))),
    }
}

fn eval_vector_binary<S: GraphStore>(
    store: &S,
    row: &ExecRow,
    lhs_expr: &PlanExpr,
    rhs_expr: &PlanExpr,
    fn_name: &str,
    ctx: &mut ExecCtx<'_>,
    op: impl FnOnce(&[f64], &[f64]) -> f64,
) -> Result<EvalValue> {
    let lhs = eval_expr(store, row, lhs_expr, ctx)?;
    let rhs = eval_expr(store, row, rhs_expr, ctx)?;
    if lhs.is_null() || rhs.is_null() {
        return Ok(EvalValue::null());
    }
    let v1 = extract_numeric_vector(&lhs, fn_name)?;
    let v2 = extract_numeric_vector(&rhs, fn_name)?;
    if v1.len() != v2.len() {
        return Err(GraphError::TypeError(format!(
            "{fn_name}() vector dimension mismatch: {} vs {}",
            v1.len(),
            v2.len()
        )));
    }
    Ok(EvalValue::from(op(&v1, &v2)))
}
