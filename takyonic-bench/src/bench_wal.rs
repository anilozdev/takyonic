//! Suite 1: WAL group-commit throughput and commit tail latency.

use std::fmt;
use std::hint::black_box;
use std::thread;
use std::time::{Duration, Instant};

use takyonic_storage::{GroupCommitConfig, GroupCommitStats, StorageEngine, StorageError};

use crate::prng::BenchRng;
use crate::stats::LatencyStats;
use crate::{
    cleanup_dir, temp_dir, BenchError, Measurement, Result, RunConfig, Suite, SuiteReport,
};

/// Commit coalescing strategy under test.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CommitMode {
    /// One WAL sync per transaction.
    Immediate,
    /// Leader batches concurrent commits into one WAL sync.
    Coalesced,
}

impl CommitMode {
    /// Stable label used in reports and temporary directory names.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Immediate => "immediate",
            Self::Coalesced => "coalesced",
        }
    }
}

impl fmt::Display for CommitMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Commits one unique-key write, retrying first-committer-wins conflicts.
fn commit_one(engine: &StorageEngine, key: Vec<u8>, value: &[u8]) -> Result<(Duration, u64)> {
    let mut retries = 0_u64;
    loop {
        let mut tx = engine.begin_read_write();
        tx.put(key.clone(), value.to_vec())?;
        let started = Instant::now();
        match tx.commit() {
            Ok(info) => {
                black_box(info);
                return Ok((started.elapsed(), retries));
            }
            Err(StorageError::WriteConflict { .. }) => {
                retries += 1;
                if retries > 8 {
                    return Err(BenchError::Storage(
                        "WAL benchmark exceeded conflict retry budget".to_owned(),
                    ));
                }
            }
            Err(error) => return Err(BenchError::Storage(error.to_string())),
        }
    }
}

fn run_case(threads: usize, mode: CommitMode, config: &RunConfig) -> Result<Measurement> {
    let dir = temp_dir(&format!("wal-{threads}-{mode}"))?;
    let engine = StorageEngine::open(&dir)?;
    let group_config = match mode {
        CommitMode::Immediate => GroupCommitConfig {
            delay: Duration::ZERO,
            max_txns: 1,
            max_bytes: 1,
            adaptive_single_writer: false,
        },
        // Default is the NVMe-tuned 200 us window; full batches wake the
        // leader early via `Condvar::notify_one`.
        CommitMode::Coalesced => GroupCommitConfig::default(),
    };
    engine.set_group_commit_config(group_config)?;

    let per_thread = if config.quick { 4 } else { 64 };
    let value = vec![b'w'; if config.quick { 32 } else { 256 }];
    let key_len = b"bench/wal/0/0".len();
    let started = Instant::now();

    let outcomes: Vec<std::thread::Result<Result<(LatencyStats, u64)>>> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for worker in 0..threads {
            let engine = engine.clone();
            let value = value.clone();
            let seed = 0x5741_4C5F ^ (worker as u64);
            handles.push(scope.spawn(move || {
                let mut latencies = LatencyStats::new();
                let mut conflicts = 0_u64;
                let mut rng = BenchRng::new(seed);
                // Advance the worker stream once so each thread's payload
                // padding is distinct but reproducible.
                let padding = (rng.next_u64() & 0xFF) as u8;
                for index in 0..per_thread {
                    let key = format!("bench/wal/{worker}/{index}");
                    let mut bytes = value.clone();
                    if let Some(last) = bytes.last_mut() {
                        *last ^= padding;
                    }
                    let (duration, retries) = commit_one(&engine, key.into_bytes(), &bytes)?;
                    conflicts += retries;
                    latencies.record_duration(duration);
                }
                Ok((latencies, conflicts))
            }));
        }
        handles.into_iter().map(|handle| handle.join()).collect()
    });

    let elapsed = started.elapsed();
    let mut latencies = LatencyStats::new();
    let mut conflicts = 0_u64;
    for outcome in outcomes {
        let (case_stats, case_conflicts) = outcome.map_err(|_| BenchError::WorkerPanic)??;
        latencies.merge(&case_stats);
        conflicts += case_conflicts;
    }
    latencies.set_elapsed(elapsed);

    let groups: GroupCommitStats = engine.group_commit_stats()?;
    let transactions = groups.transactions.max(1);
    let syncs = groups.wal_syncs.max(1);
    let batches = groups.batches.max(1);
    let megabytes = (transactions * (key_len + value.len()) as u64) as f64 / (1024.0 * 1024.0);
    let measurement = Measurement::new(format!("{threads} threads / {mode}"), latencies)
        .number("committed_tx", groups.transactions)
        .number(
            "MB/s",
            format!("{:.2}", megabytes / elapsed.as_secs_f64().max(1e-9)),
        )
        .number("wal_syncs", groups.wal_syncs)
        .number("batches", groups.batches)
        .number(
            "tx_per_sync",
            format!("{:.2}", transactions as f64 / syncs as f64),
        )
        .number(
            "avg_batch",
            format!("{:.2}", transactions as f64 / batches as f64),
        )
        .number("conflicts", conflicts);
    drop(engine);
    cleanup_dir(&dir);
    Ok(measurement)
}

/// Executes both commit strategies at increasing concurrency.
pub fn run(config: &RunConfig) -> Result<SuiteReport> {
    let threads: &[usize] = if config.quick {
        &[1, 4]
    } else {
        &[1, 4, 8, 16]
    };
    let mut measurements = Vec::with_capacity(threads.len() * 2);
    for &count in threads {
        for mode in [CommitMode::Immediate, CommitMode::Coalesced] {
            measurements.push(run_case(count, mode, config)?);
        }
    }
    Ok(SuiteReport {
        suite: Suite::Wal,
        measurements,
    })
}
