//! Built-in graph algorithms (`algo.*`) and metadata introspection procedures (`db.*`)
//! implemented purely over `graph_core::GraphStore` with zero `unsafe`, zero `unwrap`/`expect`,
//! and deterministic outputs.

use crate::eval::BindingValue;
use crate::registry::{
    ArgRef, CypherProcedure, GraphPlugin, ProcedureContext, ProcedureMode, ProcedureOutput,
    ProcedureRegistry, ProcedureValue,
};
use crate::result::EvalValue;
use graph_core::{Direction, EdgeId, GraphError, GraphStore, NodeId, PropertyValue, Result};
use graph_cypher::ast::YieldItem;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeSet, BinaryHeap, HashMap};
use std::ops::ControlFlow;

const PAGERANK_COLS: &[&str] = &["node", "score"];
const CONNECTED_COMPONENTS_COLS: &[&str] = &["node", "componentId"];
const DIJKSTRA_COLS: &[&str] = &["path", "totalCost"];
const TRIANGLE_COUNT_COLS: &[&str] = &["node", "triangles"];
const DEGREE_COLS: &[&str] = &["node", "inDegree", "outDegree", "totalDegree"];
const KNN_COLS: &[&str] = &["node", "score"];
const DB_STATS_COLS: &[&str] = &[
    "nodes",
    "edges",
    "labels",
    "relationshipTypes",
    "indexes",
    "rangeIndexes",
    "constraints",
];
const DB_LABELS_COLS: &[&str] = &["label", "count"];
const DB_REL_TYPES_COLS: &[&str] = &["relationshipType", "count"];
const DB_INDEXES_COLS: &[&str] = &["label", "property", "type"];
const DB_CONSTRAINTS_COLS: &[&str] = &["label", "property", "type"];
const DBMS_COMPONENTS_COLS: &[&str] = &["name", "versions", "edition"];
const EMPTY_COLS: &[&str] = &[];

/// Built-in procedure kind resolved case-insensitively from its Cypher `CALL` name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuiltinProcedure {
    AlgoPageRank,
    AlgoConnectedComponents,
    AlgoDijkstra,
    AlgoTriangleCount,
    AlgoDegree,
    AlgoKnn,
    DbStats,
    DbLabels,
    DbRelationshipTypes,
    DbIndexes,
    DbConstraints,
    DbAwaitIndexes,
    DbmsComponents,
}

impl BuiltinProcedure {
    const ALL: [Self; 13] = [
        Self::AlgoPageRank,
        Self::AlgoConnectedComponents,
        Self::AlgoDijkstra,
        Self::AlgoTriangleCount,
        Self::AlgoDegree,
        Self::AlgoKnn,
        Self::DbStats,
        Self::DbLabels,
        Self::DbRelationshipTypes,
        Self::DbIndexes,
        Self::DbConstraints,
        Self::DbAwaitIndexes,
        Self::DbmsComponents,
    ];

    /// Returns the canonical Cypher procedure name.
    pub(crate) const fn canonical_name(self) -> &'static str {
        match self {
            Self::AlgoPageRank => "algo.pageRank",
            Self::AlgoConnectedComponents => "algo.connectedComponents",
            Self::AlgoDijkstra => "algo.dijkstra",
            Self::AlgoTriangleCount => "algo.triangleCount",
            Self::AlgoDegree => "algo.degree",
            Self::AlgoKnn => "algo.knn",
            Self::DbStats => "db.stats",
            Self::DbLabels => "db.labels",
            Self::DbRelationshipTypes => "db.relationshipTypes",
            Self::DbIndexes => "db.indexes",
            Self::DbConstraints => "db.constraints",
            Self::DbAwaitIndexes => "db.awaitIndexes",
            Self::DbmsComponents => "dbms.components",
        }
    }

    /// Resolves a dot-separated procedure name case-insensitively.
    pub(crate) fn resolve(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "algo.pagerank" => Ok(Self::AlgoPageRank),
            "algo.connectedcomponents" => Ok(Self::AlgoConnectedComponents),
            "algo.dijkstra" => Ok(Self::AlgoDijkstra),
            "algo.trianglecount" => Ok(Self::AlgoTriangleCount),
            "algo.degree" => Ok(Self::AlgoDegree),
            "algo.knn" => Ok(Self::AlgoKnn),
            "db.stats" => Ok(Self::DbStats),
            "db.labels" => Ok(Self::DbLabels),
            "db.relationshiptypes" => Ok(Self::DbRelationshipTypes),
            "db.indexes" => Ok(Self::DbIndexes),
            "db.constraints" => Ok(Self::DbConstraints),
            "db.awaitindexes" => Ok(Self::DbAwaitIndexes),
            "dbms.components" => Ok(Self::DbmsComponents),
            _ => Err(GraphError::Planning(format!("unknown procedure `{name}`"))),
        }
    }

    /// Returns the canonical output column schema of this procedure.
    pub(crate) const fn output_columns(self) -> &'static [&'static str] {
        match self {
            Self::AlgoPageRank => PAGERANK_COLS,
            Self::AlgoConnectedComponents => CONNECTED_COMPONENTS_COLS,
            Self::AlgoDijkstra => DIJKSTRA_COLS,
            Self::AlgoTriangleCount => TRIANGLE_COUNT_COLS,
            Self::AlgoDegree => DEGREE_COLS,
            Self::AlgoKnn => KNN_COLS,
            Self::DbStats => DB_STATS_COLS,
            Self::DbLabels => DB_LABELS_COLS,
            Self::DbRelationshipTypes => DB_REL_TYPES_COLS,
            Self::DbIndexes => DB_INDEXES_COLS,
            Self::DbConstraints => DB_CONSTRAINTS_COLS,
            Self::DbAwaitIndexes => EMPTY_COLS,
            Self::DbmsComponents => DBMS_COMPONENTS_COLS,
        }
    }
}

/// Validates `yield_items` / `yield_all` against a fixed column `schema`, returning
/// `(canonical_column, local_output_name)` pairs in projection order.
pub(crate) fn resolve_columns_yield(
    schema: &[&str],
    context: &str,
    yield_items: &[YieldItem],
    yield_all: bool,
) -> Result<Vec<(String, String)>> {
    if schema.is_empty() {
        if !yield_items.is_empty() || yield_all {
            return Err(GraphError::Planning(format!(
                "{context} is a void operation and does not support YIELD"
            )));
        }
        return Ok(Vec::new());
    }

    if yield_all || yield_items.is_empty() {
        return Ok(schema
            .iter()
            .map(|&col| (col.to_owned(), col.to_owned()))
            .collect());
    }

    let mut out = Vec::with_capacity(yield_items.len());
    for item in yield_items {
        let canonical = schema
            .iter()
            .copied()
            .find(|&c| c == item.name)
            .or_else(|| {
                schema
                    .iter()
                    .copied()
                    .find(|&c| c.eq_ignore_ascii_case(&item.name))
            })
            .ok_or_else(|| {
                GraphError::Planning(format!(
                    "{context} does not yield column `{}` (available: {})",
                    item.name,
                    schema.join(", ")
                ))
            })?;
        let local_name = item.alias.clone().unwrap_or_else(|| item.name.clone());
        out.push((canonical.to_owned(), local_name));
    }
    Ok(out)
}

/// Executes a built-in procedure kind over a `&S` store reference.
fn execute_builtin_kind<S: GraphStore>(
    store: &S,
    proc: BuiltinProcedure,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    match proc {
        BuiltinProcedure::AlgoPageRank => exec_page_rank(store, args),
        BuiltinProcedure::AlgoConnectedComponents => exec_connected_components(store, args),
        BuiltinProcedure::AlgoDijkstra => exec_dijkstra(store, args),
        BuiltinProcedure::AlgoTriangleCount => exec_triangle_count(store, args),
        BuiltinProcedure::AlgoDegree => exec_degree(store, args),
        BuiltinProcedure::AlgoKnn => exec_knn(store, args),
        BuiltinProcedure::DbStats => exec_db_stats(store, args),
        BuiltinProcedure::DbLabels => exec_db_labels(store, args),
        BuiltinProcedure::DbRelationshipTypes => exec_db_rel_types(store, args),
        BuiltinProcedure::DbIndexes => exec_db_indexes(store, args),
        BuiltinProcedure::DbConstraints => exec_db_constraints(store, args),
        BuiltinProcedure::DbAwaitIndexes => {
            check_arity("db.awaitIndexes", args, 0, 1)?;
            let _ = arg_opt_f64(args, 0, 300.0, "db.awaitIndexes", "timeOutSeconds")?;
            Ok(Vec::new())
        }
        BuiltinProcedure::DbmsComponents => {
            check_arity("dbms.components", args, 0, 0)?;
            Ok(vec![vec![
                BindingValue::Eval(EvalValue::from("Neo4j Kernel")),
                BindingValue::Eval(EvalValue::Scalar(PropertyValue::List(vec![
                    PropertyValue::String("5.26.0".to_owned()),
                ]))),
                BindingValue::Eval(EvalValue::from("community")),
            ]])
        }
    }
}

fn binding_to_proc_value(b: BindingValue) -> ProcedureValue {
    match b {
        BindingValue::Node(id) => ProcedureValue::Node(id),
        BindingValue::Edge(id) => ProcedureValue::Edge(id),
        BindingValue::EdgeList(ids) => ProcedureValue::EdgeList(ids),
        BindingValue::Path { nodes, edges } => ProcedureValue::Path { nodes, edges },
        BindingValue::Eval(v) => ProcedureValue::Eval(v),
        BindingValue::ParamElem(..) => ProcedureValue::Eval(EvalValue::null()),
    }
}

#[derive(Debug, Clone, Copy)]
struct BuiltinAlgoDbProc(BuiltinProcedure);

impl CypherProcedure for BuiltinAlgoDbProc {
    fn name(&self) -> &str {
        self.0.canonical_name()
    }

    fn mode(&self) -> ProcedureMode {
        ProcedureMode::Read
    }

    fn output(&self) -> ProcedureOutput {
        let cols = self.0.output_columns();
        if cols.is_empty() {
            ProcedureOutput::Void
        } else {
            ProcedureOutput::Columns(cols)
        }
    }

    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>> {
        let bindings: Vec<BindingValue> = args.iter().copied().map(ArgRef::to_binding).collect();
        let store_ref = ctx.store_mut();
        let rows = execute_builtin_kind(&store_ref, self.0, &bindings)?;
        Ok(rows
            .into_iter()
            .map(|r| r.into_iter().map(binding_to_proc_value).collect())
            .collect())
    }
}

/// Built-in plugin registering the standard `algo.*` graph analytics and `db.*` introspection procedures.
#[derive(Debug, Clone, Copy, Default)]
pub struct AlgoAndDbPlugin;

impl GraphPlugin for AlgoAndDbPlugin {
    fn name(&self) -> &str {
        "algo-and-db"
    }

    fn register(&self, registry: &mut ProcedureRegistry) -> Result<()> {
        for proc in BuiltinProcedure::ALL {
            registry.register_procedure(BuiltinAlgoDbProc(proc))?;
        }
        Ok(())
    }
}

/// Validates a procedure name and its `YIELD` projection list at plan time, returning
/// `(canonical_procedure_column, local_output_name)` pairs in projection order.
#[allow(dead_code)]
pub(crate) fn resolve_procedure_yields(
    proc_name: &str,
    yield_items: &[YieldItem],
    yield_all: bool,
) -> Result<Vec<(String, String)>> {
    let proc = BuiltinProcedure::resolve(proc_name)?;
    let schema = proc.output_columns();
    resolve_columns_yield(
        schema,
        &format!("procedure `{proc_name}`"),
        yield_items,
        yield_all,
    )
}

/// Executes a built-in procedure over `store` with already-evaluated positional `args`,
/// returning rows aligned with `BuiltinProcedure::output_columns()`.
#[allow(dead_code)]
pub(crate) fn execute_procedure<S: GraphStore>(
    store: &S,
    proc_name: &str,
    args: &[BindingValue],
) -> Result<(&'static [&'static str], Vec<Vec<BindingValue>>)> {
    let proc = BuiltinProcedure::resolve(proc_name)?;
    let schema = proc.output_columns();
    let rows = execute_builtin_kind(store, proc, args)?;
    Ok((schema, rows))
}

fn check_arity(name: &str, args: &[BindingValue], min: usize, max: usize) -> Result<()> {
    if args.len() < min || args.len() > max {
        if min == max {
            return Err(GraphError::Execution(format!(
                "{name}() expects {min} argument(s), got {}",
                args.len()
            )));
        }
        return Err(GraphError::Execution(format!(
            "{name}() expects {min}..={max} arguments, got {}",
            args.len()
        )));
    }
    Ok(())
}

fn arg_opt_str<'a>(
    args: &'a [BindingValue],
    idx: usize,
    proc_name: &str,
    param_name: &str,
) -> Result<Option<&'a str>> {
    let Some(val) = args.get(idx) else {
        return Ok(None);
    };
    match val {
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => Ok(None),
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::String(s))) => Ok(Some(s.as_str())),
        other => Err(GraphError::TypeError(format!(
            "{proc_name}() parameter `{param_name}` expects String or Null, got {}",
            other.type_name()
        ))),
    }
}

fn arg_opt_usize(
    args: &[BindingValue],
    idx: usize,
    default: usize,
    proc_name: &str,
    param_name: &str,
) -> Result<usize> {
    let Some(val) = args.get(idx) else {
        return Ok(default);
    };
    match val {
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => Ok(default),
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Int(i))) => {
            if *i < 0 {
                return Err(GraphError::Execution(format!(
                    "{proc_name}() parameter `{param_name}` must be non-negative, got {i}"
                )));
            }
            Ok(*i as usize)
        }
        other => Err(GraphError::TypeError(format!(
            "{proc_name}() parameter `{param_name}` expects Integer or Null, got {}",
            other.type_name()
        ))),
    }
}

fn arg_opt_f64(
    args: &[BindingValue],
    idx: usize,
    default: f64,
    proc_name: &str,
    param_name: &str,
) -> Result<f64> {
    let Some(val) = args.get(idx) else {
        return Ok(default);
    };
    match val {
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => Ok(default),
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Float(f))) => Ok(*f),
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Int(i))) => Ok(*i as f64),
        other => Err(GraphError::TypeError(format!(
            "{proc_name}() parameter `{param_name}` expects Float or Null, got {}",
            other.type_name()
        ))),
    }
}

fn arg_node_id(
    args: &[BindingValue],
    idx: usize,
    proc_name: &str,
    param_name: &str,
) -> Result<Option<NodeId>> {
    let Some(val) = args.get(idx) else {
        return Err(GraphError::Execution(format!(
            "{proc_name}() missing required parameter `{param_name}`"
        )));
    };
    match val {
        BindingValue::Node(nid) => Ok(Some(*nid)),
        BindingValue::Eval(EvalValue::Node(n)) => Ok(Some(n.id)),
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Int(i))) => {
            if *i < 0 {
                return Err(GraphError::Execution(format!(
                    "{proc_name}() parameter `{param_name}` node ID must be non-negative, got {i}"
                )));
            }
            Ok(Some(NodeId::new(*i as u64)))
        }
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Null)) => Ok(None),
        other => Err(GraphError::TypeError(format!(
            "{proc_name}() parameter `{param_name}` expects Node or Integer ID, got {}",
            other.type_name()
        ))),
    }
}

fn parse_direction(raw: Option<&str>, default: Direction, proc_name: &str) -> Result<Direction> {
    let Some(s) = raw else {
        return Ok(default);
    };
    match s.to_ascii_uppercase().as_str() {
        "OUTGOING" | "OUT" => Ok(Direction::Outgoing),
        "INCOMING" | "IN" => Ok(Direction::Incoming),
        "BOTH" | "UNDIRECTED" => Ok(Direction::Both),
        _ => Err(GraphError::Execution(format!(
            "{proc_name}() invalid direction `{s}` (expected 'OUTGOING', 'INCOMING', or 'BOTH')"
        ))),
    }
}

fn collect_sorted_nodes<S: GraphStore>(store: &S, label: Option<&str>) -> Vec<NodeId> {
    let mut nodes = match label {
        Some(l) => store.nodes_by_label(l),
        None => store.all_node_ids(),
    };
    nodes.sort_unstable();
    nodes
}

/// 1. `algo.pageRank([label, relType, iterations, damping]) -> (node, score)`
fn exec_page_rank<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("algo.pageRank", args, 0, 4)?;
    let label = arg_opt_str(args, 0, "algo.pageRank", "label")?;
    let rel_type = arg_opt_str(args, 1, "algo.pageRank", "relType")?;
    let iterations = arg_opt_usize(args, 2, 20, "algo.pageRank", "iterations")?;
    let damping = arg_opt_f64(args, 3, 0.85, "algo.pageRank", "damping")?;
    if !damping.is_finite() || !(0.0..=1.0).contains(&damping) {
        return Err(GraphError::Execution(format!(
            "algo.pageRank() damping factor must be in [0.0, 1.0], got {damping}"
        )));
    }

    let nodes = collect_sorted_nodes(store, label);
    let n = nodes.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut id_to_idx: HashMap<NodeId, usize> = HashMap::with_capacity(n);
    for (idx, &nid) in nodes.iter().enumerate() {
        id_to_idx.insert(nid, idx);
    }

    // Build compact CSR outgoing adjacency over the induced subgraph.
    let mut offsets: Vec<usize> = Vec::with_capacity(n + 1);
    let mut targets: Vec<usize> = Vec::with_capacity(store.edge_count().min(n.saturating_mul(8)));
    offsets.push(0);
    for &nid in &nodes {
        store.for_each_neighbor(nid, Direction::Outgoing, rel_type, &mut |entry| {
            if let Some(&v_idx) = id_to_idx.get(&entry.neighbor_id) {
                targets.push(v_idx);
            }
            ControlFlow::Continue(())
        });
        offsets.push(targets.len());
    }

    let n_f64 = n as f64;
    let init_rank = 1.0 / n_f64;
    let mut ranks = vec![init_rank; n];
    let mut next_ranks = vec![0.0_f64; n];
    let base = (1.0 - damping) / n_f64;

    for _ in 0..iterations {
        next_ranks.fill(base);
        let mut dangling_sum = 0.0_f64;

        for u in 0..n {
            let start = offsets[u];
            let end = offsets[u + 1];
            let deg = end - start;
            if deg == 0 {
                dangling_sum += ranks[u];
            } else {
                let contrib = damping * ranks[u] / (deg as f64);
                for &v in &targets[start..end] {
                    next_ranks[v] += contrib;
                }
            }
        }

        if dangling_sum != 0.0 {
            let share = damping * dangling_sum / n_f64;
            for r in &mut next_ranks {
                *r += share;
            }
        }

        std::mem::swap(&mut ranks, &mut next_ranks);
    }

    let mut out = Vec::with_capacity(n);
    for (nid, score) in nodes.into_iter().zip(ranks) {
        out.push(vec![
            BindingValue::Node(nid),
            BindingValue::Eval(EvalValue::from(score)),
        ]);
    }
    Ok(out)
}

/// 2. `algo.connectedComponents([label, relType]) -> (node, componentId)`
fn exec_connected_components<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("algo.connectedComponents", args, 0, 2)?;
    let label = arg_opt_str(args, 0, "algo.connectedComponents", "label")?;
    let rel_type = arg_opt_str(args, 1, "algo.connectedComponents", "relType")?;

    let nodes = collect_sorted_nodes(store, label);
    let n = nodes.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut id_to_idx: HashMap<NodeId, usize> = HashMap::with_capacity(n);
    for (idx, &nid) in nodes.iter().enumerate() {
        id_to_idx.insert(nid, idx);
    }

    let mut parent: Vec<usize> = (0..n).collect();
    let mut rank: Vec<u8> = vec![0; n];

    let find = |parent: &mut [usize], mut x: usize| -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    };

    for (u_idx, &nid) in nodes.iter().enumerate() {
        store.for_each_neighbor(nid, Direction::Outgoing, rel_type, &mut |entry| {
            if let Some(&v_idx) = id_to_idx.get(&entry.neighbor_id) {
                let ru = find(&mut parent, u_idx);
                let rv = find(&mut parent, v_idx);
                if ru != rv {
                    match rank[ru].cmp(&rank[rv]) {
                        Ordering::Less => parent[ru] = rv,
                        Ordering::Greater => parent[rv] = ru,
                        Ordering::Equal => {
                            parent[rv] = ru;
                            rank[ru] = rank[ru].saturating_add(1);
                        }
                    }
                }
            }
            ControlFlow::Continue(())
        });
    }

    // Assign deterministic component IDs `0..k` ordered by ascending minimum `NodeId`.
    // Because `nodes` is already sorted ascending by `NodeId`, the first time a root is
    // encountered corresponds directly to that component's minimum `NodeId`!
    let mut root_to_comp: HashMap<usize, i64> = HashMap::new();
    let mut next_comp_id: i64 = 0;
    let mut out = Vec::with_capacity(n);
    for (idx, &nid) in nodes.iter().enumerate() {
        let root = find(&mut parent, idx);
        let comp_id = *root_to_comp.entry(root).or_insert_with(|| {
            let cid = next_comp_id;
            next_comp_id += 1;
            cid
        });
        out.push(vec![
            BindingValue::Node(nid),
            BindingValue::Eval(EvalValue::from(comp_id)),
        ]);
    }

    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct DijkstraState {
    cost: f64,
    node: NodeId,
}

impl PartialEq for DijkstraState {
    fn eq(&self, other: &Self) -> bool {
        self.cost.total_cmp(&other.cost) == Ordering::Equal && self.node == other.node
    }
}

impl Eq for DijkstraState {}

impl PartialOrd for DijkstraState {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DijkstraState {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cost
            .total_cmp(&other.cost)
            .then_with(|| self.node.cmp(&other.node))
    }
}

/// 3. `algo.dijkstra(startNode, endNode [, weightProp, relType, direction]) -> (path, totalCost)`
fn exec_dijkstra<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("algo.dijkstra", args, 2, 5)?;
    let Some(start_id) = arg_node_id(args, 0, "algo.dijkstra", "startNode")? else {
        return Ok(Vec::new());
    };
    let Some(end_id) = arg_node_id(args, 1, "algo.dijkstra", "endNode")? else {
        return Ok(Vec::new());
    };
    let weight_prop = arg_opt_str(args, 2, "algo.dijkstra", "weightProp")?;
    let rel_type = arg_opt_str(args, 3, "algo.dijkstra", "relType")?;
    let dir_raw = arg_opt_str(args, 4, "algo.dijkstra", "direction")?;
    let direction = parse_direction(dir_raw, Direction::Outgoing, "algo.dijkstra")?;

    if store.get_node(start_id).is_none() || store.get_node(end_id).is_none() {
        return Ok(Vec::new());
    }

    if start_id == end_id {
        return Ok(vec![vec![
            BindingValue::Path {
                nodes: vec![start_id],
                edges: Vec::new(),
            },
            BindingValue::Eval(EvalValue::from(0.0_f64)),
        ]]);
    }

    let mut dist: HashMap<NodeId, f64> = HashMap::new();
    let mut prev: HashMap<NodeId, (NodeId, EdgeId)> = HashMap::new();
    let mut heap: BinaryHeap<Reverse<DijkstraState>> = BinaryHeap::new();

    dist.insert(start_id, 0.0);
    heap.push(Reverse(DijkstraState {
        cost: 0.0,
        node: start_id,
    }));

    while let Some(Reverse(DijkstraState { cost, node })) = heap.pop() {
        if dist.get(&node).is_some_and(|&best| cost > best) {
            continue;
        }
        if node == end_id {
            let mut path_nodes = vec![end_id];
            let mut path_edges = Vec::new();
            let mut curr = end_id;
            while let Some(&(parent_node, via_edge)) = prev.get(&curr) {
                path_edges.push(via_edge);
                path_nodes.push(parent_node);
                curr = parent_node;
                if curr == start_id {
                    break;
                }
            }
            path_nodes.reverse();
            path_edges.reverse();
            return Ok(vec![vec![
                BindingValue::Path {
                    nodes: path_nodes,
                    edges: path_edges,
                },
                BindingValue::Eval(EvalValue::from(cost)),
            ]]);
        }

        let mut relax_err: Option<GraphError> = None;
        store.for_each_neighbor(node, direction, rel_type, &mut |entry| {
            let weight = match weight_prop {
                None => 1.0_f64,
                Some(key) => {
                    let Some(edge) = store.get_edge(entry.edge_id) else {
                        return ControlFlow::Continue(());
                    };
                    match edge.property(key) {
                        None | Some(PropertyValue::Null) => 1.0_f64,
                        Some(PropertyValue::Int(i)) => *i as f64,
                        Some(PropertyValue::Float(f)) => *f,
                        Some(other) => {
                            relax_err = Some(GraphError::TypeError(format!(
                                "algo.dijkstra() weight property `{key}` must be numeric, got {}",
                                other.type_name()
                            )));
                            return ControlFlow::Break(());
                        }
                    }
                }
            };

            if !weight.is_finite() || weight < 0.0 {
                relax_err = Some(GraphError::Execution(format!(
                    "algo.dijkstra() requires non-negative finite edge weights, got {weight}"
                )));
                return ControlFlow::Break(());
            }

            let next_cost = cost + weight;
            let is_better = match dist.get(&entry.neighbor_id) {
                None => true,
                Some(&cur) => next_cost < cur,
            };
            if is_better {
                dist.insert(entry.neighbor_id, next_cost);
                prev.insert(entry.neighbor_id, (node, entry.edge_id));
                heap.push(Reverse(DijkstraState {
                    cost: next_cost,
                    node: entry.neighbor_id,
                }));
            }
            ControlFlow::Continue(())
        });

        if let Some(err) = relax_err {
            return Err(err);
        }
    }

    Ok(Vec::new())
}

/// 4. `algo.triangleCount([label, relType]) -> (node, triangles)`
fn exec_triangle_count<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("algo.triangleCount", args, 0, 2)?;
    let label = arg_opt_str(args, 0, "algo.triangleCount", "label")?;
    let rel_type = arg_opt_str(args, 1, "algo.triangleCount", "relType")?;

    let nodes = collect_sorted_nodes(store, label);
    let n = nodes.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let mut id_to_idx: HashMap<NodeId, usize> = HashMap::with_capacity(n);
    for (idx, &nid) in nodes.iter().enumerate() {
        id_to_idx.insert(nid, idx);
    }

    // Build deduplicated simple undirected adjacency lists (skipping self-loops).
    let mut adj: Vec<Vec<usize>> = Vec::with_capacity(n);
    for (u_idx, &nid) in nodes.iter().enumerate() {
        let mut nbrs = Vec::new();
        store.for_each_neighbor(nid, Direction::Both, rel_type, &mut |entry| {
            if let Some(&v_idx) = id_to_idx.get(&entry.neighbor_id) {
                if v_idx != u_idx {
                    nbrs.push(v_idx);
                }
            }
            ControlFlow::Continue(())
        });
        nbrs.sort_unstable();
        nbrs.dedup();
        adj.push(nbrs);
    }

    // Orient edges from lower `(degree, index)` to higher `(degree, index)` (Chiba-Nishizeki):
    // every triangle `{x, y, z}` with `rank(x) < rank(y) < rank(z)` is discovered once via
    // sorted-slice two-pointer intersection of `high_adj[x]` and `high_adj[y]`.
    let degs: Vec<usize> = adj.iter().map(Vec::len).collect();
    let mut high_adj: Vec<Vec<usize>> = Vec::with_capacity(n);
    for (u, nbrs) in adj.into_iter().enumerate() {
        let rank_u = (degs[u], u);
        let mut high = Vec::new();
        for v in nbrs {
            if rank_u < (degs[v], v) {
                high.push(v);
            }
        }
        // `nbrs` was already sorted ascending by vertex index, so `high` remains sorted!
        high_adj.push(high);
    }

    let mut triangles: Vec<i64> = vec![0; n];
    for u in 0..n {
        let u_high = &high_adj[u];
        for &v in u_high {
            let v_high = &high_adj[v];
            let mut i = 0;
            let mut j = 0;
            while i < u_high.len() && j < v_high.len() {
                match u_high[i].cmp(&v_high[j]) {
                    Ordering::Equal => {
                        let w = u_high[i];
                        triangles[u] += 1;
                        triangles[v] += 1;
                        triangles[w] += 1;
                        i += 1;
                        j += 1;
                    }
                    Ordering::Less => i += 1,
                    Ordering::Greater => j += 1,
                }
            }
        }
    }

    let mut out = Vec::with_capacity(n);
    for (nid, tri) in nodes.into_iter().zip(triangles) {
        out.push(vec![
            BindingValue::Node(nid),
            BindingValue::Eval(EvalValue::from(tri)),
        ]);
    }
    Ok(out)
}

/// 5. `algo.degree([label, direction]) -> (node, inDegree, outDegree, totalDegree)`
fn exec_degree<S: GraphStore>(store: &S, args: &[BindingValue]) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("algo.degree", args, 0, 2)?;
    let label = arg_opt_str(args, 0, "algo.degree", "label")?;
    let dir_raw = arg_opt_str(args, 1, "algo.degree", "direction")?;
    let direction = parse_direction(dir_raw, Direction::Both, "algo.degree")?;

    let nodes = collect_sorted_nodes(store, label);
    let mut out = Vec::with_capacity(nodes.len());
    for nid in nodes {
        let in_deg = store.degree(nid, Direction::Incoming) as i64;
        let out_deg = store.degree(nid, Direction::Outgoing) as i64;
        let total_deg = store.degree(nid, direction) as i64;
        out.push(vec![
            BindingValue::Node(nid),
            BindingValue::Eval(EvalValue::from(in_deg)),
            BindingValue::Eval(EvalValue::from(out_deg)),
            BindingValue::Eval(EvalValue::from(total_deg)),
        ]);
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KnnMetric {
    Cosine,
    Euclidean,
}

#[derive(Debug, Clone, Copy)]
struct KnnCandidate {
    score: f64,
    node: NodeId,
    descending: bool,
}

impl PartialEq for KnnCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.score.total_cmp(&other.score) == Ordering::Equal && self.node == other.node
    }
}

impl Eq for KnnCandidate {}

impl PartialOrd for KnnCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KnnCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        if self.descending {
            // Higher score is better; worse (smaller score or larger NodeId) sorts Greater so max-heap pops it.
            other
                .score
                .total_cmp(&self.score)
                .then_with(|| self.node.cmp(&other.node))
        } else {
            // Lower distance is better; worse (larger distance or larger NodeId) sorts Greater so max-heap pops it.
            self.score
                .total_cmp(&other.score)
                .then_with(|| self.node.cmp(&other.node))
        }
    }
}

fn extract_query_vector(val: &BindingValue) -> Result<Vec<f64>> {
    match val {
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::List(items))) => {
            if items.is_empty() {
                return Err(GraphError::TypeError(
                    "algo.knn() parameter `queryVector` must be a non-empty numeric list"
                        .to_owned(),
                ));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    PropertyValue::Int(i) => out.push(*i as f64),
                    PropertyValue::Float(f) => out.push(*f),
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "algo.knn() parameter `queryVector` must contain only numbers, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        BindingValue::Eval(EvalValue::List(items)) => {
            if items.is_empty() {
                return Err(GraphError::TypeError(
                    "algo.knn() parameter `queryVector` must be a non-empty numeric list"
                        .to_owned(),
                ));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    EvalValue::Scalar(PropertyValue::Int(i)) => out.push(*i as f64),
                    EvalValue::Scalar(PropertyValue::Float(f)) => out.push(*f),
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "algo.knn() parameter `queryVector` must contain only numbers, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        other => Err(GraphError::TypeError(format!(
            "algo.knn() parameter `queryVector` expects List of Numbers, got {}",
            other.type_name()
        ))),
    }
}

fn score_node_embedding(
    embedding: &[PropertyValue],
    query: &[f64],
    query_norm: f64,
    metric: KnnMetric,
) -> Option<f64> {
    if embedding.len() != query.len() {
        return None;
    }
    match metric {
        KnnMetric::Cosine => {
            let mut dot = 0.0_f64;
            let mut node_norm_sq = 0.0_f64;
            for (item, &q) in embedding.iter().zip(query.iter()) {
                let v = match item {
                    PropertyValue::Int(i) => *i as f64,
                    PropertyValue::Float(f) => *f,
                    _ => return None,
                };
                dot += v * q;
                node_norm_sq += v * v;
            }
            if node_norm_sq == 0.0 || query_norm == 0.0 {
                Some(0.0_f64)
            } else {
                Some(dot / (node_norm_sq.sqrt() * query_norm))
            }
        }
        KnnMetric::Euclidean => {
            let mut sum_sq = 0.0_f64;
            for (item, &q) in embedding.iter().zip(query.iter()) {
                let v = match item {
                    PropertyValue::Int(i) => *i as f64,
                    PropertyValue::Float(f) => *f,
                    _ => return None,
                };
                let diff = v - q;
                sum_sq += diff * diff;
            }
            Some(sum_sq.sqrt())
        }
    }
}

/// 6. `algo.knn(label, embeddingProp, queryVector, k [, metric]) -> (node, score)`
fn exec_knn<S: GraphStore>(store: &S, args: &[BindingValue]) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("algo.knn", args, 4, 5)?;
    let label = arg_opt_str(args, 0, "algo.knn", "label")?;
    let Some(embedding_prop) = arg_opt_str(args, 1, "algo.knn", "embeddingProp")? else {
        return Err(GraphError::TypeError(
            "algo.knn() parameter `embeddingProp` expects non-null String".to_owned(),
        ));
    };
    let query_vec = extract_query_vector(&args[2])?;
    let k: usize = match &args[3] {
        BindingValue::Eval(EvalValue::Scalar(PropertyValue::Int(i))) => {
            if *i <= 0 {
                return Err(GraphError::Execution(format!(
                    "algo.knn() parameter `k` must be a positive integer, got {i}"
                )));
            }
            *i as usize
        }
        other => {
            return Err(GraphError::TypeError(format!(
                "algo.knn() parameter `k` expects positive Integer, got {}",
                other.type_name()
            )));
        }
    };
    let metric = match arg_opt_str(args, 4, "algo.knn", "metric")? {
        None => KnnMetric::Cosine,
        Some(m) if m.eq_ignore_ascii_case("cosine") => KnnMetric::Cosine,
        Some(m) if m.eq_ignore_ascii_case("euclidean") => KnnMetric::Euclidean,
        Some(other) => {
            return Err(GraphError::Execution(format!(
                "algo.knn() unknown metric `{other}` (expected 'cosine' or 'euclidean')"
            )));
        }
    };

    let descending = metric == KnnMetric::Cosine;
    let query_norm = if descending {
        query_vec.iter().map(|&x| x * x).sum::<f64>().sqrt()
    } else {
        0.0
    };

    let mut heap: BinaryHeap<KnnCandidate> = BinaryHeap::with_capacity(k.min(1024));
    let mut visit = |nid: NodeId| {
        if let Some(node) = store.get_node(nid) {
            if let Some(PropertyValue::List(embedding)) = node.property(embedding_prop) {
                if let Some(score) = score_node_embedding(embedding, &query_vec, query_norm, metric)
                {
                    if !score.is_nan() {
                        let cand = KnnCandidate {
                            score,
                            node: nid,
                            descending,
                        };
                        if heap.len() < k {
                            heap.push(cand);
                        } else if let Some(&worst) = heap.peek() {
                            if cand < worst {
                                heap.pop();
                                heap.push(cand);
                            }
                        }
                    }
                }
            }
        }
        ControlFlow::Continue(())
    };

    match label {
        Some(l) => store.for_each_node_with_label(l, &mut visit),
        None => store.for_each_node_id(&mut visit),
    }

    let winners = heap.into_sorted_vec();
    let mut out = Vec::with_capacity(winners.len());
    for cand in winners {
        out.push(vec![
            BindingValue::Node(cand.node),
            BindingValue::Eval(EvalValue::from(cand.score)),
        ]);
    }
    Ok(out)
}

/// 7. `db.stats() -> (nodes, edges, labels, relationshipTypes, indexes, rangeIndexes, constraints)`
fn exec_db_stats<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("db.stats", args, 0, 0)?;
    let row = vec![
        BindingValue::Eval(EvalValue::from(store.node_count() as i64)),
        BindingValue::Eval(EvalValue::from(store.edge_count() as i64)),
        BindingValue::Eval(EvalValue::from(store.list_labels().len() as i64)),
        BindingValue::Eval(EvalValue::from(store.list_rel_types().len() as i64)),
        BindingValue::Eval(EvalValue::from(store.list_property_indexes().len() as i64)),
        BindingValue::Eval(EvalValue::from(store.list_range_indexes().len() as i64)),
        BindingValue::Eval(EvalValue::from(store.list_unique_constraints().len() as i64)),
    ];
    Ok(vec![row])
}

/// 7. `db.labels() -> (label, count)`
fn exec_db_labels<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("db.labels", args, 0, 0)?;
    Ok(store
        .list_labels()
        .into_iter()
        .map(|(label, count)| {
            vec![
                BindingValue::Eval(EvalValue::from(label)),
                BindingValue::Eval(EvalValue::from(count as i64)),
            ]
        })
        .collect())
}

/// 8. `db.relationshipTypes() -> (relationshipType, count)`
fn exec_db_rel_types<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("db.relationshipTypes", args, 0, 0)?;
    Ok(store
        .list_rel_types()
        .into_iter()
        .map(|(rt, count)| {
            vec![
                BindingValue::Eval(EvalValue::from(rt)),
                BindingValue::Eval(EvalValue::from(count as i64)),
            ]
        })
        .collect())
}

/// 9. `db.indexes() -> (label, property, type)`
fn exec_db_indexes<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("db.indexes", args, 0, 0)?;
    let mut entries: BTreeSet<(String, String, &'static str)> = BTreeSet::new();
    for (label, prop) in store.list_property_indexes() {
        entries.insert((label, prop, "EXACT"));
    }
    for (label, prop) in store.list_range_indexes() {
        entries.insert((label, prop, "RANGE"));
    }
    Ok(entries
        .into_iter()
        .map(|(label, prop, kind)| {
            vec![
                BindingValue::Eval(EvalValue::from(label)),
                BindingValue::Eval(EvalValue::from(prop)),
                BindingValue::Eval(EvalValue::from(kind)),
            ]
        })
        .collect())
}

/// 10. `db.constraints() -> (label, property, type)`
fn exec_db_constraints<S: GraphStore>(
    store: &S,
    args: &[BindingValue],
) -> Result<Vec<Vec<BindingValue>>> {
    check_arity("db.constraints", args, 0, 0)?;
    Ok(store
        .list_unique_constraints()
        .into_iter()
        .map(|(label, prop)| {
            vec![
                BindingValue::Eval(EvalValue::from(label)),
                BindingValue::Eval(EvalValue::from(prop)),
                BindingValue::Eval(EvalValue::from("UNIQUE")),
            ]
        })
        .collect())
}
