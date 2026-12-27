//! Rolls a storage transaction back to a named savepoint.

use std::error::Error;

use takyonic_storage::StorageEngine;

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("takyonic-savepoint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let engine = StorageEngine::open(&dir)?;
    let mut tx = engine.begin_read_write();
    tx.put(b"keep".to_vec(), b"1".to_vec())?;
    tx.savepoint("sp_1")?;
    tx.put(b"later".to_vec(), b"2".to_vec())?;
    tx.rollback_to_savepoint("sp_1")?;
    assert_eq!(tx.get(b"keep")?, Some(b"1".to_vec()));
    assert_eq!(tx.get(b"later")?, None);
    tx.release_savepoint("sp_1")?;
    tx.commit()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
