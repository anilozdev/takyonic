//! CLI entry point for the deterministic Takyonic benchmark harness.

#![forbid(unsafe_code)]

use takyonic_bench::{format_ascii, run_all, to_json, BenchError, Result, RunConfig, Suite};

const USAGE: &str = "\
Usage: takyonic-bench [OPTIONS]

Options:
  --filter <suite>  Run one suite: wal, mvcc, hnsw, fts-tql, timeseries
  --quick           Small deterministic workloads for CI and tests
  --json            Emit machine-readable JSON instead of a table
  -V, --version     Print the version and exit
  -h, --help        Show this help

Examples:
  takyonic-bench
  takyonic-bench --quick --filter timeseries
  takyonic-bench --filter hnsw --json
";

enum ParsedArgs {
    Help,
    Version,
    Run { config: RunConfig, json: bool },
}

fn parse_args() -> Result<ParsedArgs> {
    let mut quick = false;
    let mut json = false;
    let mut suite = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--quick" => quick = true,
            "--json" => json = true,
            "--filter" | "-f" => {
                let value = arguments.next().ok_or_else(|| {
                    BenchError::InvalidArgument("--filter requires a suite name".to_owned())
                })?;
                suite = Some(value.parse::<Suite>()?);
            }
            "-h" | "--help" => return Ok(ParsedArgs::Help),
            "-V" | "--version" => return Ok(ParsedArgs::Version),
            other => {
                return Err(BenchError::InvalidArgument(format!(
                    "unknown option '{other}'\n{USAGE}"
                )));
            }
        }
    }
    Ok(ParsedArgs::Run {
        config: suite.map_or_else(
            || RunConfig::all(quick),
            |value| RunConfig::filtered(quick, value),
        ),
        json,
    })
}

fn main() {
    if let Err(error) = execute() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn execute() -> Result<()> {
    match parse_args()? {
        ParsedArgs::Help => {
            print!("{USAGE}");
            Ok(())
        }
        ParsedArgs::Version => {
            println!("takyonic-bench {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ParsedArgs::Run { config, json } => {
            if config.suites.is_empty() {
                return Err(BenchError::InvalidArgument("no suites selected".to_owned()));
            }
            let reports = run_all(&config)?;
            if json {
                println!("{}", to_json(&reports));
            } else {
                println!("{}", format_ascii(&reports));
            }
            Ok(())
        }
    }
}
