//! End-to-end Cypher query engine integration tests against real `graph_storage::InMemoryGraphStore`
//! (both pure in-memory and WAL-backed persistent stores) and an independent `GraphStore` stub.

use graph_core::{
    AdjEntry, Direction, Edge, EdgeId, GraphError, GraphStore, Node, NodeId, PropertyMap,
    PropertyValue, Result,
};
use graph_engine::{EvalValue, ExecutionConfig, PhysicalPlan, QueryEngine};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::ops::ControlFlow;
use tempfile::tempdir;

fn ok<T, E: std::fmt::Display>(res: std::result::Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(e) => panic!("unexpected error: {e}"),
    }
}

/// Independent minimal `GraphStore` proving `QueryEngine` works strictly through the trait.
#[derive(Debug, Default)]
struct MinimalStubStore {
    nodes: Vec<Option<Node>>,
    edges: Vec<Option<Edge>>,
}

impl GraphStore for MinimalStubStore {
    fn get_node(&self, id: NodeId) -> Option<&Node> {
        self.nodes
            .get(id.as_u64() as usize)
            .and_then(|n| n.as_ref())
    }
    fn get_edge(&self, id: EdgeId) -> Option<&Edge> {
        self.edges
            .get(id.as_u64() as usize)
            .and_then(|e| e.as_ref())
    }
    fn node_count(&self) -> usize {
        self.nodes.iter().filter(|n| n.is_some()).count()
    }
    fn edge_count(&self) -> usize {
        self.edges.iter().filter(|e| e.is_some()).count()
    }
    fn label_count(&self, label: &str) -> usize {
        self.nodes
            .iter()
            .filter_map(|n| n.as_ref())
            .filter(|n| n.has_label(label))
            .count()
    }
    fn degree(&self, node: NodeId, direction: Direction) -> usize {
        self.neighbors(node, direction, None).len()
    }
    fn all_node_ids(&self) -> Vec<NodeId> {
        self.nodes
            .iter()
            .filter_map(|n| n.as_ref().map(|x| x.id))
            .collect()
    }
    fn all_edge_ids(&self) -> Vec<EdgeId> {
        self.edges
            .iter()
            .filter_map(|e| e.as_ref().map(|x| x.id))
            .collect()
    }
    fn nodes_by_label(&self, label: &str) -> Vec<NodeId> {
        self.nodes
            .iter()
            .filter_map(|n| n.as_ref())
            .filter(|n| n.has_label(label))
            .map(|n| n.id)
            .collect()
    }
    fn neighbors(
        &self,
        node: NodeId,
        direction: Direction,
        rel_type: Option<&str>,
    ) -> Vec<AdjEntry> {
        let mut out = Vec::new();
        for edge in self.edges.iter().filter_map(|e| e.as_ref()) {
            if let Some(rt) = rel_type {
                if edge.rel_type != rt {
                    continue;
                }
            }
            match direction {
                Direction::Outgoing if edge.src == node => {
                    out.push(AdjEntry::new(edge.id, edge.dst, Direction::Outgoing));
                }
                Direction::Incoming if edge.dst == node => {
                    out.push(AdjEntry::new(edge.id, edge.src, Direction::Incoming));
                }
                Direction::Both => {
                    if edge.src == node {
                        out.push(AdjEntry::new(edge.id, edge.dst, Direction::Outgoing));
                    } else if edge.dst == node {
                        out.push(AdjEntry::new(edge.id, edge.src, Direction::Incoming));
                    }
                }
                _ => {}
            }
        }
        out
    }
    fn create_node(&mut self, labels: Vec<String>, properties: PropertyMap) -> Result<NodeId> {
        let id = NodeId::new(self.nodes.len() as u64);
        self.nodes.push(Some(Node::new(id, labels, properties)));
        Ok(id)
    }
    fn create_edge(
        &mut self,
        src: NodeId,
        dst: NodeId,
        rel_type: String,
        properties: PropertyMap,
    ) -> Result<EdgeId> {
        let id = EdgeId::new(self.edges.len() as u64);
        self.edges
            .push(Some(Edge::new(id, src, dst, rel_type, properties)));
        Ok(id)
    }
    fn set_node_property(&mut self, id: NodeId, key: String, value: PropertyValue) -> Result<()> {
        let node = self
            .nodes
            .get_mut(id.as_u64() as usize)
            .and_then(|s| s.as_mut())
            .ok_or(GraphError::NodeNotFound(id))?;
        node.properties.insert(key, value);
        Ok(())
    }
    fn remove_node_property(&mut self, id: NodeId, key: &str) -> Result<()> {
        let node = self
            .nodes
            .get_mut(id.as_u64() as usize)
            .and_then(|s| s.as_mut())
            .ok_or(GraphError::NodeNotFound(id))?;
        node.properties.remove(key);
        Ok(())
    }
    fn add_node_label(&mut self, id: NodeId, label: String) -> Result<()> {
        let node = self
            .nodes
            .get_mut(id.as_u64() as usize)
            .and_then(|s| s.as_mut())
            .ok_or(GraphError::NodeNotFound(id))?;
        if !node.has_label(&label) {
            node.labels.push(label);
        }
        Ok(())
    }
    fn remove_node_label(&mut self, id: NodeId, label: &str) -> Result<()> {
        let node = self
            .nodes
            .get_mut(id.as_u64() as usize)
            .and_then(|s| s.as_mut())
            .ok_or(GraphError::NodeNotFound(id))?;
        node.labels.retain(|l| l != label);
        Ok(())
    }
    fn set_edge_property(&mut self, id: EdgeId, key: String, value: PropertyValue) -> Result<()> {
        let edge = self
            .edges
            .get_mut(id.as_u64() as usize)
            .and_then(|s| s.as_mut())
            .ok_or(GraphError::EdgeNotFound(id))?;
        edge.properties.insert(key, value);
        Ok(())
    }
    fn remove_edge_property(&mut self, id: EdgeId, key: &str) -> Result<()> {
        let edge = self
            .edges
            .get_mut(id.as_u64() as usize)
            .and_then(|s| s.as_mut())
            .ok_or(GraphError::EdgeNotFound(id))?;
        edge.properties.remove(key);
        Ok(())
    }
    fn delete_edge(&mut self, id: EdgeId) -> Result<()> {
        let slot = self
            .edges
            .get_mut(id.as_u64() as usize)
            .ok_or(GraphError::EdgeNotFound(id))?;
        *slot = None;
        Ok(())
    }
    fn delete_node(&mut self, id: NodeId) -> Result<()> {
        if !self.neighbors(id, Direction::Both, None).is_empty() {
            return Err(GraphError::NodeHasIncidentEdges(id));
        }
        if let Some(slot) = self.nodes.get_mut(id.as_u64() as usize) {
            *slot = None;
        }
        Ok(())
    }
    fn detach_delete_node(&mut self, id: NodeId) -> Result<()> {
        for slot in &mut self.edges {
            if let Some(e) = slot {
                if e.src == id || e.dst == id {
                    *slot = None;
                }
            }
        }
        if let Some(slot) = self.nodes.get_mut(id.as_u64() as usize) {
            *slot = None;
        }
        Ok(())
    }
    fn for_each_node_id(&self, f: &mut dyn FnMut(NodeId) -> ControlFlow<()>) {
        for n in self.nodes.iter().filter_map(|x| x.as_ref()) {
            if f(n.id).is_break() {
                break;
            }
        }
    }
}

#[test]
fn end_to_end_cypher_on_minimal_stub_store() {
    let mut store = MinimalStubStore::default();
    let engine = QueryEngine::new();

    let c = ok(engine.execute(
        &mut store,
        "CREATE (a:Person {name: 'Alice', age: 30})-[:KNOWS {since: 2020}]->(b:Person {name: 'Bob', age: 25})",
    ));
    assert_eq!(c.stats.nodes_created, 2);
    assert_eq!(c.stats.edges_created, 1);

    let r = ok(engine.execute(
        &mut store,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE a.age > b.age RETURN a.name AS src, type(r) AS rel, b.name AS dst",
    ));
    assert_eq!(r.columns, vec!["src", "rel", "dst"]);
    assert_eq!(
        r.rows,
        vec![vec![
            EvalValue::from("Alice"),
            EvalValue::from("KNOWS"),
            EvalValue::from("Bob"),
        ]]
    );
}

#[test]
fn full_crud_and_match_where_return_on_in_memory_graph_store() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    // CREATE graph with nodes, multi-labels, and directed edges
    let res = ok(engine.execute(
        &mut store,
        r#"
        CREATE
            (a:Person {name: "Alice", age: 31, city: "Istanbul"}),
            (b:Person {name: "Bob", age: 27, city: "Ankara"}),
            (c:Person {name: "Carol", age: 35, city: "Istanbul"}),
            (d:Person {name: "Dave", age: 22, city: "Izmir"}),
            (comp:Company {name: "GraphCorp"}),
            (a)-[:KNOWS {since: 2019}]->(b),
            (b)-[:KNOWS {since: 2021}]->(c),
            (c)-[:KNOWS {since: 2022}]->(d),
            (c)-[:KNOWS {since: 2023}]->(a),
            (a)-[:WORKS_AT]->(comp),
            (c)-[:WORKS_AT]->(comp)
        "#,
    ));
    assert_eq!(res.stats.nodes_created, 5);
    assert_eq!(res.stats.edges_created, 6);

    // Filtered MATCH + ORDER BY + SKIP + LIMIT
    let q1 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (p:Person)
        WHERE p.age >= 27 AND (p.city = "Istanbul" OR p.name STARTS WITH "B")
        RETURN p.name AS name, p.age AS age
        ORDER BY age DESC
        SKIP 1
        LIMIT 2
        "#,
    ));
    assert_eq!(q1.columns, vec!["name", "age"]);
    assert_eq!(
        q1.rows,
        vec![
            vec![EvalValue::from("Alice"), EvalValue::from(31_i64)],
            vec![EvalValue::from("Bob"), EvalValue::from(27_i64)],
        ]
    );

    // Variable-length *1..3 with cycle safety + path variable + size/length
    let q2 = ok(engine.execute(
        &mut store,
        r#"
        MATCH p = (a:Person {name: "Alice"})-[r:KNOWS*1..3]->(b:Person)
        RETURN b.name AS name, size(r) AS hops, length(p) AS plen
        ORDER BY hops ASC, name ASC
        "#,
    ));
    assert_eq!(
        q2.rows,
        vec![
            vec![
                EvalValue::from("Bob"),
                EvalValue::from(1_i64),
                EvalValue::from(1_i64)
            ],
            vec![
                EvalValue::from("Carol"),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64)
            ],
            vec![
                EvalValue::from("Alice"),
                EvalValue::from(3_i64),
                EvalValue::from(3_i64)
            ],
            vec![
                EvalValue::from("Dave"),
                EvalValue::from(3_i64),
                EvalValue::from(3_i64)
            ],
        ]
    );

    // MATCH ... CREATE referencing previously matched nodes
    let q3 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (b:Person {name: "Bob"}), (comp:Company {name: "GraphCorp"})
        CREATE (b)-[w:WORKS_AT {role: "Engineer"}]->(comp)
        RETURN b.name AS employee, w.role AS role, comp.name AS company
        "#,
    ));
    assert_eq!(q3.stats.nodes_created, 0);
    assert_eq!(q3.stats.edges_created, 1);
    assert_eq!(
        q3.rows,
        vec![vec![
            EvalValue::from("Bob"),
            EvalValue::from("Engineer"),
            EvalValue::from("GraphCorp"),
        ]]
    );

    // SET property, SET null (remove property), SET :Label
    let q4 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (d:Person {name: "Dave"})
        SET d.age = d.age + 1, d.city = null, d:Intern
        RETURN d.name AS name, d.age AS age, d.city IS NULL AS city_removed, d:Intern AS is_intern, labels(d) AS lbls
        "#,
    ));
    assert_eq!(q4.stats.properties_set, 2);
    assert_eq!(q4.stats.labels_added, 1);
    assert_eq!(
        q4.rows,
        vec![vec![
            EvalValue::from("Dave"),
            EvalValue::from(23_i64),
            EvalValue::from(true),
            EvalValue::from(true),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from("Person"),
                PropertyValue::from("Intern"),
            ])),
        ]]
    );

    // Aggregation: COUNT(*), COUNT(expr), COUNT(DISTINCT expr), ORDER BY aggregate
    let q5 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (p:Person)
        RETURN p.city AS city, count(*) AS total, count(p.city) AS non_null_city
        ORDER BY total DESC, city ASC
        "#,
    ));
    assert_eq!(
        q5.rows,
        vec![
            vec![
                EvalValue::from("Istanbul"),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64)
            ],
            vec![
                EvalValue::from("Ankara"),
                EvalValue::from(1_i64),
                EvalValue::from(1_i64)
            ],
            vec![
                EvalValue::null(),
                EvalValue::from(1_i64),
                EvalValue::from(0_i64)
            ],
        ]
    );

    // DISTINCT + string functions + IN
    let q6 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (p:Person)
        WHERE p.city IS NOT NULL AND p.name IN ["Alice", "Bob", "Carol"]
        RETURN DISTINCT toUpper(p.city) AS upper_city
        ORDER BY upper_city ASC
        "#,
    ));
    assert_eq!(
        q6.rows,
        vec![
            vec![EvalValue::from("ANKARA")],
            vec![EvalValue::from("ISTANBUL")],
        ]
    );

    // Plain DELETE on node with incident edges must fail
    let del_err = engine.execute(&mut store, r#"MATCH (a:Person {name: "Alice"}) DELETE a"#);
    assert!(matches!(del_err, Err(GraphError::NodeHasIncidentEdges(_))));

    // DELETE edge + node together succeeds when all incident edges of Dave are deleted
    let del_dave = ok(engine.execute(
        &mut store,
        r#"MATCH (c:Person)-[r:KNOWS]->(d:Person {name: "Dave"}) DELETE r, d"#,
    ));
    assert_eq!(del_dave.stats.edges_deleted, 1);
    assert_eq!(del_dave.stats.nodes_deleted, 1);

    // DETACH DELETE removes Company and all 3 WORKS_AT edges
    let del_comp = ok(engine.execute(
        &mut store,
        r#"MATCH (comp:Company {name: "GraphCorp"}) DETACH DELETE comp"#,
    ));
    assert_eq!(del_comp.stats.nodes_deleted, 1);
    assert_eq!(del_comp.stats.edges_deleted, 3);

    let remaining = ok(engine.execute(&mut store, "MATCH (n) RETURN count(*) AS cnt"));
    assert_eq!(remaining.rows, vec![vec![EvalValue::from(3_i64)]]);
}

#[test]
fn planner_uses_property_index_seek_vs_label_scan_on_real_storage() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::new();

    for i in 0..100_i64 {
        let mut props = PropertyMap::new();
        props.insert("uid".to_owned(), PropertyValue::from(i));
        props.insert("age".to_owned(), PropertyValue::from(20 + (i % 50)));
        ok(store.create_node(vec!["Person".to_owned()], props));
    }
    let comp_id = ok(store.create_node(
        vec!["Company".to_owned()],
        PropertyMap::from([("name".to_owned(), PropertyValue::from("SmallCo"))]),
    ));
    let target_person = NodeId::new(42);
    ok(store.create_edge(
        target_person,
        comp_id,
        "WORKS_AT".to_owned(),
        PropertyMap::new(),
    ));

    // Before creating property index: Person(100) vs Company(1) -> LabelScan on Company!
    let plan_before = ok(engine.explain(
        &store,
        "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE p.uid = 42 RETURN p.uid, c.name",
    ));
    let before_txt = plan_before.explain();
    assert!(
        before_txt.contains("LabelScan (c:Company)"),
        "expected cardinality-based LabelScan on smaller Company label before index, got:\n{before_txt}"
    );
    assert!(!before_txt.contains("PropertyIndexSeek"));

    // After creating secondary index on (Person, uid): planner switches to PropertyIndexSeek!
    store.create_property_index("Person", "uid");
    let plan_after = ok(engine.explain(
        &store,
        "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE p.uid = 42 RETURN p.uid, c.name",
    ));
    let after_txt = plan_after.explain();
    assert!(
        after_txt.contains("PropertyIndexSeek (p:Person {uid = 42})"),
        "expected PropertyIndexSeek on indexed (Person, uid), got:\n{after_txt}"
    );

    // Execute both normal equality and Int/Float cross-type equality (42.0 == 42)
    let res = ok(engine.execute(
        &mut store,
        "MATCH (p:Person)-[:WORKS_AT]->(c:Company) WHERE p.uid = 42.0 RETURN p.uid AS uid, c.name AS company",
    ));
    assert_eq!(
        res.rows,
        vec![vec![EvalValue::from(42_i64), EvalValue::from("SmallCo")]]
    );

    // Verify top-level standalone single-node index seek matches exact PhysicalPlan variant
    let seek_plan = ok(engine.explain(&store, "MATCH (p:Person {uid: 7}) RETURN p.age"));
    match seek_plan {
        PhysicalPlan::Project { input, .. } => {
            assert!(matches!(
                input.as_ref(),
                PhysicalPlan::PropertyIndexSeek {
                    label,
                    property,
                    ..
                } if label == "Person" && property == "uid"
            ));
        }
        other => panic!("expected Project over PropertyIndexSeek, got {other:?}"),
    }
}

#[test]
fn persistent_wal_reopen_preserves_cypher_query_results() {
    let dir = ok(tempdir());
    let wal_path = dir.path().join("engine_test.wal");
    let engine = QueryEngine::new();

    {
        let mut store = ok(InMemoryGraphStore::open(StorageConfig::persistent(
            &wal_path,
            SyncMode::Fsync,
        )));
        ok(engine.execute(
            &mut store,
            r#"CREATE (a:Person {name: "Deniz", score: 10})-[:LIKES]->(b:Topic {title: "Rust"})"#,
        ));
        ok(engine.execute(
            &mut store,
            r#"MATCH (a:Person {name: "Deniz"}) SET a.score = a.score * 5, a:Builder"#,
        ));
    }

    // Reopen from WAL and query with Cypher
    let mut reopened = ok(InMemoryGraphStore::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));
    let res = ok(engine.execute(
        &mut reopened,
        r#"MATCH (a:Builder)-[:LIKES]->(t:Topic) RETURN a.name, a.score, t.title"#,
    ));
    assert_eq!(
        res.rows,
        vec![vec![
            EvalValue::from("Deniz"),
            EvalValue::from(50_i64),
            EvalValue::from("Rust"),
        ]]
    );
}

#[test]
fn multi_rel_types_undirected_self_loop_and_error_handling() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let engine = QueryEngine::with_config(ExecutionConfig {
        max_unbounded_hops: 5,
    });

    ok(engine.execute(
        &mut store,
        r#"
        CREATE
            (a:Node {name: "A"}),
            (b:Node {name: "B"}),
            (c:Node {name: "C"}),
            (a)-[:FOLLOWS]->(b),
            (b)-[:MENTIONS]->(c),
            (a)-[:SELF]->(a)
        "#,
    ));

    // Multi-type `:FOLLOWS|MENTIONS` with `*1..2`
    let r1 = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Node {name: "A"})-[:FOLLOWS|MENTIONS*1..2]->(x:Node)
        RETURN x.name AS name ORDER BY name ASC
        "#,
    ));
    assert_eq!(
        r1.rows,
        vec![vec![EvalValue::from("B")], vec![EvalValue::from("C")]]
    );

    // Undirected self-loop should be visited once, not twice
    let r2 = ok(engine.execute(
        &mut store,
        r#"MATCH (a:Node {name: "A"})-[r:SELF]-(b:Node) RETURN count(*) AS cnt"#,
    ));
    assert_eq!(r2.rows, vec![vec![EvalValue::from(1_i64)]]);

    // Aggregate in WHERE is rejected with Planning error
    let agg_err = engine.execute(&mut store, "MATCH (n) WHERE count(*) > 0 RETURN n");
    assert!(matches!(agg_err, Err(GraphError::Planning(_))));

    // Undirected CREATE is rejected with Planning error
    let create_err = engine.execute(&mut store, "CREATE (a:Node)-[:BAD]-(b:Node)");
    assert!(matches!(create_err, Err(GraphError::Planning(_))));

    // Parse error surfaces cleanly with line/column
    let parse_err = engine.execute(&mut store, "MATCH (n:Person WHERE");
    assert!(matches!(parse_err, Err(GraphError::Parse { .. })));

    // Division by zero surfaces cleanly as Execution error
    let div_err = engine.execute(&mut store, "RETURN 10 / 0");
    assert!(matches!(div_err, Err(GraphError::Execution(_))));

    // Standalone arithmetic & formatting table check
    let math = ok(engine.execute(
        &mut store,
        r#"RETURN 2 + 3 * 4 AS val, toLower("CYPHER") + "!" AS shout, id(null) AS nid"#,
    ));
    assert_eq!(
        math.rows,
        vec![vec![
            EvalValue::from(14_i64),
            EvalValue::from("cypher!"),
            EvalValue::null(),
        ]]
    );
    let table = math.format_table();
    assert!(table.contains("val"));
    assert!(table.contains("14"));
    assert!(table.contains("\"cypher!\""));
    assert!(table.contains("null"));
}

#[test]
fn three_hop_cycle_closure_reverse_anchored_path_edge_set_and_zero_hop() {
    let mut store = InMemoryGraphStore::new_in_memory();
    store.create_property_index("Person", "uid");
    let engine = QueryEngine::new();

    // Empty store COUNT(*) must return 1 row with 0.
    let empty_cnt = ok(engine.execute(&mut store, "MATCH (p:Person) RETURN count(*) AS cnt"));
    assert_eq!(empty_cnt.rows, vec![vec![EvalValue::from(0_i64)]]);

    ok(engine.execute(
        &mut store,
        r#"
        CREATE
            (a:Person {uid: 1, name: "Alice"}),
            (b:Person {uid: 2, name: "Bob"}),
            (c:Person {uid: 3, name: "Carol"}),
            (d:Person {uid: 4, name: "Dave"}),
            (a)-[r1:KNOWS {weight: 10}]->(b),
            (b)-[r2:KNOWS {weight: 20}]->(c),
            (c)-[r3:KNOWS {weight: 30}]->(a),
            (c)-[r4:KNOWS {weight: 40}]->(d)
        "#,
    ));

    // 3-hop triangle cycle closure (a)->(b)->(c)->(a)
    let tri = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person)-[:KNOWS]->(b:Person)-[:KNOWS]->(c:Person)-[:KNOWS]->(a)
        WHERE a.uid = 1
        RETURN a.name, b.name, c.name
        "#,
    ));
    assert_eq!(
        tri.rows,
        vec![vec![
            EvalValue::from("Alice"),
            EvalValue::from("Bob"),
            EvalValue::from("Carol"),
        ]]
    );

    // Reverse-anchored named path: b has indexed uid=4 so planner anchors on b and expands backwards!
    let rev_plan = ok(engine.explain(
        &store,
        "MATCH p = (a:Person)-[:KNOWS*1..3]->(b:Person {uid: 4}) RETURN a.name AS start_name, length(p) AS len, p",
    ));
    assert!(
        rev_plan
            .explain()
            .contains("PropertyIndexSeek (b:Person {uid = 4})"),
        "expected reverse-anchored index seek on b, got:\n{}",
        rev_plan.explain()
    );
    let rev_res = ok(engine.execute_plan(&mut store, &rev_plan));
    // Paths ending at Dave (uid=4) of length 1..3: Carol->Dave (1), Bob->Carol->Dave (2), Alice->Bob->Carol->Dave (3)
    assert_eq!(rev_res.rows.len(), 3);
    for row in &rev_res.rows {
        if let Some((nodes, edges)) = row[2].as_path() {
            assert_eq!(nodes.len(), edges.len() + 1);
            // Path MUST end at Dave (uid=4) even though execution expanded backwards from Dave!
            let last_node = nodes.last().and_then(|&id| store.get_node(id));
            assert_eq!(
                last_node.and_then(|n| n.property("name")),
                Some(&PropertyValue::from("Dave"))
            );
        } else {
            panic!("expected EvalValue::Path in column 2");
        }
    }

    // Zero-hop *0..1 includes the start node itself
    let zero_hop = ok(engine.execute(
        &mut store,
        r#"MATCH (a:Person {uid: 1})-[:KNOWS*0..1]->(b:Person) RETURN b.uid AS uid ORDER BY uid ASC"#,
    ));
    assert_eq!(
        zero_hop.rows,
        vec![vec![EvalValue::from(1_i64)], vec![EvalValue::from(2_i64)]]
    );

    // Edge SET property & remove via null, plus multiple MATCH clauses
    let edge_upd = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {uid: 1})
        MATCH (a)-[r:KNOWS]->(b:Person {uid: 2})
        SET r.weight = r.weight + 5, r.temp = "yes"
        RETURN r.weight, r.temp
        "#,
    ));
    assert_eq!(
        edge_upd.rows,
        vec![vec![EvalValue::from(15_i64), EvalValue::from("yes")]]
    );

    let edge_rm = ok(engine.execute(
        &mut store,
        r#"
        MATCH (a:Person {uid: 1})-[r:KNOWS]->(b:Person {uid: 2})
        SET r.temp = null
        RETURN r.temp IS NULL AS removed, r.weight AS weight
        "#,
    ));
    assert_eq!(
        edge_rm.rows,
        vec![vec![EvalValue::from(true), EvalValue::from(15_i64)]]
    );

    // Direct self-loop pattern MATCH (x)-[r:LOOP]->(x)
    ok(engine.execute(
        &mut store,
        r#"MATCH (d:Person {uid: 4}) CREATE (d)-[:LOOP]->(d)"#,
    ));
    let loop_res = ok(engine.execute(
        &mut store,
        r#"MATCH (x:Person)-[r:LOOP]->(x) RETURN x.name, type(r)"#,
    ));
    assert_eq!(
        loop_res.rows,
        vec![vec![EvalValue::from("Dave"), EvalValue::from("LOOP")]]
    );
}
