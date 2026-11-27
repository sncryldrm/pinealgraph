//! Comprehensive Phase 5 tests covering:
//! - Part A: Zero-clone streaming push aggregation, `UNWIND` `early_limit` pushdown + lazy `range`,
//!   and per-execution regex caching.
//! - Part B: Parameterized queries (`$param`, index seeks, `SKIP`/`LIMIT`), `PROFILE`,
//!   `FOREACH`, `CALL { ... }` (correlated, uncorrelated, `UNION`, unit subquery),
//!   `SHOW INDEXES`/`LABELS`/`RELATIONSHIP TYPES`, `allShortestPaths`, Map Projection,
//!   `REDUCE`, power operator `^`, 4 new aggregations (`stDev`, `stDevP`, `percentileDisc`,
//!   `percentileCont`), and all 12 new built-in functions.

use graph_core::{GraphError, GraphStore, PropertyValue};
use graph_engine::{EvalValue, QueryEngine, QueryParams};
use graph_storage::InMemoryGraphStore;
use std::collections::BTreeMap;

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

#[test]
fn part_a_zero_clone_streaming_aggregation_and_new_aggregations() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // Build a graph resembling the `query_with_aggregation` benchmark shape.
    ok(engine.execute(
        &mut store,
        "CREATE
          (a1:Person {name: 'Ada', city: 'Istanbul', age: 30, score: 10.0}),
          (a2:Person {name: 'Ali', city: 'Istanbul', age: 30, score: 20.0}),
          (a3:Person {name: 'Aylin', city: 'Istanbul', age: 25, score: 30.0}),
          (a4:Person {name: 'Bora', city: 'Ankara', age: 30, score: 99.0}),
          (b1:Person {name: 'Cem', city: 'Izmir', age: 28, score: 10.0}),
          (b2:Person {name: 'Deniz', city: 'Izmir', age: 29, score: 20.0}),
          (b3:Person {name: 'Ece', city: 'Bursa', age: 31, score: 40.0, nickname: 'E'}),
          (a1)-[:KNOWS]->(b1),
          (a1)-[:KNOWS]->(b2),
          (a2)-[:KNOWS]->(b2),
          (a2)-[:KNOWS]->(b3),
          (a3)-[:KNOWS]->(b1),
          (a4)-[:KNOWS]->(b1)",
    ));

    // Benchmark-style streaming aggregation: WITH a.age AS age, count(b) AS deg, avg(b.score) AS avg_score ...
    let res = ok(engine.execute(
        &mut store,
        "MATCH (a:Person {city: 'Istanbul'})-[:KNOWS]->(b:Person)
         WITH a.age AS age, count(b) AS deg, avg(b.score) AS avg_score
         WHERE deg >= 2
         RETURN age, deg, avg_score
         ORDER BY deg DESC
         LIMIT 10",
    ));
    assert_eq!(res.columns, vec!["age", "deg", "avg_score"]);
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], EvalValue::from(30_i64));
    assert_eq!(res.rows[0][1], EvalValue::from(4_i64));
    // b1(10) + b2(20) + b2(20) + b3(40) = 90 / 4 = 22.5
    assert_approx(&res.rows[0][2], 22.5, 1e-9, "avg_score");

    // COUNT(b), COUNT(DISTINCT b), COUNT(r), COUNT(DISTINCT r), COUNT(b.nickname)
    let res_counts = ok(engine.execute(
        &mut store,
        "MATCH (a:Person {city: 'Istanbul'})-[r:KNOWS]->(b:Person)
         RETURN count(*) AS c_star,
                count(b) AS c_b,
                count(DISTINCT b) AS cd_b,
                count(DISTINCT r) AS cd_r,
                count(b.nickname) AS c_nick,
                count(DISTINCT b.city) AS cd_city",
    ));
    assert_eq!(res_counts.rows.len(), 1);
    assert_eq!(res_counts.rows[0][0], EvalValue::from(5_i64));
    assert_eq!(res_counts.rows[0][1], EvalValue::from(5_i64));
    assert_eq!(res_counts.rows[0][2], EvalValue::from(3_i64)); // b1, b2, b3
    assert_eq!(res_counts.rows[0][3], EvalValue::from(5_i64)); // 5 distinct edges
    assert_eq!(res_counts.rows[0][4], EvalValue::from(1_i64)); // only b3 has nickname
    assert_eq!(res_counts.rows[0][5], EvalValue::from(2_i64)); // Izmir, Bursa

    // Single-key GROUP BY node variable + String property + Multi-key GROUP BY
    let by_node = ok(engine.execute(
        &mut store,
        "MATCH (a:Person {city: 'Istanbul'})-[:KNOWS]->(b:Person)
         RETURN a, count(b) AS deg
         ORDER BY deg DESC, a.name ASC",
    ));
    assert_eq!(by_node.rows.len(), 3);
    assert_eq!(by_node.rows[0][1], EvalValue::from(2_i64));
    assert_eq!(by_node.rows[1][1], EvalValue::from(2_i64));
    assert_eq!(by_node.rows[2][1], EvalValue::from(1_i64));

    let by_str = ok(engine.execute(
        &mut store,
        "MATCH (p:Person) RETURN p.city AS city, count(p) AS n, min(p.score) AS lo, max(p.score) AS hi ORDER BY city",
    ));
    assert_eq!(by_str.rows.len(), 4);
    assert_eq!(by_str.rows[0][0], EvalValue::from("Ankara"));
    assert_eq!(by_str.rows[0][1], EvalValue::from(1_i64));
    assert_eq!(by_str.rows[2][0], EvalValue::from("Istanbul"));
    assert_eq!(by_str.rows[2][1], EvalValue::from(3_i64));
    assert_approx(&by_str.rows[2][2], 10.0, 1e-9, "min Istanbul");
    assert_approx(&by_str.rows[2][3], 30.0, 1e-9, "max Istanbul");

    // Int/Float equivalence in single-key GROUP BY (5 and 5.0 merge into one group)
    let mixed_num = ok(engine.execute(
        &mut store,
        "UNWIND [5, 5.0, 6] AS k RETURN k, count(*) AS cnt ORDER BY cnt DESC",
    ));
    assert_eq!(mixed_num.rows.len(), 2);
    assert_eq!(mixed_num.rows[0][1], EvalValue::from(2_i64));
    assert_eq!(mixed_num.rows[1][1], EvalValue::from(1_i64));

    // Multi-key GROUP BY
    let multi_key = ok(engine.execute(
        &mut store,
        "MATCH (p:Person) RETURN p.city AS c, p.age AS a, count(p) AS n ORDER BY n DESC, c ASC",
    ));
    assert_eq!(multi_key.rows[0][0], EvalValue::from("Istanbul"));
    assert_eq!(multi_key.rows[0][1], EvalValue::from(30_i64));
    assert_eq!(multi_key.rows[0][2], EvalValue::from(2_i64));

    // stDev, stDevP, percentileDisc, percentileCont on known dataset [2, 4, 4, 4, 5, 5, 7, 9]
    let stats = ok(engine.execute(
        &mut store,
        "UNWIND [2, 4, 4, 4, 5, 5, 7, 9] AS x
         RETURN stDev(x) AS sd,
                stDevP(x) AS sdp,
                percentileDisc(x, 0.5) AS pdisc50,
                percentileCont(x, 0.5) AS pcont50,
                percentileDisc(x, 0.0) AS pdisc0,
                percentileDisc(x, 1.0) AS pdisc100",
    ));
    assert_eq!(stats.rows.len(), 1);
    assert_approx(&stats.rows[0][0], (32.0_f64 / 7.0).sqrt(), 1e-9, "stDev");
    assert_approx(&stats.rows[0][1], 2.0, 1e-9, "stDevP");
    assert_eq!(stats.rows[0][2], EvalValue::from(4_i64)); // ceil(0.5*8)-1 = 3 -> 4
    assert_approx(&stats.rows[0][3], 4.5, 1e-9, "percentileCont 0.5"); // idx 3.5 -> (4+5)/2 = 4.5
    assert_eq!(stats.rows[0][4], EvalValue::from(2_i64));
    assert_eq!(stats.rows[0][5], EvalValue::from(9_i64));

    // Linear interpolation check on [10, 20, 30, 40]: p=0.25 -> 17.5, p=0.5 -> 25.0, p=0.75 -> 32.5
    let pct = ok(engine.execute(
        &mut store,
        "UNWIND [40, 10, 30, 20] AS x
         RETURN percentileDisc(x, 0.25) AS d25,
                percentileDisc(x, 0.5) AS d50,
                percentileDisc(x, 0.75) AS d75,
                percentileCont(x, 0.25) AS c25,
                percentileCont(x, 0.5) AS c50,
                percentileCont(x, 0.75) AS c75",
    ));
    assert_eq!(pct.rows[0][0], EvalValue::from(10_i64));
    assert_eq!(pct.rows[0][1], EvalValue::from(20_i64));
    assert_eq!(pct.rows[0][2], EvalValue::from(30_i64));
    assert_approx(&pct.rows[0][3], 17.5, 1e-9, "c25");
    assert_approx(&pct.rows[0][4], 25.0, 1e-9, "c50");
    assert_approx(&pct.rows[0][5], 32.5, 1e-9, "c75");

    // Edge cases: empty input & single-element stDev/stDevP == 0.0, empty percentiles == null
    let empty_agg = ok(engine.execute(
        &mut store,
        "MATCH (n:NonExistent)
         RETURN stDev(n.x) AS sd, stDevP(n.x) AS sdp,
                percentileDisc(n.x, 0.5) AS pd, percentileCont(n.x, 0.5) AS pc",
    ));
    assert_eq!(empty_agg.rows.len(), 1);
    assert_approx(&empty_agg.rows[0][0], 0.0, 1e-9, "empty stDev");
    assert_approx(&empty_agg.rows[0][1], 0.0, 1e-9, "empty stDevP");
    assert_eq!(empty_agg.rows[0][2], EvalValue::null());
    assert_eq!(empty_agg.rows[0][3], EvalValue::null());

    let single_agg = ok(engine.execute(
        &mut store,
        "UNWIND [42] AS x RETURN stDev(x) AS sd, stDevP(x) AS sdp, percentileCont(x, 0.5) AS pc",
    ));
    assert_approx(&single_agg.rows[0][0], 0.0, 1e-9, "single stDev");
    assert_approx(&single_agg.rows[0][1], 0.0, 1e-9, "single stDevP");
    assert_approx(&single_agg.rows[0][2], 42.0, 1e-9, "single percentileCont");

    // Out-of-range percentile rejected
    let bad_p = engine.execute(&mut store, "UNWIND [1, 2] AS x RETURN percentileCont(x, 1.5)");
    assert!(matches!(bad_p, Err(GraphError::Execution(_))));
}

#[test]
fn part_a_unwind_early_limit_pushdown_and_regex_cache() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // 1. Verify EXPLAIN shows `[limit=50]` pushed onto Unwind and exact results
    let q = "UNWIND range(1, 200) AS x
             RETURN x,
                    CASE
                      WHEN x % 15 = 0 THEN 'fb'
                      WHEN x % 3 = 0 THEN 'f'
                      WHEN x % 5 = 0 THEN 'b'
                      ELSE toString(x)
                    END AS tag
             LIMIT 50";
    let plan = ok(engine.explain(&store, q));
    let explained = plan.explain();
    assert!(
        explained.contains("Unwind range(1, 200) AS x [limit=50]"),
        "expected early_limit pushed onto Unwind, got:\n{explained}"
    );
    let res = ok(engine.execute(&mut store, q));
    assert_eq!(res.rows.len(), 50);
    assert_eq!(res.rows[0], vec![EvalValue::from(1_i64), EvalValue::from("1")]);
    assert_eq!(
        res.rows[14],
        vec![EvalValue::from(15_i64), EvalValue::from("fb")]
    );
    assert_eq!(
        res.rows[49],
        vec![EvalValue::from(50_i64), EvalValue::from("b")]
    );

    // 2. SKIP + LIMIT pushes skip+limit=15 onto Unwind
    let q_skip = "UNWIND range(1, 200) AS x RETURN x SKIP 5 LIMIT 10";
    let plan_skip = ok(engine.explain(&store, q_skip)).explain();
    assert!(
        plan_skip.contains("[limit=15]"),
        "expected [limit=15] on Unwind, got:\n{plan_skip}"
    );
    let res_skip = ok(engine.execute(&mut store, q_skip));
    assert_eq!(res_skip.rows.len(), 10);
    assert_eq!(res_skip.rows[0][0], EvalValue::from(6_i64));
    assert_eq!(res_skip.rows[9][0], EvalValue::from(15_i64));

    // 3. Safety negative tests: Sort and Distinct MUST block early_limit pushdown onto Unwind
    let plan_sort =
        ok(engine.explain(&store, "UNWIND range(1, 20) AS x RETURN x ORDER BY x DESC LIMIT 3"))
            .explain();
    assert!(
        !plan_sort.contains("Unwind range(1, 20) AS x [limit="),
        "Sort must block early_limit pushdown onto Unwind:\n{plan_sort}"
    );
    let res_sort = ok(engine.execute(
        &mut store,
        "UNWIND range(1, 20) AS x RETURN x ORDER BY x DESC LIMIT 3",
    ));
    assert_eq!(
        res_sort.rows,
        vec![
            vec![EvalValue::from(20_i64)],
            vec![EvalValue::from(19_i64)],
            vec![EvalValue::from(18_i64)],
        ]
    );

    let plan_dist = ok(engine.explain(
        &store,
        "UNWIND [1, 1, 1, 2, 3] AS x RETURN DISTINCT x LIMIT 2",
    ))
    .explain();
    assert!(
        !plan_dist.contains("[limit=2]"),
        "Distinct must block early_limit pushdown onto Unwind:\n{plan_dist}"
    );
    let res_dist = ok(engine.execute(
        &mut store,
        "UNWIND [1, 1, 1, 2, 3] AS x RETURN DISTINCT x LIMIT 2",
    ));
    assert_eq!(
        res_dist.rows,
        vec![vec![EvalValue::from(1_i64)], vec![EvalValue::from(2_i64)]]
    );

    // 4. Negative-step lazy range & null range
    let neg_range = ok(engine.execute(
        &mut store,
        "UNWIND range(10, 1, -3) AS x RETURN x LIMIT 3",
    ));
    assert_eq!(
        neg_range.rows,
        vec![
            vec![EvalValue::from(10_i64)],
            vec![EvalValue::from(7_i64)],
            vec![EvalValue::from(4_i64)],
        ]
    );
    let null_unwind = ok(engine.execute(&mut store, "UNWIND null AS x RETURN x"));
    assert!(null_unwind.rows.is_empty());

    // 5. Regex cache correctness across hundreds of rows + parameterized regex + invalid regex
    for i in 0..300_i64 {
        let name = if i % 10 == 0 {
            format!("Alpha_{i}")
        } else {
            format!("Beta_{i}")
        };
        let mut props = BTreeMap::new();
        props.insert("name".to_owned(), PropertyValue::String(name));
        ok(store.create_node(vec!["Item".to_owned()], props));
    }
    let rx_res = ok(engine.execute(
        &mut store,
        "MATCH (n:Item) WHERE n.name =~ '^Alpha_[0-9]+$' RETURN count(n) AS hits",
    ));
    assert_eq!(rx_res.rows[0][0], EvalValue::from(30_i64));

    let mut params = QueryParams::new();
    params.insert("pat".to_owned(), PropertyValue::from("^Alpha_1.*"));
    let rx_param = ok(engine.execute_with_params(
        &mut store,
        "MATCH (n:Item) WHERE n.name =~ $pat RETURN count(n) AS hits",
        &params,
    ));
    // Alpha_10, Alpha_100, 110, 120, 130, 140, 150, 160, 170, 180, 190 => 11 hits
    assert_eq!(rx_param.rows[0][0], EvalValue::from(11_i64));

    let bad_rx = engine.execute(
        &mut store,
        "MATCH (n:Item) WHERE n.name =~ '[unclosed' RETURN n",
    );
    assert!(matches!(bad_rx, Err(GraphError::Execution(_))));
}

#[test]
fn part_b_parameters_and_profile() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE INDEX FOR (p:Person) ON (p.uid)",
    ));
    for i in 1..=20_i64 {
        let mut p = QueryParams::new();
        p.insert("uid".to_owned(), PropertyValue::Int(i));
        p.insert("name".to_owned(), PropertyValue::from(format!("User{i}")));
        p.insert("age".to_owned(), PropertyValue::Int(20 + i));
        ok(engine.execute_with_params(
            &mut store,
            "CREATE (:Person {uid: $uid, name: $name, age: $age})",
            &p,
        ));
    }

    // 1. PropertyIndexSeek selected when $uid is provided at plan time
    let mut seek_params = QueryParams::new();
    seek_params.insert("uid".to_owned(), PropertyValue::Int(7));
    let seek_plan = ok(engine.explain_with_params(
        &store,
        "MATCH (p:Person {uid: $uid}) RETURN p.name AS name",
        &seek_params,
    ));
    let explained = seek_plan.explain();
    assert!(
        explained.contains("PropertyIndexSeek (p:Person {uid = 7})"),
        "expected PropertyIndexSeek with $uid folded, got:\n{explained}"
    );
    let seek_res = ok(engine.execute_with_params(
        &mut store,
        "MATCH (p:Person {uid: $uid}) RETURN p.name AS name",
        &seek_params,
    ));
    assert_eq!(seek_res.rows, vec![vec![EvalValue::from("User7")]]);
    assert!(seek_res.profile.is_none());

    // 2. SKIP $s LIMIT $l + WHERE filter with $min_age
    let mut page_params = QueryParams::new();
    page_params.insert("min_age".to_owned(), PropertyValue::Int(25));
    page_params.insert("s".to_owned(), PropertyValue::Int(2));
    page_params.insert("l".to_owned(), PropertyValue::Int(3));
    let paged = ok(engine.execute_with_params(
        &mut store,
        "MATCH (p:Person) WHERE p.age >= $min_age RETURN p.uid AS uid ORDER BY uid ASC SKIP $s LIMIT $l",
        &page_params,
    ));
    // Ages >= 25 => uids 5..=20; SKIP 2 LIMIT 3 => [7, 8, 9]
    assert_eq!(
        paged.rows,
        vec![
            vec![EvalValue::from(7_i64)],
            vec![EvalValue::from(8_i64)],
            vec![EvalValue::from(9_i64)],
        ]
    );

    // 3. Missing parameter error format
    let missing = engine.execute(
        &mut store,
        "MATCH (p:Person) WHERE p.uid = $missing_uid RETURN p",
    );
    match missing {
        Err(GraphError::Execution(msg)) => {
            assert!(
                msg.contains("missing query parameter: $missing_uid"),
                "unexpected missing parameter message: {msg}"
            );
        }
        other => panic!("expected Execution error for missing param, got {other:?}"),
    }

    // 4. PROFILE prefix returns normal rows + profile tree with rows & elapsed_us
    let prof_res = ok(engine.execute_with_params(
        &mut store,
        "PROFILE MATCH (p:Person) WHERE p.age >= $min_age RETURN p.name AS name ORDER BY name LIMIT $l",
        &page_params,
    ));
    assert_eq!(prof_res.rows.len(), 3);
    let prof_text = match prof_res.profile_plan() {
        Some(t) => t,
        None => panic!("expected Some(profile) for PROFILE query"),
    };
    assert!(prof_text.contains("SkipLimit"), "profile:\n{prof_text}");
    assert!(prof_text.contains("Sort"), "profile:\n{prof_text}");
    assert!(prof_text.contains("LabelScan"), "profile:\n{prof_text}");
    assert!(prof_text.contains("rows=20"), "profile:\n{prof_text}");
    assert!(prof_text.contains("rows=16"), "profile:\n{prof_text}");
    assert!(prof_text.contains("rows=3"), "profile:\n{prof_text}");
    assert!(prof_text.contains("elapsed_us="), "profile:\n{prof_text}");

    // 5. QueryEngine::profile() works without PROFILE prefix
    let direct_prof = ok(engine.profile(
        &mut store,
        "MATCH (p:Person) RETURN count(p) AS total",
    ));
    assert_eq!(direct_prof.rows, vec![vec![EvalValue::from(20_i64)]]);
    assert!(direct_prof
        .profile_plan()
        .is_some_and(|p| p.contains("Aggregate") && p.contains("rows=1")));
}

#[test]
fn part_b_foreach_call_subquery_and_show() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // 1. FOREACH with CREATE, nested FOREACH, MERGE, SET, REMOVE, and path entities
    let fe_res = ok(engine.execute(
        &mut store,
        "FOREACH (i IN [1, 2, 3] |
           CREATE (:Person {uid: i, name: 'P' + toString(i), tmp: 'remove_me'})
         )",
    ));
    assert_eq!(fe_res.stats.nodes_created, 3);

    // Nested FOREACH + MERGE + CREATE relationship + SET + REMOVE, passing outer rows downstream
    let fe_nested = ok(engine.execute(
        &mut store,
        "MATCH (p:Person)
         FOREACH (tag IN ['rust', 'graph'] |
           MERGE (t:Tag {name: tag})
           ON CREATE SET t.created = true
           ON MATCH SET t.reused = true
           CREATE (p)-[:TAGGED]->(t)
         )
         FOREACH (x IN [p] |
           SET x:Active
           REMOVE x.tmp
         )
         FOREACH (empty_item IN null | CREATE (:Ghost))
         RETURN p.uid AS uid
         ORDER BY uid ASC",
    ));
    assert_eq!(
        fe_nested.rows,
        vec![
            vec![EvalValue::from(1_i64)],
            vec![EvalValue::from(2_i64)],
            vec![EvalValue::from(3_i64)],
        ]
    );
    // Only 2 distinct :Tag nodes created by MERGE, 6 :TAGGED edges, 0 :Ghost nodes
    let tag_check = ok(engine.execute(
        &mut store,
        "MATCH (t:Tag) RETURN t.name AS n, t.created AS c, t.reused AS r ORDER BY n",
    ));
    assert_eq!(
        tag_check.rows,
        vec![
            vec![
                EvalValue::from("graph"),
                EvalValue::from(true),
                EvalValue::from(true),
            ],
            vec![
                EvalValue::from("rust"),
                EvalValue::from(true),
                EvalValue::from(true),
            ],
        ]
    );
    let ghost_check = ok(engine.execute(&mut store, "MATCH (g:Ghost) RETURN count(g)"));
    assert_eq!(ghost_check.rows[0][0], EvalValue::from(0_i64));
    let removed_check = ok(engine.execute(
        &mut store,
        "MATCH (p:Person:Active) WHERE p.tmp IS NULL RETURN count(p)",
    ));
    assert_eq!(removed_check.rows[0][0], EvalValue::from(3_i64));

    // Nested FOREACH inside FOREACH
    ok(engine.execute(
        &mut store,
        "FOREACH (a IN [1, 2] | FOREACH (b IN [10, 20] | CREATE (:Cell {a: a, b: b})))",
    ));
    let cells = ok(engine.execute(&mut store, "MATCH (c:Cell) RETURN count(c)"));
    assert_eq!(cells.rows[0][0], EvalValue::from(4_i64));

    // FOREACH on non-list errors cleanly
    let bad_fe = engine.execute(&mut store, "FOREACH (x IN 42 | CREATE (:Bad))");
    assert!(matches!(bad_fe, Err(GraphError::TypeError(_))));

    // 2. CALL { ... } subqueries
    // Add KNOWS edges: P1 -> P2, P1 -> P3, P2 -> P3 (P3 has 0 outgoing KNOWS)
    ok(engine.execute(
        &mut store,
        "MATCH (p1:Person {uid: 1}), (p2:Person {uid: 2}), (p3:Person {uid: 3})
         CREATE (p1)-[:KNOWS]->(p2), (p1)-[:KNOWS]->(p3), (p2)-[:KNOWS]->(p3)",
    ));

    // Correlated CALL with aggregation (P3 has 0 friends -> still emits 0!)
    let corr_agg = ok(engine.execute(
        &mut store,
        "MATCH (p:Person)
         CALL {
           WITH p
           MATCH (p)-[:KNOWS]->(f:Person)
           RETURN count(f) AS friends
         }
         RETURN p.name AS name, friends
         ORDER BY name ASC",
    ));
    assert_eq!(
        corr_agg.rows,
        vec![
            vec![EvalValue::from("P1"), EvalValue::from(2_i64)],
            vec![EvalValue::from("P2"), EvalValue::from(1_i64)],
            vec![EvalValue::from("P3"), EvalValue::from(0_i64)],
        ]
    );

    // Correlated CALL with UNION inside CALL
    let corr_union = ok(engine.execute(
        &mut store,
        "MATCH (p:Person {uid: 1})
         CALL {
           WITH p
           MATCH (p)-[:KNOWS]->(x:Person)
           RETURN x.name AS target
           UNION
           WITH p
           MATCH (p)-[:TAGGED]->(t:Tag)
           RETURN t.name AS target
         }
         RETURN p.name AS who, target
         ORDER BY target ASC",
    ));
    assert_eq!(
        corr_union.rows,
        vec![
            vec![EvalValue::from("P1"), EvalValue::from("P2")],
            vec![EvalValue::from("P1"), EvalValue::from("P3")],
            vec![EvalValue::from("P1"), EvalValue::from("graph")],
            vec![EvalValue::from("P1"), EvalValue::from("rust")],
        ]
    );

    // Uncorrelated CALL (standalone with UNION ALL)
    let uncorr = ok(engine.execute(
        &mut store,
        "CALL {
           RETURN 1 AS v
           UNION ALL
           RETURN 1 AS v
           UNION ALL
           RETURN 2 AS v
         }
         RETURN v ORDER BY v ASC",
    ));
    assert_eq!(
        uncorr.rows,
        vec![
            vec![EvalValue::from(1_i64)],
            vec![EvalValue::from(1_i64)],
            vec![EvalValue::from(2_i64)],
        ]
    );

    // Unit (side-effecting) correlated CALL passing outer rows through
    let unit_call = ok(engine.execute(
        &mut store,
        "MATCH (p:Person {uid: 3})
         CALL {
           WITH p
           SET p.visited_by_call = true
         }
         RETURN p.visited_by_call AS v",
    ));
    assert_eq!(unit_call.rows, vec![vec![EvalValue::from(true)]]);

    // 3. SHOW INDEXES, SHOW LABELS, SHOW RELATIONSHIP TYPES
    ok(engine.execute(&mut store, "CREATE INDEX FOR (p:Person) ON (p.uid)"));
    ok(engine.execute(&mut store, "CREATE INDEX FOR (t:Tag) ON (t.name)"));

    let show_idx = ok(engine.execute(&mut store, "SHOW INDEXES"));
    assert_eq!(show_idx.columns, vec!["label", "property"]);
    assert_eq!(
        show_idx.rows,
        vec![
            vec![EvalValue::from("Person"), EvalValue::from("uid")],
            vec![EvalValue::from("Tag"), EvalValue::from("name")],
        ]
    );

    let show_labels = ok(engine.execute(&mut store, "SHOW LABELS"));
    assert_eq!(show_labels.columns, vec!["label", "count"]);
    assert_eq!(
        show_labels.rows,
        vec![
            vec![EvalValue::from("Active"), EvalValue::from(3_i64)],
            vec![EvalValue::from("Cell"), EvalValue::from(4_i64)],
            vec![EvalValue::from("Person"), EvalValue::from(3_i64)],
            vec![EvalValue::from("Tag"), EvalValue::from(2_i64)],
        ]
    );

    let show_rels = ok(engine.execute(&mut store, "SHOW RELATIONSHIP TYPES"));
    assert_eq!(show_rels.columns, vec!["relationshipType", "count"]);
    assert_eq!(
        show_rels.rows,
        vec![
            vec![EvalValue::from("KNOWS"), EvalValue::from(3_i64)],
            vec![EvalValue::from("TAGGED"), EvalValue::from(6_i64)],
        ]
    );
}

#[test]
fn part_b_all_shortest_paths() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // Diamond graph:
    //   A -> B -> D (length 2)
    //   A -> C -> D (length 2)
    //   A -> E -> F -> D (length 3, must NOT be returned)
    //   Z (disconnected)
    ok(engine.execute(
        &mut store,
        "CREATE
          (a:N {name: 'A'}),
          (b:N {name: 'B'}),
          (c:N {name: 'C'}),
          (d:N {name: 'D'}),
          (e:N {name: 'E'}),
          (f:N {name: 'F'}),
          (z:N {name: 'Z'}),
          (a)-[:R {w: 1}]->(b),
          (b)-[:R {w: 1}]->(d),
          (a)-[:R {w: 1}]->(c),
          (c)-[:R {w: 1}]->(d),
          (a)-[:R {w: 1}]->(e),
          (e)-[:R {w: 1}]->(f),
          (f)-[:R {w: 1}]->(d)",
    ));

    let q = "MATCH (a:N {name: 'A'}), (d:N {name: 'D'}),
                   p = allShortestPaths((a)-[:R*1..5]->(d))
             RETURN [n IN nodes(p) | n.name] AS path_names, length(p) AS hops
             ORDER BY path_names ASC";
    let explained = ok(engine.explain(&store, q)).explain();
    assert!(
        explained.contains("AllShortestPaths"),
        "expected AllShortestPaths in EXPLAIN, got:\n{explained}"
    );

    let res = ok(engine.execute(&mut store, q));
    assert_eq!(res.rows.len(), 2);
    assert_eq!(
        res.rows[0][0],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::from("A"),
            PropertyValue::from("B"),
            PropertyValue::from("D"),
        ]))
    );
    assert_eq!(res.rows[0][1], EvalValue::from(2_i64));
    assert_eq!(
        res.rows[1][0],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::from("A"),
            PropertyValue::from("C"),
            PropertyValue::from("D"),
        ]))
    );
    assert_eq!(res.rows[1][1], EvalValue::from(2_i64));

    // Double diamond (D -> G -> I and D -> H -> I): 2 * 2 = 4 shortest paths of length 4 from A to I!
    ok(engine.execute(
        &mut store,
        "MATCH (d:N {name: 'D'})
         CREATE (g:N {name: 'G'}), (h:N {name: 'H'}), (i:N {name: 'I'}),
                (d)-[:R]->(g), (g)-[:R]->(i),
                (d)-[:R]->(h), (h)-[:R]->(i)",
    ));
    let four = ok(engine.execute(
        &mut store,
        "MATCH (a:N {name: 'A'}), (i:N {name: 'I'}),
               p = allShortestPaths((a)-[:R*1..6]->(i))
         RETURN [n IN nodes(p) | n.name] AS names, length(p) AS hops
         ORDER BY names ASC",
    ));
    assert_eq!(four.rows.len(), 4);
    for row in &four.rows {
        assert_eq!(row[1], EvalValue::from(4_i64));
    }

    // LIMIT works cleanly on allShortestPaths
    let limited = ok(engine.execute(
        &mut store,
        "MATCH (a:N {name: 'A'}), (i:N {name: 'I'}),
               p = allShortestPaths((a)-[:R*1..6]->(i))
         RETURN length(p) AS hops
         LIMIT 2",
    ));
    assert_eq!(limited.rows.len(), 2);

    // OPTIONAL MATCH allShortestPaths returns null when disconnected
    let opt = ok(engine.execute(
        &mut store,
        "MATCH (a:N {name: 'A'}), (z:N {name: 'Z'})
         OPTIONAL MATCH p = allShortestPaths((a)-[:R*1..5]->(z))
         RETURN p",
    ));
    assert_eq!(opt.rows, vec![vec![EvalValue::null()]]);
}

#[test]
fn part_b_map_projection_reduce_power_and_all_12_new_functions() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE (p:Person {name: 'Ada', age: 36, city: 'London'})-[r:WROTE {year: 1843, pages: 65}]->(b:Book {title: 'Notes'})",
    ));

    // 1. Map Projection on Node, Edge, Map, and Null
    let mp = ok(engine.execute(
        &mut store,
        "MATCH (p:Person)-[r:WROTE]->(b:Book)
         WITH p, r, {x: 1, y: 2} AS m, null AS nil
         RETURN p { .name, .missing, nextAge: p.age + 1 } AS proj_node,
                p { .*, age: 40 } AS proj_star,
                r { .year, dbl: r.pages * 2 } AS proj_edge,
                m { .x, z: 3 } AS proj_map,
                nil { .a } AS proj_null",
    ));
    assert_eq!(mp.rows.len(), 1);
    let expected_node = EvalValue::Map(BTreeMap::from([
        ("missing".to_owned(), EvalValue::null()),
        ("name".to_owned(), EvalValue::from("Ada")),
        ("nextAge".to_owned(), EvalValue::from(37_i64)),
    ]));
    assert_eq!(mp.rows[0][0], expected_node);

    let expected_star = EvalValue::Map(BTreeMap::from([
        ("age".to_owned(), EvalValue::from(40_i64)),
        ("city".to_owned(), EvalValue::from("London")),
        ("name".to_owned(), EvalValue::from("Ada")),
    ]));
    assert_eq!(mp.rows[0][1], expected_star);

    let expected_edge = EvalValue::Map(BTreeMap::from([
        ("dbl".to_owned(), EvalValue::from(130_i64)),
        ("year".to_owned(), EvalValue::from(1843_i64)),
    ]));
    assert_eq!(mp.rows[0][2], expected_edge);

    let expected_map = EvalValue::Map(BTreeMap::from([
        ("x".to_owned(), EvalValue::from(1_i64)),
        ("z".to_owned(), EvalValue::from(3_i64)),
    ]));
    assert_eq!(mp.rows[0][3], expected_map);
    assert_eq!(mp.rows[0][4], EvalValue::null());

    // 2. REDUCE
    let red = ok(engine.execute(
        &mut store,
        "MATCH path = (p:Person)-[:WROTE]->(b:Book)
         RETURN REDUCE(acc = 0, x IN [1, 2, 3, 4] | acc + x) AS sum_nums,
                REDUCE(acc = 10, x IN [] | acc + x) AS empty_list,
                REDUCE(acc = 0, x IN null | acc + x) AS null_list,
                REDUCE(s = '', n IN nodes(path) | s + coalesce(n.name, n.title) + ';') AS names",
    ));
    assert_eq!(red.rows[0][0], EvalValue::from(10_i64));
    assert_eq!(red.rows[0][1], EvalValue::from(10_i64));
    assert_eq!(red.rows[0][2], EvalValue::null());
    assert_eq!(red.rows[0][3], EvalValue::from("Ada;Notes;"));

    // 3. Power operator `^`
    let pow = ok(engine.execute(
        &mut store,
        "RETURN 2 ^ 3 AS p1,
                2 ^ -1 AS p2,
                -2 ^ 2 AS p3,
                (-2) ^ 2 AS p4,
                2 ^ 3 ^ 2 AS p5,
                9 ^ 0.5 AS p6,
                null ^ 2 AS p7,
                2 ^ null AS p8",
    ));
    assert_approx(&pow.rows[0][0], 8.0, 1e-9, "2^3");
    assert_approx(&pow.rows[0][1], 0.5, 1e-9, "2^-1");
    assert_approx(&pow.rows[0][2], -4.0, 1e-9, "-2^2");
    assert_approx(&pow.rows[0][3], 4.0, 1e-9, "(-2)^2");
    assert_approx(&pow.rows[0][4], 64.0, 1e-9, "2^3^2");
    assert_approx(&pow.rows[0][5], 3.0, 1e-9, "9^0.5");
    assert_eq!(pow.rows[0][6], EvalValue::null());
    assert_eq!(pow.rows[0][7], EvalValue::null());

    // 4. All 12 new built-in functions (case-insensitive)
    let math_fns = ok(engine.execute(
        &mut store,
        "RETURN e() AS v_e,
                PI() AS v_pi,
                log(e()) AS v_ln_e,
                LOG10(100) AS v_log10,
                exp(0) AS v_exp0,
                exp(1) AS v_exp1,
                sin(0) AS v_sin0,
                cos(0) AS v_cos0,
                tan(0) AS v_tan0,
                sin(pi() / 2) AS v_sin_half_pi,
                log(null) AS v_log_null",
    ));
    assert_approx(&math_fns.rows[0][0], std::f64::consts::E, 1e-12, "e()");
    assert_approx(&math_fns.rows[0][1], std::f64::consts::PI, 1e-12, "pi()");
    assert_approx(&math_fns.rows[0][2], 1.0, 1e-12, "log(e())");
    assert_approx(&math_fns.rows[0][3], 2.0, 1e-12, "log10(100)");
    assert_approx(&math_fns.rows[0][4], 1.0, 1e-12, "exp(0)");
    assert_approx(&math_fns.rows[0][5], std::f64::consts::E, 1e-12, "exp(1)");
    assert_approx(&math_fns.rows[0][6], 0.0, 1e-12, "sin(0)");
    assert_approx(&math_fns.rows[0][7], 1.0, 1e-12, "cos(0)");
    assert_approx(&math_fns.rows[0][8], 0.0, 1e-12, "tan(0)");
    assert_approx(&math_fns.rows[0][9], 1.0, 1e-12, "sin(pi()/2)");
    assert_eq!(math_fns.rows[0][10], EvalValue::null());

    let conv_fns = ok(engine.execute(
        &mut store,
        "RETURN toIntegerOrNull('42') AS i1,
                toIntegerOrNull('bad') AS i2,
                toIntegerOrNull([1, 2]) AS i3,
                toFloatOrNull('3.5') AS f1,
                toFloatOrNull('nope') AS f2,
                toFloatOrNull({a: 1}) AS f3,
                toBooleanOrNull('TRUE') AS b1,
                toBooleanOrNull('false') AS b2,
                toBooleanOrNull('maybe') AS b3,
                toBooleanOrNull([1]) AS b4",
    ));
    assert_eq!(conv_fns.rows[0][0], EvalValue::from(42_i64));
    assert_eq!(conv_fns.rows[0][1], EvalValue::null());
    assert_eq!(conv_fns.rows[0][2], EvalValue::null());
    assert_approx(&conv_fns.rows[0][3], 3.5, 1e-12, "toFloatOrNull('3.5')");
    assert_eq!(conv_fns.rows[0][4], EvalValue::null());
    assert_eq!(conv_fns.rows[0][5], EvalValue::null());
    assert_eq!(conv_fns.rows[0][6], EvalValue::from(true));
    assert_eq!(conv_fns.rows[0][7], EvalValue::from(false));
    assert_eq!(conv_fns.rows[0][8], EvalValue::null());
    assert_eq!(conv_fns.rows[0][9], EvalValue::null());

    let empty_fns = ok(engine.execute(
        &mut store,
        "RETURN isEmpty([]) AS e_list_t,
                isEmpty([1]) AS e_list_f,
                isEmpty('') AS e_str_t,
                isEmpty('hi') AS e_str_f,
                isEmpty({}) AS e_map_t,
                isEmpty({k: 1}) AS e_map_f,
                isEmpty(null) AS e_null",
    ));
    assert_eq!(empty_fns.rows[0][0], EvalValue::from(true));
    assert_eq!(empty_fns.rows[0][1], EvalValue::from(false));
    assert_eq!(empty_fns.rows[0][2], EvalValue::from(true));
    assert_eq!(empty_fns.rows[0][3], EvalValue::from(false));
    assert_eq!(empty_fns.rows[0][4], EvalValue::from(true));
    assert_eq!(empty_fns.rows[0][5], EvalValue::from(false));
    assert_eq!(empty_fns.rows[0][6], EvalValue::null());

    let bad_empty = engine.execute(&mut store, "RETURN isEmpty(123)");
    assert!(matches!(bad_empty, Err(GraphError::TypeError(_))));
}
