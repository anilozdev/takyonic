//! Suite 2: concurrent MVCC reads/writes with background flush and compaction.

use std::fmt;
use std::fs;
use std::hint::black_box;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread;
use std::time::{Duration, Instant};

use takyonic_storage::{ScanStats, SsTableReader, StorageEngine, StorageError};

use crate::prng::{BenchRng, Zipfian};
use crate::stats::LatencyStats;
use crate::SuiteReport;
use crate::{cleanup_dir, temp_dir, BenchError, Counter, Measurement, Result, RunConfig, Suite};

/// Key access distribution for the mixed OLTP workload.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum KeyDistribution {
    /// Every key is equally likely.
    Uniform,
    /// A small set of hot keys dominates accesses.
    Zipfian,
}

impl KeyDistribution {
    /// Stable label used in reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Uniform => "uniform",
            Self::Zipfian => "zipfian",
        }
    }
}

impl fmt::Display for KeyDistribution {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Gate that lets readers run concurrently but excludes compaction while a
/// snapshot still holds a cloned SSTable reader handle.
#[derive(Clone, Debug)]
struct CompactGate(Arc<RwLock<()>>);

impl CompactGate {
    fn new() -> Self {
        Self(Arc::new(RwLock::new(())))
    }

    fn read(&self) -> RwLockReadGuard<'_, ()> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, ()> {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Zero-padded keys keep byte order aligned with numeric key order.
fn key(index: usize) -> Vec<u8> {
    format!("mvcc/{index:06}").into_bytes()
}

fn select_key(
    distribution: KeyDistribution,
    n: usize,
    zipf: &Zipfian,
    rng: &mut BenchRng,
) -> usize {
    match distribution {
        KeyDistribution::Uniform => rng.below(n),
        KeyDistribution::Zipfian => rng.zipfian(zipf).min(n - 1),
    }
}

fn read_workload(
    engine: &StorageEngine,
    distribution: KeyDistribution,
    n: usize,
    operations: usize,
    seed: u64,
    gate: &CompactGate,
) -> Result<LatencyStats> {
    let zipf = Zipfian::new(n, 1.0)?;
    let mut rng = BenchRng::new(seed);
    let mut latencies = LatencyStats::new();
    for operation in 0..operations {
        let _reader_guard = gate.read();
        let selected = select_key(distribution, n, &zipf, &mut rng);
        let tx = engine.begin_read_only();
        let started = Instant::now();
        if operation % 5 == 4 {
            let start = key(selected);
            let end = key((selected + 8).min(n - 1));
            let rows = black_box(stage("mvcc range_scan", tx.range_scan(&start, &end, 16))?);
            black_box(rows.len());
        } else {
            let value = black_box(stage("mvcc point_get", tx.get(&key(selected)))?);
            black_box(value.is_some());
        }
        latencies.record_duration(started.elapsed());
        tx.rollback()?;
    }
    Ok(latencies)
}

fn write_workload(
    engine: &StorageEngine,
    distribution: KeyDistribution,
    n: usize,
    operations: usize,
    seed: u64,
) -> Result<(LatencyStats, u64)> {
    let zipf = Zipfian::new(n, 1.0)?;
    let mut rng = BenchRng::new(seed);
    let mut latencies = LatencyStats::new();
    let mut conflicts = 0_u64;
    for operation in 0..operations {
        let selected = select_key(distribution, n, &zipf, &mut rng);
        let record_key = key(selected);
        let value = format!("v{operation}").into_bytes();
        let mut retries = 0_u64;
        loop {
            let mut tx = engine.begin_read_write();
            tx.put(record_key.clone(), value.clone())?;
            let started = Instant::now();
            match tx.commit() {
                Ok(info) => {
                    black_box(info);
                    latencies.record_duration(started.elapsed());
                    break;
                }
                Err(StorageError::WriteConflict { .. }) => {
                    retries += 1;
                    conflicts += 1;
                    if retries > 16 {
                        return Err(BenchError::Storage(
                            "MVCC benchmark exceeded conflict retry budget".to_owned(),
                        ));
                    }
                }
                Err(error) => return Err(BenchError::Storage(error.to_string())),
            }
        }
    }
    Ok((latencies, conflicts))
}

fn background_maintenance(
    engine: &StorageEngine,
    cycles: usize,
    pause: Duration,
    gate: &CompactGate,
) -> Result<()> {
    for _ in 0..cycles {
        thread::sleep(pause);
        engine.flush()?;
        // Compaction replaces and unlinks SSTable files. Exclude snapshot
        // readers for that short section; they resume immediately afterwards.
        let _write = gate.write();
        engine.compact()?;
    }
    Ok(())
}

#[derive(Debug, Default)]
struct SkipRates {
    bloom_lookups: u64,
    bloom_negatives: u64,
    blocks_pruned: u64,
    blocks_read: u64,
    blocks_cached: u64,
}

fn measure_skip_rates(engine: &StorageEngine, n: usize, probes: usize) -> Result<SkipRates> {
    let read_ts = engine.stats()?.last_commit_ts;
    let mut rates = SkipRates::default();
    for entry in fs::read_dir(engine.path())? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("sst-") || !name.ends_with(".sst") {
            continue;
        }
        let reader = SsTableReader::open(entry.path())?;
        for probe in 0..probes {
            let absent = format!("absent/{probe:06}");
            black_box(reader.get(absent.as_bytes(), read_ts)?);
            let start = key((probe * 8).min(n - 1));
            let end = key(((probe + 1) * 8).min(n - 1));
            black_box(reader.range_scan(&start, &end, read_ts, 8)?);
        }
        let stats: ScanStats = reader.stats();
        rates.bloom_lookups += stats.bloom_lookups;
        rates.bloom_negatives += stats.bloom_negative_lookups;
        rates.blocks_pruned += stats.blocks_pruned_by_zone;
        rates.blocks_read += stats.blocks_read;
        rates.blocks_cached += stats.blocks_cached;
    }
    Ok(rates)
}

fn stage<T, E>(name: &'static str, result: std::result::Result<T, E>) -> Result<T>
where
    BenchError: From<E>,
{
    result.map_err(|error| BenchError::Context(name.to_owned(), Box::new(BenchError::from(error))))
}

fn run_case(
    distribution: KeyDistribution,
    config: &RunConfig,
) -> Result<(Measurement, Measurement)> {
    let dir = temp_dir(&format!("mvcc-{distribution}"))?;
    let engine = stage("mvcc open", StorageEngine::open(&dir))?;
    let n = if config.quick { 128 } else { 1024 };

    {
        let mut tx = engine.begin_read_write();
        for index in 0..n {
            tx.put(key(index), vec![b'p'; 64])?;
        }
        stage("mvcc preload commit", tx.commit())?;
    }
    stage("mvcc preload flush", engine.flush())?;
    {
        let mut tx = engine.begin_read_write();
        for index in (0..n).step_by(4) {
            tx.put(key(index), vec![b'u'; 64])?;
        }
        stage("mvcc update commit", tx.commit())?;
    }

    let readers = if config.quick { 2 } else { 6 };
    let writers = if config.quick { 1 } else { 3 };
    let reader_ops = if config.quick { 40 } else { 160 };
    let writer_ops = if config.quick { 10 } else { 40 };
    let maintenance_cycles = if config.quick { 1 } else { 3 };
    let pause = Duration::from_millis(if config.quick { 1 } else { 5 });

    let gate = CompactGate::new();
    let started = Instant::now();
    let outcome: Result<(LatencyStats, LatencyStats, u64)> = thread::scope(|scope| {
        let mut reader_handles = Vec::with_capacity(readers);
        for reader in 0..readers {
            let engine = engine.clone();
            let seed = 0x4D56_4343 ^ (reader as u64);
            let gate = &gate;
            reader_handles
                .push(scope.spawn(move || {
                    read_workload(&engine, distribution, n, reader_ops, seed, gate)
                }));
        }
        let mut writer_handles = Vec::with_capacity(writers);
        for writer in 0..writers {
            let engine = engine.clone();
            let seed = 0x5752_4954 ^ (writer as u64);
            writer_handles.push(
                scope.spawn(move || write_workload(&engine, distribution, n, writer_ops, seed)),
            );
        }
        let maintenance =
            scope.spawn(|| background_maintenance(&engine, maintenance_cycles, pause, &gate));

        let mut read_stats = LatencyStats::new();
        for handle in reader_handles {
            let stats = stage(
                "mvcc reader",
                handle.join().map_err(|_| BenchError::WorkerPanic)?,
            )?;
            read_stats.merge(&stats);
        }
        let mut write_stats = LatencyStats::new();
        let mut conflicts = 0_u64;
        for handle in writer_handles {
            let (stats, writer_conflicts) = stage(
                "mvcc writer",
                handle.join().map_err(|_| BenchError::WorkerPanic)?,
            )?;
            write_stats.merge(&stats);
            conflicts += writer_conflicts;
        }
        stage(
            "mvcc maintenance",
            maintenance.join().map_err(|_| BenchError::WorkerPanic)?,
        )?;
        Ok((read_stats, write_stats, conflicts))
    });
    let elapsed = started.elapsed();
    let (mut read_stats, mut write_stats, conflicts) = outcome?;
    read_stats.set_elapsed(elapsed);
    write_stats.set_elapsed(elapsed);

    let skip = stage(
        "mvcc skip probes",
        measure_skip_rates(&engine, n, if config.quick { 8 } else { 24 }),
    )?;
    let bloom_rate = if skip.bloom_lookups == 0 {
        0.0
    } else {
        100.0 * skip.bloom_negatives as f64 / skip.bloom_lookups as f64
    };
    let zone_total = skip.blocks_pruned + skip.blocks_read;
    let zone_rate = if zone_total == 0 {
        0.0
    } else {
        100.0 * skip.blocks_pruned as f64 / zone_total as f64
    };
    let engine_stats = engine.stats()?;
    let cache = engine.block_cache_stats()?;
    let storage = engine.storage_stats()?;

    let readers = Measurement::new(format!("readers / {distribution}"), read_stats)
        .with_counter(Counter::number("reader_ops", readers * reader_ops))
        .number("bloom_skip_pct", format!("{bloom_rate:.1}"))
        .number("zone_skip_pct", format!("{zone_rate:.1}"))
        .number("probe_cache_hits", skip.blocks_cached)
        .number("cache_hits", cache.hits)
        .number("cache_misses", cache.misses)
        .number("cache_entries", cache.entries)
        .number("sstables", engine_stats.sstable_count)
        .number(
            "compression_ratio",
            format!("{:.3}", storage.compression_ratio()),
        )
        .number("disk_bytes", storage.disk_bytes);
    let writers = Measurement::new(format!("writers / {distribution}"), write_stats)
        .with_counter(Counter::number("writer_ops", writers * writer_ops))
        .number("conflicts", conflicts)
        .number("maintenance_cycles", maintenance_cycles);
    drop(engine);
    cleanup_dir(&dir);
    Ok((readers, writers))
}

/// Executes uniform and Zipfian mixed workloads under compaction.
pub fn run(config: &RunConfig) -> Result<SuiteReport> {
    let mut measurements = Vec::with_capacity(4);
    for distribution in [KeyDistribution::Uniform, KeyDistribution::Zipfian] {
        let (readers, writers) = run_case(distribution, config)?;
        measurements.push(readers);
        measurements.push(writers);
    }
    Ok(SuiteReport {
        suite: Suite::Mvcc,
        measurements,
    })
}
