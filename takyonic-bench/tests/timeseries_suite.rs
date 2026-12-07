//! End-to-end verification of the `timeseries` benchmark suite.

use std::error::Error;

use takyonic_bench::{run_suite, RunConfig, Suite};

#[test]
fn quick_timeseries_suite_runs_and_reports_zone_pruning() -> Result<(), Box<dyn Error>> {
    let report = run_suite(
        Suite::Timeseries,
        &RunConfig::filtered(true, Suite::Timeseries),
    )?;
    assert_eq!(report.suite, Suite::Timeseries);
    assert!(report.measurements.len() >= 7);

    for measurement in &report.measurements {
        assert!(
            !measurement.latencies.is_empty(),
            "{} had no samples",
            measurement.label
        );
    }

    let narrow = report
        .measurements
        .iter()
        .find(|measurement| measurement.label == "zone-map / narrow window scan")
        .ok_or("missing narrow window case")?;
    let skip = narrow
        .counters
        .iter()
        .find(|counter| counter.name == "zone_skip_pct")
        .ok_or("missing zone_skip_pct counter")?;
    let percent = skip.value.parse::<f64>()?;
    assert!(
        percent > 0.0,
        "narrow window must prune SSTable blocks: {percent}"
    );
    let counter = |name: &str| -> Result<f64, Box<dyn Error>> {
        narrow
            .counters
            .iter()
            .find(|counter| counter.name == name)
            .ok_or_else(|| format!("missing {name} counter").into())
            .and_then(|counter| Ok(counter.value.parse::<f64>()?))
    };
    if percent >= 100.0 {
        assert_eq!(counter("blocks_read")?, 0.0);
        assert_eq!(counter("probe_cache_misses")?, 0.0);
    }

    assert!(report
        .measurements
        .iter()
        .any(|measurement| measurement.label.starts_with("TIME_BUCKET / downsampling")));
    assert!(report
        .measurements
        .iter()
        .any(|measurement| measurement.label.starts_with("window /")));
    Ok(())
}
