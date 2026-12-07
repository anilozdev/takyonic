//! Time-series suite: `TIME_BUCKET` downsampling, Zone-Map pruning, and
//! analytic window-function latency over a deterministic telemetry dataset.

use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use takyonic_query::{record_key, QueryEngine, QueryResult, TableId, Timestamp, Value};
use takyonic_storage::{BlockCache, ScanStats, SsTableReader};

use crate::{
    cleanup_dir, temp_dir, BenchError, Measurement, Result, RunConfig, Suite, SuiteReport,
};

/// Fixed epoch base (ns) and one-second sampling cadence for the dataset.
const BASE_NANOS: i64 = 1_700_000_000_000_000_000;
const STEP_NANOS: i64 = 1_000_000_000;

#[derive(Clone, Debug)]
struct Telemetry {
    rows: usize,
    devices: usize,
    chunk: usize,
    iterations: usize,
    window_start: i64,
    window_end: i64,
    history_start: i64,
    history_end: i64,
    table_id: TableId,
    dir: PathBuf,
}

fn telemetry(config: &RunConfig, table_id: TableId, dir: PathBuf) -> Telemetry {
    let rows = if config.quick { 512 } else { 4096 };
    let devices = if config.quick { 8 } else { 16 };
    let chunk = if config.quick { 128 } else { 512 };
    let iterations = if config.quick { 4 } else { 32 };
    let history_start = BASE_NANOS;
    let history_end = BASE_NANOS + (rows as i64) * STEP_NANOS;
    let window_start = BASE_NANOS + ((rows / 10) * 4) as i64 * STEP_NANOS;
    let window_end = window_start + (rows / 10) as i64 * STEP_NANOS;
    Telemetry {
        rows,
        devices,
        chunk,
        iterations,
        window_start,
        window_end,
        history_start,
        history_end,
        table_id,
        dir,
    }
}

fn stage<T, E>(name: &'static str, result: std::result::Result<T, E>) -> Result<T>
where
    BenchError: From<E>,
{
    result.map_err(|error| BenchError::Context(name.to_owned(), Box::new(BenchError::from(error))))
}

/// Ingests chronological chunks, flushing to a new SSTable after each chunk.
fn setup(config: &RunConfig) -> Result<(std::path::PathBuf, QueryEngine, Telemetry)> {
    let dir = temp_dir("timeseries")?;
    let db = stage("timeseries open", QueryEngine::open(&dir))?;
    db.execute("CREATE TABLE telemetry FLEXIBLE (id STRING, device_id STRING, ts TIMESTAMP, metric_val FLOAT, status_code INT)")?;
    db.execute("CREATE INDEX ix_ts ON telemetry (ts)")?;
    let table_id = db.catalog().require("telemetry")?.id;
    let data = telemetry(config, table_id, dir.clone());
    let mut rng = crate::prng::BenchRng::new(0x5449_4D45_5345_5249).fork("telemetry");

    // The bytecode VM has 256 registers, so keep each INSERT below ~50 rows.
    const INSERT_BATCH: usize = 32;
    for start in (0..data.rows).step_by(data.chunk) {
        let chunk_end = (start + data.chunk).min(data.rows);
        for batch_start in (start..chunk_end).step_by(INSERT_BATCH) {
            let batch_end = (batch_start + INSERT_BATCH).min(chunk_end);
            let mut sql = String::from(
                "INSERT INTO telemetry (id, device_id, ts, metric_val, status_code) VALUES ",
            );
            let mut params = Vec::with_capacity((batch_end - batch_start) * 5);
            for index in batch_start..batch_end {
                if index > batch_start {
                    sql.push_str(", ");
                }
                let offset = 1 + (index - batch_start) * 5;
                sql.push_str(&format!(
                    "(${offset}, ${}, ${}, ${}, ${})",
                    offset + 1,
                    offset + 2,
                    offset + 3,
                    offset + 4
                ));
                let nanos =
                    BASE_NANOS + index as i64 * STEP_NANOS + rng.below(1000) as i64 * 1_000_000;
                params.push(Value::String(format!("r{index:08}")));
                params.push(Value::String(format!("dev-{:02}", index % data.devices)));
                params.push(Value::Timestamp(Timestamp::from_nanos(nanos)));
                params.push(Value::Float64(rng.uniform(-50.0, 50.0)));
                params.push(Value::Int64(rng.below(5) as i64));
            }
            db.execute_with_params(&sql, &params)?;
        }
        stage("timeseries flush", db.storage().flush())?;
    }
    db.execute("ANALYZE TABLE telemetry")?;
    Ok((dir, db, data))
}

fn measure<F>(label: impl Into<String>, iterations: usize, mut work: F) -> Result<Measurement>
where
    F: FnMut() -> Result<QueryResult>,
{
    let mut latencies = crate::LatencyStats::new();
    let started = Instant::now();
    for _ in 0..iterations {
        let case_started = Instant::now();
        let result = work()?;
        black_box(result);
        latencies.record_duration(case_started.elapsed());
    }
    latencies.set_elapsed(started.elapsed());
    Ok(Measurement::new(label, latencies))
}

fn timestamp_params(data: &Telemetry) -> Vec<Value> {
    vec![
        Value::Timestamp(Timestamp::from_nanos(data.window_start)),
        Value::Timestamp(Timestamp::from_nanos(data.window_end)),
    ]
}

/// Probes every flushed SSTable with the narrow record-key window and reports
/// how many blocks the Zone Maps skipped without reading them.
fn zone_pruning(
    data: &Telemetry,
    start_id: &str,
    end_id: &str,
) -> Result<(f64, u64, u64, u64, u64)> {
    let dir = &data.dir;
    let read_ts = 0_u64; // SSTable zone maps on keys are timestamp-independent.
    let start = record_key(data.table_id, start_id)?;
    let end = record_key(data.table_id, end_id)?;
    let cache = Arc::new(BlockCache::default());
    let mut pruned = 0_u64;
    let mut read = 0_u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("sst-") || !name.ends_with(".sst") {
            continue;
        }
        let reader = SsTableReader::open_with_cache(entry.path(), Some(Arc::clone(&cache)))?;
        black_box(reader.range_scan(&start, &end, read_ts, usize::MAX)?);
        let stats: ScanStats = reader.stats();
        pruned += stats.blocks_pruned_by_zone;
        read += stats.blocks_read;
    }
    let total = pruned + read;
    let percent = if total == 0 {
        0.0
    } else {
        100.0 * pruned as f64 / total as f64
    };
    let cache_stats = cache.stats()?;
    Ok((percent, pruned, read, cache_stats.hits, cache_stats.misses))
}

fn narrow_scan(db: &QueryEngine, data: &Telemetry) -> Result<Measurement> {
    let sql = "SELECT id, device_id, ts FROM telemetry WHERE ts >= $1 AND ts < $2";
    let params = timestamp_params(data);
    let mut measurement = measure("zone-map / narrow window scan", data.iterations, || {
        Ok(db.execute_with_params(sql, &params)?)
    })?;
    let first = data.window_start / STEP_NANOS - BASE_NANOS / STEP_NANOS;
    let start_id = format!("r{first:08}");
    let end_id = format!("r{:08}", first + (data.rows / 10) as i64);
    let (percent, pruned, read, probe_hits, probe_misses) = zone_pruning(data, &start_id, &end_id)?;
    let cache = db.storage().block_cache_stats()?;
    let storage = db.storage().storage_stats()?;
    measurement = measurement
        .number(
            "compression_ratio",
            format!("{:.3}", storage.compression_ratio()),
        )
        .number("disk_bytes", storage.disk_bytes)
        .number("zone_skip_pct", format!("{percent:.1}"))
        .number("blocks_pruned", pruned)
        .number("blocks_read", read)
        .number("probe_cache_hits", probe_hits)
        .number("probe_cache_misses", probe_misses)
        .number("cache_hits", cache.hits)
        .number("cache_misses", cache.misses)
        .number("window_rows", data.rows / 10);
    Ok(measurement)
}

fn downsampling(db: &QueryEngine, data: &Telemetry) -> Result<(Measurement, Measurement)> {
    let sql = "SELECT device_id, TIME_BUCKET('1 minute', ts) AS bucket, COUNT(*) AS n, \
               AVG(metric_val) AS avg_v, MIN(metric_val) AS min_v, MAX(metric_val) AS max_v \
               FROM telemetry WHERE ts >= $1 AND ts < $2 GROUP BY device_id, bucket";
    let params = timestamp_params(data);
    let selective = measure(
        "TIME_BUCKET / downsampling / selective",
        data.iterations,
        || Ok(db.execute_with_params(sql, &params)?),
    )?;
    let all_params = vec![
        Value::Timestamp(Timestamp::from_nanos(data.history_start)),
        Value::Timestamp(Timestamp::from_nanos(data.history_end)),
    ];
    let full = measure(
        "TIME_BUCKET / downsampling / full history",
        data.iterations,
        || Ok(db.execute_with_params(sql, &all_params)?),
    )?;
    let selective_rate = rows_per_sec(&selective, data.rows / 10);
    let full_rate = rows_per_sec(&full, data.rows);
    Ok((
        selective.number("rows_per_sec", format!("{selective_rate:.0}")),
        full.number("rows_per_sec", format!("{full_rate:.0}")),
    ))
}

fn rows_per_sec(measurement: &Measurement, rows: usize) -> f64 {
    let seconds = measurement.latencies.elapsed().as_secs_f64();
    if seconds <= 0.0 {
        0.0
    } else {
        rows as f64 * measurement.latencies.len() as f64 / seconds
    }
}

fn windows(db: &QueryEngine, data: &Telemetry) -> Result<(Measurement, Measurement, Measurement)> {
    let rank_sql = "SELECT id, device_id, ts, metric_val, \
                    ROW_NUMBER() OVER (PARTITION BY device_id ORDER BY ts) AS rn, \
                    RANK() OVER (PARTITION BY device_id ORDER BY metric_val DESC) AS rk, \
                    SUM(metric_val) OVER (PARTITION BY device_id ORDER BY ts) AS running \
                    FROM telemetry";
    let combined = if data.iterations > 8 {
        8
    } else {
        data.iterations
    };
    let ranking = measure("window / row_number + rank", combined, || {
        Ok(db.execute(rank_sql)?)
    })?;
    let running = measure("window / running sum", combined, || {
        Ok(db.execute(
            "SELECT id, device_id, ts, \
             SUM(metric_val) OVER (PARTITION BY device_id ORDER BY ts) AS running \
             FROM telemetry",
        )?)
    })?;
    let dense = measure("window / dense rank", combined, || {
        Ok(db.execute(
            "SELECT id, device_id, metric_val, \
             DENSE_RANK() OVER (PARTITION BY device_id ORDER BY metric_val DESC) AS dr \
             FROM telemetry",
        )?)
    })?;
    let with_rows = |measurement: Measurement| {
        measurement
            .number("partitions", data.devices)
            .number("rows_processed", data.rows)
    };
    Ok((with_rows(ranking), with_rows(running), with_rows(dense)))
}

fn sliding(db: &QueryEngine, data: &Telemetry) -> Result<Measurement> {
    let sql = "SELECT id, device_id, ts, AVG(metric_val) OVER (\
               PARTITION BY device_id ORDER BY ts ROWS BETWEEN 4 PRECEDING AND CURRENT ROW) AS moving_avg \
               FROM telemetry";
    let combined = if data.iterations > 8 {
        8
    } else {
        data.iterations
    };
    let measurement = measure("window / sliding ROWS frame", combined, || {
        Ok(db.execute(sql)?)
    })?;
    Ok(measurement
        .number("partitions", data.devices)
        .number("rows_processed", data.rows)
        .number("frame", "ROWS BETWEEN 4 PRECEDING AND CURRENT ROW"))
}

/// Executes the four `timeseries` cases and returns their measurements.
pub fn run(config: &RunConfig) -> Result<SuiteReport> {
    let (dir, db, data) = setup(config)?;
    let mut measurements = Vec::with_capacity(8);
    measurements.push(narrow_scan(&db, &data)?);
    let (selective, full) = downsampling(&db, &data)?;
    measurements.push(selective);
    measurements.push(full);
    let (ranking, running, dense) = windows(&db, &data)?;
    measurements.push(ranking);
    measurements.push(running);
    measurements.push(dense);
    measurements.push(sliding(&db, &data)?);
    drop(db);
    cleanup_dir(&dir);
    Ok(SuiteReport {
        suite: Suite::Timeseries,
        measurements,
    })
}
