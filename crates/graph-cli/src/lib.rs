//! Library entrypoint for `graph-cli`, exposing CLI argument parsing, statement splitting,
//! and the reusable Cypher REPL/script session.

pub mod cli;
pub mod session;
pub mod splitter;

pub use cli::{CliArgs, FsyncArg};
pub use graph_core;
pub use graph_cypher;
pub use graph_engine;
pub use graph_storage;
pub use session::{
    format_execution_summary, CommandOutcome, ExecMode, QueryExecution, ReplSession,
};
pub use splitter::{
    analyze_buffer, is_incomplete_statement_prefix, split_statements, BufferState,
};

use graph_core::Result;
use std::io::{self, BufRead, IsTerminal, Write};

fn exec_mode_for(args: &CliArgs) -> ExecMode {
    if args.explain {
        ExecMode::Explain
    } else if args.profile {
        ExecMode::Profile
    } else {
        ExecMode::Execute
    }
}

/// Executes `graph-cli` using standard I/O streams (`stdin`, `stdout`, `stderr`).
pub fn run_cli(args: CliArgs) -> Result<()> {
    let mut session = ReplSession::open(args.storage_config())?;
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();

    if let Some(script) = args.exec.as_deref() {
        let mode = exec_mode_for(&args);
        let outcome = session.exec_script_with_mode(script, mode, &mut stdout);
        if outcome.is_err() && mode != ExecMode::Explain {
            let _ = session.flush();
        }
        return outcome;
    }

    if io::stdin().is_terminal() {
        session.run_interactive_tty(&mut stdout, &mut stderr)?;
    } else {
        let stdin = io::stdin().lock();
        session.run_reader(stdin, &mut stdout, &mut stderr)?;
    }

    Ok(())
}

/// Executes `graph-cli` in non-TTY / piped mode against caller-supplied I/O streams.
///
/// Useful for deterministic in-process integration testing without spawning a subprocess.
pub fn run_cli_with_io<R: BufRead, W: Write, E: Write>(
    args: CliArgs,
    reader: R,
    out: &mut W,
    err: &mut E,
) -> Result<()> {
    let mut session = ReplSession::open(args.storage_config())?;

    if let Some(script) = args.exec.as_deref() {
        let mode = exec_mode_for(&args);
        let outcome = session.exec_script_with_mode(script, mode, out);
        if outcome.is_err() && mode != ExecMode::Explain {
            let _ = session.flush();
        }
        return outcome;
    }

    session.run_reader(reader, out, err)?;
    Ok(())
}
