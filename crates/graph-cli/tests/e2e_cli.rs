//! Comprehensive end-to-end integration tests for `graph-cli` (both reusable `ReplSession` API
//! and the compiled `graph-cli` binary over `--exec`, `--explain`, `--db`, `--fsync`, and piped REPL).

use graph_cli::{run_cli_with_io, CliArgs, CommandOutcome, FsyncArg, ReplSession};
use graph_core::{GraphError, GraphStore, PropertyValue};
use graph_engine::EvalValue;
use graph_storage::{StorageConfig, SyncMode};
use std::fmt;
use std::io::{Cursor, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

fn ok<T, E: fmt::Display>(res: std::result::Result<T, E>) -> T {
    match res {
        Ok(val) => val,
        Err(err) => panic!("unexpected error: {err}"),
    }
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_graph-cli")
}

fn run_bin(args: &[&str]) -> Output {
    ok(Command::new(bin_path()).args(args).output())
}

fn run_bin_piped(args: &[&str], stdin_input: &str) -> Output {
    let mut child = ok(Command::new(bin_path())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn());

    if let Some(mut stdin) = child.stdin.take() {
        ok(stdin.write_all(stdin_input.as_bytes()));
    }

    ok(child.wait_with_output())
}

fn stdout_str(output: &Output) -> String {
    ok(String::from_utf8(output.stdout.clone()))
}

fn stderr_str(output: &Output) -> String {
    ok(String::from_utf8(output.stderr.clone()))
}

fn path_str(path: &Path) -> &str {
    match path.to_str() {
        Some(s) => s,
        None => panic!("temporary WAL path is not valid UTF-8: {path:?}"),
    }
}

// ---------------------------------------------------------------------------
// 1. Full Cypher lifecycle via ReplSession API
// ---------------------------------------------------------------------------

#[test]
fn full_cypher_lifecycle_via_session() {
    let mut session = ReplSession::in_memory();

    // CREATE nodes and multi-hop chain: Alice -> Bob -> Carol -> Dave, plus Bob -> Eve
    let create_exec = ok(session.execute_cypher(
        "CREATE \
         (a:Person {name: 'Alice', age: 30, city: 'Istanbul', temp: 'remove_me'}), \
         (b:Person {name: 'Bob', age: 25, city: 'Ankara'}), \
         (c:Person {name: 'Carol', age: 35, city: 'Istanbul'}), \
         (d:Person {name: 'Dave', age: 40, city: 'Izmir'}), \
         (e:Person {name: 'Eve', age: 22, city: 'Ankara'}), \
         (a)-[:KNOWS {since: 2020}]->(b), \
         (b)-[:KNOWS {since: 2021}]->(c), \
         (c)-[:KNOWS {since: 2022}]->(d), \
         (b)-[:KNOWS {since: 2023}]->(e)",
    ));
    assert_eq!(create_exec.result.stats.nodes_created, 5);
    assert_eq!(create_exec.result.stats.edges_created, 4);
    assert_eq!(session.store().node_count(), 5);
    assert_eq!(session.store().edge_count(), 4);

    // MATCH + WHERE + ORDER BY + SKIP + LIMIT
    let paged = ok(session.execute_cypher(
        "MATCH (p:Person) WHERE p.age >= 25 RETURN p.name AS name, p.age AS age ORDER BY p.age DESC SKIP 1 LIMIT 2",
    ));
    assert_eq!(paged.result.columns, vec!["name", "age"]);
    assert_eq!(
        paged.result.rows,
        vec![
            vec![EvalValue::from("Carol"), EvalValue::from(35_i64)],
            vec![EvalValue::from("Alice"), EvalValue::from(30_i64)],
        ]
    );

    // DISTINCT + ORDER BY
    let cities = ok(session
        .execute_cypher("MATCH (p:Person) RETURN DISTINCT p.city AS city ORDER BY p.city ASC"));
    assert_eq!(
        cities.result.rows,
        vec![
            vec![EvalValue::from("Ankara")],
            vec![EvalValue::from("Istanbul")],
            vec![EvalValue::from("Izmir")],
        ]
    );

    // COUNT(*)
    let total = ok(session.execute_cypher("MATCH (p:Person) RETURN COUNT(*) AS cnt"));
    assert_eq!(total.result.rows, vec![vec![EvalValue::from(5_i64)]]);

    // Variable-length path *1..3 from Alice
    let reachable = ok(session.execute_cypher(
        "MATCH (a:Person {name: 'Alice'})-[:KNOWS*1..3]->(target:Person) \
         RETURN DISTINCT target.name AS name ORDER BY target.name ASC",
    ));
    assert_eq!(
        reachable.result.rows,
        vec![
            vec![EvalValue::from("Bob")],
            vec![EvalValue::from("Carol")],
            vec![EvalValue::from("Dave")],
            vec![EvalValue::from("Eve")],
        ]
    );

    // SET: update property, remove property with null, and add :Label
    let set_exec = ok(session.execute_cypher(
        "MATCH (a:Person {name: 'Alice'}) SET a.age = 31, a.temp = null, a:Verified",
    ));
    assert_eq!(set_exec.result.stats.properties_set, 2);
    assert_eq!(set_exec.result.stats.labels_added, 1);

    let verified = ok(session
        .execute_cypher("MATCH (a:Verified) RETURN a.name, a.age, a.temp IS NULL AS removed"));
    assert_eq!(
        verified.result.rows,
        vec![vec![
            EvalValue::from("Alice"),
            EvalValue::from(31_i64),
            EvalValue::from(true),
        ]]
    );

    // DELETE on node with incident edges must fail with NodeHasIncidentEdges
    let del_err = session.execute_cypher("MATCH (b:Person {name: 'Bob'}) DELETE b");
    assert!(
        matches!(del_err, Err(GraphError::NodeHasIncidentEdges(_))),
        "expected NodeHasIncidentEdges, got {del_err:?}"
    );
    assert_eq!(session.store().node_count(), 5);
    assert_eq!(session.store().edge_count(), 4);

    // DETACH DELETE Bob removes Bob and all 3 incident edges (Alice->Bob, Bob->Carol, Bob->Eve)
    let detach_exec = ok(session.execute_cypher("MATCH (b:Person {name: 'Bob'}) DETACH DELETE b"));
    assert_eq!(detach_exec.result.stats.nodes_deleted, 1);
    assert_eq!(detach_exec.result.stats.edges_deleted, 3);
    assert_eq!(session.store().node_count(), 4);
    assert_eq!(session.store().edge_count(), 1);

    // Now Alice has zero incident edges so plain DELETE succeeds
    let plain_del = ok(session.execute_cypher("MATCH (a:Person {name: 'Alice'}) DELETE a"));
    assert_eq!(plain_del.result.stats.nodes_deleted, 1);
    assert_eq!(session.store().node_count(), 3);
}

// ---------------------------------------------------------------------------
// 2. Full Cypher lifecycle via compiled binary (`--exec` with multi-statement script)
// ---------------------------------------------------------------------------

#[test]
fn full_cypher_lifecycle_via_binary_exec() {
    let script = "\
        CREATE (a:Person {name: 'Alice', age: 30, tag: 'old'}), \
               (b:Person {name: 'Bob', age: 25}), \
               (c:Person {name: 'Carol', age: 35}), \
               (d:Person {name: 'Dave', age: 40}), \
               (a)-[:KNOWS]->(b), (b)-[:KNOWS]->(c), (c)-[:KNOWS]->(d); \
        MATCH (a:Person {name: 'Alice'}) SET a.age = 31, a.tag = null, a:Lead; \
        MATCH (a:Lead)-[:KNOWS*1..3]->(x:Person) RETURN DISTINCT x.name AS reachable ORDER BY x.name ASC SKIP 1 LIMIT 2; \
        MATCH (p:Person) RETURN COUNT(*) AS total; \
        MATCH (b:Person {name: 'Bob'}) DETACH DELETE b; \
        MATCH (p:Person) RETURN p.name AS remaining ORDER BY p.name ASC\
    ";

    let out = run_bin(&["--exec", script]);
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        stderr_str(&out)
    );
    let stdout = stdout_str(&out);

    assert!(stdout.contains("nodes_created=4"), "stdout:\n{stdout}");
    assert!(stdout.contains("edges_created=3"), "stdout:\n{stdout}");
    assert!(stdout.contains("properties_set=2"), "stdout:\n{stdout}");
    assert!(stdout.contains("labels_added=1"), "stdout:\n{stdout}");
    assert!(stdout.contains("| \"Carol\""), "stdout:\n{stdout}");
    assert!(stdout.contains("| \"Dave\""), "stdout:\n{stdout}");
    assert!(stdout.contains("| total |"), "stdout:\n{stdout}");
    assert!(stdout.contains("| 4     |"), "stdout:\n{stdout}");
    assert!(stdout.contains("nodes_deleted=1"), "stdout:\n{stdout}");
    assert!(stdout.contains("edges_deleted=2"), "stdout:\n{stdout}");
    assert!(stdout.contains("| remaining |"), "stdout:\n{stdout}");
    assert!(stdout.contains("| \"Alice\""), "stdout:\n{stdout}");
    assert!(stdout.contains("Time:"), "stdout:\n{stdout}");
}

// ---------------------------------------------------------------------------
// 3. Disk persistence & restart recovery (`--fsync on`) across fresh processes
// ---------------------------------------------------------------------------

#[test]
fn disk_persistence_and_restart_recovery_fsync_on() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("persistent_fsync.wal");
    let wal = path_str(&wal_path);

    // Process 1: CREATE, SET (update + null removal + :Label), and DETACH DELETE
    let setup_script = "\
        CREATE (a:Person {name: 'Alice', age: 30, obsolete: 'yes'}), \
               (b:Person {name: 'Bob', age: 25, role: 'eng'}), \
               (c:Person {name: 'Carol', age: 40}), \
               (a)-[:KNOWS {since: 2020}]->(b), \
               (b)-[:KNOWS {since: 2021}]->(c); \
        MATCH (a:Person {name: 'Alice'}) SET a.age = 32, a.obsolete = null, a:Admin; \
        MATCH (c:Person {name: 'Carol'}) DETACH DELETE c\
    ";

    let out1 = run_bin(&["--db", wal, "--fsync", "on", "--exec", setup_script]);
    assert!(
        out1.status.success(),
        "process 1 failed: {}",
        stderr_str(&out1)
    );

    // Process 2 (fresh OS process): reopen WAL and verify recovered graph via Cypher
    let verify_query = "\
        MATCH (a:Admin)-[r:KNOWS]->(b:Person) \
        RETURN a.name AS src, a.age AS age, a.obsolete IS NULL AS removed, r.since AS since, b.name AS dst; \
        MATCH (n) RETURN COUNT(*) AS node_cnt\
    ";
    let out2 = run_bin(&["--db", wal, "--fsync", "on", "--exec", verify_query]);
    assert!(
        out2.status.success(),
        "process 2 failed: {}",
        stderr_str(&out2)
    );
    let stdout2 = stdout_str(&out2);
    assert!(stdout2.contains("Alice"), "stdout:\n{stdout2}");
    assert!(stdout2.contains("32"), "stdout:\n{stdout2}");
    assert!(stdout2.contains("true"), "stdout:\n{stdout2}");
    assert!(stdout2.contains("2020"), "stdout:\n{stdout2}");
    assert!(stdout2.contains("Bob"), "stdout:\n{stdout2}");
    assert!(stdout2.contains("| 2        |"), "stdout:\n{stdout2}");

    // Also inspect recovered store directly via ReplSession::open for exact structural equality
    let recovered = ok(ReplSession::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));
    assert_eq!(recovered.store().node_count(), 2);
    assert_eq!(recovered.store().edge_count(), 1);
    assert_eq!(recovered.store().label_count("Person"), 2);
    assert_eq!(recovered.store().label_count("Admin"), 1);

    let alice_ids = recovered.store().nodes_by_label("Admin");
    assert_eq!(alice_ids.len(), 1);
    let alice = match recovered.store().get_node(alice_ids[0]) {
        Some(n) => n,
        None => panic!("expected Alice node after WAL recovery"),
    };
    assert_eq!(alice.property("name"), Some(&PropertyValue::from("Alice")));
    assert_eq!(alice.property("age"), Some(&PropertyValue::Int(32)));
    assert_eq!(alice.property("obsolete"), None);
}

// ---------------------------------------------------------------------------
// 4. Buffered mode persistence (`--fsync off`) with clean exit/flush + reopen
// ---------------------------------------------------------------------------

#[test]
fn buffered_mode_persistence_exec_and_repl_flush_reopen() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("buffered.wal");
    let wal = path_str(&wal_path);

    // Step 1: `--fsync off --exec` creates initial nodes & edge; clean exit flushes WAL.
    let out1 = run_bin(&[
        "--db",
        wal,
        "--fsync",
        "off",
        "-e",
        "CREATE (a:Item {sku: 'A1', price: 10})-[:RELATED]->(b:Item {sku: 'B2', price: 20})",
    ]);
    assert!(
        out1.status.success(),
        "buffered exec failed: {}",
        stderr_str(&out1)
    );

    // Step 2: Piped REPL in `--fsync off` mode mutates data, calls `:flush`, and exits with `:exit`.
    let repl_script = "\
        CREATE (c:Item {sku: 'C3', price: 30})\n\
        MATCH (a:Item {sku: 'A1'}) SET a.price = 15\n\
        :flush\n\
        :stats\n\
        :exit\n\
    ";
    let out2 = run_bin_piped(&["--db", wal, "--fsync", "off"], repl_script);
    assert!(
        out2.status.success(),
        "buffered piped REPL failed: {}",
        stderr_str(&out2)
    );
    let stdout2 = stdout_str(&out2);
    assert!(stdout2.contains("WAL flushed to"), "stdout:\n{stdout2}");
    assert!(stdout2.contains("Nodes:       3"), "stdout:\n{stdout2}");
    assert!(stdout2.contains("Edges:       1"), "stdout:\n{stdout2}");
    assert!(
        stdout2.contains("Sync mode:   off (Buffered)"),
        "stdout:\n{stdout2}"
    );

    // Step 3: Reopen in a fresh process and verify all buffered mutations survived.
    let out3 = run_bin(&[
        "--db",
        wal,
        "--fsync",
        "off",
        "--exec",
        "MATCH (i:Item) RETURN i.sku AS sku, i.price AS price ORDER BY i.sku ASC",
    ]);
    assert!(
        out3.status.success(),
        "buffered reopen failed: {}",
        stderr_str(&out3)
    );
    let stdout3 = stdout_str(&out3);
    assert!(stdout3.contains("| \"A1\" | 15"), "stdout:\n{stdout3}");
    assert!(stdout3.contains("| \"B2\" | 20"), "stdout:\n{stdout3}");
    assert!(stdout3.contains("| \"C3\" | 30"), "stdout:\n{stdout3}");
}

// ---------------------------------------------------------------------------
// 5. Piped REPL meta-commands (`:index`, `:explain`, `:stats`, `:help`, multi-line)
// ---------------------------------------------------------------------------

#[test]
fn piped_repl_index_explain_property_index_seek_stats_and_multiline() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("repl_meta.wal");
    let wal = path_str(&wal_path);

    let repl_input = "\
        :help\n\
        CREATE (a:Person {name: 'Alice', age: 30}), (b:Person {name: 'Bob', age: 25}), (a)-[:KNOWS]->(b)\n\
        :explain MATCH (n:Person) WHERE n.name = 'Alice' RETURN n.name\n\
        :index Person name\n\
        :explain MATCH (n:Person) WHERE n.name = 'Alice' RETURN n.name\n\
        MATCH (n:Person)\n\
        WHERE n.name = 'Alice'\n\
        RETURN n.name AS found, n.age AS age;\n\
        :stats\n\
        :quit\n\
    ";

    let out = run_bin_piped(&["--db", wal, "--fsync", "on"], repl_input);
    assert!(
        out.status.success(),
        "piped REPL failed: {}",
        stderr_str(&out)
    );

    let stdout = stdout_str(&out);
    let stderr = stderr_str(&out);
    assert!(stderr.is_empty(), "expected empty stderr, got:\n{stderr}");

    // `:help` output
    assert!(stdout.contains(":explain <CYPHER>"), "stdout:\n{stdout}");
    assert!(
        stdout.contains(":index <Label> <property>"),
        "stdout:\n{stdout}"
    );

    // Before `:index`: LabelScan; after `:index`: PropertyIndexSeek
    assert!(stdout.contains("LabelScan"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("Created property index on :Person(name)"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("PropertyIndexSeek"), "stdout:\n{stdout}");

    // Ensure PropertyIndexSeek appears AFTER `:index` creation in output order
    let created_pos = stdout.find("Created property index on :Person(name)");
    let seek_pos = stdout.find("PropertyIndexSeek");
    assert!(
        created_pos.is_some() && seek_pos.is_some() && seek_pos > created_pos,
        "expected PropertyIndexSeek after index creation, stdout:\n{stdout}"
    );

    // Multi-line query executed properly
    assert!(stdout.contains("| found   | age |"), "stdout:\n{stdout}");
    assert!(stdout.contains("| \"Alice\" | 30  |"), "stdout:\n{stdout}");

    // `:stats` output shows live counts, WAL path, and sync mode
    assert!(stdout.contains("Nodes:       2"), "stdout:\n{stdout}");
    assert!(stdout.contains("Edges:       1"), "stdout:\n{stdout}");
    assert!(stdout.contains(wal), "stdout:\n{stdout}");
    assert!(
        stdout.contains("Sync mode:   on (Fsync)"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn cli_exec_explain_prints_plan_without_mutating() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("explain_only.wal");
    let wal = path_str(&wal_path);

    let out = run_bin(&[
        "--db",
        wal,
        "--exec",
        "CREATE (a:Person {name: 'Ghost'}); MATCH (n:Person) RETURN n.name",
        "--explain",
    ]);
    assert!(
        out.status.success(),
        "--explain failed: {}",
        stderr_str(&out)
    );
    let stdout = stdout_str(&out);
    assert!(stdout.contains("CreateOp"), "stdout:\n{stdout}");
    assert!(stdout.contains("LabelScan"), "stdout:\n{stdout}");
    assert!(stdout.contains("Project"), "stdout:\n{stdout}");

    // Confirm `--explain` did not execute the CREATE mutation
    let verify = ok(ReplSession::open(StorageConfig::persistent(
        &wal_path,
        SyncMode::Fsync,
    )));
    assert_eq!(verify.store().node_count(), 0);
    assert_eq!(verify.store().edge_count(), 0);
}

// ---------------------------------------------------------------------------
// 6. Graceful error handling (non-zero `--exec` exit; REPL stays alive)
// ---------------------------------------------------------------------------

#[test]
fn exec_returns_nonzero_on_syntax_and_execution_errors() {
    // Invalid Cypher syntax
    let syntax_out = run_bin(&["--exec", "SELECT * FROM nodes"]);
    assert!(
        !syntax_out.status.success(),
        "expected non-zero exit for invalid Cypher"
    );
    let syntax_err = stderr_str(&syntax_out);
    assert!(
        syntax_err.contains("Error:") && syntax_err.contains("parse error"),
        "stderr:\n{syntax_err}"
    );

    // Empty query
    let empty_out = run_bin(&["--exec", "   ; // comment only"]);
    assert!(
        !empty_out.status.success(),
        "expected non-zero exit for empty query"
    );

    // Runtime error: DELETE node that still has an incident edge
    let exec_err_out = run_bin(&[
        "--exec",
        "CREATE (a:N {id: 1})-[:E]->(b:N {id: 2}); MATCH (a:N {id: 1}) DELETE a",
    ]);
    assert!(
        !exec_err_out.status.success(),
        "expected non-zero exit when DELETE hits incident edges"
    );
    let exec_err = stderr_str(&exec_err_out);
    assert!(
        exec_err.contains("incident edges"),
        "expected NodeHasIncidentEdges message, stderr:\n{exec_err}"
    );

    // Invalid CLI flag combination (`--explain` without `--exec`)
    let flag_err = run_bin(&["--explain"]);
    assert!(!flag_err.status.success());
}

#[test]
fn repl_stays_alive_after_errors_and_executes_subsequent_queries() {
    let script = "\
        INVALID CYPHER QUERY\n\
        :unknowncmd\n\
        :index OnlyOneArg\n\
        :explain\n\
        CREATE (a:Person {name: 'Alice'})-[:KNOWS]->(b:Person {name: 'Bob'})\n\
        MATCH (a:Person {name: 'Alice'}) DELETE a\n\
        MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a.name, b.name\n\
        :quit\n\
    ";

    let out = run_bin_piped(&[], script);
    assert!(
        out.status.success(),
        "piped REPL should exit 0 after recovering from errors"
    );

    let stdout = stdout_str(&out);
    let stderr = stderr_str(&out);

    // All four error cases produced diagnostics on stderr
    assert!(stderr.contains("parse error"), "stderr:\n{stderr}");
    assert!(stderr.contains("unknown meta-command"), "stderr:\n{stderr}");
    assert!(
        stderr.contains("usage: :index <Label> <property>"),
        "stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("usage: :explain <CYPHER>"),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("incident edges"), "stderr:\n{stderr}");

    // Subsequent valid queries still ran cleanly
    assert!(stdout.contains("nodes_created=2"), "stdout:\n{stdout}");
    assert!(stdout.contains("edges_created=1"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("| \"Alice\" | \"Bob\"  |"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn in_process_run_cli_with_io_and_multiline_without_semicolon() {
    let args = CliArgs {
        db: None,
        fsync: FsyncArg::On,
        exec: None,
        explain: false,
        profile: false,
    };

    // Multi-line MATCH/WHERE/RETURN without trailing semicolon, terminated by `:stats`
    let input = "\
        CREATE (a:User {name: 'Zoe', score: 99})\n\
        MATCH (u:User)\n\
        WHERE u.score > 50\n\
        RETURN u.name\n\
        :stats\n\
        :quit\n\
    ";

    let mut out = Vec::new();
    let mut err = Vec::new();
    ok(run_cli_with_io(
        args,
        Cursor::new(input.as_bytes()),
        &mut out,
        &mut err,
    ));

    let out_text = ok(String::from_utf8(out));
    let err_text = ok(String::from_utf8(err));
    assert!(err_text.is_empty(), "unexpected stderr:\n{err_text}");
    assert!(out_text.contains("| \"Zoe\"  |"), "stdout:\n{out_text}");
    assert!(out_text.contains("Nodes:       1"), "stdout:\n{out_text}");
    assert!(
        out_text.contains("Persistence: in-memory"),
        "stdout:\n{out_text}"
    );
}

#[test]
fn session_handle_line_tracks_continuation_and_quit_outcome() {
    let mut session = ReplSession::in_memory();
    let mut out = Vec::new();
    let mut err = Vec::new();

    assert!(!session.is_continuation());
    assert_eq!(
        session.handle_line("MATCH (n:Person)", &mut out, &mut err),
        CommandOutcome::Continue
    );
    assert!(session.is_continuation());

    session.clear_pending();
    assert!(!session.is_continuation());

    assert_eq!(
        session.handle_line(":quit", &mut out, &mut err),
        CommandOutcome::Exit
    );
}

// ---------------------------------------------------------------------------
// 7. Phase 5: Persisted Secondary Indexes Across Restart + SHOW INDEXES
// ---------------------------------------------------------------------------

#[test]
fn persisted_index_across_restart_and_show_indexes() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("persisted_indexes.wal");
    let wal = path_str(&wal_path);

    // Process 1: Create nodes + CREATE INDEX FOR (p:Person) ON (p.uid) via `--db --exec`
    let setup = "\
        CREATE (a:Person {uid: 1, name: 'Alice'}), \
               (b:Person {uid: 2, name: 'Bob'}), \
               (c:Person {uid: 3, name: 'Carol'}); \
        CREATE INDEX FOR (p:Person) ON (p.uid)\
    ";
    let out1 = run_bin(&["--db", wal, "--fsync", "on", "--exec", setup]);
    assert!(out1.status.success(), "setup failed: {}", stderr_str(&out1));

    // Process 2 (fresh OS process): SHOW INDEXES must list :Person(uid)
    let show_out = run_bin(&["--db", wal, "--exec", "SHOW INDEXES"]);
    assert!(
        show_out.status.success(),
        "SHOW INDEXES failed: {}",
        stderr_str(&show_out)
    );
    let show_stdout = stdout_str(&show_out);
    assert!(
        show_stdout.contains("\"Person\"") && show_stdout.contains("\"uid\""),
        "expected persisted index in SHOW INDEXES, stdout:\n{show_stdout}"
    );

    // Process 3 (fresh OS process): --explain immediately picks PropertyIndexSeek after restart
    let explain_out = run_bin(&[
        "--db",
        wal,
        "--explain",
        "--exec",
        "MATCH (p:Person {uid: 1}) RETURN p",
    ]);
    assert!(
        explain_out.status.success(),
        "--explain after restart failed: {}",
        stderr_str(&explain_out)
    );
    let explain_stdout = stdout_str(&explain_out);
    assert!(
        explain_stdout.contains("PropertyIndexSeek"),
        "expected PropertyIndexSeek immediately after restart, stdout:\n{explain_stdout}"
    );

    // Process 4 (fresh OS process): query using the recovered index returns exact matching row
    let query_out = run_bin(&[
        "--db",
        wal,
        "--exec",
        "MATCH (p:Person {uid: 1}) RETURN p.name AS name",
    ]);
    assert!(
        query_out.status.success(),
        "indexed lookup after restart failed: {}",
        stderr_str(&query_out)
    );
    let query_stdout = stdout_str(&query_out);
    assert!(
        query_stdout.contains("\"Alice\""),
        "stdout:\n{query_stdout}"
    );
    assert!(query_stdout.contains("(1 row)"), "stdout:\n{query_stdout}");

    // Process 5: `:index Person name` in REPL also persists via WAL tag 16 across restart
    let repl_idx_out = run_bin_piped(
        &["--db", wal, "--fsync", "on"],
        ":index Person name\n:quit\n",
    );
    assert!(
        repl_idx_out.status.success(),
        "REPL :index failed: {}",
        stderr_str(&repl_idx_out)
    );
    assert!(
        stdout_str(&repl_idx_out).contains("Created property index on :Person(name)"),
        "stdout:\n{}",
        stdout_str(&repl_idx_out)
    );

    // Process 6 (fresh OS process): verify `:index` survived restart and drives PropertyIndexSeek
    let repl_explain = run_bin(&[
        "--db",
        wal,
        "--explain",
        "--exec",
        "MATCH (p:Person {name: 'Bob'}) RETURN p",
    ]);
    assert!(
        repl_explain.status.success(),
        "--explain after :index restart failed: {}",
        stderr_str(&repl_explain)
    );
    assert!(
        stdout_str(&repl_explain).contains("PropertyIndexSeek"),
        "expected PropertyIndexSeek for :index after restart, stdout:\n{}",
        stdout_str(&repl_explain)
    );
}

// ---------------------------------------------------------------------------
// 8. Phase 5: WAL Compaction (`:compact`) + Fresh-Process Recovery
// ---------------------------------------------------------------------------

#[test]
fn wal_compaction_via_repl_and_fresh_process_recovery() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("compact_recovery.wal");
    let wal = path_str(&wal_path);

    // Process 1: Insert 200 nodes + persisted index, then delete 160 nodes (leaving 40 live nodes)
    let setup = "\
        UNWIND range(1, 200) AS i \
        CREATE (p:Person {uid: i, payload: 'wal-compaction-payload-0123456789abcdef0123456789abcdef'}); \
        CREATE INDEX FOR (p:Person) ON (p.uid); \
        MATCH (p:Person) WHERE p.uid <= 160 DETACH DELETE p\
    ";
    let setup_out = run_bin(&["--db", wal, "--fsync", "off", "--exec", setup]);
    assert!(
        setup_out.status.success(),
        "setup before compaction failed: {}",
        stderr_str(&setup_out)
    );

    let size_before = ok(std::fs::metadata(&wal_path)).len();
    assert!(
        size_before > 0,
        "expected non-empty WAL file before compaction"
    );

    // Process 2: Run `:compact` in piped REPL and verify summary + significant file shrinkage
    let compact_out = run_bin_piped(&["--db", wal, "--fsync", "on"], ":compact\n:quit\n");
    assert!(
        compact_out.status.success(),
        "REPL :compact failed: {}",
        stderr_str(&compact_out)
    );
    let compact_stderr = stderr_str(&compact_out);
    assert!(
        compact_stderr.is_empty(),
        "expected empty stderr during :compact, got:\n{compact_stderr}"
    );
    let compact_stdout = stdout_str(&compact_out);
    assert!(
        compact_stdout.contains("WAL compacted:"),
        "expected compaction summary, stdout:\n{compact_stdout}"
    );
    assert!(
        compact_stdout.contains("(live: 40 nodes, 0 edges, 1 indexes)"),
        "expected live entity & index counts, stdout:\n{compact_stdout}"
    );

    let size_after = ok(std::fs::metadata(&wal_path)).len();
    assert!(
        size_after > 0 && size_after * 2 < size_before,
        "expected WAL size to shrink significantly: before={size_before} B, after={size_after} B"
    );

    // Process 3 (fresh OS process): verify exact surviving 40 nodes + persisted index + PropertyIndexSeek
    let verify_query = "\
        MATCH (p:Person) RETURN count(p) AS cnt, min(p.uid) AS lo, max(p.uid) AS hi; \
        SHOW INDEXES\
    ";
    let verify_out = run_bin(&["--db", wal, "--exec", verify_query]);
    assert!(
        verify_out.status.success(),
        "post-compaction verification failed: {}",
        stderr_str(&verify_out)
    );
    let verify_stdout = stdout_str(&verify_out);
    assert!(
        verify_stdout.contains("| 40  | 161 | 200 |"),
        "expected exact 40 surviving nodes (uid 161..=200), stdout:\n{verify_stdout}"
    );
    assert!(
        verify_stdout.contains("\"Person\"") && verify_stdout.contains("\"uid\""),
        "expected persisted index after compaction, stdout:\n{verify_stdout}"
    );

    let explain_out = run_bin(&[
        "--db",
        wal,
        "--explain",
        "--exec",
        "MATCH (p:Person {uid: 180}) RETURN p.uid",
    ]);
    assert!(
        explain_out.status.success(),
        "post-compaction --explain failed: {}",
        stderr_str(&explain_out)
    );
    assert!(
        stdout_str(&explain_out).contains("PropertyIndexSeek"),
        "expected PropertyIndexSeek after compaction restart, stdout:\n{}",
        stdout_str(&explain_out)
    );

    // Also verify `:compact` in ephemeral in-memory mode prints a clean note without error
    let ephemeral_out = run_bin_piped(&[], ":compact\n:quit\n");
    assert!(ephemeral_out.status.success());
    assert!(stderr_str(&ephemeral_out).is_empty());
    assert!(
        stdout_str(&ephemeral_out).contains("In-memory store"),
        "expected ephemeral note for in-memory :compact, stdout:\n{}",
        stdout_str(&ephemeral_out)
    );
}

// ---------------------------------------------------------------------------
// 9. Phase 5: `PROFILE`, `:profile`, and `--profile` Operator Profiling
// ---------------------------------------------------------------------------

#[test]
fn profile_flag_repl_meta_and_inline_profile_statement() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("profile_cli.wal");
    let wal = path_str(&wal_path);

    // 1. `--profile --exec` prints BOTH result table + stats AND `[rows=N, elapsed_us=T]` profile tree
    let script = "\
        CREATE (a:Person {name: 'Alice', age: 30}), \
               (b:Person {name: 'Bob', age: 25}), \
               (a)-[:KNOWS {since: 2020}]->(b); \
        MATCH (a:Person)-[:KNOWS]->(b:Person) \
        RETURN a.name AS src, b.name AS dst\
    ";
    let cli_profile = run_bin(&["--db", wal, "--exec", script, "--profile"]);
    assert!(
        cli_profile.status.success(),
        "--profile --exec failed: {}",
        stderr_str(&cli_profile)
    );
    let cli_stdout = stdout_str(&cli_profile);
    assert!(
        cli_stdout.contains("nodes_created=2"),
        "stdout:\n{cli_stdout}"
    );
    assert!(cli_stdout.contains("\"Alice\""), "stdout:\n{cli_stdout}");
    assert!(cli_stdout.contains("\"Bob\""), "stdout:\n{cli_stdout}");
    assert!(cli_stdout.contains("Time:"), "stdout:\n{cli_stdout}");
    assert!(cli_stdout.contains("Profile:"), "stdout:\n{cli_stdout}");
    assert!(cli_stdout.contains("[rows="), "stdout:\n{cli_stdout}");
    assert!(cli_stdout.contains("elapsed_us="), "stdout:\n{cli_stdout}");

    // 2. Inline `PROFILE MATCH ...` and `:profile <CYPHER>` in piped REPL (+ `:help` coverage)
    let repl_input = "\
        :help\n\
        PROFILE MATCH (p:Person) RETURN p.name AS name ORDER BY p.name ASC\n\
        :profile MATCH (a:Person)-[:KNOWS]->(b:Person) RETURN a.name AS src, b.name AS dst\n\
        :profile\n\
        :quit\n\
    ";
    let repl_out = run_bin_piped(&["--db", wal], repl_input);
    assert!(
        repl_out.status.success(),
        "REPL profile session failed: {}",
        stderr_str(&repl_out)
    );
    let repl_stdout = stdout_str(&repl_out);
    let repl_stderr = stderr_str(&repl_out);

    // `:help` lists new Phase 5 commands & Cypher clauses
    assert!(repl_stdout.contains(":compact"), "stdout:\n{repl_stdout}");
    assert!(
        repl_stdout.contains(":profile <CYPHER>"),
        "stdout:\n{repl_stdout}"
    );
    assert!(
        repl_stdout.contains("SHOW INDEXES"),
        "stdout:\n{repl_stdout}"
    );
    assert!(repl_stdout.contains("FOREACH"), "stdout:\n{repl_stdout}");
    assert!(repl_stdout.contains("CALL"), "stdout:\n{repl_stdout}");

    // Both inline `PROFILE` and `:profile` emitted result tables AND operator profile trees
    assert!(
        repl_stdout.contains("| \"Alice\" |"),
        "stdout:\n{repl_stdout}"
    );
    assert!(
        repl_stdout.contains("| \"Bob\"   |"),
        "stdout:\n{repl_stdout}"
    );
    assert!(
        repl_stdout.matches("Profile:").count() >= 2,
        "expected Profile output for both inline PROFILE and :profile, stdout:\n{repl_stdout}"
    );
    assert!(
        repl_stdout.matches("[rows=").count() >= 2,
        "expected [rows=...] entries for both inline PROFILE and :profile, stdout:\n{repl_stdout}"
    );
    assert!(
        repl_stdout.contains("elapsed_us="),
        "stdout:\n{repl_stdout}"
    );

    // Missing argument to `:profile` reports usage cleanly on stderr without exiting REPL
    assert!(
        repl_stderr.contains("usage: :profile <CYPHER>"),
        "stderr:\n{repl_stderr}"
    );

    // 3. CLI flag validation: `--profile` without `--exec` and `--explain` + `--profile` both fail
    assert!(!run_bin(&["--profile"]).status.success());
    assert!(
        !run_bin(&["--exec", "MATCH (n) RETURN n", "--explain", "--profile",])
            .status
            .success()
    );
}

// ---------------------------------------------------------------------------
// 10. Phase 6: Persisted Range Index Across Fresh Process Restart
// ---------------------------------------------------------------------------

#[test]
fn persisted_range_index_across_fresh_process_restart() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("persisted_range_index.wal");
    let wal = path_str(&wal_path);

    // Process 1: Insert Person nodes spanning outside and inside [30, 40] + CREATE RANGE INDEX
    let setup = "\
        CREATE (a:Person {name: 'Alice', age: 25}), \
               (b:Person {name: 'Bob', age: 30}), \
               (c:Person {name: 'Carol', age: 35}), \
               (d:Person {name: 'Dave', age: 40}), \
               (e:Person {name: 'Eve', age: 45}); \
        CREATE RANGE INDEX FOR (p:Person) ON (p.age)\
    ";
    let setup_out = run_bin(&["--db", wal, "--fsync", "on", "--exec", setup]);
    assert!(
        setup_out.status.success(),
        "range index setup failed: {}",
        stderr_str(&setup_out)
    );

    // Process 2 (fresh OS process): `--explain` immediately selects `PropertyRangeSeek`
    let explain_out = run_bin(&[
        "--db",
        wal,
        "--explain",
        "--exec",
        "MATCH (p:Person) WHERE p.age >= 30 AND p.age <= 40 RETURN p.name",
    ]);
    assert!(
        explain_out.status.success(),
        "range index --explain failed: {}",
        stderr_str(&explain_out)
    );
    let explain_stdout = stdout_str(&explain_out);
    assert!(
        explain_stdout.contains("PropertyRangeSeek"),
        "expected PropertyRangeSeek after restart, stdout:\n{explain_stdout}"
    );

    // Process 3 (fresh OS process): range query returns exact matching rows [30..=40]
    let query_out = run_bin(&[
        "--db",
        wal,
        "--exec",
        "MATCH (p:Person) WHERE p.age >= 30 AND p.age <= 40 RETURN p.name AS name, p.age AS age ORDER BY p.age ASC",
    ]);
    assert!(
        query_out.status.success(),
        "range query after restart failed: {}",
        stderr_str(&query_out)
    );
    let query_stdout = stdout_str(&query_out);
    assert!(
        query_stdout.contains("| \"Bob\"   | 30  |"),
        "stdout:\n{query_stdout}"
    );
    assert!(
        query_stdout.contains("| \"Carol\" | 35  |"),
        "stdout:\n{query_stdout}"
    );
    assert!(
        query_stdout.contains("| \"Dave\"  | 40  |"),
        "stdout:\n{query_stdout}"
    );
    assert!(query_stdout.contains("(3 rows)"), "stdout:\n{query_stdout}");
    assert!(
        !query_stdout.contains("\"Alice\"") && !query_stdout.contains("\"Eve\""),
        "out-of-range nodes should not appear, stdout:\n{query_stdout}"
    );

    // Process 4 (fresh OS process): `:stats` and `CALL db.indexes()` report persisted range index
    let stats_out = run_bin_piped(&["--db", wal], ":stats\nCALL db.indexes()\n:quit\n");
    assert!(
        stats_out.status.success(),
        "range index :stats failed: {}",
        stderr_str(&stats_out)
    );
    let stats_stdout = stdout_str(&stats_out);
    assert!(
        stats_stdout.contains("Indexes:     0 exact, 1 range"),
        "stdout:\n{stats_stdout}"
    );
    assert!(
        stats_stdout.contains("Constraints: 0 unique"),
        "stdout:\n{stats_stdout}"
    );
    assert!(
        stats_stdout.contains("| \"Person\" | \"age\"    | \"RANGE\" |"),
        "expected RANGE entry in CALL db.indexes(), stdout:\n{stats_stdout}"
    );
}

// ---------------------------------------------------------------------------
// 11. Phase 6: Persisted Unique Constraint, Compaction & Violation Across Restart
// ---------------------------------------------------------------------------

#[test]
fn persisted_unique_constraint_compaction_and_violation_across_restart() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("persisted_constraint.wal");
    let wal = path_str(&wal_path);

    // Process 1: Create unique constraint, insert nodes, plus create+delete a dummy node for compaction
    let setup = "\
        CREATE CONSTRAINT FOR (p:Person) REQUIRE p.email IS UNIQUE; \
        CREATE (a:Person {name: 'Alice', email: 'alice@example.com'}), \
               (b:Person {name: 'Bob', email: 'bob@example.com'}), \
               (tmp:Person {name: 'Temp', email: 'temp@example.com'}); \
        MATCH (t:Person {email: 'temp@example.com'}) DELETE t\
    ";
    let setup_out = run_bin(&["--db", wal, "--fsync", "on", "--exec", setup]);
    assert!(
        setup_out.status.success(),
        "constraint setup failed: {}",
        stderr_str(&setup_out)
    );

    // Process 2: Compact WAL via `:compact` and inspect `:stats`
    let compact_out = run_bin_piped(&["--db", wal, "--fsync", "on"], ":compact\n:stats\n:quit\n");
    assert!(
        compact_out.status.success(),
        "REPL :compact failed: {}",
        stderr_str(&compact_out)
    );
    assert!(
        stderr_str(&compact_out).is_empty(),
        "unexpected stderr during :compact: {}",
        stderr_str(&compact_out)
    );
    let compact_stdout = stdout_str(&compact_out);
    assert!(
        compact_stdout.contains("WAL compacted:"),
        "stdout:\n{compact_stdout}"
    );
    assert!(
        compact_stdout.contains("Nodes:       2"),
        "stdout:\n{compact_stdout}"
    );
    assert!(
        compact_stdout.contains("Constraints: 1 unique"),
        "stdout:\n{compact_stdout}"
    );

    // Process 3 (fresh OS process): `SHOW CONSTRAINTS` lists `(Person, email, UNIQUE)`
    let show_out = run_bin(&["--db", wal, "--exec", "SHOW CONSTRAINTS"]);
    assert!(
        show_out.status.success(),
        "SHOW CONSTRAINTS failed: {}",
        stderr_str(&show_out)
    );
    let show_stdout = stdout_str(&show_out);
    assert!(
        show_stdout.contains("| label")
            && show_stdout.contains("| property")
            && show_stdout.contains("| type"),
        "expected SHOW CONSTRAINTS header, stdout:\n{show_stdout}"
    );
    assert!(
        show_stdout.contains("| \"Person\" | \"email\"  | \"UNIQUE\" |"),
        "expected (Person, email, UNIQUE) row, stdout:\n{show_stdout}"
    );
    assert!(show_stdout.contains("(1 row)"), "stdout:\n{show_stdout}");

    // Process 4 (fresh OS process): inserting a duplicate email fails with non-zero exit & violation message
    let dup_out = run_bin(&[
        "--db",
        wal,
        "--fsync",
        "on",
        "--exec",
        "CREATE (dup:Person {name: 'Alice Clone', email: 'alice@example.com'})",
    ]);
    assert!(
        !dup_out.status.success(),
        "expected non-zero exit on duplicate email insert"
    );
    let dup_stderr = stderr_str(&dup_out);
    assert!(
        dup_stderr.contains("uniqueness constraint violation"),
        "expected uniqueness constraint violation message, stderr:\n{dup_stderr}"
    );

    // Process 5 (fresh OS process): distinct email still succeeds and total live count is 3
    let ok_insert = run_bin(&[
        "--db",
        wal,
        "--fsync",
        "on",
        "--exec",
        "CREATE (c:Person {name: 'Carol', email: 'carol@example.com'}); MATCH (p:Person) RETURN count(p) AS cnt",
    ]);
    assert!(
        ok_insert.status.success(),
        "distinct email insert failed: {}",
        stderr_str(&ok_insert)
    );
    let ok_stdout = stdout_str(&ok_insert);
    assert!(ok_stdout.contains("| 3   |"), "stdout:\n{ok_stdout}");
}

// ---------------------------------------------------------------------------
// 12. Phase 6: Graph Algorithms (`CALL algo.*`) & `CALL db.stats()` via Binary
// ---------------------------------------------------------------------------

#[test]
fn graph_algorithms_and_db_stats_via_binary() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("algo_cli.wal");
    let wal = path_str(&wal_path);

    // Process 1: Create two connected components + weighted edges + exact/range indexes + unique constraint
    let setup = "\
        CREATE (a:City {name: 'A', pop: 100}), \
               (b:City {name: 'B', pop: 200}), \
               (c:City {name: 'C', pop: 300}), \
               (d:City {name: 'D', pop: 400}), \
               (e:City {name: 'E', pop: 500}), \
               (f:City {name: 'F', pop: 600}), \
               (a)-[:ROAD {cost: 1.5}]->(b), \
               (b)-[:ROAD {cost: 2.0}]->(c), \
               (c)-[:ROAD {cost: 1.0}]->(d), \
               (a)-[:ROAD {cost: 10.0}]->(d), \
               (a)-[:ROAD {cost: 5.0}]->(c), \
               (e)-[:ROAD {cost: 3.0}]->(f); \
        CREATE INDEX FOR (c:City) ON (c.name); \
        CREATE RANGE INDEX FOR (c:City) ON (c.pop); \
        CREATE CONSTRAINT FOR (c:City) REQUIRE c.name IS UNIQUE\
    ";
    let setup_out = run_bin(&["--db", wal, "--fsync", "on", "--exec", setup]);
    assert!(
        setup_out.status.success(),
        "algo graph setup failed: {}",
        stderr_str(&setup_out)
    );

    // Process 2: Execute `CALL algo.pageRank()` (standalone + YIELD), `CALL algo.connectedComponents()`,
    // `CALL algo.dijkstra(...)`, `CALL algo.triangleCount()`, `CALL algo.degree()`, and `CALL db.stats()`
    let queries = "\
        CALL algo.pageRank(); \
        CALL algo.pageRank('City', 'ROAD', 20, 0.85) YIELD node, score \
            RETURN node.name AS city, score ORDER BY score DESC; \
        CALL algo.connectedComponents(); \
        CALL algo.connectedComponents('City', 'ROAD') YIELD node, componentId \
            RETURN componentId, count(node) AS size ORDER BY componentId ASC; \
        MATCH (s:City {name: 'A'}), (t:City {name: 'D'}) \
            CALL algo.dijkstra(s, t, 'cost', 'ROAD') YIELD path, totalCost \
            RETURN length(path) AS hops, totalCost; \
        CALL algo.triangleCount('City', 'ROAD') YIELD node, triangles \
            WHERE triangles > 0 \
            RETURN node.name AS tri_city, triangles ORDER BY tri_city ASC; \
        CALL algo.degree('City') YIELD node, inDegree, outDegree, totalDegree \
            WHERE node.name = 'A' \
            RETURN node.name AS city, inDegree, outDegree, totalDegree; \
        CALL db.stats()\
    ";
    let algo_out = run_bin(&["--db", wal, "--exec", queries]);
    assert!(
        algo_out.status.success(),
        "CALL algo.* / db.stats() failed: {}",
        stderr_str(&algo_out)
    );
    let stdout = stdout_str(&algo_out);

    // Standalone `CALL algo.pageRank()` header & 6 rows
    assert!(
        stdout.contains("| node") && stdout.contains("| score"),
        "expected pageRank columns, stdout:\n{stdout}"
    );
    assert!(stdout.contains("| city | score"), "stdout:\n{stdout}");

    // `CALL algo.connectedComponents()` header + two components (sizes 4 and 2)
    assert!(stdout.contains("| componentId |"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("| 0           | 4    |") && stdout.contains("| 1           | 2    |"),
        "expected components of size 4 and 2, stdout:\n{stdout}"
    );

    // `CALL algo.dijkstra(...)`: A -> B (1.5) -> C (2.0) -> D (1.0) = 3 hops, totalCost = 4.5
    assert!(
        stdout.contains("| hops | totalCost |"),
        "expected dijkstra columns, stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("| 3    | 4.5       |"),
        "expected shortest weighted path (3 hops, cost 4.5), stdout:\n{stdout}"
    );

    // `CALL algo.triangleCount(...)`: triangles {A, B, C} and {A, C, D} -> A:2, B:1, C:2, D:1
    assert!(
        stdout.contains("| \"A\"      | 2         |")
            && stdout.contains("| \"B\"      | 1         |")
            && stdout.contains("| \"C\"      | 2         |")
            && stdout.contains("| \"D\"      | 1         |"),
        "expected triangleCount A=2, B=1, C=2, D=1, stdout:\n{stdout}"
    );

    // `CALL algo.degree('City')` for A: in=0, out=3, total=3
    assert!(
        stdout.contains("| \"A\"  | 0        | 3         | 3           |"),
        "expected degree(A) = (0, 3, 3), stdout:\n{stdout}"
    );

    // `CALL db.stats()` tabular output with exact counts across all 7 columns
    assert!(
        stdout.contains(
            "| nodes | edges | labels | relationshipTypes | indexes | rangeIndexes | constraints |"
        ),
        "expected CALL db.stats() header, stdout:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "| 6     | 6     | 1      | 1                 | 1       | 1            | 1           |"
        ),
        "expected CALL db.stats() row (6,6,1,1,1,1,1), stdout:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// 13. Phase 6: REPL `:help`, `:stats`, and Multi-Line Subqueries / DDL / CALL YIELD
// ---------------------------------------------------------------------------

#[test]
fn repl_phase6_help_stats_and_multiline_ddl_call_subqueries() {
    let repl_input = "\
        :help\n\
        CREATE (a:Person {name: 'Alice', age: 30, email: 'a@x.io'}), \
               (b:Person {name: 'Bob', age: 35, email: 'b@x.io'}), \
               (c:Person {name: 'Carol', age: 40, email: 'c@x.io'}), \
               (a)-[:KNOWS]->(b), (b)-[:KNOWS]->(c), (a)-[:KNOWS]->(c)\n\
        :index Person name\n\
        CREATE RANGE INDEX\n\
        FOR (p:Person)\n\
        ON (p.age);\n\
        CREATE CONSTRAINT\n\
        FOR (p:Person)\n\
        REQUIRE p.email IS UNIQUE;\n\
        MATCH (p:Person)\n\
        WHERE EXISTS {\n\
            MATCH (p)-[:KNOWS]->(f:Person)\n\
            WHERE f.age > 32\n\
        }\n\
        RETURN p.name AS person,\n\
               COUNT {\n\
                   MATCH (p)-[:KNOWS]->(f:Person)\n\
               } AS out_cnt,\n\
               COLLECT {\n\
                   MATCH (p)-[:KNOWS]->(f:Person)\n\
                   RETURN f.name\n\
               } AS friends\n\
        ORDER BY p.name ASC;\n\
        CALL algo.pageRank('Person', 'KNOWS', 10, 0.85) YIELD node, score\n\
        RETURN node.name AS ranked, score\n\
        ORDER BY ranked ASC;\n\
        :stats\n\
        :quit\n\
    ";

    let out = run_bin_piped(&[], repl_input);
    assert!(
        out.status.success(),
        "Phase 6 piped REPL failed: {}",
        stderr_str(&out)
    );
    let stdout = stdout_str(&out);
    let stderr = stderr_str(&out);
    assert!(stderr.is_empty(), "expected empty stderr, got:\n{stderr}");

    // Verify `:help` documents all Phase 6 features
    assert!(stdout.contains("CREATE RANGE INDEX"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("CREATE CONSTRAINT") && stdout.contains("IS UNIQUE"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("SHOW CONSTRAINTS"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("algo.pageRank")
            && stdout.contains("connectedComponents")
            && stdout.contains("dijkstra")
            && stdout.contains("triangleCount")
            && stdout.contains("degree"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("CALL db.*"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("EXISTS { ... }")
            && stdout.contains("COUNT { ... }")
            && stdout.contains("COLLECT { ... }"),
        "stdout:\n{stdout}"
    );

    // Multi-line EXISTS / COUNT / COLLECT subquery result
    assert!(stdout.contains("| \"Alice\" | 2"), "stdout:\n{stdout}");
    assert!(stdout.contains("| \"Bob\"   | 1"), "stdout:\n{stdout}");

    // Multi-line CALL ... YIELD ... RETURN result
    assert!(stdout.contains("| ranked  | score"), "stdout:\n{stdout}");

    // `:stats` accurately reports exact indexes, range indexes, and unique constraints
    assert!(stdout.contains("Nodes:       3"), "stdout:\n{stdout}");
    assert!(stdout.contains("Edges:       3"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("Indexes:     1 exact, 1 range"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("Constraints: 1 unique"),
        "stdout:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// 13. Phase 7: Explicit ACID Transactions (BEGIN/COMMIT/ROLLBACK) & Vector k-NN
// ---------------------------------------------------------------------------

#[test]
fn phase7_cli_transactions_rollback_commit_stats_help_and_vector_knn() {
    let dir = ok(TempDir::new());
    let wal_path = dir.path().join("phase7_tx_cli.wal");
    let wal = path_str(&wal_path);

    // 1. BEGIN; CREATE ...; ROLLBACK leaves ZERO persisted rows on reopen!
    let rb_out = run_bin(&[
        "--db",
        wal,
        "--fsync",
        "on",
        "--exec",
        "BEGIN; CREATE (n:Ghost {name: 'Phantom', emb: [1.0, 0.0]}); ROLLBACK",
    ]);
    assert!(
        rb_out.status.success(),
        "BEGIN/ROLLBACK script failed: {}",
        stderr_str(&rb_out)
    );

    let check_empty = run_bin(&["--db", wal, "--exec", "MATCH (n) RETURN count(n) AS cnt"]);
    assert!(
        check_empty.status.success(),
        "post-rollback check failed: {}",
        stderr_str(&check_empty)
    );
    assert!(
        stdout_str(&check_empty).contains("| 0   |"),
        "expected 0 persisted nodes after ROLLBACK, stdout:\n{}",
        stdout_str(&check_empty)
    );

    // 2. BEGIN; CREATE ...; COMMIT persists cleanly across fresh process reopen!
    let commit_out = run_bin(&[
        "--db",
        wal,
        "--fsync",
        "on",
        "--exec",
        "BEGIN TRANSACTION; \
         CREATE (a:Doc {name: 'VecA', emb: [1.0, 0.0]}), \
                (b:Doc {name: 'VecB', emb: [0.0, 1.0]}); \
         COMMIT TRANSACTION",
    ]);
    assert!(
        commit_out.status.success(),
        "BEGIN/COMMIT script failed: {}",
        stderr_str(&commit_out)
    );

    // 3. Fresh process verifies persisted nodes, vector functions, and CALL algo.knn(...)!
    let vec_out = run_bin(&[
        "--db",
        wal,
        "--exec",
        "RETURN cosineSimilarity([1, 0], [1, 0]) AS cos, dotProduct([2, 3], [4, 5]) AS dp; \
         CALL algo.knn('Doc', 'emb', [0.9, 0.1], 1, 'cosine') YIELD node, score \
         RETURN node.name AS best, score",
    ]);
    assert!(
        vec_out.status.success(),
        "post-commit vector query failed: {}",
        stderr_str(&vec_out)
    );
    let vec_stdout = stdout_str(&vec_out);
    assert!(vec_stdout.contains("\"VecA\""), "stdout:\n{vec_stdout}");
    assert!(vec_stdout.contains("23"), "stdout:\n{vec_stdout}");

    // 4. Piped REPL: `:help` lists BEGIN/COMMIT/ROLLBACK & algo.knn, and `:stats` shows `Transaction: active`!
    let repl_input = "\
        :help\n\
        BEGIN\n\
        :stats\n\
        ROLLBACK\n\
        :stats\n\
        :quit\n\
    ";
    let repl_out = run_bin_piped(&["--db", wal], repl_input);
    assert!(
        repl_out.status.success(),
        "Phase 7 REPL session failed: {}",
        stderr_str(&repl_out)
    );
    let repl_stdout = stdout_str(&repl_out);
    assert!(
        stderr_str(&repl_out).is_empty(),
        "unexpected stderr:\n{}",
        stderr_str(&repl_out)
    );
    assert!(
        repl_stdout.contains("BEGIN [TRANSACTION]")
            && repl_stdout.contains("COMMIT [TRANSACTION]")
            && repl_stdout.contains("ROLLBACK [TRANSACTION]"),
        "stdout:\n{repl_stdout}"
    );
    assert!(repl_stdout.contains("knn"), "stdout:\n{repl_stdout}");
    assert!(
        repl_stdout.contains("cosineSimilarity"),
        "stdout:\n{repl_stdout}"
    );
    assert_eq!(
        repl_stdout.matches("Transaction: active").count(),
        1,
        "expected Transaction: active exactly once (only while tx active), stdout:\n{repl_stdout}"
    );
}
