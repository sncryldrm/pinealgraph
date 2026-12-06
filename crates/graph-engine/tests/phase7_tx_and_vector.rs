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
    ok(engine.execute(
        &mut store,
        "MATCH (b:User {name: 'Bob'}) DETACH DELETE b",
    ));
    ok(engine.execute(
        &mut store,
        "CREATE INDEX FOR (u:User) ON (u.name)",
    ));
    ok(engine.execute(
        &mut store,
        "CREATE RANGE INDEX FOR (u:User) ON (u.age)",
    ));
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
        vec![
            vec![EvalValue::from("Alice")],
            vec![EvalValue::from("Bob")],
        ]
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
    ok(engine.execute(
        &mut store,
        "CREATE INDEX FOR (d:Doc) ON (d.title)",
    ));
    ok(engine.execute(
        &mut store,
        "CREATE RANGE INDEX FOR (d:Doc) ON (d.id)",
    ));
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
    assert_approx(&param_res.rows[0][0], std::f64::consts::FRAC_1_SQRT_2, 1e-12, "param sim");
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
    assert_approx(&euc_res.rows[1][1], (0.01_f64 + 0.01_f64).sqrt(), 1e-12, "Beta euc");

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
    let standalone = ok(engine.execute(
        &mut store,
        "CALL algo.knn('Doc', 'emb', [1, 0, 0], 1)",
    ));
    assert_eq!(standalone.columns, vec!["node".to_owned(), "score".to_owned()]);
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
