//! Snapshot-isolation regression tests for concurrent read-modify-write
//! transactions under group commit.
//!
//! Several group-commit leaders can be in flight at once. Commit timestamps
//! must become visible to new snapshots in order, otherwise a snapshot may be
//! pinned at a timestamp whose versions are not applied yet, read a stale
//! value, and still pass first-committer-wins validation (a lost update).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use takyonic_storage::{GroupCommitConfig, StorageEngine, StorageError, SyntheticDelay};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const ACCOUNTS: usize = 8;
const THREADS: usize = 8;
const TRANSFERS: usize = 60;
/// Upper bound for one workload; exceeding it reports progress instead of
/// hanging the test binary on very slow CI disks.
const WORKLOAD_LIMIT: Duration = Duration::from_secs(240);
const INITIAL: i64 = 1_000;

fn temp(label: &str) -> BoxResult<PathBuf> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-si-{label}-{}-{id}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn account(index: usize) -> Vec<u8> {
    format!("acct:{index}").into_bytes()
}

fn decode(bytes: Option<Vec<u8>>) -> Result<i64, String> {
    let bytes = bytes.ok_or("missing account")?;
    let array: [u8; 8] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| "malformed balance".to_owned())?;
    Ok(i64::from_le_bytes(array))
}

fn total(engine: &StorageEngine) -> BoxResult<i64> {
    let tx = engine.begin_read_only();
    let mut sum = 0;
    for index in 0..ACCOUNTS {
        sum += decode(tx.get(&account(index))?)?;
    }
    tx.rollback()?;
    Ok(sum)
}

/// Runs `THREADS` workers that each move one unit between neighbouring
/// accounts `TRANSFERS` times, retrying on write conflicts, and returns the
/// number of retries observed.
fn run_transfers(engine: &StorageEngine) -> BoxResult<u64> {
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for worker in 0..THREADS {
        let engine = engine.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<u64, String> {
            barrier.wait();
            let started = Instant::now();
            let mut retries = 0_u64;
            for step in 0..TRANSFERS {
                let from = account((worker + step) % ACCOUNTS);
                let to = account((worker + step + 1) % ACCOUNTS);
                loop {
                    let mut tx = engine.begin_read_write();
                    let from_balance = decode(tx.get(&from).map_err(|e| e.to_string())?)?;
                    let to_balance = decode(tx.get(&to).map_err(|e| e.to_string())?)?;
                    tx.put(from.clone(), (from_balance - 1).to_le_bytes().to_vec())
                        .map_err(|e| e.to_string())?;
                    tx.put(to.clone(), (to_balance + 1).to_le_bytes().to_vec())
                        .map_err(|e| e.to_string())?;
                    match tx.commit() {
                        Ok(_) => break,
                        Err(StorageError::WriteConflict { .. }) => {
                            retries += 1;
                            if started.elapsed() > WORKLOAD_LIMIT {
                                return Err(format!(
                                    "worker {worker} stalled at transfer {step} after {retries} conflicts"
                                ));
                            }
                            thread::yield_now();
                        }
                        Err(error) => return Err(error.to_string()),
                    }
                }
            }
            Ok(retries)
        }));
    }
    let mut retries = 0;
    for handle in handles {
        retries += handle.join().map_err(|_| "transfer worker panicked")??;
    }
    Ok(retries)
}

fn seed(engine: &StorageEngine) -> BoxResult<()> {
    let mut tx = engine.begin_read_write();
    for index in 0..ACCOUNTS {
        tx.put(account(index), INITIAL.to_le_bytes().to_vec())?;
    }
    tx.commit()?;
    Ok(())
}

fn assert_conserved(engine: &StorageEngine, label: &str) -> BoxResult<()> {
    let expected = INITIAL * ACCOUNTS as i64;
    let actual = total(engine)?;
    assert_eq!(
        actual, expected,
        "{label}: total balance must be conserved under snapshot isolation"
    );
    Ok(())
}

#[test]
fn concurrent_transfers_conserve_total_with_default_group_commit() -> BoxResult<()> {
    let dir = temp("default")?;
    let engine = StorageEngine::open(&dir)?;
    seed(&engine)?;
    run_transfers(&engine)?;
    assert_conserved(&engine, "default group commit")?;
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn concurrent_transfers_conserve_total_with_slow_wal_and_overlapping_leaders() -> BoxResult<()> {
    // Seeded synthetic WAL latency widens the window in which one batch is
    // still applying while the next leader validates, syncs and publishes.
    for work in [0_u32, 512] {
        let dir = temp("slow-wal")?;
        let engine = StorageEngine::open(&dir)?;
        engine.set_group_commit_config(GroupCommitConfig {
            delay: Duration::from_micros(50),
            max_txns: 2,
            max_bytes: 1024 * 1024,
            adaptive_single_writer: false,
        })?;
        engine.set_write_delay(Box::new(SyntheticDelay::new(work)))?;
        seed(&engine)?;
        run_transfers(&engine)?;
        assert_conserved(&engine, &format!("synthetic WAL work {work}"))?;

        // The committed state must also survive a reopen (WAL replay).
        drop(engine);
        let reopened = StorageEngine::open(&dir)?;
        assert_conserved(&reopened, &format!("reopen after work {work}"))?;
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(())
}

#[test]
fn committed_writes_are_visible_to_every_later_snapshot() -> BoxResult<()> {
    // Read-your-commits across threads: once `commit` returns, any snapshot
    // started afterwards must observe the write, even while other leaders are
    // publishing newer timestamps.
    let dir = temp("visibility")?;
    let engine = StorageEngine::open(&dir)?;
    engine.set_group_commit_config(GroupCommitConfig {
        delay: Duration::from_micros(20),
        max_txns: 1,
        max_bytes: 1024 * 1024,
        adaptive_single_writer: false,
    })?;
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for worker in 0..THREADS {
        let engine = engine.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), String> {
            barrier.wait();
            for step in 0..100_u32 {
                let key = format!("w{worker}:{step}").into_bytes();
                let mut tx = engine.begin_read_write();
                tx.put(key.clone(), step.to_le_bytes().to_vec())
                    .map_err(|e| e.to_string())?;
                tx.commit().map_err(|e| e.to_string())?;
                let reader = engine.begin_read_only();
                let seen = reader.get(&key).map_err(|e| e.to_string())?;
                reader.rollback().map_err(|e| e.to_string())?;
                if seen.as_deref() != Some(&step.to_le_bytes()[..]) {
                    return Err(format!(
                        "worker {worker} step {step}: committed write not visible"
                    ));
                }
            }
            Ok(())
        }));
    }
    for handle in handles {
        handle.join().map_err(|_| "visibility worker panicked")??;
    }
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn compaction_preserves_versions_pinned_by_read_write_snapshots() -> BoxResult<()> {
    let dir = temp("rw-pin")?;
    let engine = StorageEngine::open(&dir)?;
    let write = |value: &[u8]| -> BoxResult<()> {
        let mut tx = engine.begin_read_write();
        tx.put(b"pinned".to_vec(), value.to_vec())?;
        tx.commit()?;
        engine.flush()?;
        Ok(())
    };
    write(b"v1")?;
    // A read-write transaction pins its snapshot exactly like a reader.
    let mut session = engine.begin_read_write();
    assert_eq!(session.get(b"pinned")?, Some(b"v1".to_vec()));
    write(b"v2")?;
    write(b"v3")?;
    engine.compact()?;
    assert_eq!(
        session.get(b"pinned")?,
        Some(b"v1".to_vec()),
        "compaction must keep the version visible to an open read-write snapshot"
    );
    // Its write must still be rejected as a conflict, not silently applied.
    session.put(b"pinned".to_vec(), b"mine".to_vec())?;
    assert!(matches!(
        session.commit(),
        Err(takyonic_storage::StorageError::WriteConflict { .. })
    ));
    drop(engine);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
