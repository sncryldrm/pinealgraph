//! Reusable REPL session and non-interactive script execution logic over `InMemoryGraphStore`
//! and `QueryEngine`.

use crate::splitter::{
    analyze_buffer, has_non_comment_content, is_incomplete_statement_prefix, split_statements,
    strip_trailing_backslash,
};
use graph_core::{CompactionStats, GraphError, GraphStore, Result};
use graph_engine::{ExecutionStats, QueryEngine, QueryResult};
use graph_storage::{InMemoryGraphStore, StorageConfig, SyncMode};
use rustyline::error::ReadlineError;
use rustyline::DefaultEditor;
use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

/// Control-flow signal returned by [`ReplSession::handle_line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Keep reading subsequent lines from the REPL.
    Continue,
    /// Terminate the REPL cleanly (`:quit` or `:exit`).
    Exit,
}

/// Execution mode for non-interactive `--exec` scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecMode {
    /// Execute Cypher statements normally (inline `PROFILE` statements still display their profile).
    #[default]
    Execute,
    /// Print physical query plans without executing mutations (`--explain`).
    Explain,
    /// Execute Cypher statements with per-operator profiling enabled (`--profile`).
    Profile,
}

/// Output of a single executed Cypher query paired with its wall-clock duration.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryExecution {
    /// Tabular rows, column headers, and mutation counters.
    pub result: QueryResult,
    /// Wall-clock duration spent planning and executing the query.
    pub elapsed: Duration,
}

/// Formats the execution statistics and elapsed time summary line displayed after a query.
pub fn format_execution_summary(stats: &ExecutionStats, elapsed: Duration) -> String {
    let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
    if stats.is_empty() {
        format!("Time: {elapsed_ms:.2} ms")
    } else {
        format!(
            "Stats: nodes_created={}, edges_created={}, properties_set={}, labels_added={}, nodes_deleted={}, edges_deleted={} | Time: {elapsed_ms:.2} ms",
            stats.nodes_created,
            stats.edges_created,
            stats.properties_set,
            stats.labels_added,
            stats.nodes_deleted,
            stats.edges_deleted,
            elapsed_ms = elapsed_ms
        )
    }
}

fn write_query_execution<W: Write>(out: &mut W, exec: &QueryExecution) -> std::io::Result<()> {
    writeln!(out, "{}", exec.result.format_table())?;
    writeln!(
        out,
        "{}",
        format_execution_summary(&exec.result.stats, exec.elapsed)
    )?;
    if let Some(profile) = exec.result.profile_plan() {
        writeln!(out, "Profile:\n{profile}")?;
    }
    Ok(())
}

/// Stateful Cypher session owning an [`InMemoryGraphStore`], [`QueryEngine`], and multi-line
/// REPL input buffer.
#[derive(Debug)]
pub struct ReplSession {
    store: InMemoryGraphStore,
    engine: QueryEngine,
    pending_buffer: String,
}

impl Default for ReplSession {
    #[inline]
    fn default() -> Self {
        Self::in_memory()
    }
}

impl ReplSession {
    /// Creates an ephemeral in-memory REPL session without WAL persistence.
    pub fn in_memory() -> Self {
        Self {
            store: InMemoryGraphStore::new_in_memory(),
            engine: QueryEngine::new(),
            pending_buffer: String::new(),
        }
    }

    /// Opens a REPL session backed by the given [`StorageConfig`].
    pub fn open(config: StorageConfig) -> Result<Self> {
        let store = InMemoryGraphStore::open(config)?;
        Ok(Self::from_store(store))
    }

    /// Wraps an already-opened [`InMemoryGraphStore`] in a REPL session.
    pub fn from_store(store: InMemoryGraphStore) -> Self {
        Self {
            store,
            engine: QueryEngine::new(),
            pending_buffer: String::new(),
        }
    }

    /// Returns a shared reference to the underlying graph store.
    #[inline]
    pub const fn store(&self) -> &InMemoryGraphStore {
        &self.store
    }

    /// Returns a mutable reference to the underlying graph store.
    #[inline]
    pub fn store_mut(&mut self) -> &mut InMemoryGraphStore {
        &mut self.store
    }

    /// Returns a shared reference to the underlying Cypher [`QueryEngine`].
    #[inline]
    pub const fn engine(&self) -> &QueryEngine {
        &self.engine
    }

    /// Returns `true` when the REPL is currently accumulating a multi-line Cypher query.
    #[inline]
    pub fn is_continuation(&self) -> bool {
        !self.pending_buffer.is_empty()
    }

    /// Clears any unfinished multi-line query buffer (e.g., on Ctrl-C).
    #[inline]
    pub fn clear_pending(&mut self) {
        self.pending_buffer.clear();
    }

    /// Executes a single Cypher query and returns its [`QueryExecution`] (result + elapsed time).
    pub fn execute_cypher(&mut self, cypher: &str) -> Result<QueryExecution> {
        let start = Instant::now();
        let result = self.engine.execute(&mut self.store, cypher)?;
        let elapsed = start.elapsed();
        Ok(QueryExecution { result, elapsed })
    }

    /// Plans a single Cypher query and returns its formatted physical plan tree.
    pub fn explain_cypher(&self, cypher: &str) -> Result<String> {
        let plan = self.engine.explain(&self.store, cypher)?;
        Ok(plan.explain())
    }

    /// Executes a single Cypher query with per-operator profiling enabled and returns its
    /// [`QueryExecution`] (result with `profile` populated + elapsed time).
    pub fn profile_cypher(&mut self, cypher: &str) -> Result<QueryExecution> {
        let start = Instant::now();
        let result = self.engine.profile(&mut self.store, cypher)?;
        let elapsed = start.elapsed();
        Ok(QueryExecution { result, elapsed })
    }

    /// Creates a secondary property equality index on `(label, property)` through
    /// [`GraphStore::create_property_index`], persisting WAL tag `16` when WAL persistence is active.
    pub fn create_property_index(
        &mut self,
        label: impl AsRef<str>,
        property: impl AsRef<str>,
    ) -> Result<()> {
        GraphStore::create_property_index(&mut self.store, label.as_ref(), property.as_ref())
    }

    /// Compacts persistent WAL state into a minimal snapshot of live entities and persisted indexes.
    pub fn compact_wal(&mut self) -> Result<CompactionStats> {
        self.store.compact_wal()
    }

    /// Flushes and syncs any buffered WAL records to disk.
    pub fn flush(&mut self) -> Result<()> {
        self.store.flush()
    }

    /// Renders live store statistics, persistence path, and sync mode for `:stats`.
    pub fn format_stats(&self) -> String {
        let cfg = self.store.config();
        let (persistence, sync_mode) = match cfg.wal_path() {
            Some(path) => {
                let mode = match cfg.sync_mode() {
                    SyncMode::Fsync => "on (Fsync)",
                    SyncMode::Buffered => "off (Buffered)",
                };
                (path.display().to_string(), mode)
            }
            None => ("in-memory".to_owned(), "n/a (in-memory)"),
        };

        let exact_indexes = self.store.list_property_indexes().len();
        let range_indexes = self.store.list_range_indexes().len();
        let unique_constraints = self.store.list_unique_constraints().len();

        let mut stats = format!(
            "Nodes:       {}\nEdges:       {}\nIndexes:     {} exact, {} range\nConstraints: {} unique\nPersistence: {}\nSync mode:   {}",
            self.store.node_count(),
            self.store.edge_count(),
            exact_indexes,
            range_indexes,
            unique_constraints,
            persistence,
            sync_mode
        );
        if self.store.in_transaction() {
            stats.push_str("\nTransaction: active");
        }
        stats
    }

    /// Returns static help text covering supported Cypher syntax and REPL meta-commands.
    pub const fn help_text() -> &'static str {
        concat!(
            "Meta-commands:\n",
            "  :help                     Show supported Cypher syntax and meta-commands\n",
            "  :stats                    Show node/edge/index/constraint counts, persistence, and sync mode\n",
            "  :explain <CYPHER>         Print the optimized physical query plan\n",
            "  :profile <CYPHER>         Execute a query and print per-operator row/timing profile\n",
            "  :index <Label> <property> Create and persist a secondary property index\n",
            "  :compact                  Compact persistent WAL into a minimal live snapshot\n",
            "  :flush                    Flush buffered WAL records to disk\n",
            "  :quit | :exit             Flush WAL (if persistent) and exit\n",
            "\n",
            "Supported Cypher subset:\n",
            "  EXPLAIN / PROFILE         Inspect physical plan or profile actual rows & timings\n",
            "  CREATE / MERGE            Create or upsert nodes/edges (with ON CREATE/MATCH SET)\n",
            "  MATCH / OPTIONAL MATCH    Directed ->, <-, undirected -, var-length *m..n,\n",
            "                            shortestPath(...), allShortestPaths(...)\n",
            "  WHERE                     =, <>, <, <=, >, >=, =~, AND, OR, XOR, NOT, IS [NOT] NULL,\n",
            "                            IN, CONTAINS, STARTS WITH, ENDS WITH, EXISTS(...), n:Label\n",
            "  Subqueries                CALL { ... }, EXISTS { ... }, COUNT { ... }, COLLECT { ... }\n",
            "  WITH / UNWIND / UNION     Query pipelining, list expansion, UNION [ALL]\n",
            "  SET / REMOVE / DELETE     Update/remove properties & labels, [DETACH] DELETE\n",
            "  FOREACH                   List mutation loops: FOREACH (x IN list | ...)\n",
            "  CALL algo.*               CALL algo.pageRank | connectedComponents | dijkstra |\n",
            "                            triangleCount | degree | knn(...) [YIELD ... [WHERE ...]]\n",
            "  CALL db.*                 CALL db.stats | labels | relationshipTypes | indexes | constraints()\n",
            "  Transactions              BEGIN [TRANSACTION] | COMMIT [TRANSACTION] | ROLLBACK [TRANSACTION]\n",
            "  INDEX                     CREATE INDEX / CREATE RANGE INDEX / DROP [RANGE] INDEX\n",
            "                            FOR (n:Label) ON (n.prop)\n",
            "  CONSTRAINT                CREATE CONSTRAINT [IF NOT EXISTS] FOR (n:Label) REQUIRE n.prop IS UNIQUE\n",
            "                            DROP CONSTRAINT [IF EXISTS] FOR (n:Label) REQUIRE n.prop IS UNIQUE\n",
            "  SHOW                      SHOW INDEXES | SHOW CONSTRAINTS | SHOW LABELS | SHOW RELATIONSHIP TYPES\n",
            "  RETURN                    [DISTINCT] expr [AS alias], ORDER BY, SKIP, LIMIT,\n",
            "                            CASE, map projections, list comprehensions, reduce(...)\n",
            "  Aggs & Funcs              count, sum, avg, min, max, collect, stDev, percentileDisc/Cont,\n",
            "                            cosineSimilarity, euclideanDistance, dotProduct, id, labels, ...\n",
            "\n",
            "Multi-line input: end multi-line queries with ';' (or an empty line)."
        )
    }

    /// Executes (or explains, when `explain_only` is `true`) one or more semicolon-separated
    /// Cypher statements non-interactively, writing formatted output to `out`.
    pub fn exec_script<W: Write>(
        &mut self,
        script: &str,
        explain_only: bool,
        out: &mut W,
    ) -> Result<()> {
        let mode = if explain_only {
            ExecMode::Explain
        } else {
            ExecMode::Execute
        };
        self.exec_script_with_mode(script, mode, out)
    }

    /// Executes, explains, or profiles one or more semicolon-separated Cypher statements
    /// non-interactively according to `mode`, writing formatted output to `out`.
    pub fn exec_script_with_mode<W: Write>(
        &mut self,
        script: &str,
        mode: ExecMode,
        out: &mut W,
    ) -> Result<()> {
        let statements = split_statements(script);
        if statements.is_empty() {
            return Err(GraphError::Parse {
                line: 1,
                column: 1,
                message: "empty query".to_owned(),
            });
        }

        for (idx, stmt) in statements.iter().enumerate() {
            if idx > 0 {
                writeln!(out)?;
            }
            match mode {
                ExecMode::Explain => {
                    let plan = self.explain_cypher(stmt)?;
                    writeln!(out, "{plan}")?;
                }
                ExecMode::Execute => {
                    let exec = self.execute_cypher(stmt)?;
                    write_query_execution(out, &exec)?;
                }
                ExecMode::Profile => {
                    let exec = self.profile_cypher(stmt)?;
                    write_query_execution(out, &exec)?;
                }
            }
        }

        if mode != ExecMode::Explain {
            self.flush()?;
        }
        Ok(())
    }

    /// Processes a single input line in REPL mode, updating any pending multi-line buffer,
    /// dispatching meta-commands or Cypher statements, and writing output/errors to `out`/`err`.
    pub fn handle_line<W: Write, E: Write>(
        &mut self,
        line: &str,
        out: &mut W,
        err: &mut E,
    ) -> CommandOutcome {
        let trimmed = line.trim();

        if self.pending_buffer.is_empty() {
            if trimmed.is_empty() {
                return CommandOutcome::Continue;
            }
            if trimmed.starts_with(':') {
                return self.handle_meta_command(trimmed, out, err);
            }
            if !has_non_comment_content(trimmed) {
                return CommandOutcome::Continue;
            }

            let state = analyze_buffer(line);
            if state.ends_with_backslash {
                self.pending_buffer.push_str(strip_trailing_backslash(line));
                return CommandOutcome::Continue;
            }
            if state.needs_continuation() {
                self.pending_buffer.push_str(line);
                return CommandOutcome::Continue;
            }
            if state.ends_with_semicolon {
                self.execute_input_chunk(line, out, err);
                return CommandOutcome::Continue;
            }
            if is_incomplete_statement_prefix(line) {
                self.pending_buffer.push_str(line);
                return CommandOutcome::Continue;
            }

            self.execute_input_chunk(line, out, err);
            return CommandOutcome::Continue;
        }

        // Currently accumulating a multi-line Cypher query.
        if trimmed.is_empty() {
            let chunk = std::mem::take(&mut self.pending_buffer);
            if has_non_comment_content(&chunk) {
                self.execute_input_chunk(&chunk, out, err);
            }
            return CommandOutcome::Continue;
        }

        let current_state = analyze_buffer(&self.pending_buffer);
        if trimmed.starts_with(':')
            && !current_state.unclosed_string
            && !current_state.unclosed_block_comment
        {
            let chunk = std::mem::take(&mut self.pending_buffer);
            if has_non_comment_content(&chunk) {
                self.execute_input_chunk(&chunk, out, err);
            }
            return self.handle_meta_command(trimmed, out, err);
        }

        self.pending_buffer.push('\n');
        let line_state = analyze_buffer(line);
        if line_state.ends_with_backslash {
            self.pending_buffer.push_str(strip_trailing_backslash(line));
            return CommandOutcome::Continue;
        }

        self.pending_buffer.push_str(line);
        let combined_state = analyze_buffer(&self.pending_buffer);
        if combined_state.ends_with_semicolon && !combined_state.needs_continuation() {
            let chunk = std::mem::take(&mut self.pending_buffer);
            self.execute_input_chunk(&chunk, out, err);
        }

        CommandOutcome::Continue
    }

    /// Executes any remaining buffered multi-line input at EOF and flushes WAL persistence.
    pub fn finish_input<W: Write, E: Write>(&mut self, out: &mut W, err: &mut E) {
        if !self.pending_buffer.is_empty() {
            let chunk = std::mem::take(&mut self.pending_buffer);
            if has_non_comment_content(&chunk) {
                self.execute_input_chunk(&chunk, out, err);
            }
        }
        if let Err(flush_err) = self.flush() {
            let _ = writeln!(err, "Error: {flush_err}");
        }
    }

    /// Runs a non-TTY / piped line-by-line REPL loop over `reader`.
    pub fn run_reader<R: BufRead, W: Write, E: Write>(
        &mut self,
        mut reader: R,
        out: &mut W,
        err: &mut E,
    ) -> std::io::Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let bytes = reader.read_line(&mut line)?;
            if bytes == 0 {
                self.finish_input(out, err);
                break;
            }
            let trimmed_newline = line.trim_end_matches(['\r', '\n']);
            if self.handle_line(trimmed_newline, out, err) == CommandOutcome::Exit {
                break;
            }
        }
        Ok(())
    }

    /// Runs the interactive TTY REPL powered by `rustyline::DefaultEditor`.
    pub fn run_interactive_tty<W: Write, E: Write>(
        &mut self,
        out: &mut W,
        err: &mut E,
    ) -> Result<()> {
        let mut rl = DefaultEditor::new().map_err(|e| {
            GraphError::Execution(format!("failed to initialize interactive line editor: {e}"))
        })?;

        let _ = writeln!(
            out,
            "rust-graph-db {} — interactive Cypher REPL (type :help for commands, :quit to exit)",
            env!("CARGO_PKG_VERSION")
        );
        if let Some(path) = self.store.config().wal_path() {
            let mode = match self.store.config().sync_mode() {
                SyncMode::Fsync => "on",
                SyncMode::Buffered => "off",
            };
            let _ = writeln!(
                out,
                "WAL: {} (fsync={}, {} nodes, {} edges)",
                path.display(),
                mode,
                self.store.node_count(),
                self.store.edge_count()
            );
        } else {
            let _ = writeln!(out, "Mode: in-memory (ephemeral; pass --db <PATH> for WAL)");
        }

        loop {
            let prompt = if self.is_continuation() {
                "   ...> "
            } else {
                "cypher> "
            };
            match rl.readline(prompt) {
                Ok(line) => {
                    if !line.trim().is_empty() {
                        let _ = rl.add_history_entry(line.as_str());
                    }
                    if self.handle_line(&line, out, err) == CommandOutcome::Exit {
                        break;
                    }
                }
                Err(ReadlineError::Interrupted) => {
                    if self.is_continuation() {
                        self.clear_pending();
                        let _ = writeln!(err, "Query input cleared.");
                    } else {
                        let _ = writeln!(err, "^C (use :quit or Ctrl-D to exit)");
                    }
                }
                Err(ReadlineError::Eof) => {
                    self.finish_input(out, err);
                    break;
                }
                Err(read_err) => {
                    let _ = writeln!(err, "Error reading input: {read_err}");
                    self.finish_input(out, err);
                    break;
                }
            }
        }

        Ok(())
    }

    fn execute_input_chunk<W: Write, E: Write>(&mut self, chunk: &str, out: &mut W, err: &mut E) {
        let statements = split_statements(chunk);
        if statements.is_empty() {
            return;
        }
        for stmt in statements {
            match self.execute_cypher(&stmt) {
                Ok(exec) => {
                    let _ = write_query_execution(out, &exec);
                }
                Err(query_err) => {
                    let _ = writeln!(err, "Error: {query_err}");
                }
            }
        }
    }

    fn handle_meta_command<W: Write, E: Write>(
        &mut self,
        trimmed: &str,
        out: &mut W,
        err: &mut E,
    ) -> CommandOutcome {
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let raw_cmd = parts.next().unwrap_or("");
        let cmd_clean = raw_cmd.trim_end_matches(';').to_ascii_lowercase();
        let rest = parts.next().map(str::trim).unwrap_or("");

        match cmd_clean.as_str() {
            ":help" => {
                let _ = writeln!(out, "{}", Self::help_text());
                CommandOutcome::Continue
            }
            ":stats" => {
                let _ = writeln!(out, "{}", self.format_stats());
                CommandOutcome::Continue
            }
            ":explain" => {
                if rest.is_empty() {
                    let _ = writeln!(err, "Error: usage: :explain <CYPHER>");
                    return CommandOutcome::Continue;
                }
                match self.explain_cypher(rest) {
                    Ok(plan) => {
                        let _ = writeln!(out, "{plan}");
                    }
                    Err(plan_err) => {
                        let _ = writeln!(err, "Error: {plan_err}");
                    }
                }
                CommandOutcome::Continue
            }
            ":profile" => {
                if rest.is_empty() {
                    let _ = writeln!(err, "Error: usage: :profile <CYPHER>");
                    return CommandOutcome::Continue;
                }
                match self.profile_cypher(rest) {
                    Ok(exec) => {
                        let _ = write_query_execution(out, &exec);
                    }
                    Err(prof_err) => {
                        let _ = writeln!(err, "Error: {prof_err}");
                    }
                }
                CommandOutcome::Continue
            }
            ":index" => {
                let clean_rest = rest.trim_end_matches(';').trim();
                let args: Vec<&str> = clean_rest.split_whitespace().collect();
                if args.len() != 2 {
                    let _ = writeln!(err, "Error: usage: :index <Label> <property>");
                    return CommandOutcome::Continue;
                }
                let label = args[0];
                let property = args[1];
                match self.create_property_index(label, property) {
                    Ok(()) => {
                        let _ = writeln!(out, "Created property index on :{label}({property})");
                    }
                    Err(index_err) => {
                        let _ = writeln!(err, "Error: {index_err}");
                    }
                }
                CommandOutcome::Continue
            }
            ":compact" => {
                match self.compact_wal() {
                    Ok(stats) => {
                        if self.store.config().wal_path().is_some() {
                            let _ = writeln!(
                                out,
                                "WAL compacted: {} B -> {} B (live: {} nodes, {} edges, {} indexes)",
                                stats.bytes_before,
                                stats.bytes_after,
                                stats.live_nodes,
                                stats.live_edges,
                                stats.persisted_indexes
                            );
                        } else {
                            let _ = writeln!(
                                out,
                                "In-memory store (ephemeral; no WAL to compact — live: {} nodes, {} edges, {} indexes).",
                                stats.live_nodes,
                                stats.live_edges,
                                stats.persisted_indexes
                            );
                        }
                    }
                    Err(compact_err) => {
                        let _ = writeln!(err, "Error: {compact_err}");
                    }
                }
                CommandOutcome::Continue
            }
            ":flush" => {
                match self.flush() {
                    Ok(()) => {
                        if let Some(path) = self.store.config().wal_path() {
                            let _ = writeln!(out, "WAL flushed to {}.", path.display());
                        } else {
                            let _ = writeln!(out, "In-memory store (nothing to flush).");
                        }
                    }
                    Err(flush_err) => {
                        let _ = writeln!(err, "Error: {flush_err}");
                    }
                }
                CommandOutcome::Continue
            }
            ":quit" | ":exit" => {
                if let Err(flush_err) = self.flush() {
                    let _ = writeln!(err, "Error: {flush_err}");
                }
                CommandOutcome::Exit
            }
            _ => {
                let _ = writeln!(
                    err,
                    "Error: unknown meta-command '{raw_cmd}'. Type :help for available commands."
                );
                CommandOutcome::Continue
            }
        }
    }
}
