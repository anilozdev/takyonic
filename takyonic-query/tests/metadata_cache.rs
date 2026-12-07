//! Verification that TQL planning resolves metadata from memory after warm-up.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_query::QueryEngine;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-meta-cache-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn read_only_plans_resolve_catalog_and_stats_from_memory() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE docs FLEXIBLE (id STRING, body STRING, category STRING)")?;
    db.execute("CREATE INDEX ix_cat ON docs (category)")?;
    db.execute("CREATE FULLTEXT INDEX ix_body ON docs (body)")?;
    db.execute(
        "INSERT INTO docs (id, body, category) VALUES ('d1', 'alpha beta', 'a'), ('d2', 'beta gamma', 'b')",
    )?;
    db.execute("ANALYZE TABLE docs")?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING)")?;
    db.execute("INSERT INTO users (id) VALUES ('u1'), ('u2')")?;
    db.execute("RELATE users:u1 -> follows -> users:u2")?;

    let cases = [
        ("PointGet", "SELECT id FROM docs WHERE id = 'd1'"),
        ("IndexOnlyScan", "SELECT id FROM docs WHERE category = 'a'"),
        (
            "FtsBm25Scan",
            "SELECT id FROM docs WHERE body @@ 'beta' LIMIT 2",
        ),
        (
            "GraphEdgeTraversal",
            "SELECT id FROM users:u1->follows->users",
        ),
    ];
    // Lazy warm-up: the first access per table/epoch legitimately fills the
    // cache from storage; subsequent planning must stay entirely in memory.
    for (_, sql) in &cases {
        std::hint::black_box(db.explain(sql)?);
        std::hint::black_box(db.execute(sql)?);
    }
    let before = db.cache_stats();

    for (expected, sql) in cases {
        let plan = db.explain(sql)?;
        assert!(plan.starts_with(expected), "plan for '{sql}': {plan}");
        std::hint::black_box(db.execute(sql)?);
        std::hint::black_box(db.execute(sql)?);
    }

    let after = db.cache_stats();
    assert_eq!(
        after.catalog_fills, before.catalog_fills,
        "catalog was read from _sys/ during planning"
    );
    assert_eq!(
        after.stats_fills, before.stats_fills,
        "statistics were read from _sys/ during planning"
    );
    assert!(
        after.hits > before.hits,
        "no in-memory metadata hits: {after:?}"
    );

    let epoch = after.epoch;
    db.execute("CREATE TABLE extra FLEXIBLE (id STRING)")?;
    assert_eq!(db.cache_stats().epoch, epoch + 1, "DDL did not bump epoch");
    std::hint::black_box(db.execute("SELECT id FROM extra")?);

    drop(db);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
