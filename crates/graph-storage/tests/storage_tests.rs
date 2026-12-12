use graph_core::{Direction, EdgeId, GraphError, GraphStore, NodeId, PropertyMap, PropertyValue};
use graph_storage::wal::{encode_record, WalRecord, WAL_HEADER_LEN, WAL_MAGIC, WAL_VERSION};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::{Bound, ControlFlow};
use tempfile::TempDir;

fn ok<T, E: std::fmt::Display>(res: Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("expected Ok, got Err: {err}"),
    }
}

fn some<T>(opt: Option<T>, msg: &str) -> T {
    match opt {
        Some(v) => v,
        None => panic!("expected Some ({msg}), got None"),
    }
}

fn props(entries: &[(&str, PropertyValue)]) -> PropertyMap {
    let mut map = PropertyMap::new();
    for (k, v) in entries {
        map.insert((*k).to_owned(), v.clone());
    }
    map
}

fn collect_by_property(
    store: &InMemoryGraphStore,
    label: &str,
    key: &str,
    value: &PropertyValue,
) -> BTreeSet<NodeId> {
    let mut found = BTreeSet::new();
    store.for_each_node_by_property(label, key, value, &mut |id| {
        found.insert(id);
        ControlFlow::Continue(())
    });
    found
}

fn collect_by_range(
    store: &InMemoryGraphStore,
    label: &str,
    key: &str,
    lower: Bound<&PropertyValue>,
    upper: Bound<&PropertyValue>,
) -> BTreeSet<NodeId> {
    let mut found = BTreeSet::new();
    store.for_each_node_by_property_range(label, key, lower, upper, &mut |id| {
        found.insert(id);
        ControlFlow::Continue(())
    });
    found
}

fn collect_by_range_ordered(
    store: &InMemoryGraphStore,
    label: &str,
    key: &str,
    lower: Bound<&PropertyValue>,
    upper: Bound<&PropertyValue>,
) -> Vec<NodeId> {
    let mut found = Vec::new();
    store.for_each_node_by_property_range(label, key, lower, upper, &mut |id| {
        found.push(id);
        ControlFlow::Continue(())
    });
    found
}

#[test]
fn crud_monotonic_ids_and_null_property_removal() {
    let mut store = InMemoryGraphStore::new_in_memory();
    assert_eq!(store.node_count(), 0);
    assert_eq!(store.edge_count(), 0);

    let n0 = ok(store.create_node(
        vec!["Person".to_owned(), "Person".to_owned(), "Admin".to_owned()],
        props(&[
            ("name", PropertyValue::from("Alice")),
            ("age", PropertyValue::from(30_i64)),
        ]),
    ));
    let n1 = ok(store.create_node(
        vec!["Person".to_owned()],
        props(&[("name", PropertyValue::from("Bob"))]),
    ));
    assert_eq!(n0, NodeId::new(0));
    assert_eq!(n1, NodeId::new(1));
    assert_eq!(store.node_count(), 2);

    let node0 = some(store.get_node(n0), "node 0");
    assert_eq!(node0.labels, vec!["Person", "Admin"]);
    assert_eq!(node0.property("name"), Some(&PropertyValue::from("Alice")));

    // Setting Null removes property on node.
    ok(store.set_node_property(n0, "age".to_owned(), PropertyValue::Null));
    assert_eq!(some(store.get_node(n0), "node 0").property("age"), None);

    // Batch property updates including Null removal.
    ok(store.set_node_properties(
        n0,
        vec![
            ("city".to_owned(), PropertyValue::from("Istanbul")),
            ("name".to_owned(), PropertyValue::Null),
            ("score".to_owned(), PropertyValue::Float(9.5)),
        ],
    ));
    let node0 = some(store.get_node(n0), "node 0");
    assert_eq!(node0.property("name"), None);
    assert_eq!(
        node0.property("city"),
        Some(&PropertyValue::from("Istanbul"))
    );
    assert_eq!(node0.property("score"), Some(&PropertyValue::Float(9.5)));

    // Edge creation, property updates, Null removal.
    let e0 = ok(store.create_edge(
        n0,
        n1,
        "KNOWS".to_owned(),
        props(&[("since", PropertyValue::from(2020_i64))]),
    ));
    assert_eq!(e0, EdgeId::new(0));
    assert_eq!(store.edge_count(), 1);

    ok(store.set_edge_property(e0, "since".to_owned(), PropertyValue::Null));
    assert_eq!(some(store.get_edge(e0), "edge 0").property("since"), None);

    ok(store.set_edge_properties(
        e0,
        vec![
            ("weight".to_owned(), PropertyValue::Float(0.8)),
            ("tag".to_owned(), PropertyValue::from("friend")),
        ],
    ));
    ok(store.set_edge_properties(e0, vec![("tag".to_owned(), PropertyValue::Null)]));
    let edge0 = some(store.get_edge(e0), "edge 0");
    assert_eq!(edge0.property("weight"), Some(&PropertyValue::Float(0.8)));
    assert_eq!(edge0.property("tag"), None);

    // Delete edge & node, then ensure IDs are NEVER reused.
    ok(store.delete_edge(e0));
    assert_eq!(store.edge_count(), 0);
    assert!(store.get_edge(e0).is_none());
    assert!(matches!(
        store.delete_edge(e0),
        Err(GraphError::EdgeNotFound(id)) if id == e0
    ));

    ok(store.delete_node(n0));
    assert_eq!(store.node_count(), 1);
    assert!(store.get_node(n0).is_none());
    assert!(matches!(
        store.set_node_property(n0, "x".to_owned(), PropertyValue::Int(1)),
        Err(GraphError::NodeNotFound(id)) if id == n0
    ));

    let n2 = ok(store.create_node(vec!["Person".to_owned()], PropertyMap::new()));
    assert_eq!(n2, NodeId::new(2));
    let e1 = ok(store.create_edge(n1, n2, "KNOWS".to_owned(), PropertyMap::new()));
    assert_eq!(e1, EdgeId::new(1));

    // Verify invalid endpoints fail cleanly.
    assert!(matches!(
        store.create_edge(n0, n1, "BAD".to_owned(), PropertyMap::new()),
        Err(GraphError::NodeNotFound(id)) if id == n0
    ));
    assert!(matches!(
        store.create_edge(n1, NodeId::new(999), "BAD".to_owned(), PropertyMap::new()),
        Err(GraphError::NodeNotFound(id)) if id == NodeId::new(999)
    ));

    // Verify create_edges_batch is atomic when one endpoint is invalid.
    let batch_err = store.create_edges_batch(vec![
        (n1, n2, "OK".to_owned(), PropertyMap::new()),
        (n1, n0, "BROKEN".to_owned(), PropertyMap::new()),
    ]);
    assert!(matches!(
        batch_err,
        Err(GraphError::NodeNotFound(id)) if id == n0
    ));
    assert_eq!(store.edge_count(), 1);

    // Verify early termination in for_each_node_id.
    let mut visited = Vec::new();
    store.for_each_node_id(&mut |id| {
        visited.push(id);
        ControlFlow::Break(())
    });
    assert_eq!(visited.len(), 1);
}

#[test]
fn directed_undirected_and_self_loop_adjacency() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let a = ok(store.create_node(vec!["N".to_owned()], PropertyMap::new()));
    let b = ok(store.create_node(vec!["N".to_owned()], PropertyMap::new()));
    let c = ok(store.create_node(vec!["N".to_owned()], PropertyMap::new()));

    let e_ab = ok(store.create_edge(a, b, "KNOWS".to_owned(), PropertyMap::new()));
    let e_ca = ok(store.create_edge(c, a, "LIKES".to_owned(), PropertyMap::new()));
    let e_aa = ok(store.create_edge(a, a, "SELF".to_owned(), PropertyMap::new()));
    let e_ab2 = ok(store.create_edge(a, b, "LIKES".to_owned(), PropertyMap::new()));

    assert_eq!(store.degree(a, Direction::Outgoing), 3);
    assert_eq!(store.degree(a, Direction::Incoming), 2);
    // Self-loop must NOT be double-counted in Direction::Both!
    assert_eq!(store.degree(a, Direction::Both), 4);
    assert_eq!(store.degree(NodeId::new(999), Direction::Both), 0);

    let out_a = store.neighbors(a, Direction::Outgoing, None);
    assert_eq!(out_a.len(), 3);
    assert!(out_a.iter().all(|e| e.direction == Direction::Outgoing));

    let in_a = store.neighbors(a, Direction::Incoming, None);
    assert_eq!(in_a.len(), 2);
    assert!(in_a.iter().all(|e| e.direction == Direction::Incoming));

    let both_a = store.neighbors(a, Direction::Both, None);
    assert_eq!(both_a.len(), 4);
    let both_edge_ids: BTreeSet<EdgeId> = both_a.iter().map(|e| e.edge_id).collect();
    assert_eq!(both_edge_ids, BTreeSet::from([e_ab, e_ca, e_aa, e_ab2]));

    // Filtered by rel_type
    let likes_both = store.neighbors(a, Direction::Both, Some("LIKES"));
    assert_eq!(likes_both.len(), 2);
    let likes_ids: BTreeSet<EdgeId> = likes_both.iter().map(|e| e.edge_id).collect();
    assert_eq!(likes_ids, BTreeSet::from([e_ca, e_ab2]));

    let self_both = store.neighbors(a, Direction::Both, Some("SELF"));
    assert_eq!(self_both.len(), 1);
    assert_eq!(self_both[0].edge_id, e_aa);
    assert_eq!(self_both[0].neighbor_id, a);

    // Unknown rel_type returns empty immediately.
    assert!(store
        .neighbors(a, Direction::Both, Some("NO_SUCH_TYPE"))
        .is_empty());

    // Early break in for_each_neighbor.
    let mut seen = 0usize;
    store.for_each_neighbor(a, Direction::Both, None, &mut |_| {
        seen += 1;
        if seen == 2 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert_eq!(seen, 2);
}

#[test]
fn delete_vs_detach_delete_with_self_loops_and_parallel_edges() {
    let mut store = InMemoryGraphStore::new_in_memory();
    store.create_property_index("Person", "name");

    let a = ok(store.create_node(
        vec!["Person".to_owned()],
        props(&[("name", PropertyValue::from("Alice"))]),
    ));
    let b = ok(store.create_node(
        vec!["Person".to_owned()],
        props(&[("name", PropertyValue::from("Bob"))]),
    ));

    let e1 = ok(store.create_edge(a, b, "KNOWS".to_owned(), PropertyMap::new()));
    let e2 = ok(store.create_edge(a, b, "WORKS_WITH".to_owned(), PropertyMap::new()));
    let e3 = ok(store.create_edge(b, a, "KNOWS".to_owned(), PropertyMap::new()));
    let e4 = ok(store.create_edge(a, a, "SELF".to_owned(), PropertyMap::new()));

    // delete_node fails when incident edges exist.
    assert!(matches!(
        store.delete_node(a),
        Err(GraphError::NodeHasIncidentEdges(id)) if id == a
    ));
    assert_eq!(store.node_count(), 2);
    assert_eq!(store.edge_count(), 4);

    // detach_delete_node atomically removes node A and all 4 incident edges.
    ok(store.detach_delete_node(a));
    assert_eq!(store.node_count(), 1);
    assert_eq!(store.edge_count(), 0);
    assert!(store.get_node(a).is_none());
    for eid in [e1, e2, e3, e4] {
        assert!(store.get_edge(eid).is_none());
    }

    // Node B's adjacency lists must be completely clean.
    assert_eq!(store.degree(b, Direction::Outgoing), 0);
    assert_eq!(store.degree(b, Direction::Incoming), 0);
    assert_eq!(store.degree(b, Direction::Both), 0);
    assert!(store.neighbors(b, Direction::Both, None).is_empty());

    // Label and property indexes must have removed A.
    assert_eq!(store.label_count("Person"), 1);
    assert_eq!(store.nodes_by_label("Person"), vec![b]);
    assert!(
        collect_by_property(&store, "Person", "name", &PropertyValue::from("Alice")).is_empty()
    );
    assert_eq!(
        collect_by_property(&store, "Person", "name", &PropertyValue::from("Bob")),
        BTreeSet::from([b])
    );

    // Now B has zero edges, so plain delete_node succeeds.
    ok(store.delete_node(b));
    assert_eq!(store.node_count(), 0);
    assert_eq!(store.label_count("Person"), 0);
}

#[test]
fn label_and_secondary_property_indexes_with_cypher_numeric_equality() {
    let mut store = InMemoryGraphStore::new_in_memory();

    // Create some nodes BEFORE creating the secondary index to verify backfilling.
    let n_int = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("val", PropertyValue::Int(42))]),
    ));
    let n_float = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("val", PropertyValue::Float(42.0))]),
    ));
    let n_zero_int = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("val", PropertyValue::Int(0))]),
    ));
    let n_neg_zero = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("val", PropertyValue::Float(-0.0))]),
    ));
    let n_nan = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("val", PropertyValue::Float(f64::NAN))]),
    ));
    // Large i64 pair sharing the same f64 bit representation (2^53 and 2^53 + 1).
    let big_even: i64 = 9_007_199_254_740_992;
    let big_odd: i64 = 9_007_199_254_740_993;
    let n_big_even = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("val", PropertyValue::Int(big_even))]),
    ));
    let n_big_odd = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("val", PropertyValue::Int(big_odd))]),
    ));
    let n_list = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[(
            "val",
            PropertyValue::List(vec![PropertyValue::Int(1), PropertyValue::Float(2.0)]),
        )]),
    ));

    assert!(!store.has_property_index("Metric", "val"));

    // Verify queries BEFORE index (fallback scan).
    let expected_42 = BTreeSet::from([n_int, n_float]);
    let expected_0 = BTreeSet::from([n_zero_int, n_neg_zero]);
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(42)),
        expected_42
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Float(42.0)),
        expected_42
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(0)),
        expected_0
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Float(0.0)),
        expected_0
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(big_even)),
        BTreeSet::from([n_big_even])
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(big_odd)),
        BTreeSet::from([n_big_odd])
    );

    // Create secondary index (backfills existing nodes) and verify idempotency.
    store.create_property_index("Metric", "val");
    store.create_property_index("Metric", "val");
    assert!(store.has_property_index("Metric", "val"));

    // Exact same results via O(1) secondary index!
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(42)),
        expected_42
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Float(42.0)),
        expected_42
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(0)),
        expected_0
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Float(-0.0)),
        expected_0
    );
    assert!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Float(f64::NAN)).is_empty()
    );
    assert!(collect_by_property(&store, "Metric", "val", &PropertyValue::Null).is_empty());
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(big_even)),
        BTreeSet::from([n_big_even])
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(big_odd)),
        BTreeSet::from([n_big_odd])
    );
    // Float(2^53) equals both big_even and big_odd under PropertyValue::eq_cypher.
    assert_eq!(
        collect_by_property(
            &store,
            "Metric",
            "val",
            &PropertyValue::Float(big_even as f64)
        ),
        BTreeSet::from([n_big_even, n_big_odd])
    );
    assert_eq!(
        collect_by_property(
            &store,
            "Metric",
            "val",
            &PropertyValue::List(vec![PropertyValue::Float(1.0), PropertyValue::Int(2)])
        ),
        BTreeSet::from([n_list])
    );

    // Verify mutations keep secondary index synchronized.
    ok(store.set_node_property(n_int, "val".to_owned(), PropertyValue::Int(99)));
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(42)),
        BTreeSet::from([n_float])
    );
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Float(99.0)),
        BTreeSet::from([n_int])
    );

    // Label add/remove updates secondary index.
    let n_unlabeled = ok(store.create_node(Vec::new(), props(&[("val", PropertyValue::Int(99))])));
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(99)),
        BTreeSet::from([n_int])
    );
    ok(store.add_node_label(n_unlabeled, "Metric".to_owned()));
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(99)),
        BTreeSet::from([n_int, n_unlabeled])
    );
    ok(store.remove_node_label(n_int, "Metric"));
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(99)),
        BTreeSet::from([n_unlabeled])
    );

    // Removing property removes from secondary index.
    ok(store.remove_node_property(n_unlabeled, "val"));
    assert!(collect_by_property(&store, "Metric", "val", &PropertyValue::Int(99)).is_empty());

    // Dropping index still allows fallback queries to work identically.
    assert!(store.drop_property_index("Metric", "val"));
    assert!(!store.has_property_index("Metric", "val"));
    assert_eq!(
        collect_by_property(&store, "Metric", "val", &PropertyValue::Int(42)),
        BTreeSet::from([n_float])
    );
    let _ = n_nan;
}

#[test]
fn batch_10k_nodes_and_edges_with_wal_persistence_and_reopen() {
    for sync_mode in [SyncMode::Fsync, SyncMode::Buffered] {
        let dir = ok(TempDir::new());
        let wal_path = dir.path().join("batch10k.wal");
        let cfg = StorageConfig::persistent(&wal_path, sync_mode);

        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));

        let mut node_batch = Vec::with_capacity(10_000);
        for i in 0..10_000_i64 {
            let label = if i % 2 == 0 { "Person" } else { "Company" };
            node_batch.push((
                vec![label.to_owned()],
                props(&[
                    ("uid", PropertyValue::Int(i)),
                    ("score", PropertyValue::Float(i as f64 * 0.5)),
                ]),
            ));
        }
        let node_ids = ok(store.create_nodes_batch(node_batch));
        assert_eq!(node_ids.len(), 10_000);
        assert_eq!(store.node_count(), 10_000);
        assert_eq!(store.label_count("Person"), 5_000);
        assert_eq!(store.label_count("Company"), 5_000);

        let mut edge_batch = Vec::with_capacity(10_000);
        for i in 0..10_000_usize {
            let src = node_ids[i];
            let dst = node_ids[(i + 1) % 10_000];
            edge_batch.push((
                src,
                dst,
                "KNOWS".to_owned(),
                props(&[("idx", PropertyValue::Int(i as i64))]),
            ));
        }
        let edge_ids = ok(store.create_edges_batch(edge_batch));
        assert_eq!(edge_ids.len(), 10_000);
        assert_eq!(store.edge_count(), 10_000);

        ok(store.flush());
        drop(store);

        // Reopen and verify full fidelity.
        let reopened = ok(InMemoryGraphStore::open(cfg));
        assert_eq!(reopened.node_count(), 10_000);
        assert_eq!(reopened.edge_count(), 10_000);
        assert_eq!(reopened.label_count("Person"), 5_000);
        assert_eq!(reopened.label_count("Company"), 5_000);

        let sample_node = some(reopened.get_node(NodeId::new(9_998)), "node 9998");
        assert!(sample_node.has_label("Person"));
        assert_eq!(
            sample_node.property("uid"),
            Some(&PropertyValue::Int(9_998))
        );
        assert_eq!(reopened.degree(NodeId::new(0), Direction::Outgoing), 1);
        assert_eq!(reopened.degree(NodeId::new(0), Direction::Incoming), 1);
        assert_eq!(reopened.degree(NodeId::new(0), Direction::Both), 2);
    }
}

#[test]
fn wal_replays_every_mutation_variant_and_preserves_monotonic_ids() {
    for sync_mode in [SyncMode::Fsync, SyncMode::Buffered] {
        let dir = ok(TempDir::new());
        let wal_path = dir.path().join("full_mutations.wal");
        let cfg = StorageConfig::persistent(&wal_path, sync_mode);

        let (n0, n1, n2, n3, e0, e1) = {
            let mut store = ok(InMemoryGraphStore::open(cfg.clone()));

            let n0 = ok(store.create_node(
                vec!["Person".to_owned()],
                props(&[("name", PropertyValue::from("Alice"))]),
            ));
            let batch_nodes = ok(store.create_nodes_batch(vec![
                (
                    vec!["Person".to_owned()],
                    props(&[("name", PropertyValue::from("Bob"))]),
                ),
                (
                    vec!["Company".to_owned()],
                    props(&[("name", PropertyValue::from("Acme"))]),
                ),
                (vec!["Temp".to_owned()], PropertyMap::new()),
            ]));
            let n1 = batch_nodes[0];
            let n2 = batch_nodes[1];
            let n3 = batch_nodes[2];

            let e0 = ok(store.create_edge(
                n0,
                n1,
                "KNOWS".to_owned(),
                props(&[("since", PropertyValue::Int(2020))]),
            ));
            let batch_edges = ok(store.create_edges_batch(vec![
                (n1, n2, "WORKS_AT".to_owned(), PropertyMap::new()),
                (n0, n3, "TEMP_REL".to_owned(), PropertyMap::new()),
                (n3, n3, "SELF_TEMP".to_owned(), PropertyMap::new()),
            ]));
            let e1 = batch_edges[0];
            let e_temp = batch_edges[1];

            // Node mutations
            ok(store.set_node_property(n0, "age".to_owned(), PropertyValue::Int(31)));
            ok(store.set_node_properties(
                n1,
                vec![
                    ("age".to_owned(), PropertyValue::Int(29)),
                    ("city".to_owned(), PropertyValue::from("Ankara")),
                ],
            ));
            ok(store.remove_node_property(n0, "name"));
            ok(store.add_node_label(n0, "Founder".to_owned()));
            ok(store.remove_node_label(n0, "Person"));

            // Edge mutations
            ok(store.set_edge_property(e0, "strength".to_owned(), PropertyValue::Float(0.9)));
            ok(store.set_edge_properties(
                e1,
                vec![
                    ("role".to_owned(), PropertyValue::from("Engineer")),
                    ("active".to_owned(), PropertyValue::Bool(true)),
                ],
            ));
            ok(store.remove_edge_property(e0, "since"));

            // Deletions: delete_edge, detach_delete_node, delete_node
            ok(store.delete_edge(e_temp));
            ok(store.detach_delete_node(n3));
            let n4 = ok(store.create_node(vec!["Ephemeral".to_owned()], PropertyMap::new()));
            ok(store.delete_node(n4));

            ok(store.flush());
            (n0, n1, n2, n3, e0, e1)
        };

        // Reopen and verify every single mutation replayed identically.
        let mut reopened = ok(InMemoryGraphStore::open(cfg.clone()));
        assert_eq!(reopened.node_count(), 3);
        assert_eq!(reopened.edge_count(), 2);
        assert_eq!(reopened.label_count("Founder"), 1);
        assert_eq!(reopened.label_count("Person"), 1);
        assert_eq!(reopened.label_count("Company"), 1);
        assert_eq!(reopened.label_count("Temp"), 0);
        assert_eq!(reopened.label_count("Ephemeral"), 0);

        let r0 = some(reopened.get_node(n0), "reopened n0");
        assert_eq!(r0.labels, vec!["Founder"]);
        assert_eq!(r0.property("name"), None);
        assert_eq!(r0.property("age"), Some(&PropertyValue::Int(31)));

        let r1 = some(reopened.get_node(n1), "reopened n1");
        assert_eq!(r1.property("city"), Some(&PropertyValue::from("Ankara")));

        assert!(reopened.get_node(n3).is_none());
        assert!(reopened.get_node(NodeId::new(4)).is_none());

        let re0 = some(reopened.get_edge(e0), "reopened e0");
        assert_eq!(re0.property("since"), None);
        assert_eq!(re0.property("strength"), Some(&PropertyValue::Float(0.9)));

        let re1 = some(reopened.get_edge(e1), "reopened e1");
        assert_eq!(re1.property("role"), Some(&PropertyValue::from("Engineer")));
        assert_eq!(re1.property("active"), Some(&PropertyValue::Bool(true)));

        // Append after reopen: monotonic IDs continue at NodeId(5) and EdgeId(4).
        let n5 = ok(reopened.create_node(vec!["AfterReopen".to_owned()], PropertyMap::new()));
        assert_eq!(n5, NodeId::new(5));
        let e4 = ok(reopened.create_edge(n2, n5, "LINKS".to_owned(), PropertyMap::new()));
        assert_eq!(e4, EdgeId::new(4));
        ok(reopened.flush());
        drop(reopened);

        let reopened2 = ok(InMemoryGraphStore::open(cfg));
        assert_eq!(reopened2.node_count(), 4);
        assert_eq!(reopened2.edge_count(), 3);
        assert!(reopened2.get_node(n5).is_some());
        assert!(reopened2.get_edge(e4).is_some());
    }
}

#[test]
fn wal_torn_tail_header_and_payload_recover_gracefully() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("torn_tail.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);

    let len_after_two = {
        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
        let _ = ok(store.create_node(
            vec!["Item".to_owned()],
            props(&[("k", PropertyValue::Int(1))]),
        ));
        let _ = ok(store.create_node(
            vec!["Item".to_owned()],
            props(&[("k", PropertyValue::Int(2))]),
        ));
        let len_two = ok(std::fs::metadata(&wal_path)).len();
        let _ = ok(store.create_node(
            vec!["Item".to_owned()],
            props(&[("k", PropertyValue::from("will_be_torn_payload"))]),
        ));
        len_two
    };

    // Case 1: Torn trailing payload (chop off the last 5 bytes of the 3rd frame).
    let full_len = ok(std::fs::metadata(&wal_path)).len();
    assert!(full_len > len_after_two + 10);
    {
        let f = ok(OpenOptions::new().write(true).open(&wal_path));
        ok(f.set_len(full_len - 5));
        ok(f.sync_data());
    }

    {
        let mut recovered = ok(InMemoryGraphStore::open(cfg.clone()));
        assert_eq!(recovered.node_count(), 2);
        assert!(recovered.get_node(NodeId::new(0)).is_some());
        assert!(recovered.get_node(NodeId::new(1)).is_some());
        assert!(recovered.get_node(NodeId::new(2)).is_none());

        // File must have been truncated cleanly to `len_after_two`.
        let truncated_len = ok(std::fs::metadata(&wal_path)).len();
        assert_eq!(truncated_len, len_after_two);

        // Subsequent writes append cleanly after recovery.
        let n2 = ok(recovered.create_node(
            vec!["Item".to_owned()],
            props(&[("k", PropertyValue::Int(3))]),
        ));
        assert_eq!(n2, NodeId::new(2));
    }

    // Case 2: Torn trailing frame header (append 4 partial bytes at EOF).
    let clean_len = ok(std::fs::metadata(&wal_path)).len();
    {
        let mut f = ok(OpenOptions::new().append(true).open(&wal_path));
        ok(f.write_all(&[0x10, 0x00, 0x00, 0x00]));
        ok(f.sync_data());
    }

    let recovered2 = ok(InMemoryGraphStore::open(cfg));
    assert_eq!(recovered2.node_count(), 3);
    assert_eq!(
        some(recovered2.get_node(NodeId::new(2)), "node 2").property("k"),
        Some(&PropertyValue::Int(3))
    );
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), clean_len);
}

#[test]
fn wal_detects_bad_header_mid_file_crc_and_semantic_corruption() {
    let dir = ok(TempDir::new());

    // 1. Truncated header (< 12 bytes)
    let short_hdr = dir.path().join("short_hdr.wal");
    ok(std::fs::write(&short_hdr, b"RGDB"));
    let err = InMemoryGraphStore::open(StorageConfig::persistent(&short_hdr, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset: 0, .. })
    ));

    // 2. Bad magic
    let bad_magic = dir.path().join("bad_magic.wal");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"NOTAWAL!");
    bytes.extend_from_slice(&WAL_VERSION.to_le_bytes());
    ok(std::fs::write(&bad_magic, &bytes));
    let err = InMemoryGraphStore::open(StorageConfig::persistent(&bad_magic, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset: 0, .. })
    ));

    // 3. Unsupported version
    let bad_ver = dir.path().join("bad_ver.wal");
    let mut bytes = Vec::new();
    bytes.extend_from_slice(WAL_MAGIC);
    bytes.extend_from_slice(&99_u32.to_le_bytes());
    ok(std::fs::write(&bad_ver, &bytes));
    let err = InMemoryGraphStore::open(StorageConfig::persistent(&bad_ver, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset: 8, .. })
    ));

    // 4. Mid-file payload byte flip (corrupt 1st of 3 frames)
    let mid_corrupt = dir.path().join("mid_corrupt.wal");
    let cfg = StorageConfig::persistent(&mid_corrupt, SyncMode::Fsync);
    {
        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
        let _ = ok(store.create_node(
            vec!["Person".to_owned()],
            props(&[("name", PropertyValue::from("Alice"))]),
        ));
        let _ = ok(store.create_node(
            vec!["Person".to_owned()],
            props(&[("name", PropertyValue::from("Bob"))]),
        ));
        let _ = ok(store.create_node(
            vec!["Person".to_owned()],
            props(&[("name", PropertyValue::from("Carol"))]),
        ));
    }
    {
        let mut f = ok(OpenOptions::new().read(true).write(true).open(&mid_corrupt));
        // Frame 1 payload starts at WAL_HEADER_LEN (12) + 8 = 20.
        ok(f.seek(SeekFrom::Start((WAL_HEADER_LEN + 8) as u64)));
        let mut byte = [0_u8; 1];
        ok(f.read_exact(&mut byte));
        byte[0] ^= 0xFF;
        ok(f.seek(SeekFrom::Start((WAL_HEADER_LEN + 8) as u64)));
        ok(f.write_all(&byte));
        ok(f.sync_data());
    }
    let err = InMemoryGraphStore::open(cfg);
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset, .. }) if offset == WAL_HEADER_LEN as u64
    ));

    // 5. Valid CRC32 but corrupted semantic replay (deleting nonexistent node)
    let sem_corrupt = dir.path().join("sem_corrupt.wal");
    let mut raw = Vec::new();
    raw.extend_from_slice(WAL_MAGIC);
    raw.extend_from_slice(&WAL_VERSION.to_le_bytes());
    let mut payload = Vec::new();
    ok(encode_record(
        &WalRecord::DeleteNode {
            id: NodeId::new(42),
        },
        &mut payload,
    ));
    let crc = crc32fast::hash(&payload);
    raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    raw.extend_from_slice(&crc.to_le_bytes());
    raw.extend_from_slice(&payload);
    ok(std::fs::write(&sem_corrupt, &raw));

    let err = InMemoryGraphStore::open(StorageConfig::persistent(&sem_corrupt, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset, .. }) if offset == WAL_HEADER_LEN as u64
    ));

    // 6. Zero-length payload frame
    let zero_len = dir.path().join("zero_len.wal");
    let mut raw = Vec::new();
    raw.extend_from_slice(WAL_MAGIC);
    raw.extend_from_slice(&WAL_VERSION.to_le_bytes());
    raw.extend_from_slice(&0_u32.to_le_bytes());
    raw.extend_from_slice(&0_u32.to_le_bytes());
    ok(std::fs::write(&zero_len, &raw));
    let err = InMemoryGraphStore::open(StorageConfig::persistent(&zero_len, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset, .. }) if offset == WAL_HEADER_LEN as u64
    ));

    // 7. Valid CRC32 with unknown record tag
    let bad_tag = dir.path().join("bad_tag.wal");
    let mut raw = Vec::new();
    raw.extend_from_slice(WAL_MAGIC);
    raw.extend_from_slice(&WAL_VERSION.to_le_bytes());
    let payload = [250_u8, 1, 2, 3];
    let crc = crc32fast::hash(&payload);
    raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    raw.extend_from_slice(&crc.to_le_bytes());
    raw.extend_from_slice(&payload);
    ok(std::fs::write(&bad_tag, &raw));
    let err = InMemoryGraphStore::open(StorageConfig::persistent(&bad_tag, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset, .. }) if offset == WAL_HEADER_LEN as u64
    ));
}

#[test]
fn visitors_noop_mutations_and_property_index_after_reopen() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("sub").join("noop_and_reopen.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);

    let (n0, n1, e0) = {
        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
        assert_eq!(store.config().sync_mode(), SyncMode::Fsync);
        assert_eq!(store.config().wal_path(), Some(wal_path.as_path()));

        let n0 = ok(store.create_node(
            vec!["User".to_owned()],
            props(&[
                ("tag", PropertyValue::from("vip")),
                ("age", PropertyValue::Int(25)),
            ]),
        ));
        let n1 = ok(store.create_node(
            vec!["User".to_owned()],
            props(&[
                ("tag", PropertyValue::from("vip")),
                ("age", PropertyValue::Float(25.0)),
            ]),
        ));
        let e0 = ok(store.create_edge(n0, n1, "FOLLOWS".to_owned(), PropertyMap::new()));

        let len_before_noops = ok(std::fs::metadata(&wal_path)).len();
        ok(store.add_node_label(n0, "User".to_owned()));
        ok(store.remove_node_label(n0, "AbsentLabel"));
        ok(store.remove_node_property(n0, "absent_prop"));
        ok(store.remove_edge_property(e0, "absent_prop"));
        let empty_nodes = ok(store.create_nodes_batch(Vec::new()));
        assert!(empty_nodes.is_empty());
        let empty_edges = ok(store.create_edges_batch(Vec::new()));
        assert!(empty_edges.is_empty());
        ok(store.set_node_properties(n0, Vec::new()));
        ok(store.set_edge_properties(e0, Vec::new()));
        let len_after_noops = ok(std::fs::metadata(&wal_path)).len();
        assert_eq!(len_before_noops, len_after_noops);

        (n0, n1, e0)
    };

    // Reopen, verify all_node_ids/all_edge_ids, build property index, test early ControlFlow::Break.
    let mut reopened = ok(InMemoryGraphStore::open(cfg));
    assert_eq!(reopened.all_node_ids(), vec![n0, n1]);
    assert_eq!(reopened.all_edge_ids(), vec![e0]);

    let mut label_hits = 0usize;
    reopened.for_each_node_with_label("User", &mut |_| {
        label_hits += 1;
        ControlFlow::Break(())
    });
    assert_eq!(label_hits, 1);

    let mut unindexed_hits = 0usize;
    reopened.for_each_node_by_property("User", "tag", &PropertyValue::from("vip"), &mut |_| {
        unindexed_hits += 1;
        ControlFlow::Break(())
    });
    assert_eq!(unindexed_hits, 1);

    reopened.create_property_index("User", "tag");
    reopened.create_property_index("User", "age");
    assert_eq!(
        collect_by_property(&reopened, "User", "tag", &PropertyValue::from("vip")),
        BTreeSet::from([n0, n1])
    );
    assert_eq!(
        collect_by_property(&reopened, "User", "age", &PropertyValue::Int(25)),
        BTreeSet::from([n0, n1])
    );

    // Early break on exact (String) and numeric (Int/Float) indexed buckets.
    let mut exact_break = 0usize;
    reopened.for_each_node_by_property("User", "tag", &PropertyValue::from("vip"), &mut |_| {
        exact_break += 1;
        ControlFlow::Break(())
    });
    assert_eq!(exact_break, 1);

    let mut numeric_break = 0usize;
    reopened.for_each_node_by_property("User", "age", &PropertyValue::Float(25.0), &mut |_| {
        numeric_break += 1;
        ControlFlow::Break(())
    });
    assert_eq!(numeric_break, 1);

    // In-memory open via StorageConfig::in_memory()
    let mem_store = ok(InMemoryGraphStore::open(StorageConfig::in_memory()));
    assert_eq!(mem_store.config().wal_path(), None);
    assert_eq!(mem_store.node_count(), 0);
}

#[test]
fn persisted_property_indexes_survive_restart_and_drops_stay_dropped() {
    for sync_mode in [SyncMode::Fsync, SyncMode::Buffered] {
        let dir = ok(TempDir::new());
        let wal_path = dir.path().join("indexes.wal");
        let cfg = StorageConfig::persistent(&wal_path, sync_mode);

        let (n0, n1, n2) = {
            let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
            let n0 = ok(store.create_node(
                vec!["Person".to_owned()],
                props(&[
                    ("email", PropertyValue::from("alice@example.com")),
                    ("age", PropertyValue::Int(30)),
                ]),
            ));
            let n1 = ok(store.create_node(
                vec!["Person".to_owned()],
                props(&[
                    ("email", PropertyValue::from("bob@example.com")),
                    ("age", PropertyValue::Float(30.0)),
                ]),
            ));

            // Create two indexes via GraphStore trait; second call on same pair must write 0 bytes.
            ok(GraphStore::create_property_index(
                &mut store, "Person", "email",
            ));
            ok(GraphStore::create_property_index(
                &mut store, "Person", "age",
            ));
            ok(store.flush());
            let len_after_create = ok(std::fs::metadata(&wal_path)).len();
            ok(GraphStore::create_property_index(
                &mut store, "Person", "email",
            ));
            ok(store.flush());
            assert_eq!(ok(std::fs::metadata(&wal_path)).len(), len_after_create);

            // Inherent method also persists to WAL.
            store.create_property_index("Person", "city");

            // Drop one index via GraphStore trait; dropping absent index must write 0 bytes.
            assert!(ok(GraphStore::drop_property_index(
                &mut store, "Person", "city"
            )));
            ok(store.flush());
            let len_after_drop = ok(std::fs::metadata(&wal_path)).len();
            assert!(!ok(GraphStore::drop_property_index(
                &mut store, "Person", "city"
            )));
            assert!(!ok(GraphStore::drop_property_index(
                &mut store,
                "Person",
                "never_existed"
            )));
            ok(store.flush());
            assert_eq!(ok(std::fs::metadata(&wal_path)).len(), len_after_drop);

            // Insert a node AFTER index creation to confirm live indexing & replay ordering.
            let n2 = ok(store.create_node(
                vec!["Person".to_owned()],
                props(&[
                    ("email", PropertyValue::from("carol@example.com")),
                    ("age", PropertyValue::Int(42)),
                ]),
            ));
            ok(store.flush());
            (n0, n1, n2)
        };

        // Reopen and verify active indexes survived while dropped index stayed dropped.
        let mut reopened = ok(InMemoryGraphStore::open(cfg.clone()));
        assert!(reopened.has_property_index("Person", "email"));
        assert!(reopened.has_property_index("Person", "age"));
        assert!(!reopened.has_property_index("Person", "city"));
        assert_eq!(
            reopened.list_property_indexes(),
            vec![
                ("Person".to_owned(), "age".to_owned()),
                ("Person".to_owned(), "email".to_owned()),
            ]
        );
        assert_eq!(
            collect_by_property(
                &reopened,
                "Person",
                "email",
                &PropertyValue::from("alice@example.com")
            ),
            BTreeSet::from([n0])
        );
        assert_eq!(
            collect_by_property(
                &reopened,
                "Person",
                "email",
                &PropertyValue::from("carol@example.com")
            ),
            BTreeSet::from([n2])
        );
        assert_eq!(
            collect_by_property(&reopened, "Person", "age", &PropertyValue::Int(30)),
            BTreeSet::from([n0, n1])
        );

        // Drop `age` after reopen, close, and verify it stays dropped on a second reopen.
        assert!(ok(GraphStore::drop_property_index(
            &mut reopened,
            "Person",
            "age"
        )));
        ok(reopened.flush());
        drop(reopened);

        let reopened2 = ok(InMemoryGraphStore::open(cfg));
        assert!(reopened2.has_property_index("Person", "email"));
        assert!(!reopened2.has_property_index("Person", "age"));
        assert!(!reopened2.has_property_index("Person", "city"));
        assert_eq!(
            reopened2.list_property_indexes(),
            vec![("Person".to_owned(), "email".to_owned())]
        );
    }
}

#[test]
fn compact_wal_heavy_churn_preserves_ids_tombstones_indexes_and_shrinks_wal() {
    for sync_mode in [SyncMode::Fsync, SyncMode::Buffered] {
        let dir = ok(TempDir::new());
        let wal_path = dir.path().join("heavy_churn.wal");
        let cfg = StorageConfig::persistent(&wal_path, sync_mode);

        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));

        // Create 500 nodes.
        let mut node_batch = Vec::with_capacity(500);
        for i in 0..500_i64 {
            let label = if i % 2 == 0 { "Person" } else { "Account" };
            node_batch.push((
                vec![label.to_owned()],
                props(&[
                    ("uid", PropertyValue::Int(i)),
                    ("tag", PropertyValue::from(format!("v0_{i}"))),
                    ("group", PropertyValue::Int(i % 10)),
                ]),
            ));
        }
        let node_ids = ok(store.create_nodes_batch(node_batch));
        assert_eq!(node_ids.len(), 500);

        // Create 1,000 edges (including self-loops and cross-links).
        let mut edge_batch = Vec::with_capacity(1_000);
        for i in 0..1_000_usize {
            let src = node_ids[i % 500];
            let dst = if i % 25 == 0 {
                src
            } else {
                node_ids[(i * 7 + 13) % 500]
            };
            edge_batch.push((
                src,
                dst,
                if i % 2 == 0 {
                    "KNOWS".to_owned()
                } else {
                    "LINKS".to_owned()
                },
                props(&[
                    ("eid_seq", PropertyValue::Int(i as i64)),
                    ("weight", PropertyValue::Float(i as f64 * 0.25)),
                ]),
            ));
        }
        let edge_ids = ok(store.create_edges_batch(edge_batch));
        assert_eq!(edge_ids.len(), 1_000);

        // Repeatedly update properties to generate heavy WAL churn.
        for round in 1..=5_i64 {
            for &nid in &node_ids {
                ok(store.set_node_property(
                    nid,
                    "tag".to_owned(),
                    PropertyValue::from(format!("v{round}_{}", nid.as_u64())),
                ));
            }
        }
        for (idx, &eid) in edge_ids.iter().enumerate() {
            if idx % 3 == 0 {
                ok(store.set_edge_property(
                    eid,
                    "weight".to_owned(),
                    PropertyValue::Float(100.0 + idx as f64),
                ));
            }
        }

        // Delete ~80% of nodes leaving tombstones at beginning (0..40), middle, and tail (460..500).
        // Keeping nodes where 40 <= i < 460 && i % 4 == 0 gives 105 live nodes,
        // and we also delete ~80%+ of edges (via detach_delete_node + explicit delete_edge).
        let mut deleted_nodes = BTreeSet::new();
        for (i, &nid) in node_ids.iter().enumerate() {
            let keep = (40..460).contains(&i) && (i % 4 == 0);
            if !keep {
                ok(store.detach_delete_node(nid));
                deleted_nodes.insert(nid);
            }
        }
        // Delete half of remaining live edges directly to create extra edge gaps.
        let remaining_edges = store.all_edge_ids();
        for (k, &eid) in remaining_edges.iter().enumerate() {
            if k % 2 == 0 {
                ok(store.delete_edge(eid));
            }
        }

        // Register 2 secondary property indexes (and create+drop a 3rd to verify it stays absent).
        ok(GraphStore::create_property_index(
            &mut store, "Person", "uid",
        ));
        ok(GraphStore::create_property_index(
            &mut store, "Person", "group",
        ));
        ok(GraphStore::create_property_index(
            &mut store, "Account", "uid",
        ));
        assert!(ok(GraphStore::drop_property_index(
            &mut store, "Account", "uid"
        )));

        // Snapshot exact live state before compaction.
        let expected_nodes: Vec<_> = store
            .all_node_ids()
            .into_iter()
            .map(|id| some(store.get_node(id), "live node before compact").clone())
            .collect();
        let expected_edges: Vec<_> = store
            .all_edge_ids()
            .into_iter()
            .map(|id| some(store.get_edge(id), "live edge before compact").clone())
            .collect();
        assert_eq!(expected_nodes.len(), 105);
        assert!(expected_nodes.len() < 150);
        assert!(expected_edges.len() < 200);
        assert!(deleted_nodes.contains(&NodeId::new(0)));
        assert!(deleted_nodes.contains(&NodeId::new(250)));
        assert!(deleted_nodes.contains(&NodeId::new(499)));

        // Compact WAL!
        let stats = ok(GraphStore::compact_wal(&mut store));
        assert!(
            stats.bytes_after < stats.bytes_before,
            "expected compacted WAL ({}) to shrink below original ({})",
            stats.bytes_after,
            stats.bytes_before
        );
        assert_eq!(stats.live_nodes, expected_nodes.len());
        assert_eq!(stats.live_edges, expected_edges.len());
        assert_eq!(stats.persisted_indexes, 2);

        // No leftover temp file should remain.
        let tmp_path = {
            let mut os = wal_path.as_os_str().to_os_string();
            os.push(".compact.tmp");
            std::path::PathBuf::from(os)
        };
        assert!(!tmp_path.exists());
        assert_eq!(ok(std::fs::metadata(&wal_path)).len(), stats.bytes_after);

        drop(store);

        // Reopen from compacted WAL and verify 100% fidelity!
        let mut reopened = ok(InMemoryGraphStore::open(cfg));
        assert_eq!(reopened.node_count(), expected_nodes.len());
        assert_eq!(reopened.edge_count(), expected_edges.len());

        for expected in &expected_nodes {
            let actual = some(reopened.get_node(expected.id), "surviving node");
            assert_eq!(actual, expected);
        }
        for &deleted_id in &deleted_nodes {
            assert!(reopened.get_node(deleted_id).is_none());
        }

        let live_edge_id_set: BTreeSet<EdgeId> = expected_edges.iter().map(|e| e.id).collect();
        for expected in &expected_edges {
            let actual = some(reopened.get_edge(expected.id), "surviving edge");
            assert_eq!(actual, expected);
        }
        for eid in 0..1_000_u64 {
            let id = EdgeId::new(eid);
            if !live_edge_id_set.contains(&id) {
                assert!(reopened.get_edge(id).is_none());
            }
        }

        // Verify secondary property indexes survived compaction and work via O(1) lookup.
        assert!(reopened.has_property_index("Person", "uid"));
        assert!(reopened.has_property_index("Person", "group"));
        assert!(!reopened.has_property_index("Account", "uid"));
        assert_eq!(
            reopened.list_property_indexes(),
            vec![
                ("Person".to_owned(), "group".to_owned()),
                ("Person".to_owned(), "uid".to_owned()),
            ]
        );
        // Node 40 is even -> Person with uid=40, group=0.
        assert_eq!(
            collect_by_property(&reopened, "Person", "uid", &PropertyValue::Int(40)),
            BTreeSet::from([NodeId::new(40)])
        );
        // Deleted node 0 must NOT appear in index.
        assert!(collect_by_property(&reopened, "Person", "uid", &PropertyValue::Int(0)).is_empty());

        // Verify monotonic ID high-water marks: new node/edge MUST NEVER reuse tombstone slots!
        let new_node = ok(reopened.create_node(
            vec!["Person".to_owned()],
            props(&[("uid", PropertyValue::Int(9_999))]),
        ));
        assert_eq!(new_node, NodeId::new(500));

        let new_edge = ok(reopened.create_edge(
            NodeId::new(40),
            new_node,
            "AFTER_COMPACT".to_owned(),
            PropertyMap::new(),
        ));
        assert_eq!(new_edge, EdgeId::new(1_000));
    }
}

#[test]
fn compact_wal_ephemeral_returns_zero_bytes_and_live_counts() {
    let mut store = InMemoryGraphStore::new_in_memory();
    let n0 = ok(store.create_node(vec!["Person".to_owned()], PropertyMap::new()));
    let n1 = ok(store.create_node(vec!["Person".to_owned()], PropertyMap::new()));
    let _e0 = ok(store.create_edge(n0, n1, "KNOWS".to_owned(), PropertyMap::new()));
    ok(GraphStore::create_property_index(
        &mut store, "Person", "name",
    ));

    let stats = ok(store.compact_wal());
    assert_eq!(stats.bytes_before, 0);
    assert_eq!(stats.bytes_after, 0);
    assert_eq!(stats.live_nodes, 2);
    assert_eq!(stats.live_edges, 1);
    assert_eq!(stats.persisted_indexes, 1);
}

#[test]
fn compact_wal_followed_by_live_mutations_and_reopen_recovers_both() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("compact_then_mutate.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);

    let (n1, n3, e1, e2) = {
        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
        let n0 = ok(store.create_node(
            vec!["User".to_owned()],
            props(&[("name", PropertyValue::from("Ghost"))]),
        ));
        let n1 = ok(store.create_node(
            vec!["User".to_owned()],
            props(&[("name", PropertyValue::from("Alice"))]),
        ));
        let n2 = ok(store.create_node(
            vec!["User".to_owned()],
            props(&[("name", PropertyValue::from("Temp"))]),
        ));
        let e0 = ok(store.create_edge(n0, n1, "OLD".to_owned(), PropertyMap::new()));
        let e1 = ok(store.create_edge(n1, n1, "SELF".to_owned(), PropertyMap::new()));
        ok(store.delete_edge(e0));
        ok(store.delete_node(n0));
        ok(store.delete_node(n2));
        ok(GraphStore::create_property_index(
            &mut store, "User", "name",
        ));

        let stats = ok(store.compact_wal());
        assert_eq!(stats.live_nodes, 1);
        assert_eq!(stats.live_edges, 1);
        assert_eq!(stats.persisted_indexes, 1);

        // Now perform live mutations AFTER compaction on the same store instance!
        let n3 = ok(store.create_node(
            vec!["User".to_owned()],
            props(&[("name", PropertyValue::from("Bob"))]),
        ));
        assert_eq!(n3, NodeId::new(3));

        ok(store.set_node_property(n1, "role".to_owned(), PropertyValue::from("admin")));
        let e2 = ok(store.create_edge(
            n1,
            n3,
            "MENTORS".to_owned(),
            props(&[("since", PropertyValue::Int(2026))]),
        ));
        assert_eq!(e2, EdgeId::new(2));
        ok(GraphStore::create_property_index(
            &mut store, "User", "role",
        ));
        ok(store.flush());
        (n1, n3, e1, e2)
    };

    // First reopen verifies compacted snapshot + post-compaction mutations.
    let mut reopened = ok(InMemoryGraphStore::open(cfg.clone()));
    assert_eq!(reopened.node_count(), 2);
    assert_eq!(reopened.edge_count(), 2);
    assert!(reopened.get_node(NodeId::new(0)).is_none());
    assert!(reopened.get_node(NodeId::new(2)).is_none());
    assert_eq!(
        some(reopened.get_node(n1), "n1").property("role"),
        Some(&PropertyValue::from("admin"))
    );
    assert_eq!(
        some(reopened.get_node(n3), "n3").property("name"),
        Some(&PropertyValue::from("Bob"))
    );
    assert!(reopened.get_edge(e1).is_some());
    assert_eq!(
        some(reopened.get_edge(e2), "e2").property("since"),
        Some(&PropertyValue::Int(2026))
    );
    assert!(reopened.has_property_index("User", "name"));
    assert!(reopened.has_property_index("User", "role"));
    assert_eq!(
        collect_by_property(&reopened, "User", "name", &PropertyValue::from("Bob")),
        BTreeSet::from([n3])
    );
    assert_eq!(
        collect_by_property(&reopened, "User", "role", &PropertyValue::from("admin")),
        BTreeSet::from([n1])
    );

    // Delete EVERYTHING, compact an all-tombstone store, reopen, and ensure IDs STILL advance!
    ok(reopened.detach_delete_node(n1));
    ok(reopened.detach_delete_node(n3));
    let empty_stats = ok(reopened.compact_wal());
    assert_eq!(empty_stats.live_nodes, 0);
    assert_eq!(empty_stats.live_edges, 0);
    assert_eq!(empty_stats.persisted_indexes, 2);
    drop(reopened);

    let mut reopened2 = ok(InMemoryGraphStore::open(cfg));
    assert_eq!(reopened2.node_count(), 0);
    assert_eq!(reopened2.edge_count(), 0);
    assert!(reopened2.has_property_index("User", "name"));
    assert!(reopened2.has_property_index("User", "role"));
    let n4 = ok(reopened2.create_node(vec!["User".to_owned()], PropertyMap::new()));
    assert_eq!(n4, NodeId::new(4));
    let e3 = ok(reopened2.create_edge(n4, n4, "LOOP".to_owned(), PropertyMap::new()));
    assert_eq!(e3, EdgeId::new(3));
}

#[test]
fn wal_rejects_advance_next_ids_regression() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("regress.wal");

    // Write valid header + CreateNode(0) + CreateNode(1) + AdvanceNextIds(next_node_id=1, next_edge_id=0)
    let mut raw = Vec::new();
    raw.extend_from_slice(WAL_MAGIC);
    raw.extend_from_slice(&WAL_VERSION.to_le_bytes());

    let frames = [
        WalRecord::CreateNode {
            id: NodeId::new(0),
            labels: Vec::new(),
            properties: PropertyMap::new(),
        },
        WalRecord::CreateNode {
            id: NodeId::new(1),
            labels: Vec::new(),
            properties: PropertyMap::new(),
        },
        WalRecord::AdvanceNextIds {
            next_node_id: 1,
            next_edge_id: 0,
        },
    ];
    let mut third_offset = 0_u64;
    for (idx, rec) in frames.iter().enumerate() {
        if idx == 2 {
            third_offset = raw.len() as u64;
        }
        let mut payload = Vec::new();
        ok(encode_record(rec, &mut payload));
        let crc = crc32fast::hash(&payload);
        raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(&crc.to_le_bytes());
        raw.extend_from_slice(&payload);
    }
    ok(std::fs::write(&wal_path, &raw));

    let err = InMemoryGraphStore::open(StorageConfig::persistent(&wal_path, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset, .. }) if offset == third_offset
    ));

    // Also verify edge ID regression is rejected.
    let edge_wal = dir.path().join("edge_regress.wal");
    let mut raw = Vec::new();
    raw.extend_from_slice(WAL_MAGIC);
    raw.extend_from_slice(&WAL_VERSION.to_le_bytes());
    let edge_frames = [
        WalRecord::CreateNode {
            id: NodeId::new(0),
            labels: Vec::new(),
            properties: PropertyMap::new(),
        },
        WalRecord::CreateEdge {
            id: EdgeId::new(0),
            src: NodeId::new(0),
            dst: NodeId::new(0),
            rel_type: "SELF".to_owned(),
            properties: PropertyMap::new(),
        },
        WalRecord::AdvanceNextIds {
            next_node_id: 1,
            next_edge_id: 0,
        },
    ];
    let mut regress_offset = 0_u64;
    for (idx, rec) in edge_frames.iter().enumerate() {
        if idx == 2 {
            regress_offset = raw.len() as u64;
        }
        let mut payload = Vec::new();
        ok(encode_record(rec, &mut payload));
        let crc = crc32fast::hash(&payload);
        raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(&crc.to_le_bytes());
        raw.extend_from_slice(&payload);
    }
    ok(std::fs::write(&edge_wal, &raw));
    let err = InMemoryGraphStore::open(StorageConfig::persistent(&edge_wal, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset, .. }) if offset == regress_offset
    ));
}

#[test]
fn range_index_numeric_string_bool_intervals_precision_and_early_break() {
    let mut store = InMemoryGraphStore::new_in_memory();

    let big_minus1: i64 = (1_i64 << 53) - 1;
    let big_0: i64 = 1_i64 << 53;
    let big_1: i64 = (1_i64 << 53) + 1;
    let big_2: i64 = (1_i64 << 53) + 2;
    let big_3: i64 = (1_i64 << 53) + 3;
    let big_4: i64 = (1_i64 << 53) + 4;

    // Seed mixed-domain nodes BEFORE creating the range index to test backfilling + parity.
    let n_neg = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Float(-10.5))]),
    ));
    let n_neg_zero = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Float(-0.0))]),
    ));
    let n_zero_int = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(0))]),
    ));
    let n_ten = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(10))]),
    ));
    let n_twenty_f = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Float(20.0))]),
    ));
    let n_thirty = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(30))]),
    ));
    let n_nan = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Float(f64::NAN))]),
    ));
    let n_big_m1 = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(big_minus1))]),
    ));
    let n_big_0 = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(big_0))]),
    ));
    let n_big_1 = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(big_1))]),
    ));
    let n_big_2 = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(big_2))]),
    ));
    let n_big_3 = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(big_3))]),
    ));
    let n_big_4 = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Int(big_4))]),
    ));
    let n_big_f = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Float(big_0 as f64))]),
    ));
    // Strings, Bools, and List on the SAME (label, key) to verify strict domain separation!
    let n_str_ac = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::from("Acorn"))]),
    ));
    let n_str_adam = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::from("Adam"))]),
    ));
    let n_str_adela = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::from("Adela"))]),
    ));
    let n_str_aeon = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::from("Aeon"))]),
    ));
    let n_bool_f = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Bool(false))]),
    ));
    let n_bool_t = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Bool(true))]),
    ));
    let n_list = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::List(vec![PropertyValue::Int(10)]))]),
    ));
    let n_null = ok(store.create_node(
        vec!["Metric".to_owned()],
        props(&[("v", PropertyValue::Null)]),
    ));

    let v_neg_zero = PropertyValue::Float(-0.0);
    let v_zero = PropertyValue::Int(0);
    let v_10 = PropertyValue::Int(10);
    let v_20 = PropertyValue::Int(20);
    let v_30 = PropertyValue::Float(30.0);
    let v_big_0 = PropertyValue::Int(big_0);
    let v_big_1 = PropertyValue::Int(big_1);
    let v_big_2 = PropertyValue::Int(big_2);
    let v_big_4 = PropertyValue::Int(big_4);
    let v_ad = PropertyValue::from("Ad");
    let v_ae = PropertyValue::from("Ae");
    let v_false = PropertyValue::Bool(false);
    let v_true = PropertyValue::Bool(true);
    let v_nan = PropertyValue::Float(f64::NAN);
    let v_null = PropertyValue::Null;

    let test_queries: Vec<(Bound<&PropertyValue>, Bound<&PropertyValue>)> = vec![
        // Numeric: >, >=, <, <=, closed, half-open, open
        (Bound::Excluded(&v_neg_zero), Bound::Unbounded),
        (Bound::Included(&v_neg_zero), Bound::Included(&v_20)),
        (Bound::Included(&v_zero), Bound::Excluded(&v_20)),
        (Bound::Excluded(&v_10), Bound::Included(&v_30)),
        (Bound::Unbounded, Bound::Excluded(&v_zero)),
        (Bound::Unbounded, Bound::Included(&v_neg_zero)),
        (Bound::Excluded(&v_10), Bound::Excluded(&v_30)),
        // 2^53 precision boundaries
        (Bound::Excluded(&v_big_0), Bound::Unbounded),
        (Bound::Included(&v_big_1), Bound::Included(&v_big_1)),
        (Bound::Excluded(&v_big_0), Bound::Included(&v_big_2)),
        (Bound::Included(&v_big_0), Bound::Excluded(&v_big_4)),
        (Bound::Excluded(&v_big_0), Bound::Excluded(&v_big_1)),
        (Bound::Included(&v_big_1), Bound::Included(&v_big_0)),
        // String prefix & open/closed ranges
        (Bound::Included(&v_ad), Bound::Excluded(&v_ae)),
        (Bound::Excluded(&v_ad), Bound::Included(&v_ae)),
        (Bound::Unbounded, Bound::Excluded(&v_ad)),
        (Bound::Included(&v_ae), Bound::Unbounded),
        // Bool ranges
        (Bound::Included(&v_false), Bound::Included(&v_true)),
        (Bound::Excluded(&v_false), Bound::Included(&v_true)),
        (Bound::Unbounded, Bound::Excluded(&v_true)),
        // Inverted, empty, mixed-domain, NaN, Null, and Unbounded..Unbounded
        (Bound::Included(&v_30), Bound::Included(&v_10)),
        (Bound::Excluded(&v_20), Bound::Excluded(&v_20)),
        (Bound::Included(&v_10), Bound::Included(&v_ae)),
        (Bound::Included(&v_nan), Bound::Unbounded),
        (Bound::Included(&v_null), Bound::Unbounded),
        (Bound::Unbounded, Bound::Unbounded),
    ];

    // Capture exact baseline results BEFORE registering the range index (fallback scan).
    let expected_results: Vec<BTreeSet<NodeId>> = test_queries
        .iter()
        .map(|&(lo, hi)| collect_by_range(&store, "Metric", "v", lo, hi))
        .collect();

    // Spot-check key expected sets explicitly.
    // ["Ad", "Ae") -> {Adam, Adela}
    assert_eq!(
        collect_by_range(
            &store,
            "Metric",
            "v",
            Bound::Included(&v_ad),
            Bound::Excluded(&v_ae)
        ),
        BTreeSet::from([n_str_adam, n_str_adela])
    );
    // [Int(0), Int(20)) -> {n_neg_zero, n_zero_int, n_ten}
    assert_eq!(
        collect_by_range(
            &store,
            "Metric",
            "v",
            Bound::Included(&v_zero),
            Bound::Excluded(&v_20)
        ),
        BTreeSet::from([n_neg_zero, n_zero_int, n_ten])
    );
    // > Int(2^53) -> {big_1, big_2, big_3, big_4} (MUST exclude big_0 AND big_f!)
    assert_eq!(
        collect_by_range(
            &store,
            "Metric",
            "v",
            Bound::Excluded(&v_big_0),
            Bound::Unbounded
        ),
        BTreeSet::from([n_big_1, n_big_2, n_big_3, n_big_4])
    );
    // [Int(2^53), Int(2^53 + 4)) -> {big_0, big_1, big_2, big_3, big_f} (MUST include big_3!)
    assert_eq!(
        collect_by_range(
            &store,
            "Metric",
            "v",
            Bound::Included(&v_big_0),
            Bound::Excluded(&v_big_4)
        ),
        BTreeSet::from([n_big_0, n_big_1, n_big_2, n_big_3, n_big_f])
    );
    // (false, true] -> {n_bool_t}
    assert_eq!(
        collect_by_range(
            &store,
            "Metric",
            "v",
            Bound::Excluded(&v_false),
            Bound::Included(&v_true)
        ),
        BTreeSet::from([n_bool_t])
    );

    // Now create range index and verify 100% parity on EVERY single query!
    assert!(!store.has_range_index("Metric", "v"));
    ok(store.create_range_index("Metric", "v"));
    ok(store.create_range_index("Metric", "v")); // idempotent
    assert!(store.has_range_index("Metric", "v"));
    assert_eq!(
        store.list_range_indexes(),
        vec![("Metric".to_owned(), "v".to_owned())]
    );

    for (idx, &(lo, hi)) in test_queries.iter().enumerate() {
        let indexed = collect_by_range(&store, "Metric", "v", lo, hi);
        assert_eq!(
            indexed, expected_results[idx],
            "range parity mismatch at query #{idx}"
        );
    }

    // Verify sorted order emitted by RangeIndex on strings & numbers.
    assert_eq!(
        collect_by_range_ordered(
            &store,
            "Metric",
            "v",
            Bound::Included(&v_ad),
            Bound::Excluded(&v_ae)
        ),
        vec![n_str_adam, n_str_adela]
    );
    assert_eq!(
        collect_by_range_ordered(
            &store,
            "Metric",
            "v",
            Bound::Included(&v_10),
            Bound::Included(&v_30)
        ),
        vec![n_ten, n_twenty_f, n_thirty]
    );

    // Verify ControlFlow::Break stops immediately on both exact and boundary-verified seeks.
    let mut visited_str = 0usize;
    store.for_each_node_by_property_range(
        "Metric",
        "v",
        Bound::Included(&v_ad),
        Bound::Excluded(&v_ae),
        &mut |_| {
            visited_str += 1;
            ControlFlow::Break(())
        },
    );
    assert_eq!(visited_str, 1);

    let mut visited_big = 0usize;
    store.for_each_node_by_property_range(
        "Metric",
        "v",
        Bound::Excluded(&v_big_0),
        Bound::Unbounded,
        &mut |_| {
            visited_big += 1;
            ControlFlow::Break(())
        },
    );
    assert_eq!(visited_big, 1);

    // Suppress unused bindings while ensuring all created nodes remain alive and accounted for.
    let _ = (
        n_neg, n_nan, n_big_m1, n_str_ac, n_str_aeon, n_bool_f, n_list, n_null,
    );
}

#[test]
fn range_index_stays_synchronized_across_all_node_mutations() {
    let mut store = InMemoryGraphStore::new_in_memory();
    ok(store.create_range_index("Person", "age"));

    // create_node & create_nodes_batch
    let n0 = ok(store.create_node(
        vec!["Person".to_owned()],
        props(&[("age", PropertyValue::Int(20))]),
    ));
    let batch = ok(store.create_nodes_batch(vec![
        (
            vec!["Person".to_owned()],
            props(&[("age", PropertyValue::Int(25))]),
        ),
        (
            vec!["Person".to_owned()],
            props(&[("age", PropertyValue::Int(35))]),
        ),
        (
            vec!["Guest".to_owned()],
            props(&[("age", PropertyValue::Int(28))]),
        ),
    ]));
    let n1 = batch[0];
    let n2 = batch[1];
    let n3 = batch[2];
    let e0 = ok(store.create_edge(n1, n2, "KNOWS".to_owned(), PropertyMap::new()));

    let v20 = PropertyValue::Int(20);
    let v30 = PropertyValue::Int(30);
    assert_eq!(
        collect_by_range(
            &store,
            "Person",
            "age",
            Bound::Included(&v20),
            Bound::Included(&v30)
        ),
        BTreeSet::from([n0, n1])
    );

    // set_node_property moves n0 out of [20, 30] and n2 into [20, 30]
    ok(store.set_node_property(n0, "age".to_owned(), PropertyValue::Int(45)));
    ok(store.set_node_property(n2, "age".to_owned(), PropertyValue::Float(29.5)));
    assert_eq!(
        collect_by_range(
            &store,
            "Person",
            "age",
            Bound::Included(&v20),
            Bound::Included(&v30)
        ),
        BTreeSet::from([n1, n2])
    );

    // add_node_label brings n3 (age=28) into Person range index
    ok(store.add_node_label(n3, "Person".to_owned()));
    assert_eq!(
        collect_by_range(
            &store,
            "Person",
            "age",
            Bound::Included(&v20),
            Bound::Included(&v30)
        ),
        BTreeSet::from([n1, n2, n3])
    );

    // remove_node_label removes n3 from Person range index
    ok(store.remove_node_label(n3, "Person"));
    assert_eq!(
        collect_by_range(
            &store,
            "Person",
            "age",
            Bound::Included(&v20),
            Bound::Included(&v30)
        ),
        BTreeSet::from([n1, n2])
    );

    // set_node_properties (Null removal + value update)
    ok(store.set_node_properties(n0, vec![("age".to_owned(), PropertyValue::Int(22))]));
    ok(store.set_node_properties(n2, vec![("age".to_owned(), PropertyValue::Null)]));
    assert_eq!(
        collect_by_range(
            &store,
            "Person",
            "age",
            Bound::Included(&v20),
            Bound::Included(&v30)
        ),
        BTreeSet::from([n0, n1])
    );

    // remove_node_property
    ok(store.remove_node_property(n0, "age"));
    assert_eq!(
        collect_by_range(
            &store,
            "Person",
            "age",
            Bound::Included(&v20),
            Bound::Included(&v30)
        ),
        BTreeSet::from([n1])
    );

    // detach_delete_node removes n1 and its edge e0 cleanly from range index
    ok(store.detach_delete_node(n1));
    assert!(store.get_edge(e0).is_none());
    assert!(collect_by_range(
        &store,
        "Person",
        "age",
        Bound::Included(&v20),
        Bound::Included(&v30)
    )
    .is_empty());

    // delete_node removes n0 cleanly after setting age back
    ok(store.set_node_property(n0, "age".to_owned(), PropertyValue::Int(24)));
    assert_eq!(
        collect_by_range(
            &store,
            "Person",
            "age",
            Bound::Included(&v20),
            Bound::Included(&v30)
        ),
        BTreeSet::from([n0])
    );
    ok(store.delete_node(n0));
    assert!(collect_by_range(
        &store,
        "Person",
        "age",
        Bound::Included(&v20),
        Bound::Included(&v30)
    )
    .is_empty());

    // Dropping range index returns true then false, and fallback still works
    assert!(ok(store.drop_range_index("Person", "age")));
    assert!(!ok(store.drop_range_index("Person", "age")));
    assert!(!store.has_range_index("Person", "age"));
    assert!(store.list_range_indexes().is_empty());
}

#[test]
fn unique_constraints_enforce_all_writes_atomicity_and_index_independence() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("constraints.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);
    let mut store = ok(InMemoryGraphStore::open(cfg));

    // Pre-existing duplicates prevent creating a unique constraint without mutating store or WAL.
    let dup0 = ok(store.create_node(
        vec!["User".to_owned()],
        props(&[("code", PropertyValue::Int(42))]),
    ));
    let dup1 = ok(store.create_node(
        vec!["User".to_owned()],
        props(&[("code", PropertyValue::Float(42.0))]),
    ));
    let len_before_fail = ok(std::fs::metadata(&wal_path)).len();
    let err = store.create_unique_constraint("User", "code");
    assert!(matches!(
        err,
        Err(GraphError::ConstraintViolation { ref label, ref property, .. })
            if label == "User" && property == "code"
    ));
    assert!(!store.has_unique_constraint("User", "code"));
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), len_before_fail);

    // Remove the duplicate value, then constraint creation succeeds (and is idempotent).
    ok(store.delete_node(dup1));
    ok(store.create_unique_constraint("User", "code"));
    assert!(store.has_unique_constraint("User", "code"));
    let len_after_create = ok(std::fs::metadata(&wal_path)).len();
    ok(store.create_unique_constraint("User", "code"));
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), len_after_create);

    // Also add a string uniqueness constraint on (:Person {email}).
    ok(store.create_unique_constraint("Person", "email"));
    assert_eq!(
        store.list_unique_constraints(),
        vec![
            ("Person".to_owned(), "email".to_owned()),
            ("User".to_owned(), "code".to_owned()),
        ]
    );

    // create_node: unique value succeeds, duplicate rejected before WAL write!
    let alice = ok(store.create_node(
        vec!["Person".to_owned()],
        props(&[("email", PropertyValue::from("alice@example.com"))]),
    ));
    // Multiple nodes with missing or Null email are allowed!
    let _no_email1 = ok(store.create_node(vec!["Person".to_owned()], PropertyMap::new()));
    let _no_email2 = ok(store.create_node(
        vec!["Person".to_owned()],
        props(&[("email", PropertyValue::Null)]),
    ));
    // Numeric Cypher equality: Int(42) collides with Float(42.0), while 2^53 and 2^53 + 1 coexist!
    let len_before_dup = ok(std::fs::metadata(&wal_path)).len();
    let nodes_before_dup = store.node_count();
    assert!(matches!(
        store.create_node(
            vec!["User".to_owned()],
            props(&[("code", PropertyValue::Float(42.0))]),
        ),
        Err(GraphError::ConstraintViolation { ref label, ref property, .. })
            if label == "User" && property == "code"
    ));
    assert_eq!(store.node_count(), nodes_before_dup);
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), len_before_dup);

    let big_even: i64 = 1_i64 << 53;
    let big_odd: i64 = (1_i64 << 53) + 1;
    let _u_even = ok(store.create_node(
        vec!["User".to_owned()],
        props(&[("code", PropertyValue::Int(big_even))]),
    ));
    let _u_odd = ok(store.create_node(
        vec!["User".to_owned()],
        props(&[("code", PropertyValue::Int(big_odd))]),
    ));
    assert!(matches!(
        store.create_node(
            vec!["User".to_owned()],
            props(&[("code", PropertyValue::Int(big_odd))]),
        ),
        Err(GraphError::ConstraintViolation { .. })
    ));

    // create_nodes_batch: atomic rollback on existing collision AND intra-batch collision!
    let wal_before_batch = ok(std::fs::metadata(&wal_path)).len();
    let count_before_batch = store.node_count();
    assert!(matches!(
        store.create_nodes_batch(vec![
            (
                vec!["Person".to_owned()],
                props(&[("email", PropertyValue::from("fresh@example.com"))]),
            ),
            (
                vec!["Person".to_owned()],
                props(&[("email", PropertyValue::from("alice@example.com"))]),
            ),
        ]),
        Err(GraphError::ConstraintViolation { ref label, ref property, .. })
            if label == "Person" && property == "email"
    ));
    assert_eq!(store.node_count(), count_before_batch);
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), wal_before_batch);

    // Intra-batch collision (not in store yet, collides with earlier item in same batch)
    assert!(matches!(
        store.create_nodes_batch(vec![
            (
                vec!["Person".to_owned()],
                props(&[("email", PropertyValue::from("intra@example.com"))]),
            ),
            (
                vec!["Person".to_owned()],
                props(&[("email", PropertyValue::from("intra@example.com"))]),
            ),
        ]),
        Err(GraphError::ConstraintViolation { .. })
    ));
    assert_eq!(store.node_count(), count_before_batch);
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), wal_before_batch);

    // Valid batch succeeds!
    let batch_ids = ok(store.create_nodes_batch(vec![
        (
            vec!["Person".to_owned()],
            props(&[("email", PropertyValue::from("bob@example.com"))]),
        ),
        (
            vec!["Person".to_owned()],
            props(&[("email", PropertyValue::from("carol@example.com"))]),
        ),
    ]));
    let bob = batch_ids[0];
    let carol = batch_ids[1];

    // O(1) lookup via constraint_index even without a separate property index!
    assert!(!store.has_property_index("Person", "email"));
    assert_eq!(
        collect_by_property(
            &store,
            "Person",
            "email",
            &PropertyValue::from("bob@example.com")
        ),
        BTreeSet::from([bob])
    );

    // set_node_property: same node allowed, different node rejected, Null allowed & frees value!
    ok(store.set_node_property(
        alice,
        "email".to_owned(),
        PropertyValue::from("alice@example.com"),
    ));
    assert!(matches!(
        store.set_node_property(
            bob,
            "email".to_owned(),
            PropertyValue::from("alice@example.com"),
        ),
        Err(GraphError::ConstraintViolation { .. })
    ));
    assert_eq!(
        some(store.get_node(bob), "bob").property("email"),
        Some(&PropertyValue::from("bob@example.com"))
    );

    // set_node_properties: atomic rollback on conflict (neither 'note' nor 'email' changes!)
    assert!(matches!(
        store.set_node_properties(
            bob,
            vec![
                ("note".to_owned(), PropertyValue::from("should_not_persist")),
                ("email".to_owned(), PropertyValue::from("carol@example.com")),
            ],
        ),
        Err(GraphError::ConstraintViolation { .. })
    ));
    assert_eq!(some(store.get_node(bob), "bob").property("note"), None);

    // Setting email to Null frees "bob@example.com" for reuse!
    ok(store.set_node_property(bob, "email".to_owned(), PropertyValue::Null));
    ok(store.set_node_property(
        carol,
        "email".to_owned(),
        PropertyValue::from("bob@example.com"),
    ));

    // add_node_label conflict: unlabeled node with colliding email cannot gain :Person!
    let outsider = ok(store.create_node(
        vec!["Prospect".to_owned()],
        props(&[("email", PropertyValue::from("alice@example.com"))]),
    ));
    assert!(matches!(
        store.add_node_label(outsider, "Person".to_owned()),
        Err(GraphError::ConstraintViolation { ref label, ref property, .. })
            if label == "Person" && property == "email"
    ));
    assert!(!some(store.get_node(outsider), "outsider").has_label("Person"));

    // Deleting alice frees "alice@example.com", so outsider can now gain :Person!
    ok(store.delete_node(alice));
    ok(store.add_node_label(outsider, "Person".to_owned()));
    assert!(some(store.get_node(outsider), "outsider").has_label("Person"));

    // Independence between property index, range index, and unique constraint!
    ok(GraphStore::create_property_index(
        &mut store, "Person", "email",
    ));
    ok(store.create_range_index("Person", "email"));
    assert!(store.has_property_index("Person", "email"));
    assert!(store.has_range_index("Person", "email"));
    assert!(store.has_unique_constraint("Person", "email"));

    // Dropping the property index MUST NOT break the unique constraint!
    assert!(ok(GraphStore::drop_property_index(
        &mut store, "Person", "email"
    )));
    assert!(!store.has_property_index("Person", "email"));
    assert!(store.has_unique_constraint("Person", "email"));
    assert!(matches!(
        store.create_node(
            vec!["Person".to_owned()],
            props(&[("email", PropertyValue::from("alice@example.com"))]),
        ),
        Err(GraphError::ConstraintViolation { .. })
    ));

    // Dropping the unique constraint lifts the restriction without touching the range index!
    assert!(ok(store.drop_unique_constraint("Person", "email")));
    assert!(!ok(store.drop_unique_constraint("Person", "email")));
    assert!(!store.has_unique_constraint("Person", "email"));
    assert!(store.has_range_index("Person", "email"));
    let _dup_ok = ok(store.create_node(
        vec!["Person".to_owned()],
        props(&[("email", PropertyValue::from("alice@example.com"))]),
    ));
    let _ = dup0;
}

#[test]
fn range_indexes_and_unique_constraints_survive_restart_and_wal_compaction() {
    for sync_mode in [SyncMode::Fsync, SyncMode::Buffered] {
        let dir = ok(TempDir::new());
        let wal_path = dir.path().join("phase6_persist.wal");
        let cfg = StorageConfig::persistent(&wal_path, sync_mode);

        let (n0, n2) = {
            let mut store = ok(InMemoryGraphStore::open(cfg.clone()));

            let n0 = ok(store.create_node(
                vec!["Person".to_owned()],
                props(&[
                    ("email", PropertyValue::from("alice@example.com")),
                    ("age", PropertyValue::Int(28)),
                ]),
            ));
            let n1 = ok(store.create_node(
                vec!["Person".to_owned()],
                props(&[
                    ("email", PropertyValue::from("temp@example.com")),
                    ("age", PropertyValue::Int(22)),
                ]),
            ));

            // Create exact index, range index, and unique constraint (plus drop a temp pair).
            ok(GraphStore::create_property_index(
                &mut store, "Person", "email",
            ));
            ok(store.create_range_index("Person", "age"));
            ok(store.create_range_index("Person", "temp_range"));
            assert!(ok(store.drop_range_index("Person", "temp_range")));

            ok(store.create_unique_constraint("Person", "email"));
            ok(store.create_unique_constraint("Person", "temp_unique"));
            assert!(ok(store.drop_unique_constraint("Person", "temp_unique")));

            // Delete n1 and create n2 after schema registration to exercise live updates + gaps.
            ok(store.delete_node(n1));
            let n2 = ok(store.create_node(
                vec!["Person".to_owned()],
                props(&[
                    ("email", PropertyValue::from("bob@example.com")),
                    ("age", PropertyValue::Int(35)),
                ]),
            ));
            ok(store.flush());
            (n0, n2)
        };

        // 1. Normal restart (replaying WAL tags 19..=22 directly).
        let mut reopened = ok(InMemoryGraphStore::open(cfg.clone()));
        assert!(reopened.has_property_index("Person", "email"));
        assert!(reopened.has_range_index("Person", "age"));
        assert!(!reopened.has_range_index("Person", "temp_range"));
        assert!(reopened.has_unique_constraint("Person", "email"));
        assert!(!reopened.has_unique_constraint("Person", "temp_unique"));
        assert_eq!(
            reopened.list_range_indexes(),
            vec![("Person".to_owned(), "age".to_owned())]
        );
        assert_eq!(
            reopened.list_unique_constraints(),
            vec![("Person".to_owned(), "email".to_owned())]
        );

        let v25 = PropertyValue::Int(25);
        let v40 = PropertyValue::Int(40);
        assert_eq!(
            collect_by_range(
                &reopened,
                "Person",
                "age",
                Bound::Included(&v25),
                Bound::Included(&v40)
            ),
            BTreeSet::from([n0, n2])
        );
        // Deleted n1's email must be reusable, while n0's email must still be rejected!
        assert!(matches!(
            reopened.create_node(
                vec!["Person".to_owned()],
                props(&[("email", PropertyValue::from("alice@example.com"))]),
            ),
            Err(GraphError::ConstraintViolation { .. })
        ));

        // 2. Compact WAL and verify CompactionStats + full survival after reopen!
        let stats = ok(reopened.compact_wal());
        assert_eq!(stats.live_nodes, 2);
        assert_eq!(stats.live_edges, 0);
        // 1 exact property index + 1 range index = 2 persisted indexes.
        assert_eq!(stats.persisted_indexes, 2);
        drop(reopened);

        let mut after_compact = ok(InMemoryGraphStore::open(cfg));
        assert!(after_compact.has_property_index("Person", "email"));
        assert!(after_compact.has_range_index("Person", "age"));
        assert!(!after_compact.has_range_index("Person", "temp_range"));
        assert!(after_compact.has_unique_constraint("Person", "email"));
        assert!(!after_compact.has_unique_constraint("Person", "temp_unique"));

        assert_eq!(
            collect_by_range(
                &after_compact,
                "Person",
                "age",
                Bound::Included(&v25),
                Bound::Excluded(&PropertyValue::Int(35))
            ),
            BTreeSet::from([n0])
        );
        // Unique constraint is still enforced after compaction + reopen!
        assert!(matches!(
            after_compact.create_node(
                vec!["Person".to_owned()],
                props(&[("email", PropertyValue::from("bob@example.com"))]),
            ),
            Err(GraphError::ConstraintViolation { .. })
        ));
        // Inserting a fresh unique node after compaction works and updates range index!
        let n3 = ok(after_compact.create_node(
            vec!["Person".to_owned()],
            props(&[
                ("email", PropertyValue::from("temp@example.com")),
                ("age", PropertyValue::Int(31)),
            ]),
        ));
        assert_eq!(n3, NodeId::new(3));
        assert_eq!(
            collect_by_range(
                &after_compact,
                "Person",
                "age",
                Bound::Included(&v25),
                Bound::Included(&v40)
            ),
            BTreeSet::from([n0, n2, n3])
        );
    }
}

#[test]
fn wal_rejects_corrupted_unique_constraint_replay() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("corrupt_constraint.wal");

    let mut raw = Vec::new();
    raw.extend_from_slice(WAL_MAGIC);
    raw.extend_from_slice(&WAL_VERSION.to_le_bytes());

    let frames = [
        WalRecord::CreateNode {
            id: NodeId::new(0),
            labels: vec!["User".to_owned()],
            properties: props(&[("email", PropertyValue::from("dup@example.com"))]),
        },
        WalRecord::CreateNode {
            id: NodeId::new(1),
            labels: vec!["User".to_owned()],
            properties: props(&[("email", PropertyValue::from("dup@example.com"))]),
        },
        WalRecord::CreateUniqueConstraint {
            label: "User".to_owned(),
            key: "email".to_owned(),
        },
    ];
    let mut constraint_offset = 0_u64;
    for (idx, rec) in frames.iter().enumerate() {
        if idx == 2 {
            constraint_offset = raw.len() as u64;
        }
        let mut payload = Vec::new();
        ok(encode_record(rec, &mut payload));
        let crc = crc32fast::hash(&payload);
        raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        raw.extend_from_slice(&crc.to_le_bytes());
        raw.extend_from_slice(&payload);
    }
    ok(std::fs::write(&wal_path, &raw));

    let err = InMemoryGraphStore::open(StorageConfig::persistent(&wal_path, SyncMode::Fsync));
    assert!(matches!(
        err,
        Err(GraphError::WalCorruption { offset, .. }) if offset == constraint_offset
    ));
}

// ===========================================================================
// Phase 7 — Explicit ACID Transactions (Undo Log + Deferred WAL Buffer)
// ===========================================================================

#[test]
fn tx_rollback_restores_exact_state_and_writes_zero_wal_bytes() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("tx_rollback.wal");
    let cfg = StorageConfig::persistent(&wal_path, SyncMode::Fsync);

    let mut store = ok(InMemoryGraphStore::open(cfg.clone()));

    // Seed pre-transaction state: nodes, edges (including self-loop), exact index, range index, unique constraint.
    let n0 = ok(store.create_node(
        vec!["User".to_owned(), "Member".to_owned()],
        props(&[
            ("email", PropertyValue::from("alice@example.com")),
            ("age", PropertyValue::Int(30)),
            ("bio", PropertyValue::from("original")),
        ]),
    ));
    let n1 = ok(store.create_node(
        vec!["User".to_owned()],
        props(&[
            ("email", PropertyValue::from("bob@example.com")),
            ("age", PropertyValue::Int(40)),
        ]),
    ));
    let n2 = ok(store.create_node(
        vec!["Temp".to_owned()],
        props(&[("tag", PropertyValue::from("keep"))]),
    ));
    let e0 = ok(store.create_edge(
        n0,
        n1,
        "KNOWS".to_owned(),
        props(&[("since", PropertyValue::Int(2020))]),
    ));
    let e1 = ok(store.create_edge(
        n0,
        n0,
        "SELF".to_owned(),
        props(&[("loop", PropertyValue::Bool(true))]),
    ));
    ok(GraphStore::create_property_index(&mut store, "User", "bio"));
    ok(GraphStore::create_range_index(&mut store, "User", "age"));
    ok(GraphStore::create_unique_constraint(
        &mut store, "User", "email",
    ));

    let wal_size_before = ok(std::fs::metadata(&wal_path)).len();
    assert!(!store.in_transaction());

    // Begin transaction and perform EVERY mutation type!
    ok(store.begin_transaction());
    assert!(store.in_transaction());

    // 1. create_node & create_nodes_batch
    let tx_n3 = ok(store.create_node(
        vec!["User".to_owned()],
        props(&[
            ("email", PropertyValue::from("carol@example.com")),
            ("age", PropertyValue::Int(35)),
        ]),
    ));
    assert_eq!(tx_n3, NodeId::new(3));
    let batch_nodes = ok(store.create_nodes_batch(vec![
        (
            vec!["User".to_owned()],
            props(&[
                ("email", PropertyValue::from("dave@example.com")),
                ("age", PropertyValue::Int(45)),
            ]),
        ),
        (
            vec!["Temp".to_owned()],
            props(&[("tag", PropertyValue::from("tx-batch"))]),
        ),
    ]));
    assert_eq!(batch_nodes, vec![NodeId::new(4), NodeId::new(5)]);

    // 2. create_edge & create_edges_batch
    let tx_e2 = ok(store.create_edge(
        n1,
        tx_n3,
        "KNOWS".to_owned(),
        props(&[("since", PropertyValue::Int(2025))]),
    ));
    let batch_edges = ok(store.create_edges_batch(vec![
        (
            tx_n3,
            batch_nodes[0],
            "FOLLOWS".to_owned(),
            PropertyMap::new(),
        ),
        (batch_nodes[0], n0, "FOLLOWS".to_owned(), PropertyMap::new()),
    ]));
    assert_eq!(batch_edges.len(), 2);

    // 3. Node property & label updates
    ok(store.set_node_property(n0, "age".to_owned(), PropertyValue::Int(99)));
    ok(store.set_node_properties(
        n1,
        vec![
            ("age".to_owned(), PropertyValue::Int(41)),
            ("extra".to_owned(), PropertyValue::from("yes")),
        ],
    ));
    ok(store.remove_node_property(n0, "bio"));
    ok(store.add_node_label(n1, "Admin".to_owned()));
    ok(store.remove_node_label(n0, "Member"));

    // 4. Edge property updates
    ok(store.set_edge_property(e0, "since".to_owned(), PropertyValue::Int(1999)));
    ok(store.set_edge_properties(
        tx_e2,
        vec![
            ("since".to_owned(), PropertyValue::Int(2026)),
            ("weight".to_owned(), PropertyValue::Float(2.5)),
        ],
    ));
    ok(store.remove_edge_property(e0, "since"));

    // 5. Deletions: delete_edge, delete_node, detach_delete_node (with self-loop!)
    ok(store.delete_edge(batch_edges[1]));
    ok(store.delete_node(n2));
    ok(store.detach_delete_node(n0));

    // 6. DDL inside transaction: create/drop exact index, range index, unique constraint
    assert!(ok(GraphStore::drop_property_index(
        &mut store, "User", "bio"
    )));
    ok(GraphStore::create_property_index(&mut store, "Temp", "tag"));
    assert!(ok(GraphStore::drop_range_index(&mut store, "User", "age")));
    ok(GraphStore::create_range_index(&mut store, "User", "extra"));
    assert!(ok(GraphStore::drop_unique_constraint(
        &mut store, "User", "email"
    )));
    ok(GraphStore::create_unique_constraint(
        &mut store, "Temp", "tag",
    ));

    // Read-your-own-writes inside the transaction sees all uncommitted mutations!
    assert!(store.get_node(n0).is_none());
    assert!(store.get_node(n2).is_none());
    assert!(store.get_node(tx_n3).is_some());
    assert!(store.has_property_index("Temp", "tag"));
    assert!(!store.has_property_index("User", "bio"));
    assert!(!store.has_range_index("User", "age"));
    assert!(store.has_unique_constraint("Temp", "tag"));
    assert!(!store.has_unique_constraint("User", "email"));

    // ZERO uncommitted bytes may have touched the WAL file!
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), wal_size_before);

    // Rollback!
    ok(store.rollback_transaction());
    assert!(!store.in_transaction());

    // WAL file STILL has exact pre-transaction byte length.
    assert_eq!(ok(std::fs::metadata(&wal_path)).len(), wal_size_before);

    // Verify 100% identical in-memory state!
    assert_eq!(store.node_count(), 3);
    assert_eq!(store.edge_count(), 2);
    assert!(store.get_node(tx_n3).is_none());
    assert!(store.get_node(batch_nodes[0]).is_none());
    assert!(store.get_node(batch_nodes[1]).is_none());
    assert!(store.get_edge(tx_e2).is_none());

    let restored_n0 = match store.get_node(n0) {
        Some(n) => n,
        None => panic!("n0 should be restored after rollback"),
    };
    assert_eq!(
        restored_n0.labels,
        vec!["User".to_owned(), "Member".to_owned()]
    );
    assert_eq!(
        restored_n0.property("email"),
        Some(&PropertyValue::from("alice@example.com"))
    );
    assert_eq!(restored_n0.property("age"), Some(&PropertyValue::Int(30)));
    assert_eq!(
        restored_n0.property("bio"),
        Some(&PropertyValue::from("original"))
    );

    let restored_n1 = match store.get_node(n1) {
        Some(n) => n,
        None => panic!("n1 should exist after rollback"),
    };
    assert_eq!(restored_n1.labels, vec!["User".to_owned()]);
    assert_eq!(restored_n1.property("age"), Some(&PropertyValue::Int(40)));
    assert_eq!(restored_n1.property("extra"), None);

    assert!(store.get_node(n2).is_some());
    assert_eq!(
        store.get_edge(e0).and_then(|e| e.property("since")),
        Some(&PropertyValue::Int(2020))
    );
    assert_eq!(
        store.get_edge(e1).and_then(|e| e.property("loop")),
        Some(&PropertyValue::Bool(true))
    );
    assert_eq!(store.degree(n0, Direction::Outgoing), 2);
    assert_eq!(store.degree(n0, Direction::Incoming), 1);
    assert_eq!(store.degree(n0, Direction::Both), 2); // self-loop counted once!
    assert_eq!(store.degree(n1, Direction::Incoming), 1);

    // Indexes & constraints restored cleanly!
    assert!(store.has_property_index("User", "bio"));
    assert!(!store.has_property_index("Temp", "tag"));
    assert!(store.has_range_index("User", "age"));
    assert!(!store.has_range_index("User", "extra"));
    assert!(store.has_unique_constraint("User", "email"));
    assert!(!store.has_unique_constraint("Temp", "tag"));

    assert_eq!(
        collect_by_property(&store, "User", "bio", &PropertyValue::from("original")),
        BTreeSet::from([n0])
    );
    assert_eq!(
        collect_by_range(
            &store,
            "User",
            "age",
            Bound::Included(&PropertyValue::Int(25)),
            Bound::Included(&PropertyValue::Int(45)),
        ),
        BTreeSet::from([n0, n1])
    );
    // Restored uniqueness constraint still rejects duplicate emails!
    assert!(matches!(
        store.create_node(
            vec!["User".to_owned()],
            props(&[("email", PropertyValue::from("alice@example.com"))]),
        ),
        Err(GraphError::ConstraintViolation { .. })
    ));

    // Monotonic IDs reverted cleanly to pre-tx high-water marks (3 and 2) AND WAL replay matches!
    let post_n = ok(store.create_node(
        vec!["User".to_owned()],
        props(&[
            ("email", PropertyValue::from("fresh@example.com")),
            ("age", PropertyValue::Int(28)),
        ]),
    ));
    assert_eq!(post_n, NodeId::new(3));
    let post_e = ok(store.create_edge(post_n, n0, "KNOWS".to_owned(), PropertyMap::new()));
    assert_eq!(post_e, EdgeId::new(2));
    drop(store);

    let reopened = ok(InMemoryGraphStore::open(cfg));
    assert_eq!(reopened.node_count(), 4);
    assert_eq!(reopened.edge_count(), 3);
    assert!(reopened.get_node(post_n).is_some());
    assert!(reopened.get_edge(post_e).is_some());
    assert!(reopened.has_property_index("User", "bio"));
    assert!(reopened.has_range_index("User", "age"));
    assert!(reopened.has_unique_constraint("User", "email"));
}

#[test]
fn tx_commit_persists_atomically_in_fsync_and_buffered_modes() {
    for mode in [SyncMode::Fsync, SyncMode::Buffered] {
        let dir = ok(TempDir::new());
        let wal_path = dir.path().join(format!("tx_commit_{mode:?}.wal"));
        let cfg = StorageConfig::persistent(&wal_path, mode);

        let mut store = ok(InMemoryGraphStore::open(cfg.clone()));
        let base_wal_size = ok(std::fs::metadata(&wal_path)).len();

        ok(store.begin_transaction());
        let n0 = ok(store.create_node(
            vec!["Item".to_owned()],
            props(&[
                ("sku", PropertyValue::from("SKU-1")),
                ("price", PropertyValue::Int(100)),
            ]),
        ));
        let n1 = ok(store.create_node(
            vec!["Item".to_owned()],
            props(&[
                ("sku", PropertyValue::from("SKU-2")),
                ("price", PropertyValue::Int(200)),
            ]),
        ));
        let e0 = ok(store.create_edge(
            n0,
            n1,
            "RELATED".to_owned(),
            props(&[("w", PropertyValue::Float(0.75))]),
        ));
        ok(store.set_node_property(n0, "price".to_owned(), PropertyValue::Int(125)));
        ok(GraphStore::create_property_index(&mut store, "Item", "sku"));
        ok(GraphStore::create_range_index(&mut store, "Item", "price"));
        ok(GraphStore::create_unique_constraint(
            &mut store, "Item", "sku",
        ));

        // Still zero bytes written before COMMIT!
        assert_eq!(ok(std::fs::metadata(&wal_path)).len(), base_wal_size);

        ok(store.commit_transaction());
        assert!(!store.in_transaction());
        if mode == SyncMode::Buffered {
            ok(store.flush());
        }
        assert!(ok(std::fs::metadata(&wal_path)).len() > base_wal_size);
        drop(store);

        let reopened = ok(InMemoryGraphStore::open(cfg));
        assert_eq!(reopened.node_count(), 2);
        assert_eq!(reopened.edge_count(), 1);
        assert_eq!(
            reopened.get_node(n0).and_then(|n| n.property("price")),
            Some(&PropertyValue::Int(125))
        );
        assert_eq!(
            reopened.get_edge(e0).and_then(|e| e.property("w")),
            Some(&PropertyValue::Float(0.75))
        );
        assert!(reopened.has_property_index("Item", "sku"));
        assert!(reopened.has_range_index("Item", "price"));
        assert!(reopened.has_unique_constraint("Item", "sku"));
        assert_eq!(
            collect_by_range(
                &reopened,
                "Item",
                "price",
                Bound::Included(&PropertyValue::Int(120)),
                Bound::Included(&PropertyValue::Int(250)),
            ),
            BTreeSet::from([n0, n1])
        );
    }
}

#[test]
fn tx_lifecycle_errors_and_compact_wal_guard() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("tx_errors.wal");
    let mut store = ok(InMemoryGraphStore::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));

    // COMMIT / ROLLBACK without active transaction -> TransactionError.
    assert!(matches!(
        store.commit_transaction(),
        Err(GraphError::TransactionError(_))
    ));
    assert!(matches!(
        store.rollback_transaction(),
        Err(GraphError::TransactionError(_))
    ));

    // Nested BEGIN -> TransactionError while preserving active transaction.
    ok(store.begin_transaction());
    assert!(matches!(
        store.begin_transaction(),
        Err(GraphError::TransactionError(_))
    ));
    assert!(store.in_transaction());

    // compact_wal() while in_transaction() -> TransactionError (persistent AND in-memory).
    assert!(matches!(
        store.compact_wal(),
        Err(GraphError::TransactionError(_))
    ));

    let mut mem = InMemoryGraphStore::new_in_memory();
    ok(mem.begin_transaction());
    assert!(matches!(
        mem.compact_wal(),
        Err(GraphError::TransactionError(_))
    ));
    ok(mem.rollback_transaction());

    // After commit/rollback, compact_wal() works normally again.
    ok(store.rollback_transaction());
    assert!(!store.in_transaction());
    let _ = ok(store.compact_wal());
}

#[test]
fn named_indexes_persist_across_reopen_compaction_and_tx_rollback() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("named_indexes.wal");
    {
        let mut store = ok(InMemoryGraphStore::open(StorageConfig::persistent(
            &wal_path,
            SyncMode::Fsync,
        )));

        ok(store.create_named_property_index("idx_sw_mrid", "Switch", "mRID"));
        ok(store.create_named_range_index("idx_ev_ts", "Event", "ts"));
        assert!(store.has_named_index("idx_sw_mrid"));
        assert!(store.has_named_index("idx_ev_ts"));
        assert!(store.has_property_index("Switch", "mRID"));
        assert!(store.has_range_index("Event", "ts"));

        // Transaction rollback undoes named index create & drop cleanly.
        ok(store.begin_transaction());
        ok(store.create_named_property_index("idx_tmp", "Tmp", "k"));
        assert!(store.has_named_index("idx_tmp"));
        assert!(ok(store.drop_index_by_name("idx_sw_mrid")));
        assert!(!store.has_named_index("idx_sw_mrid"));
        ok(store.rollback_transaction());

        assert!(!store.has_named_index("idx_tmp"));
        assert!(store.has_named_index("idx_sw_mrid"));

        // Drop one named index persistently, compact WAL.
        assert!(ok(store.drop_index_by_name("idx_ev_ts")));
        assert!(!ok(store.drop_index_by_name("idx_missing")));
        let _ = ok(store.compact_wal());
    }

    // Reopen and verify surviving named index & dropped index state.
    let reopened = ok(InMemoryGraphStore::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));
    assert!(reopened.has_named_index("idx_sw_mrid"));
    assert!(reopened.has_property_index("Switch", "mRID"));
    assert!(!reopened.has_named_index("idx_ev_ts"));
    assert!(!reopened.has_range_index("Event", "ts"));
    assert_eq!(
        reopened.list_named_indexes(),
        vec![(
            "idx_sw_mrid".to_owned(),
            "EXACT".to_owned(),
            "Switch".to_owned(),
            "mRID".to_owned(),
        )]
    );
}
