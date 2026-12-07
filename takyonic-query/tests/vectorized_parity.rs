//! Exact output parity between the row-oriented VM and the 128-row columnar
//! analytical path across batch boundaries, NULLs, negative timestamps,
//! sliding frames, and shared/distinct `OVER` clauses.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::{Timestamp, Value};
use takyonic_query::QueryEngine;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-vector-{tag}-{}-{id}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

/// Creates paired engines over identical datasets. Every 7th row omits
/// `metric_val` and every 11th omits `device_id` to produce sparse NULLs.
fn pair(rows: usize) -> Result<(PathBuf, QueryEngine, QueryEngine), Box<dyn Error>> {
    let dir = temp(&format!("rows{rows}"))?;
    let vector = QueryEngine::open(&dir)?;
    vector.execute("CREATE TABLE telemetry FLEXIBLE (id STRING, device_id STRING, ts TIMESTAMP, metric_val FLOAT)")?;
    for index in 0..rows {
        let id = format!("r{index:06}");
        let nanos = -600_000_000_000_i64 + index as i64 * 1_000_000_000;
        if index % 11 == 0 {
            vector.execute_with_params(
                "INSERT INTO telemetry (id, ts, metric_val) VALUES ($1, $2, $3)",
                &[
                    Value::String(id),
                    Value::Timestamp(Timestamp::from_nanos(nanos)),
                    Value::Float64(index as f64 * 0.5 - 100.0),
                ],
            )?;
        } else if index % 7 == 0 {
            vector.execute_with_params(
                "INSERT INTO telemetry (id, device_id, ts) VALUES ($1, $2, $3)",
                &[
                    Value::String(id),
                    Value::String(format!("dev-{}", index % 8)),
                    Value::Timestamp(Timestamp::from_nanos(nanos)),
                ],
            )?;
        } else {
            vector.execute_with_params(
                "INSERT INTO telemetry (id, device_id, ts, metric_val) VALUES ($1, $2, $3, $4)",
                &[
                    Value::String(id),
                    Value::String(format!("dev-{}", index % 8)),
                    Value::Timestamp(Timestamp::from_nanos(nanos)),
                    Value::Float64(index as f64 * 0.5 - 100.0),
                ],
            )?;
        }
    }
    vector.execute("ANALYZE TABLE telemetry")?;
    let row = QueryEngine::open(&dir)?.with_vectorization(false);
    Ok((dir, vector, row))
}

fn rows(result: takyonic_query::QueryResult) -> Vec<Vec<Value>> {
    match result {
        takyonic_query::QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn assert_parity(vector: &QueryEngine, row: &QueryEngine, sql: &str) -> Result<(), Box<dyn Error>> {
    let actual = rows(vector.execute(sql)?);
    let expected = rows(row.execute(sql)?);
    assert_eq!(actual, expected, "SQL: {sql}");
    Ok(())
}

fn compare_all(rows_count: usize) -> Result<(), Box<dyn Error>> {
    let (dir, vector, row) = pair(rows_count)?;
    assert!(vector.vectorization_enabled());
    assert!(!row.vectorization_enabled());

    let explain = vector.explain("SELECT TIME_BUCKET('60 seconds', ts) AS bucket, COUNT(*) AS n FROM telemetry GROUP BY bucket")?;
    assert!(
        explain.starts_with("VectorTimeBucketAgg"),
        "plan: {explain}"
    );
    let explain = vector.explain(
        "SELECT id, ROW_NUMBER() OVER (PARTITION BY device_id ORDER BY ts) AS rn FROM telemetry",
    )?;
    assert!(explain.starts_with("VectorWindowEval"), "plan: {explain}");

    let queries = [
        "SELECT TIME_BUCKET('60 seconds', ts) AS bucket, COUNT(*) AS n FROM telemetry GROUP BY bucket ORDER BY bucket",
        "SELECT device_id, TIME_BUCKET('2 minutes', ts) AS bucket, COUNT(*) AS n, \
         SUM(metric_val) AS total, AVG(metric_val) AS mean, MIN(metric_val) AS low, MAX(metric_val) AS high \
         FROM telemetry GROUP BY device_id, bucket ORDER BY bucket, device_id",
        "SELECT id, device_id, ts, ROW_NUMBER() OVER (PARTITION BY device_id ORDER BY ts) AS rn, \
         RANK() OVER (PARTITION BY device_id ORDER BY metric_val DESC) AS rk, \
         DENSE_RANK() OVER (PARTITION BY device_id ORDER BY metric_val DESC) AS dr \
         FROM telemetry ORDER BY id",
        "SELECT id, device_id, metric_val, \
         SUM(metric_val) OVER (PARTITION BY device_id ORDER BY ts) AS running, \
         AVG(metric_val) OVER (PARTITION BY device_id ORDER BY ts ROWS BETWEEN 4 PRECEDING AND CURRENT ROW) AS moving \
         FROM telemetry ORDER BY id",
        "SELECT id, COUNT(*) OVER () AS total, MIN(metric_val) OVER (PARTITION BY device_id) AS low, \
         MAX(metric_val) OVER (PARTITION BY device_id) AS high FROM telemetry ORDER BY id",
    ];
    for sql in queries {
        assert_parity(&vector, &row, sql)?;
    }

    // Parameterized half-open timestamp bound pushed into the scan.
    let start = Timestamp::from_nanos(-100_000_000_000);
    let end = Timestamp::from_nanos(200_000_000_000);
    let params = [Value::Timestamp(start), Value::Timestamp(end)];
    let sql = "SELECT device_id, TIME_BUCKET('30 seconds', ts) AS bucket, COUNT(*) AS n \
               FROM telemetry WHERE ts >= $1 AND ts < $2 GROUP BY device_id, bucket ORDER BY bucket, device_id";
    let actual = rows(vector.execute_with_params(sql, &params)?);
    let expected = rows(row.execute_with_params(sql, &params)?);
    assert_eq!(actual, expected, "timestamp-bounded SQL: {sql}");

    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn parity_at_empty_and_single_row_batches() -> Result<(), Box<dyn Error>> {
    compare_all(0)?;
    compare_all(1)
}

#[test]
fn parity_at_batch_boundaries() -> Result<(), Box<dyn Error>> {
    compare_all(127)?;
    compare_all(128)?;
    compare_all(129)
}

#[test]
fn parity_over_multiple_batches() -> Result<(), Box<dyn Error>> {
    compare_all(1024)
}
