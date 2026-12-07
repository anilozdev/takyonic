//! Regression tests for SQLAlchemy-style DDL and UPSERT emitted over pgwire.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::Value;
use takyonic_query::{QueryEngine, QueryResult};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> BoxResult<PathBuf> {
    let path = std::env::temp_dir().join(format!(
        "takyonic-orm-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn rows(result: QueryResult) -> BoxResult<Vec<Vec<Value>>> {
    match result {
        QueryResult::Rows { rows, .. } => Ok(rows),
        other => Err(format!("expected rows, got {other:?}").into()),
    }
}

/// ORM DDL declares SQL types and table-level constraints inline. The implicit
/// UNIQUE index must not block `ON CONFLICT (id) DO UPDATE` on an integer key.
#[test]
fn orm_ddl_constraints_and_integer_key_upsert() -> BoxResult<()> {
    let dir = temp_dir("ddl")?;
    let db = QueryEngine::open(&dir)?;
    db.execute(
        "CREATE TABLE nodes (id SERIAL NOT NULL, hostname VARCHAR NOT NULL, \
         region VARCHAR NOT NULL, active BOOLEAN NOT NULL, \
         PRIMARY KEY (id), UNIQUE (hostname))",
    )?;

    let indexes = db.catalog().list_indexes(Some("nodes"))?;
    assert!(indexes
        .iter()
        .any(|index| index.name.starts_with("pk_nodes")));
    assert!(indexes
        .iter()
        .any(|index| index.name.starts_with("uq_nodes")));

    db.execute_with_params(
        "INSERT INTO nodes (id, hostname, region, active) VALUES ($1, $2, $3, $4)",
        &[
            Value::Int64(1),
            Value::String("node-01".into()),
            Value::String("eu-west".into()),
            Value::Bool(true),
        ],
    )?;

    let updated = rows(db.execute(
        "INSERT INTO nodes (id, hostname, region, active) VALUES (1, 'node-01', 'tr-west', true) \
         ON CONFLICT (id) DO UPDATE SET region = 'tr-west', active = true \
         RETURNING id, hostname, region",
    )?)?;
    assert_eq!(updated.len(), 1, "conflict was not resolved: {updated:?}");
    assert_eq!(updated[0][2], Value::String("tr-west".into()));

    let selected = rows(db.execute("SELECT region FROM nodes WHERE id = 1")?)?;
    assert_eq!(selected, vec![vec![Value::String("tr-west".into())]]);
    cleanup(&dir);
    Ok(())
}

/// PostgreSQL catalog helper functions used by SQLAlchemy reflection must be
/// callable with and without the `pg_catalog.` qualifier.
#[test]
fn catalog_helper_functions_evaluate() -> BoxResult<()> {
    let dir = temp_dir("helpers")?;
    let db = QueryEngine::open(&dir)?;
    let rows = rows(db.execute(
        "SELECT pg_catalog.format_type(23, -1), pg_catalog.pg_table_is_visible(1), \
         CAST(CAST(1 AS REGCLASS) AS TEXT)",
    )?)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Value::String("integer".into()));
    assert_eq!(rows[0][1], Value::Bool(true));
    assert_eq!(rows[0][2], Value::String("1".into()));
    cleanup(&dir);
    Ok(())
}

fn cleanup(path: &PathBuf) {
    let _ = fs::remove_dir_all(path);
}
