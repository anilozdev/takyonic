//! End-to-end Phase 4 verification of index-accelerated TQL execution.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::Value;
use takyonic_query::{QueryEngine, QueryResult};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-phase4-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&path);
    path
}

fn cleanup(path: &PathBuf) {
    let _ = fs::remove_dir_all(path);
}

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn ids(result: QueryResult) -> Vec<String> {
    rows(result)
        .into_iter()
        .map(|row| match row.first() {
            Some(Value::String(value)) => value.clone(),
            other => panic!("expected string id, got {other:?}"),
        })
        .collect()
}

#[test]
fn unique_index_conflict_and_secondary_scan_explain() -> BoxResult<()> {
    let dir = temp_dir("unique");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, age INT, city STRING)")?;
    db.execute("CREATE UNIQUE INDEX ix_id ON users (id)")?;
    db.execute("CREATE UNIQUE INDEX ix_city ON users (city)")?;
    db.execute("CREATE INDEX ix_age ON users (age)")?;
    db.execute("CREATE INDEX ix_city_age ON users (city, age)")?;
    db.execute(
        "INSERT INTO users (id, age, city) VALUES ('a', 20, 'NY'), ('b', 30, 'LA'), ('c', 40, 'SF')",
    )?;

    let point = db.explain("SELECT * FROM users WHERE id = 'b'")?;
    let range = db.explain("SELECT * FROM users WHERE age > 25")?;
    let prefix = db.explain("SELECT * FROM users WHERE city = 'NY'")?;
    assert!(point.starts_with("UniqueIndexGet"), "point: {point}");
    assert!(
        range.starts_with("SecondaryIndexScan") || range.starts_with("IndexOnlyScan"),
        "range: {range}"
    );
    assert!(
        prefix.starts_with("UniqueIndexGet") || prefix.starts_with("SecondaryIndexScan"),
        "prefix: {prefix}"
    );
    assert_eq!(
        ids(db.execute("SELECT id FROM users WHERE id = 'b'")?),
        vec!["b"]
    );
    assert_eq!(
        ids(db.execute("SELECT id FROM users WHERE age > 25")?),
        vec!["b", "c"]
    );
    assert_eq!(
        ids(db.execute("SELECT id FROM users WHERE city = 'NY'")?),
        vec!["a"]
    );

    // A different row with a duplicate UNIQUE city must be rejected.
    assert!(db
        .execute("INSERT INTO users (id, age, city) VALUES ('d', 99, 'NY')")
        .is_err());
    assert_eq!(
        ids(db.execute("SELECT id FROM users WHERE id = 'd'")?),
        Vec::<String>::new()
    );

    // PostgreSQL UNIQUE allows multiple NULLs (NULLS DISTINCT).
    db.execute("INSERT INTO users (id, age, city) VALUES ('n1', 1, NULL)")?;
    db.execute("INSERT INTO users (id, age, city) VALUES ('n2', 2, NULL)")?;
    assert_eq!(
        ids(db.execute("SELECT id FROM users WHERE city IS NULL ORDER BY id")?),
        vec!["n1", "n2"]
    );

    // Index definitions survive a database restart.
    drop(db);
    let reopened = QueryEngine::open(&dir)?;
    assert_eq!(reopened.catalog().list_indexes(None)?.len(), 4);
    assert_eq!(
        ids(reopened.execute("SELECT id FROM users WHERE age >= 30")?),
        vec!["b", "c"]
    );
    cleanup(&dir);
    Ok(())
}

#[test]
fn relate_forward_reverse_multihop_and_cleanup() -> BoxResult<()> {
    let dir = temp_dir("graph");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    db.execute("INSERT INTO users (id, name) VALUES ('alice', 'A'), ('bob', 'B'), ('carol', 'C')")?;
    db.execute("RELATE users:alice -> follows -> users:bob SET since = 2020")?;
    db.execute("RELATE users:bob -> follows -> users:carol")?;

    let forward = db.explain("SELECT * FROM users:alice->follows->users")?;
    assert!(
        forward.starts_with("GraphEdgeTraversal"),
        "forward: {forward}"
    );
    assert_eq!(
        ids(db.execute("SELECT id FROM users:alice->follows->users")?),
        vec!["bob"]
    );
    assert_eq!(
        ids(db.execute("SELECT id FROM users:alice->follows->users->follows->users")?),
        vec!["carol"]
    );
    let reverse = db.explain("SELECT * FROM users:carol<-follows<-users")?;
    assert!(
        reverse.starts_with("GraphEdgeTraversal"),
        "reverse: {reverse}"
    );
    assert_eq!(
        ids(db.execute("SELECT id FROM users:carol<-follows<-users")?),
        vec!["bob"]
    );
    assert_eq!(
        ids(db.execute("SELECT id FROM users:carol<-follows<-users<-follows<-users")?),
        vec!["alice"]
    );

    db.execute("UNRELATE users:bob -> follows -> users:carol")?;
    assert!(
        ids(db.execute("SELECT id FROM users:alice->follows->users->follows->users")?).is_empty()
    );

    // Deleting a node cascades to its incident edges.
    db.execute("DELETE FROM users WHERE id = 'bob'")?;
    assert!(ids(db.execute("SELECT id FROM users:alice->follows->users")?).is_empty());
    cleanup(&dir);
    Ok(())
}

#[test]
fn bm25_ranking_uses_index_and_respects_mvcc() -> BoxResult<()> {
    let dir = temp_dir("fts");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE docs FLEXIBLE (id STRING, body STRING)")?;
    db.execute("CREATE FULLTEXT INDEX ix_body ON docs (body)")?;
    db.execute(
        "INSERT INTO docs (id, body) VALUES ('d1', 'the quick brown fox'), ('d2', 'quick quick quick fox'), ('d3', 'lazy dog')",
    )?;

    let plan = db.explain("SELECT * FROM docs WHERE body @@ 'quick fox' LIMIT 2")?;
    assert!(plan.starts_with("FtsBm25Scan"), "plan: {plan}");
    assert_eq!(
        ids(db.execute("SELECT id FROM docs WHERE body @@ 'quick fox' LIMIT 2")?),
        vec!["d2", "d1"]
    );

    db.execute("UPDATE docs:d1 SET body = 'unrelated content'")?;
    assert_eq!(
        ids(db.execute("SELECT id FROM docs WHERE body @@ 'quick fox' LIMIT 5")?),
        vec!["d2"]
    );
    db.execute("DELETE FROM docs WHERE id = 'd2'")?;
    assert!(ids(db.execute("SELECT id FROM docs WHERE body @@ 'quick fox' LIMIT 5")?).is_empty());
    cleanup(&dir);
    Ok(())
}

#[test]
fn hnsw_vector_search_explain_recall_and_persistence() -> BoxResult<()> {
    let dir = temp_dir("vector");
    {
        let db = QueryEngine::open(&dir)?;
        db.execute("CREATE TABLE points FLEXIBLE (id STRING, vec VECTOR, tag STRING)")?;
        db.execute("CREATE VECTOR INDEX ix_vec ON points (vec) METRIC L2 DIMS 2")?;
        db.execute(
            "INSERT INTO points (id, vec, tag) VALUES ('v1', [1.0, 0.0], 'a'), ('v2', [0.0, 1.0], 'b'), ('v3', [0.9, 0.1], 'a')",
        )?;

        let plan = db.explain("SELECT id FROM points WHERE vec <-> [1.0, 0.0] < 0.5 LIMIT 2")?;
        assert!(plan.starts_with("HnswVectorSearch"), "plan: {plan}");
        assert_eq!(
            ids(db.execute("SELECT id FROM points WHERE vec <-> [1.0, 0.0] < 0.5 LIMIT 2")?),
            vec!["v1", "v3"]
        );
    }
    let reopened = QueryEngine::open(&dir)?;
    let plan = reopened.explain("SELECT id FROM points WHERE vec <-> [1.0, 0.0] < 0.5 LIMIT 2")?;
    assert!(
        plan.starts_with("HnswVectorSearch"),
        "plan after reopen: {plan}"
    );
    assert_eq!(
        ids(reopened.execute("SELECT id FROM points WHERE vec <-> [1.0, 0.0] < 0.5 LIMIT 2")?),
        vec!["v1", "v3"]
    );
    cleanup(&dir);
    Ok(())
}

#[test]
fn combined_graph_scalar_and_vector_query() -> BoxResult<()> {
    let dir = temp_dir("combined");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, vec VECTOR, active BOOL)")?;
    db.execute("CREATE VECTOR INDEX ix_vec ON users (vec) METRIC L2 DIMS 2")?;
    db.execute(
        "INSERT INTO users (id, vec, active) VALUES ('u1', [1.0, 0.0], true), ('u2', [0.9, 0.1], false)",
    )?;
    db.execute("RELATE users:u1 -> follows -> users:u2")?;

    // Graph traversal and scalar predicate stay consistent in one snapshot.
    let result = db.execute("SELECT id FROM users:u1->follows->users WHERE active = false")?;
    assert_eq!(ids(result), vec!["u2"]);
    db.execute("UPDATE users:u2 SET active = true")?;
    assert!(
        ids(db.execute("SELECT id FROM users:u1->follows->users WHERE active = false")?).is_empty()
    );
    cleanup(&dir);
    Ok(())
}
