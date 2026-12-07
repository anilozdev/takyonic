//! End-to-end SSTable block compression: flush, reopen, compaction, MVCC
//! lookups, snapshots, and corrupted-frame rejection.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_storage::{
    decode_block_frame, CompressionCodec, SsTableReader, StorageConfig, StorageEngine,
    StorageError, SSTABLE_HEADER_SIZE,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-compress-{tag}-{}-{id}",
        std::process::id()
    ));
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

fn value_for(index: u32) -> String {
    format!("device-042|reading-{index:06}|status=OK|{}", "x".repeat(64))
}

fn populate(engine: &StorageEngine, start: u32, rows: u32) -> Result<(), Box<dyn Error>> {
    let mut tx = engine.begin_read_write();
    for index in start..(start + rows) {
        let key = format!("sensor:{index:06}");
        tx.put(key.into_bytes(), value_for(index).into_bytes())?;
    }
    tx.commit()?;
    engine.flush()?;
    Ok(())
}

fn verify_lookups(engine: &StorageEngine, rows: u32) -> Result<(), Box<dyn Error>> {
    let read = engine.begin_read_only();
    let key = format!("sensor:{:06}", rows - 1).into_bytes();
    assert_eq!(
        read.get_with(&key, |bytes| bytes.to_vec())?,
        Some(value_for(rows - 1).into_bytes())
    );
    let found = read.range_scan(b"sensor:000000", b"sensor:000020", 100)?;
    assert_eq!(found.len(), 20);
    assert!(found.iter().all(|entry| entry.value.is_some()));
    Ok(())
}

#[test]
fn compressed_flush_reopen_compaction_and_snapshot() -> Result<(), Box<dyn Error>> {
    let dir = temp("lz4")?;
    let engine =
        StorageEngine::open_with_config(&dir, StorageConfig::new(CompressionCodec::Lz4Fast))?;
    populate(&engine, 0, 200)?;
    populate(&engine, 200, 200)?;

    let stats = engine.storage_stats()?;
    assert_eq!(stats.sstable_count, 2);
    assert!(
        stats.blocks_compressed > 0,
        "expected LZ4 blocks: {stats:?}"
    );
    assert!(
        stats.compression_ratio() < 0.9,
        "ratio: {}",
        stats.compression_ratio()
    );
    assert!(stats.disk_bytes > 0);
    verify_lookups(&engine, 400)?;

    // Decompressed bytes are cached: a repeated point lookup must not read
    // the block from disk a second time.
    let before = engine.block_cache_stats()?;
    verify_lookups(&engine, 400)?;
    let after = engine.block_cache_stats()?;
    assert!(after.hits > before.hits);
    assert_eq!(after.misses, before.misses);

    // Counters survive a reopen because they live in the CRC-protected index.
    let expected_ratio = stats.compression_ratio();
    drop(engine);
    let reopened = StorageEngine::open(&dir)?;
    let restored = reopened.storage_stats()?;
    assert_eq!(restored.blocks_compressed, stats.blocks_compressed);
    assert_eq!(restored.raw_bytes_written, stats.raw_bytes_written);
    assert!((restored.compression_ratio() - expected_ratio).abs() < f64::EPSILON);
    verify_lookups(&reopened, 400)?;

    // Compaction re-compresses the merged output and preserves reads.
    assert!(reopened.compact()?.is_some());
    let compacted = reopened.storage_stats()?;
    assert_eq!(compacted.sstable_count, 1);
    assert!(compacted.blocks_compressed > 0);
    verify_lookups(&reopened, 400)?;

    // TKSNAPV1 export/restore over compressed SSTables.
    let image = reopened.export_snapshot()?;
    let target = temp("restore")?;
    let restored_engine =
        StorageEngine::open_with_config(&target, StorageConfig::new(CompressionCodec::Lz4Fast))?;
    restored_engine.install_snapshot(&image)?;
    verify_lookups(&restored_engine, 400)?;
    drop(restored_engine);
    drop(reopened);
    fs::remove_dir_all(&dir)?;
    fs::remove_dir_all(&target)?;
    Ok(())
}

#[test]
fn raw_codec_stores_blocks_without_expansion() -> Result<(), Box<dyn Error>> {
    let dir = temp("raw")?;
    let engine = StorageEngine::open_with_config(&dir, StorageConfig::new(CompressionCodec::None))?;
    populate(&engine, 0, 100)?;
    let stats = engine.storage_stats()?;
    assert_eq!(stats.blocks_compressed, 0);
    assert!(stats.blocks_stored_raw > 0);
    assert_eq!(stats.compression_ratio(), 1.0);
    verify_lookups(&engine, 100)?;
    drop(engine);
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn corrupted_block_frame_is_rejected_on_read() -> Result<(), Box<dyn Error>> {
    let dir = temp("corrupt")?;
    let engine = StorageEngine::open(&dir)?;
    populate(&engine, 0, 64)?;
    drop(engine);

    let path = sstable_path(&dir)?;
    let mut bytes = fs::read(&path)?;
    bytes[SSTABLE_HEADER_SIZE + 7] ^= 0x55; // corrupt the frame header
    let bad_path = dir.join("sst-77-L0.sst");
    fs::write(&bad_path, &bytes)?;

    let reader = SsTableReader::open(&bad_path)?;
    let result = reader.iter_entries();
    assert!(
        matches!(result, Err(StorageError::CorruptBlock { .. })),
        "expected CorruptBlock, got {result:?}"
    );

    // The same bytes presented directly to the frame decoder are rejected
    // as structured corruption before any decompression.
    let frame = &bytes[SSTABLE_HEADER_SIZE..SSTABLE_HEADER_SIZE + 64];
    assert!(matches!(
        decode_block_frame(frame),
        Err(StorageError::Corruption { .. })
    ));
    drop(reader);
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn compacted_tables_keep_resident_stats_consistent() -> Result<(), Box<dyn Error>> {
    let dir = temp("cycle")?;
    let engine = StorageEngine::open(&dir)?;
    for base in [0_u32, 50, 100] {
        populate(&engine, base, 50)?;
    }
    let before = engine.storage_stats()?;
    assert!(before.blocks_compressed + before.blocks_stored_raw > 0);
    assert!(engine.compact()?.is_some());
    let after = engine.storage_stats()?;
    assert_eq!(after.sstable_count, 1);
    assert!(after.blocks_compressed + after.blocks_stored_raw > 0);
    verify_lookups(&engine, 150)?;
    drop(engine);
    fs::remove_dir_all(&dir)?;
    Ok(())
}
