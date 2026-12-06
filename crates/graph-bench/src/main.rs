//! CLI benchmark runner and Neo4j 5 CE comparative harness for `rust-graph-db`.

use chrono::{SecondsFormat, Utc};
use clap::Parser;
use graph_bench::hardware::HardwareInfo;
use graph_bench::neo4j::{Neo4jClient, Neo4jConfig, Neo4jStatus};
use graph_bench::report::{
    append_markdown_log, evaluate_scenarios, load_baseline, save_baseline,
    select_matching_baseline, should_save_baseline, BaselineSaveDecision, BenchmarkReport,
};
use graph_bench::rust_http::{
    RustHttpClient, RustHttpConfig, RustHttpStatus, RUST_HTTP_DEFAULT_URL,
};
use graph_bench::scenarios::{attach_rust_http_metrics, run_all_scenarios};
use graph_bench::stats::REGRESSION_THRESHOLD_PCT;
use graph_bench::workload::{SyntheticGraph, WorkloadConfig, WorkloadScale};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

/// Command-line flags for the `graph-bench` runner.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "graph-bench",
    about = "Reproducible benchmark runner, baseline regression gate, and Neo4j 5 CE comparative harness for rust-graph-db"
)]
struct Cli {
    /// Run side-by-side comparison against Neo4j 5 CE over HTTP (gracefully skips if unreachable).
    #[arg(long)]
    compare_neo4j: bool,

    /// Neo4j HTTP endpoint URL.
    #[arg(long, default_value = "http://127.0.0.1:7474")]
    neo4j_url: String,

    /// Neo4j username for HTTP Basic authentication.
    #[arg(long, default_value = "neo4j")]
    neo4j_user: String,

    /// Neo4j password for HTTP Basic authentication.
    #[arg(long, default_value = "benchmarkpass")]
    neo4j_pass: String,

    /// Run apples-to-apples Docker HTTP comparison against containerized `rust-graph-db` (`graph-studio`, durable WAL `fsync=on`).
    #[arg(long)]
    compare_docker_http: bool,

    /// Containerized `rust-graph-db` HTTP endpoint URL.
    #[arg(long, default_value = RUST_HTTP_DEFAULT_URL)]
    rust_http_url: String,

    /// Run scaled-down smoke suite (1k / 5k) instead of the full 10k / 100k suite.
    #[arg(long)]
    quick: bool,

    /// Path to machine-readable baseline JSON file.
    #[arg(long, default_value = "benchmarks/baseline.json")]
    baseline_path: PathBuf,

    /// Path to human-readable Markdown benchmark log file.
    #[arg(long, default_value = "benchmarks/BENCHMARK_LOG.md")]
    log_path: PathBuf,

    /// Do not overwrite `benchmarks/baseline.json` after this run.
    #[arg(long)]
    no_save_baseline: bool,

    /// Exit with non-zero status code if any scenario violates the >5.0% regression gate.
    #[arg(long)]
    fail_on_regression: bool,
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    let scale = if cli.quick {
        WorkloadScale::Quick
    } else {
        WorkloadScale::Full
    };
    let workload_cfg = WorkloadConfig::for_scale(scale);
    let hardware = HardwareInfo::detect();

    println!("=== graph-bench ({}) ===", scale.label());
    println!("Hardware: {}", hardware.summary_line());

    let small_graph = SyntheticGraph::generate(
        workload_cfg.small_nodes,
        workload_cfg.avg_degree,
        workload_cfg.seed,
    );
    let large_graph = SyntheticGraph::generate(
        workload_cfg.large_nodes,
        workload_cfg.avg_degree,
        workload_cfg.seed.wrapping_add(1),
    );
    println!(
        "Workloads (seed={}): small=({} nodes, {} edges), large=({} nodes, {} edges)",
        workload_cfg.seed,
        small_graph.nodes.len(),
        small_graph.edges.len(),
        large_graph.nodes.len(),
        large_graph.edges.len()
    );

    let (rust_http_status, rust_http_metrics) = if cli.compare_docker_http {
        let http_cfg = RustHttpConfig {
            url: cli.rust_http_url.clone(),
            ..RustHttpConfig::default()
        };
        let client = RustHttpClient::new(http_cfg);
        client.run_suite(&workload_cfg, &small_graph, &large_graph)
    } else {
        (RustHttpStatus::NotRequested, BTreeMap::new())
    };

    let (neo4j_status, neo4j_metrics) = if cli.compare_neo4j {
        let neo_cfg = Neo4jConfig {
            url: cli.neo4j_url.clone(),
            username: cli.neo4j_user.clone(),
            password: cli.neo4j_pass.clone(),
            ..Neo4jConfig::default()
        };
        let client = Neo4jClient::new(neo_cfg);
        client.run_suite(&workload_cfg, &small_graph, &large_graph)
    } else {
        (Neo4jStatus::NotRequested, BTreeMap::new())
    };

    let mut records =
        run_all_scenarios(&workload_cfg, &small_graph, &large_graph, &neo4j_metrics)?;
    if cli.compare_docker_http {
        attach_rust_http_metrics(&mut records, &rust_http_metrics);
    }
    let prior_baseline = load_baseline(&cli.baseline_path)?;
    let (_, mismatch_notice) = select_matching_baseline(prior_baseline.as_ref(), scale.key());
    if let Some(note) = &mismatch_notice {
        println!("[INFO] {note}");
    }

    let evaluated = evaluate_scenarios(
        records,
        prior_baseline.as_ref(),
        scale.key(),
        REGRESSION_THRESHOLD_PCT,
    );

    let report = BenchmarkReport {
        timestamp_utc: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        run_label: scale.label().to_owned(),
        hardware,
        neo4j_status,
        rust_http_status,
        baseline_note: mismatch_notice,
        scenarios: evaluated,
        regression_threshold_pct: REGRESSION_THRESHOLD_PCT,
    };

    let section = report.render_markdown_section();
    println!("\n{section}");

    append_markdown_log(&cli.log_path, &section)?;
    println!("Appended run report to {}", cli.log_path.display());

    match should_save_baseline(prior_baseline.as_ref(), scale.key(), cli.no_save_baseline) {
        BaselineSaveDecision::Save => {
            let next_baseline = report.to_baseline(scale.key());
            save_baseline(&cli.baseline_path, &next_baseline)?;
            println!("Saved baseline snapshot to {}", cli.baseline_path.display());
        }
        BaselineSaveDecision::Skip(reason) => {
            println!("[INFO] {reason}");
        }
    }

    if cli.fail_on_regression && report.has_regressions() {
        eprintln!(
            "Regression gate FAILED: {} scenario(s) exceeded ±{:.1}% threshold.",
            report.regression_count(),
            REGRESSION_THRESHOLD_PCT
        );
        return Ok(ExitCode::FAILURE);
    }

    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("graph-bench error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_default_and_explicit_flags() {
        let default_cli = Cli::try_parse_from(["graph-bench"]);
        assert!(default_cli.is_ok());
        if let Ok(cli) = default_cli {
            assert!(!cli.compare_neo4j);
            assert_eq!(cli.neo4j_url, "http://127.0.0.1:7474");
            assert_eq!(cli.neo4j_user, "neo4j");
            assert_eq!(cli.neo4j_pass, "benchmarkpass");
            assert!(!cli.compare_docker_http);
            assert_eq!(cli.rust_http_url, "http://127.0.0.1:7476");
            assert!(!cli.quick);
            assert_eq!(cli.baseline_path, PathBuf::from("benchmarks/baseline.json"));
            assert_eq!(cli.log_path, PathBuf::from("benchmarks/BENCHMARK_LOG.md"));
            assert!(!cli.no_save_baseline);
            assert!(!cli.fail_on_regression);
        }

        let explicit = Cli::try_parse_from([
            "graph-bench",
            "--compare-neo4j",
            "--neo4j-url",
            "http://localhost:17474",
            "--neo4j-user",
            "admin",
            "--neo4j-pass",
            "secret",
            "--compare-docker-http",
            "--rust-http-url",
            "http://localhost:17476",
            "--quick",
            "--baseline-path",
            "tmp/base.json",
            "--log-path",
            "tmp/log.md",
            "--no-save-baseline",
            "--fail-on-regression",
        ]);
        assert!(explicit.is_ok());
        if let Ok(cli) = explicit {
            assert!(cli.compare_neo4j);
            assert_eq!(cli.neo4j_url, "http://localhost:17474");
            assert_eq!(cli.neo4j_user, "admin");
            assert_eq!(cli.neo4j_pass, "secret");
            assert!(cli.compare_docker_http);
            assert_eq!(cli.rust_http_url, "http://localhost:17476");
            assert!(cli.quick);
            assert_eq!(cli.baseline_path, PathBuf::from("tmp/base.json"));
            assert_eq!(cli.log_path, PathBuf::from("tmp/log.md"));
            assert!(cli.no_save_baseline);
            assert!(cli.fail_on_regression);
        }
    }
}
