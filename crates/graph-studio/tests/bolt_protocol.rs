//! End-to-end Neo4j Bolt v4.4 & v5.x binary TCP integration tests for `graph-studio`.

use graph_engine::{ArgRef, EvalValue, FnFunction, FunctionContext, QueryEngine};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use graph_studio::bolt::packstream::{decode_pack_value, PackValue};
use graph_studio::bolt::{read_bolt_message, write_bolt_message};
use graph_studio::{BoltAuth, RunningStudioServer, StudioApp, StudioServer};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io::{BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use tempfile::tempdir;

fn ok<T, E: Debug>(res: std::result::Result<T, E>) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("unexpected Bolt test error: {err:?}"),
    }
}

fn baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/baseline.json")
}

struct BoltTestClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    scratch: Vec<u8>,
}

impl BoltTestClient {
    fn connect(addr: std::net::SocketAddr, proposals: [u8; 16]) -> (Self, [u8; 4]) {
        let stream = ok(TcpStream::connect(addr));
        let write_stream = ok(stream.try_clone());
        let mut reader = BufReader::new(stream);
        let mut writer = BufWriter::new(write_stream);

        let mut hs = [0_u8; 20];
        hs[..4].copy_from_slice(&[0x60, 0x60, 0xB0, 0x17]);
        hs[4..].copy_from_slice(&proposals);
        ok(writer.write_all(&hs));
        ok(writer.flush());

        let mut negotiated = [0_u8; 4];
        ok(reader.read_exact(&mut negotiated));

        (
            Self {
                reader,
                writer,
                scratch: Vec::with_capacity(512),
            },
            negotiated,
        )
    }

    fn send(&mut self, tag: u8, fields: Vec<PackValue>) {
        ok(write_bolt_message(
            &mut self.writer,
            tag,
            fields,
            &mut self.scratch,
        ));
        ok(self.writer.flush());
    }

    fn send_noflush(&mut self, tag: u8, fields: Vec<PackValue>) {
        ok(write_bolt_message(
            &mut self.writer,
            tag,
            fields,
            &mut self.scratch,
        ));
    }

    fn flush(&mut self) {
        ok(self.writer.flush());
    }

    fn recv(&mut self) -> (u8, Vec<PackValue>) {
        let Some(bytes) = ok(read_bolt_message(&mut self.reader)) else {
            panic!("unexpected EOF reading Bolt reply");
        };
        let PackValue::Struct { tag, fields } = ok(decode_pack_value(&bytes)) else {
            panic!("expected PackStream Struct");
        };
        (tag, fields)
    }

    fn expect_success(&mut self) -> BTreeMap<String, PackValue> {
        let (tag, fields) = self.recv();
        assert_eq!(
            tag, 0x70,
            "expected SUCCESS (0x70), got 0x{tag:02X}: {fields:?}"
        );
        fields
            .into_iter()
            .next()
            .and_then(|v| match v {
                PackValue::Map(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn pull(&mut self, n: i64) -> (Vec<Vec<PackValue>>, BTreeMap<String, PackValue>) {
        let mut meta = BTreeMap::new();
        meta.insert("n".to_owned(), PackValue::Int(n));
        self.send(0x3F, vec![PackValue::Map(meta)]);
        let mut records = Vec::new();
        loop {
            let (tag, mut fields) = self.recv();
            if tag == 0x71 {
                let PackValue::List(row) = fields.remove(0) else {
                    panic!("RECORD missing row list");
                };
                records.push(row);
            } else if tag == 0x70 {
                let PackValue::Map(summary) = fields.remove(0) else {
                    panic!("SUCCESS missing metadata map");
                };
                return (records, summary);
            } else {
                panic!("unexpected message tag 0x{tag:02X} in PULL loop: {fields:?}");
            }
        }
    }

    fn run_and_pull(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, PackValue>,
    ) -> (
        Vec<String>,
        Vec<Vec<PackValue>>,
        BTreeMap<String, PackValue>,
    ) {
        self.send(
            0x10,
            vec![
                PackValue::String(cypher.to_owned()),
                PackValue::Map(params),
                PackValue::Map(BTreeMap::new()),
            ],
        );
        let run_meta = self.expect_success();
        let cols = match run_meta.get("fields") {
            Some(PackValue::List(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        let (rows, summary) = self.pull(-1);
        (cols, rows, summary)
    }
}

fn spawn_bolt_server(app: StudioApp, auth: BoltAuth) -> RunningStudioServer {
    let server = ok(StudioServer::bind_with_bolt(
        "127.0.0.1:0",
        "127.0.0.1:0",
        auth,
        app,
    ));
    ok(server.spawn_in_background())
}

#[test]
fn bolt_v5_handshake_logon_route_params_plugins_apoc_and_http_coexist() {
    let mut engine = QueryEngine::new();
    ok(engine.register_function(FnFunction::new(
        "elc.bolt.tag",
        |_ctx: &mut FunctionContext<'_>, args: &[ArgRef<'_>]| {
            let s = args.first().and_then(ArgRef::as_str).unwrap_or("");
            Ok(EvalValue::from(format!("BOLT-{s}")))
        },
    )));
    let app = StudioApp::with_engine(InMemoryGraphStore::new_in_memory(), engine, baseline_path());
    let server = spawn_bolt_server(app, BoltAuth::None);
    let bolt_addr = server.bolt_addr().unwrap_or_else(|| panic!("no bolt addr"));
    let http_url = server.base_url();

    // Handshake with Bolt 5.4..5.0 range in slot 0, Bolt 4.4 in slot 1.
    let (mut cli, neg) =
        BoltTestClient::connect(bolt_addr, [0, 4, 4, 5, 0, 0, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(neg, [0, 0, 4, 5]);

    // HELLO + LOGON + TELEMETRY + ROUTE
    let mut hello = BTreeMap::new();
    hello.insert(
        "user_agent".to_owned(),
        PackValue::String("neo4j-test/5.26".to_owned()),
    );
    cli.send(0x01, vec![PackValue::Map(hello)]);
    let h_meta = cli.expect_success();
    assert_eq!(
        h_meta.get("server"),
        Some(&PackValue::String("Neo4j/5.26.0".to_owned()))
    );

    cli.send(0x6A, vec![PackValue::Map(BTreeMap::new())]);
    cli.expect_success();

    let mut tel = BTreeMap::new();
    tel.insert("api".to_owned(), PackValue::Int(0));
    cli.send(0x54, vec![PackValue::Map(tel)]);
    cli.expect_success();

    let mut route_ctx = BTreeMap::new();
    route_ctx.insert(
        "address".to_owned(),
        PackValue::String(bolt_addr.to_string()),
    );
    cli.send(
        0x66,
        vec![
            PackValue::Map(route_ctx),
            PackValue::List(Vec::new()),
            PackValue::Map(BTreeMap::new()),
        ],
    );
    let route_meta = cli.expect_success();
    assert!(route_meta.contains_key("rt"));

    // Driver metadata query: CALL dbms.components()
    let (cols, comp_rows, _) = cli.run_and_pull(
        "CALL dbms.components() YIELD name, versions, edition RETURN name, versions, edition",
        BTreeMap::new(),
    );
    assert_eq!(cols, vec!["name", "versions", "edition"]);
    assert_eq!(
        comp_rows[0][0],
        PackValue::String("Neo4j Kernel".to_owned())
    );

    // List<Map> params + custom plugin + Node/Edge/Path Bolt 5 structs
    let mut item = BTreeMap::new();
    item.insert("mRID".to_owned(), PackValue::String("sw-9".to_owned()));
    let mut params = BTreeMap::new();
    params.insert(
        "items".to_owned(),
        PackValue::List(vec![PackValue::Map(item)]),
    );
    let (_, created, create_summary) = cli.run_and_pull(
        "UNWIND $items AS x \
         CREATE (a:Switch {mRID: x.mRID})-[r:FEEDS]->(b:Breaker {tag: elc.bolt.tag(x.mRID)}) \
         RETURN a, r",
        params,
    );
    assert_eq!(created.len(), 1);
    assert!(matches!(
        &created[0][0],
        PackValue::Struct { tag: b'N', fields } if fields.len() == 4
    ));
    assert!(matches!(
        &created[0][1],
        PackValue::Struct { tag: b'R', fields } if fields.len() == 8
    ));
    assert!(create_summary.contains_key("stats"));

    // Path encoding ('P') + APOC addLabels
    let (_, paths, _) = cli.run_and_pull(
        "MATCH p = (a:Switch)-[:FEEDS]->(b:Breaker) \
         CALL apoc.create.addLabels(a, ['Energized']) YIELD node \
         RETURN p, labels(node)",
        BTreeMap::new(),
    );
    assert_eq!(paths.len(), 1);
    assert!(matches!(
        &paths[0][0],
        PackValue::Struct { tag: b'P', fields } if fields.len() == 3
    ));

    // HTTP /api/overview sees exact same live nodes created over Bolt!
    let ov_resp = ok(ureq::get(&format!("{http_url}/api/overview")).call());
    let ov_json: serde_json::Value = ok(ov_resp.into_json());
    assert_eq!(ov_json["node_count"], 2);
    assert_eq!(ov_json["edge_count"], 1);

    // LOGOFF resets session back to Authentication; re-LOGON restores Ready; GOODBYE closes cleanly.
    cli.send(0x6B, Vec::new());
    cli.expect_success();
    cli.send(0x6A, vec![PackValue::Map(BTreeMap::new())]);
    cli.expect_success();
    cli.send(0x02, Vec::new());

    server.shutdown();
}

#[test]
fn bolt_v44_auth_streaming_pull_discard_and_pipelined_reset() {
    let app = StudioApp::new(InMemoryGraphStore::new_in_memory(), baseline_path());
    let auth = ok(BoltAuth::parse("neo4j/secretpw"));
    let server = spawn_bolt_server(app, auth);
    let bolt_addr = server.bolt_addr().unwrap_or_else(|| panic!("no bolt addr"));

    // 1. Wrong credentials in v4.4 HELLO rejected with Unauthorized
    let (mut bad_cli, neg) =
        BoltTestClient::connect(bolt_addr, [0, 0, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(neg, [0, 0, 4, 4]);
    let mut bad_hello = BTreeMap::new();
    bad_hello.insert("scheme".to_owned(), PackValue::String("basic".to_owned()));
    bad_hello.insert(
        "principal".to_owned(),
        PackValue::String("neo4j".to_owned()),
    );
    bad_hello.insert(
        "credentials".to_owned(),
        PackValue::String("wrong".to_owned()),
    );
    bad_cli.send(0x01, vec![PackValue::Map(bad_hello)]);
    let (tag, fields) = bad_cli.recv();
    assert_eq!(tag, 0x7F);
    let PackValue::Map(err_map) = &fields[0] else {
        panic!("expected FAILURE map");
    };
    assert_eq!(
        err_map.get("code"),
        Some(&PackValue::String(
            "Neo.ClientError.Security.Unauthorized".to_owned()
        ))
    );

    // 2. Valid credentials in v4.4 HELLO
    let (mut cli, _) =
        BoltTestClient::connect(bolt_addr, [0, 0, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut ok_hello = BTreeMap::new();
    ok_hello.insert("scheme".to_owned(), PackValue::String("basic".to_owned()));
    ok_hello.insert(
        "principal".to_owned(),
        PackValue::String("neo4j".to_owned()),
    );
    ok_hello.insert(
        "credentials".to_owned(),
        PackValue::String("secretpw".to_owned()),
    );
    cli.send(0x01, vec![PackValue::Map(ok_hello)]);
    cli.expect_success();

    // Bolt 4 Node has 3 fields (no element_id).
    let (_, node_rows, _) = cli.run_and_pull("CREATE (n:V4 {k: 1}) RETURN n", BTreeMap::new());
    assert!(matches!(
        &node_rows[0][0],
        PackValue::Struct { tag: b'N', fields } if fields.len() == 3
    ));

    // Streaming PULL { n: 2 } -> has_more: true -> PULL { n: -1 } -> has_more: false
    cli.send(
        0x10,
        vec![
            PackValue::String("UNWIND [10, 20, 30, 40, 50] AS v RETURN v".to_owned()),
            PackValue::Map(BTreeMap::new()),
            PackValue::Map(BTreeMap::new()),
        ],
    );
    cli.expect_success();
    let (p1, s1) = cli.pull(2);
    assert_eq!(p1, vec![vec![PackValue::Int(10)], vec![PackValue::Int(20)]]);
    assert_eq!(s1.get("has_more"), Some(&PackValue::Bool(true)));
    let (p2, s2) = cli.pull(-1);
    assert_eq!(
        p2,
        vec![
            vec![PackValue::Int(30)],
            vec![PackValue::Int(40)],
            vec![PackValue::Int(50)],
        ]
    );
    assert_eq!(s2.get("has_more"), Some(&PackValue::Bool(false)));

    // DISCARD { n: 2 } drops first 2 rows, remaining row pulled cleanly
    cli.send(
        0x10,
        vec![
            PackValue::String("UNWIND [1, 2, 3] AS v RETURN v".to_owned()),
            PackValue::Map(BTreeMap::new()),
            PackValue::Map(BTreeMap::new()),
        ],
    );
    cli.expect_success();
    let mut disc_meta = BTreeMap::new();
    disc_meta.insert("n".to_owned(), PackValue::Int(2));
    cli.send(0x2F, vec![PackValue::Map(disc_meta)]);
    let disc_sum = cli.expect_success();
    assert_eq!(disc_sum.get("has_more"), Some(&PackValue::Bool(true)));
    let (rem, _) = cli.pull(-1);
    assert_eq!(rem, vec![vec![PackValue::Int(3)]]);

    // Pipelined invalid RUN + PULL -> FAILURE + IGNORED -> RESET -> SUCCESS
    cli.send_noflush(
        0x10,
        vec![
            PackValue::String("INVALID CYPHER SYNTAX".to_owned()),
            PackValue::Map(BTreeMap::new()),
            PackValue::Map(BTreeMap::new()),
        ],
    );
    let mut pull_all = BTreeMap::new();
    pull_all.insert("n".to_owned(), PackValue::Int(-1));
    cli.send_noflush(0x3F, vec![PackValue::Map(pull_all)]);
    cli.flush();

    let (t_err, _) = cli.recv();
    assert_eq!(t_err, 0x7F);
    let (t_ign, _) = cli.recv();
    assert_eq!(t_ign, 0x7E);

    cli.send(0x0F, Vec::new());
    cli.expect_success();
    let (_, after_reset, _) = cli.run_and_pull("RETURN 42 AS ans", BTreeMap::new());
    assert_eq!(after_reset, vec![vec![PackValue::Int(42)]]);

    server.shutdown();
}

#[test]
fn bolt_explicit_tx_commit_rollback_isolation_and_drop_cleanup() {
    let dir = ok(tempdir());
    let wal_path = dir.path().join("bolt_tx.wal");
    let app = ok(StudioApp::open(
        StorageConfig::persistent(&wal_path, SyncMode::Fsync),
        baseline_path(),
        false,
    ));
    let server = spawn_bolt_server(app, BoltAuth::None);
    let bolt_addr = server.bolt_addr().unwrap_or_else(|| panic!("no bolt addr"));

    let connect_ready = move || {
        let (mut c, _) =
            BoltTestClient::connect(bolt_addr, [0, 4, 4, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        c.send(0x01, vec![PackValue::Map(BTreeMap::new())]);
        c.expect_success();
        c.send(0x6A, vec![PackValue::Map(BTreeMap::new())]);
        c.expect_success();
        c
    };

    let mut c1 = connect_ready();

    // BEGIN -> CREATE -> ROLLBACK
    c1.send(0x11, vec![PackValue::Map(BTreeMap::new())]);
    c1.expect_success();
    c1.run_and_pull("CREATE (:TxItem {k: 1})", BTreeMap::new());
    c1.send(0x13, Vec::new());
    c1.expect_success();
    let (_, rows_after_rb, _) =
        c1.run_and_pull("MATCH (n:TxItem) RETURN count(n)", BTreeMap::new());
    assert_eq!(rows_after_rb, vec![vec![PackValue::Int(0)]]);

    // BEGIN -> CREATE -> COMMIT (returns bookmark)
    c1.send(0x11, vec![PackValue::Map(BTreeMap::new())]);
    c1.expect_success();
    c1.run_and_pull("CREATE (:TxItem {k: 2})", BTreeMap::new());
    c1.send(0x12, Vec::new());
    let commit_meta = c1.expect_success();
    assert!(commit_meta.contains_key("bookmark"));

    // Start explicit tx on c1 and mutate, while c2 concurrently queries (deferred until c1 drops!).
    c1.send(0x11, vec![PackValue::Map(BTreeMap::new())]);
    c1.expect_success();
    c1.run_and_pull("CREATE (:LeakNode {k: 99})", BTreeMap::new());

    let c2_handle = thread::spawn(move || {
        let mut c2 = connect_ready();
        let (_, r1, _) = c2.run_and_pull("MATCH (n:TxItem) RETURN count(n)", BTreeMap::new());
        let (_, r2, _) = c2.run_and_pull("MATCH (n:LeakNode) RETURN count(n)", BTreeMap::new());
        (r1, r2)
    });

    // Drop c1 abruptly mid-transaction -> auto-rollback + unblocks c2!
    thread::sleep(std::time::Duration::from_millis(30));
    drop(c1);

    let (r1, r2) = ok(c2_handle.join());
    assert_eq!(r1, vec![vec![PackValue::Int(1)]]);
    assert_eq!(r2, vec![vec![PackValue::Int(0)]]);

    server.shutdown();
}
