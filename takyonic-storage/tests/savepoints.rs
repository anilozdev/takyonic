//! Savepoint restore of a transaction write set.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_storage::StorageEngine;

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> BoxResult<PathBuf> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("takyonic-savepoint-{}-{id}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn rollback_to_savepoint_restores_the_write_set() -> BoxResult<()> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    let mut tx = engine.begin_read_write();
    tx.put(b"keep".to_vec(), b"1".to_vec())?;
    tx.savepoint("sp_1".to_owned())?;
    tx.put(b"later".to_vec(), b"2".to_vec())?;
    tx.put(b"keep".to_vec(), b"changed".to_vec())?;
    assert_eq!(tx.get(b"later")?, Some(b"2".to_vec()));
    assert_eq!(tx.get(b"keep")?, Some(b"changed".to_vec()));

    tx.rollback_to_savepoint("sp_1")?;
    assert_eq!(tx.get(b"later")?, None);
    assert_eq!(tx.get(b"keep")?, Some(b"1".to_vec()));

    tx.put(b"after".to_vec(), b"3".to_vec())?;
    tx.release_savepoint("sp_1")?;
    tx.commit()?;

    let reader = engine.begin_read_only();
    assert_eq!(reader.get(b"keep")?, Some(b"1".to_vec()));
    assert_eq!(reader.get(b"later")?, None);
    assert_eq!(reader.get(b"after")?, Some(b"3".to_vec()));
    reader.rollback()?;
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn storage_savepoint_example_uses_a_unique_target_name() {
    let example = include_str!("../examples/storage_savepoint.rs");
    assert!(example.contains("tx.savepoint(\"sp_1\")"));
    assert!(
        !std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples/savepoint.rs")
            .exists(),
        "takyonic-storage example target must not reuse the takyonic-net savepoint name"
    );
}

#[test]
fn unknown_savepoint_is_rejected() -> BoxResult<()> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    let mut tx = engine.begin_read_write();
    assert!(tx.rollback_to_savepoint("missing").is_err());
    assert!(tx.release_savepoint("missing").is_err());
    tx.rollback()?;
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
