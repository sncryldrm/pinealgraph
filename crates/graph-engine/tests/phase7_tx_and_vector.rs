//! Comprehensive Phase 7 tests covering:
//! 1. Explicit ACID transactions (`BEGIN [TRANSACTION]` / `COMMIT [TRANSACTION]` /
//!    `ROLLBACK [TRANSACTION]`) across `CREATE`, `SET`, `REMOVE`, `DELETE`, `DETACH DELETE`,
//!    `CREATE INDEX`, `CREATE RANGE INDEX`, `CREATE CONSTRAINT`, WAL reopen durability,
//!    `EXPLAIN`/`PROFILE`, and error states.
//! 2. Built-in vector similarity functions (`cosineSimilarity`, `euclideanDistance`,
//!    `dotProduct`) including exact values, `Null` propagation, zero-vectors, dimension
//!    mismatches, non-numeric elements, and parameterized queries.
//! 3. Built-in exact k-NN procedure (`CALL algo.knn(label, embeddingProp, queryVector, k [, metric])`)
//!    with `'cosine'` & `'euclidean'` metrics, `$query` parameter, `label = null`, `WHERE`
//!    filtering, invalid inputs, and graph traversal chaining (`MATCH (node)-[:KNOWS]->(f)`).

use graph_core::{GraphError, GraphStore, PropertyValue};
use graph_engine::{EvalValue, QueryEngine, QueryParams};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use tempfile::TempDir;

fn ok<T, E: std::fmt::Display>(res: std::result::Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(e) => panic!("unexpected error: {e}"),
    }
}

fn assert_approx(actual: &EvalValue, expected: f64, eps: f64, ctx: &str) {
    let v = match actual {
        EvalValue::Scalar(PropertyValue::Float(f)) => *f,
        EvalValue::Scalar(PropertyValue::Int(i)) => *i as f64,
        other => panic!("{ctx}: expected numeric EvalValue, got {other:?}"),
    };
    assert!(
        (v - expected).abs() <= eps,
        "{ctx}: expected {expected} +/- {eps}, got {v}"
    );
}

// ===========================================================================
// Part A — Explicit ACID Transactions via Cypher
// ===========================================================================

#[test]
fn cypher_transaction_rollback_reverts_dml_and_ddl_with_zero_wal_bytes() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("phase7_tx_rollback.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);

    let engine = QueryEngine::new();
    let mut store = ok(InMemoryGraphStore::open(cfg.clone()));

    // Seed baseline data + edge + constraint outside transaction.
    ok(engine.execute(
        &mut store,
        "CREATE (a:User {name: 'Alice', email: 'alice@db.dev', age: 30}), \
                (b:User {name: 'Bob', email: 'bob@db.dev', age: 40}), \
                (a)-[:KNOWS {since: 2020}]->(b)",
    ));
    ok(engine.execute(
        &mut store,
        "CREATE CONSTRAINT FOR (u:User) REQUIRE u.email IS UNIQUE",
    ));
    let wal_bytes_before = ok(std::fs::metadata(&wal_path)).len();

    // Start transaction and perform DML + DDL mutations.
    ok(engine.execute(&mut store, "BEGIN TRANSACTION"));
    assert!(store.in_transaction());

    ok(engine.execute(
        &mut store,
        "CREATE (c:User {name: 'Carol', email: 'carol@db.dev', age: 25})",
    ));
    ok(engine.execute(
        &mut store,
        "MATCH (a:User {name: 'Alice'}) SET a.age = 99, a:VIP",
    ));
    ok(engine.execute(&mut store, "MATCH (b:User {name: 'Bob'}) DETACH DELETE b"));
    ok(engine.execute(&mut store, "CREATE INDEX FOR (u:User) ON (u.name)"));
    ok(engine.execute(&mut store, "CREATE RANGE INDEX FOR (u:User) ON (u.age)"));
    ok(engine.execute(
        &mut store,
        "DROP CONSTRAINT FOR (u:User) REQUIRE u.email IS UNIQUE",
    ));

    // Read-your-own-writes inside the transaction!
    let mid = ok(engine.execute(
        &mut store,
        "MATCH (u:User) RETURN u.name AS name, u.age AS age ORDER BY u.name ASC",
    ));
    assert_eq!(mid.rows.len(), 2);
    assert_eq!(mid.rows[0][0], EvalValue::from("Alice"));
    assert_eq!(mid.rows[0][1], EvalValue::from(99_i64));
    assert_eq!(mid.rows[1][0], EvalValue::from("Carol"));
    assert!(store.has_property_index("User", "name"));
    assert!(store.has_range_index("User", "age"));
    assert!(!store.has_unique_constraint("User", "email"));

    // ZERO uncommitted bytes on disk before ROLLBACK!
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), wal_bytes_before);

    // Roll back!
    ok(engine.execute(&mut store, "ROLLBACK"));
    assert!(!store.in_transaction());
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), wal_bytes_before);

    // Verify exact pre-tx state in memory.
    let after = ok(engine.execute(
        &mut store,
        "MATCH (a:User)-[r:KNOWS]->(b:User) RETURN a.name, a.age, a:VIP, r.since, b.name",
    ));
    assert_eq!(after.rows.len(), 1);
    assert_eq!(after.rows[0][0], EvalValue::from("Alice"));
    assert_eq!(after.rows[0][1], EvalValue::from(30_i64));
    assert_eq!(after.rows[0][2], EvalValue::from(false));
    assert_eq!(after.rows[0][3], EvalValue::from(2020_i64));
    assert_eq!(after.rows[0][4], EvalValue::from("Bob"));
    assert!(!store.has_property_index("User", "name"));
    assert!(!store.has_range_index("User", "age"));
    assert!(store.has_unique_constraint("User", "email"));
    drop(store);

    // Reopen from WAL and confirm zero uncommitted state survived.
    let mut reopened = ok(InMemoryGraphStore::open(cfg));
    let res = ok(engine.execute(
        &mut reopened,
        "MATCH (u:User) RETURN u.name AS name ORDER BY name ASC",
    ));
    assert_eq!(
        res.rows,
        vec![vec![EvalValue::from("Alice")], vec![EvalValue::from("Bob")],]
    );
    assert!(!reopened.has_property_index("User", "name"));
    assert!(!reopened.has_range_index("User", "age"));
    assert!(reopened.has_unique_constraint("User", "email"));
}

#[test]
fn cypher_transaction_commit_persists_dml_and_ddl_across_wal_reopen() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("phase7_tx_commit.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);

    let engine = QueryEngine::new();
    let mut store = ok(InMemoryGraphStore::open(cfg.clone()));

    ok(engine.execute(&mut store, "BEGIN"));
    ok(engine.execute(
        &mut store,
        "CREATE (a:Doc {id: 1, title: 'Rust'}), (b:Doc {id: 2, title: 'Graph'}), (a)-[:CITES]->(b)",
    ));
    ok(engine.execute(
        &mut store,
        "MATCH (d:Doc {id: 1}) SET d.title = 'Rust Graph DB'",
    ));
    ok(engine.execute(&mut store, "CREATE INDEX FOR (d:Doc) ON (d.title)"));
    ok(engine.execute(&mut store, "CREATE RANGE INDEX FOR (d:Doc) ON (d.id)"));
    ok(engine.execute(
        &mut store,
        "CREATE CONSTRAINT FOR (d:Doc) REQUIRE d.id IS UNIQUE",
    ));
    ok(engine.execute(&mut store, "COMMIT TRANSACTION"));
    assert!(!store.in_transaction());
    drop(store);

    let mut reopened = ok(InMemoryGraphStore::open(cfg));
    let res = ok(engine.execute(
        &mut reopened,
        "MATCH (a:Doc)-[:CITES]->(b:Doc) RETURN a.title, b.title",
    ));
    assert_eq!(
        res.rows,
        vec![vec![
            EvalValue::from("Rust Graph DB"),
            EvalValue::from("Graph")
        ]]
    );
    assert!(reopened.has_property_index("Doc", "title"));
    assert!(reopened.has_range_index("Doc", "id"));
    assert!(reopened.has_unique_constraint("Doc", "id"));

    // Verify DELETE (isolated node) inside a committed transaction also persists.
    ok(engine.execute(&mut reopened, "BEGIN"));
    ok(engine.execute(&mut reopened, "CREATE (t:Scratch {k: 1})"));
    ok(engine.execute(&mut reopened, "MATCH (t:Scratch) DELETE t"));
    ok(engine.execute(&mut reopened, "COMMIT"));
    assert_eq!(reopened.label_count("Scratch"), 0);
}

#[test]
fn cypher_transaction_errors_explain_and_profile() {
    let engine = QueryEngine::new();
    let mut store = InMemoryGraphStore::new_in_memory();

    // EXPLAIN does not actually start a transaction.
    let exp = ok(engine.execute(&mut store, "EXPLAIN BEGIN"));
    assert_eq!(exp.rows[0][0], EvalValue::from("BeginTransaction"));
    assert!(!store.in_transaction());

    // COMMIT / ROLLBACK without active transaction -> TransactionError.
    assert!(matches!(
        engine.execute(&mut store, "COMMIT"),
        Err(GraphError::TransactionError(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "ROLLBACK"),
        Err(GraphError::TransactionError(_))
    ));

    // PROFILE BEGIN actually executes and emits profile tree.
    let prof = ok(engine.execute(&mut store, "PROFILE BEGIN"));
    assert!(store.in_transaction());
    assert!(prof
        .profile_plan()
        .is_some_and(|p| p.contains("BeginTransaction")));

    // Nested BEGIN -> TransactionError.
    assert!(matches!(
        engine.execute(&mut store, "BEGIN"),
        Err(GraphError::TransactionError(_))
    ));

    // Combining transaction clause with another clause -> Planning error.
    assert!(matches!(
        engine.execute(&mut store, "BEGIN MATCH (n) RETURN n"),
        Err(GraphError::Planning(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "COMMIT MATCH (n) RETURN n"),
        Err(GraphError::Planning(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "ROLLBACK MATCH (n) RETURN n"),
        Err(GraphError::Planning(_))
    ));

    let prof_rb = ok(engine.execute(&mut store, "PROFILE ROLLBACK"));
    assert!(!store.in_transaction());
    assert!(prof_rb
        .profile_plan()
        .is_some_and(|p| p.contains("RollbackTransaction")));
}

// ===========================================================================
// Part B.1 — Built-in Vector Similarity Functions
// ===========================================================================

#[test]
fn vector_similarity_functions_exact_null_zero_and_errors() {
    let engine = QueryEngine::new();
    let mut store = InMemoryGraphStore::new_in_memory();

    // Exact values + case-insensitivity + mixed Int/Float lists.
    let res = ok(engine.execute(
        &mut store,
        "RETURN cosineSimilarity([1, 0, 0], [1.0, 0.0, 0.0]) AS same, \
                COSINESIMILARITY([1, 0], [0, 1]) AS ortho, \
                cosineSimilarity([1, 2], [-1, -2]) AS opp, \
                cosineSimilarity([1, 2, 3], [4, 5, 6]) AS general, \
                euclideanDistance([0, 0], [3, 4]) AS dist, \
                EUCLIDEANDISTANCE([1.5, 2.5], [1.5, 2.5]) AS zero_dist, \
                dotProduct([1, 2, 3], [4, 5, 6]) AS dot, \
                DOTPRODUCT([1.5, -2], [2, 3.5]) AS mixed_dot",
    ));
    assert_eq!(res.rows.len(), 1);
    let r = &res.rows[0];
    assert_approx(&r[0], 1.0, 1e-12, "same");
    assert_approx(&r[1], 0.0, 1e-12, "ortho");
    assert_approx(&r[2], -1.0, 1e-12, "opp");
    let expected_cos = 32.0 / (14.0_f64.sqrt() * 77.0_f64.sqrt());
    assert_approx(&r[3], expected_cos, 1e-12, "general");
    assert_approx(&r[4], 5.0, 1e-12, "dist");
    assert_approx(&r[5], 0.0, 1e-12, "zero_dist");
    assert_approx(&r[6], 32.0, 1e-12, "dot");
    assert_approx(&r[7], -4.0, 1e-12, "mixed_dot");

    // Zero vectors in cosineSimilarity return 0.0 cleanly (never NaN).
    let zero_res = ok(engine.execute(
        &mut store,
        "RETURN cosineSimilarity([0, 0, 0], [1, 2, 3]) AS z1, \
                cosineSimilarity([1, 2], [0.0, 0.0]) AS z2, \
                cosineSimilarity([0, 0], [0, 0]) AS z3",
    ));
    assert_approx(&zero_res.rows[0][0], 0.0, 1e-12, "z1");
    assert_approx(&zero_res.rows[0][1], 0.0, 1e-12, "z2");
    assert_approx(&zero_res.rows[0][2], 0.0, 1e-12, "z3");

    // Null propagation.
    let null_res = ok(engine.execute(
        &mut store,
        "RETURN cosineSimilarity(null, [1, 2]) AS c1, \
                cosineSimilarity([1, 2], null) AS c2, \
                euclideanDistance(null, [1, 2]) AS e1, \
                euclideanDistance([1, 2], null) AS e2, \
                dotProduct(null, null) AS d1",
    ));
    for col in &null_res.rows[0] {
        assert_eq!(*col, EvalValue::null());
    }

    // Parameterized call.
    let mut params = QueryParams::new();
    params.insert(
        "q".to_owned(),
        PropertyValue::List(vec![PropertyValue::Float(1.0), PropertyValue::Float(0.0)]),
    );
    let param_res = ok(engine.execute_with_params(
        &mut store,
        "RETURN cosineSimilarity($q, [1, 1]) AS sim, dotProduct($q, [5, 9]) AS dp",
        &params,
    ));
    assert_approx(
        &param_res.rows[0][0],
        std::f64::consts::FRAC_1_SQRT_2,
        1e-12,
        "param sim",
    );
    assert_approx(&param_res.rows[0][1], 5.0, 1e-12, "param dp");

    // Error cases: dimension mismatch, empty list, non-numeric elements, non-list.
    for bad_query in [
        "RETURN cosineSimilarity([1, 2], [1, 2, 3])",
        "RETURN euclideanDistance([1, 2], [1])",
        "RETURN dotProduct([1, 2], [1, 2, 3])",
        "RETURN cosineSimilarity([], [])",
        "RETURN euclideanDistance([], [])",
        "RETURN dotProduct([], [])",
        "RETURN cosineSimilarity([1, 'bad'], [1, 2])",
        "RETURN euclideanDistance([1, null], [1, 2])",
        "RETURN dotProduct([true, 1], [1, 2])",
        "RETURN cosineSimilarity('not-a-list', [1, 2])",
    ] {
        let err = engine.execute(&mut store, bad_query);
        assert!(
            matches!(err, Err(GraphError::TypeError(_))),
            "expected TypeError for `{bad_query}`, got {err:?}"
        );
    }
}

// ===========================================================================
// Part B.2 — Built-in Exact k-NN Procedure (`CALL algo.knn`)
// ===========================================================================

#[test]
fn algo_knn_cosine_euclidean_params_null_label_where_and_graph_chaining() {
    let engine = QueryEngine::new();
    let mut store = InMemoryGraphStore::new_in_memory();

    ok(engine.execute(
        &mut store,
        "CREATE (a:Doc {name: 'Alpha', emb: [1.0, 0.0, 0.0]}), \
                (b:Doc {name: 'Beta',  emb: [0.9, 0.1, 0.0]}), \
                (c:Doc {name: 'Gamma', emb: [0.0, 1.0, 0.0]}), \
                (d:Doc {name: 'Delta', emb: [-1.0, 0.0, 0.0]}), \
                (e:Doc {name: 'NoEmb'}), \
                (f:Doc {name: 'WrongDim', emb: [1.0, 0.0]}), \
                (g:Doc {name: 'BadElem', emb: [1.0, 'x', 0.0]}), \
                (x:Other {name: 'External', emb: [0.99, 0.01, 0.0]}), \
                (f1:Person {name: 'AuthorA'}), \
                (f2:Person {name: 'AuthorB'}), \
                (a)-[:KNOWS]->(f1), \
                (b)-[:KNOWS]->(f2)",
    ));

    // 1. Default cosine metric (sorted descending by similarity), skipping missing/wrong-dim/bad-elem.
    let cos_res = ok(engine.execute(
        &mut store,
        "CALL algo.knn('Doc', 'emb', [1.0, 0.0, 0.0], 3) YIELD node, score \
         RETURN node.name AS name, score",
    ));
    assert_eq!(cos_res.rows.len(), 3);
    assert_eq!(cos_res.rows[0][0], EvalValue::from("Alpha"));
    assert_approx(&cos_res.rows[0][1], 1.0, 1e-12, "Alpha cos");
    assert_eq!(cos_res.rows[1][0], EvalValue::from("Beta"));
    let beta_cos = 0.9 / (0.82_f64.sqrt());
    assert_approx(&cos_res.rows[1][1], beta_cos, 1e-12, "Beta cos");
    assert_eq!(cos_res.rows[2][0], EvalValue::from("Gamma"));
    assert_approx(&cos_res.rows[2][1], 0.0, 1e-12, "Gamma cos");

    // 2. Explicit euclidean metric (sorted ascending by distance).
    let euc_res = ok(engine.execute(
        &mut store,
        "CALL algo.knn('Doc', 'emb', [1.0, 0.0, 0.0], 2, 'euclidean') YIELD node, score \
         RETURN node.name AS name, score",
    ));
    assert_eq!(euc_res.rows.len(), 2);
    assert_eq!(euc_res.rows[0][0], EvalValue::from("Alpha"));
    assert_approx(&euc_res.rows[0][1], 0.0, 1e-12, "Alpha euc");
    assert_eq!(euc_res.rows[1][0], EvalValue::from("Beta"));
    assert_approx(
        &euc_res.rows[1][1],
        (0.01_f64 + 0.01_f64).sqrt(),
        1e-12,
        "Beta euc",
    );

    // 3. $query parameter + label = null (scans all labels, so External [0.99, 0.01, 0] ranks #2!).
    let mut params = QueryParams::new();
    params.insert(
        "query".to_owned(),
        PropertyValue::List(vec![
            PropertyValue::Float(1.0),
            PropertyValue::Float(0.0),
            PropertyValue::Float(0.0),
        ]),
    );
    let all_res = ok(engine.execute_with_params(
        &mut store,
        "CALL algo.knn(null, 'emb', $query, 3, 'cosine') YIELD node, score \
         RETURN node.name AS name, score",
        &params,
    ));
    assert_eq!(all_res.rows.len(), 3);
    assert_eq!(all_res.rows[0][0], EvalValue::from("Alpha"));
    assert_eq!(all_res.rows[1][0], EvalValue::from("External"));
    assert_eq!(all_res.rows[2][0], EvalValue::from("Beta"));

    // 4. WHERE filtering on YIELD + chaining into graph traversal `MATCH (node)-[:KNOWS]->(f)`!
    let hybrid_res = ok(engine.execute_with_params(
        &mut store,
        "CALL algo.knn('Doc', 'emb', $query, 3, 'cosine') YIELD node, score \
         WHERE score > 0.5 \
         MATCH (node)-[:KNOWS]->(f:Person) \
         RETURN node.name AS doc, f.name AS author, score",
        &params,
    ));
    assert_eq!(hybrid_res.rows.len(), 2);
    assert_eq!(hybrid_res.rows[0][0], EvalValue::from("Alpha"));
    assert_eq!(hybrid_res.rows[0][1], EvalValue::from("AuthorA"));
    assert_eq!(hybrid_res.rows[1][0], EvalValue::from("Beta"));
    assert_eq!(hybrid_res.rows[1][1], EvalValue::from("AuthorB"));

    // 5. Standalone CALL without RETURN works directly.
    let standalone = ok(engine.execute(&mut store, "CALL algo.knn('Doc', 'emb', [1, 0, 0], 1)"));
    assert_eq!(
        standalone.columns,
        vec!["node".to_owned(), "score".to_owned()]
    );
    assert_eq!(standalone.rows.len(), 1);

    // 6. Error handling: unknown metric, non-positive k, invalid queryVector.
    assert!(matches!(
        engine.execute(
            &mut store,
            "CALL algo.knn('Doc', 'emb', [1, 0, 0], 2, 'manhattan')",
        ),
        Err(GraphError::Execution(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "CALL algo.knn('Doc', 'emb', [1, 0, 0], 0)"),
        Err(GraphError::Execution(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "CALL algo.knn('Doc', 'emb', [1, 0, 0], -5)"),
        Err(GraphError::Execution(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "CALL algo.knn('Doc', 'emb', [], 2)"),
        Err(GraphError::TypeError(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "CALL algo.knn('Doc', 'emb', 'not-a-vec', 2)"),
        Err(GraphError::TypeError(_))
    ));
}

// ===========================================================================
// Part D — PropertyIndexJoin, Batch UNWIND Fast Paths & Implicit WAL Tx
// ===========================================================================

#[test]
fn property_index_join_plans_and_executes_unwind_edge_batch_and_delete() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("phase8_index_join.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);
    let engine = QueryEngine::new();

    {
        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
        ok(engine.execute(&mut store, "CREATE INDEX FOR (p:Person) ON (p.uid)"));

        // 1. Batch node creation via `UNWIND $rows AS r CREATE (:Person ...)`
        let mut node_params = QueryParams::new();
        node_params.insert(
            "rows".to_owned(),
            PropertyValue::List(vec![
                PropertyValue::List(vec![
                    PropertyValue::Int(10),
                    PropertyValue::Int(25),
                    PropertyValue::String("Ankara".to_owned()),
                    PropertyValue::Float(91.5),
                ]),
                PropertyValue::List(vec![
                    PropertyValue::Int(20),
                    PropertyValue::Int(31),
                    PropertyValue::String("Istanbul".to_owned()),
                    PropertyValue::Float(88.0),
                ]),
                PropertyValue::List(vec![
                    PropertyValue::Int(30),
                    PropertyValue::Int(28),
                    PropertyValue::String("Izmir".to_owned()),
                    PropertyValue::Float(95.0),
                ]),
            ]),
        );
        let node_res = ok(engine.execute_with_params(
            &mut store,
            "UNWIND $rows AS r CREATE (:Person {uid: r[0], age: r[1], city: r[2], score: r[3]})",
            &node_params,
        ));
        assert_eq!(node_res.stats.nodes_created, 3);
        assert_eq!(store.node_count(), 3);

        // 2. EXPLAIN & execute edge batch via `PropertyIndexJoin` (zero CartesianProduct / LabelScan)
        let edge_cypher = "UNWIND $rows AS r MATCH (a:Person {uid: r[0]}), (b:Person {uid: r[1]}) CREATE (a)-[:KNOWS {since: r[2], weight: r[3]}]->(b)";
        let mut edge_params = QueryParams::new();
        edge_params.insert(
            "rows".to_owned(),
            PropertyValue::List(vec![
                PropertyValue::List(vec![
                    PropertyValue::Int(10),
                    PropertyValue::Int(20),
                    PropertyValue::Int(2021),
                    PropertyValue::Float(0.8),
                ]),
                PropertyValue::List(vec![
                    PropertyValue::Int(20),
                    PropertyValue::Int(30),
                    PropertyValue::Int(2023),
                    PropertyValue::Float(0.95),
                ]),
            ]),
        );

        let explain_text =
            ok(engine.explain_with_params(&store, edge_cypher, &edge_params)).explain();
        assert!(
            explain_text.contains("PropertyIndexJoin"),
            "expected PropertyIndexJoin in plan:\n{explain_text}"
        );
        assert!(
            !explain_text.contains("CartesianProduct"),
            "unexpected CartesianProduct in plan:\n{explain_text}"
        );
        assert!(
            !explain_text.contains("LabelScan"),
            "unexpected LabelScan in plan:\n{explain_text}"
        );

        let edge_res = ok(engine.execute_with_params(&mut store, edge_cypher, &edge_params));
        assert_eq!(edge_res.stats.edges_created, 2);
        assert_eq!(store.edge_count(), 2);

        // Verify created edge properties end-to-end.
        let check = ok(engine.execute(
            &mut store,
            "MATCH (a:Person {uid: 10})-[e:KNOWS]->(b:Person) RETURN b.uid, e.since, e.weight",
        ));
        assert_eq!(check.rows.len(), 1);
        assert_eq!(check.rows[0][0], EvalValue::from(20_i64));
        assert_eq!(check.rows[0][1], EvalValue::from(2021_i64));
        assert_approx(&check.rows[0][2], 0.8, 1e-12, "edge weight");

        // 3. UNWIND + DETACH DELETE uses PropertyIndexJoin as well.
        let del_cypher = "UNWIND $uids AS uid MATCH (p:Person {uid: uid}) DETACH DELETE p";
        let mut del_params = QueryParams::new();
        del_params.insert(
            "uids".to_owned(),
            PropertyValue::List(vec![PropertyValue::Int(30)]),
        );
        let del_explain = ok(engine.explain_with_params(&store, del_cypher, &del_params)).explain();
        assert!(
            del_explain.contains("PropertyIndexJoin"),
            "expected PropertyIndexJoin in delete plan:\n{del_explain}"
        );
        let del_res = ok(engine.execute_with_params(&mut store, del_cypher, &del_params));
        assert_eq!(del_res.stats.nodes_deleted, 1);
        assert_eq!(del_res.stats.edges_deleted, 1);
    }

    // 4. WAL reopen verifies batch nodes, batch edges, and delete all persisted cleanly.
    let reopened = ok(InMemoryGraphStore::open(cfg));
    assert_eq!(reopened.node_count(), 2);
    assert_eq!(reopened.edge_count(), 1);
    let check_after = ok(engine.execute(
        &mut { reopened },
        "MATCH (a:Person {uid: 10})-[e:KNOWS]->(b:Person) RETURN b.uid, e.since",
    ));
    assert_eq!(check_after.rows.len(), 1);
    assert_eq!(check_after.rows[0][0], EvalValue::from(20_i64));
    assert_eq!(check_after.rows[0][1], EvalValue::from(2021_i64));
}

#[test]
fn property_index_join_handles_nulls_non_scalars_limit_profile_multilabel_and_optional_match() {
    let engine = QueryEngine::new();
    let mut store = InMemoryGraphStore::new_in_memory();
    ok(engine.execute(&mut store, "CREATE INDEX FOR (p:Person) ON (p.uid)"));
    ok(engine.execute(
        &mut store,
        "CREATE (:Person:Vip {uid: 1, name: 'Alice', friend_uid: 2}), \
                (:Person {uid: 2, name: 'Bob', friend_uid: 99}), \
                (:Person {uid: 3, name: 'Cara'})",
    ));

    // 1. Null and non-scalar (Map) keys skip cleanly without throwing TypeError.
    let res = ok(engine.execute(
        &mut store,
        "UNWIND [null, {k: 1}, 1, 2] AS key \
         MATCH (p:Person {uid: key}) \
         RETURN p.name AS name",
    ));
    assert_eq!(
        res.rows,
        vec![vec![EvalValue::from("Alice")], vec![EvalValue::from("Bob")]]
    );

    // 2. LIMIT pushdown + PROFILE reports PropertyIndexJoin row count.
    let prof = ok(engine.profile(
        &mut store,
        "UNWIND [1, 2, 3] AS k MATCH (p:Person {uid: k}) RETURN p.uid LIMIT 2",
    ));
    assert_eq!(prof.rows.len(), 2);
    let prof_text = prof.profile.as_deref().unwrap_or("");
    assert!(
        prof_text.contains("PropertyIndexJoin") && prof_text.contains("rows=2"),
        "expected PropertyIndexJoin rows=2 in profile:\n{prof_text}"
    );

    // 3. Multi-label check still filters nodes missing the extra label (`:Vip`).
    let vip = ok(engine.execute(
        &mut store,
        "UNWIND [1, 2] AS k MATCH (p:Person:Vip {uid: k}) RETURN p.name",
    ));
    assert_eq!(vip.rows, vec![vec![EvalValue::from("Alice")]]);

    // 4. OPTIONAL MATCH with dynamic correlated index join.
    let opt = ok(engine.execute(
        &mut store,
        "MATCH (a:Person) WHERE a.uid IN [1, 2] \
         OPTIONAL MATCH (b:Person {uid: a.friend_uid}) \
         RETURN a.uid AS src, coalesce(b.name, 'none') AS friend \
         ORDER BY src",
    ));
    assert_eq!(
        opt.rows,
        vec![
            vec![EvalValue::from(1_i64), EvalValue::from("Bob")],
            vec![EvalValue::from(2_i64), EvalValue::from("none")],
        ]
    );
}

#[test]
fn implicit_wal_statement_transaction_persists_merge_and_rolls_back_on_error() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("phase8_implicit_tx.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);
    let engine = QueryEngine::new();

    {
        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
        ok(engine.execute(
            &mut store,
            "CREATE CONSTRAINT FOR (p:Person) REQUIRE p.uid IS UNIQUE",
        ));

        // 1. Multi-property MERGE ON CREATE executes atomically inside implicit WAL transaction.
        let merged = ok(engine.execute(
            &mut store,
            "MERGE (p:Person {uid: 1}) \
             ON CREATE SET p.age = 30, p.city = 'Ankara', p.score = 80.0 \
             ON MATCH SET p.score = 99.0 \
             RETURN p.uid, p.city, p.score",
        ));
        assert_eq!(merged.rows.len(), 1);
        assert!(!store.in_transaction());

        // 2. Failing mid-statement (second MERGE collides on unique uid or second CREATE violates constraint)
        // must roll back ALL mutations from the failing statement!
        let err = engine.execute(
            &mut store,
            "UNWIND [2, 1] AS u CREATE (:Person {uid: u, tag: 'should-rollback'})",
        );
        assert!(matches!(err, Err(GraphError::ConstraintViolation { .. })));
        assert!(!store.in_transaction());
        assert_eq!(store.node_count(), 1);

        // Also test multi-clause MERGE + CREATE failing mid-statement on unique constraint.
        let err2 = engine.execute(
            &mut store,
            "MERGE (a:Person {uid: 2}) ON CREATE SET a.city = 'Bursa' \
             CREATE (b:Person {uid: 1})",
        );
        assert!(matches!(err2, Err(GraphError::ConstraintViolation { .. })));
        assert!(!store.in_transaction());
        assert_eq!(store.node_count(), 1);
    }

    // 3. Reopening WAL confirms uid=1 survived with all properties and uid=2 never touched disk.
    let mut reopened = ok(InMemoryGraphStore::open(cfg));
    assert_eq!(reopened.node_count(), 1);
    let res = ok(engine.execute(
        &mut reopened,
        "MATCH (p:Person {uid: 1}) RETURN p.age, p.city, p.score",
    ));
    assert_eq!(
        res.rows,
        vec![vec![
            EvalValue::from(30_i64),
            EvalValue::from("Ankara"),
            EvalValue::from(80.0),
        ]]
    );
}

#[test]
fn phase9_unwind_param_elem_and_null_semantics() {
    let engine = QueryEngine::new();
    let mut store = InMemoryGraphStore::new_in_memory();
    let mut params = QueryParams::new();
    params.insert(
        "rows".to_owned(),
        PropertyValue::List(vec![
            PropertyValue::List(vec![
                PropertyValue::Int(10),
                PropertyValue::String("a".into()),
            ]),
            PropertyValue::Null,
            PropertyValue::List(vec![
                PropertyValue::Int(10),
                PropertyValue::String("a".into()),
            ]),
        ]),
    );

    let res = ok(engine.execute_with_params(
        &mut store,
        "UNWIND $rows AS r RETURN r, r[0] AS first, r[-1] AS last, r[99] AS oob",
        &params,
    ));
    assert_eq!(res.rows.len(), 3);
    assert_eq!(
        res.rows[0],
        vec![
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::Int(10),
                PropertyValue::String("a".into()),
            ])),
            EvalValue::from(10_i64),
            EvalValue::from("a"),
            EvalValue::null(),
        ]
    );
    assert_eq!(
        res.rows[1],
        vec![
            EvalValue::null(),
            EvalValue::null(),
            EvalValue::null(),
            EvalValue::null(),
        ]
    );

    // Property access and label check on ParamElem propagate Null cleanly and error on scalar/List.
    let prop_null = ok(engine.execute_with_params(
        &mut store,
        "UNWIND $rows AS r WITH r WHERE r IS NULL RETURN r.x AS prop, r:Person AS lbl",
        &params,
    ));
    assert_eq!(
        prop_null.rows,
        vec![vec![EvalValue::null(), EvalValue::null()]]
    );

    let prop_err = engine.execute_with_params(&mut store, "UNWIND $rows AS r RETURN r.x", &params);
    assert!(matches!(prop_err, Err(GraphError::TypeError(_))));
    let lbl_err =
        engine.execute_with_params(&mut store, "UNWIND $rows AS r RETURN r:Person", &params);
    assert!(matches!(lbl_err, Err(GraphError::TypeError(_))));

    let agg = ok(engine.execute_with_params(
        &mut store,
        "UNWIND $rows AS r RETURN count(r) AS c, count(DISTINCT r) AS dc",
        &params,
    ));
    assert_eq!(
        agg.rows,
        vec![vec![EvalValue::from(2_i64), EvalValue::from(1_i64)]]
    );
}

#[test]
fn phase9_streaming_create_op_batches_and_constraint_rollback() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("phase9_streaming_create.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);

    let engine = QueryEngine::new();
    let mut store = ok(InMemoryGraphStore::open(cfg));
    ok(engine.execute(
        &mut store,
        "CREATE CONSTRAINT FOR (p:Person) REQUIRE p.uid IS UNIQUE",
    ));

    let mut node_params = QueryParams::new();
    node_params.insert(
        "rows".to_owned(),
        PropertyValue::List(vec![
            PropertyValue::List(vec![
                PropertyValue::Int(1),
                PropertyValue::String("Ada".into()),
            ]),
            PropertyValue::List(vec![
                PropertyValue::Int(2),
                PropertyValue::String("Lin".into()),
            ]),
        ]),
    );
    let node_res = ok(engine.execute_with_params(
        &mut store,
        "UNWIND $rows AS r CREATE (:Person {uid: r[0], name: r[1]})",
        &node_params,
    ));
    assert_eq!(node_res.stats.nodes_created, 2);
    assert_eq!(store.node_count(), 2);

    let mut edge_params = QueryParams::new();
    edge_params.insert(
        "edges".to_owned(),
        PropertyValue::List(vec![PropertyValue::List(vec![
            PropertyValue::Int(1),
            PropertyValue::Int(2),
            PropertyValue::Float(0.75),
        ])]),
    );
    let edge_res = ok(engine.execute_with_params(
        &mut store,
        "UNWIND $edges AS r MATCH (a:Person {uid: r[0]}), (b:Person {uid: r[1]}) CREATE (a)-[:KNOWS {w: r[2]}]->(b)",
        &edge_params,
    ));
    assert_eq!(edge_res.stats.edges_created, 1);
    assert_eq!(store.edge_count(), 1);

    let mut bad_params = QueryParams::new();
    bad_params.insert(
        "rows".to_owned(),
        PropertyValue::List(vec![
            PropertyValue::List(vec![
                PropertyValue::Int(3),
                PropertyValue::String("New".into()),
            ]),
            PropertyValue::List(vec![
                PropertyValue::Int(1),
                PropertyValue::String("Dup".into()),
            ]),
        ]),
    );
    let err = engine.execute_with_params(
        &mut store,
        "UNWIND $rows AS r CREATE (:Person {uid: r[0], name: r[1]})",
        &bad_params,
    );
    assert!(matches!(err, Err(GraphError::ConstraintViolation { .. })));
    assert_eq!(store.node_count(), 2);
}

#[test]
fn phase9_plan_template_reuse_and_schema_version_invalidation() {
    let engine = QueryEngine::new();
    let mut store = InMemoryGraphStore::new_in_memory();
    let v0 = store.schema_version();
    ok(engine.execute(&mut store, "CREATE INDEX FOR (p:Person) ON (p.uid)"));
    let v1 = store.schema_version();
    assert!(v1 > v0);
    ok(engine.execute(&mut store, "CREATE RANGE INDEX FOR (p:Person) ON (p.age)"));
    let v2 = store.schema_version();
    assert!(v2 > v1);

    ok(engine.execute(
        &mut store,
        "CREATE (:Person {uid: 1, age: 20, name: 'Ada'}), (:Person {uid: 2, age: 30, name: 'Lin'})",
    ));

    let prepared = ok(engine.prepare("MATCH (p:Person {uid: $id}) RETURN p.name"));
    let tmpl = ok(engine.plan_template(&store, &prepared));
    let plan = match tmpl {
        Some(p) => p,
        None => panic!("expected templateable PropertyIndexSeek plan"),
    };

    let mut p1 = QueryParams::new();
    p1.insert("id".to_owned(), PropertyValue::Int(1));
    let r1 = ok(engine.execute_prepared_plan(&mut store, &prepared, &plan, &p1));
    assert_eq!(r1.rows, vec![vec![EvalValue::from("Ada")]]);

    let mut p2 = QueryParams::new();
    p2.insert("id".to_owned(), PropertyValue::Int(2));
    let r2 = ok(engine.execute_prepared_plan(&mut store, &prepared, &plan, &p2));
    assert_eq!(r2.rows, vec![vec![EvalValue::from("Lin")]]);

    let mut p_null = QueryParams::new();
    p_null.insert("id".to_owned(), PropertyValue::Null);
    let r_null = ok(engine.execute_prepared_plan(&mut store, &prepared, &plan, &p_null));
    assert!(r_null.rows.is_empty());

    let missing_err =
        engine.execute_prepared_plan(&mut store, &prepared, &plan, &QueryParams::new());
    assert!(matches!(missing_err, Err(GraphError::Execution(_))));

    // MERGE template reuse across different $uid values.
    let merge_prep =
        ok(engine
            .prepare("MERGE (p:Person {uid: $id}) ON CREATE SET p.name = 'New' RETURN p.name"));
    let merge_plan = match ok(engine.plan_template(&store, &merge_prep)) {
        Some(p) => p,
        None => panic!("expected templateable MERGE plan"),
    };
    let mut p3 = QueryParams::new();
    p3.insert("id".to_owned(), PropertyValue::Int(3));
    let r3 = ok(engine.execute_prepared_plan(&mut store, &merge_prep, &merge_plan, &p3));
    assert_eq!(r3.rows, vec![vec![EvalValue::from("New")]]);
    let r_hit = ok(engine.execute_prepared_plan(&mut store, &merge_prep, &merge_plan, &p1));
    assert_eq!(r_hit.rows, vec![vec![EvalValue::from("Ada")]]);

    // Parameterized LIMIT and parameterized range comparisons must return None from plan_template.
    let lim_prep = ok(engine.prepare("MATCH (p:Person) RETURN p.name LIMIT $n"));
    assert!(ok(engine.plan_template(&store, &lim_prep)).is_none());

    let range_prep = ok(engine.prepare("MATCH (p:Person) WHERE p.age >= $min RETURN p.name"));
    assert!(ok(engine.plan_template(&store, &range_prep)).is_none());

    ok(engine.execute(&mut store, "DROP INDEX FOR (p:Person) ON (p.uid)"));
    assert!(store.schema_version() > v2);
}
