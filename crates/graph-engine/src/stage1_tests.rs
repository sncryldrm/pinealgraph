//! Stage 1 unit tests verifying planner, executor, expressions, traversals, and mutations
//! strictly against an internal `MockStore` implementing `graph_core::GraphStore`.

use crate::executor::{ExecutionConfig, Executor};
use crate::plan::{
    LengthSpec, LogicalPlan, NodeSpec, PatternSpec, PhysicalPlan, PlanBinaryOp, PlanExpr,
    PlanUnaryOp, Planner, RelSpec, ReturnSpec, SetSpec, SortSpec,
};
use crate::result::EvalValue;
use graph_core::{
    AdjEntry, Direction, Edge, EdgeId, GraphError, GraphStore, Node, NodeId, PropertyMap,
    PropertyValue, Result,
};
use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;

/// Minimal in-memory `GraphStore` used strictly for unit testing `graph-engine` in isolation.
#[derive(Debug, Default)]
struct MockStore {
    nodes: Vec<Option<Node>>,
    edges: Vec<Option<Edge>>,
    indexed_props: HashSet<(String, String)>,
}

impl MockStore {
    fn new() -> Self {
        Self::default()
    }

    fn create_property_index(&mut self, label: &str, key: &str) {
        self.indexed_props
            .insert((label.to_owned(), key.to_owned()));
    }

    fn add_node(&mut self, labels: &[&str], props: Vec<(&str, PropertyValue)>) -> NodeId {
        let mut map = PropertyMap::new();
        for (k, v) in props {
            map.insert(k.to_owned(), v);
        }
        let labels_vec = labels.iter().map(|s| (*s).to_owned()).collect();
        ok(self.create_node(labels_vec, map))
    }

    fn add_edge(
        &mut self,
        src: NodeId,
        dst: NodeId,
        rel_type: &str,
        props: Vec<(&str, PropertyValue)>,
    ) -> EdgeId {
        let mut map = PropertyMap::new();
        for (k, v) in props {
            map.insert(k.to_owned(), v);
        }
        ok(self.create_edge(src, dst, rel_type.to_owned(), map))
    }
}

impl GraphStore for MockStore {
    fn get_node(&self, id: NodeId) -> Option<&Node> {
        self.nodes
            .get(id.as_u64() as usize)
            .and_then(|slot| slot.as_ref())
    }

    fn get_edge(&self, id: EdgeId) -> Option<&Edge> {
        self.edges
            .get(id.as_u64() as usize)
            .and_then(|slot| slot.as_ref())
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
            .filter_map(|n| n.as_ref().map(|node| node.id))
            .collect()
    }

    fn all_edge_ids(&self) -> Vec<EdgeId> {
        self.edges
            .iter()
            .filter_map(|e| e.as_ref().map(|edge| edge.id))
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
                Direction::Outgoing => {
                    if edge.src == node {
                        out.push(AdjEntry::new(edge.id, edge.dst, Direction::Outgoing));
                    }
                }
                Direction::Incoming => {
                    if edge.dst == node {
                        out.push(AdjEntry::new(edge.id, edge.src, Direction::Incoming));
                    }
                }
                Direction::Both => {
                    if edge.src == node {
                        out.push(AdjEntry::new(edge.id, edge.dst, Direction::Outgoing));
                    } else if edge.dst == node {
                        out.push(AdjEntry::new(edge.id, edge.src, Direction::Incoming));
                    }
                }
            }
        }
        out
    }

    fn has_property_index(&self, label: &str, key: &str) -> bool {
        self.indexed_props
            .contains(&(label.to_owned(), key.to_owned()))
    }

    fn for_each_node_by_property(
        &self,
        label: &str,
        key: &str,
        value: &PropertyValue,
        f: &mut dyn FnMut(NodeId) -> ControlFlow<()>,
    ) {
        for node in self.nodes.iter().filter_map(|n| n.as_ref()) {
            if node.has_label(label) {
                if let Some(prop) = node.property(key) {
                    if prop.eq_cypher(value) == Some(true) && f(node.id).is_break() {
                        break;
                    }
                }
            }
        }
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
        if self.get_node(src).is_none() {
            return Err(GraphError::NodeNotFound(src));
        }
        if self.get_node(dst).is_none() {
            return Err(GraphError::NodeNotFound(dst));
        }
        let id = EdgeId::new(self.edges.len() as u64);
        self.edges
            .push(Some(Edge::new(id, src, dst, rel_type, properties)));
        Ok(id)
    }

    fn set_node_property(&mut self, id: NodeId, key: String, value: PropertyValue) -> Result<()> {
        if value.is_null() {
            return self.remove_node_property(id, &key);
        }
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
        if value.is_null() {
            return self.remove_edge_property(id, &key);
        }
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
        if slot.is_none() {
            return Err(GraphError::EdgeNotFound(id));
        }
        *slot = None;
        Ok(())
    }

    fn delete_node(&mut self, id: NodeId) -> Result<()> {
        if self.get_node(id).is_none() {
            return Err(GraphError::NodeNotFound(id));
        }
        if !self.neighbors(id, Direction::Both, None).is_empty() {
            return Err(GraphError::NodeHasIncidentEdges(id));
        }
        if let Some(slot) = self.nodes.get_mut(id.as_u64() as usize) {
            *slot = None;
        }
        Ok(())
    }

    fn detach_delete_node(&mut self, id: NodeId) -> Result<()> {
        if self.get_node(id).is_none() {
            return Err(GraphError::NodeNotFound(id));
        }
        for slot in &mut self.edges {
            if let Some(edge) = slot {
                if edge.src == id || edge.dst == id {
                    *slot = None;
                }
            }
        }
        if let Some(slot) = self.nodes.get_mut(id.as_u64() as usize) {
            *slot = None;
        }
        Ok(())
    }
}

fn ok<T, E: std::fmt::Display>(res: std::result::Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(e) => panic!("unexpected error: {e}"),
    }
}

fn node_spec(var: Option<&str>, labels: &[&str]) -> NodeSpec {
    NodeSpec {
        variable: var.map(str::to_owned),
        labels: labels.iter().map(|s| (*s).to_owned()).collect(),
        label_disjunctions: Vec::new(),
        properties: Vec::new(),
    }
}

fn rel_spec(
    var: Option<&str>,
    rel_types: &[&str],
    direction: Direction,
    length: Option<LengthSpec>,
) -> RelSpec {
    RelSpec {
        variable: var.map(str::to_owned),
        rel_types: rel_types.iter().map(|s| (*s).to_owned()).collect(),
        direction,
        length,
        properties: Vec::new(),
    }
}

fn prop_expr(var: &str, key: &str) -> PlanExpr {
    PlanExpr::Property {
        expr: Box::new(PlanExpr::Variable(var.to_owned())),
        key: key.to_owned(),
    }
}

fn ret_item(expr: PlanExpr, alias: Option<&str>) -> ReturnSpec {
    let output_name = alias.map(str::to_owned).unwrap_or_else(|| expr.to_string());
    ReturnSpec {
        expr,
        alias: alias.map(str::to_owned),
        output_name,
    }
}

#[test]
fn planner_selects_smaller_label_as_anchor() {
    let mut store = MockStore::new();
    let c0 = store.add_node(&["Company"], vec![("name", PropertyValue::from("Acme"))]);
    for i in 0..50_i64 {
        let p = store.add_node(&["Person"], vec![("uid", PropertyValue::from(i))]);
        store.add_edge(p, c0, "WORKS_AT", vec![]);
    }

    let logical = LogicalPlan::Match {
        input: Box::new(LogicalPlan::SingleRow),
        patterns: vec![PatternSpec {
            shortest_path: None,
            path_var: None,
            start: node_spec(Some("p"), &["Person"]),
            segments: vec![(
                rel_spec(None, &["WORKS_AT"], Direction::Outgoing, None),
                node_spec(Some("c"), &["Company"]),
            )],
        }],
        predicate: None,
    };

    let plan = ok(Planner::new().plan(&store, &logical));
    let explanation = plan.explain();
    assert!(
        explanation.contains("LabelScan (c:Company)"),
        "expected smaller label Company as anchor, got:\n{explanation}"
    );
    assert!(
        explanation.contains("Expand (c)<-[:WORKS_AT]-(p:Person)"),
        "expected reverse expand from Company to Person, got:\n{explanation}"
    );
}

#[test]
fn planner_selects_property_index_seek_and_pushes_down_filters() {
    let mut store = MockStore::new();
    store.create_property_index("Person", "uid");

    let mut ids = Vec::new();
    for i in 0..20_i64 {
        ids.push(store.add_node(
            &["Person"],
            vec![
                ("uid", PropertyValue::from(i)),
                ("age", PropertyValue::from(20 + i)),
            ],
        ));
    }
    store.add_edge(ids[5], ids[12], "KNOWS", vec![]);
    store.add_edge(ids[15], ids[12], "KNOWS", vec![]);

    // WHERE a.age > 30 AND b.uid = 12
    let predicate = PlanExpr::Binary {
        left: Box::new(PlanExpr::Binary {
            left: Box::new(prop_expr("a", "age")),
            op: PlanBinaryOp::Gt,
            right: Box::new(PlanExpr::Literal(PropertyValue::from(30_i64))),
        }),
        op: PlanBinaryOp::And,
        right: Box::new(PlanExpr::Binary {
            left: Box::new(prop_expr("b", "uid")),
            op: PlanBinaryOp::Eq,
            right: Box::new(PlanExpr::Literal(PropertyValue::from(12_i64))),
        }),
    };

    let logical = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("a"), &["Person"]),
                segments: vec![(
                    rel_spec(None, &["KNOWS"], Direction::Outgoing, None),
                    node_spec(Some("b"), &["Person"]),
                )],
            }],
            predicate: Some(predicate),
        }),
        distinct: false,
        items: vec![ret_item(prop_expr("a", "uid"), Some("uid"))],
        order_by: vec![],
        skip: None,
        limit: None,
    };

    let plan = ok(Planner::new().plan(&store, &logical));
    let explanation = plan.explain();
    assert!(
        explanation.contains("PropertyIndexSeek (b:Person {uid = 12})"),
        "expected PropertyIndexSeek on b, got:\n{explanation}"
    );

    let res = ok(Executor::new().execute(&mut store, &plan));
    assert_eq!(res.columns, vec!["uid"]);
    assert_eq!(res.rows, vec![vec![EvalValue::from(15_i64)]]);
}

#[test]
fn planner_pushes_single_var_filters_below_cartesian_product() {
    let mut store = MockStore::new();
    store.add_node(
        &["Person"],
        vec![
            ("age", PropertyValue::from(40_i64)),
            ("city", PropertyValue::from("Istanbul")),
        ],
    );
    store.add_node(
        &["Company"],
        vec![
            ("size", PropertyValue::from(500_i64)),
            ("city", PropertyValue::from("Istanbul")),
        ],
    );

    // a.age > 30 AND b.size > 100 AND a.city = b.city
    let predicate = PlanExpr::and_all(vec![
        PlanExpr::Binary {
            left: Box::new(prop_expr("a", "age")),
            op: PlanBinaryOp::Gt,
            right: Box::new(PlanExpr::Literal(PropertyValue::from(30_i64))),
        },
        PlanExpr::Binary {
            left: Box::new(prop_expr("b", "size")),
            op: PlanBinaryOp::Gt,
            right: Box::new(PlanExpr::Literal(PropertyValue::from(100_i64))),
        },
        PlanExpr::Binary {
            left: Box::new(prop_expr("a", "city")),
            op: PlanBinaryOp::Eq,
            right: Box::new(prop_expr("b", "city")),
        },
    ]);

    let logical = LogicalPlan::Match {
        input: Box::new(LogicalPlan::SingleRow),
        patterns: vec![
            PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("a"), &["Person"]),
                segments: vec![],
            },
            PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("b"), &["Company"]),
                segments: vec![],
            },
        ],
        predicate,
    };

    let plan = ok(Planner::new().plan(&store, &logical));
    // Outer must be Filter(a.city = b.city) over CartesianProduct(Filter(a.age > 30), Filter(b.size > 100))
    match &plan {
        PhysicalPlan::Filter { input, .. } => match input.as_ref() {
            PhysicalPlan::CartesianProduct { left, right } => {
                assert!(matches!(left.as_ref(), PhysicalPlan::Filter { .. }));
                assert!(matches!(right.as_ref(), PhysicalPlan::Filter { .. }));
            }
            other => panic!("expected CartesianProduct under join Filter, got {other:?}"),
        },
        other => panic!("expected top-level join Filter, got {other:?}"),
    }
}

#[test]
fn multi_hop_and_var_length_cycle_safety() {
    let mut store = MockStore::new();
    let a = store.add_node(&["Person"], vec![("name", PropertyValue::from("A"))]);
    let b = store.add_node(&["Person"], vec![("name", PropertyValue::from("B"))]);
    let c = store.add_node(&["Person"], vec![("name", PropertyValue::from("C"))]);
    let d = store.add_node(&["Person"], vec![("name", PropertyValue::from("D"))]);

    // Cycle A -> B -> C -> A plus C -> D
    store.add_edge(a, b, "KNOWS", vec![]);
    store.add_edge(b, c, "KNOWS", vec![]);
    store.add_edge(c, a, "KNOWS", vec![]);
    store.add_edge(c, d, "KNOWS", vec![]);

    // 1..3 hops from A with path binding
    let logical = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: Some("p".to_owned()),
                start: NodeSpec {
                    variable: Some("a".to_owned()),
                    labels: vec!["Person".to_owned()],
                    label_disjunctions: vec![],
                    properties: vec![(
                        "name".to_owned(),
                        PlanExpr::Literal(PropertyValue::from("A")),
                    )],
                },
                segments: vec![(
                    rel_spec(
                        Some("r"),
                        &["KNOWS"],
                        Direction::Outgoing,
                        Some(LengthSpec::new(1, Some(3))),
                    ),
                    node_spec(Some("b"), &["Person"]),
                )],
            }],
            predicate: None,
        }),
        distinct: false,
        items: vec![
            ret_item(prop_expr("b", "name"), Some("target")),
            ret_item(
                PlanExpr::FunctionCall {
                    name: "size".to_owned(),
                    distinct: false,
                    args: vec![PlanExpr::Variable("r".to_owned())],
                },
                Some("hops"),
            ),
            ret_item(
                PlanExpr::FunctionCall {
                    name: "length".to_owned(),
                    distinct: false,
                    args: vec![PlanExpr::Variable("p".to_owned())],
                },
                Some("plen"),
            ),
        ],
        order_by: vec![
            SortSpec {
                expr: PlanExpr::Variable("hops".to_owned()),
                ascending: true,
            },
            SortSpec {
                expr: PlanExpr::Variable("target".to_owned()),
                ascending: true,
            },
        ],
        skip: None,
        limit: None,
    };

    let plan = ok(Planner::new().plan(&store, &logical));
    let res = ok(Executor::new().execute(&mut store, &plan));
    // Expected simple-edge paths of length 1..3 starting at A:
    // hop 1: B
    // hop 2: C
    // hop 3: A (via A->B->C->A), D (via A->B->C->D)
    assert_eq!(
        res.rows,
        vec![
            vec![
                EvalValue::from("B"),
                EvalValue::from(1_i64),
                EvalValue::from(1_i64)
            ],
            vec![
                EvalValue::from("C"),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64)
            ],
            vec![
                EvalValue::from("A"),
                EvalValue::from(3_i64),
                EvalValue::from(3_i64)
            ],
            vec![
                EvalValue::from("D"),
                EvalValue::from(3_i64),
                EvalValue::from(3_i64)
            ],
        ]
    );

    // Unbounded `*` on a cycle MUST terminate due to edge-isomorphism (max 4 edges exist).
    let unbounded = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: NodeSpec {
                    variable: Some("a".to_owned()),
                    labels: vec!["Person".to_owned()],
                    label_disjunctions: vec![],
                    properties: vec![(
                        "name".to_owned(),
                        PlanExpr::Literal(PropertyValue::from("A")),
                    )],
                },
                segments: vec![(
                    rel_spec(
                        None,
                        &["KNOWS"],
                        Direction::Outgoing,
                        Some(LengthSpec::new(1, None)),
                    ),
                    node_spec(Some("b"), &["Person"]),
                )],
            }],
            predicate: None,
        }),
        distinct: false,
        items: vec![ret_item(PlanExpr::CountStar, Some("cnt"))],
        order_by: vec![],
        skip: None,
        limit: None,
    };
    let uplan = ok(Planner::new().plan(&store, &unbounded));
    let ures = ok(Executor::new().execute(&mut store, &uplan));
    // Paths from A without repeating edges: B(1), C(2), A(3), D(3) -> 4 total paths!
    assert_eq!(ures.rows, vec![vec![EvalValue::from(4_i64)]]);

    // Safety guard test: long chain capped by ExecutionConfig::max_unbounded_hops.
    let mut chain_store = MockStore::new();
    let mut prev = chain_store.add_node(&["N"], vec![("i", PropertyValue::from(0_i64))]);
    for i in 1..=10_i64 {
        let next = chain_store.add_node(&["N"], vec![("i", PropertyValue::from(i))]);
        chain_store.add_edge(prev, next, "NEXT", vec![]);
        prev = next;
    }
    let chain_logical = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: NodeSpec {
                    variable: Some("s".to_owned()),
                    labels: vec!["N".to_owned()],
                    label_disjunctions: vec![],
                    properties: vec![(
                        "i".to_owned(),
                        PlanExpr::Literal(PropertyValue::from(0_i64)),
                    )],
                },
                segments: vec![(
                    rel_spec(
                        None,
                        &["NEXT"],
                        Direction::Outgoing,
                        Some(LengthSpec::new(1, None)),
                    ),
                    node_spec(Some("t"), &["N"]),
                )],
            }],
            predicate: None,
        }),
        distinct: false,
        items: vec![ret_item(PlanExpr::CountStar, Some("cnt"))],
        order_by: vec![],
        skip: None,
        limit: None,
    };
    let cplan = ok(Planner::new().plan(&chain_store, &chain_logical));
    let capped_exec = Executor::with_config(ExecutionConfig {
        max_unbounded_hops: 4,
    });
    let cres = ok(capped_exec.execute(&mut chain_store, &cplan));
    assert_eq!(cres.rows, vec![vec![EvalValue::from(4_i64)]]);
}

#[test]
fn undirected_edge_isomorphism_and_three_valued_logic_and_builtins() {
    let mut store = MockStore::new();
    let a = store.add_node(
        &["Person"],
        vec![
            ("name", PropertyValue::from("Alice")),
            ("age", PropertyValue::from(30_i64)),
        ],
    );
    let b = store.add_node(&["Person"], vec![("name", PropertyValue::from("Bob"))]); // missing age -> null
    store.add_edge(a, b, "KNOWS", vec![]);

    // Undirected 2-hop (x)-[:KNOWS]-(y)-[:KNOWS]-(z) must match 0 rows because only 1 edge exists!
    let two_hop_undir = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("x"), &["Person"]),
                segments: vec![
                    (
                        rel_spec(None, &["KNOWS"], Direction::Both, None),
                        node_spec(Some("y"), &["Person"]),
                    ),
                    (
                        rel_spec(None, &["KNOWS"], Direction::Both, None),
                        node_spec(Some("z"), &["Person"]),
                    ),
                ],
            }],
            predicate: None,
        }),
        distinct: false,
        items: vec![ret_item(PlanExpr::CountStar, Some("cnt"))],
        order_by: vec![],
        skip: None,
        limit: None,
    };
    let plan = ok(Planner::new().plan(&store, &two_hop_undir));
    let res = ok(Executor::new().execute(&mut store, &plan));
    assert_eq!(res.rows, vec![vec![EvalValue::from(0_i64)]]);

    // Three-valued logic, arithmetic, string ops, and built-ins via standalone Project(SingleRow).
    let exprs = vec![
        // false AND null -> false
        ret_item(
            PlanExpr::Binary {
                left: Box::new(PlanExpr::Literal(PropertyValue::Bool(false))),
                op: PlanBinaryOp::And,
                right: Box::new(PlanExpr::Literal(PropertyValue::Null)),
            },
            Some("c0"),
        ),
        // true OR null -> true
        ret_item(
            PlanExpr::Binary {
                left: Box::new(PlanExpr::Literal(PropertyValue::Bool(true))),
                op: PlanBinaryOp::Or,
                right: Box::new(PlanExpr::Literal(PropertyValue::Null)),
            },
            Some("c1"),
        ),
        // true AND null -> null
        ret_item(
            PlanExpr::Binary {
                left: Box::new(PlanExpr::Literal(PropertyValue::Bool(true))),
                op: PlanBinaryOp::And,
                right: Box::new(PlanExpr::Literal(PropertyValue::Null)),
            },
            Some("c2"),
        ),
        // null IN [] -> false
        ret_item(
            PlanExpr::Binary {
                left: Box::new(PlanExpr::Literal(PropertyValue::Null)),
                op: PlanBinaryOp::In,
                right: Box::new(PlanExpr::List(vec![])),
            },
            Some("c3"),
        ),
        // "Alice" STARTS WITH "Al" AND NOT ("Bob" ENDS WITH "z")
        ret_item(
            PlanExpr::Binary {
                left: Box::new(PlanExpr::Binary {
                    left: Box::new(PlanExpr::Literal(PropertyValue::from("Alice"))),
                    op: PlanBinaryOp::StartsWith,
                    right: Box::new(PlanExpr::Literal(PropertyValue::from("Al"))),
                }),
                op: PlanBinaryOp::And,
                right: Box::new(PlanExpr::Unary {
                    op: PlanUnaryOp::Not,
                    expr: Box::new(PlanExpr::Binary {
                        left: Box::new(PlanExpr::Literal(PropertyValue::from("Bob"))),
                        op: PlanBinaryOp::EndsWith,
                        right: Box::new(PlanExpr::Literal(PropertyValue::from("z"))),
                    }),
                }),
            },
            Some("c4"),
        ),
        // toLower("HeLLo") + " " + toUpper("world")
        ret_item(
            PlanExpr::Binary {
                left: Box::new(PlanExpr::Binary {
                    left: Box::new(PlanExpr::FunctionCall {
                        name: "toLower".to_owned(),
                        distinct: false,
                        args: vec![PlanExpr::Literal(PropertyValue::from("HeLLo"))],
                    }),
                    op: PlanBinaryOp::Add,
                    right: Box::new(PlanExpr::Literal(PropertyValue::from(" "))),
                }),
                op: PlanBinaryOp::Add,
                right: Box::new(PlanExpr::FunctionCall {
                    name: "toUpper".to_owned(),
                    distinct: false,
                    args: vec![PlanExpr::Literal(PropertyValue::from("world"))],
                }),
            },
            Some("c5"),
        ),
    ];

    let eval_plan = ok(Planner::new().plan(
        &store,
        &LogicalPlan::Project {
            input: Box::new(LogicalPlan::SingleRow),
            distinct: false,
            items: exprs,
            order_by: vec![],
            skip: None,
            limit: None,
        },
    ));
    let eval_res = ok(Executor::new().execute(&mut store, &eval_plan));
    assert_eq!(
        eval_res.rows,
        vec![vec![
            EvalValue::from(false),
            EvalValue::from(true),
            EvalValue::null(),
            EvalValue::from(false),
            EvalValue::from(true),
            EvalValue::from("hello WORLD"),
        ]]
    );

    let table = eval_res.format_table();
    assert!(table.contains("| c0"));
    assert!(table.contains("(1 row)"));
}

#[test]
fn mutations_create_set_delete_and_detach_delete() {
    let mut store = MockStore::new();
    let planner = Planner::new();
    let executor = Executor::new();

    // 1. Standalone CREATE (a:Person {name: "Alice"})-[r:KNOWS {since: 2020}]->(b:Person {name: "Bob"})
    let create_logical = LogicalPlan::Create {
        input: Box::new(LogicalPlan::SingleRow),
        patterns: vec![PatternSpec {
            shortest_path: None,
            path_var: None,
            start: NodeSpec {
                variable: Some("a".to_owned()),
                labels: vec!["Person".to_owned()],
                label_disjunctions: vec![],
                properties: vec![(
                    "name".to_owned(),
                    PlanExpr::Literal(PropertyValue::from("Alice")),
                )],
            },
            segments: vec![(
                RelSpec {
                    variable: Some("r".to_owned()),
                    rel_types: vec!["KNOWS".to_owned()],
                    direction: Direction::Outgoing,
                    length: None,
                    properties: vec![(
                        "since".to_owned(),
                        PlanExpr::Literal(PropertyValue::from(2020_i64)),
                    )],
                },
                NodeSpec {
                    variable: Some("b".to_owned()),
                    labels: vec!["Person".to_owned()],
                    label_disjunctions: vec![],
                    properties: vec![(
                        "name".to_owned(),
                        PlanExpr::Literal(PropertyValue::from("Bob")),
                    )],
                },
            )],
        }],
    };
    let cplan = ok(planner.plan(&store, &create_logical));
    let cres = ok(executor.execute(&mut store, &cplan));
    assert_eq!(cres.stats.nodes_created, 2);
    assert_eq!(cres.stats.edges_created, 1);
    assert_eq!(store.node_count(), 2);
    assert_eq!(store.edge_count(), 1);

    // 2. MATCH (a:Person {name: "Alice"}), (b:Person {name: "Bob"}) CREATE (b)-[:FOLLOWS]->(a)
    let match_create = LogicalPlan::Create {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![
                PatternSpec {
                    shortest_path: None,
                    path_var: None,
                    start: NodeSpec {
                        variable: Some("a".to_owned()),
                        labels: vec!["Person".to_owned()],
                        label_disjunctions: vec![],
                        properties: vec![(
                            "name".to_owned(),
                            PlanExpr::Literal(PropertyValue::from("Alice")),
                        )],
                    },
                    segments: vec![],
                },
                PatternSpec {
                    shortest_path: None,
                    path_var: None,
                    start: NodeSpec {
                        variable: Some("b".to_owned()),
                        labels: vec!["Person".to_owned()],
                        label_disjunctions: vec![],
                        properties: vec![(
                            "name".to_owned(),
                            PlanExpr::Literal(PropertyValue::from("Bob")),
                        )],
                    },
                    segments: vec![],
                },
            ],
            predicate: None,
        }),
        patterns: vec![PatternSpec {
            shortest_path: None,
            path_var: None,
            start: node_spec(Some("b"), &[]),
            segments: vec![(
                rel_spec(None, &["FOLLOWS"], Direction::Outgoing, None),
                node_spec(Some("a"), &[]),
            )],
        }],
    };
    let mcplan = ok(planner.plan(&store, &match_create));
    let mcres = ok(executor.execute(&mut store, &mcplan));
    assert_eq!(mcres.stats.nodes_created, 0);
    assert_eq!(mcres.stats.edges_created, 1);
    assert_eq!(store.node_count(), 2);
    assert_eq!(store.edge_count(), 2);

    // 3. SET property, remove property via Null, add label, and RETURN updated node.
    let set_logical = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Set {
            input: Box::new(LogicalPlan::Match {
                input: Box::new(LogicalPlan::SingleRow),
                patterns: vec![PatternSpec {
                    shortest_path: None,
                    path_var: None,
                    start: NodeSpec {
                        variable: Some("a".to_owned()),
                        labels: vec!["Person".to_owned()],
                        label_disjunctions: vec![],
                        properties: vec![(
                            "name".to_owned(),
                            PlanExpr::Literal(PropertyValue::from("Alice")),
                        )],
                    },
                    segments: vec![],
                }],
                predicate: None,
            }),
            items: vec![
                SetSpec::Property {
                    variable: "a".to_owned(),
                    property: "role".to_owned(),
                    value: PlanExpr::Literal(PropertyValue::from("Admin")),
                },
                SetSpec::Property {
                    variable: "a".to_owned(),
                    property: "name".to_owned(),
                    value: PlanExpr::Literal(PropertyValue::Null),
                },
                SetSpec::AddLabel {
                    variable: "a".to_owned(),
                    label: "Staff".to_owned(),
                },
            ],
        }),
        distinct: false,
        items: vec![
            ret_item(prop_expr("a", "role"), Some("role")),
            ret_item(prop_expr("a", "name"), Some("name")),
            ret_item(
                PlanExpr::FunctionCall {
                    name: "labels".to_owned(),
                    distinct: false,
                    args: vec![PlanExpr::Variable("a".to_owned())],
                },
                Some("labels"),
            ),
        ],
        order_by: vec![],
        skip: None,
        limit: None,
    };
    let splan = ok(planner.plan(&store, &set_logical));
    let sres = ok(executor.execute(&mut store, &splan));
    assert_eq!(sres.stats.properties_set, 2);
    assert_eq!(sres.stats.labels_added, 1);
    assert_eq!(
        sres.rows,
        vec![vec![
            EvalValue::from("Admin"),
            EvalValue::null(),
            EvalValue::Scalar(PropertyValue::List(vec![
                PropertyValue::from("Person"),
                PropertyValue::from("Staff"),
            ])),
        ]]
    );

    // 4. Non-detach DELETE on a node with incident edges must fail with NodeHasIncidentEdges.
    let del_fail = LogicalPlan::Delete {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("a"), &["Staff"]),
                segments: vec![],
            }],
            predicate: None,
        }),
        detach: false,
        exprs: vec![PlanExpr::Variable("a".to_owned())],
    };
    let dfplan = ok(planner.plan(&store, &del_fail));
    let err = executor.execute(&mut store, &dfplan);
    assert!(matches!(err, Err(GraphError::NodeHasIncidentEdges(_))));

    // 5. DETACH DELETE removes both incident edges and the node cleanly.
    let detach_del = LogicalPlan::Delete {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("a"), &["Staff"]),
                segments: vec![],
            }],
            predicate: None,
        }),
        detach: true,
        exprs: vec![PlanExpr::Variable("a".to_owned())],
    };
    let ddplan = ok(planner.plan(&store, &detach_del));
    let ddres = ok(executor.execute(&mut store, &ddplan));
    assert_eq!(ddres.stats.nodes_deleted, 1);
    assert_eq!(ddres.stats.edges_deleted, 2);
    assert_eq!(store.node_count(), 1);
    assert_eq!(store.edge_count(), 0);
}

#[test]
fn aggregation_distinct_order_skip_limit() {
    let mut store = MockStore::new();
    let planner = Planner::new();
    let executor = Executor::new();

    // Empty store: ungrouped COUNT(*) returns 1 row [0].
    let count_empty = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("n"), &["Person"]),
                segments: vec![],
            }],
            predicate: None,
        }),
        distinct: false,
        items: vec![ret_item(PlanExpr::CountStar, Some("total"))],
        order_by: vec![],
        skip: None,
        limit: None,
    };
    let ce_plan = ok(planner.plan(&store, &count_empty));
    let ce_res = ok(executor.execute(&mut store, &ce_plan));
    assert_eq!(ce_res.rows, vec![vec![EvalValue::from(0_i64)]]);

    // Populate cities & optional emails
    let people = [
        ("Istanbul", Some("a@x.com")),
        ("Istanbul", Some("a@x.com")),
        ("Istanbul", None),
        ("Ankara", Some("b@x.com")),
        ("Izmir", Some("c@x.com")),
        ("Izmir", Some("d@x.com")),
    ];
    for (city, email) in people {
        let mut props = vec![("city", PropertyValue::from(city))];
        if let Some(em) = email {
            props.push(("email", PropertyValue::from(em)));
        }
        store.add_node(&["Person"], props);
    }

    // RETURN n.city AS city, count(*) AS total, count(n.email) AS with_email, count(DISTINCT n.email) AS uniq_email
    // ORDER BY total DESC, city ASC SKIP 0 LIMIT 2
    let grouped = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("n"), &["Person"]),
                segments: vec![],
            }],
            predicate: None,
        }),
        distinct: false,
        items: vec![
            ret_item(prop_expr("n", "city"), Some("city")),
            ret_item(PlanExpr::CountStar, Some("total")),
            ret_item(
                PlanExpr::FunctionCall {
                    name: "count".to_owned(),
                    distinct: false,
                    args: vec![prop_expr("n", "email")],
                },
                Some("with_email"),
            ),
            ret_item(
                PlanExpr::FunctionCall {
                    name: "count".to_owned(),
                    distinct: true,
                    args: vec![prop_expr("n", "email")],
                },
                Some("uniq_email"),
            ),
        ],
        order_by: vec![
            SortSpec {
                expr: PlanExpr::Variable("total".to_owned()),
                ascending: false,
            },
            SortSpec {
                expr: PlanExpr::Variable("city".to_owned()),
                ascending: true,
            },
        ],
        skip: Some(PlanExpr::Literal(PropertyValue::from(0_i64))),
        limit: Some(PlanExpr::Literal(PropertyValue::from(2_i64))),
    };
    let gplan = ok(planner.plan(&store, &grouped));
    let gres = ok(executor.execute(&mut store, &gplan));
    assert_eq!(
        gres.rows,
        vec![
            vec![
                EvalValue::from("Istanbul"),
                EvalValue::from(3_i64),
                EvalValue::from(2_i64),
                EvalValue::from(1_i64),
            ],
            vec![
                EvalValue::from("Izmir"),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64),
                EvalValue::from(2_i64),
            ],
        ]
    );

    // RETURN DISTINCT n.city ORDER BY n.city ASC SKIP 1 LIMIT 2
    let distinct_q = LogicalPlan::Project {
        input: Box::new(LogicalPlan::Match {
            input: Box::new(LogicalPlan::SingleRow),
            patterns: vec![PatternSpec {
                shortest_path: None,
                path_var: None,
                start: node_spec(Some("n"), &["Person"]),
                segments: vec![],
            }],
            predicate: None,
        }),
        distinct: true,
        items: vec![ret_item(prop_expr("n", "city"), Some("city"))],
        order_by: vec![SortSpec {
            expr: PlanExpr::Variable("city".to_owned()),
            ascending: true,
        }],
        skip: Some(PlanExpr::Literal(PropertyValue::from(1_i64))),
        limit: Some(PlanExpr::Literal(PropertyValue::from(2_i64))),
    };
    let dplan = ok(planner.plan(&store, &distinct_q));
    let dres = ok(executor.execute(&mut store, &dplan));
    assert_eq!(
        dres.rows,
        vec![
            vec![EvalValue::from("Istanbul")],
            vec![EvalValue::from("Izmir")],
        ]
    );

    // Confirm BTreeMap is used without warning (none needed here, test helper completeness).
    let _check_map: BTreeMap<String, usize> = BTreeMap::new();
}
