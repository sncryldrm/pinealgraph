use graph_core::PropertyValue;
use graph_engine::{EvalValue, QueryEngine, QueryParams};
use graph_storage::InMemoryGraphStore;
use std::collections::BTreeMap;
use std::fmt::Debug;

fn ok<T, E: Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("unexpected error in test: {err:?}"),
    }
}

#[test]
fn apoc_conversion_collection_text_and_bitwise_functions() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // fromJsonList & toJson round-trip
    let mut params = QueryParams::new();
    params.insert(
        "json",
        EvalValue::from(r#"[{"id":"a","v":1}, {"id":"b","tags":["x","y"]}]"#),
    );
    let conv = ok(engine.execute_with_params(
        &mut store,
        "UNWIND apoc.convert.fromJsonList($json) AS row \
         RETURN row.id, apoc.convert.toJson(row), apoc.convert.fromJsonList(null)",
        &params,
    ));
    assert_eq!(conv.rows.len(), 2);
    assert_eq!(conv.rows[0][0], EvalValue::from("a"));
    assert_eq!(conv.rows[0][1], EvalValue::from(r#"{"id":"a","v":1}"#));
    assert_eq!(conv.rows[0][2], EvalValue::null());
    assert_eq!(conv.rows[1][0], EvalValue::from("b"));

    // toJson on null, node, edge
    ok(engine.execute(
        &mut store,
        "CREATE (a:Substation {name: 'S1'})-[r:HAS {kv: 110}]->(b:Switch {open: true})",
    ));
    let ent = ok(engine.execute(
        &mut store,
        "MATCH (a:Substation)-[r:HAS]->(b:Switch) \
         RETURN apoc.convert.toJson(null), apoc.convert.toJson(a), apoc.convert.toJson(r)",
    ));
    assert_eq!(ent.rows[0][0], EvalValue::from("null"));
    let node_json = ent.rows[0][1].as_str().unwrap_or("");
    assert!(node_json.contains("\"Substation\""));
    assert!(node_json.contains("\"S1\""));
    let edge_json = ent.rows[0][2].as_str().unwrap_or("");
    assert!(edge_json.contains("\"HAS\""));
    assert!(edge_json.contains("110"));

    // coll.toSet, coll.sort, text.join, text.split (with/without limit)
    let colls = ok(engine.execute(
        &mut store,
        "RETURN apoc.coll.toSet([3, 1, 3, 2, 1]), \
                apoc.coll.sort([3, 1, 2]), \
                apoc.text.join(['a', null, 'b', 42], ','), \
                apoc.text.split('cim:Switch:open:1', ':'), \
                apoc.text.split('a:b:c:d', ':', 2), \
                apoc.coll.toSet(null), \
                apoc.text.join(null, ',')",
    ));
    assert_eq!(
        colls.rows[0][0],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::Int(3),
            PropertyValue::Int(1),
            PropertyValue::Int(2),
        ]))
    );
    assert_eq!(
        colls.rows[0][1],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::Int(1),
            PropertyValue::Int(2),
            PropertyValue::Int(3),
        ]))
    );
    assert_eq!(colls.rows[0][2], EvalValue::from("a,b,42"));
    assert_eq!(
        colls.rows[0][3],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::String("cim".to_owned()),
            PropertyValue::String("Switch".to_owned()),
            PropertyValue::String("open".to_owned()),
            PropertyValue::String("1".to_owned()),
        ]))
    );
    assert_eq!(
        colls.rows[0][4],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::String("a".to_owned()),
            PropertyValue::String("b:c:d".to_owned()),
        ]))
    );
    assert_eq!(colls.rows[0][5], EvalValue::null());
    assert_eq!(colls.rows[0][6], EvalValue::null());

    // bitwise.op covering &, |, ^, ~, <<, >>, >>> and null propagation
    let bit = ok(engine.execute(
        &mut store,
        "RETURN apoc.bitwise.op(6, '&', 3), \
                apoc.bitwise.op(4, '|', 1), \
                apoc.bitwise.op(5, '^', 3), \
                apoc.bitwise.op(0, '~', 0), \
                apoc.bitwise.op(1, '<<', 4), \
                apoc.bitwise.op(-8, '>>', 1), \
                apoc.bitwise.op(-1, '>>>', 60), \
                apoc.bitwise.op(null, '&', 1), \
                apoc.bitwise.op(1, 'AND', null)",
    ));
    assert_eq!(
        bit.rows[0],
        vec![
            EvalValue::from(2_i64),
            EvalValue::from(5_i64),
            EvalValue::from(6_i64),
            EvalValue::from(-1_i64),
            EvalValue::from(16_i64),
            EvalValue::from(-4_i64),
            EvalValue::from(15_i64),
            EvalValue::null(),
            EvalValue::null(),
        ]
    );

    // Invalid JSON root or syntax returns Err cleanly.
    assert!(engine
        .execute(&mut store, "RETURN apoc.convert.fromJsonList('{\"a\":1}')")
        .is_err());
    assert!(engine
        .execute(&mut store, "RETURN apoc.convert.fromJsonList('not json')")
        .is_err());
}

#[test]
fn apoc_dynamic_labels_and_relationship_procedures() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE (:Equipment {uid: 'e1'}), (:Equipment {uid: 'e2'})",
    ));

    // addLabels chained on MATCH with label list
    let add_res = ok(engine.execute(
        &mut store,
        "MATCH (n:Equipment) \
         CALL apoc.create.addLabels(n, ['Energized', 'Conducting']) YIELD node \
         RETURN node.uid, labels(node) ORDER BY node.uid",
    ));
    assert_eq!(add_res.rows.len(), 2);
    assert_eq!(add_res.stats.labels_added, 4);

    // removeLabels on single node via list syntax
    let rem_res = ok(engine.execute(
        &mut store,
        "MATCH (n:Equipment {uid: 'e1'}) \
         CALL apoc.create.removeLabels([n], ['Energized']) YIELD node \
         RETURN labels(node)",
    ));
    assert_eq!(
        rem_res.rows[0][0],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::String("Equipment".to_owned()),
            PropertyValue::String("Conducting".to_owned()),
        ]))
    );

    // setLabels diff-based: replaces labels with target set
    let set_res = ok(engine.execute(
        &mut store,
        "MATCH (n:Equipment {uid: 'e1'}) \
         CALL apoc.create.setLabels(n, ['Switch', 'Equipment']) YIELD node \
         RETURN labels(node)",
    ));
    assert_eq!(
        set_res.rows[0][0],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::String("Equipment".to_owned()),
            PropertyValue::String("Switch".to_owned()),
        ]))
    );
    // Only 'Switch' was newly added ('Equipment' already existed).
    assert_eq!(set_res.stats.labels_added, 1);

    // apoc.create.relationship with dynamic relType and $props map
    let mut params = QueryParams::new();
    let mut props = BTreeMap::new();
    props.insert("weight".to_owned(), EvalValue::from(2.5_f64));
    props.insert("active".to_owned(), EvalValue::from(true));
    params.insert("p", EvalValue::Map(props));

    let rel_res = ok(engine.execute_with_params(
        &mut store,
        "MATCH (a:Equipment {uid: 'e1'}), (b:Equipment {uid: 'e2'}) \
         CALL apoc.create.relationship(a, 'CONNECTS_TO', $p, b) YIELD rel \
         RETURN type(rel), rel.weight, rel.active",
        &params,
    ));
    assert_eq!(
        rel_res.rows,
        vec![vec![
            EvalValue::from("CONNECTS_TO"),
            EvalValue::from(2.5_f64),
            EvalValue::from(true),
        ]]
    );
    assert_eq!(rel_res.stats.edges_created, 1);
    assert_eq!(rel_res.stats.properties_set, 2);

    // Verify edge persisted for future queries + null props map works cleanly.
    let rel_null = ok(engine.execute(
        &mut store,
        "MATCH (a:Equipment {uid: 'e2'}), (b:Equipment {uid: 'e1'}) \
         CALL apoc.create.relationship(a, 'REVERSE', null, b) YIELD rel \
         RETURN type(rel)",
    ));
    assert_eq!(rel_null.rows, vec![vec![EvalValue::from("REVERSE")]]);
}
