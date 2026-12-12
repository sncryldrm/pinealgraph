//! Built-in APOC utility functions and graph-manipulation procedures bundled via [`ApocPlugin`].

use crate::eval::{eval_to_property_value, DistinctKey};
use crate::frontend::PreparedQuery;
use crate::plan::PhysicalPlan;
use crate::registry::{
    ArgRef, CypherFunction, CypherProcedure, FunctionContext, GraphPlugin, ProcedureContext,
    ProcedureMode, ProcedureOutput, ProcedureRegistry, ProcedureValue,
};
use crate::result::{EvalValue, ExecutionStats, QueryParams};
use graph_core::{GraphError, GraphStore, NodeId, PropertyMap, PropertyValue, Result};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::time::Instant;

/// Built-in plugin providing APOC-compatible functions and graph mutation/batch procedures.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApocPlugin;

impl GraphPlugin for ApocPlugin {
    fn name(&self) -> &str {
        "apoc"
    }

    fn register(&self, registry: &mut ProcedureRegistry) -> Result<()> {
        // Functions (Phase 13)
        registry
            .register_function(ApocFromJsonList)?
            .register_function(ApocToJson)?
            .register_function(ApocCollToSet)?
            .register_function(ApocCollSort)?
            .register_function(ApocTextJoin)?
            .register_function(ApocTextSplit)?
            .register_function(ApocBitwiseOp)?;

        // Write procedures (Phase 13)
        registry
            .register_procedure(ApocLabelProc {
                name: "apoc.create.addLabels",
                op: LabelOp::Add,
            })?
            .register_procedure(ApocLabelProc {
                name: "apoc.create.removeLabels",
                op: LabelOp::Remove,
            })?
            .register_procedure(ApocLabelProc {
                name: "apoc.create.setLabels",
                op: LabelOp::Set,
            })?
            .register_procedure(ApocCreateRelationship)?
            // Batch, dynamic Cypher & export procedures (Phase 14)
            .register_procedure(ApocPeriodicIterate)?
            .register_procedure(ApocCypherRun)?
            .register_procedure(ApocExportGraphmlAll)?;

        Ok(())
    }
}

fn check_args_len(name: &str, args: &[ArgRef<'_>], min: usize, max: usize) -> Result<()> {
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

fn arg_to_eval_list(
    store: &dyn GraphStore,
    arg: ArgRef<'_>,
    fn_name: &str,
) -> Result<Option<Vec<EvalValue>>> {
    if arg.is_null() {
        return Ok(None);
    }
    match arg {
        ArgRef::Prop(PropertyValue::List(items)) => {
            Ok(Some(items.iter().cloned().map(EvalValue::Scalar).collect()))
        }
        ArgRef::Eval(EvalValue::Scalar(PropertyValue::List(items))) => {
            Ok(Some(items.iter().cloned().map(EvalValue::Scalar).collect()))
        }
        ArgRef::Eval(EvalValue::List(items)) => Ok(Some(items.clone())),
        ArgRef::EdgeList(eids) => {
            let mut out = Vec::with_capacity(eids.len());
            for &eid in eids {
                let edge = store
                    .get_edge(eid)
                    .cloned()
                    .ok_or(GraphError::EdgeNotFound(eid))?;
                out.push(EvalValue::Edge(edge));
            }
            Ok(Some(out))
        }
        other => Err(GraphError::TypeError(format!(
            "{fn_name}() expects a List, got {}",
            other.type_name()
        ))),
    }
}

fn json_to_eval(value: serde_json::Value) -> EvalValue {
    match value {
        serde_json::Value::Null => EvalValue::null(),
        serde_json::Value::Bool(b) => EvalValue::from(b),
        serde_json::Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                EvalValue::from(i)
            } else if let Some(f) = num.as_f64() {
                EvalValue::from(f)
            } else {
                EvalValue::null()
            }
        }
        serde_json::Value::String(s) => EvalValue::from(s),
        serde_json::Value::Array(arr) => {
            EvalValue::from_list(arr.into_iter().map(json_to_eval).collect())
        }
        serde_json::Value::Object(obj) => {
            let mut map = BTreeMap::new();
            for (k, v) in obj {
                map.insert(k, json_to_eval(v));
            }
            EvalValue::Map(map)
        }
    }
}

fn prop_to_json(prop: &PropertyValue) -> serde_json::Value {
    match prop {
        PropertyValue::Null => serde_json::Value::Null,
        PropertyValue::Bool(b) => serde_json::Value::Bool(*b),
        PropertyValue::Int(i) => serde_json::Value::Number((*i).into()),
        PropertyValue::Float(f) => serde_json::Number::from_f64(*f)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        PropertyValue::String(s) => serde_json::Value::String(s.clone()),
        PropertyValue::List(items) => {
            serde_json::Value::Array(items.iter().map(prop_to_json).collect())
        }
    }
}

fn props_map_to_json(props: &PropertyMap) -> serde_json::Map<String, serde_json::Value> {
    let mut obj = serde_json::Map::with_capacity(props.len());
    for (k, v) in props {
        obj.insert(k.clone(), prop_to_json(v));
    }
    obj
}

fn eval_to_json(val: &EvalValue) -> serde_json::Value {
    match val {
        EvalValue::Scalar(p) => prop_to_json(p),
        EvalValue::Node(n) => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "id".to_owned(),
                serde_json::Value::Number((n.id.as_u64() as i64).into()),
            );
            obj.insert(
                "labels".to_owned(),
                serde_json::Value::Array(
                    n.labels
                        .iter()
                        .map(|l| serde_json::Value::String(l.clone()))
                        .collect(),
                ),
            );
            obj.insert(
                "properties".to_owned(),
                serde_json::Value::Object(props_map_to_json(&n.properties)),
            );
            serde_json::Value::Object(obj)
        }
        EvalValue::Edge(e) => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "id".to_owned(),
                serde_json::Value::Number((e.id.as_u64() as i64).into()),
            );
            obj.insert(
                "type".to_owned(),
                serde_json::Value::String(e.rel_type.clone()),
            );
            obj.insert(
                "start".to_owned(),
                serde_json::Value::Number((e.src.as_u64() as i64).into()),
            );
            obj.insert(
                "end".to_owned(),
                serde_json::Value::Number((e.dst.as_u64() as i64).into()),
            );
            obj.insert(
                "properties".to_owned(),
                serde_json::Value::Object(props_map_to_json(&e.properties)),
            );
            serde_json::Value::Object(obj)
        }
        EvalValue::Path { nodes, edges } => {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "nodes".to_owned(),
                serde_json::Value::Array(
                    nodes
                        .iter()
                        .map(|n| serde_json::Value::Number((n.as_u64() as i64).into()))
                        .collect(),
                ),
            );
            obj.insert(
                "edges".to_owned(),
                serde_json::Value::Array(
                    edges
                        .iter()
                        .map(|e| serde_json::Value::Number((e.as_u64() as i64).into()))
                        .collect(),
                ),
            );
            serde_json::Value::Object(obj)
        }
        EvalValue::Map(m) => {
            let mut obj = serde_json::Map::with_capacity(m.len());
            for (k, v) in m {
                obj.insert(k.clone(), eval_to_json(v));
            }
            serde_json::Value::Object(obj)
        }
        EvalValue::List(items) => {
            serde_json::Value::Array(items.iter().map(eval_to_json).collect())
        }
    }
}

struct ApocFromJsonList;
impl CypherFunction for ApocFromJsonList {
    fn name(&self) -> &str {
        "apoc.convert.fromJsonList"
    }

    fn call(&self, _ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        check_args_len("apoc.convert.fromJsonList", args, 1, 1)?;
        if args[0].is_null() {
            return Ok(EvalValue::null());
        }
        let s = args[0].as_str().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.convert.fromJsonList() expects String, got {}",
                args[0].type_name()
            ))
        })?;
        let parsed: serde_json::Value = serde_json::from_str(s).map_err(|err| {
            GraphError::Execution(format!("apoc.convert.fromJsonList() invalid JSON: {err}"))
        })?;
        let serde_json::Value::Array(items) = parsed else {
            return Err(GraphError::TypeError(
                "apoc.convert.fromJsonList() JSON root must be an array".to_owned(),
            ));
        };
        Ok(EvalValue::from_list(
            items.into_iter().map(json_to_eval).collect(),
        ))
    }
}

struct ApocToJson;
impl CypherFunction for ApocToJson {
    fn name(&self) -> &str {
        "apoc.convert.toJson"
    }

    fn call(&self, ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        check_args_len("apoc.convert.toJson", args, 1, 1)?;
        let val = args[0].to_eval(ctx.store())?;
        let json = eval_to_json(&val);
        let s = serde_json::to_string(&json).map_err(|err| {
            GraphError::Execution(format!("apoc.convert.toJson() serialization failed: {err}"))
        })?;
        Ok(EvalValue::from(s))
    }
}

struct ApocCollToSet;
impl CypherFunction for ApocCollToSet {
    fn name(&self) -> &str {
        "apoc.coll.toSet"
    }

    fn call(&self, ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        check_args_len("apoc.coll.toSet", args, 1, 1)?;
        let Some(items) = arg_to_eval_list(ctx.store(), args[0], "apoc.coll.toSet")? else {
            return Ok(EvalValue::null());
        };
        let mut seen: HashSet<DistinctKey> = HashSet::with_capacity(items.len());
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let key = DistinctKey::from_eval(&item);
            if seen.insert(key) {
                out.push(item);
            }
        }
        Ok(EvalValue::from_list(out))
    }
}

struct ApocCollSort;
impl CypherFunction for ApocCollSort {
    fn name(&self) -> &str {
        "apoc.coll.sort"
    }

    fn call(&self, ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        check_args_len("apoc.coll.sort", args, 1, 1)?;
        let Some(mut items) = arg_to_eval_list(ctx.store(), args[0], "apoc.coll.sort")? else {
            return Ok(EvalValue::null());
        };
        items.sort_by(EvalValue::cmp_order_by);
        Ok(EvalValue::from_list(items))
    }
}

struct ApocTextJoin;
impl CypherFunction for ApocTextJoin {
    fn name(&self) -> &str {
        "apoc.text.join"
    }

    fn call(&self, ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        check_args_len("apoc.text.join", args, 2, 2)?;
        if args[0].is_null() || args[1].is_null() {
            return Ok(EvalValue::null());
        }
        let Some(items) = arg_to_eval_list(ctx.store(), args[0], "apoc.text.join")? else {
            return Ok(EvalValue::null());
        };
        let delim = args[1].as_str().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.text.join() delimiter must be String, got {}",
                args[1].type_name()
            ))
        })?;
        let mut parts: Vec<String> = Vec::with_capacity(items.len());
        for item in items {
            match item {
                EvalValue::Scalar(PropertyValue::Null) => {}
                EvalValue::Scalar(PropertyValue::String(s)) => parts.push(s),
                EvalValue::Scalar(PropertyValue::Int(i)) => parts.push(i.to_string()),
                EvalValue::Scalar(PropertyValue::Float(f)) => parts.push(f.to_string()),
                EvalValue::Scalar(PropertyValue::Bool(b)) => parts.push(b.to_string()),
                other => {
                    return Err(GraphError::TypeError(format!(
                        "apoc.text.join() list elements must be scalar strings/numbers, got {}",
                        other.type_name()
                    )));
                }
            }
        }
        Ok(EvalValue::from(parts.join(delim)))
    }
}

struct ApocTextSplit;
impl CypherFunction for ApocTextSplit {
    fn name(&self) -> &str {
        "apoc.text.split"
    }

    fn call(&self, ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        check_args_len("apoc.text.split", args, 2, 3)?;
        if args[0].is_null() || args[1].is_null() {
            return Ok(EvalValue::null());
        }
        let text = args[0].as_str().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.text.split() text must be String, got {}",
                args[0].type_name()
            ))
        })?;
        let pattern = args[1].as_str().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.text.split() regex must be String, got {}",
                args[1].type_name()
            ))
        })?;
        let limit = match args.get(2) {
            None => None,
            Some(arg) if arg.is_null() => None,
            Some(arg) => {
                let n = arg.as_i64().ok_or_else(|| {
                    GraphError::TypeError(format!(
                        "apoc.text.split() limit must be Integer, got {}",
                        arg.type_name()
                    ))
                })?;
                if n > 0 {
                    Some(n as usize)
                } else {
                    None
                }
            }
        };
        let re = ctx.compile_regex(pattern)?;
        let parts: Vec<PropertyValue> = match limit {
            Some(n) => re
                .splitn(text, n)
                .map(|s| PropertyValue::String(s.to_owned()))
                .collect(),
            None => re
                .split(text)
                .map(|s| PropertyValue::String(s.to_owned()))
                .collect(),
        };
        Ok(EvalValue::Scalar(PropertyValue::List(parts)))
    }
}

struct ApocBitwiseOp;
impl CypherFunction for ApocBitwiseOp {
    fn name(&self) -> &str {
        "apoc.bitwise.op"
    }

    fn call(&self, _ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]) -> Result<EvalValue> {
        check_args_len("apoc.bitwise.op", args, 2, 3)?;
        if args[0].is_null() || args[1].is_null() {
            return Ok(EvalValue::null());
        }
        let a = args[0].as_i64().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.bitwise.op() first operand must be Integer, got {}",
                args[0].type_name()
            ))
        })?;
        let op = args[1]
            .as_str()
            .ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.bitwise.op() operator must be String, got {}",
                    args[1].type_name()
                ))
            })?
            .trim()
            .to_ascii_lowercase();
        if op == "~" || op == "not" {
            return Ok(EvalValue::from(!a));
        }
        if args.len() < 3 || args[2].is_null() {
            return Ok(EvalValue::null());
        }
        let b = args[2].as_i64().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.bitwise.op() second operand must be Integer, got {}",
                args[2].type_name()
            ))
        })?;
        let res = match op.as_str() {
            "&" | "and" => a & b,
            "|" | "or" => a | b,
            "^" | "xor" => a ^ b,
            "<<" | "left shift" => a.wrapping_shl(b as u32),
            ">>" | "right shift" => a.wrapping_shr(b as u32),
            ">>>" | "right shift unsigned" => ((a as u64).wrapping_shr(b as u32)) as i64,
            other => {
                return Err(GraphError::InvalidArgument(format!(
                    "unsupported apoc.bitwise.op() operator `{other}`"
                )));
            }
        };
        Ok(EvalValue::from(res))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabelOp {
    Add,
    Remove,
    Set,
}

struct ApocLabelProc {
    name: &'static str,
    op: LabelOp,
}

const NODE_COL: &[&str] = &["node"];
const REL_COL: &[&str] = &["rel"];

fn extract_node_ids(arg: ArgRef<'_>, proc_name: &str) -> Result<Vec<NodeId>> {
    if arg.is_null() {
        return Ok(Vec::new());
    }
    if let Some(id) = arg.as_node_id() {
        return Ok(vec![id]);
    }
    match arg {
        ArgRef::Eval(EvalValue::List(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if item.is_null() {
                    continue;
                }
                let node = item.as_node().ok_or_else(|| {
                    GraphError::TypeError(format!(
                        "{proc_name}() list elements must be Node, got {}",
                        item.type_name()
                    ))
                })?;
                out.push(node.id);
            }
            Ok(out)
        }
        ArgRef::Prop(PropertyValue::List(items))
        | ArgRef::Eval(EvalValue::Scalar(PropertyValue::List(items))) => {
            if items.iter().all(PropertyValue::is_null) {
                return Ok(Vec::new());
            }
            Err(GraphError::TypeError(format!(
                "{proc_name}() expects Node or List<Node>"
            )))
        }
        other => Err(GraphError::TypeError(format!(
            "{proc_name}() expects Node or List<Node>, got {}",
            other.type_name()
        ))),
    }
}

fn extract_string_list(arg: ArgRef<'_>, proc_name: &str) -> Result<Vec<String>> {
    if arg.is_null() {
        return Ok(Vec::new());
    }
    match arg {
        ArgRef::Prop(PropertyValue::List(items))
        | ArgRef::Eval(EvalValue::Scalar(PropertyValue::List(items))) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    PropertyValue::Null => {}
                    PropertyValue::String(s) => out.push(s.clone()),
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "{proc_name}() labels must be Strings, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        ArgRef::Eval(EvalValue::List(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    EvalValue::Scalar(PropertyValue::Null) => {}
                    EvalValue::Scalar(PropertyValue::String(s)) => out.push(s.clone()),
                    other => {
                        return Err(GraphError::TypeError(format!(
                            "{proc_name}() labels must be Strings, got {}",
                            other.type_name()
                        )));
                    }
                }
            }
            Ok(out)
        }
        other => Err(GraphError::TypeError(format!(
            "{proc_name}() expects List<String> for labels, got {}",
            other.type_name()
        ))),
    }
}

impl CypherProcedure for ApocLabelProc {
    fn name(&self) -> &str {
        self.name
    }

    fn mode(&self) -> ProcedureMode {
        ProcedureMode::Write
    }

    fn output(&self) -> ProcedureOutput {
        ProcedureOutput::Columns(NODE_COL)
    }

    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>> {
        check_args_len(self.name, args, 2, 2)?;
        let node_ids = extract_node_ids(args[0], self.name)?;
        let target_labels = extract_string_list(args[1], self.name)?;
        let mut out = Vec::with_capacity(node_ids.len());

        for id in node_ids {
            let existing = ctx
                .store()
                .get_node(id)
                .ok_or(GraphError::NodeNotFound(id))?
                .labels
                .clone();

            match self.op {
                LabelOp::Add => {
                    for lbl in &target_labels {
                        if let Some(node) = ctx.store().get_node(id) {
                            if !node.labels.contains(lbl) {
                                ctx.store_mut().add_node_label(id, lbl.clone())?;
                                ctx.stats_mut().labels_added += 1;
                            }
                        }
                    }
                }
                LabelOp::Remove => {
                    for lbl in &target_labels {
                        if let Some(node) = ctx.store().get_node(id) {
                            if node.labels.contains(lbl) {
                                ctx.store_mut().remove_node_label(id, lbl)?;
                            }
                        }
                    }
                }
                LabelOp::Set => {
                    for old in &existing {
                        if !target_labels.contains(old) {
                            ctx.store_mut().remove_node_label(id, old)?;
                        }
                    }
                    for lbl in &target_labels {
                        if let Some(node) = ctx.store().get_node(id) {
                            if !node.labels.contains(lbl) {
                                ctx.store_mut().add_node_label(id, lbl.clone())?;
                                ctx.stats_mut().labels_added += 1;
                            }
                        }
                    }
                }
            }

            out.push(vec![ProcedureValue::Node(id)]);
        }

        Ok(out)
    }
}

struct ApocCreateRelationship;
impl CypherProcedure for ApocCreateRelationship {
    fn name(&self) -> &str {
        "apoc.create.relationship"
    }

    fn mode(&self) -> ProcedureMode {
        ProcedureMode::Write
    }

    fn output(&self) -> ProcedureOutput {
        ProcedureOutput::Columns(REL_COL)
    }

    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>> {
        check_args_len("apoc.create.relationship", args, 4, 4)?;
        let from_id = args[0].as_node_id().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.create.relationship() start node must be Node, got {}",
                args[0].type_name()
            ))
        })?;
        let rel_type = args[1]
            .as_str()
            .ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.create.relationship() relType must be String, got {}",
                    args[1].type_name()
                ))
            })?
            .to_owned();
        let to_id = args[3].as_node_id().ok_or_else(|| {
            GraphError::TypeError(format!(
                "apoc.create.relationship() end node must be Node, got {}",
                args[3].type_name()
            ))
        })?;

        let mut props = PropertyMap::new();
        if !args[2].is_null() {
            let map = args[2].as_map().ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.create.relationship() props must be Map or null, got {}",
                    args[2].type_name()
                ))
            })?;
            for (k, v) in map {
                let pv = eval_to_property_value(v.clone())?;
                if !pv.is_null() {
                    props.insert(k.clone(), pv);
                }
            }
        }
        let prop_count = props.len();
        let eid = ctx
            .store_mut()
            .create_edge(from_id, to_id, rel_type, props)?;
        ctx.stats_mut().edges_created += 1;
        ctx.stats_mut().properties_set += prop_count;
        Ok(vec![vec![ProcedureValue::Edge(eid)]])
    }
}

const PERIODIC_ITERATE_COLS: &[&str] = &[
    "batches",
    "total",
    "timeTaken",
    "committedOperations",
    "failedOperations",
    "failedBatches",
    "retries",
    "errorMessages",
    "batch",
    "operations",
    "wasTerminated",
    "failedParams",
    "updateStatistics",
];

const CYPHER_RUN_COLS: &[&str] = &["value"];

const EXPORT_GRAPHML_COLS: &[&str] = &[
    "file",
    "source",
    "format",
    "nodes",
    "relationships",
    "properties",
    "time",
    "rows",
    "batchSize",
    "batches",
    "done",
    "data",
];

fn map_to_query_params(map: &BTreeMap<String, EvalValue>) -> QueryParams {
    let mut qp = QueryParams::new();
    for (k, v) in map {
        qp.insert(k.clone(), v.clone());
    }
    qp
}

fn add_exec_stats(dst: &mut ExecutionStats, src: &ExecutionStats) {
    dst.nodes_created += src.nodes_created;
    dst.edges_created += src.edges_created;
    dst.properties_set += src.properties_set;
    dst.labels_added += src.labels_added;
    dst.nodes_deleted += src.nodes_deleted;
    dst.edges_deleted += src.edges_deleted;
}

fn config_bool(map: &BTreeMap<String, EvalValue>, key: &str, default: bool) -> Result<bool> {
    match map.get(key) {
        None | Some(EvalValue::Scalar(PropertyValue::Null)) => Ok(default),
        Some(v) => v.as_bool().ok_or_else(|| {
            GraphError::TypeError(format!(
                "config.{key} must be Boolean, got {}",
                v.type_name()
            ))
        }),
    }
}

fn config_i64(map: &BTreeMap<String, EvalValue>, key: &str, default: i64) -> Result<i64> {
    match map.get(key) {
        None | Some(EvalValue::Scalar(PropertyValue::Null)) => Ok(default),
        Some(EvalValue::Scalar(PropertyValue::Int(i))) => Ok(*i),
        Some(other) => Err(GraphError::TypeError(format!(
            "config.{key} must be Integer, got {}",
            other.type_name()
        ))),
    }
}

struct CachedActionTemplate {
    prepared: PreparedQuery,
    cached: Option<(u64, Option<PhysicalPlan>)>,
}

impl CachedActionTemplate {
    fn execute_batch(
        &mut self,
        ctx: &mut ProcedureContext<'_>,
        params: &QueryParams,
    ) -> Result<ExecutionStats> {
        let schema_ver = ctx.store().schema_version();
        let needs_plan = match &self.cached {
            Some((v, _)) => *v != schema_ver,
            None => true,
        };
        if needs_plan {
            let plan = ctx.plan_template(&self.prepared)?;
            self.cached = Some((schema_ver, plan));
        }
        let res = match &self.cached {
            Some((_, Some(plan))) => ctx.execute_prepared_plan(plan, params)?,
            _ => ctx.execute_prepared(&self.prepared, params)?,
        };
        Ok(res.stats)
    }
}

fn run_periodic_batch(
    ctx: &mut ProcedureContext<'_>,
    template: &mut CachedActionTemplate,
    iter_cols: &[String],
    chunk: &[Vec<EvalValue>],
    base_params: &QueryParams,
    iterate_list: bool,
) -> Result<ExecutionStats> {
    let mut batch_stats = ExecutionStats::default();
    if iterate_list {
        let mut batch_items = Vec::with_capacity(chunk.len());
        for row in chunk {
            let mut row_map = BTreeMap::new();
            for (col, val) in iter_cols.iter().zip(row) {
                row_map.insert(col.clone(), val.clone());
            }
            batch_items.push(EvalValue::Map(row_map));
        }
        let mut params = base_params.clone();
        params.insert("_batch", EvalValue::List(batch_items));
        let st = template.execute_batch(ctx, &params)?;
        add_exec_stats(&mut batch_stats, &st);
    } else {
        for row in chunk {
            let mut params = base_params.clone();
            for (col, val) in iter_cols.iter().zip(row) {
                params.insert(col.clone(), val.clone());
            }
            let st = template.execute_batch(ctx, &params)?;
            add_exec_stats(&mut batch_stats, &st);
        }
    }
    Ok(batch_stats)
}

fn stats_to_eval_map(stats: &ExecutionStats) -> EvalValue {
    let mut m = BTreeMap::new();
    m.insert(
        "nodesCreated".to_owned(),
        EvalValue::from(stats.nodes_created as i64),
    );
    m.insert(
        "nodesDeleted".to_owned(),
        EvalValue::from(stats.nodes_deleted as i64),
    );
    m.insert(
        "relationshipsCreated".to_owned(),
        EvalValue::from(stats.edges_created as i64),
    );
    m.insert(
        "relationshipsDeleted".to_owned(),
        EvalValue::from(stats.edges_deleted as i64),
    );
    m.insert(
        "propertiesSet".to_owned(),
        EvalValue::from(stats.properties_set as i64),
    );
    m.insert(
        "labelsAdded".to_owned(),
        EvalValue::from(stats.labels_added as i64),
    );
    EvalValue::Map(m)
}

fn summary_counts_map(
    total: i64,
    committed: i64,
    failed: i64,
    errors: &BTreeMap<String, EvalValue>,
) -> EvalValue {
    let mut m = BTreeMap::new();
    m.insert("total".to_owned(), EvalValue::from(total));
    m.insert("committed".to_owned(), EvalValue::from(committed));
    m.insert("failed".to_owned(), EvalValue::from(failed));
    m.insert("errors".to_owned(), EvalValue::Map(errors.clone()));
    EvalValue::Map(m)
}

struct ApocPeriodicIterate;
impl CypherProcedure for ApocPeriodicIterate {
    fn name(&self) -> &str {
        "apoc.periodic.iterate"
    }

    fn mode(&self) -> ProcedureMode {
        ProcedureMode::Write
    }

    fn output(&self) -> ProcedureOutput {
        ProcedureOutput::Columns(PERIODIC_ITERATE_COLS)
    }

    fn manages_own_transactions(&self) -> bool {
        true
    }

    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>> {
        check_args_len("apoc.periodic.iterate", args, 2, 3)?;
        if ctx.store().in_transaction() {
            return Err(GraphError::TransactionError(
                "apoc.periodic.iterate() cannot run inside an already active transaction"
                    .to_owned(),
            ));
        }

        let iter_cypher = args[0]
            .as_str()
            .ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.periodic.iterate() cypherIterate must be String, got {}",
                    args[0].type_name()
                ))
            })?
            .to_owned();
        let action_cypher = args[1]
            .as_str()
            .ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.periodic.iterate() cypherAction must be String, got {}",
                    args[1].type_name()
                ))
            })?
            .to_owned();

        let empty_cfg = BTreeMap::new();
        let cfg = match args.get(2) {
            None => &empty_cfg,
            Some(arg) if arg.is_null() => &empty_cfg,
            Some(arg) => arg.as_map().ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.periodic.iterate() config must be Map, got {}",
                    arg.type_name()
                ))
            })?,
        };

        let batch_size_i64 = config_i64(cfg, "batchSize", 10_000)?;
        if batch_size_i64 < 1 {
            return Err(GraphError::InvalidArgument(
                "apoc.periodic.iterate() batchSize must be >= 1".to_owned(),
            ));
        }
        let batch_size = batch_size_i64 as usize;
        let _parallel = config_bool(cfg, "parallel", false)?;
        let retries_i64 = config_i64(cfg, "retries", 0)?;
        if retries_i64 < 0 {
            return Err(GraphError::InvalidArgument(
                "apoc.periodic.iterate() retries must be >= 0".to_owned(),
            ));
        }
        let max_retries = retries_i64 as usize;
        let iterate_list = config_bool(cfg, "iterateList", false)?;

        let base_params = match cfg.get("params") {
            None | Some(EvalValue::Scalar(PropertyValue::Null)) => QueryParams::new(),
            Some(EvalValue::Map(m)) => map_to_query_params(m),
            Some(other) => {
                return Err(GraphError::TypeError(format!(
                    "apoc.periodic.iterate() config.params must be Map, got {}",
                    other.type_name()
                )));
            }
        };

        let start = Instant::now();
        let initial_outer_stats = ctx.stats_mut().clone();

        let iter_res = ctx.execute_cypher(&iter_cypher, &base_params)?;
        let mut committed_stats = iter_res.stats;
        let iter_cols = iter_res.columns;
        let iter_rows = iter_res.rows;
        let total = iter_rows.len() as i64;

        let mut template = CachedActionTemplate {
            prepared: ctx.prepare(&action_cypher)?,
            cached: None,
        };

        let mut total_batches: i64 = 0;
        let mut committed_ops: i64 = 0;
        let mut failed_ops: i64 = 0;
        let mut failed_batches: i64 = 0;
        let mut total_retries: i64 = 0;
        let mut error_messages: BTreeMap<String, EvalValue> = BTreeMap::new();
        let mut failed_params: BTreeMap<String, EvalValue> = BTreeMap::new();

        for (batch_idx, chunk) in iter_rows.chunks(batch_size).enumerate() {
            total_batches += 1;
            let mut last_err: Option<String> = None;
            let mut batch_succeeded = false;

            for attempt in 0..=max_retries {
                if attempt > 0 {
                    total_retries += 1;
                }
                ctx.store_mut().begin_transaction()?;
                match run_periodic_batch(
                    ctx,
                    &mut template,
                    &iter_cols,
                    chunk,
                    &base_params,
                    iterate_list,
                ) {
                    Ok(st) => {
                        ctx.store_mut().commit_transaction()?;
                        add_exec_stats(&mut committed_stats, &st);
                        committed_ops += chunk.len() as i64;
                        batch_succeeded = true;
                        break;
                    }
                    Err(err) => {
                        if ctx.store().in_transaction() {
                            let _ = ctx.store_mut().rollback_transaction();
                        }
                        last_err = Some(err.to_string());
                    }
                }
            }

            if !batch_succeeded {
                failed_batches += 1;
                failed_ops += chunk.len() as i64;
                let err_str = last_err.unwrap_or_else(|| "unknown batch error".to_owned());
                let next_cnt = match error_messages.get(&err_str) {
                    Some(EvalValue::Scalar(PropertyValue::Int(n))) => n + 1,
                    _ => 1,
                };
                error_messages.insert(err_str, EvalValue::from(next_cnt));
                if let Some(first_row) = chunk.first() {
                    let mut sample = BTreeMap::new();
                    for (col, val) in iter_cols.iter().zip(first_row) {
                        sample.insert(col.clone(), val.clone());
                    }
                    failed_params.insert(format!("batch_{batch_idx}"), EvalValue::Map(sample));
                }
            }
        }

        // Restore committed-only telemetry on enclosing QueryResult::stats (never leak rolled-back batches).
        let mut final_outer_stats = initial_outer_stats;
        add_exec_stats(&mut final_outer_stats, &committed_stats);
        *ctx.stats_mut() = final_outer_stats;

        let time_taken = start.elapsed().as_secs() as i64;
        let committed_batches = total_batches - failed_batches;
        let batch_summary = summary_counts_map(
            total_batches,
            committed_batches,
            failed_batches,
            &error_messages,
        );
        let ops_summary = summary_counts_map(total, committed_ops, failed_ops, &error_messages);
        let update_stats_map = stats_to_eval_map(&committed_stats);

        Ok(vec![vec![
            ProcedureValue::from(total_batches),
            ProcedureValue::from(total),
            ProcedureValue::from(time_taken),
            ProcedureValue::from(committed_ops),
            ProcedureValue::from(failed_ops),
            ProcedureValue::from(failed_batches),
            ProcedureValue::from(total_retries),
            ProcedureValue::Eval(EvalValue::Map(error_messages)),
            ProcedureValue::Eval(batch_summary),
            ProcedureValue::Eval(ops_summary),
            ProcedureValue::from(false),
            ProcedureValue::Eval(EvalValue::Map(failed_params)),
            ProcedureValue::Eval(update_stats_map),
        ]])
    }
}

struct ApocCypherRun;
impl CypherProcedure for ApocCypherRun {
    fn name(&self) -> &str {
        "apoc.cypher.run"
    }

    fn mode(&self) -> ProcedureMode {
        ProcedureMode::Read
    }

    fn output(&self) -> ProcedureOutput {
        ProcedureOutput::Columns(CYPHER_RUN_COLS)
    }

    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>> {
        check_args_len("apoc.cypher.run", args, 1, 2)?;
        let fragment = args[0]
            .as_str()
            .ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.cypher.run() fragment must be String, got {}",
                    args[0].type_name()
                ))
            })?
            .to_owned();
        let params = match args.get(1) {
            None => QueryParams::new(),
            Some(arg) if arg.is_null() => QueryParams::new(),
            Some(arg) => {
                let m = arg.as_map().ok_or_else(|| {
                    GraphError::TypeError(format!(
                        "apoc.cypher.run() params must be Map or null, got {}",
                        arg.type_name()
                    ))
                })?;
                map_to_query_params(m)
            }
        };

        let res = ctx.execute_cypher_readonly(&fragment, &params)?;
        let mut out = Vec::with_capacity(res.rows.len());
        for row in res.rows {
            let mut row_map = BTreeMap::new();
            for (col, val) in res.columns.iter().zip(row) {
                row_map.insert(col.clone(), val);
            }
            out.push(vec![ProcedureValue::Eval(EvalValue::Map(row_map))]);
        }
        Ok(out)
    }
}

fn xml_escape_into(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
}

fn graphml_attr_type(val: &PropertyValue) -> &'static str {
    match val {
        PropertyValue::Bool(_) => "boolean",
        PropertyValue::Int(_) => "long",
        PropertyValue::Float(_) => "double",
        PropertyValue::String(_) | PropertyValue::List(_) | PropertyValue::Null => "string",
    }
}

fn graphml_prop_text(val: &PropertyValue) -> String {
    match val {
        PropertyValue::Null => String::new(),
        PropertyValue::Bool(b) => b.to_string(),
        PropertyValue::Int(i) => i.to_string(),
        PropertyValue::Float(f) => f.to_string(),
        PropertyValue::String(s) => s.clone(),
        PropertyValue::List(_) => serde_json::to_string(&prop_to_json(val)).unwrap_or_default(),
    }
}

struct ApocExportGraphmlAll;
impl CypherProcedure for ApocExportGraphmlAll {
    fn name(&self) -> &str {
        "apoc.export.graphml.all"
    }

    fn mode(&self) -> ProcedureMode {
        ProcedureMode::Read
    }

    fn output(&self) -> ProcedureOutput {
        ProcedureOutput::Columns(EXPORT_GRAPHML_COLS)
    }

    fn call(
        &self,
        ctx: &mut ProcedureContext<'_>,
        args: &[ArgRef<'_>],
    ) -> Result<Vec<Vec<ProcedureValue>>> {
        check_args_len("apoc.export.graphml.all", args, 1, 2)?;
        let file_path = if args[0].is_null() {
            String::new()
        } else {
            args[0]
                .as_str()
                .ok_or_else(|| {
                    GraphError::TypeError(format!(
                        "apoc.export.graphml.all() file must be String or null, got {}",
                        args[0].type_name()
                    ))
                })?
                .to_owned()
        };

        let empty_cfg = BTreeMap::new();
        let cfg = match args.get(1) {
            None => &empty_cfg,
            Some(arg) if arg.is_null() => &empty_cfg,
            Some(arg) => arg.as_map().ok_or_else(|| {
                GraphError::TypeError(format!(
                    "apoc.export.graphml.all() config must be Map or null, got {}",
                    arg.type_name()
                ))
            })?,
        };
        let stream = config_bool(cfg, "stream", false)?;
        let batch_size = config_i64(cfg, "batchSize", 20_000)?.max(1);

        let start = Instant::now();
        let store = ctx.store();
        let mut node_ids = store.all_node_ids();
        node_ids.sort();
        let mut edge_ids = store.all_edge_ids();
        edge_ids.sort();

        let mut node_keys: BTreeMap<String, &'static str> = BTreeMap::new();
        let mut edge_keys: BTreeMap<String, &'static str> = BTreeMap::new();
        let mut props_exported: i64 = 0;

        for &nid in &node_ids {
            if let Some(node) = store.get_node(nid) {
                for (k, v) in &node.properties {
                    node_keys
                        .entry(k.clone())
                        .or_insert_with(|| graphml_attr_type(v));
                    props_exported += 1;
                }
            }
        }
        for &eid in &edge_ids {
            if let Some(edge) = store.get_edge(eid) {
                for (k, v) in &edge.properties {
                    edge_keys
                        .entry(k.clone())
                        .or_insert_with(|| graphml_attr_type(v));
                    props_exported += 1;
                }
            }
        }

        let mut xml = String::with_capacity(1024 + node_ids.len() * 96 + edge_ids.len() * 96);
        xml.push_str(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <graphml xmlns=\"http://graphml.graphdrawing.org/xmlns\" \
             xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
             xsi:schemaLocation=\"http://graphml.graphdrawing.org/xmlns \
             http://graphml.graphdrawing.org/xmlns/1.0/graphml.xsd\">\n",
        );
        xml.push_str(
            "  <key id=\"labels\" for=\"node\" attr.name=\"labels\" attr.type=\"string\"/>\n",
        );
        for (k, ty) in &node_keys {
            xml.push_str("  <key id=\"");
            xml_escape_into(&mut xml, k);
            xml.push_str("\" for=\"node\" attr.name=\"");
            xml_escape_into(&mut xml, k);
            xml.push_str("\" attr.type=\"");
            xml.push_str(ty);
            xml.push_str("\"/>\n");
        }
        xml.push_str(
            "  <key id=\"label\" for=\"edge\" attr.name=\"label\" attr.type=\"string\"/>\n",
        );
        for (k, ty) in &edge_keys {
            xml.push_str("  <key id=\"e_");
            xml_escape_into(&mut xml, k);
            xml.push_str("\" for=\"edge\" attr.name=\"");
            xml_escape_into(&mut xml, k);
            xml.push_str("\" attr.type=\"");
            xml.push_str(ty);
            xml.push_str("\"/>\n");
        }
        xml.push_str("  <graph id=\"G\" edgedefault=\"directed\">\n");

        for &nid in &node_ids {
            if let Some(node) = store.get_node(nid) {
                let mut labels_attr = String::new();
                for lbl in &node.labels {
                    labels_attr.push(':');
                    labels_attr.push_str(lbl);
                }
                let _ = write!(xml, "    <node id=\"n{}\"", node.id.as_u64());
                if !labels_attr.is_empty() {
                    xml.push_str(" labels=\"");
                    xml_escape_into(&mut xml, &labels_attr);
                    xml.push('"');
                }
                xml.push_str(">\n");
                if !labels_attr.is_empty() {
                    xml.push_str("      <data key=\"labels\">");
                    xml_escape_into(&mut xml, &labels_attr);
                    xml.push_str("</data>\n");
                }
                for (k, v) in &node.properties {
                    xml.push_str("      <data key=\"");
                    xml_escape_into(&mut xml, k);
                    xml.push_str("\">");
                    xml_escape_into(&mut xml, &graphml_prop_text(v));
                    xml.push_str("</data>\n");
                }
                xml.push_str("    </node>\n");
            }
        }

        for &eid in &edge_ids {
            if let Some(edge) = store.get_edge(eid) {
                let _ = write!(
                    xml,
                    "    <edge id=\"e{}\" source=\"n{}\" target=\"n{}\" label=\"",
                    edge.id.as_u64(),
                    edge.src.as_u64(),
                    edge.dst.as_u64(),
                );
                xml_escape_into(&mut xml, &edge.rel_type);
                xml.push_str("\">\n");
                xml.push_str("      <data key=\"label\">");
                xml_escape_into(&mut xml, &edge.rel_type);
                xml.push_str("</data>\n");
                for (k, v) in &edge.properties {
                    xml.push_str("      <data key=\"e_");
                    xml_escape_into(&mut xml, k);
                    xml.push_str("\">");
                    xml_escape_into(&mut xml, &graphml_prop_text(v));
                    xml.push_str("</data>\n");
                }
                xml.push_str("    </edge>\n");
            }
        }
        xml.push_str("  </graph>\n</graphml>\n");

        if !file_path.is_empty() {
            std::fs::write(&file_path, xml.as_bytes())?;
        }

        let nodes_exported = node_ids.len() as i64;
        let rels_exported = edge_ids.len() as i64;
        let elapsed_ms = start.elapsed().as_millis() as i64;
        let rows_exported = nodes_exported + rels_exported;
        let data_cell = if stream {
            ProcedureValue::from(xml)
        } else {
            ProcedureValue::Eval(EvalValue::null())
        };

        Ok(vec![vec![
            ProcedureValue::Eval(if file_path.is_empty() {
                EvalValue::null()
            } else {
                EvalValue::from(file_path)
            }),
            ProcedureValue::from(format!(
                "database: nodes({nodes_exported}), rels({rels_exported})"
            )),
            ProcedureValue::from("graphml"),
            ProcedureValue::from(nodes_exported),
            ProcedureValue::from(rels_exported),
            ProcedureValue::from(props_exported),
            ProcedureValue::from(elapsed_ms),
            ProcedureValue::from(rows_exported),
            ProcedureValue::from(batch_size),
            ProcedureValue::from(1_i64),
            ProcedureValue::from(true),
            data_cell,
        ]])
    }
}
