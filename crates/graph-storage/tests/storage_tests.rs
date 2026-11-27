use graph_core::{
    Direction, EdgeId, GraphError, GraphStore, NodeId, PropertyMap, PropertyValue,
};
use graph_storage::wal::{encode_record, WalRecord, WAL_HEADER_LEN, WAL_MAGIC, WAL_VERSION};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::ControlFlow;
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
    ok(store.set_edge_properties(
        e0,
        vec![("tag".to_owned(), PropertyValue::Null)],
    ));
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
    assert_eq!(
        both_edge_ids,
        BTreeSet::from([e_ab, e_ca, e_aa, e_ab2])
    );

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
    assert!(store.neighbors(a, Direction::Both, Some("NO_SUCH_TYPE")).is_empty());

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
    assert!(collect_by_property(&store, "Person", "name", &PropertyValue::from("Alice")).is_empty());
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
    assert!(collect_by_property(&store, "Metric", "val", &PropertyValue::Float(f64::NAN)).is_empty());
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
    let n_unlabeled = ok(store.create_node(
        Vec::new(),
        props(&[("val", PropertyValue::Int(99))]),
    ));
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
        assert_eq!(sample_node.property("uid"), Some(&PropertyValue::Int(9_998)));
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
        let mut f = ok(OpenOptions::new()
            .read(true)
            .write(true)
            .open(&mid_corrupt));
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
            ok(GraphStore::create_property_index(&mut store, "Person", "email"));
            ok(GraphStore::create_property_index(&mut store, "Person", "age"));
            ok(store.flush());
            let len_after_create = ok(std::fs::metadata(&wal_path)).len();
            ok(GraphStore::create_property_index(&mut store, "Person", "email"));
            ok(store.flush());
            assert_eq!(ok(std::fs::metadata(&wal_path)).len(), len_after_create);

            // Inherent method also persists to WAL.
            store.create_property_index("Person", "city");

            // Drop one index via GraphStore trait; dropping absent index must write 0 bytes.
            assert!(ok(GraphStore::drop_property_index(
                &mut store,
                "Person",
                "city"
            )));
            ok(store.flush());
            let len_after_drop = ok(std::fs::metadata(&wal_path)).len();
            assert!(!ok(GraphStore::drop_property_index(
                &mut store,
                "Person",
                "city"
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
        ok(GraphStore::create_property_index(&mut store, "Person", "uid"));
        ok(GraphStore::create_property_index(&mut store, "Person", "group"));
        ok(GraphStore::create_property_index(&mut store, "Account", "uid"));
        assert!(ok(GraphStore::drop_property_index(
            &mut store,
            "Account",
            "uid"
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
        assert!(
            collect_by_property(&reopened, "Person", "uid", &PropertyValue::Int(0)).is_empty()
        );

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
    ok(GraphStore::create_property_index(&mut store, "Person", "name"));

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
        ok(GraphStore::create_property_index(&mut store, "User", "name"));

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
        ok(GraphStore::create_property_index(&mut store, "User", "role"));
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
