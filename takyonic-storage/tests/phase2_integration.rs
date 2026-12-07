//! End-to-end Phase 2 verification through the public `takyonic-storage` API.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

use takyonic_core::TableId;
use takyonic_storage::{encode_mvcc_key, SsTableReader, StorageEngine, StorageError};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-phase2-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&path);
    path
}

fn cleanup(path: &PathBuf) {
    let _ = fs::remove_dir_all(path);
}

fn sst_paths(dir: &PathBuf) -> BoxResult<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(".sst") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

#[test]
fn end_to_end_persistence_survives_drop_and_reopen() -> BoxResult<()> {
    let dir = temp_dir("persist");
    {
        let engine = StorageEngine::open(&dir)?;
        let mut tx = engine.begin_read_write();
        tx.put(b"user:1".to_vec(), b"alice".to_vec())?;
        tx.put(b"user:2".to_vec(), b"bob".to_vec())?;
        tx.commit()?;

        let mut delete = engine.begin_read_write();
        delete.delete(b"user:2".to_vec())?;
        delete.commit()?;
        engine.flush()?;
        assert_eq!(engine.stats()?.sstable_count, 1);
    } // engine dropped without an explicit close

    let reopened = StorageEngine::open(&dir)?;
    let reader = reopened.begin_read_only();
    assert_eq!(reader.get(b"user:1")?, Some(b"alice".to_vec()));
    assert_eq!(reader.get(b"user:2")?, None);
    let scan = reader.prefix_scan(b"user:", 10)?;
    assert_eq!(scan.len(), 1);
    assert_eq!(scan[0].key, b"user:1");
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}

/// A committed tombstone in a newer SSTable must mask an older committed
/// version in an earlier SSTable during both prefix and bounded range scans.
#[test]
fn committed_tombstone_masks_older_sstable_version() -> BoxResult<()> {
    let dir = temp_dir("tombstone-mask");
    let engine = StorageEngine::open(&dir)?;
    let mut put = engine.begin_read_write();
    put.put(b"u:1".to_vec(), b"alice".to_vec())?;
    put.put(b"u:2".to_vec(), b"bob".to_vec())?;
    put.commit()?;
    engine.flush()?;

    let mut delete = engine.begin_read_write();
    delete.delete(b"u:1".to_vec())?;
    delete.commit()?;
    engine.flush()?;

    let reader = engine.begin_read_only();
    assert_eq!(reader.get(b"u:1")?, None);
    let by_prefix = reader.prefix_scan(b"u:", 10)?;
    assert_eq!(
        by_prefix.len(),
        1,
        "deleted key reappeared in prefix scan: {by_prefix:?}"
    );
    assert_eq!(by_prefix[0].key, b"u:2");
    let by_range = reader.range_scan(b"u:", b"u;", 10)?;
    assert_eq!(
        by_range.len(),
        1,
        "deleted key reappeared in range scan: {by_range:?}"
    );
    assert_eq!(by_range[0].key, b"u:2");
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn snapshot_reads_stay_consistent_across_flush_and_compaction() -> BoxResult<()> {
    let dir = temp_dir("snapshot");
    let engine = StorageEngine::open(&dir)?;

    let mut first = engine.begin_read_write();
    first.put(b"key", b"old")?;
    first.commit()?;

    let reader = engine.begin_read_only();
    assert_eq!(reader.get(b"key")?, Some(b"old".to_vec()));

    let mut second = engine.begin_read_write();
    second.put(b"key", b"new")?;
    second.commit()?;
    engine.flush()?;
    assert_eq!(reader.get(b"key")?, Some(b"old".to_vec()));

    let fresh = engine.begin_read_only();
    assert_eq!(fresh.get(b"key")?, Some(b"new".to_vec()));
    fresh.rollback()?;

    // Compaction must retain the old base version for the pinned reader.
    engine.compact()?;
    assert_eq!(reader.get(b"key")?, Some(b"old".to_vec()));
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn concurrent_writer_is_rejected_by_first_committer_wins() -> BoxResult<()> {
    let dir = temp_dir("conflict");
    let engine = StorageEngine::open(&dir)?;
    let mut a = engine.begin_read_write();
    let mut b = engine.begin_read_write();
    a.put(b"account", b"from-a")?;
    b.put(b"account", b"from-b")?;

    let info = a.commit()?;
    assert_eq!(info.writes, 1);
    let conflict = b.commit();
    assert!(matches!(conflict, Err(StorageError::WriteConflict { .. })));

    let reader = engine.begin_read_only();
    assert_eq!(reader.get(b"account")?, Some(b"from-a".to_vec()));
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn concurrent_readers_keep_their_snapshot_while_a_writer_commits() -> BoxResult<()> {
    let dir = temp_dir("threads");
    let engine = StorageEngine::open(&dir)?;
    let mut initial = engine.begin_read_write();
    initial.put(b"shared", b"v0")?;
    initial.commit()?;
    let reader = engine.begin_read_only();

    let (sender, receiver) = mpsc::channel();
    let writer_engine = engine.clone();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let mut writer = writer_engine.begin_read_write();
            writer.put(b"shared", b"v1").expect("put");
            writer.commit().expect("commit");
            sender.send(()).expect("signal");
        });
        receiver.recv().expect("writer finished");
    });

    // The pinned reader still sees its snapshot; a new reader sees the commit.
    assert_eq!(reader.get(b"shared")?, Some(b"v0".to_vec()));
    let fresh = engine.begin_read_only();
    assert_eq!(fresh.get(b"shared")?, Some(b"v1".to_vec()));
    fresh.rollback()?;
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn bloom_negatives_and_zone_maps_skip_block_reads() -> BoxResult<()> {
    let dir = temp_dir("pruning");
    let engine = StorageEngine::open(&dir)?;
    let mut tx = engine.begin_read_write();
    for index in 0..300_u32 {
        let key = format!("key:{index:05}");
        tx.put(key.into_bytes(), format!("value-{index}").into_bytes())?;
    }
    tx.commit()?;
    engine.flush()?;

    let paths = sst_paths(&dir)?;
    assert_eq!(paths.len(), 1);
    let reader = SsTableReader::open(&paths[0])?;
    assert!(reader.stats().blocks_total > 1);

    assert_eq!(reader.get(b"never-inserted", 100)?, None);
    assert!(reader.stats().bloom_negative_lookups >= 1);
    assert_eq!(reader.stats().blocks_read, 0);

    let narrow = reader.range_scan(b"key:00100", b"key:00105", 100, 10)?;
    assert_eq!(narrow.len(), 5);
    let stats = reader.stats();
    assert!(stats.blocks_pruned_by_zone > 0, "stats: {stats:?}");
    assert!(stats.blocks_read < stats.blocks_total);
    cleanup(&dir);
    Ok(())
}

#[test]
fn multiple_sstables_compact_with_version_and_tombstone_gc() -> BoxResult<()> {
    let dir = temp_dir("compact");
    let engine = StorageEngine::open(&dir)?;

    let mut one = engine.begin_read_write();
    one.put(b"a", b"v1")?;
    one.put(b"b", b"keep")?;
    one.commit()?;
    engine.flush()?;

    let mut two = engine.begin_read_write();
    two.put(b"a", b"v2")?;
    two.put(b"c", b"temporary")?;
    two.commit()?;
    engine.flush()?;

    let mut three = engine.begin_read_write();
    three.delete(b"c")?;
    three.commit()?;
    engine.flush()?;
    assert_eq!(engine.stats()?.sstable_count, 3);

    let result = engine.compact()?.ok_or("compaction produced no output")?;
    assert_eq!(result.input_ids.len(), 3);
    assert!(result.versions_dropped >= 1);
    assert!(result.tombstones_dropped >= 1);
    assert_eq!(engine.stats()?.sstable_count, 1);
    assert_eq!(sst_paths(&dir)?.len(), 1);

    let reader = engine.begin_read_only();
    assert_eq!(reader.get(b"a")?, Some(b"v2".to_vec()));
    assert_eq!(reader.get(b"b")?, Some(b"keep".to_vec()));
    assert_eq!(reader.get(b"c")?, None);
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn deterministic_record_id_keys_work_as_storage_prefixes() -> BoxResult<()> {
    let dir = temp_dir("record-id");
    let engine = StorageEngine::open(&dir)?;
    let table_id = TableId::new(42);
    let id = takyonic_core::RecordId::new(table_id, b"row:7");
    let key = id.encode_key()?;
    let mut tx = engine.begin_read_write();
    tx.put(key.clone(), b"payload".to_vec())?;
    tx.commit()?;

    let reader = engine.begin_read_only();
    assert_eq!(reader.get(&key)?, Some(b"payload".to_vec()));
    // First four bytes are the big-endian table id, enabling prefix scans.
    let prefix = table_id.to_be_bytes();
    let scanned = reader.prefix_scan(&prefix, 10)?;
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].key, key);
    assert_eq!(encode_mvcc_key(&key, 1).len(), key.len() + 8);
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn wal_crash_recovery_keeps_committed_transactions_only() -> BoxResult<()> {
    let dir = temp_dir("wal-crash");
    {
        let engine = StorageEngine::open(&dir)?;
        let mut committed = engine.begin_read_write();
        committed.put(b"safe", b"yes")?;
        committed.commit()?;

        let mut pending = engine.begin_read_write();
        pending.put(b"lost", b"no")?;
        // Simulated abrupt process death: transaction never commits and the
        // engine is dropped without flushing.
    }
    let reopened = StorageEngine::open(&dir)?;
    let reader = reopened.begin_read_only();
    assert_eq!(reader.get(b"safe")?, Some(b"yes".to_vec()));
    assert_eq!(reader.get(b"lost")?, None);
    reader.rollback()?;
    cleanup(&dir);
    Ok(())
}
