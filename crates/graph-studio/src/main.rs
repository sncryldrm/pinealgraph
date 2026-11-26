//! Embedded Web UI ("Rust Graph Studio") binary entrypoint for `rust-graph-db`.

use clap::Parser;
use graph_studio::{run_studio, CliArgs};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args = CliArgs::parse();
    match run_studio(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err}");
            ExitCode::FAILURE
        }
    }
}
