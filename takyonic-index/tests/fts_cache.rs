//! MVCC-epoch posting cache invalidation across FTS writes.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use takyonic_core::TableId;
use takyonic_index::{FtsPostingCache, FullTextIndex};
use takyonic_storage::{StorageEngine, StorageError};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("takyonic-fts-cache-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn posting_cache_invalidates_on_update_and_delete() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    let cache = Arc::new(FtsPostingCache::new());
    let index = FullTextIndex::new(TableId::new(1), 7).with_cache(Arc::clone(&cache));

    {
        let mut tx = engine.begin_read_write();
        index.index_document(&mut tx, b"doc1", &["alpha beta"])?;
        index.index_document(&mut tx, b"doc2", &["alpha gamma"])?;
        tx.commit()?;
    }
    {
        let tx = engine.begin_read_only();
        let hits = index.search(&tx, "alpha", 5)?;
        assert_eq!(hits.len(), 2);
        tx.rollback()?;
    }
    let warm = cache.stats();
    assert!(warm.fills >= 1);
    assert!(warm.hits == 0);

    // A second search is served without touching storage.
    {
        let tx = engine.begin_read_only();
        assert_eq!(index.search(&tx, "alpha", 5)?.len(), 2);
        tx.rollback()?;
    }
    assert!(cache.stats().hits >= 1);

    // Replace doc1's terms; the epoch must invalidate stale postings.
    {
        let mut tx = engine.begin_read_write();
        index.delete_document(&mut tx, b"doc1")?;
        index.index_document(&mut tx, b"doc1", &["delta epsilon"])?;
        tx.commit()?;
    }
    assert!(cache.stats().epoch >= warm.epoch + 2);
    {
        let tx = engine.begin_read_only();
        assert_eq!(index.search(&tx, "alpha", 5)?.len(), 1);
        assert_eq!(index.search(&tx, "delta", 5)?.len(), 1);
        tx.rollback()?;
    }

    // Delete doc2 under concurrent read traffic; results stay MVCC-correct.
    std::thread::scope(|scope| {
        let reader_engine = engine.clone();
        let reader_index = index.clone();
        let reader = scope.spawn(move || -> Result<(), StorageError> {
            for _ in 0..8 {
                let tx = reader_engine.begin_read_only();
                let hits = reader_index.search(&tx, "alpha", 5).map_err(|error| {
                    StorageError::InvalidTransactionState {
                        message: error.to_string(),
                    }
                })?;
                assert!(hits.len() <= 2);
                tx.rollback()?;
            }
            Ok(())
        });
        let mut tx = engine.begin_read_write();
        index.delete_document(&mut tx, b"doc2").map_err(|error| {
            StorageError::InvalidTransactionState {
                message: error.to_string(),
            }
        })?;
        tx.commit()?;
        reader.join().map_err(|_| "reader panicked")??;
        Ok::<(), Box<dyn Error>>(())
    })?;
    {
        let tx = engine.begin_read_only();
        assert!(index.search(&tx, "alpha", 5)?.is_empty());
        tx.rollback()?;
    }
    assert!(cache.stats().epoch >= warm.epoch + 2);

    drop(engine);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
