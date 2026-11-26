//! Interactive Cypher REPL and CLI binary entrypoint for `rust-graph-db`.

use clap::Parser;
use graph_cli::{run_cli, CliArgs};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = CliArgs::parse();
    match run_cli(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}
