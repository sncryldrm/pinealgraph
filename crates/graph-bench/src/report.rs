//! Baseline JSON persistence (`benchmarks/baseline.json`) and formatted Markdown
//! log generation (`benchmarks/BENCHMARK_LOG.md`).

use crate::hardware::HardwareInfo;
use crate::neo4j::{Neo4jStatus, NEO4J_REPRO_COMMAND};
use crate::rust_http::{RustHttpStatus, DOCKER_COMPARE_REPRO_COMMAND};
use crate::stats::{
    compare_with_threshold, DeltaComparison, GateStatus, MetricSummary, REGRESSION_THRESHOLD_PCT,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;

/// Current schema version for `benchmarks/baseline.json`.
pub const BASELINE_SCHEMA_VERSION: u32 = 1;

/// Machine-readable baseline snapshot persisted at `benchmarks/baseline.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BaselineFile {
    /// Schema format version.
    pub schema_version: u32,
    /// UTC timestamp (RFC 3339) when this baseline was recorded.
    pub recorded_at_utc: String,
    /// Scale preset key (`"full"` or `"quick"`).
    pub scale: String,
    /// Hardware inventory of the host that recorded this baseline.
    pub hardware: HardwareInfo,
    /// Approved `rust-graph-db` metrics keyed by stable scenario ID.
    pub scenarios: BTreeMap<String, MetricSummary>,
}

/// Decision on whether `benchmarks/baseline.json` should be written after a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaselineSaveDecision {
    /// Safe to write/update `baseline.json`.
    Save,
    /// Preserve the existing baseline file, with a human-readable explanation.
    Skip(String),
}

/// Raw measurement record for a single benchmark scenario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScenarioRecord {
    /// Stable scenario identifier (e.g., `"write_batch_nodes_10k"`).
    pub id: String,
    /// Human-readable scenario name for tables.
    pub name: String,
    /// Logical scenario group (`"Writes"`, `"Updates & Deletes"`, `"Traversal & Query"`, `"Cypher Advanced"`, `"Graph Algorithms"`, `"WAL Durability"`).
    pub category: String,
    /// Unit descriptor for latency samples (e.g., `"op"`, `"batch"`).
    pub unit_label: String,
    /// Local `rust-graph-db` (in-process) measurement summary.
    pub rust_db: MetricSummary,
    /// Optional containerized `rust-graph-db` (Docker HTTP `POST /api/query`, durable WAL `fsync=on`) measurement summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_docker_http: Option<MetricSummary>,
    /// Optional note for the Docker HTTP column (e.g., `"N/A (embedded WAL)"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_docker_http_note: Option<String>,
    /// Optional Neo4j 5 CE (HTTP client-server) measurement summary.
    pub neo4j: Option<MetricSummary>,
    /// Optional note for the Neo4j column (e.g., `"N/A (embedded WAL)"`).
    pub neo4j_note: Option<String>,
}

/// Scenario record enriched with baseline delta and regression gate evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluatedScenario {
    /// Underlying measurement record.
    pub record: ScenarioRecord,
    /// Regression gate status (`Pass`, `Improved`, `Regression`, `NewBaseline`).
    pub gate: GateStatus,
    /// Detailed delta relative to prior baseline, if one existed.
    pub delta: Option<DeltaComparison>,
}

/// Complete formatted benchmark run report.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchmarkReport {
    /// UTC timestamp (RFC 3339).
    pub timestamp_utc: String,
    /// Human-readable run preset label.
    pub run_label: String,
    /// Host hardware inventory.
    pub hardware: HardwareInfo,
    /// Neo4j availability / skip status.
    pub neo4j_status: Neo4jStatus,
    /// Containerized `rust-graph-db` Docker HTTP availability / skip status.
    pub rust_http_status: RustHttpStatus,
    /// Optional note explaining baseline comparison handling (e.g., scale mismatch).
    pub baseline_note: Option<String>,
    /// Evaluated scenario rows in deterministic display order.
    pub scenarios: Vec<EvaluatedScenario>,
    /// Configured regression gate threshold percentage (default `5.0`).
    pub regression_threshold_pct: f64,
}

impl BenchmarkReport {
    /// Returns the number of scenarios that triggered `GateStatus::Regression`.
    pub fn regression_count(&self) -> usize {
        self.scenarios
            .iter()
            .filter(|s| s.gate == GateStatus::Regression)
            .count()
    }

    /// Returns `true` if at least one scenario failed the regression gate.
    pub fn has_regressions(&self) -> bool {
        self.regression_count() > 0
    }

    /// Converts the local `rust-graph-db` metrics from this report into a [`BaselineFile`].
    pub fn to_baseline(&self, scale_key: impl Into<String>) -> BaselineFile {
        let mut map = BTreeMap::new();
        for item in &self.scenarios {
            map.insert(item.record.id.clone(), item.record.rust_db.clone());
        }
        BaselineFile {
            schema_version: BASELINE_SCHEMA_VERSION,
            recorded_at_utc: self.timestamp_utc.clone(),
            scale: scale_key.into(),
            hardware: self.hardware.clone(),
            scenarios: map,
        }
    }

    /// Renders a dated Markdown section ready to append to `benchmarks/BENCHMARK_LOG.md`.
    pub fn render_markdown_section(&self) -> String {
        let mut out = String::new();

        let _ = writeln!(out, "## Run — {} ({})", self.timestamp_utc, self.run_label);
        let _ = writeln!(out);
        let _ = writeln!(out, "- **Hardware:** {}", self.hardware.summary_line());

        match &self.neo4j_status {
            Neo4jStatus::Available { url, version } => {
                let ver = version.as_deref().unwrap_or("5-community");
                let _ = writeln!(
                    out,
                    "- **Neo4j 5 CE Status:** Available (`Neo4j {ver}` at `{url}`, HTTP `/db/neo4j/tx/commit`)"
                );
            }
            Neo4jStatus::Skipped { reason } => {
                let _ = writeln!(out, "- **Neo4j 5 CE Status:** `SKIPPED` ({reason})");
                let _ = writeln!(out, "- **Reproduce with Neo4j:** `{NEO4J_REPRO_COMMAND}`");
            }
            Neo4jStatus::NotRequested => {
                let _ = writeln!(
                    out,
                    "- **Neo4j 5 CE Status:** Not requested (local baseline run; pass `--compare-neo4j` to compare)"
                );
            }
        }

        match &self.rust_http_status {
            RustHttpStatus::Available {
                url,
                version,
                sync_mode,
                transactional_batches,
            } => {
                let ver = version.as_deref().unwrap_or("0.1.0");
                let wal_mode = sync_mode.as_deref().unwrap_or("fsync");
                let tx_label = if *transactional_batches {
                    "BEGIN/COMMIT"
                } else {
                    "per-statement"
                };
                let _ = writeln!(
                    out,
                    "- **rust-graph-db (Docker HTTP) Status:** Available (`graph-studio {ver}` at `{url}`, HTTP `/api/query`, WAL `{wal_mode}`, batches `{tx_label}`)"
                );
            }
            RustHttpStatus::Skipped { reason } => {
                let _ = writeln!(
                    out,
                    "- **rust-graph-db (Docker HTTP) Status:** `SKIPPED` ({reason})"
                );
                let _ = writeln!(
                    out,
                    "- **Reproduce 3-Way Docker Comparison:** `{DOCKER_COMPARE_REPRO_COMMAND}`"
                );
            }
            RustHttpStatus::NotRequested => {}
        }

        if let Some(note) = &self.baseline_note {
            let _ = writeln!(out, "- **Baseline Note:** {note}");
        }

        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Category | Scenario | rust-graph-db (in-process) ops/s | rust-graph-db p50 / p95 / p99 (µs) | Neo4j 5 CE (HTTP client-server) ops/s | Neo4j p50 / p95 / p99 (µs) | vs Baseline (lat / tput) | Gate |"
        );
        let _ = writeln!(out, "|---|---|---:|---:|---:|---:|---:|---|");

        for eval in &self.scenarios {
            let r = &eval.record;
            let rust_ops = format_ops(r.rust_db.ops_per_sec);
            let rust_lat = format_percentiles(&r.rust_db);

            let (neo_ops, neo_lat) = match (&r.neo4j, &r.neo4j_note) {
                (Some(n), _) => (format_ops(n.ops_per_sec), format_percentiles(n)),
                (None, Some(note)) => (note.clone(), "-".to_owned()),
                (None, None) => match &self.neo4j_status {
                    Neo4jStatus::Skipped { .. } => ("SKIPPED".to_owned(), "-".to_owned()),
                    Neo4jStatus::NotRequested => ("-".to_owned(), "-".to_owned()),
                    Neo4jStatus::Available { .. } => ("N/A".to_owned(), "-".to_owned()),
                },
            };

            let delta_str = match &eval.delta {
                Some(d) => format!(
                    "{:+.2}% / {:+.2}%",
                    d.latency_delta_pct, d.throughput_delta_pct
                ),
                None => "new baseline".to_owned(),
            };

            let gate_str = match eval.gate {
                GateStatus::Regression => "**REGRESSION**",
                other => other.as_str(),
            };

            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} | {} | {} | {} |",
                r.category, r.name, rust_ops, rust_lat, neo_ops, neo_lat, delta_str, gate_str
            );
        }

        let pass_cnt = self
            .scenarios
            .iter()
            .filter(|s| s.gate == GateStatus::Pass)
            .count();
        let improved_cnt = self
            .scenarios
            .iter()
            .filter(|s| s.gate == GateStatus::Improved)
            .count();
        let reg_cnt = self.regression_count();
        let new_cnt = self
            .scenarios
            .iter()
            .filter(|s| s.gate == GateStatus::NewBaseline)
            .count();

        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "**Regression Gate Summary (±{:.1}% threshold):** `{} PASS`, `{} IMPROVED`, `{} REGRESSION`, `{} NEW BASELINE`.",
            self.regression_threshold_pct, pass_cnt, improved_cnt, reg_cnt, new_cnt
        );
        if reg_cnt > 0 {
            let _ = writeln!(
                out,
                "> [!WARNING] {reg_cnt} scenario(s) exceeded the >{:.1}% regression gate. Investigate or document explicit engineering rationale before merging.",
                self.regression_threshold_pct
            );
        }

        if self.rust_http_status != RustHttpStatus::NotRequested {
            self.render_three_way_table(&mut out);
        }

        let _ = writeln!(out);
        if self.rust_http_status != RustHttpStatus::NotRequested {
            let _ = writeln!(
                out,
                "_Architectural fairness note: The 3-way table separates all three execution paths — (1) `rust-graph-db` embedded in-process directly over dense memory arenas (zero TCP/HTTP/JSON overhead), (2) `rust-graph-db` containerized (`graph-studio` HTTP `POST /api/query` with durable WAL `fsync=on`, `1536m` limit) running inside the SAME Docker Linux VM + loopback TCP + HTTP + JSON + durable disk flush path as Neo4j, and (3) `Neo4j 5 CE` containerized (`POST /db/neo4j/tx/commit`, fixed `1G` heap / `512M` pagecache, `2g` limit). Both Docker servers maintain matching indexes on `:Person(uid)`, `:Person(city)`, and range `:Person(age)` and run per-template warm-up iterations._"
            );
        } else {
            let _ = writeln!(
                out,
                "_Architectural fairness note: `rust-graph-db` runs embedded in-process directly over dense memory arenas (zero TCP/HTTP/JSON framing overhead), whereas `Neo4j 5 CE` runs in a separate JVM container accessed over loopback HTTP (`POST /db/neo4j/tx/commit`, fixed `1G` heap / `512M` pagecache). Multi-record writes use `create_*_batch` vs. `UNWIND` batching after warm-up iterations._"
            );
        }
        let _ = writeln!(out);
        let _ = writeln!(out, "---");

        out
    }

    fn render_three_way_table(&self, out: &mut String) {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "### 3-Way Comparison: In-Process vs. Docker HTTP (`fsync=on`) vs. Neo4j 5 CE (Docker HTTP)"
        );
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "| Scenario | rust-graph-db (in-process) | rust-graph-db (Docker HTTP, fsync=on) | Neo4j 5 CE (Docker HTTP) | Docker HTTP Speedup vs Neo4j |"
        );
        let _ = writeln!(out, "|---|---:|---:|---:|---:|");

        for eval in &self.scenarios {
            let r = &eval.record;
            let in_proc = format_compact_cell(&r.rust_db);

            let docker_http = match (&r.rust_docker_http, &r.rust_docker_http_note) {
                (Some(m), _) => format_compact_cell(m),
                (None, Some(note)) => note.clone(),
                (None, None) => match &self.rust_http_status {
                    RustHttpStatus::Skipped { .. } => "SKIPPED".to_owned(),
                    RustHttpStatus::NotRequested => "-".to_owned(),
                    RustHttpStatus::Available { .. } => "N/A".to_owned(),
                },
            };

            let neo = match (&r.neo4j, &r.neo4j_note) {
                (Some(n), _) => format_compact_cell(n),
                (None, Some(note)) => note.clone(),
                (None, None) => match &self.neo4j_status {
                    Neo4jStatus::Skipped { .. } => "SKIPPED".to_owned(),
                    Neo4jStatus::NotRequested => "-".to_owned(),
                    Neo4jStatus::Available { .. } => "N/A".to_owned(),
                },
            };

            let speedup = match (&r.rust_docker_http, &r.neo4j) {
                (Some(d), Some(n)) if n.ops_per_sec > 0.0 && d.p50_us > 0.0 => {
                    let tput_x = d.ops_per_sec / n.ops_per_sec;
                    let p50_x = n.p50_us / d.p50_us;
                    format!("**{tput_x:.2}x** tput / **{p50_x:.2}x** p50")
                }
                _ => "-".to_owned(),
            };

            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                r.name, in_proc, docker_http, neo, speedup
            );
        }
    }
}

/// Selects `prior` for delta comparison only when `prior.scale == current_scale`.
///
/// When scales differ (e.g., comparing a `--quick` smoke run against a `"full"` baseline),
/// returns `(None, Some(notice))` so cross-scale comparisons never emit false regressions.
pub fn select_matching_baseline<'a>(
    prior: Option<&'a BaselineFile>,
    current_scale: &str,
) -> (Option<&'a BaselineFile>, Option<String>) {
    match prior {
        Some(base) if base.scale == current_scale => (Some(base), None),
        Some(base) => (
            None,
            Some(format!(
                "Baseline scale mismatch (existing baseline is '{}', current run is '{}'); skipped delta comparison to avoid cross-scale false regressions.",
                base.scale, current_scale
            )),
        ),
        None => (None, None),
    }
}

/// Decides whether the current run should overwrite `benchmarks/baseline.json`.
///
/// Always respects `--no-save-baseline` and protects an existing `"full"` baseline from
/// being overwritten by a `"quick"` smoke run.
pub fn should_save_baseline(
    prior: Option<&BaselineFile>,
    current_scale: &str,
    no_save_baseline: bool,
) -> BaselineSaveDecision {
    if no_save_baseline {
        return BaselineSaveDecision::Skip(
            "--no-save-baseline set; preserving existing baseline.".to_owned(),
        );
    }
    if current_scale == "quick" {
        if let Some(existing) = prior {
            if existing.scale == "full" {
                return BaselineSaveDecision::Skip(
                    "Preserving existing 'full' baseline (refusing to overwrite with '--quick' smoke run).".to_owned(),
                );
            }
        }
    }
    BaselineSaveDecision::Save
}

/// Evaluates a list of scenarios against an optional prior [`BaselineFile`].
///
/// Automatically skips delta comparison (evaluating scenarios as [`GateStatus::NewBaseline`])
/// when `baseline.scale != current_scale`.
pub fn evaluate_scenarios(
    records: Vec<ScenarioRecord>,
    baseline: Option<&BaselineFile>,
    current_scale: &str,
    threshold_pct: f64,
) -> Vec<EvaluatedScenario> {
    let (matched_baseline, _) = select_matching_baseline(baseline, current_scale);
    records
        .into_iter()
        .map(|record| {
            let prev = matched_baseline.and_then(|b| b.scenarios.get(&record.id));
            let (gate, delta) = compare_with_threshold(&record.rust_db, prev, threshold_pct);
            EvaluatedScenario {
                record,
                gate,
                delta,
            }
        })
        .collect()
}

/// Loads `benchmarks/baseline.json` if present; returns `Ok(None)` when missing.
pub fn load_baseline(path: &Path) -> Result<Option<BaselineFile>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .map_err(|err| format!("failed to read baseline {}: {err}", path.display()))?;
    let parsed: BaselineFile = serde_json::from_str(&raw)
        .map_err(|err| format!("failed to parse baseline JSON {}: {err}", path.display()))?;
    Ok(Some(parsed))
}

/// Persists `benchmarks/baseline.json` as pretty-printed JSON.
pub fn save_baseline(path: &Path, baseline: &BaselineFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create baseline directory {}: {err}",
                    parent.display()
                )
            })?;
        }
    }
    let json = serde_json::to_string_pretty(baseline)
        .map_err(|err| format!("failed to serialize baseline JSON: {err}"))?;
    fs::write(path, format!("{json}\n"))
        .map_err(|err| format!("failed to write baseline {}: {err}", path.display()))
}

/// Appends a formatted run section to `benchmarks/BENCHMARK_LOG.md`, creating the file
/// with a minimal header if it does not yet exist.
pub fn append_markdown_log(path: &Path, section: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                format!("failed to create log directory {}: {err}", parent.display())
            })?;
        }
    }

    let needs_header = !path.exists() || fs::metadata(path).map(|m| m.len() == 0).unwrap_or(false);

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|err| format!("failed to open benchmark log {}: {err}", path.display()))?;

    if needs_header {
        writeln!(
            file,
            "# BENCHMARK_LOG.md — `rust-graph-db` Performance & Neo4j Comparison Log\n\n\
             > Regression gate threshold: ±{REGRESSION_THRESHOLD_PCT:.1}% vs `benchmarks/baseline.json`.\n\n---"
        )
        .map_err(|err| format!("failed to write header to {}: {err}", path.display()))?;
    }

    writeln!(file, "\n{section}")
        .map_err(|err| format!("failed to append report to {}: {err}", path.display()))
}

fn format_ops(ops_per_sec: f64) -> String {
    if ops_per_sec >= 1_000_000.0 {
        format!("{:.2}M", ops_per_sec / 1_000_000.0)
    } else if ops_per_sec >= 1_000.0 {
        format!("{:.1}k", ops_per_sec / 1_000.0)
    } else {
        format!("{ops_per_sec:.1}")
    }
}

fn format_percentiles(m: &MetricSummary) -> String {
    format!("{:.1} / {:.1} / {:.1}", m.p50_us, m.p95_us, m.p99_us)
}

fn format_compact_cell(m: &MetricSummary) -> String {
    format!(
        "{} ops/s ({:.1} µs p50)",
        format_ops(m.ops_per_sec),
        m.p50_us
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_hardware() -> HardwareInfo {
        HardwareInfo {
            os: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            cpu_model: "Apple M-series".to_owned(),
            logical_cores: 8,
            total_ram_bytes: Some(16 * 1024 * 1024 * 1024),
            rustc_version: "rustc 1.82.0".to_owned(),
        }
    }

    fn sample_metric(p50_us: f64, ops_per_sec: f64) -> MetricSummary {
        MetricSummary {
            sample_count: 50,
            total_ops: 50,
            total_duration_us: p50_us * 50.0,
            ops_per_sec,
            mean_us: p50_us,
            min_us: p50_us * 0.9,
            p50_us,
            p95_us: p50_us * 1.1,
            p99_us: p50_us * 1.2,
            max_us: p50_us * 1.3,
        }
    }

    #[test]
    fn baseline_json_round_trip_and_missing_file_handling() {
        let dir = match tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let path = dir.path().join("baseline.json");

        let missing = load_baseline(&path);
        assert_eq!(missing, Ok(None));

        let mut scenarios = BTreeMap::new();
        scenarios.insert(
            "write_batch_nodes_10k".to_owned(),
            sample_metric(25_000.0, 400_000.0),
        );
        let original = BaselineFile {
            schema_version: BASELINE_SCHEMA_VERSION,
            recorded_at_utc: "2026-11-26T19:00:00Z".to_owned(),
            scale: "full".to_owned(),
            hardware: sample_hardware(),
            scenarios,
        };

        assert_eq!(save_baseline(&path, &original), Ok(()));
        let loaded = load_baseline(&path);
        assert_eq!(loaded, Ok(Some(original)));
    }

    #[test]
    fn markdown_report_renders_table_deltas_regressions_and_appends_log() {
        let mut baseline_map = BTreeMap::new();
        baseline_map.insert(
            "query_1hop_traversal".to_owned(),
            sample_metric(100.0, 10_000.0),
        );
        let baseline = BaselineFile {
            schema_version: BASELINE_SCHEMA_VERSION,
            recorded_at_utc: "2026-11-25T12:00:00Z".to_owned(),
            scale: "full".to_owned(),
            hardware: sample_hardware(),
            scenarios: baseline_map,
        };

        let records = vec![
            ScenarioRecord {
                id: "query_1hop_traversal".to_owned(),
                name: "1-Hop Traversal".to_owned(),
                category: "Traversal & Query".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(110.0, 9_090.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "wal_single_fsync_on".to_owned(),
                name: "WAL Single Write (fsync=on)".to_owned(),
                category: "WAL Durability".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(1_500.0, 666.7),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: Some("N/A (embedded WAL)".to_owned()),
            },
        ];

        let evaluated =
            evaluate_scenarios(records, Some(&baseline), "full", REGRESSION_THRESHOLD_PCT);
        let report = BenchmarkReport {
            timestamp_utc: "2026-11-26T19:30:00Z".to_owned(),
            run_label: "full (10k / 100k)".to_owned(),
            hardware: sample_hardware(),
            neo4j_status: Neo4jStatus::Skipped {
                reason: "connection refused".to_owned(),
            },
            rust_http_status: RustHttpStatus::NotRequested,
            baseline_note: None,
            scenarios: evaluated,
            regression_threshold_pct: REGRESSION_THRESHOLD_PCT,
        };

        assert!(report.has_regressions());
        assert_eq!(report.regression_count(), 1);

        let md = report.render_markdown_section();
        assert!(md.contains("rust-graph-db (in-process)"));
        assert!(md.contains("Neo4j 5 CE (HTTP client-server)"));
        assert!(md.contains("**REGRESSION**"));
        assert!(md.contains("NEW BASELINE"));
        assert!(md.contains("N/A (embedded WAL)"));
        assert!(md.contains("SKIPPED"));
        assert!(md.contains("Architectural fairness note"));
        assert!(md.contains(NEO4J_REPRO_COMMAND));

        let dir = match tempdir() {
            Ok(d) => d,
            Err(err) => panic!("tempdir failed: {err}"),
        };
        let log_path = dir.path().join("BENCHMARK_LOG.md");
        assert_eq!(append_markdown_log(&log_path, &md), Ok(()));
        let content = match fs::read_to_string(&log_path) {
            Ok(c) => c,
            Err(err) => panic!("failed reading log: {err}"),
        };
        assert!(content.contains("1-Hop Traversal"));
        assert!(content.contains("2026-11-26T19:30:00Z"));
    }

    #[test]
    fn evaluate_scenarios_skips_delta_on_scale_mismatch_without_false_regressions() {
        let mut full_map = BTreeMap::new();
        full_map.insert(
            "wal_batch_10k_fsync_on".to_owned(),
            sample_metric(6_878.0, 1_436_000.0),
        );
        full_map.insert(
            "write_batch_nodes_10k".to_owned(),
            sample_metric(630.0, 14_524_000.0),
        );
        let full_baseline = BaselineFile {
            schema_version: BASELINE_SCHEMA_VERSION,
            recorded_at_utc: "2026-11-26T19:28:55Z".to_owned(),
            scale: "full".to_owned(),
            hardware: sample_hardware(),
            scenarios: full_map,
        };

        let (matched, notice) = select_matching_baseline(Some(&full_baseline), "quick");
        assert!(matched.is_none());
        let Some(note) = notice else {
            panic!("expected scale-mismatch notice");
        };
        assert!(note.contains("full"));
        assert!(note.contains("quick"));

        // Quick-mode metrics differ drastically from 10k metrics (1k fsync amortization drops ops/s ~75%)
        let quick_records = vec![
            ScenarioRecord {
                id: "wal_batch_10k_fsync_on".to_owned(),
                name: "WAL Batch 1k Nodes (fsync=on)".to_owned(),
                category: "WAL Durability".to_owned(),
                unit_label: "batch".to_owned(),
                rust_db: sample_metric(3_000.0, 333_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: Some("N/A (embedded WAL)".to_owned()),
            },
            ScenarioRecord {
                id: "write_batch_nodes_10k".to_owned(),
                name: "Batch Node Write (1k)".to_owned(),
                category: "Writes".to_owned(),
                unit_label: "batch".to_owned(),
                rust_db: sample_metric(60.0, 16_000_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: None,
            },
        ];

        let evaluated = evaluate_scenarios(
            quick_records,
            Some(&full_baseline),
            "quick",
            REGRESSION_THRESHOLD_PCT,
        );
        assert_eq!(evaluated.len(), 2);
        for item in &evaluated {
            assert_eq!(item.gate, GateStatus::NewBaseline);
            assert!(item.delta.is_none());
        }

        let report = BenchmarkReport {
            timestamp_utc: "2026-11-26T20:00:00Z".to_owned(),
            run_label: "quick (1k / 5k smoke)".to_owned(),
            hardware: sample_hardware(),
            neo4j_status: Neo4jStatus::NotRequested,
            rust_http_status: RustHttpStatus::NotRequested,
            baseline_note: Some(note),
            scenarios: evaluated,
            regression_threshold_pct: REGRESSION_THRESHOLD_PCT,
        };
        assert!(!report.has_regressions());
        let md = report.render_markdown_section();
        assert!(md.contains("Baseline scale mismatch"));
        assert!(!md.contains("**REGRESSION**"));
    }

    #[test]
    fn should_save_baseline_preserves_full_baseline_during_quick_run() {
        let full_baseline = BaselineFile {
            schema_version: BASELINE_SCHEMA_VERSION,
            recorded_at_utc: "2026-11-26T19:28:55Z".to_owned(),
            scale: "full".to_owned(),
            hardware: sample_hardware(),
            scenarios: BTreeMap::new(),
        };
        let quick_baseline = BaselineFile {
            scale: "quick".to_owned(),
            ..full_baseline.clone()
        };

        // Running --quick against an existing full baseline MUST preserve the full baseline.
        let quick_over_full = should_save_baseline(Some(&full_baseline), "quick", false);
        match quick_over_full {
            BaselineSaveDecision::Skip(reason) => {
                assert!(reason.contains("full"));
                assert!(reason.contains("--quick"));
            }
            BaselineSaveDecision::Save => {
                panic!("quick run must not overwrite an existing full baseline");
            }
        }

        // Running full against full -> allowed to save.
        assert_eq!(
            should_save_baseline(Some(&full_baseline), "full", false),
            BaselineSaveDecision::Save
        );

        // Running quick when no baseline exists yet -> allowed to save.
        assert_eq!(
            should_save_baseline(None, "quick", false),
            BaselineSaveDecision::Save
        );

        // Running quick when existing baseline is also quick -> allowed to save.
        assert_eq!(
            should_save_baseline(Some(&quick_baseline), "quick", false),
            BaselineSaveDecision::Save
        );

        // Explicit --no-save-baseline always skips.
        assert!(matches!(
            should_save_baseline(Some(&full_baseline), "full", true),
            BaselineSaveDecision::Skip(_)
        ));
    }

    #[test]
    fn phase5_upgrade_evaluates_speedups_and_new_baselines_cleanly() {
        let mut prior_map = BTreeMap::new();
        prior_map.insert(
            "query_with_aggregation".to_owned(),
            sample_metric(1_585.6, 595.1),
        );
        prior_map.insert(
            "query_unwind_case".to_owned(),
            sample_metric(66.8, 14_440.0),
        );
        let prior = BaselineFile {
            schema_version: BASELINE_SCHEMA_VERSION,
            recorded_at_utc: "2026-11-26T21:37:25Z".to_owned(),
            scale: "full".to_owned(),
            hardware: sample_hardware(),
            scenarios: prior_map,
        };

        let records = vec![
            ScenarioRecord {
                id: "query_with_aggregation".to_owned(),
                name: "WITH + Aggregation (10k graph)".to_owned(),
                category: "Cypher Advanced".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(350.0, 2_850.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: Some(sample_metric(7_000.0, 140.0)),
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "query_unwind_case".to_owned(),
                name: "UNWIND + CASE (200 items, LIMIT 50)".to_owned(),
                category: "Cypher Advanced".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(14.0, 71_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: Some(sample_metric(2_100.0, 440.0)),
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "query_all_shortest_paths".to_owned(),
                name: "allShortestPaths BFS 1..4 (10k graph)".to_owned(),
                category: "Cypher Advanced".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(12.5, 80_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: Some(sample_metric(2_400.0, 410.0)),
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "query_reduce_map_projection".to_owned(),
                name: "REDUCE + Map Projection (10k graph)".to_owned(),
                category: "Cypher Advanced".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(9.5, 105_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: Some(sample_metric(1_900.0, 520.0)),
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "wal_compaction_10k".to_owned(),
                name: "WAL Compaction 10k (80% deleted)".to_owned(),
                category: "WAL Durability".to_owned(),
                unit_label: "batch".to_owned(),
                rust_db: sample_metric(5_500.0, 360_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: Some("N/A (embedded WAL)".to_owned()),
            },
        ];

        let evaluated = evaluate_scenarios(records, Some(&prior), "full", REGRESSION_THRESHOLD_PCT);
        assert_eq!(evaluated.len(), 5);
        assert_eq!(evaluated[0].gate, GateStatus::Improved);
        assert_eq!(evaluated[1].gate, GateStatus::Improved);
        assert_eq!(evaluated[2].gate, GateStatus::NewBaseline);
        assert_eq!(evaluated[3].gate, GateStatus::NewBaseline);
        assert_eq!(evaluated[4].gate, GateStatus::NewBaseline);

        let report = BenchmarkReport {
            timestamp_utc: "2026-11-27T09:00:00Z".to_owned(),
            run_label: "full (10k / 100k)".to_owned(),
            hardware: sample_hardware(),
            neo4j_status: Neo4jStatus::Available {
                url: "http://127.0.0.1:7474".to_owned(),
                version: Some("5.26.33".to_owned()),
            },
            rust_http_status: RustHttpStatus::NotRequested,
            baseline_note: None,
            scenarios: evaluated,
            regression_threshold_pct: REGRESSION_THRESHOLD_PCT,
        };
        assert!(!report.has_regressions());
        let md = report.render_markdown_section();
        assert!(md.contains("allShortestPaths BFS 1..4 (10k graph)"));
        assert!(md.contains("REDUCE + Map Projection (10k graph)"));
        assert!(md.contains("WAL Compaction 10k (80% deleted)"));
        assert!(md.contains("`0 PASS`, `2 IMPROVED`, `0 REGRESSION`, `3 NEW BASELINE`"));
    }

    #[test]
    fn phase6_upgrade_evaluates_range_seek_prepared_and_algorithms_cleanly() {
        let mut prior_map = BTreeMap::new();
        prior_map.insert(
            "query_1hop_traversal".to_owned(),
            sample_metric(5.6, 169_087.0),
        );
        let prior = BaselineFile {
            schema_version: BASELINE_SCHEMA_VERSION,
            recorded_at_utc: "2026-11-27T06:02:16Z".to_owned(),
            scale: "full".to_owned(),
            hardware: sample_hardware(),
            scenarios: prior_map,
        };

        let records = vec![
            ScenarioRecord {
                id: "query_1hop_traversal".to_owned(),
                name: "1-Hop Traversal (10k graph)".to_owned(),
                category: "Traversal & Query".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(5.5, 172_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: Some(sample_metric(1_350.0, 640.0)),
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "query_range_index_seek".to_owned(),
                name: "Range Index Seek age 55..=58 (10k graph)".to_owned(),
                category: "Traversal & Query".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(12.0, 83_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: Some(sample_metric(1_600.0, 600.0)),
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "query_prepared_1hop".to_owned(),
                name: "Prepared 1-Hop Traversal (10k graph)".to_owned(),
                category: "Traversal & Query".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(2.1, 470_000.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: Some("N/A (embedded prepared API)".to_owned()),
            },
            ScenarioRecord {
                id: "algo_pagerank_10k".to_owned(),
                name: "PageRank 10 iters (10k graph)".to_owned(),
                category: "Graph Algorithms".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(4_500.0, 220.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: Some("N/A (Neo4j CE has no GDS)".to_owned()),
            },
            ScenarioRecord {
                id: "algo_connected_components_10k".to_owned(),
                name: "Connected Components (10k graph)".to_owned(),
                category: "Graph Algorithms".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(3_200.0, 310.0),
                rust_docker_http: None,
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: Some("N/A (Neo4j CE has no GDS)".to_owned()),
            },
        ];

        let evaluated = evaluate_scenarios(records, Some(&prior), "full", REGRESSION_THRESHOLD_PCT);
        assert_eq!(evaluated.len(), 5);
        assert_eq!(evaluated[0].gate, GateStatus::Pass);
        assert_eq!(evaluated[1].gate, GateStatus::NewBaseline);
        assert_eq!(evaluated[2].gate, GateStatus::NewBaseline);
        assert_eq!(evaluated[3].gate, GateStatus::NewBaseline);
        assert_eq!(evaluated[4].gate, GateStatus::NewBaseline);

        let report = BenchmarkReport {
            timestamp_utc: "2026-11-29T21:00:00Z".to_owned(),
            run_label: "full (10k / 100k)".to_owned(),
            hardware: sample_hardware(),
            neo4j_status: Neo4jStatus::Available {
                url: "http://127.0.0.1:7474".to_owned(),
                version: Some("5.26.33".to_owned()),
            },
            rust_http_status: RustHttpStatus::NotRequested,
            baseline_note: None,
            scenarios: evaluated,
            regression_threshold_pct: REGRESSION_THRESHOLD_PCT,
        };
        assert!(!report.has_regressions());
        let md = report.render_markdown_section();
        assert!(md.contains("Range Index Seek age 55..=58 (10k graph)"));
        assert!(md.contains("Prepared 1-Hop Traversal (10k graph)"));
        assert!(md.contains("N/A (embedded prepared API)"));
        assert!(md.contains("Graph Algorithms"));
        assert!(md.contains("N/A (Neo4j CE has no GDS)"));
        assert!(md.contains("`1 PASS`, `0 IMPROVED`, `0 REGRESSION`, `4 NEW BASELINE`"));
    }

    #[test]
    fn three_way_markdown_report_renders_docker_http_table_and_speedups() {
        let records = vec![
            ScenarioRecord {
                id: "query_1hop_traversal".to_owned(),
                name: "1-Hop Traversal (10k graph)".to_owned(),
                category: "Traversal & Query".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(5.5, 180_000.0),
                rust_docker_http: Some(sample_metric(300.0, 3_200.0)),
                rust_docker_http_note: None,
                neo4j: Some(sample_metric(2_400.0, 320.0)),
                neo4j_note: None,
            },
            ScenarioRecord {
                id: "algo_pagerank_10k".to_owned(),
                name: "PageRank 10 iters (10k graph)".to_owned(),
                category: "Graph Algorithms".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(5_000.0, 200.0),
                rust_docker_http: Some(sample_metric(5_500.0, 180.0)),
                rust_docker_http_note: None,
                neo4j: None,
                neo4j_note: Some("N/A (Neo4j CE has no GDS)".to_owned()),
            },
            ScenarioRecord {
                id: "wal_single_fsync_on".to_owned(),
                name: "WAL Single Write (fsync=on)".to_owned(),
                category: "WAL Durability".to_owned(),
                unit_label: "op".to_owned(),
                rust_db: sample_metric(2_900.0, 350.0),
                rust_docker_http: None,
                rust_docker_http_note: Some("N/A (embedded WAL)".to_owned()),
                neo4j: None,
                neo4j_note: Some("N/A (embedded WAL)".to_owned()),
            },
        ];

        let evaluated = evaluate_scenarios(records, None, "full", REGRESSION_THRESHOLD_PCT);
        let report = BenchmarkReport {
            timestamp_utc: "2026-12-06T11:00:00Z".to_owned(),
            run_label: "full (10k / 100k)".to_owned(),
            hardware: sample_hardware(),
            neo4j_status: Neo4jStatus::Available {
                url: "http://127.0.0.1:7474".to_owned(),
                version: Some("5.26.33".to_owned()),
            },
            rust_http_status: RustHttpStatus::Available {
                url: "http://127.0.0.1:7476".to_owned(),
                version: Some("0.1.0".to_owned()),
                sync_mode: Some("fsync".to_owned()),
                transactional_batches: true,
            },
            baseline_note: None,
            scenarios: evaluated,
            regression_threshold_pct: REGRESSION_THRESHOLD_PCT,
        };

        let md = report.render_markdown_section();
        assert!(md.contains("rust-graph-db (Docker HTTP) Status"));
        assert!(md.contains("graph-studio 0.1.0"));
        assert!(md.contains("BEGIN/COMMIT"));
        assert!(md.contains("### 3-Way Comparison"));
        assert!(md.contains("rust-graph-db (Docker HTTP, fsync=on)"));
        assert!(md.contains("Neo4j 5 CE (Docker HTTP)"));
        assert!(md.contains("Docker HTTP Speedup vs Neo4j"));
        assert!(md.contains("**10.00x** tput / **8.00x** p50"));
        assert!(md.contains("180.0 ops/s (5500.0 µs p50)"));
        assert!(md.contains("N/A (embedded WAL)"));
        assert!(md.contains("SAME Docker Linux VM"));
    }
}
