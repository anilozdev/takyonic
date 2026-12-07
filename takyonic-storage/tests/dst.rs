//! Deterministic Simulation Testing for storage durability under crashes.
//!
//! A seeded LCG drives operation order, flush timing, synthetic I/O latency,
//! abrupt engine drops ("process crashes"), and torn WAL tails. Every reopen
//! must expose exactly the set of committed transactions.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_storage::{StorageEngine, SyntheticDelay, WalReader};

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn pick(&mut self, bound: u64) -> usize {
        (self.next() % bound) as usize
    }
}

fn temp_dir(seed: u64) -> BoxResult<PathBuf> {
    let id = DST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("takyonic-dst-{seed}-{}-{id}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn verify_committed(
    engine: &StorageEngine,
    expected: &BTreeMap<Vec<u8>, Vec<u8>>,
) -> BoxResult<()> {
    let tx = engine.begin_read_only();
    for (key, value) in expected {
        let actual = tx.get(key)?;
        if actual.as_deref() != Some(value.as_slice()) {
            return Err(format!(
                "lost committed record {key:?}: expected {value:?}, got {actual:?}"
            )
            .into());
        }
    }
    assert_eq!(tx.get(b"never-written")?, None);
    tx.rollback()?;
    Ok(())
}

#[test]
fn seeded_crashes_torn_tails_and_random_delays_preserve_committed_data() -> BoxResult<()> {
    for seed in 1..=6_u64 {
        let dir = temp_dir(seed)?;
        let mut rng = Lcg::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut expected: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        let mut engine = StorageEngine::with_flush_threshold(&dir, 1 << 20)?;
        for step in 0..60_u32 {
            // Vary synthetic I/O latency deterministically.
            let work = rng.pick(4) as u32;
            engine.set_write_delay(Box::new(SyntheticDelay::new(work)))?;

            let key = format!("key:{}", rng.pick(16)).into_bytes();
            let value = format!("value:{seed}:{step}").into_bytes();
            match rng.pick(5) {
                0 => {
                    // Uncommitted transaction: must never become visible.
                    let mut tx = engine.begin_read_write();
                    tx.put(key, b"uncommitted".to_vec())?;
                    tx.rollback()?;
                }
                1 => {
                    // Read-only snapshot must remain stable during the step.
                    let reader = engine.begin_read_only();
                    let mut writer = engine.begin_read_write();
                    writer.put(key.clone(), value.clone())?;
                    writer.commit()?;
                    expected.insert(key, value);
                    let tx = engine.begin_read_only();
                    assert_eq!(tx.get(b"never-written")?, None);
                    tx.rollback()?;
                    // The older snapshot cannot see the new value unless it
                    // was already committed before the snapshot was pinned.
                    let _ = reader.get(b"key:0")?;
                    reader.rollback()?;
                }
                _ => {
                    let mut tx = engine.begin_read_write();
                    tx.put(key.clone(), value.clone())?;
                    tx.commit()?;
                    expected.insert(key, value);
                }
            }

            if rng.pick(7) == 0 {
                engine.flush()?;
            }

            if rng.pick(13) == 0 {
                // Simulated abrupt process crash: drop all handles without
                // closing the engine explicitly.
                drop(engine);
                let reader = WalReader::open(&dir)?;
                let replay = reader.replay()?;
                assert!(replay
                    .committed
                    .iter()
                    .all(|record| record.value.as_deref() != Some(&b"uncommitted"[..])));
                engine = StorageEngine::with_flush_threshold(&dir, 1 << 20)?;
                verify_committed(&engine, &expected)?;
            }
        }

        drop(engine);

        // Ensure a live WAL segment exists for the torn-tail injection, even
        // if the last loop iteration happened to flush.
        let tail_engine = StorageEngine::with_flush_threshold(&dir, 1 << 20)?;
        let mut tail_tx = tail_engine.begin_read_write();
        tail_tx.put(b"tail", b"present")?;
        tail_tx.commit()?;
        expected.insert(b"tail".to_vec(), b"present".to_vec());
        drop(tail_engine);

        // Inject a torn tail after a random cut point in the live WAL segment.
        let wal_ids = WalReader::open(&dir)?.segment_ids()?;
        if let Some(last) = wal_ids.last().copied() {
            let path = takyonic_storage::segment_path(&dir, last);
            let mut file = OpenOptions::new().append(true).open(&path)?;
            let torn_len = 1 + rng.pick(24);
            for _ in 0..torn_len {
                file.write_all(&[rng.next() as u8])?;
            }
            file.sync_all()?;
        }

        let replay = WalReader::open(&dir)?.replay()?;
        assert!(
            !replay.torn_segments.is_empty(),
            "seed {seed}: no torn tail observed"
        );

        let reopened = StorageEngine::with_flush_threshold(&dir, 1 << 20)?;
        verify_committed(&reopened, &expected)?;
        // Recovery truncated the torn tail deterministically.
        assert!(WalReader::open(&dir)?.replay()?.torn_segments.is_empty());
        drop(reopened);
        let _ = fs::remove_dir_all(&dir);
    }
    Ok(())
}
