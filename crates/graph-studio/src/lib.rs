//! Library entrypoint for `graph-studio`, providing the zero-lock embedded HTTP server,
//! REST JSON API, Tech & Movies demo dataset seeder, and embedded offline Graph Studio Web UI.

pub mod api;
pub mod bolt;
pub mod cli;
pub mod demo;
pub mod server;

pub use api::{split_statements, HttpResponse, StudioApp};
pub use bolt::BoltAuth;
pub use cli::{CliArgs, FsyncArg};
pub use demo::{seed_demo_graph, SeedSummary};
pub use graph_core;
pub use graph_cypher;
pub use graph_engine;
pub use graph_storage;
pub use server::{RunningStudioServer, StudioServer};

use graph_core::{GraphStore, Result};

/// Opens the store, binds the embedded HTTP/1.1 Keep-Alive server, prints a startup banner, and
/// serves Graph Studio requests until interrupted.
pub fn run_studio(args: CliArgs) -> Result<()> {
    let storage_cfg = args.storage_config();
    let app = StudioApp::open(storage_cfg, args.baseline_path.clone(), args.seed_demo)?;

    let node_count = app.store().node_count();
    let edge_count = app.store().edge_count();
    let storage_desc = match &args.db {
        Some(path) => format!("WAL ({}, fsync={})", path.display(), args.fsync),
        None => "in-memory".to_owned(),
    };

    let bind_addr = args.bind_addr();
    let bolt_auth = args.resolve_bolt_auth()?;
    let server = if args.bolt_port > 0 {
        StudioServer::bind_with_bolt(&bind_addr, &args.bolt_bind_addr(), bolt_auth, app)?
    } else {
        StudioServer::bind(&bind_addr, app)?
    };
    let url = server
        .base_url()
        .unwrap_or_else(|| format!("http://{bind_addr}"));
    let bolt_url = server.bolt_addr().map(|a| format!("bolt://{a}"));

    println!("Rust Graph Studio v{}", env!("CARGO_PKG_VERSION"));
    println!("  URL:      {url}");
    if let Some(b_url) = bolt_url {
        println!("  Bolt:     {b_url}");
    }
    println!("  Storage:  {storage_desc}");
    println!("  Graph:    {node_count} nodes, {edge_count} edges");
    println!("  Baseline: {}", args.baseline_path.display());
    println!("Press Ctrl+C to stop.");

    server.serve_forever()
}
