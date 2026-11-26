//! Single-threaded, zero-lock `tiny_http` server owning [`StudioApp`] directly by value.

use crate::api::{HttpResponse, StudioApp};
use graph_core::{GraphError, Result};
use std::fmt;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tiny_http::{Header, Request, Response, Server, StatusCode};

/// Maximum permitted HTTP request payload size (4 MiB) to guard against accidental huge bodies.
const MAX_REQUEST_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// Polling interval used only by [`RunningStudioServer`] to observe graceful shutdown signals
/// without any `Arc`, `Mutex`, or `RwLock`.
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Embedded HTTP server owning both `tiny_http::Server` and [`StudioApp`] exclusively (zero locks).
pub struct StudioServer {
    server: Server,
    app: StudioApp,
    local_addr: Option<SocketAddr>,
}

impl fmt::Debug for StudioServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StudioServer")
            .field("local_addr", &self.local_addr)
            .field("app", &self.app)
            .finish()
    }
}

impl StudioServer {
    /// Binds a `tiny_http::Server` on `addr` (e.g., `"127.0.0.1:7475"` or `"127.0.0.1:0"`).
    pub fn bind(addr: &str, app: StudioApp) -> Result<Self> {
        let server = Server::http(addr)
            .map_err(|err| GraphError::Execution(format!("failed to bind HTTP server on {addr}: {err}")))?;
        let local_addr = server.server_addr().to_ip();
        Ok(Self {
            server,
            app,
            local_addr,
        })
    }

    /// Returns the resolved local socket address (especially useful when bound to port `0`).
    #[inline]
    pub const fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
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

    /// Runs the single-threaded request loop synchronously until the listener closes.
    pub fn serve_forever(mut self) -> Result<()> {
        for request in self.server.incoming_requests() {
            handle_tiny_http_request(&mut self.app, request);
        }
        Ok(())
    }

    /// Spawns the server loop onto a dedicated background thread for integration testing.
    ///
    /// Ownership of both `Server` and `StudioApp` moves exclusively into the worker thread;
    /// shutdown is coordinated purely via an `mpsc` channel (zero `Arc`/`Mutex`/`RwLock`).
    pub fn spawn_in_background(self) -> Result<RunningStudioServer> {
        let local_addr = self.local_addr.ok_or_else(|| {
            GraphError::Execution("server did not expose a TCP socket address".to_owned())
        })?;
        let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
        let server = self.server;
        let mut app = self.app;

        let handle = thread::Builder::new()
            .name("graph-studio-http".to_owned())
            .spawn(move || loop {
                match shutdown_rx.try_recv() {
                    Ok(()) | Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => {}
                }

                match server.recv_timeout(SHUTDOWN_POLL_INTERVAL) {
                    Ok(Some(request)) => handle_tiny_http_request(&mut app, request),
                    Ok(None) => {}
                    Err(_) => break,
                }
            })?;

        Ok(RunningStudioServer {
            local_addr,
            shutdown_tx: Some(shutdown_tx),
            handle: Some(handle),
        })
    }
}

/// Handle to a background [`StudioServer`] thread with clean RAII shutdown.
pub struct RunningStudioServer {
    local_addr: SocketAddr,
    shutdown_tx: Option<Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl fmt::Debug for RunningStudioServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningStudioServer")
            .field("local_addr", &self.local_addr)
            .finish()
    }
}

impl RunningStudioServer {
    /// Returns the bound `SocketAddr`.
    #[inline]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the `http://<ip>:<port>` base URL.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Signals shutdown and joins the background server thread cleanly.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RunningStudioServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn handle_tiny_http_request(app: &mut StudioApp, mut request: Request) {
    let method = request.method().as_str().to_owned();
    let url = request.url().to_owned();

    let mut body = Vec::new();
    let read_res = request
        .as_reader()
        .take(MAX_REQUEST_BODY_BYTES + 1)
        .read_to_end(&mut body);

    let response = match read_res {
        Ok(n) if (n as u64) > MAX_REQUEST_BODY_BYTES => {
            HttpResponse::error(413, "request payload exceeds 4 MiB limit")
        }
        Ok(_) => app.handle_request(&method, &url, &body),
        Err(err) => HttpResponse::error(400, format!("failed to read request body: {err}")),
    };

    let mut tiny_resp =
        Response::from_data(response.body).with_status_code(StatusCode(response.status));

    if let Ok(header) = Header::from_bytes(&b"Content-Type"[..], response.content_type.as_bytes()) {
        tiny_resp = tiny_resp.with_header(header);
    }

    if response.no_cache {
        if let Ok(header) = Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]) {
            tiny_resp = tiny_resp.with_header(header);
        }
    }

    let _ = request.respond(tiny_resp);
}
