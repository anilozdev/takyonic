//! Verification that hot SSTable blocks are served from the bounded LRU cache.

use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_storage::StorageEngine;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-block-cache-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn get_with_borrows_from_memtable_and_sstable() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    {
        let mut tx = engine.begin_read_write();
        tx.put(b"borrowed", vec![1_u8, 2, 3])?;
        tx.commit()?;
    }
    {
        let tx = engine.begin_read_only();
        assert_eq!(
            tx.get_with(b"borrowed", |bytes| bytes.to_vec())?,
            Some(vec![1, 2, 3])
        );
        assert_eq!(tx.get_with(b"absent", |bytes| bytes.len())?, None);
        tx.rollback()?;
    }
    engine.flush()?;
    {
        let tx = engine.begin_read_only();
        let sum = tx.get_with(b"borrowed", |bytes| {
            bytes.iter().map(|byte| u64::from(*byte)).sum::<u64>()
        })?;
        assert_eq!(sum, Some(6));
        tx.rollback()?;
    }
    {
        let mut tx = engine.begin_read_write();
        tx.delete(b"borrowed")?;
        tx.commit()?;
    }
    {
        let tx = engine.begin_read_only();
        assert_eq!(tx.get_with(b"borrowed", |bytes| bytes.len())?, None);
        tx.rollback()?;
    }
    drop(engine);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn repeated_sstable_point_lookups_hit_the_block_cache() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let engine = StorageEngine::open(&dir)?;
    {
        let mut tx = engine.begin_read_write();
        for index in 0..200_u32 {
            tx.put(
                format!("key:{index:04}").into_bytes(),
                format!("value:{index}").into_bytes(),
            )?;
        }
        tx.commit()?;
    }
    engine.flush()?;
    let before = engine.block_cache_stats()?;
    assert_eq!(before.entries, 0);

    for round in 0..3 {
        let tx = engine.begin_read_only();
        for index in 0..200_u32 {
            let key = format!("key:{index:04}");
            let value = tx.get(key.as_bytes())?;
            assert_eq!(value, Some(format!("value:{index}").into_bytes()));
        }
        tx.rollback()?;
        let _ = round;
    }

    let after = engine.block_cache_stats()?;
    assert!(after.entries > 0, "no blocks cached: {after:?}");
    assert!(after.hits > 0, "no cache hits: {after:?}");
    assert!(
        after.bytes <= 16 * 1024 * 1024,
        "cache exceeded bound: {after:?}"
    );
    assert!(
        after.entries <= 256,
        "cache exceeded entry bound: {after:?}"
    );

    let sst_stats = {
        let tx = engine.begin_read_only();
        let _ = tx.get(b"key:0001")?;
        drop(tx);
        engine.stats()?
    };
    assert!(sst_stats.sstable_count >= 1);
    drop(engine);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
