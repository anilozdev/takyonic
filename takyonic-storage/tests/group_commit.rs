//! Durability tests for group commit and snapshot install.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

use takyonic_storage::{segment_path, GroupCommitConfig, StorageEngine, StorageError, WalReader};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(label: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-gc-{label}-{}-{id}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn config() -> GroupCommitConfig {
    GroupCommitConfig {
        delay: Duration::from_millis(8),
        max_txns: 16,
        max_bytes: 1024 * 1024,
        adaptive_single_writer: false,
    }
}

#[test]
fn hysteresis_keeps_single_thread_latency_low_after_concurrent_load(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp("hysteresis")?;
    let engine = StorageEngine::open(&dir)?;
    let mut handles = Vec::new();
    let barrier = std::sync::Arc::new(Barrier::new(16));
    for worker in 0..16_u32 {
        let engine = engine.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), StorageError> {
            let mut tx = engine.begin_read_write();
            tx.put(format!("hot:{worker}").into_bytes(), vec![worker as u8])?;
            barrier.wait();
            tx.commit()?;
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().map_err(|_| "writer panicked")??;
    }
    let hot = engine.group_commit_stats()?;
    assert!(hot.batches < 16, "expected coalescing under load: {hot:?}");
    assert!(
        hot.transactions / hot.batches.max(1) >= 2,
        "expected batches of >=2 under load: {hot:?}"
    );
    assert!(
        hot.concurrency_streak > 0,
        "concurrency should arm hysteresis: {hot:?}"
    );

    // A lone writer drains the streak (it is armed to 8 commits), then
    // bypasses the coalescing window entirely.
    for index in 0..16_u32 {
        let mut tx = engine.begin_read_write();
        tx.put(format!("drain:{index}").into_bytes(), vec![index as u8])?;
        tx.commit()?;
    }
    let drained = engine.group_commit_stats()?;
    assert_eq!(
        drained.concurrency_streak, 0,
        "lone writer should drain the hysteresis streak: {drained:?}"
    );

    // Hysteresis is a coordinator state machine: after the streak drains, each
    // lone commit must take the single-writer fast path and flush as its own
    // batch. Wall-clock latency is only a stall check; hosted Windows runners
    // can stretch `sync_data` by several milliseconds relative to a fresh
    // engine measured moments earlier (CI observed 11.5 ms vs a 7.8 ms bound
    // derived from a 2.9 ms baseline).
    let baseline_dir = temp("hysteresis-baseline")?;
    let baseline = {
        let fresh = StorageEngine::open(&baseline_dir)?;
        let started = Instant::now();
        for index in 0..32_u32 {
            let mut tx = fresh.begin_read_write();
            tx.put(format!("base:{index}").into_bytes(), vec![index as u8])?;
            tx.commit()?;
        }
        started.elapsed().as_secs_f64() / 32.0
    };
    let _ = fs::remove_dir_all(&baseline_dir);
    let limit = (4.0 * baseline + 0.010).max(0.015);

    let started = Instant::now();
    for index in 0..32_u32 {
        let mut tx = engine.begin_read_write();
        tx.put(format!("cold:{index}").into_bytes(), vec![index as u8])?;
        tx.commit()?;
    }
    let average = started.elapsed().as_secs_f64() / 32.0;
    let cold = engine.group_commit_stats()?;
    assert_eq!(
        cold.concurrency_streak, 0,
        "drained hysteresis must stay on the single-writer fast path: {cold:?}"
    );
    assert_eq!(
        cold.batches,
        drained.batches + 32,
        "each lone commit after drain must flush as its own batch: {cold:?}"
    );
    assert!(
        average < limit,
        "single-writer commit averaged {average:.6}s; expected below {limit:.6}s \
         (fresh-engine baseline {baseline:.6}s)"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn concurrent_writers_coalesce_into_fewer_syncs() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp("coalesce")?;
    let engine = StorageEngine::open(&dir)?;
    engine.set_group_commit_config(config())?;
    let barrier = std::sync::Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for index in 0..8_u32 {
        let engine = engine.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), StorageError> {
            let mut tx = engine.begin_read_write();
            let key = format!("key:{index}");
            tx.put(key.as_bytes().to_vec(), vec![index as u8])?;
            barrier.wait();
            tx.commit()?;
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().map_err(|_| "writer panicked")??;
    }

    let stats = engine.group_commit_stats()?;
    assert_eq!(stats.transactions, 8);
    assert!(stats.batches < 8, "no coalescing: {stats:?}");
    assert!(stats.wal_syncs < 8, "no sync coalescing: {stats:?}");

    let tx = engine.begin_read_only();
    for index in 0..8_u32 {
        let key = format!("key:{index}");
        assert_eq!(tx.get(key.as_bytes())?, Some(vec![index as u8]));
    }
    tx.rollback()?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn full_batch_wakes_leader_before_delay_expires() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp("early-flush")?;
    let engine = StorageEngine::open(&dir)?;
    let delay = Duration::from_millis(300);
    engine.set_group_commit_config(GroupCommitConfig {
        delay,
        max_txns: 4,
        max_bytes: 1024 * 1024,
        adaptive_single_writer: false,
    })?;
    let barrier = std::sync::Arc::new(Barrier::new(4));
    let started = Instant::now();
    let mut handles = Vec::new();
    for index in 0..4_u32 {
        let engine = engine.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), StorageError> {
            let mut tx = engine.begin_read_write();
            tx.put(format!("early:{index}").into_bytes(), vec![index as u8])?;
            barrier.wait();
            tx.commit()?;
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().map_err(|_| "writer panicked")??;
    }
    let elapsed = started.elapsed();
    let stats = engine.group_commit_stats()?;
    assert_eq!(stats.transactions, 4);
    assert_eq!(stats.batches, 1);
    assert!(
        elapsed < delay,
        "full batch waited {elapsed:?} despite notify_one (delay {delay:?})"
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn conflicting_writes_in_one_batch_enforce_first_committer_wins(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp("conflict")?;
    let engine = StorageEngine::open(&dir)?;
    engine.set_group_commit_config(config())?;
    let barrier = std::sync::Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for index in 0..4_u32 {
        let engine = engine.clone();
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), StorageError> {
            let mut tx = engine.begin_read_write();
            tx.put(b"shared".to_vec(), vec![index as u8])?;
            barrier.wait();
            tx.commit()?;
            Ok(())
        }));
    }
    let mut successes = 0;
    let mut conflicts = 0;
    for handle in handles {
        match handle.join().map_err(|_| "writer panicked")? {
            Ok(()) => successes += 1,
            Err(StorageError::WriteConflict { .. }) => conflicts += 1,
            Err(other) => return Err(other.into()),
        }
    }
    assert_eq!(successes, 1, "expected exactly one committer");
    assert_eq!(conflicts, 3);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn torn_group_batch_recovers_intact_prefix() -> Result<(), Box<dyn std::error::Error>> {
    let dir = temp("torn")?;
    {
        let engine = StorageEngine::open(&dir)?;
        engine.set_group_commit_config(config())?;
        let barrier = std::sync::Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for index in 0..3_u32 {
            let engine = engine.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(thread::spawn(move || -> Result<(), StorageError> {
                let mut tx = engine.begin_read_write();
                let key = format!("batch:{index}");
                tx.put(key.as_bytes().to_vec(), vec![index as u8])?;
                barrier.wait();
                tx.commit()?;
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().map_err(|_| "writer panicked")??;
        }
    }

    let reader = WalReader::open(&dir)?;
    let replay = reader.replay()?;
    assert_eq!(replay.committed.len(), 3);
    let last_key = replay
        .committed
        .last()
        .map(|record| record.key.clone())
        .ok_or("missing record")?;

    // Corrupt the final CRC byte: the last transaction becomes a torn tail.
    let ids = reader.segment_ids()?;
    let path = segment_path(&dir, *ids.last().ok_or("no segment")?);
    let mut bytes = fs::read(&path)?;
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    {
        let mut file = fs::OpenOptions::new().write(true).open(&path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }

    let reopened = StorageEngine::open(&dir)?;
    let tx = reopened.begin_read_only();
    let mut visible = 0;
    for index in 0..3_u32 {
        let key = format!("batch:{index}");
        if tx.get(key.as_bytes())?.is_some() {
            visible += 1;
        } else {
            assert_eq!(key.as_bytes().to_vec(), last_key);
        }
    }
    assert_eq!(visible, 2);
    tx.rollback()?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn snapshot_export_install_replaces_local_state() -> Result<(), Box<dyn std::error::Error>> {
    let source_dir = temp("source")?;
    let target_dir = temp("target")?;
    let source = StorageEngine::open(&source_dir)?;
    let target = StorageEngine::open(&target_dir)?;

    {
        let mut tx = source.begin_read_write();
        tx.put(b"_sys/catalog/table/users".to_vec(), b"meta".to_vec())?;
        tx.put(b"_idx/sec/1/2/key".to_vec(), b"index".to_vec())?;
        tx.put(b"user:alice".to_vec(), b"Alice".to_vec())?;
        tx.commit()?;
    }
    {
        let mut tx = target.begin_read_write();
        tx.put(b"stale".to_vec(), b"old".to_vec())?;
        tx.commit()?;
    }

    let bytes = source.export_snapshot()?;
    let ts = target.install_snapshot(&bytes)?;
    assert!(ts > 0);
    let tx = target.begin_read_only();
    assert_eq!(tx.get(b"stale")?, None);
    assert_eq!(tx.get(b"user:alice")?, Some(b"Alice".to_vec()));
    assert_eq!(tx.get(b"_sys/catalog/table/users")?, Some(b"meta".to_vec()));
    assert_eq!(tx.get(b"_idx/sec/1/2/key")?, Some(b"index".to_vec()));
    tx.rollback()?;

    // The installed engine remains writable without a restart.
    let mut tx = target.begin_read_write();
    tx.put(b"after".to_vec(), b"new".to_vec())?;
    tx.commit()?;
    let tx = target.begin_read_only();
    assert_eq!(tx.get(b"after")?, Some(b"new".to_vec()));
    tx.rollback()?;
    let _ = fs::remove_dir_all(&source_dir);
    let _ = fs::remove_dir_all(&target_dir);
    Ok(())
}
