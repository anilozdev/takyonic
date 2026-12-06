//! End-to-end verification of `--quick` execution for all five suites.

use std::error::Error;
use std::process::Command;

use takyonic_bench::{run_all, RunConfig};

#[test]
fn all_five_quick_suites_complete_cleanly() -> Result<(), Box<dyn Error>> {
    let reports = run_all(&RunConfig::all(true))?;
    assert_eq!(reports.len(), 5);
    for report in &reports {
        assert!(
            !report.measurements.is_empty(),
            "suite {} produced no measurements",
            report.suite
        );
        for measurement in &report.measurements {
            assert!(
                !measurement.latencies.is_empty(),
                "measurement '{}' recorded no operations",
                measurement.label
            );
            assert!(
                measurement.latencies.elapsed() > std::time::Duration::ZERO,
                "measurement '{}' has no elapsed span",
                measurement.label
            );
        }
    }
    Ok(())
}

#[test]
fn cli_quick_json_emits_every_suite() -> Result<(), Box<dyn Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_takyonic-bench"))
        .args(["--quick", "--json"])
        .output()?;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout)?;
    for suite in ["wal", "mvcc", "hnsw", "fts-tql", "timeseries"] {
        assert!(
            text.contains(&format!("\"suite\": \"{suite}\"")),
            "missing suite {suite} in JSON output"
        );
    }
    Ok(())
}
