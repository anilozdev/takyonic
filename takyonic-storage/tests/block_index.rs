//! Resident block-index and in-memory Zone-Map pruning verification.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use takyonic_storage::{BlockCache, SsTableReader, StorageEngine};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-block-index-{}-{id}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn sstable_path(dir: &PathBuf) -> Result<PathBuf, Box<dyn Error>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("sst-") && name.ends_with(".sst") {
            return Ok(entry.path());
        }
    }
    Err("no SSTable found".into())
}

#[test]
fn open_loads_index_without_populating_block_cache() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    {
        let mut tx = engine.begin_read_write();
        for index in 0..32_u32 {
            tx.put(format!("k:{index:04}").into_bytes(), vec![index as u8; 64])?;
        }
        tx.commit()?;
    }
    engine.flush()?;
    let path = sstable_path(&dir)?;
    let cache = Arc::new(BlockCache::default());
    let reader = SsTableReader::open_with_cache(&path, Some(Arc::clone(&cache)))?;
    assert_eq!(reader.stats().blocks_total, 1);
    let stats = cache.stats()?;
    assert_eq!(
        stats.entries, 0,
        "index loading must not populate BlockCache"
    );
    assert_eq!(stats.misses, 0, "index loading must not probe BlockCache");
    drop(reader);
    drop(engine);
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn out_of_range_key_and_timestamp_queries_prune_in_memory() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    {
        let mut tx = engine.begin_read_write();
        for index in 0..32_u32 {
            tx.put(format!("k:{index:04}").into_bytes(), vec![index as u8; 64])?;
        }
        tx.commit()?;
    }
    engine.flush()?;
    let path = sstable_path(&dir)?;
    let cache = Arc::new(BlockCache::default());
    let reader = SsTableReader::open_with_cache(&path, Some(Arc::clone(&cache)))?;
    let before = cache.stats()?;

    let missing = reader.range_scan(b"zzzz", b"zzzzz", 1_000_000, 64)?;
    assert!(missing.is_empty());
    let after_key = reader.stats();
    assert!(after_key.blocks_pruned_by_zone > 0);
    assert_eq!(after_key.blocks_read, 0);
    assert_eq!(cache.stats()?.misses, before.misses);

    // Every block's min_ts is the commit timestamp (1), so a read timestamp
    // of 0 cannot see any version; pruning happens before any cache probe.
    let rows = reader.range_scan(b"k:0000", b"k:9999", 0, 64)?;
    assert!(rows.is_empty());
    let after_ts = reader.stats();
    assert!(after_ts.blocks_pruned_by_zone > after_key.blocks_pruned_by_zone);
    assert_eq!(after_ts.blocks_read, 0);
    assert_eq!(cache.stats()?.misses, before.misses);
    assert_eq!(cache.stats()?.entries, 0);

    drop(reader);
    drop(engine);
    fs::remove_dir_all(&dir)?;
    Ok(())
}
