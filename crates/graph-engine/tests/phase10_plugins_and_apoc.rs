use graph_core::{GraphError, PropertyValue};
use graph_engine::{
    ArgRef, EvalValue, FnFunction, FnProcedure, FunctionContext, GraphPlugin, ProcedureContext,
    ProcedureMode, ProcedureOutput, ProcedureRegistry, QueryEngine, QueryParams,
};
use graph_storage::InMemoryGraphStore;
use std::collections::BTreeMap;
use std::fmt::Debug;

fn ok<T, E: Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("unexpected error in E2E test: {err:?}"),
    }
}

struct GridModelPlugin;

impl GraphPlugin for GridModelPlugin {
    fn name(&self) -> &str {
        "grid-model"
    }

    fn register(&self, registry: &mut ProcedureRegistry) -> graph_core::Result<()> {
        registry.register_function(FnFunction::new(
            "elc.entity.isActiveAtTime",
            |ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                if args.len() != 2 {
                    return Err(GraphError::Execution(
                        "elc.entity.isActiveAtTime expects 2 args".to_owned(),
                    ));
                }
                let Some(nid) = args[0].as_node_id() else {
                    return Ok(EvalValue::null());
                };
                let Some(ts) = args[1].as_i64() else {
                    return Ok(EvalValue::null());
                };
                let Some(node) = ctx.store().get_node(nid) else {
                    return Ok(EvalValue::from(false));
                };
                let open_ok = node
                    .property("cim:Switch.normalOpen")
                    .and_then(|v| v.as_bool())
                    .map(|open| !open)
                    .unwrap_or(true);
                let since = node.property("since").and_then(|v| v.as_i64()).unwrap_or(0);
                Ok(EvalValue::from(open_ok && ts >= since))
            },
        ))?;

        registry.register_function(FnFunction::new(
            "com.siemens.gemini.procedure.generateUUIDFromAttributes",
            |_ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
                let prefix = args.first().and_then(ArgRef::as_str).unwrap_or("node");
                let id = args.get(1).and_then(ArgRef::as_str).unwrap_or("");
                Ok(EvalValue::from(format!("uuid::{prefix}::{id}")))
            },
        ))?;

        registry.register_procedure(FnProcedure::new(
            "elc.island.assignRoot",
            ProcedureMode::Write,
            ProcedureOutput::Void,
            |ctx: &mut ProcedureContext<'_>, args: &[ArgRef<'_>]| {
                let Some(nid) = args.first().and_then(ArgRef::as_node_id) else {
                    return Err(GraphError::TypeError("expected Node".to_owned()));
                };
                let root = args.get(1).and_then(ArgRef::as_str).unwrap_or("ISLAND_0");
                ctx.store_mut().set_node_property(
                    nid,
                    "islandRoot".to_owned(),
                    PropertyValue::String(root.to_owned()),
                )?;
                ctx.stats_mut().properties_set += 1;
                Ok(Vec::new())
            },
        ))?;

        Ok(())
    }
}

#[test]
fn end_to_end_ingest_base_model_and_island_bridge_simulation() {
    let engine = ok(QueryEngine::new().with_plugin(GridModelPlugin));
    let mut store = InMemoryGraphStore::new_in_memory();

    // 1. Schema DDL: named indexes + db.awaitIndexes()
    ok(engine.execute(
        &mut store,
        "CREATE INDEX idx_breaker_mrid IF NOT EXISTS FOR (n:Breaker) ON (n.mRID)",
    ));
    ok(engine.execute(
        &mut store,
        "CREATE INDEX idx_disc_mrid IF NOT EXISTS FOR (n:Disconnector) ON (n.mRID)",
    ));
    ok(engine.execute(&mut store, "CALL db.awaitIndexes(30)"));

    // 2. Ingest phase using apoc.periodic.iterate + iterateList + List<Map> params + CIM backticks + dynamic labels
    let mut ingest_rows = Vec::new();
    for (uid, kind, normal_open, since) in [
        ("sw-1", "Breaker", false, 100_i64),
        ("sw-2", "Disconnector", true, 100_i64),
        ("sw-3", "Breaker", false, 200_i64),
    ] {
        let mut row = BTreeMap::new();
        row.insert("mRID".to_owned(), EvalValue::from(uid));
        row.insert("kind".to_owned(), EvalValue::from(kind));
        row.insert("normalOpen".to_owned(), EvalValue::from(normal_open));
        row.insert("since".to_owned(), EvalValue::from(since));
        ingest_rows.push(EvalValue::Map(row));
    }
    let mut params = QueryParams::new();
    params.insert("batch", EvalValue::List(ingest_rows));

    let ingest_res = ok(engine.execute_with_params(
        &mut store,
        "CALL apoc.periodic.iterate(\
           'UNWIND $rows AS r RETURN r', \
           'UNWIND $_batch AS b \
            WITH b.r AS item \
            CREATE (n:Switch {mRID: item.mRID, since: item.since, `cim:Switch.normalOpen`: item.normalOpen, uuid: com.siemens.gemini.procedure.generateUUIDFromAttributes(item.kind, item.mRID)}) \
            WITH n, item \
            CALL apoc.create.addLabels(n, [item.kind, \"BaseModel\"]) YIELD node \
            RETURN node.mRID', \
           {batchSize: 2, iterateList: true, params: {rows: $batch}}\
         ) YIELD batches, total, committedOperations, failedOperations \
         RETURN batches, total, committedOperations, failedOperations",
        &params,
    ));
    assert_eq!(
        ingest_res.rows,
        vec![vec![
            EvalValue::from(2_i64),
            EvalValue::from(3_i64),
            EvalValue::from(3_i64),
            EvalValue::from(0_i64),
        ]]
    );

    // 3. Base Model phase: JSON conversion, collection/text/bitwise ops, dynamic relationships
    let base_res = ok(engine.execute(
        &mut store,
        "UNWIND apoc.convert.fromJsonList('[{\"from\":\"sw-1\",\"to\":\"sw-3\",\"flags\":5}]') AS link \
         MATCH (a:Breaker|Disconnector {mRID: link.from}), (b:Breaker|Disconnector {mRID: link.to}) \
         WHERE elc.entity.isActiveAtTime(a, 150) AND a.`cim:Switch.normalOpen` = false \
         CALL apoc.create.relationship(a, 'FEEDS', {mask: apoc.bitwise.op(link.flags, '|', 2)}, b) YIELD rel \
         CALL apoc.create.setLabels(b, ['Breaker', 'Switch', 'Energized']) YIELD node AS dst \
         CALL elc.island.assignRoot(dst, apoc.text.join(apoc.coll.sort(apoc.coll.toSet(['ISLAND_A', 'ISLAND_B', 'ISLAND_A'])), '|')) \
         RETURN a.mRID, dst.mRID, rel.mask, dst.islandRoot, \
                size(apoc.text.split(dst.islandRoot, '\\\\|')), \
                apoc.convert.toJson({src: a.mRID, dst: dst.mRID}) AS payload",
    ));
    assert_eq!(base_res.rows.len(), 1);
    assert_eq!(base_res.rows[0][0], EvalValue::from("sw-1"));
    assert_eq!(base_res.rows[0][1], EvalValue::from("sw-3"));
    assert_eq!(base_res.rows[0][2], EvalValue::from(7_i64));
    assert_eq!(base_res.rows[0][3], EvalValue::from("ISLAND_A|ISLAND_B"));
    assert_eq!(base_res.rows[0][4], EvalValue::from(2_i64));
    assert_eq!(
        base_res.rows[0][5],
        EvalValue::from(r#"{"dst":"sw-3","src":"sw-1"}"#)
    );

    // removeLabels cleans up transient tag while preserving BaseModel
    let rm_res = ok(engine.execute(
        &mut store,
        "MATCH (n:Breaker {mRID: 'sw-3'}) \
         CALL apoc.create.removeLabels(n, ['Energized']) YIELD node \
         RETURN labels(node)",
    ));
    let EvalValue::Scalar(PropertyValue::List(lbls)) = &rm_res.rows[0][0] else {
        panic!("expected labels list");
    };
    assert!(!lbls.contains(&PropertyValue::String("Energized".to_owned())));

    // 4. Island Bridge & Export: apoc.cypher.run + GraphML + SHOW TRANSACTIONS + DROP named indexes
    let sub_res = ok(engine.execute(
        &mut store,
        "CALL apoc.cypher.run('MATCH (n:Breaker|Disconnector) RETURN count(n) AS total', {}) YIELD value \
         RETURN value.total",
    ));
    assert_eq!(sub_res.rows, vec![vec![EvalValue::from(3_i64)]]);

    let ml = ok(engine.execute(
        &mut store,
        "CALL apoc.export.graphml.all(null, {stream: true}) YIELD nodes, relationships, data RETURN nodes, relationships, data",
    ));
    assert_eq!(ml.rows[0][0], EvalValue::from(3_i64));
    assert_eq!(ml.rows[0][1], EvalValue::from(1_i64));
    assert!(ml.rows[0][2]
        .as_str()
        .unwrap_or("")
        .contains("cim:Switch.normalOpen"));

    let tx_show = ok(engine.execute(&mut store, "SHOW TRANSACTIONS YIELD transactionId, status"));
    assert_eq!(tx_show.rows.len(), 1);
    ok(engine.execute(&mut store, "DROP INDEX idx_breaker_mrid IF EXISTS"));
    ok(engine.execute(&mut store, "DROP INDEX idx_disc_mrid IF EXISTS"));
}
