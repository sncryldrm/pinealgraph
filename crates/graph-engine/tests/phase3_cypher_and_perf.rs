//! Comprehensive Phase 3 tests covering:
//! - Part A: Filter fusion into Expand/VarLengthExpand, LIMIT early-stop pushdown,
//!   streaming scan termination (verified via atomic visit counters), and correctness parity.
//! - Part B: Every Phase 3 Cypher clause, expression, operator, aggregation, and built-in function.

use graph_core::{
    AdjEntry, Direction, Edge, EdgeId, GraphError, GraphStore, Node, NodeId, PropertyMap,
    PropertyValue, Result,
};
use graph_engine::{EvalValue, QueryEngine};
use graph_storage::InMemoryGraphStore;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};

fn ok<T, E: std::fmt::Display>(res: std::result::Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// Transparent `GraphStore` wrapper counting label/node/neighbor visits via lock-free atomics
/// so tests can prove `LIMIT` early-stop actually terminates scans early.
#[derive(Debug)]
struct CountingStore {
    inner: InMemoryGraphStore,
    node_visits: AtomicUsize,
    label_visits: AtomicUsize,
    neighbor_visits: AtomicUsize,
}

impl CountingStore {
    fn new(inner: InMemoryGraphStore) -> Self {
        Self {
            inner,
            node_visits: AtomicUsize::new(0),
            label_visits: AtomicUsize::new(0),
            neighbor_visits: AtomicUsize::new(0),
        }
    }

    fn reset_counts(&self) {
        self.node_visits.store(0, Ordering::Relaxed);
        self.label_visits.store(0, Ordering::Relaxed);
        self.neighbor_visits.store(0, Ordering::Relaxed);
    }

    fn label_visits(&self) -> usize {
        self.label_visits.load(Ordering::Relaxed)
    }

    fn neighbor_visits(&self) -> usize {
        self.neighbor_visits.load(Ordering::Relaxed)
    }
}

impl GraphStore for CountingStore {
    fn get_node(&self, id: NodeId) -> Option<&Node> {
        self.inner.get_node(id)
    }
    fn get_edge(&self, id: EdgeId) -> Option<&Edge> {
        self.inner.get_edge(id)
    }
    fn node_count(&self) -> usize {
        self.inner.node_count()
    }
    fn edge_count(&self) -> usize {
        self.inner.edge_count()
    }
    fn label_count(&self, label: &str) -> usize {
        self.inner.label_count(label)
    }
    fn degree(&self, node: NodeId, direction: Direction) -> usize {
        self.inner.degree(node, direction)
    }
    fn all_node_ids(&self) -> Vec<NodeId> {
        self.inner.all_node_ids()
    }
    fn all_edge_ids(&self) -> Vec<EdgeId> {
        self.inner.all_edge_ids()
    }
    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        self.inner.nodes_by_label(label)
    }
    fn neighbors(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
    ) -> Vec<AdjEntry> {
        self.inner.neighbors(node, direction, rel_type)
    }
    fn for_each_node_id(&self, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        self.inner.for_each_node_id(&mut |id| {
            self.node_visits.fetch_add(1, Ordering::Relaxed);
            f(id)
        });
    }
    fn for_each_node_with_label(&self, label: &str, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        self.inner.for_each_node_with_label(label, &mut |id| {
            self.label_visits.fetch_add(1, Ordering::Relaxed);
            f(id)
        });
    }
    fn for_each_neighbor(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
        f: &mut dyn FnMut(AdjEntry) -> ControlFlow<()>,
    ) {
        self.inner
            .for_each_neighbor(node, direction, rel_type, &mut |entry| {
                self.neighbor_visits.fetch_add(1, Ordering::Relaxed);
                f(entry)
            });
    }
    fn has_property_index(&self, label: &str, key: &str) -> bool {
        self.inner.has_property_index(label, key)
    }
    fn create_property_index(&mut self, label: &str, key: &str) -> Result<()> {
        self.inner.create_property_index(label, key);
        Ok(())
    }
    fn drop_property_index(&mut self, label: &str, key: &str) -> Result<bool> {
        Ok(self.inner.drop_property_index(label, key))
    }
    fn for_each_node_by_property(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        self.inner
            .for_each_node_by_property(label, key, value, &mut |id| f(id));
    }
    fn create_node(&mut self, labels: Vec<String>, properties: PropertyMap) -> Result<NodeId> {
        self.inner.create_node(labels, properties)
    }
    fn create_edge(
        &mut self,
        src: NodeId,
        dst: NodeId,
        rel_type: String,
        properties: PropertyMap,
    ) -> Result<EdgeId> {
        self.inner.create_edge(src, dst, rel_type, properties)
    }
    fn set_node_property(&mut self, id: NodeId, key: String, value: PropertyValue) -> Result<()> {
        self.inner.set_node_property(id, key, value)
    }
    fn remove_node_property(&mut self, id: NodeId, key: &str) -> Result<()> {
        self.inner.remove_node_property(id, key)
    }
    fn add_node_label(&mut self, id: NodeId, label: String) -> Result<()> {
        self.inner.add_node_label(id, label)
    }
    fn remove_node_label(&mut self, id: NodeId, label: &str) -> Result<()> {
        self.inner.remove_node_label(id, label)
    }
    fn set_edge_property(&mut self, id: EdgeId, key: String, value: PropertyValue) -> Result<()> {
        self.inner.set_edge_property(id, key, value)
    }
    fn remove_edge_property(&mut self, id: EdgeId, key: &str) -> Result<()> {
        self.inner.remove_edge_property(id, key)
    }
    fn delete_edge(&mut self, id: EdgeId) -> Result<()> {
        self.inner.delete_edge(id)
    }
    fn delete_node(&mut self, id: NodeId) -> Result<()> {
        self.inner.delete_node(id)
    }
    fn detach_delete_node(&mut self, id: NodeId) -> Result<()> {
        self.inner.detach_delete_node(id)
    }
}

fn build_perf_graph(num_nodes: usize) -> InMemoryGraphStore {
    let mut store = InMemoryGraphStore::new_in_memory();
    let cities = ["Istanbul", "Ankara", "Izmir", "Bursa"];
    let mut ids = Vec::with_capacity(num_nodes);

    for i in 0..num_nodes {
        let mut props = PropertyMap::new();
        props.insert("uid".to_owned(), PropertyValue::from(i as i64));
        props.insert(
            "city".to_owned(),
            PropertyValue::from(cities[i % cities.len()]),
        );
        props.insert(
            "age".to_owned(),
            PropertyValue::from(20_i64 + (i % 40) as i64),
        );
        props.insert(
            "score".to_owned(),
            PropertyValue::from(40.0 + ((i * 7) % 60) as f64),
        );
        ids.push(ok(store.create_node(vec!["Person".to_owned()], props)));
    }

    for i in 0..num_nodes {
        for hop in 1..=5 {
            let dst = (i + hop * 3) % num_nodes;
            ok(store.create_edge(ids[i], ids[dst], "KNOWS".to_owned(), PropertyMap::new()));
        }
    }
    store
}

#[test]
fn part_a_filter_fusion_and_limit_early_stop_pushdown() {
    let mut store = CountingStore::new(build_perf_graph(1_000));
    let engine = QueryEngine::new();

    let unlimited_q = "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = 'Istanbul' AND a.age >= 30 AND b.score >= 70.0 RETURN a.uid, b.uid";
    let limited_q = "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = 'Istanbul' AND a.age >= 30 AND b.score >= 70.0 RETURN a.uid, b.uid LIMIT 10";
    let skip_limit_q = "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = 'Istanbul' AND a.age >= 30 AND b.score >= 70.0 RETURN a.uid, b.uid SKIP 5 LIMIT 10";
    let zero_limit_q = "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.city = 'Istanbul' AND a.age >= 30 AND b.score >= 70.0 RETURN a.uid, b.uid LIMIT 0";

    // 1. EXPLAIN must show fused post_filter and pushed early_limit on Expand.
    let plan = ok(engine.explain(&store, limited_q));
    let txt = plan.explain();
    assert!(
        txt.contains("Expand (a)-[:KNOWS]->(b:Person)"),
        "expected Expand in plan:\n{txt}"
    );
    assert!(
        txt.contains("[filter=") && txt.contains("b.score >= 70"),
        "expected fused post_filter on Expand:\n{txt}"
    );
    assert!(
        txt.contains("[limit=10]"),
        "expected pushed early_limit=10 on Expand:\n{txt}"
    );

    // 2. Results with LIMIT 10 and SKIP 5 LIMIT 10 must match unlimited sliced results identically.
    let full_res = ok(engine.execute(&mut store, unlimited_q));
    assert!(full_res.rows.len() > 100);

    store.reset_counts();
    let lim_res = ok(engine.execute(&mut store, limited_q));
    let visited_for_limit10 = store.label_visits();
    let neighbor_visits_limit10 = store.neighbor_visits();
    assert_eq!(lim_res.rows.len(), 10);
    assert_eq!(lim_res.rows, full_res.rows[..10]);
    // Early-stop MUST stop scanning well before all 1,000 Person nodes!
    assert!(
        visited_for_limit10 < 200,
        "expected early-stop to scan < 200 of 1,000 nodes, actually scanned {visited_for_limit10}"
    );
    assert!(
        neighbor_visits_limit10 < 100,
        "expected early-stop to inspect < 100 neighbors, actually inspected {neighbor_visits_limit10}"
    );

    // 3. SKIP 5 LIMIT 10 pushes limit=15 and matches slice [5..15].
    let skip_plan = ok(engine.explain(&store, skip_limit_q));
    assert!(
        skip_plan.explain().contains("[limit=15]"),
        "expected limit=15 for SKIP 5 LIMIT 10:\n{}",
        skip_plan.explain()
    );
    store.reset_counts();
    let skip_res = ok(engine.execute(&mut store, skip_limit_q));
    assert_eq!(skip_res.rows, full_res.rows[5..15]);
    assert!(store.label_visits() < 250);

    // 4. LIMIT 0 touches 0 nodes!
    store.reset_counts();
    let zero_res = ok(engine.execute(&mut store, zero_limit_q));
    assert!(zero_res.rows.is_empty());
    assert_eq!(store.label_visits(), 0);

    // 5. Leaf LabelScan with LIMIT 5 visits exactly 5 nodes.
    let leaf_q = "MATCH (a:Person) RETURN a.uid LIMIT 5";
    let leaf_plan = ok(engine.explain(&store, leaf_q));
    assert!(leaf_plan
        .explain()
        .contains("LabelScan (a:Person) [limit=5]"));
    store.reset_counts();
    let leaf_res = ok(engine.execute(&mut store, leaf_q));
    assert_eq!(leaf_res.rows.len(), 5);
    assert_eq!(store.label_visits(), 5);

    // 6. ORDER BY / DISTINCT must NEVER push early_limit below Sort or Distinct!
    let sorted_q = "MATCH (a:Person) RETURN a.uid AS uid ORDER BY uid DESC LIMIT 5";
    let sorted_plan = ok(engine.explain(&store, sorted_q));
    let sorted_txt = sorted_plan.explain();
    assert!(
        !sorted_txt.contains("LabelScan (a:Person) [limit="),
        "must NOT push limit below Sort:\n{sorted_txt}"
    );
    let sorted_res = ok(engine.execute(&mut store, sorted_q));
    assert_eq!(
        sorted_res.rows,
        vec![
            vec![EvalValue::from(999_i64)],
            vec![EvalValue::from(998_i64)],
            vec![EvalValue::from(997_i64)],
            vec![EvalValue::from(996_i64)],
            vec![EvalValue::from(995_i64)],
        ]
    );

    let distinct_q = "MATCH (a:Person) RETURN DISTINCT a.city AS city LIMIT 4";
    let distinct_plan = ok(engine.explain(&store, distinct_q));
    assert!(
        !distinct_plan.explain().contains("[limit="),
        "must NOT push limit below Distinct:\n{}",
        distinct_plan.explain()
    );
    let distinct_res = ok(engine.execute(&mut store, distinct_q));
    assert_eq!(distinct_res.rows.len(), 4);

    // 7. VarLengthExpand with post_filter + LIMIT 5 matches unlimited prefix.
    let vl_full = ok(engine.execute(
        &mut store,
        "MATCH (a:Person {uid: 0})-[:KNOWS*1..2]->(b:Person) WHERE b.score >= 70.0 RETURN b.uid",
    ));
    let vl_lim_q = "MATCH (a:Person {uid: 0})-[:KNOWS*1..2]->(b:Person) WHERE b.score >= 70.0 RETURN b.uid LIMIT 5";
    let vl_plan = ok(engine.explain(&store, vl_lim_q));
    let vl_txt = vl_plan.explain();
    assert!(
        vl_txt.contains("VarLengthExpand")
            && vl_txt.contains("[filter=")
            && vl_txt.contains("[limit=5]")
    );
    let vl_lim = ok(engine.execute(&mut store, vl_lim_q));
    assert_eq!(vl_lim.rows.len(), 5);
    assert_eq!(vl_lim.rows, vl_full.rows[..5]);
}

#[test]
fn part_b_optional_match_with_unwind_and_return_star() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        r#"
        CREATE
            (a:Person {name: 'Alice', age: 30, city: 'Istanbul'}),
            (b:Person {name: 'Bob', age: 25, city: 'Ankara'}),
            (c:Person {name: 'Carol', age: 35, city: 'Istanbul'}),
            (d:Person {name: 'Dave', age: 22, city: 'Izmir'}),
            (a)-[:KNOWS]->(b),
            (a)-[:KNOWS]->(c),
            (b)-[:KNOWS]->(c)
        "#,
    ));

    // OPTIONAL MATCH: Dave has no outgoing KNOWS -> padded with null!
    let opt = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person)
        OPTIONAL MATCH (a)-[r:KNOWS]->(b:Person)
        RETURN a.name AS src, b.name AS dst, type(r) AS rel
        ORDER BY src ASC, dst ASC
        "#,
    ));
    assert_eq!(
        opt.rows,
        vec![
            vec![
                EvalValue::from("Alice"),
                EvalValue::from("Bob"),
                EvalValue::from("KNOWS")
            ],
            vec![
                EvalValue::from("Alice"),
                EvalValue::from("Carol"),
                EvalValue::from("KNOWS")
            ],
            vec![
                EvalValue::from("Bob"),
                EvalValue::from("Carol"),
                EvalValue::from("KNOWS")
            ],
            vec![
                EvalValue::from("Carol"),
                EvalValue::null(),
                EvalValue::null()
            ],
            vec![
                EvalValue::from("Dave"),
                EvalValue::null(),
                EvalValue::null()
            ],
        ]
    );

    // OPTIONAL MATCH with WHERE predicate failing -> preserves outer row with nulls.
    let opt_where = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {name: 'Bob'})
        OPTIONAL MATCH (a)-[:KNOWS]->(b:Person) WHERE b.age > 99
        RETURN a.name, b.name
        "#,
    ));
    assert_eq!(
        opt_where.rows,
        vec![vec![EvalValue::from("Bob"), EvalValue::null()]]
    );

    // Standalone OPTIONAL MATCH over empty label -> 1 null row.
    let standalone_opt = ok(engine.execute(&mut store, "OPTIONAL MATCH (x:NonExistent) RETURN x"));
    assert_eq!(standalone_opt.rows, vec![vec![EvalValue::null()]]);

    // WITH + aggregation + WHERE + ORDER BY + entity binding preservation across WITH!
    let with_agg = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person)-[:KNOWS]->(b:Person)
        WITH a, count(b) AS out_deg
        WHERE out_deg >= 2
        SET a.hub = true
        RETURN a.name AS name, out_deg, a.hub AS hub
        "#,
    ));
    assert_eq!(
        with_agg.rows,
        vec![vec![
            EvalValue::from("Alice"),
            EvalValue::from(2_i64),
            EvalValue::from(true),
        ]]
    );

    // WITH DISTINCT + ORDER BY + SKIP + LIMIT + chained MATCH using preserved node binding.
    let with_pipe = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person)
        WITH a ORDER BY a.age DESC LIMIT 2
        MATCH (a)-[:KNOWS]->(b:Person)
        RETURN a.name AS older, b.name AS friend
        ORDER BY older ASC, friend ASC
        "#,
    ));
    // Top 2 oldest: Carol(35, 0 outgoing), Alice(30, -> Bob, Carol).
    assert_eq!(
        with_pipe.rows,
        vec![
            vec![EvalValue::from("Alice"), EvalValue::from("Bob")],
            vec![EvalValue::from("Alice"), EvalValue::from("Carol")],
        ]
    );

    // WITH * and RETURN *
    let with_star = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {name: 'Dave'})
        WITH *, a.age + 8 AS future_age
        RETURN a.name, future_age
        "#,
    ));
    assert_eq!(
        with_star.rows,
        vec![vec![EvalValue::from("Dave"), EvalValue::from(30_i64)]]
    );

    let ret_star = ok(engine.execute(
        &mut store,
        "MATCH (a:Person {name: 'Bob'})-[r:KNOWS]->(b:Person) RETURN *",
    ));
    assert_eq!(ret_star.columns, vec!["a", "b", "r"]);
    assert_eq!(ret_star.rows.len(), 1);
    assert!(ret_star.rows[0][0].as_node().is_some());
    assert!(ret_star.rows[0][1].as_node().is_some());
    assert!(ret_star.rows[0][2].as_edge().is_some());

    // UNWIND list, empty list, null, scalar, and map objects into CREATE!
    let unwind_list = ok(engine.execute(&mut store, "UNWIND [10, 20, 30] AS n RETURN n"));
    assert_eq!(
        unwind_list.rows,
        vec![
            vec![EvalValue::from(10_i64)],
            vec![EvalValue::from(20_i64)],
            vec![EvalValue::from(30_i64)],
        ]
    );
    assert!(ok(engine.execute(&mut store, "UNWIND [] AS x RETURN x"))
        .rows
        .is_empty());
    assert!(ok(engine.execute(&mut store, "UNWIND null AS x RETURN x"))
        .rows
        .is_empty());
    assert_eq!(
        ok(engine.execute(&mut store, "UNWIND 99 AS x RETURN x")).rows,
        vec![vec![EvalValue::from(99_i64)]]
    );

    let unwind_create = ok(engine.execute(
        &mut store,
        "UNWIND [{k: 'alpha', v: 1}, {k: 'beta', v: 2}] AS item CREATE (t:Tag {name: item.k, val: item.v}) RETURN t.name, t.val",
    ));
    assert_eq!(unwind_create.stats.nodes_created, 2);
    assert_eq!(
        unwind_create.rows,
        vec![
            vec![EvalValue::from("alpha"), EvalValue::from(1_i64)],
            vec![EvalValue::from("beta"), EvalValue::from(2_i64)],
        ]
    );
}

#[test]
fn part_b_merge_remove_set_maps_union_explain_and_indexes() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // MERGE single node: 1st execution triggers ON CREATE SET; 2nd triggers ON MATCH SET.
    let m_first = ok(engine.execute(
        &mut store,
        r#"
        MERGE (s:Seed {name: 'Alpha'})
        ON CREATE SET s.hits = 1, s.state = 'created'
        ON MATCH SET s.hits = s.hits + 1, s.state = 'matched'
        RETURN s.name, s.hits, s.state
        "#,
    ));
    assert_eq!(m_first.stats.nodes_created, 1);
    assert_eq!(
        m_first.rows,
        vec![vec![
            EvalValue::from("Alpha"),
            EvalValue::from(1_i64),
            EvalValue::from("created"),
        ]]
    );

    let m_second = ok(engine.execute(
        &mut store,
        r#"
        MERGE (s:Seed {name: 'Alpha'})
        ON CREATE SET s.hits = 1, s.state = 'created'
        ON MATCH SET s.hits = s.hits + 1, s.state = 'matched'
        RETURN s.name, s.hits, s.state
        "#,
    ));
    assert_eq!(m_second.stats.nodes_created, 0);
    assert_eq!(
        m_second.rows,
        vec![vec![
            EvalValue::from("Alpha"),
            EvalValue::from(2_i64),
            EvalValue::from("matched"),
        ]]
    );

    // MERGE with UNWIND sequential visibility: 2nd 'Rust' sees node created by 1st 'Rust'.
    let m1 = ok(engine.execute(
        &mut store,
        r#"
        UNWIND ['Rust', 'Rust', 'Cypher'] AS lang
        MERGE (t:Tech {name: lang})
        ON CREATE SET t.hits = 1, t.status = 'new'
        ON MATCH SET t.hits = t.hits + 1, t.status = 'matched'
        RETURN t.name AS name, t.hits AS hits, t.status AS status
        "#,
    ));
    assert_eq!(m1.stats.nodes_created, 2);
    assert_eq!(
        m1.rows,
        vec![
            vec![
                EvalValue::from("Rust"),
                EvalValue::from(2_i64),
                EvalValue::from("matched")
            ],
            vec![
                EvalValue::from("Rust"),
                EvalValue::from(2_i64),
                EvalValue::from("matched")
            ],
            vec![
                EvalValue::from("Cypher"),
                EvalValue::from(1_i64),
                EvalValue::from("new")
            ],
        ]
    );

    // Relationship MERGE between already-matched nodes (create once, then match on 2nd run).
    let rel_m1 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Tech {name: 'Rust'}), (b:Tech {name: 'Cypher'})
        MERGE (a)-[r:POWERS]->(b)
        ON CREATE SET r.ver = 1
        ON MATCH SET r.ver = r.ver + 1
        RETURN r.ver
        "#,
    ));
    assert_eq!(rel_m1.stats.edges_created, 1);
    assert_eq!(rel_m1.rows, vec![vec![EvalValue::from(1_i64)]]);

    let rel_m2 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Tech {name: 'Rust'}), (b:Tech {name: 'Cypher'})
        MERGE (a)-[r:POWERS]->(b)
        ON CREATE SET r.ver = 1
        ON MATCH SET r.ver = r.ver + 1
        RETURN r.ver
        "#,
    ));
    assert_eq!(rel_m2.stats.edges_created, 0);
    assert_eq!(rel_m2.rows, vec![vec![EvalValue::from(2_i64)]]);

    // SET += (merge map, null removes key) and SET = (replace all properties)
    let set_merge = ok(engine.execute(
        &mut store,
        r#"
        MATCH (t:Tech {name: 'Rust'})
        SET t += {status: null, fast: true, edition: 2021}
        RETURN t.name, t.hits, t.status IS NULL, t.fast, t.edition
        "#,
    ));
    assert_eq!(
        set_merge.rows,
        vec![vec![
            EvalValue::from("Rust"),
            EvalValue::from(2_i64),
            EvalValue::from(true),
            EvalValue::from(true),
            EvalValue::from(2021_i64),
        ]]
    );

    let set_replace = ok(engine.execute(
        &mut store,
        r#"
        MATCH (t:Tech {name: 'Cypher'})
        SET t = {name: 'Cypher', fresh: true, ignored: null}
        RETURN keys(t) AS k, t.hits IS NULL, t.fresh
        "#,
    ));
    assert_eq!(
        set_replace.rows,
        vec![vec![
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from("fresh"),
                PropertyValue::from("name"),
            ])),
            EvalValue::from(true),
            EvalValue::from(true),
        ]]
    );

    // REMOVE property & REMOVE label (on node, edge, and null from OPTIONAL MATCH)
    ok(engine.execute(&mut store, "MATCH (t:Tech {name: 'Rust'}) SET t:TempLabel"));
    let rm = ok(engine.execute(
        &mut store,
        "MATCH (t:Tech {name: 'Rust'}) REMOVE t.edition, t:TempLabel RETURN t.edition IS NULL, t:TempLabel, labels(t)",
    ));
    assert_eq!(
        rm.rows,
        vec![vec![
            EvalValue::from(true),
            EvalValue::from(false),
            EvalValue::Scalar(PropertyValue::List(vec![PropertyValue::from("Tech")])),
        ]]
    );

    // Edge SET +=, SET =, and REMOVE r.prop
    let edge_ops = ok(engine.execute(
        &mut store,
        r#"
        MATCH (:Tech {name: 'Rust'})-[r:POWERS]->(:Tech {name: 'Cypher'})
        SET r += {extra: 'yes', ver: 10}
        WITH r
        REMOVE r.extra
        RETURN r.ver, r.extra IS NULL
        "#,
    ));
    assert_eq!(
        edge_ops.rows,
        vec![vec![EvalValue::from(10_i64), EvalValue::from(true)]]
    );
    let edge_rep = ok(engine.execute(
        &mut store,
        r#"
        MATCH (:Tech {name: 'Rust'})-[r:POWERS]->(:Tech {name: 'Cypher'})
        SET r = {only: 42}
        RETURN keys(r), r.ver IS NULL, r.only
        "#,
    ));
    assert_eq!(
        edge_rep.rows,
        vec![vec![
            EvalValue::Scalar(PropertyValue::List(vec![PropertyValue::from("only")])),
            EvalValue::from(true),
            EvalValue::from(42_i64),
        ]]
    );

    // UNION (dedup including 1 == 1.0) vs UNION ALL
    let u_dedup = ok(engine.execute(
        &mut store,
        "UNWIND [1, 2] AS x RETURN x UNION UNWIND [2.0, 3] AS x RETURN x",
    ));
    assert_eq!(
        u_dedup.rows,
        vec![
            vec![EvalValue::from(1_i64)],
            vec![EvalValue::from(2_i64)],
            vec![EvalValue::from(3_i64)],
        ]
    );

    let u_all = ok(engine.execute(
        &mut store,
        "UNWIND [1, 2] AS x RETURN x UNION ALL UNWIND [2, 3] AS x RETURN x",
    ));
    assert_eq!(
        u_all.rows,
        vec![
            vec![EvalValue::from(1_i64)],
            vec![EvalValue::from(2_i64)],
            vec![EvalValue::from(2_i64)],
            vec![EvalValue::from(3_i64)],
        ]
    );

    // UNION column mismatch errors cleanly.
    let u_err = engine.execute(&mut store, "RETURN 1 AS a UNION RETURN 2 AS b");
    assert!(matches!(u_err, Err(GraphError::Planning(_))));

    // EXPLAIN prefix via execute() does NOT execute mutations!
    let count_before = store.node_count();
    let exp_res = ok(engine.execute(
        &mut store,
        "EXPLAIN CREATE (g:Ghost {name: 'NeverCreated'}) RETURN g",
    ));
    assert_eq!(exp_res.columns, vec!["plan"]);
    assert_eq!(exp_res.rows.len(), 1);
    assert!(exp_res.rows[0][0]
        .as_str()
        .is_some_and(|s| s.contains("CreateOp")));
    assert!(exp_res.stats.is_empty());
    assert_eq!(store.node_count(), count_before);

    // QueryEngine::explain() also works whether EXPLAIN prefix is supplied or not!
    let p_with = ok(engine.explain(&store, "EXPLAIN MATCH (t:Tech) RETURN t.name"));
    let p_without = ok(engine.explain(&store, "MATCH (t:Tech) RETURN t.name"));
    assert_eq!(p_with.explain(), p_without.explain());

    // CREATE INDEX / DROP INDEX DDL + IF NOT EXISTS / IF EXISTS
    assert!(
        !ok(engine.explain(&store, "MATCH (t:Tech {name: 'Rust'}) RETURN t"))
            .explain()
            .contains("PropertyIndexSeek")
    );

    ok(engine.execute(&mut store, "CREATE INDEX FOR (t:Tech) ON (t.name)"));
    assert!(
        ok(engine.explain(&store, "MATCH (t:Tech {name: 'Rust'}) RETURN t"))
            .explain()
            .contains("PropertyIndexSeek (t:Tech {name = \"Rust\"})")
    );

    // Duplicate CREATE INDEX without IF NOT EXISTS errors; with IF NOT EXISTS succeeds.
    assert!(engine
        .execute(&mut store, "CREATE INDEX FOR (t:Tech) ON (t.name)")
        .is_err());
    ok(engine.execute(
        &mut store,
        "CREATE INDEX IF NOT EXISTS FOR (t:Tech) ON (t.name)",
    ));

    // DROP INDEX reverts to LabelScan.
    ok(engine.execute(&mut store, "DROP INDEX FOR (t:Tech) ON (t.name)"));
    assert!(
        !ok(engine.explain(&store, "MATCH (t:Tech {name: 'Rust'}) RETURN t"))
            .explain()
            .contains("PropertyIndexSeek")
    );

    // Duplicate DROP INDEX without IF EXISTS errors; with IF EXISTS succeeds.
    assert!(engine
        .execute(&mut store, "DROP INDEX FOR (t:Tech) ON (t.name)")
        .is_err());
    ok(engine.execute(&mut store, "DROP INDEX IF EXISTS FOR (t:Tech) ON (t.name)"));

    // Dynamic SKIP / LIMIT expressions & negative/type validation
    let dyn_sl = ok(engine.execute(
        &mut store,
        "UNWIND [10, 20, 30, 40, 50] AS x RETURN x SKIP 1 + 1 LIMIT 1 + 1",
    ));
    assert_eq!(
        dyn_sl.rows,
        vec![vec![EvalValue::from(30_i64)], vec![EvalValue::from(40_i64)]]
    );
    assert!(engine.execute(&mut store, "RETURN 1 LIMIT -1").is_err());
    assert!(engine.execute(&mut store, "RETURN 1 SKIP -2").is_err());
    assert!(engine.execute(&mut store, "RETURN 1 LIMIT 'two'").is_err());
}

#[test]
fn part_b_expressions_case_regex_maps_indexing_comprehensions_predicates_exists_and_shortest_path()
{
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        r#"
        CREATE
            (a:Person {name: 'Alice', age: 30, email: 'alice@example.com'}),
            (b:Person {name: 'Bob', age: 25}),
            (c:Person {name: 'Carol', age: 40, email: 'carol@example.com'}),
            (d:Person {name: 'Dave', age: 17}),
            (e:Person {name: 'Eve', age: 50}),
            (comp:Company {name: 'GraphDB'}),
            (a)-[:KNOWS]->(b),
            (b)-[:KNOWS]->(c),
            (c)-[:KNOWS]->(d),
            (a)-[:KNOWS]->(c),
            (b)-[:KNOWS]->(a),
            (a)-[:WORKS_AT]->(comp)
        "#,
    ));

    // Map literals, indexing, slicing, negative indices, regex, simple & searched CASE!
    let expr_res = ok(engine.execute(
        &mut store,
        r#"
        RETURN
            {a: 1, b: 'hi'}.a AS map_dot,
            {a: 1, b: 'hi'}['b'] AS map_idx,
            [10, 20, 30, 40][0] AS idx_0,
            [10, 20, 30, 40][-1] AS idx_neg1,
            [10, 20, 30, 40][99] AS idx_oob,
            [10, 20, 30, 40][1..3] AS slice_mid,
            [10, 20, 30, 40][-3..-1] AS slice_neg,
            [10, 20, 30, 40][..2] AS slice_head,
            [10, 20, 30, 40][2..] AS slice_tail,
            'Alice' =~ 'Ali.*' AS re_ok,
            'Alice' =~ 'Ali' AS re_full_only,
            'Alice' =~ '(?i)alice' AS re_ci,
            null =~ '.*' AS re_null,
            CASE 2 WHEN 1 THEN 'one' WHEN 2 THEN 'two' ELSE 'other' END AS simple_case,
            CASE null WHEN null THEN 'bad' ELSE 'safe' END AS simple_case_null,
            CASE WHEN 5 > 10 THEN 'big' WHEN 5 > 2 THEN 'mid' ELSE 'small' END AS searched_case
        "#,
    ));
    assert_eq!(
        expr_res.rows,
        vec![vec![
            EvalValue::from(1_i64),
            EvalValue::from("hi"),
            EvalValue::from(10_i64),
            EvalValue::from(40_i64),
            EvalValue::null(),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(20_i64),
                PropertyValue::from(30_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(20_i64),
                PropertyValue::from(30_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(10_i64),
                PropertyValue::from(20_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(30_i64),
                PropertyValue::from(40_i64),
            ])),
            EvalValue::from(true),
            EvalValue::from(false),
            EvalValue::from(true),
            EvalValue::null(),
            EvalValue::from("two"),
            EvalValue::from("safe"),
            EvalValue::from("mid"),
        ]]
    );

    // Invalid regex returns GraphError::Execution.
    assert!(matches!(
        engine.execute(&mut store, "RETURN 'abc' =~ '[unclosed'"),
        Err(GraphError::Execution(_))
    ));

    // List comprehensions & List predicates (ALL / ANY / NONE / SINGLE) including 3-valued null logic!
    let list_ops = ok(engine.execute(
        &mut store,
        r#"
        RETURN
            [x IN [1, 2, 3, 4, 5] WHERE x % 2 = 0 | x * 10] AS comp_both,
            [x IN [1, 2, 3] | x + 1] AS comp_map,
            [x IN [1, 2, 3, 4] WHERE x > 2] AS comp_filter,
            ALL(x IN [2, 4, 6] WHERE x % 2 = 0) AS all_t,
            ALL(x IN [2, null] WHERE x > 0) AS all_null,
            ALL(x IN [-1, null] WHERE x > 0) AS all_f_short,
            ANY(x IN [1, 3, 4] WHERE x % 2 = 0) AS any_t,
            ANY(x IN [1, null] WHERE x > 5) AS any_null,
            ANY(x IN [10, null] WHERE x > 5) AS any_t_short,
            NONE(x IN [1, 3, 5] WHERE x % 2 = 0) AS none_t,
            NONE(x IN [1, null] WHERE x > 5) AS none_null,
            NONE(x IN [10, null] WHERE x > 5) AS none_f_short,
            SINGLE(x IN [1, 2, 3] WHERE x = 2) AS single_t,
            SINGLE(x IN [2, 2, null] WHERE x = 2) AS single_f_two,
            SINGLE(x IN [2, null] WHERE x = 2) AS single_null,
            SINGLE(x IN [] WHERE x = 2) AS single_empty
        "#,
    ));
    assert_eq!(
        list_ops.rows,
        vec![vec![
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(20_i64),
                PropertyValue::from(40_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(2_i64),
                PropertyValue::from(3_i64),
                PropertyValue::from(4_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(3_i64),
                PropertyValue::from(4_i64),
            ])),
            EvalValue::from(true),
            EvalValue::null(),
            EvalValue::from(false),
            EvalValue::from(true),
            EvalValue::null(),
            EvalValue::from(true),
            EvalValue::from(true),
            EvalValue::null(),
            EvalValue::from(false),
            EvalValue::from(true),
            EvalValue::from(false),
            EvalValue::null(),
            EvalValue::from(false),
        ]]
    );

    // EXISTS(pattern) & EXISTS(expr)
    let exists_pat = ok(engine.execute(
        &mut store,
        r#"
        MATCH (p:Person)
        WHERE EXISTS((p)-[:WORKS_AT]->(:Company))
        RETURN p.name
        "#,
    ));
    assert_eq!(exists_pat.rows, vec![vec![EvalValue::from("Alice")]]);

    // EXISTS(pattern) with BOTH endpoints bound (mutual KNOWS: Alice <-> Bob)
    let mutual = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person)-[:KNOWS]->(b:Person)
        WHERE EXISTS((b)-[:KNOWS]->(a))
        RETURN a.name AS a, b.name AS b
        ORDER BY a ASC
        "#,
    ));
    assert_eq!(
        mutual.rows,
        vec![
            vec![EvalValue::from("Alice"), EvalValue::from("Bob")],
            vec![EvalValue::from("Bob"), EvalValue::from("Alice")],
        ]
    );

    // EXISTS(expr)
    let exists_prop = ok(engine.execute(
        &mut store,
        "MATCH (p:Person) WHERE EXISTS(p.email) RETURN p.name AS name ORDER BY name ASC",
    ));
    assert_eq!(
        exists_prop.rows,
        vec![
            vec![EvalValue::from("Alice")],
            vec![EvalValue::from("Carol")]
        ]
    );

    // shortestPath: Alice -> Dave has A->C->D (2 hops) vs A->B->C->D (3 hops): BFS MUST pick 2!
    let sp = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {name: 'Alice'}), (d:Person {name: 'Dave'}),
              p = shortestPath((a)-[:KNOWS*1..5]->(d))
        RETURN length(p) AS hops, [n IN nodes(p) | n.name] AS names, size(relationships(p)) AS rcnt
        "#,
    ));
    assert_eq!(
        sp.rows,
        vec![vec![
            EvalValue::from(2_i64),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from("Alice"),
                PropertyValue::from("Carol"),
                PropertyValue::from("Dave"),
            ])),
            EvalValue::from(2_i64),
        ]]
    );

    // shortestPath with min_hops=2 between Alice and Carol skips direct 1-hop A->C and finds A->B->C!
    let sp_min2 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {name: 'Alice'}), (c:Person {name: 'Carol'}),
              p = shortestPath((a)-[:KNOWS*2..5]->(c))
        RETURN length(p) AS hops, [n IN nodes(p) | n.name] AS names
        "#,
    ));
    assert_eq!(
        sp_min2.rows,
        vec![vec![
            EvalValue::from(2_i64),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from("Alice"),
                PropertyValue::from("Bob"),
                PropertyValue::from("Carol"),
            ])),
        ]]
    );

    // OPTIONAL MATCH shortestPath on unreachable Eve -> null!
    let sp_opt = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {name: 'Alice'}), (e:Person {name: 'Eve'})
        OPTIONAL MATCH p = shortestPath((a)-[:KNOWS*1..5]->(e))
        RETURN a.name, e.name, p IS NULL
        "#,
    ));
    assert_eq!(
        sp_opt.rows,
        vec![vec![
            EvalValue::from("Alice"),
            EvalValue::from("Eve"),
            EvalValue::from(true),
        ]]
    );

    // Zero-hop shortestPath(*0..3) from a node to itself + UNWIND nodes(p) preserving Node bindings!
    let sp_zero = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {name: 'Alice'}), p = shortestPath((a)-[:KNOWS*0..3]->(a))
        UNWIND nodes(p) AS n
        RETURN length(p) AS hops, n.name AS name
        "#,
    ));
    assert_eq!(
        sp_zero.rows,
        vec![vec![EvalValue::from(0_i64), EvalValue::from("Alice")]]
    );
}

#[test]
fn part_b_all_aggregations_and_builtin_functions() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // Empty-store ungrouped aggregate semantics: count=0, sum=0, avg=null, min=null, max=null, collect=[]
    let empty_aggs = ok(engine.execute(
        &mut store,
        "MATCH (n:Item) RETURN count(*) AS c, sum(n.v) AS s, avg(n.v) AS a, min(n.v) AS mn, max(n.v) AS mx, collect(n.v) AS col",
    ));
    assert_eq!(
        empty_aggs.rows,
        vec![vec![
            EvalValue::from(0_i64),
            EvalValue::from(0_i64),
            EvalValue::null(),
            EvalValue::null(),
            EvalValue::null(),
            EvalValue::Scalar(PropertyValue::List(vec![])),
        ]]
    );

    ok(engine.execute(
        &mut store,
        r#"
        CREATE
            (a:Sale {region: 'East', amount: 10}),
            (b:Sale {region: 'East', amount: 10}),
            (c:Sale {region: 'East', amount: 40}),
            (d:Sale {region: 'East'}),
            (e:Sale {region: 'West', amount: 5.5}),
            (f:Sale {region: 'West', amount: 14.5}),
            (a)-[r:NEXT {tag: 'link'}]->(b)
        "#,
    ));

    // Grouped COUNT, SUM, AVG, MIN, MAX, COLLECT + DISTINCT variants!
    let aggs = ok(engine.execute(
        &mut store,
        r#"
        MATCH (s:Sale)
        RETURN
            s.region AS region,
            count(*) AS total_rows,
            count(s.amount) AS non_null,
            count(DISTINCT s.amount) AS distinct_cnt,
            sum(s.amount) AS sum_all,
            sum(DISTINCT s.amount) AS sum_dist,
            avg(s.amount) AS avg_all,
            avg(DISTINCT s.amount) AS avg_dist,
            min(s.amount) AS mn,
            max(s.amount) AS mx,
            size(collect(s.amount)) AS col_len,
            size(collect(DISTINCT s.amount)) AS col_dist_len
        ORDER BY region ASC
        "#,
    ));
    assert_eq!(
        aggs.rows,
        vec![
            vec![
                EvalValue::from("East"),
                EvalValue::from(4_i64),
                EvalValue::from(3_i64),
                EvalValue::from(2_i64),
                EvalValue::from(60_i64),
                EvalValue::from(50_i64),
                EvalValue::from(20.0_f64),
                EvalValue::from(25.0_f64),
                EvalValue::from(10_i64),
                EvalValue::from(40_i64),
                EvalValue::from(3_i64),
                EvalValue::from(2_i64),
            ],
            vec![
                EvalValue::from("West"),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64),
                EvalValue::from(20.0_f64),
                EvalValue::from(20.0_f64),
                EvalValue::from(10.0_f64),
                EvalValue::from(10.0_f64),
                EvalValue::from(5.5_f64),
                EvalValue::from(14.5_f64),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64),
            ],
        ]
    );

    // Entity, path, and metadata functions: id, elementId, labels, type, keys, properties, startNode, endNode, nodes, relationships
    let entity_fns = ok(engine.execute(
        &mut store,
        r#"
        MATCH p = (a:Sale)-[r:NEXT]->(b:Sale)
        RETURN
            id(a) >= 0 AS has_id,
            elementId(a) STARTS WITH 'node:' AS node_eid,
            elementId(r) STARTS WITH 'rel:' AS rel_eid,
            labels(a) AS lbls,
            type(r) AS rtype,
            keys(r) AS rkeys,
            properties(r) AS rprops,
            startNode(r).region AS sreg,
            endNode(r).amount AS eamt,
            size(nodes(p)) AS ncnt,
            size(relationships(p)) AS rcnt
        "#,
    ));
    let mut expected_rprops = BTreeMap::new();
    expected_rprops.insert("tag".to_owned(), EvalValue::from("link"));
    assert_eq!(
        entity_fns.rows,
        vec![vec![
            EvalValue::from(true),
            EvalValue::from(true),
            EvalValue::from(true),
            EvalValue::Scalar(PropertyValue::List(vec![PropertyValue::from("Sale")])),
            EvalValue::from("NEXT"),
            EvalValue::Scalar(PropertyValue::List(vec![PropertyValue::from("tag")])),
            EvalValue::Map(expected_rprops),
            EvalValue::from("East"),
            EvalValue::from(10_i64),
            EvalValue::from(2_i64),
            EvalValue::from(1_i64),
        ]]
    );

    // List, conversion, string, and math functions!
    let std_fns = ok(engine.execute(
        &mut store,
        r#"
        RETURN
            head([1, 2, 3]) AS f_head,
            last([1, 2, 3]) AS f_last,
            tail([1, 2, 3]) AS f_tail,
            range(1, 5, 2) AS f_range_pos,
            range(4, 0, -2) AS f_range_neg,
            reverse([1, 2, 3]) AS f_rev_list,
            reverse('abc') AS f_rev_str,
            coalesce(null, null, 'ok', 'later') AS f_coal,
            toInteger('42') AS f_toi,
            toInteger('nope') AS f_toi_null,
            toFloat('3.5') AS f_tof,
            toString(123) AS f_tos,
            toBoolean('true') AS f_tob,
            toLower('AbC') AS f_low,
            toUpper('AbC') AS f_up,
            trim('  hi  ') AS f_trim,
            ltrim('  hi  ') AS f_ltrim,
            rtrim('  hi  ') AS f_rtrim,
            replace('foo-bar-foo', 'foo', 'baz') AS f_rep,
            split('a,b,c', ',') AS f_split,
            substring('İstanbul', 0, 5) AS f_sub,
            left('abcdef', 3) AS f_left,
            right('abcdef', 2) AS f_right,
            abs(-7) AS f_abs,
            ceil(2.1) AS f_ceil,
            floor(2.9) AS f_floor,
            round(12.3456, 2) AS f_round2,
            sqrt(16) AS f_sqrt,
            sign(-42) AS f_sign_neg,
            sign(0) AS f_sign_zero,
            sign(99) AS f_sign_pos,
            timestamp() > 0 AS f_ts
        "#,
    ));
    assert_eq!(
        std_fns.rows,
        vec![vec![
            EvalValue::from(1_i64),
            EvalValue::from(3_i64),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(2_i64),
                PropertyValue::from(3_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(1_i64),
                PropertyValue::from(3_i64),
                PropertyValue::from(5_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(4_i64),
                PropertyValue::from(2_i64),
                PropertyValue::from(0_i64),
            ])),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from(3_i64),
                PropertyValue::from(2_i64),
                PropertyValue::from(1_i64),
            ])),
            EvalValue::from("cba"),
            EvalValue::from("ok"),
            EvalValue::from(42_i64),
            EvalValue::null(),
            EvalValue::from(3.5_f64),
            EvalValue::from("123"),
            EvalValue::from(true),
            EvalValue::from("abc"),
            EvalValue::from("ABC"),
            EvalValue::from("hi"),
            EvalValue::from("hi  "),
            EvalValue::from("  hi"),
            EvalValue::from("baz-bar-baz"),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from("a"),
                PropertyValue::from("b"),
                PropertyValue::from("c"),
            ])),
            EvalValue::from("İstan"),
            EvalValue::from("abc"),
            EvalValue::from("ef"),
            EvalValue::from(7_i64),
            EvalValue::from(3.0_f64),
            EvalValue::from(2.0_f64),
            EvalValue::from(12.35_f64),
            EvalValue::from(4.0_f64),
            EvalValue::from(-1_i64),
            EvalValue::from(0_i64),
            EvalValue::from(1_i64),
            EvalValue::from(true),
        ]]
    );
}
