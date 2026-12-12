use graph_core::PropertyValue;
use graph_engine::{EvalValue, QueryEngine, QueryParams};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::collections::BTreeMap;
use std::fmt::Debug;
use tempfile::TempDir;

fn ok<T, E: Debug>(res: Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("unexpected error in test: {err:?}"),
    }
}

#[test]
fn periodic_iterate_batches_1000_items_with_iterate_list_and_params() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // Non-iterateList mode: 1000 items in batchSize 100 -> 10 batches.
    let res = ok(engine.execute(
        &mut store,
        "CALL apoc.periodic.iterate(\
           'UNWIND range(1, 1000) AS id RETURN id', \
           'CREATE (:BatchNode {id: $id, tag: $tag})', \
           {batchSize: 100, parallel: false, params: {tag: 'v1'}}\
         ) YIELD batches, total, committedOperations, failedOperations, failedBatches \
         RETURN batches, total, committedOperations, failedOperations, failedBatches",
    ));
    assert_eq!(
        res.rows,
        vec![vec![
            EvalValue::from(10_i64),
            EvalValue::from(1000_i64),
            EvalValue::from(1000_i64),
            EvalValue::from(0_i64),
            EvalValue::from(0_i64),
        ]]
    );
    assert_eq!(res.stats.nodes_created, 1000);

    // iterateList: true with $_batch
    let batch_res = ok(engine.execute(
        &mut store,
        "CALL apoc.periodic.iterate(\
           'MATCH (n:BatchNode) RETURN n.id AS id ORDER BY id LIMIT 25', \
           'UNWIND $_batch AS item CREATE (:CopyNode {cid: item.id})', \
           {batchSize: 10, iterateList: true}\
         ) YIELD batches, total, committedOperations \
         RETURN batches, total, committedOperations",
    ));
    assert_eq!(
        batch_res.rows,
        vec![vec![
            EvalValue::from(3_i64),
            EvalValue::from(25_i64),
            EvalValue::from(25_i64),
        ]]
    );
    let check = ok(engine.execute(&mut store, "MATCH (n:CopyNode) RETURN count(n)"));
    assert_eq!(check.rows, vec![vec![EvalValue::from(25_i64)]]);
}

#[test]
fn periodic_iterate_keeps_committed_batches_durable_when_later_batch_fails() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("periodic_partial.wal");
    let mut store = ok(InMemoryGraphStore::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE CONSTRAINT FOR (n:UniqueItem) REQUIRE n.code IS UNIQUE",
    ));

    // Items [1, 2] -> batch 0 commits (2 items).
    // Items [3, 3] -> batch 1 fails on duplicate code=3; retries 2 times; batch 1 rolls back cleanly.
    // Items [4, 5] -> batch 2 commits (2 items).
    let mut params = QueryParams::new();
    params.insert(
        "codes",
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::Int(1),
            PropertyValue::Int(2),
            PropertyValue::Int(3),
            PropertyValue::Int(3),
            PropertyValue::Int(4),
            PropertyValue::Int(5),
        ])),
    );

    let res = ok(engine.execute_with_params(
        &mut store,
        "CALL apoc.periodic.iterate(\
           'UNWIND $codes AS code RETURN code', \
           'CREATE (:UniqueItem {code: $code})', \
           {batchSize: 2, retries: 2, params: {codes: $codes}}\
         ) YIELD batches, total, committedOperations, failedOperations, failedBatches, retries, errorMessages \
         RETURN batches, total, committedOperations, failedOperations, failedBatches, retries, errorMessages",
        &params,
    ));
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], EvalValue::from(3_i64));
    assert_eq!(res.rows[0][1], EvalValue::from(6_i64));
    assert_eq!(res.rows[0][2], EvalValue::from(4_i64));
    assert_eq!(res.rows[0][3], EvalValue::from(2_i64));
    assert_eq!(res.rows[0][4], EvalValue::from(1_i64));
    assert_eq!(res.rows[0][5], EvalValue::from(2_i64));
    let EvalValue::Map(errs) = &res.rows[0][6] else {
        panic!("expected errorMessages map");
    };
    assert_eq!(errs.len(), 1);

    // Rolled-back item `3` must NOT exist, while batches 0 & 2 (`1, 2, 4, 5`) remain committed.
    let saved = ok(engine.execute(
        &mut store,
        "MATCH (n:UniqueItem) RETURN n.code ORDER BY n.code",
    ));
    assert_eq!(
        saved.rows,
        vec![
            vec![EvalValue::from(1_i64)],
            vec![EvalValue::from(2_i64)],
            vec![EvalValue::from(4_i64)],
            vec![EvalValue::from(5_i64)],
        ]
    );
    assert_eq!(res.stats.nodes_created, 4);

    // Reopen WAL and verify committed batches survived durably.
    drop(store);
    let reopened = ok(InMemoryGraphStore::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));
    let mut ro_store = reopened;
    let check = ok(engine.execute(&mut ro_store, "MATCH (n:UniqueItem) RETURN count(n)"));
    assert_eq!(check.rows, vec![vec![EvalValue::from(4_i64)]]);
}

#[test]
fn periodic_iterate_rejects_nested_explicit_tx() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();
    ok(engine.execute(&mut store, "BEGIN"));
    assert!(engine
        .execute(
            &mut store,
            "CALL apoc.periodic.iterate('RETURN 1 AS x', 'CREATE (:X {x: $x})', {})",
        )
        .is_err());
    ok(engine.execute(&mut store, "ROLLBACK"));
}

#[test]
fn apoc_cypher_run_and_graphml_export_end_to_end() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE (s:Substation {name: 'Alpha & <1>', kv: 220})-[:FEEDS {len: 12.5}]->(b:Breaker:Switch {id: 'b1', open: true})",
    ));

    // apoc.cypher.run read-only fragment with params
    let mut params = QueryParams::new();
    let mut run_p = BTreeMap::new();
    run_p.insert("minKv".to_owned(), EvalValue::from(100_i64));
    params.insert("p", EvalValue::Map(run_p));
    let run_res = ok(engine.execute_with_params(
        &mut store,
        "CALL apoc.cypher.run('MATCH (s:Substation) WHERE s.kv >= $minKv RETURN s.name AS name, s.kv AS kv', $p) YIELD value \
         RETURN value.name, value.kv",
        &params,
    ));
    assert_eq!(
        run_res.rows,
        vec![vec![
            EvalValue::from("Alpha & <1>"),
            EvalValue::from(220_i64),
        ]]
    );

    // apoc.cypher.run rejects mutations cleanly
    assert!(engine
        .execute(
            &mut store,
            "CALL apoc.cypher.run('CREATE (:Forbidden)', {}) YIELD value RETURN value",
        )
        .is_err());

    // GraphML stream mode
    let stream_res = ok(engine.execute(
        &mut store,
        "CALL apoc.export.graphml.all(null, {stream: true}) \
         YIELD nodes, relationships, properties, done, data \
         RETURN nodes, relationships, properties, done, data",
    ));
    assert_eq!(stream_res.rows[0][0], EvalValue::from(2_i64));
    assert_eq!(stream_res.rows[0][1], EvalValue::from(1_i64));
    assert_eq!(stream_res.rows[0][2], EvalValue::from(5_i64));
    assert_eq!(stream_res.rows[0][3], EvalValue::from(true));
    let xml = stream_res.rows[0][4].as_str().unwrap_or("");
    assert!(xml.contains("<graphml"));
    assert!(xml.contains("Alpha &amp; &lt;1&gt;"));
    assert!(xml.contains(":Breaker:Switch"));
    assert!(xml.contains("label=\"FEEDS\""));

    // GraphML file output
    let dir = ok(TempDir::new());
    let path = dir.path().join("export.graphml");
    let mut fparams = QueryParams::new();
    fparams.insert("path", EvalValue::from(path.to_string_lossy().as_ref()));
    let file_res = ok(engine.execute_with_params(
        &mut store,
        "CALL apoc.export.graphml.all($path, {stream: false}) YIELD file, done, data RETURN file, done, data",
        &fparams,
    ));
    assert_eq!(file_res.rows[0][1], EvalValue::from(true));
    assert_eq!(file_res.rows[0][2], EvalValue::null());
    let on_disk = ok(std::fs::read_to_string(&path));
    assert_eq!(on_disk, xml);
}
