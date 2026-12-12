//! Single-threaded, zero-lock HTTP/1.1 Keep-Alive server owning [`StudioApp`] directly by value.
//!
//! Connection sockets configure `TCP_NODELAY` and 64 KiB `BufReader`/`BufWriter` buffers so
//! responses flush in a single `write()` without Nagle / Delayed-ACK stalls, while request
//! execution runs sequentially on `&mut StudioApp` over an `mpsc` channel (zero `Arc`/`Mutex`/`RwLock`).

use crate::api::{HttpResponse, StudioApp};
use crate::bolt::{
    execute_bolt_action, handle_bolt_connection, BoltAction, BoltAuth, BoltDispatch, BoltExecReply,
};
use graph_core::{GraphError, Result};
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufRead, BufReader, BufWriter, ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Maximum permitted HTTP request payload size (8 MiB) to guard against oversized bodies.
const MAX_REQUEST_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Maximum permitted HTTP request header block size (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Socket read/write buffer size (64 KiB) so full JSON responses flush in a single syscall.
const IO_BUF_CAPACITY: usize = 64 * 1024;

/// Maximum idle wait between HTTP/1.1 Keep-Alive requests on a single TCP connection.
const KEEP_ALIVE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum number of concurrent TCP connection threads permitted at one time.
const MAX_CONCURRENT_CONNS: usize = 64;

/// Polling interval used by [`RunningStudioServer`] to observe graceful shutdown signals
/// without any `Arc`, `Mutex`, or `RwLock`.
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(crate) struct HttpDispatch {
    method: String,
    url: String,
    body: Vec<u8>,
    reply_tx: Sender<HttpResponse>,
}

pub(crate) enum ServerDispatch {
    Http(HttpDispatch),
    Bolt(BoltDispatch),
}

struct ActorRunner {
    app: StudioApp,
    bolt_tx_owner: Option<u64>,
    bolt_tx_seq: u64,
    deferred: VecDeque<ServerDispatch>,
}

impl ActorRunner {
    fn new(app: StudioApp) -> Self {
        Self {
            app,
            bolt_tx_owner: None,
            bolt_tx_seq: 0,
            deferred: VecDeque::new(),
        }
    }

    fn dispatch(&mut self, msg: ServerDispatch) {
        if let Some(owner) = self.bolt_tx_owner {
            let is_owner = matches!(&msg, ServerDispatch::Bolt(b) if b.conn_id == owner);
            if !is_owner {
                self.deferred.push_back(msg);
                return;
            }
        }
        self.execute_one(msg);
        while self.bolt_tx_owner.is_none() {
            let Some(next) = self.deferred.pop_front() else {
                break;
            };
            self.execute_one(next);
        }
    }

    fn execute_one(&mut self, msg: ServerDispatch) {
        match msg {
            ServerDispatch::Http(http) => {
                let resp = self.app.handle_request(&http.method, &http.url, &http.body);
                let _ = http.reply_tx.send(resp);
            }
            ServerDispatch::Bolt(bolt) => {
                let conn_id = bolt.conn_id;
                let action_is_begin = matches!(&bolt.action, BoltAction::Begin);
                let action_ends_tx = matches!(
                    &bolt.action,
                    BoltAction::Commit | BoltAction::Rollback | BoltAction::Disconnect
                );
                let reply = execute_bolt_action(&mut self.app, bolt.action, &mut self.bolt_tx_seq);
                if action_is_begin && matches!(reply, BoltExecReply::OkUnit { .. }) {
                    self.bolt_tx_owner = Some(conn_id);
                } else if action_ends_tx && self.bolt_tx_owner == Some(conn_id) {
                    self.bolt_tx_owner = None;
                }
                if let Some(reply_tx) = bolt.reply_tx {
                    let _ = reply_tx.send(reply);
                }
            }
        }
    }
}

struct ConnTokenGuard {
    tx: Sender<()>,
}

impl Drop for ConnTokenGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(());
    }
}

/// Embedded HTTP/1.1 Keep-Alive + optional Bolt v4.4/v5.x server owning [`StudioApp`] exclusively (zero locks).
pub struct StudioServer {
    listener: TcpListener,
    bolt_listener: Option<TcpListener>,
    bolt_auth: BoltAuth,
    app: StudioApp,
    local_addr: Option<SocketAddr>,
    bolt_addr: Option<SocketAddr>,
}

impl fmt::Debug for StudioServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StudioServer")
            .field("local_addr", &self.local_addr)
            .field("bolt_addr", &self.bolt_addr)
            .field("app", &self.app)
            .finish()
    }
}

impl StudioServer {
    /// Binds an HTTP-only `TcpListener` on `addr` (e.g., `"127.0.0.1:7475"` or `"127.0.0.1:0"`).
    pub fn bind(addr: &str, app: StudioApp) -> Result<Self> {
        let listener = TcpListener::bind(addr).map_err(|err| {
            GraphError::Execution(format!("failed to bind HTTP server on {addr}: {err}"))
        })?;
        let local_addr = listener.local_addr().ok();
        Ok(Self {
            listener,
            bolt_listener: None,
            bolt_auth: BoltAuth::None,
            app,
            local_addr,
            bolt_addr: None,
        })
    }

    /// Binds both the HTTP Keep-Alive listener (`http_addr`) and a Neo4j Bolt v4.4/v5.x listener (`bolt_addr`).
    pub fn bind_with_bolt(
        http_addr: &str,
        bolt_addr: &str,
        bolt_auth: BoltAuth,
        app: StudioApp,
    ) -> Result<Self> {
        let listener = TcpListener::bind(http_addr).map_err(|err| {
            GraphError::Execution(format!("failed to bind HTTP server on {http_addr}: {err}"))
        })?;
        let bolt_listener = TcpListener::bind(bolt_addr).map_err(|err| {
            GraphError::Execution(format!("failed to bind Bolt server on {bolt_addr}: {err}"))
        })?;
        let local_addr = listener.local_addr().ok();
        let resolved_bolt_addr = bolt_listener.local_addr().ok();
        Ok(Self {
            listener,
            bolt_listener: Some(bolt_listener),
            bolt_auth,
            app,
            local_addr,
            bolt_addr: resolved_bolt_addr,
        })
    }

    /// Returns the resolved local HTTP socket address (especially useful when bound to port `0`).
    #[inline]
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Returns the resolved local Bolt socket address if Bolt is enabled.
    #[inline]
    pub const fn bolt_addr(&self) -> Option<SocketAddr> {
        self.bolt_addr
    }

    /// Returns the `http://<ip>:<port>` base URL for this bound server, if IP-backed.
    pub fn base_url(&self) -> Option<String> {
        self.local_addr.map(|addr| format!("http://{addr}"))
    }

    /// Returns a shared reference to the owned [`StudioApp`].
    #[inline]
    pub const fn app(&self) -> &StudioApp {
        &self.app
    }

    /// Runs the single-threaded request loop synchronously until listeners close.
    pub fn serve_forever(self) -> Result<()> {
        let (req_tx, req_rx) = mpsc::channel::<ServerDispatch>();
        let (_accept_shutdown_tx, accept_shutdown_rx) = mpsc::channel::<()>();
        let (_bolt_shutdown_tx, bolt_shutdown_rx) = mpsc::channel::<()>();
        let listener = self.listener;

        let http_tx = req_tx.clone();
        let accept_handle = thread::Builder::new()
            .name("graph-studio-accept".to_owned())
            .spawn(move || run_accept_loop(listener, http_tx, accept_shutdown_rx))?;

        let bolt_accept_handle = match self.bolt_listener {
            Some(bolt_listener) => {
                let bolt_tx = req_tx.clone();
                let bolt_auth = self.bolt_auth;
                let bolt_addr_str = self
                    .bolt_addr
                    .map_or_else(|| "127.0.0.1:7687".to_owned(), |a| a.to_string());
                Some(
                    thread::Builder::new()
                        .name("graph-studio-bolt-accept".to_owned())
                        .spawn(move || {
                            run_bolt_accept_loop(
                                bolt_listener,
                                bolt_addr_str,
                                bolt_auth,
                                bolt_tx,
                                bolt_shutdown_rx,
                            )
                        })?,
                )
            }
            None => None,
        };
        drop(req_tx);

        let mut actor = ActorRunner::new(self.app);
        for msg in req_rx {
            actor.dispatch(msg);
        }

        let _ = accept_handle.join();
        if let Some(h) = bolt_accept_handle {
            let _ = h.join();
        }
        Ok(())
    }

    /// Spawns the server onto background threads for integration testing and embedded usage.
    ///
    /// Ownership of `TcpListener`(s) and `StudioApp` moves exclusively into worker threads;
    /// shutdown is coordinated purely via `mpsc` channels (zero `Arc`/`Mutex`/`RwLock`).
    pub fn spawn_in_background(self) -> Result<RunningStudioServer> {
        let local_addr = self.local_addr.ok_or_else(|| {
            GraphError::Execution("server did not expose an HTTP socket address".to_owned())
        })?;
        let (req_tx, req_rx) = mpsc::channel::<ServerDispatch>();
        let (accept_shutdown_tx, accept_shutdown_rx) = mpsc::channel::<()>();
        let (app_shutdown_tx, app_shutdown_rx) = mpsc::channel::<()>();

        let listener = self.listener;
        let http_req_tx = req_tx.clone();
        let accept_handle = thread::Builder::new()
            .name("graph-studio-accept".to_owned())
            .spawn(move || run_accept_loop(listener, http_req_tx, accept_shutdown_rx))?;

        let (bolt_shutdown_tx, bolt_accept_handle) = match self.bolt_listener {
            Some(bolt_listener) => {
                let (b_tx, b_rx) = mpsc::channel::<()>();
                let bolt_req_tx = req_tx.clone();
                let bolt_auth = self.bolt_auth;
                let bolt_addr_str = self
                    .bolt_addr
                    .map_or_else(|| "127.0.0.1:7687".to_owned(), |a| a.to_string());
                let handle = thread::Builder::new()
                    .name("graph-studio-bolt-accept".to_owned())
                    .spawn(move || {
                        run_bolt_accept_loop(
                            bolt_listener,
                            bolt_addr_str,
                            bolt_auth,
                            bolt_req_tx,
                            b_rx,
                        )
                    })?;
                (Some(b_tx), Some(handle))
            }
            None => (None, None),
        };
        drop(req_tx);

        let mut actor = ActorRunner::new(self.app);
        let app_handle = thread::Builder::new()
            .name("graph-studio-actor".to_owned())
            .spawn(move || loop {
                match app_shutdown_rx.try_recv() {
                    Ok(()) | Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => {}
                }

                match req_rx.recv_timeout(SHUTDOWN_POLL_INTERVAL) {
                    Ok(msg) => actor.dispatch(msg),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            })?;

        Ok(RunningStudioServer {
            local_addr,
            bolt_addr: self.bolt_addr,
            accept_shutdown_tx: Some(accept_shutdown_tx),
            bolt_shutdown_tx,
            app_shutdown_tx: Some(app_shutdown_tx),
            accept_handle: Some(accept_handle),
            bolt_accept_handle,
            app_handle: Some(app_handle),
        })
    }
}

/// Handle to a background [`StudioServer`] thread pair with clean RAII shutdown.
pub struct RunningStudioServer {
    local_addr: SocketAddr,
    bolt_addr: Option<SocketAddr>,
    accept_shutdown_tx: Option<Sender<()>>,
    bolt_shutdown_tx: Option<Sender<()>>,
    app_shutdown_tx: Option<Sender<()>>,
    accept_handle: Option<JoinHandle<()>>,
    bolt_accept_handle: Option<JoinHandle<()>>,
    app_handle: Option<JoinHandle<()>>,
}

impl fmt::Debug for RunningStudioServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningStudioServer")
            .field("local_addr", &self.local_addr)
            .field("bolt_addr", &self.bolt_addr)
            .finish()
    }
}

impl RunningStudioServer {
    /// Returns the bound HTTP `SocketAddr`.
    #[inline]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the bound Bolt `SocketAddr`, if Bolt is enabled.
    #[inline]
    pub const fn bolt_addr(&self) -> Option<SocketAddr> {
        self.bolt_addr
    }

    /// Returns the `http://<ip>:<port>` base URL.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Returns the `bolt://<ip>:<port>` URI if Bolt is enabled.
    pub fn bolt_url(&self) -> Option<String> {
        self.bolt_addr.map(|addr| format!("bolt://{addr}"))
    }

    /// Signals shutdown and joins the background server threads cleanly.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(tx) = self.accept_shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.bolt_shutdown_tx.take() {
            let _ = tx.send(());
        }
        // Wake `TcpListener::accept()` immediately with a best-effort local connect.
        let wake = |addr: SocketAddr| {
            let wake_addr = if addr.ip().is_unspecified() {
                SocketAddr::from(([127, 0, 0, 1], addr.port()))
            } else {
                addr
            };
            let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(50));
        };
        wake(self.local_addr);
        if let Some(b_addr) = self.bolt_addr {
            wake(b_addr);
        }

        if let Some(handle) = self.accept_handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.bolt_accept_handle.take() {
            let _ = handle.join();
        }
        if let Some(tx) = self.app_shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.app_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RunningStudioServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run_accept_loop(
    listener: TcpListener,
    req_tx: Sender<ServerDispatch>,
    shutdown_rx: Receiver<()>,
) {
    let (token_tx, token_rx) = mpsc::channel::<()>();
    for _ in 0..MAX_CONCURRENT_CONNS {
        let _ = token_tx.send(());
    }

    loop {
        if should_stop(&shutdown_rx) {
            break;
        }

        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };

        if should_stop(&shutdown_rx) {
            break;
        }

        // Wait for a connection slot while still observing shutdown signals.
        loop {
            match token_rx.recv_timeout(SHUTDOWN_POLL_INTERVAL) {
                Ok(()) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if should_stop(&shutdown_rx) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        let conn_req_tx = req_tx.clone();
        let conn_token_tx = token_tx.clone();
        if thread::Builder::new()
            .name("graph-studio-conn".to_owned())
            .spawn(move || {
                let _guard = ConnTokenGuard { tx: conn_token_tx };
                serve_connection(stream, conn_req_tx);
            })
            .is_err()
        {
            let _ = token_tx.send(());
        }
    }
}

static NEXT_BOLT_CONN_ID: AtomicU64 = AtomicU64::new(1);

fn run_bolt_accept_loop(
    listener: TcpListener,
    advertised_addr: String,
    auth: BoltAuth,
    req_tx: Sender<ServerDispatch>,
    shutdown_rx: Receiver<()>,
) {
    let (token_tx, token_rx) = mpsc::channel::<()>();
    for _ in 0..MAX_CONCURRENT_CONNS {
        let _ = token_tx.send(());
    }

    loop {
        if should_stop(&shutdown_rx) {
            break;
        }

        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };

        if should_stop(&shutdown_rx) {
            break;
        }

        loop {
            match token_rx.recv_timeout(SHUTDOWN_POLL_INTERVAL) {
                Ok(()) => break,
                Err(RecvTimeoutError::Timeout) => {
                    if should_stop(&shutdown_rx) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        let conn_id = NEXT_BOLT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        let conn_req_tx = req_tx.clone();
        let conn_token_tx = token_tx.clone();
        let conn_auth = auth.clone();
        let conn_addr = advertised_addr.clone();
        if thread::Builder::new()
            .name(format!("graph-studio-bolt-{conn_id}"))
            .spawn(move || {
                let _guard = ConnTokenGuard { tx: conn_token_tx };
                handle_bolt_connection(stream, conn_id, conn_addr, conn_auth, conn_req_tx);
            })
            .is_err()
        {
            let _ = token_tx.send(());
        }
    }
}

#[inline]
fn should_stop(shutdown_rx: &Receiver<()>) -> bool {
    matches!(
        shutdown_rx.try_recv(),
        Ok(()) | Err(TryRecvError::Disconnected)
    )
}

fn serve_connection(stream: TcpStream, req_tx: Sender<ServerDispatch>) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(KEEP_ALIVE_READ_TIMEOUT));

    let Ok(write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(IO_BUF_CAPACITY, stream);
    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, write_stream);
    let (reply_tx, reply_rx) = mpsc::channel::<HttpResponse>();
    let mut line_buf = Vec::<u8>::with_capacity(256);

    loop {
        let head = match read_http_head(&mut reader, &mut line_buf) {
            Ok(Some(h)) => h,
            Ok(None) => break,
            Err(HeadError::BadRequest(msg)) => {
                let _ =
                    write_http_response(&mut writer, &HttpResponse::error(400, msg), false, false);
                break;
            }
            Err(HeadError::Io) => break,
        };

        let keep_alive = head.keep_alive;
        if head.expect_continue {
            if head
                .content_length
                .is_some_and(|len| len > MAX_REQUEST_BODY_BYTES)
            {
                let _ = write_http_response(
                    &mut writer,
                    &HttpResponse::error(413, "request payload exceeds 8 MiB limit"),
                    false,
                    false,
                );
                break;
            }
            if writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
                || writer.flush().is_err()
            {
                break;
            }
        }

        let body = match read_http_body(&mut reader, head.content_length, head.is_chunked) {
            Ok(b) => b,
            Err(BodyError::TooLarge) => {
                let _ = write_http_response(
                    &mut writer,
                    &HttpResponse::error(413, "request payload exceeds 8 MiB limit"),
                    false,
                    false,
                );
                break;
            }
            Err(BodyError::BadRequest(msg)) => {
                let _ =
                    write_http_response(&mut writer, &HttpResponse::error(400, msg), false, false);
                break;
            }
            Err(BodyError::Io) => break,
        };

        let is_head = head.method.eq_ignore_ascii_case("HEAD");
        if req_tx
            .send(ServerDispatch::Http(HttpDispatch {
                method: head.method,
                url: head.url,
                body,
                reply_tx: reply_tx.clone(),
            }))
            .is_err()
        {
            break;
        }

        let Ok(response) = reply_rx.recv() else {
            break;
        };

        if write_http_response(&mut writer, &response, keep_alive, is_head).is_err() {
            break;
        }
        if !keep_alive {
            break;
        }
    }
}

struct ParsedHead {
    method: String,
    url: String,
    content_length: Option<usize>,
    is_chunked: bool,
    keep_alive: bool,
    expect_continue: bool,
}

enum HeadError {
    BadRequest(String),
    Io,
}

enum BodyError {
    TooLarge,
    BadRequest(String),
    Io,
}

fn read_http_head<R: BufRead>(
    reader: &mut R,
    line_buf: &mut Vec<u8>,
) -> std::result::Result<Option<ParsedHead>, HeadError> {
    let mut total_bytes: usize = 0;

    let first_bytes = read_header_line(reader, line_buf, &mut total_bytes, true)?;
    if first_bytes == 0 {
        return Ok(None);
    }

    let req_line = std::str::from_utf8(line_buf)
        .map_err(|_| HeadError::BadRequest("invalid UTF-8 in HTTP request line".to_owned()))?
        .trim_end_matches(['\r', '\n']);

    let mut parts = req_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HeadError::BadRequest("missing HTTP method".to_owned()))?
        .to_owned();
    let url = parts
        .next()
        .ok_or_else(|| HeadError::BadRequest("missing HTTP request target".to_owned()))?
        .to_owned();
    let version = parts
        .next()
        .ok_or_else(|| HeadError::BadRequest("missing HTTP version".to_owned()))?;
    if parts.next().is_some() {
        return Err(HeadError::BadRequest(
            "malformed HTTP request line".to_owned(),
        ));
    }

    let is_http_1_1 = if version.eq_ignore_ascii_case("HTTP/1.1") {
        true
    } else if version.eq_ignore_ascii_case("HTTP/1.0") {
        false
    } else {
        return Err(HeadError::BadRequest(format!(
            "unsupported HTTP version: {version}"
        )));
    };

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    let mut expect_continue = false;

    loop {
        line_buf.clear();
        let n = read_header_line(reader, line_buf, &mut total_bytes, false)?;
        if n == 0 {
            return Err(HeadError::Io);
        }
        let line = std::str::from_utf8(line_buf)
            .map_err(|_| HeadError::BadRequest("invalid UTF-8 in HTTP header".to_owned()))?
            .trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }

        let Some((name, raw_val)) = line.split_once(':') else {
            return Err(HeadError::BadRequest(
                "malformed HTTP header line".to_owned(),
            ));
        };
        let name = name.trim();
        let val = raw_val.trim();

        if name.eq_ignore_ascii_case("Content-Length") {
            let parsed = val.parse::<usize>().map_err(|_| {
                HeadError::BadRequest(format!("invalid Content-Length header: {val}"))
            })?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(HeadError::BadRequest(
                        "conflicting Content-Length headers".to_owned(),
                    ));
                }
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("Transfer-Encoding") {
            if val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        } else if name.eq_ignore_ascii_case("Connection") {
            for token in val.split(',') {
                let t = token.trim();
                if t.eq_ignore_ascii_case("close") {
                    conn_close = true;
                } else if t.eq_ignore_ascii_case("keep-alive") {
                    conn_keep_alive = true;
                }
            }
        } else if name.eq_ignore_ascii_case("Expect") && val.eq_ignore_ascii_case("100-continue") {
            expect_continue = true;
        }
    }

    let keep_alive = if is_http_1_1 {
        !conn_close
    } else {
        conn_keep_alive && !conn_close
    };

    Ok(Some(ParsedHead {
        method,
        url,
        content_length,
        is_chunked,
        keep_alive,
        expect_continue,
    }))
}

fn read_header_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    total_bytes: &mut usize,
    allow_eof: bool,
) -> std::result::Result<usize, HeadError> {
    buf.clear();
    let n = match reader.read_until(b'\n', buf) {
        Ok(n) => n,
        Err(err)
            if allow_eof
                && matches!(
                    err.kind(),
                    ErrorKind::WouldBlock
                        | ErrorKind::TimedOut
                        | ErrorKind::ConnectionReset
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof
                ) =>
        {
            return Ok(0);
        }
        Err(_) => return Err(HeadError::Io),
    };
    if n == 0 {
        return Ok(0);
    }
    *total_bytes = total_bytes.saturating_add(n);
    if *total_bytes > MAX_HEADER_BYTES {
        return Err(HeadError::BadRequest(
            "HTTP request headers exceed 64 KiB limit".to_owned(),
        ));
    }
    Ok(n)
}

fn read_http_body<R: BufRead>(
    reader: &mut R,
    content_length: Option<usize>,
    is_chunked: bool,
) -> std::result::Result<Vec<u8>, BodyError> {
    if is_chunked {
        return read_chunked_body(reader);
    }
    let Some(len) = content_length else {
        return Ok(Vec::new());
    };
    if len > MAX_REQUEST_BODY_BYTES {
        return Err(BodyError::TooLarge);
    }
    let mut body = vec![0_u8; len];
    reader.read_exact(&mut body).map_err(|_| BodyError::Io)?;
    Ok(body)
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> std::result::Result<Vec<u8>, BodyError> {
    let mut body = Vec::new();
    let mut line_buf = Vec::<u8>::with_capacity(64);

    loop {
        line_buf.clear();
        let n = reader
            .read_until(b'\n', &mut line_buf)
            .map_err(|_| BodyError::Io)?;
        if n == 0 {
            return Err(BodyError::Io);
        }
        let line = std::str::from_utf8(&line_buf)
            .map_err(|_| BodyError::BadRequest("invalid UTF-8 in chunk size line".to_owned()))?
            .trim_end_matches(['\r', '\n']);
        let hex_len = line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_len, 16)
            .map_err(|_| BodyError::BadRequest(format!("invalid chunk size: {hex_len}")))?;

        if chunk_size == 0 {
            loop {
                line_buf.clear();
                let tn = reader
                    .read_until(b'\n', &mut line_buf)
                    .map_err(|_| BodyError::Io)?;
                if tn == 0 {
                    break;
                }
                if line_buf == b"\r\n" || line_buf == b"\n" {
                    break;
                }
            }
            break;
        }

        if body.len().saturating_add(chunk_size) > MAX_REQUEST_BODY_BYTES {
            return Err(BodyError::TooLarge);
        }

        let start = body.len();
        body.resize(start + chunk_size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|_| BodyError::Io)?;

        let mut crlf = [0_u8; 2];
        reader.read_exact(&mut crlf).map_err(|_| BodyError::Io)?;
        if &crlf != b"\r\n" {
            return Err(BodyError::BadRequest(
                "missing CRLF after chunk payload".to_owned(),
            ));
        }
    }

    Ok(body)
}

fn write_http_response<W: Write>(
    writer: &mut W,
    response: &HttpResponse,
    keep_alive: bool,
    suppress_body: bool,
) -> io::Result<()> {
    let reason = status_reason(response.status);
    let conn_header = if keep_alive { "keep-alive" } else { "close" };
    write!(
        writer,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len(),
        conn_header
    )?;
    if response.no_cache {
        writer.write_all(b"Cache-Control: no-store\r\n")?;
    }
    writer.write_all(b"\r\n")?;
    if !suppress_body && !response.body.is_empty() {
        writer.write_all(&response.body)?;
    }
    writer.flush()
}

const fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "OK",
    }
}
