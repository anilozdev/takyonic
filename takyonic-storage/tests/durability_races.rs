//! Durability regression tests for operations that race with commits or
//! replace local state: committed data must survive an abrupt reopen.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use takyonic_storage::{GroupCommitConfig, StorageEngine, SyntheticDelay};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(label: &str) -> BoxResult<PathBuf> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-durability-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&path)?;
    Ok(path)
}

#[test]
fn commits_racing_with_flush_survive_reopen() -> BoxResult<()> {
    const WRITERS: usize = 6;
    const COMMITS: usize = 120;
    for work in [0_u32, 256] {
        let dir = temp("flush-race")?;
        {
            let engine = StorageEngine::open(&dir)?;
            engine.set_group_commit_config(GroupCommitConfig {
                delay: Duration::from_micros(50),
                max_txns: 2,
                max_bytes: 1024 * 1024,
                adaptive_single_writer: false,
            })?;
            engine.set_write_delay(Box::new(SyntheticDelay::new(work)))?;
            let stop = Arc::new(AtomicBool::new(false));
            let flusher = {
                let engine = engine.clone();
                let stop = Arc::clone(&stop);
                thread::spawn(move || -> Result<u64, String> {
                    let mut flushes = 0;
                    while !stop.load(Ordering::Acquire) {
                        engine.flush().map_err(|e| e.to_string())?;
                        flushes += 1;
                        thread::yield_now();
                    }
                    Ok(flushes)
                })
            };
            let barrier = Arc::new(Barrier::new(WRITERS));
            let mut writers = Vec::new();
            for worker in 0..WRITERS {
                let engine = engine.clone();
                let barrier = Arc::clone(&barrier);
                writers.push(thread::spawn(move || -> Result<(), String> {
                    barrier.wait();
                    for step in 0..COMMITS {
                        let mut tx = engine.begin_read_write();
                        tx.put(format!("k:{worker}:{step}").into_bytes(), vec![1])
                            .map_err(|e| e.to_string())?;
                        tx.commit().map_err(|e| e.to_string())?;
                    }
                    Ok(())
                }));
            }
            for writer in writers {
                writer.join().map_err(|_| "writer panicked")??;
            }
            stop.store(true, Ordering::Release);
            flusher.join().map_err(|_| "flusher panicked")??;
            // Abrupt "crash": drop without a final flush.
        }
        let reopened = StorageEngine::open(&dir)?;
        let tx = reopened.begin_read_only();
        for worker in 0..WRITERS {
            for step in 0..COMMITS {
                let key = format!("k:{worker}:{step}");
                assert_eq!(
                    tx.get(key.as_bytes())?,
                    Some(vec![1]),
                    "committed key {key} lost after flush race and reopen (work {work})"
                );
            }
        }
        tx.rollback()?;
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(())
}

#[test]
fn installed_snapshot_survives_reopen() -> BoxResult<()> {
    let source_dir = temp("snap-source")?;
    let target_dir = temp("snap-target")?;
    let source = StorageEngine::open(&source_dir)?;
    let mut tx = source.begin_read_write();
    for index in 0..32_u32 {
        tx.put(
            format!("snap:{index}").into_bytes(),
            index.to_le_bytes().to_vec(),
        )?;
    }
    tx.commit()?;
    let image = source.export_snapshot()?;
    {
        let target = StorageEngine::open(&target_dir)?;
        let mut tx = target.begin_read_write();
        tx.put(b"stale".to_vec(), b"old".to_vec())?;
        tx.commit()?;
        target.install_snapshot(&image)?;
        // Abrupt "crash" right after installation.
    }
    let reopened = StorageEngine::open(&target_dir)?;
    let tx = reopened.begin_read_only();
    for index in 0..32_u32 {
        assert_eq!(
            tx.get(format!("snap:{index}").as_bytes())?,
            Some(index.to_le_bytes().to_vec()),
            "installed snapshot key snap:{index} lost after reopen"
        );
    }
    assert_eq!(
        tx.get(b"stale")?,
        None,
        "pre-install state must be replaced"
    );
    tx.rollback()?;

    // New commits after the reopen must not be shadowed by the snapshot.
    let mut tx = reopened.begin_read_write();
    tx.put(b"snap:0".to_vec(), b"new".to_vec())?;
    tx.commit()?;
    let tx = reopened.begin_read_only();
    assert_eq!(tx.get(b"snap:0")?, Some(b"new".to_vec()));
    tx.rollback()?;
    drop(reopened);
    drop(source);
    let _ = fs::remove_dir_all(&source_dir);
    let _ = fs::remove_dir_all(&target_dir);
    Ok(())
}

#[test]
fn committed_data_stays_visible_while_flush_builds_an_sstable() -> BoxResult<()> {
    let dir = temp("flush-visibility")?;
    let engine = StorageEngine::open(&dir)?;
    let stop = Arc::new(AtomicBool::new(false));
    let writer_flusher = {
        let engine = engine.clone();
        let stop = Arc::clone(&stop);
        thread::spawn(move || -> Result<(), String> {
            for round in 0..150_u32 {
                // Every round rewrites the watched key so it lives only in the
                // MemTable that the next flush freezes.
                let mut tx = engine.begin_read_write();
                tx.put(b"watched".to_vec(), round.to_le_bytes().to_vec())
                    .map_err(|e| e.to_string())?;
                for filler in 0..64_u32 {
                    tx.put(format!("fill:{round}:{filler}").into_bytes(), vec![0; 64])
                        .map_err(|e| e.to_string())?;
                }
                tx.commit().map_err(|e| e.to_string())?;
                engine.flush().map_err(|e| e.to_string())?;
            }
            stop.store(true, Ordering::Release);
            Ok(())
        })
    };
    let mut readers = Vec::new();
    for _ in 0..4 {
        let engine = engine.clone();
        let stop = Arc::clone(&stop);
        readers.push(thread::spawn(move || -> Result<u64, String> {
            let mut reads = 0_u64;
            while !stop.load(Ordering::Acquire) {
                let tx = engine.begin_read_only();
                let seen = tx.get(b"watched").map_err(|e| e.to_string())?;
                tx.rollback().map_err(|e| e.to_string())?;
                if reads > 0 || seen.is_some() {
                    if seen.is_none() {
                        return Err("committed key vanished during flush".to_owned());
                    }
                    reads += 1;
                }
            }
            Ok(reads)
        }));
    }
    writer_flusher.join().map_err(|_| "writer panicked")??;
    for reader in readers {
        reader.join().map_err(|_| "reader panicked")??;
    }
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn flush_and_compaction_racing_keep_every_table_visible() -> BoxResult<()> {
    let dir = temp("flush-compact")?;
    let engine = StorageEngine::open(&dir)?;
    let stop = Arc::new(AtomicBool::new(false));
    let compactor = {
        let engine = engine.clone();
        let stop = Arc::clone(&stop);
        thread::spawn(move || -> Result<(), String> {
            while !stop.load(Ordering::Acquire) {
                engine.compact().map_err(|e| e.to_string())?;
                thread::yield_now();
            }
            Ok(())
        })
    };
    let writer = {
        let engine = engine.clone();
        thread::spawn(move || -> Result<(), String> {
            for round in 0..60_u32 {
                let mut tx = engine.begin_read_write();
                tx.put(format!("round:{round}").into_bytes(), vec![1])
                    .map_err(|e| e.to_string())?;
                tx.commit().map_err(|e| e.to_string())?;
                engine.flush().map_err(|e| e.to_string())?;
                let check = engine.begin_read_only();
                for earlier in 0..=round {
                    let key = format!("round:{earlier}");
                    if check
                        .get(key.as_bytes())
                        .map_err(|e| e.to_string())?
                        .is_none()
                    {
                        return Err(format!("{key} became invisible after flush/compaction"));
                    }
                }
                check.rollback().map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    };
    let written = writer.join().map_err(|_| "writer panicked")?;
    stop.store(true, Ordering::Release);
    compactor.join().map_err(|_| "compactor panicked")??;
    written?;
    drop(engine);

    let reopened = StorageEngine::open(&dir)?;
    let tx = reopened.begin_read_only();
    for round in 0..60_u32 {
        assert_eq!(tx.get(format!("round:{round}").as_bytes())?, Some(vec![1]));
    }
    tx.rollback()?;
    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
