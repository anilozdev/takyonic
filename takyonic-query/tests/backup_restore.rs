//! End-to-end TQL `BACKUP TO` / `RESTORE FROM` verification.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::Value;
use takyonic_query::{QueryEngine, QueryResult};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-backup-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

fn setup() -> Result<(PathBuf, QueryEngine), Box<dyn Error>> {
    let dir = temp("db")?;
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE docs FLEXIBLE (id STRING, body STRING, category STRING, vec VECTOR)")?;
    db.execute("CREATE INDEX ix_category ON docs (category)")?;
    db.execute("CREATE FULLTEXT INDEX ix_body ON docs (body)")?;
    db.execute("CREATE VECTOR INDEX ix_vec ON docs (vec) METRIC L2 DIMS 3")?;
    db.execute("CREATE TABLE nodes FLEXIBLE (id STRING, name STRING)")?;
    db.execute("INSERT INTO nodes (id, name) VALUES ('n1', 'one'), ('n2', 'two')")?;
    db.execute("RELATE nodes:n1 -> follows -> nodes:n2")?;
    for (id, body, category, vector) in [
        ("d1", "alpha beta", "a", vec![1.0_f32, 0.0, 0.0]),
        ("d2", "beta gamma", "b", vec![0.0, 1.0, 0.0]),
        ("d3", "alpha gamma", "a", vec![0.0, 0.0, 1.0]),
    ] {
        db.execute_with_params(
            "INSERT INTO docs (id, body, category, vec) VALUES ($1, $2, $3, $4)",
            &[
                Value::String(id.to_owned()),
                Value::String(body.to_owned()),
                Value::String(category.to_owned()),
                Value::Vector(vector),
            ],
        )?;
    }
    db.execute("ANALYZE TABLE docs")?;
    // Warm both caches before the backup so restoration must invalidate them.
    let _ = db.execute("SELECT id FROM docs WHERE category = 'a'")?;
    let _ = db.execute("SELECT id FROM docs WHERE body @@ 'beta'")?;
    Ok((dir, db))
}

#[test]
fn backup_and_restore_round_trip_all_index_types_and_invalidates_caches(
) -> Result<(), Box<dyn Error>> {
    let (dir, db) = setup()?;
    let backup = dir.join("snapshot.tksnap");
    let path_literal = backup.to_string_lossy().into_owned();
    let result = rows(db.execute(&format!("BACKUP DATABASE TO '{path_literal}'"))?);
    assert_eq!(result.len(), 1);
    assert!(fs::metadata(&backup)?.len() > 100);
    assert!(result[0][0] == Value::String(path_literal.clone()));

    let before_epoch = db.cache_stats().epoch;
    let before_fts_epoch = db.fts_cache_stats().epoch;

    // Mutate live state after the backup; restoration must undo it.
    db.execute("DELETE FROM docs WHERE id = 'd1'")?;
    db.execute("INSERT INTO docs (id, body, category) VALUES ('d4', 'delta', 'c')")?;
    db.execute("DROP TABLE nodes")?;

    let restore = rows(db.execute_with_params(
        "RESTORE DATABASE FROM $1",
        &[Value::String(path_literal.clone())],
    )?);
    assert_eq!(restore.len(), 1);
    assert!(db.cache_stats().epoch > before_epoch);
    assert!(db.fts_cache_stats().epoch > before_fts_epoch);

    let docs = rows(db.execute("SELECT id FROM docs ORDER BY id")?);
    assert_eq!(
        docs,
        vec![
            vec![Value::String("d1".to_owned())],
            vec![Value::String("d2".to_owned())],
            vec![Value::String("d3".to_owned())],
        ]
    );
    assert_eq!(
        rows(db.execute("SELECT id FROM docs WHERE category = 'a'")?).len(),
        2,
        "secondary index restored"
    );
    assert_eq!(
        rows(db.execute("SELECT id FROM docs WHERE body @@ 'beta'")?).len(),
        2,
        "FTS index restored and posting cache invalidated"
    );
    assert_eq!(
        rows(db.execute("SELECT id FROM nodes:n1->follows->nodes")?),
        vec![vec![Value::String("n2".to_owned())]],
        "graph edges restored"
    );
    let vectors = rows(db.execute("SELECT id FROM docs WHERE vec <-> [1.0, 0.0, 0.0] < 0.1")?);
    assert_eq!(vectors.len(), 1, "HNSW index restored");

    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn truncated_and_crc_corrupt_backups_are_rejected_without_mutating_state(
) -> Result<(), Box<dyn Error>> {
    let (dir, db) = setup()?;
    let backup = dir.join("good.tksnap");
    let path = backup.to_string_lossy().into_owned();
    db.execute(&format!("BACKUP TO '{path}'"))?;
    let original = fs::read(&backup)?;

    let truncated = dir.join("truncated.tksnap");
    fs::write(&truncated, &original[..original.len() - 8])?;
    let truncated_path = truncated.to_string_lossy().into_owned();
    assert!(db
        .execute(&format!("RESTORE FROM '{truncated_path}'"))
        .is_err());

    let corrupt = dir.join("corrupt.tksnap");
    let mut bytes = original.clone();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF;
    fs::write(&corrupt, bytes)?;
    let corrupt_path = corrupt.to_string_lossy().into_owned();
    assert!(db
        .execute(&format!("RESTORE FROM '{corrupt_path}'"))
        .is_err());

    assert!(db
        .execute(&format!(
            "RESTORE FROM '{}/missing.tksnap'",
            dir.to_string_lossy()
        ))
        .is_err());

    assert_eq!(
        rows(db.execute("SELECT id FROM docs ORDER BY id")?).len(),
        3
    );
    assert_eq!(
        rows(db.execute("SELECT id FROM nodes:n1->follows->nodes")?).len(),
        1,
        "live state untouched by rejected restores"
    );

    fs::remove_dir_all(&dir)?;
    Ok(())
}
