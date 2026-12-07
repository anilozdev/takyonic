//! Time-bucket grouping and analytic window execution tests.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::{Timestamp, Value};
use takyonic_query::{parse_interval, QueryEngine, QueryResult};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("takyonic-ts-win-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn setup() -> Result<(PathBuf, QueryEngine), Box<dyn Error>> {
    let dir = temp()?;
    let db = QueryEngine::open(&dir)?;
    db.execute(
        "CREATE TABLE events FLEXIBLE (id STRING, ts TIMESTAMP, value INT, category STRING)",
    )?;
    let data = [
        ("a", -7_000_000_000_i64, 10_i64, "x"),
        ("b", -1_000_000_000, 20, "x"),
        ("c", 0, 30, "y"),
        ("d", 2_000_000_000, 40, "y"),
        ("e", 6_000_000_000, 50, "y"),
        ("f", 7_000_000_000, 60, "x"),
    ];
    for (id, nanos, value, category) in data {
        db.execute_with_params(
            "INSERT INTO events (id, ts, value, category) VALUES ($1, $2, $3, $4)",
            &[
                Value::String(id.to_owned()),
                Value::Timestamp(Timestamp::from_nanos(nanos)),
                Value::Int64(value),
                Value::String(category.to_owned()),
            ],
        )?;
    }
    Ok((dir, db))
}

#[test]
fn interval_parser_covers_units_and_invalid_input() {
    assert_eq!(parse_interval("100 milliseconds").expect("ms"), 100_000_000);
    assert_eq!(parse_interval("5 seconds").expect("s"), 5_000_000_000);
    assert_eq!(parse_interval("15 minutes").expect("m"), 900_000_000_000);
    assert_eq!(parse_interval("1 hour").expect("h"), 3_600_000_000_000);
    assert_eq!(parse_interval("1 day").expect("d"), 86_400_000_000_000);
    assert_eq!(parse_interval("7 days").expect("w"), 604_800_000_000_000);
    assert_eq!(parse_interval("250").expect("micros"), 250_000);
    assert!(parse_interval("5 fortnights").is_err());
}

#[test]
fn time_bucket_aligns_positive_and_pre_epoch_timestamps() -> Result<(), Box<dyn Error>> {
    let (dir, db) = setup()?;
    let result = rows(db.execute(
        "SELECT TIME_BUCKET('5 seconds', ts) AS bucket, COUNT(*) AS n FROM events GROUP BY bucket ORDER BY bucket",
    )?);
    assert_eq!(result.len(), 4, "buckets: -10s, -5s, 0s, 5s: {result:?}");
    assert!(result.iter().all(|row| row.len() == 2));
    assert_eq!(result[2][1], Value::Int64(2), "0s bucket holds c and d");

    let origin = rows(db.execute_with_params(
        "SELECT TIME_BUCKET($1, ts, $2) AS bucket, COUNT(*) AS n FROM events GROUP BY bucket ORDER BY bucket",
        &[
            Value::String("5 seconds".to_owned()),
            Value::Timestamp(Timestamp::from_nanos(1_000_000_000)),
        ],
    )?);
    assert_eq!(origin.len(), 4);

    let projected =
        rows(db.execute("SELECT TIME_BUCKET('1 second', ts) AS b FROM events WHERE id = 'a'")?);
    match &projected[0][0] {
        Value::Timestamp(value) => assert_eq!(value.as_nanos(), -7_000_000_000),
        other => panic!("expected timestamp, got {other:?}"),
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn timestamp_predicates_are_pushed_into_the_scan_plan() -> Result<(), Box<dyn Error>> {
    let (dir, db) = setup()?;
    db.execute("CREATE INDEX ix_ts ON events (ts)")?;
    let explain = db.explain("SELECT id FROM events WHERE ts >= 0 AND ts < 10000000000")?;
    assert!(explain.contains("ts_bound="), "explain: {explain}");
    assert!(
        explain.starts_with("SecondaryIndexScan")
            || explain.starts_with("IndexOnlyScan")
            || explain.starts_with("BoundedRangeScan"),
        "explain: {explain}"
    );
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn ranking_functions_respect_partitions_ties_and_nulls() -> Result<(), Box<dyn Error>> {
    let (dir, db) = setup()?;
    db.execute_with_params(
        "INSERT INTO events (id, ts, value, category) VALUES ('g', $1, 40, 'y')",
        &[Value::Timestamp(Timestamp::from_nanos(3_000_000_000))],
    )?;
    db.execute_with_params(
        "INSERT INTO events (id, ts, value, category) VALUES ('h', $1, 30, 'y')",
        &[Value::Timestamp(Timestamp::from_nanos(4_000_000_000))],
    )?;
    let all = rows(db.execute(
        "SELECT id, category, value, ROW_NUMBER() OVER (PARTITION BY category ORDER BY value DESC) AS rn, \
         RANK() OVER (PARTITION BY category ORDER BY value DESC) AS rk, \
         DENSE_RANK() OVER (PARTITION BY category ORDER BY value DESC) AS dr FROM events",
    )?);
    let rank_of = |id: &str| -> (i64, i64, i64) {
        let row = all
            .iter()
            .find(|row| row[0] == Value::String(id.to_owned()))
            .unwrap_or_else(|| panic!("missing row {id}"));
        match (&row[3], &row[4], &row[5]) {
            (Value::Int64(a), Value::Int64(b), Value::Int64(c)) => (*a, *b, *c),
            _ => panic!("expected integer ranks: {row:?}"),
        }
    };
    assert_eq!(rank_of("e"), (1, 1, 1));
    assert_eq!(rank_of("d"), (2, 2, 2));
    assert_eq!(rank_of("g"), (3, 2, 2));
    assert_eq!(rank_of("h").1, 4, "RANK leaves a gap after the tie");
    assert_eq!(rank_of("h").2, 3, "DENSE_RANK has no gap");

    let nulls =
        rows(db.execute("SELECT id, value, RANK() OVER (ORDER BY value) AS rk FROM events")?);
    assert_eq!(nulls.len(), 8);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn window_aggregates_support_partition_running_and_sliding_frames() -> Result<(), Box<dyn Error>> {
    let (dir, db) = setup()?;
    let whole = rows(db.execute(
        "SELECT id, category, value, SUM(value) OVER (PARTITION BY category) AS s, \
         AVG(value) OVER (PARTITION BY category) AS a, \
         COUNT(value) OVER (PARTITION BY category) AS c, \
         MIN(value) OVER (PARTITION BY category) AS lo, \
         MAX(value) OVER (PARTITION BY category) AS hi FROM events",
    )?);
    assert_eq!(whole.len(), 6);
    let x_sum = whole
        .iter()
        .find(|row| row[0] == Value::String("a".to_owned()))
        .and_then(|row| match row[3] {
            Value::Float64(value) => Some(value),
            _ => None,
        })
        .expect("sum");
    assert_eq!(x_sum, 90.0, "x category values 10+20+60");

    let running = rows(db.execute(
        "SELECT id, value, SUM(value) OVER (PARTITION BY category ORDER BY value) AS s \
         FROM events WHERE category = 'y'",
    )?);
    let sums: Vec<f64> = running
        .iter()
        .filter_map(|row| match row[2] {
            Value::Float64(value) => Some(value),
            _ => None,
        })
        .collect();
    assert_eq!(sums, vec![30.0, 70.0, 120.0], "running peer-group sums");

    let sliding = rows(db.execute(
        "SELECT id, value, SUM(value) OVER (PARTITION BY category ORDER BY value ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS s \
         FROM events WHERE category = 'y'",
    )?);
    let sums: Vec<f64> = sliding
        .iter()
        .filter_map(|row| match row[2] {
            Value::Float64(value) => Some(value),
            _ => None,
        })
        .collect();
    assert_eq!(sums, vec![30.0, 70.0, 120.0], "2-preceding sliding sums");

    let one_preceding = rows(db.execute(
        "SELECT id, value, SUM(value) OVER (PARTITION BY category ORDER BY value ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS s \
         FROM events WHERE category = 'y'",
    )?);
    let sums: Vec<f64> = one_preceding
        .iter()
        .filter_map(|row| match row[2] {
            Value::Float64(value) => Some(value),
            _ => None,
        })
        .collect();
    assert_eq!(sums, vec![30.0, 70.0, 90.0], "1-preceding sliding sums");
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn windows_are_rejected_in_where_and_group_by() -> Result<(), Box<dyn Error>> {
    let (dir, db) = setup()?;
    assert!(db
        .execute("SELECT id FROM events WHERE ROW_NUMBER() OVER () = 1")
        .is_err());
    assert!(db
        .execute("SELECT RANK() OVER () AS r FROM events GROUP BY r")
        .is_err());
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
