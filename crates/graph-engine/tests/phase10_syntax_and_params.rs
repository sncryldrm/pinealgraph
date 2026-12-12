use graph_core::{GraphError, PropertyValue};
use graph_engine::{EvalValue, QueryEngine, QueryParams};
use graph_storage::{InMemoryGraphStore, StorageConfig};
use std::collections::BTreeMap;

fn ok<T>(res: graph_core::Result<T>) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("unexpected error: {err}"),
    }
}

#[test]
fn rich_map_and_list_of_maps_params_unwind_and_cim_backticks() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();
    ok(engine.execute(&mut store, "CREATE INDEX FOR (s:Switch) ON (s.mrid)"));

    let mut row1 = BTreeMap::new();
    row1.insert("id".to_owned(), EvalValue::from("sw-1"));
    let mut props1 = BTreeMap::new();
    props1.insert("cim:Switch.normalOpen".to_owned(), EvalValue::from(true));
    props1.insert("ratedCurrent".to_owned(), EvalValue::from(630_i64));
    row1.insert("props".to_owned(), EvalValue::Map(props1));

    let mut row2 = BTreeMap::new();
    row2.insert("id".to_owned(), EvalValue::from("sw-2"));
    let mut props2 = BTreeMap::new();
    props2.insert("cim:Switch.normalOpen".to_owned(), EvalValue::from(false));
    props2.insert("ratedCurrent".to_owned(), EvalValue::from(400_i64));
    row2.insert("props".to_owned(), EvalValue::Map(props2));

    let mut params = QueryParams::new();
    params.insert(
        "batch",
        EvalValue::List(vec![EvalValue::Map(row1), EvalValue::Map(row2)]),
    );

    let res = ok(engine.execute_with_params(
        &mut store,
        "UNWIND $batch AS row \
         CREATE (s:Switch {mrid: row.id}) \
         SET s += row.props \
         RETURN s.mrid AS id, s.`cim:Switch.normalOpen` AS open",
        &params,
    ));
    assert_eq!(res.rows.len(), 2);
    assert_eq!(
        res.rows[0],
        vec![EvalValue::from("sw-1"), EvalValue::from(true)]
    );
    assert_eq!(
        res.rows[1],
        vec![EvalValue::from("sw-2"), EvalValue::from(false)]
    );

    // Correlated PropertyIndexJoin over List<Map> parameter via `row.id`!
    let mut lookup_item = BTreeMap::new();
    lookup_item.insert("id".to_owned(), EvalValue::from("sw-2"));
    let mut lookup_params = QueryParams::new();
    lookup_params.insert("batch", vec![EvalValue::Map(lookup_item)]);

    let join_q = "UNWIND $batch AS row MATCH (s:Switch {mrid: row.id}) RETURN s.ratedCurrent";
    let join_plan = ok(engine.explain_with_params(&store, join_q, &lookup_params));
    assert!(
        join_plan.explain().contains("PropertyIndexJoin"),
        "expected PropertyIndexJoin for row.id lookup, got:\n{}",
        join_plan.explain()
    );
    let join_res = ok(engine.execute_with_params(&mut store, join_q, &lookup_params));
    assert_eq!(join_res.rows, vec![vec![EvalValue::from(400_i64)]]);
}

#[test]
fn node_label_disjunction_scan_index_seek_expand_and_where() {
    let mut store = ok(InMemoryGraphStore::open(StorageConfig::in_memory()));
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE (a:Breaker:Switch {uid: 'b1'}), \
                (b:Disconnector:Switch {uid: 'd1'}), \
                (c:Busbar {uid: 'bus1'}), \
                (sub:Substation {name: 'S1'}), \
                (sub)-[:CONTAINS]->(a), \
                (sub)-[:CONTAINS]->(b), \
                (sub)-[:CONTAINS]->(c)",
    ));

    // MultiLabelScan deduplicates nodes carrying both labels (`Switch` and `Breaker`).
    let scan_q = "MATCH (n:Breaker|Switch) RETURN n.uid ORDER BY n.uid";
    let scan_plan = ok(engine.explain(&store, scan_q));
    assert!(
        scan_plan.explain().contains("MultiLabelScan"),
        "expected MultiLabelScan, got:\n{}",
        scan_plan.explain()
    );
    let scan_res = ok(engine.execute(&mut store, scan_q));
    assert_eq!(
        scan_res.rows,
        vec![vec![EvalValue::from("b1")], vec![EvalValue::from("d1")],]
    );

    // MultiPropertyIndexSeek when every label in the disjunction has the property index.
    ok(engine.execute(&mut store, "CREATE INDEX FOR (n:Breaker) ON (n.uid)"));
    ok(engine.execute(&mut store, "CREATE INDEX FOR (n:Disconnector) ON (n.uid)"));
    let seek_q = "MATCH (n:Breaker|Disconnector {uid: 'd1'}) RETURN n.uid";
    let seek_plan = ok(engine.explain(&store, seek_q));
    assert!(
        seek_plan.explain().contains("MultiPropertyIndexSeek"),
        "expected MultiPropertyIndexSeek, got:\n{}",
        seek_plan.explain()
    );
    let seek_res = ok(engine.execute(&mut store, seek_q));
    assert_eq!(seek_res.rows, vec![vec![EvalValue::from("d1")]]);

    // Expand target with `:A|B` and `WHERE n:A|B` predicate.
    let exp_res = ok(engine.execute(
        &mut store,
        "MATCH (s:Substation)-[:CONTAINS]->(eq:Disconnector|Busbar) \
         WHERE eq:Breaker|Busbar \
         RETURN eq.uid",
    ));
    assert_eq!(exp_res.rows, vec![vec![EvalValue::from("bus1")]]);

    // CREATE / MERGE with `:A|B` fails cleanly.
    assert!(matches!(
        engine.execute(&mut store, "CREATE (n:A|B)"),
        Err(GraphError::Parse { .. })
    ));
}

#[test]
fn trig_and_rounding_math_functions() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();
    let res = ok(engine.execute(
        &mut store,
        "RETURN acos(1.0), asin(0.0), atan(0.0), atan2(0.0, 1.0), \
                round(degrees(radians(180.0)), 6), round(2.5, 0, 'HALF_DOWN'), \
                round(2.5, 0, 'HALF_UP'), acos(null)",
    ));
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], EvalValue::from(0.0_f64));
    assert_eq!(res.rows[0][1], EvalValue::from(0.0_f64));
    assert_eq!(res.rows[0][2], EvalValue::from(0.0_f64));
    assert_eq!(res.rows[0][3], EvalValue::from(0.0_f64));
    assert_eq!(res.rows[0][4], EvalValue::from(180.0_f64));
    assert_eq!(res.rows[0][5], EvalValue::from(2.0_f64));
    assert_eq!(res.rows[0][6], EvalValue::from(3.0_f64));
    assert_eq!(res.rows[0][7], EvalValue::Scalar(PropertyValue::Null));
}

#[test]
fn named_indexes_await_indexes_and_transactions_end_to_end() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE (:Switch {mRID: 'sw-1'}), (:Switch {mRID: 'sw-2'})",
    ));
    ok(engine.execute(
        &mut store,
        "CREATE INDEX idx_sw_mrid IF NOT EXISTS FOR (n:Switch) ON (n.mRID)",
    ));
    // Idempotent with IF NOT EXISTS; fails without IF NOT EXISTS.
    ok(engine.execute(
        &mut store,
        "CREATE INDEX idx_sw_mrid IF NOT EXISTS FOR (n:Switch) ON (n.mRID)",
    ));
    assert!(engine
        .execute(
            &mut store,
            "CREATE INDEX idx_sw_mrid FOR (n:Switch) ON (n.mRID)"
        )
        .is_err());

    // Void db.awaitIndexes standalone and chained after MATCH.
    let await_res = ok(engine.execute(&mut store, "CALL db.awaitIndexes(60)"));
    assert!(await_res.rows.is_empty());
    let chained = ok(engine.execute(
        &mut store,
        "MATCH (n:Switch {mRID: 'sw-2'}) CALL db.awaitIndexes() RETURN n.mRID",
    ));
    assert_eq!(chained.rows, vec![vec![EvalValue::from("sw-2")]]);
    assert!(engine
        .execute(&mut store, "CALL db.awaitIndexes() YIELD ok")
        .is_err());

    // Drop named index by name.
    ok(engine.execute(&mut store, "DROP INDEX idx_sw_mrid IF EXISTS"));
    ok(engine.execute(&mut store, "DROP INDEX idx_sw_mrid IF EXISTS"));
    assert!(engine
        .execute(&mut store, "DROP INDEX idx_sw_mrid")
        .is_err());

    // SHOW TRANSACTIONS and TERMINATE TRANSACTIONS rolling back an explicit tx.
    let show = ok(engine.execute(&mut store, "SHOW TRANSACTIONS"));
    assert_eq!(show.columns.len(), 6);
    assert_eq!(show.rows.len(), 1);

    ok(engine.execute(&mut store, "BEGIN"));
    ok(engine.execute(&mut store, "CREATE (:TempTx {k: 1})"));
    let active = ok(engine.execute(
        &mut store,
        "SHOW TRANSACTIONS YIELD transactionId, status WHERE status = 'Running'",
    ));
    assert_eq!(
        active.rows,
        vec![vec![
            EvalValue::from("graph-tx-explicit"),
            EvalValue::from("Running"),
        ]]
    );

    let term = ok(engine.execute(
        &mut store,
        "TERMINATE TRANSACTIONS 'graph-tx-explicit' YIELD transactionId, message",
    ));
    assert_eq!(
        term.rows,
        vec![vec![
            EvalValue::from("graph-tx-explicit"),
            EvalValue::from("Transaction terminated."),
        ]]
    );
    let after = ok(engine.execute(&mut store, "MATCH (n:TempTx) RETURN count(n)"));
    assert_eq!(after.rows, vec![vec![EvalValue::from(0_i64)]]);
}
