//! Neo4j Bolt v4.4 and v5.0–v5.4 binary wire protocol over TCP + PackStream v1.
//!
//! Each accepted TCP socket runs in its own lightweight OS thread handling handshake, chunk
//! framing, PackStream encoding/decoding, authentication, routing, and buffered `RUN`/`PULL`
//! streams, while forwarding query & transaction execution over an `mpsc` channel to the
//! single-threaded `&mut StudioApp` actor (zero `Arc<RwLock>`, zero `Mutex`).

pub mod packstream;

use crate::api::StudioApp;
use crate::server::ServerDispatch;
use graph_core::{GraphError, Result};
use graph_engine::{ExecutionStats, QueryParams};
use packstream::{
    decode_pack_value, encode_pack_value, eval_to_pack, pack_map_to_query_params, PackValue,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufReader, BufWriter, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

const BOLT_MAGIC: [u8; 4] = [0x60, 0x60, 0xB0, 0x17];
const MAX_BOLT_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 65_535;
const IO_BUF_CAPACITY: usize = 64 * 1024;
const BOLT_READ_TIMEOUT: Duration = Duration::from_secs(300);

// Client -> Server message tags
const MSG_HELLO: u8 = 0x01;
const MSG_GOODBYE: u8 = 0x02;
const MSG_RESET: u8 = 0x0F;
const MSG_RUN: u8 = 0x10;
const MSG_BEGIN: u8 = 0x11;
const MSG_COMMIT: u8 = 0x12;
const MSG_ROLLBACK: u8 = 0x13;
const MSG_DISCARD: u8 = 0x2F;
const MSG_PULL: u8 = 0x3F;
const MSG_TELEMETRY: u8 = 0x54;
const MSG_ROUTE: u8 = 0x66;
const MSG_LOGON: u8 = 0x6A;
const MSG_LOGOFF: u8 = 0x6B;

// Server -> Client message tags
const MSG_SUCCESS: u8 = 0x70;
const MSG_RECORD: u8 = 0x71;
const MSG_IGNORED: u8 = 0x7E;
const MSG_FAILURE: u8 = 0x7F;

/// Supported Bolt protocol versions in descending preference order.
const SUPPORTED_VERSIONS: [BoltVersion; 10] = [
    BoltVersion { major: 5, minor: 4 },
    BoltVersion { major: 5, minor: 3 },
    BoltVersion { major: 5, minor: 2 },
    BoltVersion { major: 5, minor: 1 },
    BoltVersion { major: 5, minor: 0 },
    BoltVersion { major: 4, minor: 4 },
    BoltVersion { major: 4, minor: 3 },
    BoltVersion { major: 4, minor: 2 },
    BoltVersion { major: 4, minor: 1 },
    BoltVersion { major: 4, minor: 0 },
];

/// Authentication policy enforced on Bolt `HELLO` (<= 5.0) / `LOGON` (5.1+).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BoltAuth {
    /// No authentication required (accepts any or omitted credentials).
    #[default]
    None,
    /// HTTP/Bolt Basic authentication matching `NEO4J_AUTH=user/password`.
    Basic {
        /// Expected username.
        username: String,
        /// Expected password.
        password: String,
    },
}

impl BoltAuth {
    /// Parses a Neo4j-style auth specification (`"none"` or `"username/password"`).
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return Ok(Self::None);
        }
        let Some((user, pass)) = trimmed.split_once('/').or_else(|| trimmed.split_once(':')) else {
            return Err(GraphError::InvalidArgument(format!(
                "invalid Bolt auth spec `{spec}`: expected `none` or `user/password`"
            )));
        };
        if user.is_empty() {
            return Err(GraphError::InvalidArgument(
                "Bolt auth username must not be empty".to_owned(),
            ));
        }
        Ok(Self::Basic {
            username: user.to_owned(),
            password: pass.to_owned(),
        })
    }

    /// Validates a Bolt `HELLO`/`LOGON` auth metadata map against this policy.
    pub fn verify(&self, meta: &BTreeMap<String, PackValue>) -> bool {
        match self {
            Self::None => true,
            Self::Basic { username, password } => {
                let scheme = meta
                    .get("scheme")
                    .and_then(PackValue::as_str)
                    .unwrap_or("basic");
                let principal = meta
                    .get("principal")
                    .and_then(PackValue::as_str)
                    .unwrap_or("");
                let creds = meta
                    .get("credentials")
                    .and_then(PackValue::as_str)
                    .unwrap_or("");
                scheme.eq_ignore_ascii_case("basic") && principal == username && creds == password
            }
        }
    }
}

/// Negotiated Neo4j Bolt protocol version `(major, minor)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BoltVersion {
    /// Major protocol version (4 or 5).
    pub major: u8,
    /// Minor protocol version.
    pub minor: u8,
}

impl BoltVersion {
    /// Returns `true` for Bolt v5.1+ where authentication uses `LOGON` / `LOGOFF`.
    #[inline]
    pub const fn uses_logon_message(self) -> bool {
        self.major > 5 || (self.major == 5 && self.minor >= 1)
    }

    /// Encodes this version into the 4-byte Bolt handshake response word `[0, 0, minor, major]`.
    #[inline]
    pub const fn to_handshake_bytes(self) -> [u8; 4] {
        [0, 0, self.minor, self.major]
    }
}

/// Negotiates the highest mutually supported Bolt protocol version from 4 client 4-byte proposals.
pub fn negotiate_bolt_version(proposals: [[u8; 4]; 4]) -> Option<BoltVersion> {
    for slot in proposals {
        let range = slot[1];
        let minor = slot[2];
        let major = slot[3];
        if major == 0 || major == 0xFF {
            continue;
        }
        let min_minor = minor.saturating_sub(range);
        for &candidate in &SUPPORTED_VERSIONS {
            if candidate.major == major && candidate.minor <= minor && candidate.minor >= min_minor
            {
                return Some(candidate);
            }
        }
    }
    None
}

/// Action dispatched from a Bolt connection worker thread to the single-threaded `&mut StudioApp` actor.
#[derive(Debug)]
pub(crate) enum BoltAction {
    Begin,
    Run {
        bolt_major: u8,
        query: String,
        params: QueryParams,
    },
    Commit,
    Rollback,
    Disconnect,
}

/// Envelope dispatched over the unified server `mpsc` channel for Bolt requests.
#[derive(Debug)]
pub(crate) struct BoltDispatch {
    pub(crate) conn_id: u64,
    pub(crate) action: BoltAction,
    pub(crate) reply_tx: Option<Sender<BoltExecReply>>,
}

/// Synchronous reply returned by the `&mut StudioApp` actor for a Bolt action.
#[derive(Debug)]
pub(crate) enum BoltExecReply {
    OkUnit {
        bookmark: Option<String>,
    },
    OkQuery {
        fields: Vec<String>,
        rows: Vec<Vec<PackValue>>,
        stats: ExecutionStats,
        query_type: &'static str,
    },
    Err {
        code: &'static str,
        message: String,
    },
}

/// Maps engine `GraphError` variants to standard Neo4j Bolt status codes.
pub(crate) fn map_graph_error_to_bolt_code(err: &GraphError) -> &'static str {
    match err {
        GraphError::Parse { .. } => "Neo.ClientError.Statement.SyntaxError",
        GraphError::ConstraintViolation { .. } => {
            "Neo.ClientError.Schema.ConstraintValidationFailed"
        }
        GraphError::TypeError(_) => "Neo.ClientError.Statement.TypeError",
        GraphError::TransactionError(_) => "Neo.ClientError.Transaction.InvalidTransaction",
        GraphError::Planning(_) | GraphError::InvalidArgument(_) => {
            "Neo.ClientError.Statement.SemanticError"
        }
        _ => "Neo.DatabaseError.Statement.ExecutionFailed",
    }
}

/// Executes one [`BoltAction`] against `&mut StudioApp` inside the single-threaded actor.
pub(crate) fn execute_bolt_action(
    app: &mut StudioApp,
    action: BoltAction,
    tx_seq: &mut u64,
) -> BoltExecReply {
    match action {
        BoltAction::Begin => match app.store_mut().begin_transaction() {
            Ok(()) => BoltExecReply::OkUnit { bookmark: None },
            Err(err) => BoltExecReply::Err {
                code: map_graph_error_to_bolt_code(&err),
                message: err.to_string(),
            },
        },
        BoltAction::Commit => match app.store_mut().commit_transaction() {
            Ok(()) => {
                *tx_seq += 1;
                BoltExecReply::OkUnit {
                    bookmark: Some(format!("rgdb:tx:{tx_seq}")),
                }
            }
            Err(err) => BoltExecReply::Err {
                code: map_graph_error_to_bolt_code(&err),
                message: err.to_string(),
            },
        },
        BoltAction::Rollback => {
            if app.store().in_transaction() {
                if let Err(err) = app.store_mut().rollback_transaction() {
                    return BoltExecReply::Err {
                        code: map_graph_error_to_bolt_code(&err),
                        message: err.to_string(),
                    };
                }
            }
            BoltExecReply::OkUnit { bookmark: None }
        }
        BoltAction::Disconnect => {
            if app.store().in_transaction() {
                let _ = app.store_mut().rollback_transaction();
            }
            BoltExecReply::OkUnit { bookmark: None }
        }
        BoltAction::Run {
            bolt_major,
            query,
            params,
        } => {
            let trimmed = query.trim();
            if trimmed.is_empty() {
                return BoltExecReply::Err {
                    code: "Neo.ClientError.Statement.SyntaxError",
                    message: "Cypher query must not be empty".to_owned(),
                };
            }
            match app.execute_cypher_cached(trimmed, &params) {
                Ok(res) => {
                    let store_ref = app.store();
                    let mut pack_rows = Vec::with_capacity(res.rows.len());
                    for row in &res.rows {
                        let mut cells = Vec::with_capacity(row.len());
                        for val in row {
                            cells.push(eval_to_pack(val, store_ref, bolt_major));
                        }
                        pack_rows.push(cells);
                    }
                    let query_type = if res.stats.is_empty() { "r" } else { "rw" };
                    BoltExecReply::OkQuery {
                        fields: res.columns,
                        rows: pack_rows,
                        stats: res.stats,
                        query_type,
                    }
                }
                Err(err) => BoltExecReply::Err {
                    code: map_graph_error_to_bolt_code(&err),
                    message: err.to_string(),
                },
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnState {
    Connected,
    Authentication,
    Ready,
    TxReady,
    Failed { in_tx: bool },
}

struct BufferedStream {
    fields: Vec<String>,
    rows: VecDeque<Vec<PackValue>>,
    stats: ExecutionStats,
    query_type: &'static str,
}

struct BoltTxDropGuard {
    conn_id: u64,
    tx_active: bool,
    actor_tx: Sender<ServerDispatch>,
}

impl Drop for BoltTxDropGuard {
    fn drop(&mut self) {
        if self.tx_active {
            let _ = self.actor_tx.send(ServerDispatch::Bolt(BoltDispatch {
                conn_id: self.conn_id,
                action: BoltAction::Disconnect,
                reply_tx: None,
            }));
        }
    }
}

/// Reads a single chunked Bolt message frame, ignoring NOOP (`0x0000`) keep-alive chunks.
/// Returns `Ok(None)` on clean EOF.
pub fn read_bolt_message(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut payload = Vec::new();
    let mut hdr = [0_u8; 2];

    loop {
        match reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::UnexpectedEof && payload.is_empty() => {
                return Ok(None);
            }
            Err(err) => return Err(err),
        }
        let chunk_len = usize::from(u16::from_be_bytes(hdr));
        if chunk_len == 0 {
            if payload.is_empty() {
                // Standalone NOOP keep-alive (`0x0000`); wait for actual message chunk.
                continue;
            }
            return Ok(Some(payload));
        }
        let next_len = payload.len().saturating_add(chunk_len);
        if next_len > MAX_BOLT_MESSAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Bolt message exceeds 32 MiB limit",
            ));
        }
        let old_len = payload.len();
        payload.resize(next_len, 0);
        reader.read_exact(&mut payload[old_len..])?;
    }
}

/// Writes one PackStream Bolt struct message in `<= 65535`-byte chunks followed by `[0x00, 0x00]`.
pub fn write_bolt_message(
    writer: &mut impl Write,
    tag: u8,
    fields: Vec<PackValue>,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    scratch.clear();
    let msg = PackValue::Struct { tag, fields };
    encode_pack_value(&msg, scratch).map_err(|err| io::Error::other(err.to_string()))?;
    for chunk in scratch.chunks(MAX_CHUNK_BYTES) {
        let len_u16 = chunk.len() as u16;
        writer.write_all(&len_u16.to_be_bytes())?;
        writer.write_all(chunk)?;
    }
    writer.write_all(&[0x00, 0x00])?;
    Ok(())
}

fn send_actor(
    actor_tx: &Sender<ServerDispatch>,
    conn_id: u64,
    action: BoltAction,
) -> std::result::Result<BoltExecReply, ()> {
    let (reply_tx, reply_rx) = mpsc::channel();
    if actor_tx
        .send(ServerDispatch::Bolt(BoltDispatch {
            conn_id,
            action,
            reply_tx: Some(reply_tx),
        }))
        .is_err()
    {
        return Err(());
    }
    reply_rx.recv().map_err(|_| ())
}

fn write_failure(
    writer: &mut impl Write,
    code: &str,
    message: &str,
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    let mut map = BTreeMap::new();
    map.insert("code".to_owned(), PackValue::String(code.to_owned()));
    map.insert("message".to_owned(), PackValue::String(message.to_owned()));
    write_bolt_message(writer, MSG_FAILURE, vec![PackValue::Map(map)], scratch)?;
    writer.flush()
}

fn write_success(
    writer: &mut impl Write,
    meta: BTreeMap<String, PackValue>,
    scratch: &mut Vec<u8>,
    flush_now: bool,
) -> io::Result<()> {
    write_bolt_message(writer, MSG_SUCCESS, vec![PackValue::Map(meta)], scratch)?;
    if flush_now {
        writer.flush()?;
    }
    Ok(())
}

fn stats_to_bolt_map(stats: &ExecutionStats) -> BTreeMap<String, PackValue> {
    let mut m = BTreeMap::new();
    if stats.nodes_created > 0 {
        m.insert(
            "nodes-created".to_owned(),
            PackValue::Int(stats.nodes_created as i64),
        );
    }
    if stats.edges_created > 0 {
        m.insert(
            "relationships-created".to_owned(),
            PackValue::Int(stats.edges_created as i64),
        );
    }
    if stats.properties_set > 0 {
        m.insert(
            "properties-set".to_owned(),
            PackValue::Int(stats.properties_set as i64),
        );
    }
    if stats.labels_added > 0 {
        m.insert(
            "labels-added".to_owned(),
            PackValue::Int(stats.labels_added as i64),
        );
    }
    if stats.nodes_deleted > 0 {
        m.insert(
            "nodes-deleted".to_owned(),
            PackValue::Int(stats.nodes_deleted as i64),
        );
    }
    if stats.edges_deleted > 0 {
        m.insert(
            "relationships-deleted".to_owned(),
            PackValue::Int(stats.edges_deleted as i64),
        );
    }
    if !stats.is_empty() {
        m.insert("contains-updates".to_owned(), PackValue::Bool(true));
    }
    m
}

/// Handles one accepted Bolt TCP connection until client disconnect or protocol error.
pub(crate) fn handle_bolt_connection(
    stream: TcpStream,
    conn_id: u64,
    advertised_addr: String,
    auth: BoltAuth,
    actor_tx: Sender<ServerDispatch>,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(BOLT_READ_TIMEOUT));

    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, stream);
    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, writer_stream);

    // 1. Handshake: 4-byte Bolt magic + 4x 4-byte version slots
    let mut handshake = [0_u8; 20];
    if reader.read_exact(&mut handshake).is_err() {
        return;
    }
    if handshake[..4] != BOLT_MAGIC {
        return;
    }
    let proposals = [
        [handshake[4], handshake[5], handshake[6], handshake[7]],
        [handshake[8], handshake[9], handshake[10], handshake[11]],
        [handshake[12], handshake[13], handshake[14], handshake[15]],
        [handshake[16], handshake[17], handshake[18], handshake[19]],
    ];
    let Some(version) = negotiate_bolt_version(proposals) else {
        let _ = writer.write_all(&[0, 0, 0, 0]);
        let _ = writer.flush();
        return;
    };
    if writer.write_all(&version.to_handshake_bytes()).is_err() || writer.flush().is_err() {
        return;
    }

    let mut state = ConnState::Connected;
    let mut streams: HashMap<i64, BufferedStream> = HashMap::new();
    let mut next_qid: i64 = 0;
    let mut last_qid: Option<i64> = None;
    let mut scratch = Vec::with_capacity(1024);
    let mut tx_guard = BoltTxDropGuard {
        conn_id,
        tx_active: false,
        actor_tx: actor_tx.clone(),
    };

    while let Ok(Some(msg_bytes)) = read_bolt_message(&mut reader) {
        let Ok(PackValue::Struct { tag, fields }) = decode_pack_value(&msg_bytes) else {
            let _ = write_failure(
                &mut writer,
                "Neo.ClientError.Request.InvalidFormat",
                "malformed PackStream Bolt message",
                &mut scratch,
            );
            break;
        };

        if tag == MSG_GOODBYE {
            break;
        }

        // Handle Failed state: only RESET is accepted; all other messages yield IGNORED.
        if let ConnState::Failed { in_tx } = state {
            if tag == MSG_RESET {
                if in_tx && tx_guard.tx_active {
                    let _ = send_actor(&actor_tx, conn_id, BoltAction::Rollback);
                    tx_guard.tx_active = false;
                }
                streams.clear();
                last_qid = None;
                state = ConnState::Ready;
                if write_success(&mut writer, BTreeMap::new(), &mut scratch, true).is_err() {
                    break;
                }
            } else if write_bolt_message(&mut writer, MSG_IGNORED, Vec::new(), &mut scratch)
                .is_err()
                || writer.flush().is_err()
            {
                break;
            }
            continue;
        }

        match (state, tag) {
            (ConnState::Connected, MSG_HELLO) => {
                let empty_map = BTreeMap::new();
                let meta = fields
                    .first()
                    .and_then(PackValue::as_map)
                    .unwrap_or(&empty_map);
                if version.uses_logon_message() {
                    let mut ok_meta = BTreeMap::new();
                    ok_meta.insert(
                        "server".to_owned(),
                        PackValue::String("Neo4j/5.26.0".to_owned()),
                    );
                    ok_meta.insert(
                        "connection_id".to_owned(),
                        PackValue::String(format!("bolt-{conn_id}")),
                    );
                    ok_meta.insert("hints".to_owned(), PackValue::Map(BTreeMap::new()));
                    state = ConnState::Authentication;
                    if write_success(&mut writer, ok_meta, &mut scratch, true).is_err() {
                        break;
                    }
                } else if auth.verify(meta) {
                    let mut ok_meta = BTreeMap::new();
                    ok_meta.insert(
                        "server".to_owned(),
                        PackValue::String("Neo4j/5.26.0".to_owned()),
                    );
                    ok_meta.insert(
                        "connection_id".to_owned(),
                        PackValue::String(format!("bolt-{conn_id}")),
                    );
                    ok_meta.insert("hints".to_owned(), PackValue::Map(BTreeMap::new()));
                    state = ConnState::Ready;
                    if write_success(&mut writer, ok_meta, &mut scratch, true).is_err() {
                        break;
                    }
                } else {
                    let _ = write_failure(
                        &mut writer,
                        "Neo.ClientError.Security.Unauthorized",
                        "Invalid username or password.",
                        &mut scratch,
                    );
                    break;
                }
            }

            (ConnState::Authentication, MSG_LOGON) => {
                let empty_map = BTreeMap::new();
                let meta = fields
                    .first()
                    .and_then(PackValue::as_map)
                    .unwrap_or(&empty_map);
                if auth.verify(meta) {
                    state = ConnState::Ready;
                    if write_success(&mut writer, BTreeMap::new(), &mut scratch, true).is_err() {
                        break;
                    }
                } else {
                    let _ = write_failure(
                        &mut writer,
                        "Neo.ClientError.Security.Unauthorized",
                        "Invalid username or password.",
                        &mut scratch,
                    );
                    break;
                }
            }

            (ConnState::Ready, MSG_LOGOFF) if version.uses_logon_message() => {
                streams.clear();
                last_qid = None;
                state = ConnState::Authentication;
                if write_success(&mut writer, BTreeMap::new(), &mut scratch, true).is_err() {
                    break;
                }
            }

            (ConnState::Ready | ConnState::TxReady, MSG_ROUTE) => {
                let ctx_addr = fields
                    .first()
                    .and_then(PackValue::as_map)
                    .and_then(|m| m.get("address"))
                    .and_then(PackValue::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(advertised_addr.as_str())
                    .to_owned();
                let db_name = match fields.get(2) {
                    Some(PackValue::String(s)) if !s.is_empty() => s.clone(),
                    Some(PackValue::Map(m)) => m
                        .get("db")
                        .and_then(PackValue::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("neo4j")
                        .to_owned(),
                    _ => "neo4j".to_owned(),
                };
                let make_role = |role: &str| {
                    let mut entry = BTreeMap::new();
                    entry.insert(
                        "addresses".to_owned(),
                        PackValue::List(vec![PackValue::String(ctx_addr.clone())]),
                    );
                    entry.insert("role".to_owned(), PackValue::String(role.to_owned()));
                    PackValue::Map(entry)
                };
                let mut rt = BTreeMap::new();
                rt.insert("ttl".to_owned(), PackValue::Int(300));
                rt.insert("db".to_owned(), PackValue::String(db_name));
                rt.insert(
                    "servers".to_owned(),
                    PackValue::List(vec![
                        make_role("WRITE"),
                        make_role("READ"),
                        make_role("ROUTE"),
                    ]),
                );
                let mut meta = BTreeMap::new();
                meta.insert("rt".to_owned(), PackValue::Map(rt));
                if write_success(&mut writer, meta, &mut scratch, true).is_err() {
                    break;
                }
            }

            (ConnState::Ready | ConnState::TxReady, MSG_TELEMETRY) => {
                if write_success(&mut writer, BTreeMap::new(), &mut scratch, true).is_err() {
                    break;
                }
            }

            (ConnState::Ready, MSG_BEGIN) => {
                let Ok(reply) = send_actor(&actor_tx, conn_id, BoltAction::Begin) else {
                    break;
                };
                match reply {
                    BoltExecReply::OkUnit { .. } => {
                        tx_guard.tx_active = true;
                        streams.clear();
                        last_qid = None;
                        state = ConnState::TxReady;
                        if write_success(&mut writer, BTreeMap::new(), &mut scratch, true).is_err()
                        {
                            break;
                        }
                    }
                    BoltExecReply::Err { code, message } => {
                        state = ConnState::Failed { in_tx: false };
                        if write_failure(&mut writer, code, &message, &mut scratch).is_err() {
                            break;
                        }
                    }
                    BoltExecReply::OkQuery { .. } => break,
                }
            }

            (ConnState::Ready | ConnState::TxReady, MSG_RUN) => {
                let in_explicit_tx = matches!(state, ConnState::TxReady);
                let Some(query) = fields
                    .first()
                    .and_then(PackValue::as_str)
                    .map(str::to_owned)
                else {
                    state = ConnState::Failed {
                        in_tx: in_explicit_tx,
                    };
                    if write_failure(
                        &mut writer,
                        "Neo.ClientError.Request.Invalid",
                        "RUN message missing Cypher query string",
                        &mut scratch,
                    )
                    .is_err()
                    {
                        break;
                    }
                    continue;
                };

                let params_res = match fields.get(1) {
                    None | Some(PackValue::Null) => Ok(QueryParams::new()),
                    Some(PackValue::Map(m)) => pack_map_to_query_params(m),
                    Some(_) => Err(GraphError::InvalidArgument(
                        "RUN parameters must be a PackStream Map".to_owned(),
                    )),
                };
                let params = match params_res {
                    Ok(p) => p,
                    Err(err) => {
                        state = ConnState::Failed {
                            in_tx: in_explicit_tx,
                        };
                        if write_failure(
                            &mut writer,
                            map_graph_error_to_bolt_code(&err),
                            &err.to_string(),
                            &mut scratch,
                        )
                        .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                };

                let Ok(reply) = send_actor(
                    &actor_tx,
                    conn_id,
                    BoltAction::Run {
                        bolt_major: version.major,
                        query,
                        params,
                    },
                ) else {
                    break;
                };

                match reply {
                    BoltExecReply::OkQuery {
                        fields: cols,
                        rows,
                        stats,
                        query_type,
                    } => {
                        let qid = next_qid;
                        next_qid += 1;
                        let mut ok_meta = BTreeMap::new();
                        ok_meta.insert(
                            "fields".to_owned(),
                            PackValue::List(cols.iter().cloned().map(PackValue::String).collect()),
                        );
                        ok_meta.insert("t_first".to_owned(), PackValue::Int(0));
                        if in_explicit_tx {
                            ok_meta.insert("qid".to_owned(), PackValue::Int(qid));
                        }
                        streams.insert(
                            qid,
                            BufferedStream {
                                fields: cols,
                                rows: VecDeque::from(rows),
                                stats,
                                query_type,
                            },
                        );
                        last_qid = Some(qid);
                        if write_success(&mut writer, ok_meta, &mut scratch, true).is_err() {
                            break;
                        }
                    }
                    BoltExecReply::Err { code, message } => {
                        state = ConnState::Failed {
                            in_tx: in_explicit_tx,
                        };
                        if write_failure(&mut writer, code, &message, &mut scratch).is_err() {
                            break;
                        }
                    }
                    BoltExecReply::OkUnit { .. } => break,
                }
            }

            (ConnState::Ready | ConnState::TxReady, MSG_PULL | MSG_DISCARD) => {
                let is_pull = tag == MSG_PULL;
                let in_explicit_tx = matches!(state, ConnState::TxReady);
                let empty_map = BTreeMap::new();
                let extra = fields
                    .first()
                    .and_then(PackValue::as_map)
                    .unwrap_or(&empty_map);
                let n = extra.get("n").and_then(PackValue::as_i64).unwrap_or(-1);
                let requested_qid = extra.get("qid").and_then(PackValue::as_i64).unwrap_or(-1);
                let resolved_qid = if requested_qid < 0 {
                    last_qid
                } else {
                    Some(requested_qid)
                };

                let Some(qid) = resolved_qid else {
                    state = ConnState::Failed {
                        in_tx: in_explicit_tx,
                    };
                    if write_failure(
                        &mut writer,
                        "Neo.ClientError.Request.Invalid",
                        "No active query stream to PULL/DISCARD",
                        &mut scratch,
                    )
                    .is_err()
                    {
                        break;
                    }
                    continue;
                };

                let Some(stream_buf) = streams.get_mut(&qid) else {
                    state = ConnState::Failed {
                        in_tx: in_explicit_tx,
                    };
                    if write_failure(
                        &mut writer,
                        "Neo.ClientError.Request.Invalid",
                        &format!("Query stream qid={qid} is not open"),
                        &mut scratch,
                    )
                    .is_err()
                    {
                        break;
                    }
                    continue;
                };

                let take_count = if n < 0 {
                    stream_buf.rows.len()
                } else {
                    (n as usize).min(stream_buf.rows.len())
                };

                let mut io_failed = false;
                for _ in 0..take_count {
                    if let Some(row) = stream_buf.rows.pop_front() {
                        if is_pull
                            && write_bolt_message(
                                &mut writer,
                                MSG_RECORD,
                                vec![PackValue::List(row)],
                                &mut scratch,
                            )
                            .is_err()
                        {
                            io_failed = true;
                            break;
                        }
                    }
                }
                if io_failed {
                    break;
                }

                let has_more = !stream_buf.rows.is_empty();
                let mut ok_meta = BTreeMap::new();
                if has_more {
                    ok_meta.insert("has_more".to_owned(), PackValue::Bool(true));
                } else {
                    let _ = &stream_buf.fields;
                    let stats = stream_buf.stats.clone();
                    let query_type = stream_buf.query_type;
                    streams.remove(&qid);
                    if last_qid == Some(qid) {
                        last_qid = None;
                    }
                    ok_meta.insert("has_more".to_owned(), PackValue::Bool(false));
                    ok_meta.insert("t_last".to_owned(), PackValue::Int(0));
                    ok_meta.insert("type".to_owned(), PackValue::String(query_type.to_owned()));
                    ok_meta.insert("db".to_owned(), PackValue::String("neo4j".to_owned()));
                    let stats_map = stats_to_bolt_map(&stats);
                    if !stats_map.is_empty() {
                        ok_meta.insert("stats".to_owned(), PackValue::Map(stats_map));
                    }
                }

                if write_success(&mut writer, ok_meta, &mut scratch, true).is_err() {
                    break;
                }
            }

            (ConnState::TxReady, MSG_COMMIT) => {
                let Ok(reply) = send_actor(&actor_tx, conn_id, BoltAction::Commit) else {
                    break;
                };
                tx_guard.tx_active = false;
                streams.clear();
                last_qid = None;
                match reply {
                    BoltExecReply::OkUnit { bookmark } => {
                        state = ConnState::Ready;
                        let mut ok_meta = BTreeMap::new();
                        if let Some(bm) = bookmark {
                            ok_meta.insert("bookmark".to_owned(), PackValue::String(bm));
                        }
                        if write_success(&mut writer, ok_meta, &mut scratch, true).is_err() {
                            break;
                        }
                    }
                    BoltExecReply::Err { code, message } => {
                        state = ConnState::Failed { in_tx: false };
                        if write_failure(&mut writer, code, &message, &mut scratch).is_err() {
                            break;
                        }
                    }
                    BoltExecReply::OkQuery { .. } => break,
                }
            }

            (ConnState::TxReady, MSG_ROLLBACK) => {
                let Ok(reply) = send_actor(&actor_tx, conn_id, BoltAction::Rollback) else {
                    break;
                };
                tx_guard.tx_active = false;
                streams.clear();
                last_qid = None;
                match reply {
                    BoltExecReply::OkUnit { .. } => {
                        state = ConnState::Ready;
                        if write_success(&mut writer, BTreeMap::new(), &mut scratch, true).is_err()
                        {
                            break;
                        }
                    }
                    BoltExecReply::Err { code, message } => {
                        state = ConnState::Failed { in_tx: false };
                        if write_failure(&mut writer, code, &message, &mut scratch).is_err() {
                            break;
                        }
                    }
                    BoltExecReply::OkQuery { .. } => break,
                }
            }

            (ConnState::Ready | ConnState::TxReady, MSG_RESET) => {
                if tx_guard.tx_active {
                    let _ = send_actor(&actor_tx, conn_id, BoltAction::Rollback);
                    tx_guard.tx_active = false;
                }
                streams.clear();
                last_qid = None;
                state = ConnState::Ready;
                if write_success(&mut writer, BTreeMap::new(), &mut scratch, true).is_err() {
                    break;
                }
            }

            _ => {
                if tx_guard.tx_active {
                    let _ = send_actor(&actor_tx, conn_id, BoltAction::Rollback);
                    tx_guard.tx_active = false;
                }
                state = ConnState::Failed { in_tx: false };
                if write_failure(
                    &mut writer,
                    "Neo.ClientError.Request.Invalid",
                    &format!("Bolt message 0x{tag:02X} is invalid in state {state:?}"),
                    &mut scratch,
                )
                .is_err()
                {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_bolt_versions_and_auth_specs() {
        // Bolt 5.4..5.0 range in slot 0 picks (5, 4).
        let v = negotiate_bolt_version([[0, 4, 4, 5], [0, 0, 4, 4], [0, 0, 0, 0], [0, 0, 0, 0]]);
        assert_eq!(v, Some(BoltVersion { major: 5, minor: 4 }));

        // Bolt 4.4 only picks (4, 4).
        let v4 = negotiate_bolt_version([[0, 0, 4, 4], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]);
        assert_eq!(v4, Some(BoltVersion { major: 4, minor: 4 }));
        assert!(!v4
            .unwrap_or(BoltVersion { major: 5, minor: 4 })
            .uses_logon_message());

        // Unsupported version 2.0 returns None.
        assert_eq!(
            negotiate_bolt_version([[0, 0, 0, 2], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]),
            None
        );

        let none_auth = BoltAuth::parse("none").ok();
        assert_eq!(none_auth, Some(BoltAuth::None));
        let basic = BoltAuth::parse("neo4j/secret123").ok();
        assert_eq!(
            basic,
            Some(BoltAuth::Basic {
                username: "neo4j".to_owned(),
                password: "secret123".to_owned(),
            })
        );
        assert!(BoltAuth::parse("badformat").is_err());
    }
}
