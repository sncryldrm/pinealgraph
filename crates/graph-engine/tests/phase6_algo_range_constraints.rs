//! Comprehensive Phase 6 tests covering:
//! 1. `PropertyRangeSeek` planner optimization (numeric intervals, `<`/`<=`/`>`/`>=`, `$param`
//!    folding, `STARTS WITH` prefix seek, `=` fallback, `LIMIT` pushdown, hierarchy vs
//!    `PropertyIndexSeek`, and atomic `CountingStore` proving fewer node visits than `LabelScan`).
//! 2. `PreparedQuery` API (`prepare`, `execute_prepared`, `explain_prepared`, `profile_prepared`).
//! 3. Built-in graph algorithms (`algo.pageRank`, `algo.connectedComponents`, `algo.dijkstra`,
//!    `algo.triangleCount`, `algo.degree`) and introspection procedures (`db.stats`, `db.labels`,
//!    `db.relationshipTypes`, `db.indexes`, `db.constraints`) + `YIELD ... AS ... WHERE ...`.
//! 4. Range index DDL, uniqueness constraints (`CREATE/DROP CONSTRAINT`, `SHOW CONSTRAINTS`,
//!    `ConstraintViolation` enforcement), and 2-column `SHOW INDEXES` compatibility.
//! 5. Neo4j 5 subquery expressions (`EXISTS { ... }`, `COUNT { ... }`, `COLLECT { ... }`) and
//!    3 new built-in functions (`toStringOrNull`, `randomUUID`, `date`).

use graph_core::{
    AdjEntry, Direction, Edge, EdgeId, GraphError, GraphStore, Node, NodeId, PropertyMap,
    PropertyValue, Result,
};
use graph_engine::{EvalValue, PhysicalPlan, PreparedQuery, QueryEngine, QueryParams, RangeBound};
use graph_storage::InMemoryGraphStore;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, ControlFlow};
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// Lock-free atomic wrapper over `InMemoryGraphStore` that counts label-scan and range-seek node
/// visits to prove `PropertyRangeSeek` + `early_limit` visit strictly fewer nodes than `LabelScan`.
#[derive(Debug)]
struct CountingStore {
    inner: InMemoryGraphStore,
    label_visits: AtomicUsize,
    range_visits: AtomicUsize,
    exact_visits: AtomicUsize,
}

impl CountingStore {
    fn new() -> Self {
        Self {
            inner: InMemoryGraphStore::new_in_memory(),
            label_visits: AtomicUsize::new(0),
            range_visits: AtomicUsize::new(0),
            exact_visits: AtomicUsize::new(0),
        }
    }

    fn reset_counts(&self) {
        self.label_visits.store(0, Ordering::SeqCst);
        self.range_visits.store(0, Ordering::SeqCst);
        self.exact_visits.store(0, Ordering::SeqCst);
    }

    fn label_visits(&self) -> usize {
        self.label_visits.load(Ordering::SeqCst)
    }

    fn range_visits(&self) -> usize {
        self.range_visits.load(Ordering::SeqCst)
    }

    fn exact_visits(&self) -> usize {
        self.exact_visits.load(Ordering::SeqCst)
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
        self.inner.for_each_node_id(f);
    }

    fn for_each_node_with_label(&self, label: &str, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        self.inner.for_each_node_with_label(label, &mut |nid| {
            self.label_visits.fetch_add(1, Ordering::SeqCst);
            f(nid)
        });
    }

    fn for_each_neighbor(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
        f: &mut dyn FnMut(AdjEntry) -> ControlFlow<()>,
    ) {
        self.inner.for_each_neighbor(node, direction, rel_type, f);
    }

    fn has_property_index(&self, label: &str, key: &str) -> bool {
        GraphStore::has_property_index(&self.inner, label, key)
    }

    fn create_property_index(&mut self, label: &str, key: &str) -> Result<()> {
        GraphStore::create_property_index(&mut self.inner, label, key)
    }

    fn drop_property_index(&mut self, label: &str, key: &str) -> Result<bool> {
        GraphStore::drop_property_index(&mut self.inner, label, key)
    }

    fn list_property_indexes(&self) -> Vec<(String, String)> {
        GraphStore::list_property_indexes(&self.inner)
    }

    fn has_range_index(&self, label: &str, key: &str) -> bool {
        GraphStore::has_range_index(&self.inner, label, key)
    }

    fn create_range_index(&mut self, label: &str, key: &str) -> Result<()> {
        GraphStore::create_range_index(&mut self.inner, label, key)
    }

    fn drop_range_index(&mut self, label: &str, key: &str) -> Result<bool> {
        GraphStore::drop_range_index(&mut self.inner, label, key)
    }

    fn list_range_indexes(&self) -> Vec<(String, String)> {
        GraphStore::list_range_indexes(&self.inner)
    }

    fn for_each_node_by_property_range(
        &self,
        label: &str,
        key: &str,
        lower: Bound<&PropertyValue>,
        upper: Bound<&PropertyValue>,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        GraphStore::for_each_node_by_property_range(
            &self.inner,
            label,
            key,
            lower,
            upper,
            &mut |nid| {
                self.range_visits.fetch_add(1, Ordering::SeqCst);
                f(nid)
            },
        );
    }

    fn has_unique_constraint(&self, label: &str, key: &str) -> bool {
        GraphStore::has_unique_constraint(&self.inner, label, key)
    }

    fn create_unique_constraint(&mut self, label: &str, key: &str) -> Result<()> {
        GraphStore::create_unique_constraint(&mut self.inner, label, key)
    }

    fn drop_unique_constraint(&mut self, label: &str, key: &str) -> Result<bool> {
        GraphStore::drop_unique_constraint(&mut self.inner, label, key)
    }

    fn list_unique_constraints(&self) -> Vec<(String, String)> {
        GraphStore::list_unique_constraints(&self.inner)
    }

    fn for_each_node_by_property(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        GraphStore::for_each_node_by_property(&self.inner, label, key, value, &mut |nid| {
            self.exact_visits.fetch_add(1, Ordering::SeqCst);
            f(nid)
        });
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

#[test]
fn property_range_seek_optimization_params_starts_with_and_visit_counts() {
    let mut store = CountingStore::new();
    let engine = QueryEngine::new();

    // Populate 400 Person nodes with ages 1..=400 and structured names.
    for i in 1_i64..=400 {
        let mut props = PropertyMap::new();
        let name = if i <= 5 {
            format!("Ada_{i:02}")
        } else if i <= 10 {
            format!("Adb_{i:02}")
        } else {
            format!("User_{i:03}")
        };
        props.insert("name".to_owned(), PropertyValue::String(name));
        props.insert("age".to_owned(), PropertyValue::Int(i));
        ok(store.create_node(vec!["Person".to_owned()], props));
    }

    let range_query =
        "MATCH (p:Person) WHERE p.age >= 55 AND p.age <= 58 RETURN p.age ORDER BY p.age";

    // 1. Before range index: LabelScan visits all 400 nodes.
    let plan_before = ok(engine.explain(&store, range_query)).explain();
    assert!(plan_before.contains("LabelScan"), "plan:\n{plan_before}");
    assert!(
        !plan_before.contains("PropertyRangeSeek"),
        "plan:\n{plan_before}"
    );
    store.reset_counts();
    let res_before = ok(engine.execute(&mut store, range_query));
    assert_eq!(res_before.rows.len(), 4);
    assert_eq!(store.label_visits(), 400);
    assert_eq!(store.range_visits(), 0);

    // 2. Create range indexes via Cypher DDL on (Person, age) and (Person, name).
    ok(engine.execute(
        &mut store,
        "CREATE RANGE INDEX idx_age FOR (p:Person) ON (p.age)",
    ));
    ok(engine.execute(
        &mut store,
        "CREATE RANGE INDEX IF NOT EXISTS FOR (p:Person) ON (p.name)",
    ));

    // Verify EXPLAIN uses PropertyRangeSeek and strips consumed predicates cleanly.
    let plan_after_node = ok(engine.explain(&store, range_query));
    let plan_after = plan_after_node.explain();
    assert!(
        plan_after.contains("PropertyRangeSeek (p:Person {age in [55..=58]})"),
        "expected PropertyRangeSeek [55..=58], got:\n{plan_after}"
    );
    assert!(
        !plan_after.contains("Filter"),
        "consumed range bounds should be stripped from residual Filter:\n{plan_after}"
    );

    store.reset_counts();
    let res_after = ok(engine.execute(&mut store, range_query));
    assert_eq!(
        res_after.rows,
        vec![
            vec![EvalValue::from(55_i64)],
            vec![EvalValue::from(56_i64)],
            vec![EvalValue::from(57_i64)],
            vec![EvalValue::from(58_i64)],
        ]
    );
    assert_eq!(store.label_visits(), 0);
    assert_eq!(
        store.range_visits(),
        4,
        "range seek should visit only the 4 matching nodes instead of 400"
    );

    // 3. Early LIMIT pushdown into PropertyRangeSeek!
    let lim_query = "MATCH (p:Person) WHERE p.age >= 55 AND p.age <= 150 RETURN p.age LIMIT 2";
    let lim_plan = ok(engine.explain(&store, lim_query)).explain();
    assert!(
        lim_plan.contains("PropertyRangeSeek (p:Person {age in [55..=150]}) [limit=2]"),
        "expected [limit=2] pushed into PropertyRangeSeek:\n{lim_plan}"
    );
    store.reset_counts();
    let lim_res = ok(engine.execute(&mut store, lim_query));
    assert_eq!(lim_res.rows.len(), 2);
    assert_eq!(
        store.range_visits(),
        2,
        "early_limit should stop range seek immediately after 2 nodes"
    );

    // 4. Strict `<` / `>` bounds, reversed operands, and contradictory empty ranges.
    let strict_res = ok(engine.execute(
        &mut store,
        "MATCH (p:Person) WHERE 55 < p.age AND 58 > p.age RETURN p.age ORDER BY p.age",
    ));
    assert_eq!(
        strict_res.rows,
        vec![vec![EvalValue::from(56_i64)], vec![EvalValue::from(57_i64)]]
    );
    let empty_res = ok(engine.execute(
        &mut store,
        "MATCH (p:Person) WHERE p.age > 200 AND p.age < 100 RETURN p.age",
    ));
    assert!(empty_res.rows.is_empty());

    // 5. Parameterized `$lo` / `$hi` range seek folding!
    let mut params = QueryParams::new();
    params.insert("lo".to_owned(), PropertyValue::Int(100));
    params.insert("hi".to_owned(), PropertyValue::Int(102));
    let param_q =
        "MATCH (p:Person) WHERE p.age >= $lo AND p.age <= $hi RETURN p.age ORDER BY p.age";
    let param_plan = ok(engine.explain_with_params(&store, param_q, &params)).explain();
    assert!(
        param_plan.contains("PropertyRangeSeek (p:Person {age in [100..=102]})"),
        "expected $param folded into PropertyRangeSeek:\n{param_plan}"
    );
    store.reset_counts();
    let param_res = ok(engine.execute_with_params(&mut store, param_q, &params));
    assert_eq!(param_res.rows.len(), 3);
    assert_eq!(store.range_visits(), 3);

    // 6. `STARTS WITH` prefix seek -> `[Included("Ada_"), Excluded("Ada`"))`!
    let sw_q = "MATCH (p:Person) WHERE p.name STARTS WITH 'Ada_' RETURN p.name ORDER BY p.name";
    let sw_plan = ok(engine.explain(&store, sw_q));
    let sw_text = sw_plan.explain();
    assert!(
        sw_text.contains("PropertyRangeSeek (p:Person {name in [\"Ada_\"..\"Ada`\")})"),
        "expected STARTS WITH converted to PropertyRangeSeek:\n{sw_text}"
    );
    store.reset_counts();
    let sw_res = ok(engine.execute(&mut store, sw_q));
    assert_eq!(
        sw_res.rows,
        vec![
            vec![EvalValue::from("Ada_01")],
            vec![EvalValue::from("Ada_02")],
            vec![EvalValue::from("Ada_03")],
            vec![EvalValue::from("Ada_04")],
            vec![EvalValue::from("Ada_05")],
        ]
    );
    assert_eq!(store.label_visits(), 0);
    assert_eq!(store.range_visits(), 5);

    // 7. Equality fallback via range index `[Included(v)..=Included(v)]` when no exact index exists,
    //    and strict precedence of `PropertyIndexSeek` once an exact index is added!
    let eq_q = "MATCH (p:Person {age: 77}) RETURN p.age";
    let eq_plan_range = ok(engine.explain(&store, eq_q));
    assert!(
        matches!(
            &eq_plan_range,
            PhysicalPlan::Project { input, .. }
                if matches!(
                    input.as_ref(),
                    PhysicalPlan::PropertyRangeSeek {
                        lower: RangeBound::Included(PropertyValue::Int(77)),
                        upper: RangeBound::Included(PropertyValue::Int(77)),
                        ..
                    }
                )
        ),
        "expected equality fallback to PropertyRangeSeek, got:\n{}",
        eq_plan_range.explain()
    );
    store.reset_counts();
    let eq_res = ok(engine.execute(&mut store, eq_q));
    assert_eq!(eq_res.rows, vec![vec![EvalValue::from(77_i64)]]);
    assert_eq!(store.range_visits(), 1);

    // Add exact index on (Person, age) -> PropertyIndexSeek must outrank PropertyRangeSeek for `=`.
    ok(engine.execute(&mut store, "CREATE INDEX FOR (p:Person) ON (p.age)"));
    let eq_plan_exact = ok(engine.explain(&store, eq_q)).explain();
    assert!(
        eq_plan_exact.contains("PropertyIndexSeek (p:Person {age = 77})"),
        "expected PropertyIndexSeek to outrank PropertyRangeSeek for equality:\n{eq_plan_exact}"
    );
    store.reset_counts();
    let eq_res2 = ok(engine.execute(&mut store, eq_q));
    assert_eq!(eq_res2.rows, vec![vec![EvalValue::from(77_i64)]]);
    assert_eq!(store.exact_visits(), 1);
    assert_eq!(store.range_visits(), 0);

    // Mixed incomparable domain predicate safety: `p.age >= 55 AND p.age <= 'zz'` must keep residual filter -> 0 rows.
    let mixed_res = ok(engine.execute(
        &mut store,
        "MATCH (p:Person) WHERE p.age >= 55 AND p.age <= 'zz' RETURN p.age",
    ));
    assert!(mixed_res.rows.is_empty());

    // Drop range index and confirm fallback to LabelScan.
    ok(engine.execute(&mut store, "DROP RANGE INDEX FOR (p:Person) ON (p.age)"));
    let after_drop = ok(engine.explain(&store, range_query)).explain();
    assert!(after_drop.contains("LabelScan"), "plan:\n{after_drop}");
    assert!(
        !after_drop.contains("PropertyRangeSeek"),
        "plan:\n{after_drop}"
    );
}

#[test]
fn prepared_query_api_reuses_parsed_plan_across_params_explain_and_profile() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE
          (:Person {name: 'Ada', age: 25}),
          (:Person {name: 'Bora', age: 35}),
          (:Person {name: 'Cem', age: 45}),
          (:Person {name: 'Deniz', age: 55})",
    ));
    ok(engine.execute(&mut store, "CREATE RANGE INDEX FOR (p:Person) ON (p.age)"));

    let prepared: PreparedQuery = ok(engine.prepare(
        "MATCH (p:Person) WHERE p.age >= $lo AND p.age <= $hi RETURN p.name ORDER BY p.age",
    ));
    assert!(!prepared.is_explain());
    assert!(!prepared.is_profile());
    assert_eq!(prepared.ast().clauses.len(), 2);

    // Invocation 1 with [20..=36]
    let mut p1 = QueryParams::new();
    p1.insert("lo".to_owned(), PropertyValue::Int(20));
    p1.insert("hi".to_owned(), PropertyValue::Int(36));

    let plan1 = ok(engine.explain_prepared(&store, &prepared, &p1)).explain();
    assert!(plan1.contains("PropertyRangeSeek (p:Person {age in [20..=36]})"));

    let r1 = ok(engine.execute_prepared(&mut store, &prepared, &p1));
    assert_eq!(
        r1.rows,
        vec![vec![EvalValue::from("Ada")], vec![EvalValue::from("Bora")]]
    );

    // Invocation 2 reusing the exact same PreparedQuery with [40..=60]
    let mut p2 = QueryParams::new();
    p2.insert("lo".to_owned(), PropertyValue::Int(40));
    p2.insert("hi".to_owned(), PropertyValue::Int(60));

    let plan2 = ok(engine.explain_prepared(&store, &prepared, &p2)).explain();
    assert!(plan2.contains("PropertyRangeSeek (p:Person {age in [40..=60]})"));

    let r2 = ok(engine.execute_prepared(&mut store, &prepared, &p2));
    assert_eq!(
        r2.rows,
        vec![vec![EvalValue::from("Cem")], vec![EvalValue::from("Deniz")]]
    );

    // profile_prepared populates profile tree with row counts
    let prof_res = ok(engine.profile_prepared(&mut store, &prepared, &p2));
    assert_eq!(prof_res.rows.len(), 2);
    let prof_txt = match prof_res.profile_plan() {
        Some(t) => t,
        None => panic!("expected profile output from profile_prepared"),
    };
    assert!(prof_txt.contains("PropertyRangeSeek"));
    assert!(prof_txt.contains("rows=2"));

    // Embedded EXPLAIN prefix in PreparedQuery does not execute mutations
    let prep_explain = ok(engine.prepare("EXPLAIN CREATE (:Ghost {name: $n})"));
    assert!(prep_explain.is_explain());
    let mut p_ghost = QueryParams::new();
    p_ghost.insert("n".to_owned(), PropertyValue::from("Nope"));
    let exp_out = ok(engine.execute_prepared(&mut store, &prep_explain, &p_ghost));
    assert_eq!(exp_out.columns, vec!["plan"]);
    assert_eq!(store.label_count("Ghost"), 0);
}

#[test]
fn builtin_graph_algorithms_and_db_introspection_procedures() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // 1. PageRank: Hub node 'Hub' receives links from 4 spokes; 'Sink' is a dangling node.
    ok(engine.execute(
        &mut store,
        "CREATE
          (hub:Page {name: 'Hub'}),
          (a:Page {name: 'A'}),
          (b:Page {name: 'B'}),
          (c:Page {name: 'C'}),
          (d:Page {name: 'D'}),
          (a)-[:LINKS]->(hub),
          (b)-[:LINKS]->(hub),
          (c)-[:LINKS]->(hub),
          (d)-[:LINKS]->(hub),
          (a)-[:LINKS]->(b)",
    ));

    let pr = ok(engine.execute(
        &mut store,
        "CALL algo.pageRank('Page', 'LINKS', 25, 0.85) YIELD node, score
         RETURN node.name AS name, score
         ORDER BY score DESC, name ASC",
    ));
    assert_eq!(pr.columns, vec!["name", "score"]);
    assert_eq!(pr.rows.len(), 5);
    assert_eq!(pr.rows[0][0], EvalValue::from("Hub"));
    let mut pr_sum = 0.0_f64;
    for row in &pr.rows {
        if let EvalValue::Scalar(PropertyValue::Float(f)) = row[1] {
            pr_sum += f;
        }
    }
    assert!(
        (pr_sum - 1.0).abs() < 1e-6,
        "PageRank scores must conserve probability mass (sum=1.0), got {pr_sum}"
    );

    // Case-insensitive procedure name + YIELD alias + WHERE filter
    let pr_filtered = ok(engine.execute(
        &mut store,
        "CALL ALGO.PAGERANK('Page', null, 20, 0.85) YIELD node AS n, score AS s WHERE s > 0.25
         RETURN n.name AS top_page",
    ));
    assert_eq!(pr_filtered.rows, vec![vec![EvalValue::from("Hub")]]);

    // 2. Connected Components: 3 disconnected islands (including an isolated node & reversed edge).
    ok(engine.execute(
        &mut store,
        "CREATE
          (i1:Island {name: 'I1'}), (i2:Island {name: 'I2'}), (i3:Island {name: 'I3'}),
          (j1:Island {name: 'J1'}), (j2:Island {name: 'J2'}),
          (k1:Island {name: 'K1'}),
          (i1)-[:BRIDGE]->(i2),
          (i3)-[:BRIDGE]->(i2),
          (j1)-[:BRIDGE]->(j2)",
    ));

    let cc = ok(engine.execute(
        &mut store,
        "CALL algo.connectedComponents('Island', 'BRIDGE') YIELD node, componentId
         RETURN node.name AS name, componentId
         ORDER BY name ASC",
    ));
    assert_eq!(cc.rows.len(), 6);
    let mut comp_by_name: BTreeMap<String, i64> = BTreeMap::new();
    for row in &cc.rows {
        let name = row[0].as_str().map(str::to_owned);
        let cid = row[1].as_i64();
        if let (Some(n), Some(c)) = (name, cid) {
            comp_by_name.insert(n, c);
        }
    }
    assert_eq!(comp_by_name.get("I1"), comp_by_name.get("I2"));
    assert_eq!(comp_by_name.get("I2"), comp_by_name.get("I3"));
    assert_eq!(comp_by_name.get("J1"), comp_by_name.get("J2"));
    assert_ne!(comp_by_name.get("I1"), comp_by_name.get("J1"));
    assert_ne!(comp_by_name.get("I1"), comp_by_name.get("K1"));
    assert_ne!(comp_by_name.get("J1"), comp_by_name.get("K1"));

    // 3. Dijkstra: Multi-hop cheaper path (2+2+3 = 7) beats heavy 1-hop direct edge (10).
    ok(engine.execute(
        &mut store,
        "CREATE
          (s:City {name: 'Start'}),
          (m1:City {name: 'Mid1'}),
          (m2:City {name: 'Mid2'}),
          (e:City {name: 'End'}),
          (iso:City {name: 'Isolated'}),
          (neg:City {name: 'NegTarget'}),
          (s)-[:ROAD {weight: 10.0}]->(e),
          (s)-[:ROAD {weight: 2}]->(m1),
          (m1)-[:ROAD {weight: 2.5}]->(m2),
          (m2)-[:ROAD {weight: 2.5}]->(e),
          (s)-[:BAD_ROAD {weight: -3.0}]->(neg)",
    ));

    let dijk = ok(engine.execute(
        &mut store,
        "MATCH (a:City {name: 'Start'}), (b:City {name: 'End'})
         CALL algo.dijkstra(a, b, 'weight', 'ROAD') YIELD path, totalCost
         RETURN [n IN nodes(path) | n.name] AS stops, length(path) AS hops, totalCost",
    ));
    assert_eq!(dijk.rows.len(), 1);
    assert_eq!(
        dijk.rows[0][0],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::from("Start"),
            PropertyValue::from("Mid1"),
            PropertyValue::from("Mid2"),
            PropertyValue::from("End"),
        ]))
    );
    assert_eq!(dijk.rows[0][1], EvalValue::from(3_i64));
    assert_approx(&dijk.rows[0][2], 7.0, 1e-9, "dijkstra totalCost");

    // Unreachable returns 0 rows.
    let unreach = ok(engine.execute(
        &mut store,
        "MATCH (a:City {name: 'Start'}), (b:City {name: 'Isolated'})
         CALL algo.dijkstra(a, b, 'weight', 'ROAD') YIELD path, totalCost
         RETURN totalCost",
    ));
    assert!(unreach.rows.is_empty());

    // Negative edge weight is cleanly rejected with Execution error.
    let neg_err = engine.execute(
        &mut store,
        "MATCH (a:City {name: 'Start'}), (b:City {name: 'NegTarget'})
         CALL algo.dijkstra(a, b, 'weight', 'BAD_ROAD') YIELD path, totalCost
         RETURN totalCost",
    );
    assert!(
        matches!(neg_err, Err(GraphError::Execution(_))),
        "expected Execution error for negative Dijkstra edge weight, got {neg_err:?}"
    );

    // 4. Triangle Count: two triangles sharing edge (T2)-(T3) + tail (T3)-(T5) + self-loop + parallel edge.
    ok(engine.execute(
        &mut store,
        "CREATE
          (t1:Tri {name: 'T1'}),
          (t2:Tri {name: 'T2'}),
          (t3:Tri {name: 'T3'}),
          (t4:Tri {name: 'T4'}),
          (t5:Tri {name: 'T5'}),
          (t1)-[:LINK]->(t2),
          (t2)-[:LINK]->(t1),
          (t2)-[:LINK]->(t3),
          (t3)-[:LINK]->(t1),
          (t2)-[:LINK]->(t4),
          (t4)-[:LINK]->(t3),
          (t3)-[:LINK]->(t5),
          (t1)-[:LINK]->(t1)",
    ));

    let tri = ok(engine.execute(
        &mut store,
        "CALL algo.triangleCount('Tri', 'LINK') YIELD node, triangles
         RETURN node.name AS name, triangles
         ORDER BY name ASC",
    ));
    assert_eq!(
        tri.rows,
        vec![
            vec![EvalValue::from("T1"), EvalValue::from(1_i64)],
            vec![EvalValue::from("T2"), EvalValue::from(2_i64)],
            vec![EvalValue::from("T3"), EvalValue::from(2_i64)],
            vec![EvalValue::from("T4"), EvalValue::from(1_i64)],
            vec![EvalValue::from("T5"), EvalValue::from(0_i64)],
        ]
    );

    // 5. Degree: uses store.degree(id, Incoming/Outgoing/Both).
    let deg = ok(engine.execute(
        &mut store,
        "CALL algo.degree('Page') YIELD node, inDegree, outDegree, totalDegree
         WHERE node.name = 'Hub' OR node.name = 'A'
         RETURN node.name AS name, inDegree, outDegree, totalDegree
         ORDER BY name ASC",
    ));
    assert_eq!(
        deg.rows,
        vec![
            vec![
                EvalValue::from("A"),
                EvalValue::from(0_i64),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64),
            ],
            vec![
                EvalValue::from("Hub"),
                EvalValue::from(4_i64),
                EvalValue::from(0_i64),
                EvalValue::from(4_i64),
            ],
        ]
    );

    // 6-10. db.* introspection procedures (standalone & with YIELD/WHERE).
    ok(engine.execute(&mut store, "CREATE INDEX FOR (p:Page) ON (p.name)"));
    ok(engine.execute(&mut store, "CREATE RANGE INDEX FOR (c:City) ON (c.name)"));
    ok(engine.execute(
        &mut store,
        "CREATE CONSTRAINT FOR (p:Page) REQUIRE p.name IS UNIQUE",
    ));

    let stats_standalone = ok(engine.execute(&mut store, "CALL db.stats()"));
    assert_eq!(
        stats_standalone.columns,
        vec![
            "nodes",
            "edges",
            "labels",
            "relationshipTypes",
            "indexes",
            "rangeIndexes",
            "constraints",
        ]
    );
    assert_eq!(stats_standalone.rows.len(), 1);
    assert_eq!(stats_standalone.rows[0][0], EvalValue::from(22_i64)); // 5+6+6+5
    assert_eq!(stats_standalone.rows[0][2], EvalValue::from(4_i64)); // Page, Island, City, Tri
    assert_eq!(stats_standalone.rows[0][4], EvalValue::from(1_i64)); // exact
    assert_eq!(stats_standalone.rows[0][5], EvalValue::from(1_i64)); // range
    assert_eq!(stats_standalone.rows[0][6], EvalValue::from(1_i64)); // unique

    let db_labels = ok(engine.execute(
        &mut store,
        "CALL db.labels() YIELD label AS lbl, count AS cnt WHERE cnt >= 6 RETURN lbl, cnt ORDER BY lbl",
    ));
    assert_eq!(
        db_labels.rows,
        vec![
            vec![EvalValue::from("City"), EvalValue::from(6_i64)],
            vec![EvalValue::from("Island"), EvalValue::from(6_i64)],
        ]
    );

    let db_rels = ok(engine.execute(
        &mut store,
        "CALL db.relationshipTypes() YIELD * RETURN relationshipType, count ORDER BY relationshipType",
    ));
    assert_eq!(db_rels.rows.len(), 5); // BAD_ROAD, BRIDGE, LINK, LINKS, ROAD

    let db_idxs = ok(engine.execute(
        &mut store,
        "CALL db.indexes() YIELD label, property, type RETURN label, property, type ORDER BY label",
    ));
    assert_eq!(
        db_idxs.rows,
        vec![
            vec![
                EvalValue::from("City"),
                EvalValue::from("name"),
                EvalValue::from("RANGE"),
            ],
            vec![
                EvalValue::from("Page"),
                EvalValue::from("name"),
                EvalValue::from("EXACT"),
            ],
        ]
    );

    let db_cons = ok(engine.execute(&mut store, "CALL db.constraints()"));
    assert_eq!(db_cons.columns, vec!["label", "property", "type"]);
    assert_eq!(
        db_cons.rows,
        vec![vec![
            EvalValue::from("Page"),
            EvalValue::from("name"),
            EvalValue::from("UNIQUE"),
        ]]
    );

    // Unknown procedure & unknown YIELD column produce Planning errors.
    assert!(matches!(
        engine.execute(&mut store, "CALL algo.nonExistent()"),
        Err(GraphError::Planning(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "CALL db.stats() YIELD bogusColumn"),
        Err(GraphError::Planning(_))
    ));

    // PROFILE works cleanly on CALL procedures.
    let prof_call = ok(engine.execute(
        &mut store,
        "PROFILE CALL algo.degree('Page') YIELD node, totalDegree RETURN node.name, totalDegree",
    ));
    assert_eq!(prof_call.rows.len(), 5);
    assert!(prof_call
        .profile_plan()
        .is_some_and(|p| p.contains("CallProcedure")));
}

#[test]
fn ddl_range_indexes_and_uniqueness_constraints_enforcement() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE (:User {email: 'ada@example.com', age: 30}), (:User {email: 'nolan@example.com', age: 40})",
    ));

    // Create uniqueness constraint & verify SHOW CONSTRAINTS.
    ok(engine.execute(
        &mut store,
        "CREATE CONSTRAINT uniq_user_email IF NOT EXISTS FOR (u:User) REQUIRE u.email IS UNIQUE",
    ));
    let show_c = ok(engine.execute(&mut store, "SHOW CONSTRAINTS"));
    assert_eq!(show_c.columns, vec!["label", "property", "type"]);
    assert_eq!(
        show_c.rows,
        vec![vec![
            EvalValue::from("User"),
            EvalValue::from("email"),
            EvalValue::from("UNIQUE"),
        ]]
    );

    // Duplicate CREATE fails with ConstraintViolation!
    let dup_create = engine.execute(
        &mut store,
        "CREATE (:User {email: 'ada@example.com', age: 22})",
    );
    assert!(
        matches!(
            dup_create,
            Err(GraphError::ConstraintViolation {
                ref label,
                ref property,
                ..
            }) if label == "User" && property == "email"
        ),
        "expected ConstraintViolation on duplicate CREATE, got {dup_create:?}"
    );

    // Duplicate SET fails with ConstraintViolation!
    let dup_set = engine.execute(
        &mut store,
        "MATCH (u:User {email: 'nolan@example.com'}) SET u.email = 'ada@example.com'",
    );
    assert!(
        matches!(dup_set, Err(GraphError::ConstraintViolation { .. })),
        "expected ConstraintViolation on colliding SET, got {dup_set:?}"
    );

    // CREATE CONSTRAINT on pre-existing duplicates fails with ConstraintViolation!
    ok(engine.execute(&mut store, "CREATE (:Dup {code: 'X'}), (:Dup {code: 'X'})"));
    let bad_constraint = engine.execute(
        &mut store,
        "CREATE CONSTRAINT FOR (d:Dup) REQUIRE d.code IS UNIQUE",
    );
    assert!(
        matches!(bad_constraint, Err(GraphError::ConstraintViolation { .. })),
        "expected ConstraintViolation on existing duplicates, got {bad_constraint:?}"
    );

    // SHOW INDEXES preserves 2-column ["label", "property"] compatibility across exact + range.
    ok(engine.execute(&mut store, "CREATE INDEX FOR (u:User) ON (u.email)"));
    ok(engine.execute(&mut store, "CREATE RANGE INDEX FOR (u:User) ON (u.age)"));
    let show_idx = ok(engine.execute(&mut store, "SHOW INDEXES"));
    assert_eq!(show_idx.columns, vec!["label", "property"]);
    assert_eq!(
        show_idx.rows,
        vec![
            vec![EvalValue::from("User"), EvalValue::from("age")],
            vec![EvalValue::from("User"), EvalValue::from("email")],
        ]
    );

    // Dropping exact index does NOT remove uniqueness constraint.
    ok(engine.execute(&mut store, "DROP INDEX FOR (u:User) ON (u.email)"));
    assert!(matches!(
        engine.execute(&mut store, "CREATE (:User {email: 'ada@example.com'})"),
        Err(GraphError::ConstraintViolation { .. })
    ));

    // Dropping constraint succeeds and allows duplicates again; missing drop without IF EXISTS errors.
    ok(engine.execute(
        &mut store,
        "DROP CONSTRAINT FOR (u:User) REQUIRE u.email IS UNIQUE",
    ));
    assert!(ok(engine.execute(&mut store, "SHOW CONSTRAINTS"))
        .rows
        .is_empty());
    ok(engine.execute(
        &mut store,
        "DROP CONSTRAINT IF EXISTS FOR (u:User) REQUIRE u.email IS UNIQUE",
    ));
    assert!(matches!(
        engine.execute(
            &mut store,
            "DROP CONSTRAINT FOR (u:User) REQUIRE u.email IS UNIQUE"
        ),
        Err(GraphError::Execution(_))
    ));
    ok(engine.execute(&mut store, "CREATE (:User {email: 'ada@example.com'})"));
}

#[test]
fn neo4j5_subquery_expressions_and_new_builtin_functions() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    ok(engine.execute(
        &mut store,
        "CREATE
          (ada:Person {name: 'Ada', age: 30}),
          (bora:Person {name: 'Bora', age: 25}),
          (cem:Person {name: 'Cem', age: 40}),
          (deniz:Person {name: 'Deniz', age: 20}),
          (ada)-[:KNOWS]->(bora),
          (ada)-[:KNOWS]->(cem),
          (ada)-[:LIKES]->(cem),
          (bora)-[:KNOWS]->(deniz),
          (cem)-[:MENTORS]->(deniz)",
    ));

    // 1. EXISTS { ... } pattern shorthand & full MATCH query
    let ex_short = ok(engine.execute(
        &mut store,
        "MATCH (p:Person)
         WHERE EXISTS { (p)-[:KNOWS]->(f:Person) WHERE f.age >= 35 }
         RETURN p.name",
    ));
    assert_eq!(ex_short.rows, vec![vec![EvalValue::from("Ada")]]);

    let ex_full = ok(engine.execute(
        &mut store,
        "MATCH (p:Person)
         WHERE EXISTS { MATCH (p)-[:MENTORS]->(m:Person) RETURN m }
         RETURN p.name",
    ));
    assert_eq!(ex_full.rows, vec![vec![EvalValue::from("Cem")]]);

    // Correlated EXISTS referencing TWO outer variables (`a` and `b`) must wait until both bind!
    let ex_two_vars = ok(engine.execute(
        &mut store,
        "MATCH (a:Person)-[:KNOWS]->(b:Person)
         WHERE EXISTS { (a)-[:LIKES]->(b) }
         RETURN a.name, b.name",
    ));
    assert_eq!(
        ex_two_vars.rows,
        vec![vec![EvalValue::from("Ada"), EvalValue::from("Cem")]]
    );

    // 2. COUNT { ... } pattern shorthand, full MATCH, and UNION ALL
    let cnt = ok(engine.execute(
        &mut store,
        "MATCH (p:Person)
         RETURN p.name AS name,
                COUNT { (p)-[:KNOWS]->() } AS knows_cnt,
                COUNT { MATCH (p)-[:KNOWS]->(x) RETURN x UNION ALL MATCH (p)-[:LIKES]->(x) RETURN x } AS total_links
         ORDER BY name ASC",
    ));
    assert_eq!(
        cnt.rows,
        vec![
            vec![
                EvalValue::from("Ada"),
                EvalValue::from(2_i64),
                EvalValue::from(3_i64),
            ],
            vec![
                EvalValue::from("Bora"),
                EvalValue::from(1_i64),
                EvalValue::from(1_i64),
            ],
            vec![
                EvalValue::from("Cem"),
                EvalValue::from(0_i64),
                EvalValue::from(0_i64),
            ],
            vec![
                EvalValue::from("Deniz"),
                EvalValue::from(0_i64),
                EvalValue::from(0_i64),
            ],
        ]
    );

    // 3. COLLECT { ... } correlated subquery with ORDER BY / LIMIT / importing WITH
    let coll = ok(engine.execute(
        &mut store,
        "MATCH (p:Person {name: 'Ada'})
         RETURN COLLECT { MATCH (p)-[:KNOWS]->(f:Person) RETURN f.name ORDER BY f.name ASC } AS friends,
                COLLECT { WITH p MATCH (p)-[:KNOWS]->(f:Person) RETURN f.name ORDER BY f.age DESC LIMIT 1 } AS oldest",
    ));
    assert_eq!(coll.rows.len(), 1);
    assert_eq!(
        coll.rows[0][0],
        EvalValue::Scalar(PropertyValue::List(vec![
            PropertyValue::from("Bora"),
            PropertyValue::from("Cem"),
        ]))
    );
    assert_eq!(
        coll.rows[0][1],
        EvalValue::Scalar(PropertyValue::List(vec![PropertyValue::from("Cem")]))
    );

    // COLLECT subquery returning != 1 column is rejected cleanly.
    assert!(matches!(
        engine.execute(
            &mut store,
            "MATCH (p:Person) RETURN COLLECT { MATCH (p)-[:KNOWS]->(f) RETURN f.name, f.age }"
        ),
        Err(GraphError::Planning(_))
    ));

    // Mutating clauses inside subquery expressions are rejected.
    assert!(matches!(
        engine.execute(&mut store, "RETURN EXISTS { CREATE (:Bad) }"),
        Err(GraphError::Planning(_))
    ));

    // 4. Built-in #52: `toStringOrNull(x)`
    let ts = ok(engine.execute(
        &mut store,
        "MATCH (p:Person {name: 'Ada'})
         RETURN toStringOrNull(42) AS i,
                toStringOrNull(3.5) AS f,
                toStringOrNull(true) AS b,
                toStringOrNull('ok') AS s,
                toStringOrNull(null) AS n,
                toStringOrNull([1, 2]) AS lst,
                toStringOrNull(p) AS node_null",
    ));
    assert_eq!(
        ts.rows,
        vec![vec![
            EvalValue::from("42"),
            EvalValue::from("3.5"),
            EvalValue::from("true"),
            EvalValue::from("ok"),
            EvalValue::null(),
            EvalValue::null(),
            EvalValue::null(),
        ]]
    );

    // 5. Built-in #53: `randomUUID()` — RFC-4122 v4 format & uniqueness
    let uuids = ok(engine.execute(
        &mut store,
        "UNWIND range(1, 50) AS i RETURN randomUUID() AS u",
    ));
    assert_eq!(uuids.rows.len(), 50);
    let mut seen_uuids: BTreeSet<String> = BTreeSet::new();
    for row in &uuids.rows {
        let u = match row[0].as_str() {
            Some(s) => s,
            None => panic!("expected String from randomUUID(), got {:?}", row[0]),
        };
        assert_eq!(u.len(), 36, "UUID must be 36 chars: {u}");
        let bytes = u.as_bytes();
        assert_eq!(bytes[8], b'-');
        assert_eq!(bytes[13], b'-');
        assert_eq!(bytes[18], b'-');
        assert_eq!(bytes[23], b'-');
        assert_eq!(bytes[14], b'4', "UUID version nibble must be 4: {u}");
        assert!(
            matches!(bytes[19], b'8' | b'9' | b'a' | b'b'),
            "UUID RFC-4122 variant must be 8/9/a/b: {u}"
        );
        assert!(seen_uuids.insert(u.to_owned()), "duplicate UUID: {u}");
    }

    // 6. Built-in #54: `date([str])`
    let dt = ok(engine.execute(
        &mut store,
        "RETURN date() AS today, date('2024-02-29') AS leap, date(null) AS nil",
    ));
    assert_eq!(dt.rows.len(), 1);
    let today = match dt.rows[0][0].as_str() {
        Some(s) => s,
        None => panic!("expected String from date()"),
    };
    assert_eq!(today.len(), 10, "expected YYYY-MM-DD, got {today}");
    assert_eq!(&today[4..5], "-");
    assert_eq!(&today[7..8], "-");
    assert_eq!(dt.rows[0][1], EvalValue::from("2024-02-29"));
    assert_eq!(dt.rows[0][2], EvalValue::null());

    // Invalid calendar dates fail cleanly with Execution error.
    assert!(matches!(
        engine.execute(&mut store, "RETURN date('2023-02-29')"),
        Err(GraphError::Execution(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "RETURN date('2024-13-01')"),
        Err(GraphError::Execution(_))
    ));
    assert!(matches!(
        engine.execute(&mut store, "RETURN date('not-a-date')"),
        Err(GraphError::Execution(_))
    ));
}
