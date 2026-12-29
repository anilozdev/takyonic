//! Storage engine coordinating WAL, MemTables, SSTables, and MVCC transactions.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::block_cache::{BlockCache, BlockCacheStats};
use crate::compaction::{CompactionResult, Compactor};
use crate::compress::CompressionCodec;
use crate::error::{Result, StorageError};
use crate::memtable::MemTable;
use crate::mvcc::{TransactionId, TransactionKind, TransactionManager};
use crate::obsolete::{self, FileRemover, ObsoleteRecord, StdFileRemover};
use crate::snapshot::SnapshotData;
use crate::sstable::{
    sstable_file_name, SsEntry, SsTableBuilder, SsTableMeta, SsTableReader, SsTableStats,
    ValueSlice, DEFAULT_BLOCK_SIZE,
};
use crate::ticket::TicketLock;
use crate::wal::{
    CommittedRecord, GroupCommitConfig, GroupCommitStats, SyntheticDelay, WalOp, WalReader,
    WalWriter, DEFAULT_SEGMENT_BYTES,
};

/// Default threshold at which an active MemTable is frozen and flushed (64 MiB).
pub const DEFAULT_MEMTABLE_BYTES: usize = 64 * 1024 * 1024;

/// Engine-wide configuration for SSTable data blocks.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct StorageConfig {
    /// Codec used by newly written SSTables (compaction preserves it).
    pub compression: CompressionCodec,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            compression: CompressionCodec::Lz4Fast,
        }
    }
}

impl StorageConfig {
    /// Creates a configuration with the given data-block codec.
    #[must_use]
    pub const fn new(compression: CompressionCodec) -> Self {
        Self { compression }
    }
}

/// Aggregate on-disk footprint and compression telemetry for resident SSTables.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageStats {
    /// Number of resident SSTables.
    pub sstable_count: usize,
    /// Sum of resident SSTable file sizes in bytes.
    pub disk_bytes: u64,
    /// Raw bytes before compression.
    pub raw_bytes_written: u64,
    /// Framed bytes actually written to disk.
    pub compressed_bytes_written: u64,
    /// Blocks stored with LZ4-style compression.
    pub blocks_compressed: u64,
    /// Blocks stored verbatim after incompressibility fallback.
    pub blocks_stored_raw: u64,
}

impl StorageStats {
    /// On-disk bytes divided by raw bytes; `1.0` means no savings.
    #[must_use]
    pub fn compression_ratio(&self) -> f64 {
        if self.raw_bytes_written == 0 {
            1.0
        } else {
            self.compressed_bytes_written as f64 / self.raw_bytes_written as f64
        }
    }
}

/// A visible MVCC entry returned by the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MvccEntry {
    /// User key.
    pub key: Vec<u8>,
    /// Value bytes, or `None` for a tombstone.
    pub value: Option<Vec<u8>>,
    /// Commit timestamp of the visible version.
    pub commit_ts: u64,
    /// Originating WAL sequence number.
    pub lsn: u64,
}

impl MvccEntry {
    /// Returns `true` when the entry is a tombstone.
    #[must_use]
    pub const fn is_tombstone(&self) -> bool {
        self.value.is_none()
    }
}

/// Information about a successfully committed transaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    /// Transaction identifier.
    pub tx_id: u64,
    /// Monotonic commit timestamp.
    pub commit_ts: u64,
    /// Number of mutations committed.
    pub writes: usize,
    /// Whether the commit triggered a MemTable flush.
    pub flushed: bool,
}

/// Runtime counters of the engine.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EngineStats {
    /// Approximate bytes in the active MemTable.
    pub active_bytes: usize,
    /// Number of versions in the active MemTable.
    pub active_versions: usize,
    /// Number of frozen MemTables awaiting flush.
    pub immutable_count: usize,
    /// Number of resident SSTables.
    pub sstable_count: usize,
    /// Oldest active snapshot timestamp.
    pub low_water_mark: u64,
    /// Last committed timestamp.
    pub last_commit_ts: u64,
    /// Number of pinned read snapshots.
    pub active_readers: usize,
}

#[derive(Debug, Default)]
struct EngineState {
    active: MemTable,
    /// Frozen MemTables being written to an SSTable. They stay readable until
    /// the SSTable that replaces them is installed.
    immutable: Vec<Arc<MemTable>>,
    tables: Vec<Arc<SsTableReader>>,
}

type CommitResult = std::result::Result<CommitInfo, StorageError>;
type CommitSlot = Arc<(Mutex<Option<CommitResult>>, Condvar)>;
type ConflictInfo = (Vec<u8>, u64, u64);
type BatchOutcome = std::result::Result<(u64, Option<ConflictInfo>), String>;
type AppliedWrites = Vec<(Vec<u8>, Option<Vec<u8>>, u64)>;

struct PendingCommit {
    id: u64,
    read_ts: u64,
    keys: Vec<Vec<u8>>,
    writes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    slot: CommitSlot,
}

/// Exclusive upper bound for a byte prefix.
fn prefix_end(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.last_mut() {
        if *last < 0xFF {
            *last += 1;
            return end;
        }
        end.pop();
    }
    Vec::new()
}

/// Payload bytes across every queued transaction, used for early batch release.
fn pending_bytes(pending: &[PendingCommit]) -> usize {
    pending
        .iter()
        .map(|item| {
            item.writes
                .iter()
                .map(|(key, value)| key.len() + value.as_ref().map_or(0, Vec::len))
                .sum::<usize>()
        })
        .sum()
}

#[derive(Default)]
struct GroupState {
    pending: Vec<PendingCommit>,
    leader_active: bool,
    config: GroupCommitConfig,
    batches: u64,
    transactions: u64,
    /// Batches remaining before a genuinely single-threaded writer may skip
    /// the coalescing window. Replenished whenever concurrency is observed.
    concurrency_streak: u32,
}

struct EngineInner {
    dir: PathBuf,
    config: StorageConfig,
    manager: TransactionManager,
    state: Mutex<EngineState>,
    flush_lock: Mutex<()>,
    /// Serializes whole commit batches (conflict check, WAL append + sync,
    /// MemTable apply, timestamp publication). Without it a second leader can
    /// publish a newer commit timestamp before an older batch's versions are
    /// visible, letting new snapshots miss committed writes (lost updates).
    /// The lock is FIFO: with a plain Mutex a just-released thread can barge
    /// back in and starve longer-waiting committers for tens of milliseconds.
    /// Unlock wakes only the next ticket's condvar, so the handoff stays fair
    /// without a thundering herd on every batch.
    commit_pipeline: TicketLock,
    wal: Mutex<WalWriter>,
    group: Mutex<GroupState>,
    group_cv: Condvar,
    next_table_id: AtomicU64,
    block_cache: Arc<BlockCache>,
    active_writers: AtomicUsize,
    /// Deletes superseded SSTables and WAL segments (replaceable in tests).
    remover: Mutex<Arc<dyn FileRemover>>,
}

/// RAII decrement for the adaptive single-writer detector.
struct WriterGuard(Arc<EngineInner>);

impl Drop for WriterGuard {
    fn drop(&mut self) {
        self.0.active_writers.fetch_sub(1, Ordering::AcqRel);
    }
}

impl EngineInner {
    fn lock_remover(&self) -> Result<MutexGuard<'_, Arc<dyn FileRemover>>> {
        self.remover
            .lock()
            .map_err(|_| StorageError::InvalidTransactionState {
                message: "file remover lock poisoned".to_owned(),
            })
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, EngineState>> {
        self.state
            .lock()
            .map_err(|_| StorageError::InvalidTransactionState {
                message: "engine state lock poisoned".to_owned(),
            })
    }

    fn lock_wal(&self) -> Result<MutexGuard<'_, WalWriter>> {
        self.wal
            .lock()
            .map_err(|_| StorageError::InvalidTransactionState {
                message: "WAL lock poisoned".to_owned(),
            })
    }

    fn lock_group(&self) -> Result<MutexGuard<'_, GroupState>> {
        self.group
            .lock()
            .map_err(|_| StorageError::InvalidTransactionState {
                message: "group commit lock poisoned".to_owned(),
            })
    }

    /// Leader loop: coalesce queued commits into one WAL batch and one sync.
    fn run_batch(&self, own_slot: CommitSlot) -> Result<CommitInfo> {
        let config = self.lock_group()?.config;
        let mut group = self.lock_group()?;
        let deadline = Instant::now() + config.delay;
        let single_writer = config.adaptive_single_writer
            && self.active_writers.load(Ordering::Acquire) <= 1
            && group.concurrency_streak == 0;
        // Followers notify the leader the instant a threshold is reached, so
        // a full batch never sleeps out the remainder of the coalescing window.
        // A lone writer syncs immediately instead of paying the window.
        while !config.delay.is_zero()
            && !single_writer
            && group.pending.len() < config.max_txns
            && pending_bytes(&group.pending) < config.max_bytes
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if config.delay < Duration::from_millis(1) {
                // OS timers quantise to ~15 ms on Windows, which would turn a
                // 200 us NVMe window into a 15 ms stall. Yield briefly and
                // re-check the queue; followers' notify_one is observed on
                // re-acquire. Longer windows still sleep on the condvar.
                drop(group);
                std::thread::yield_now();
                group = self.lock_group()?;
            } else {
                let (guard, _) = self.group_cv.wait_timeout(group, remaining).map_err(|_| {
                    StorageError::InvalidTransactionState {
                        message: "group commit condvar poisoned".to_owned(),
                    }
                })?;
                group = guard;
            }
        }
        let batch: Vec<PendingCommit> = std::mem::take(&mut group.pending);
        // Hysteresis: any multi-transaction batch or simultaneous writers
        // replenish the streak, so a brief dip to one active writer does not
        // collapse the coalescing window mid-workload.
        if batch.len() >= 2 || self.active_writers.load(Ordering::Acquire) > 1 {
            group.concurrency_streak = 8;
        } else if group.concurrency_streak > 0 {
            group.concurrency_streak -= 1;
        }
        group.leader_active = false;
        group.batches += 1;
        group.transactions += batch.len() as u64;
        drop(group);
        self.apply_batch(batch)?;

        let (lock, cv) = &*own_slot;
        let mut result = lock
            .lock()
            .map_err(|_| StorageError::InvalidTransactionState {
                message: "commit slot poisoned".to_owned(),
            })?;
        while result.is_none() {
            result = cv
                .wait(result)
                .map_err(|_| StorageError::InvalidTransactionState {
                    message: "commit slot condvar poisoned".to_owned(),
                })?;
        }
        result
            .take()
            .ok_or_else(|| StorageError::InvalidTransactionState {
                message: "missing commit outcome".to_owned(),
            })?
    }

    fn apply_batch(&self, batch: Vec<PendingCommit>) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let outcomes = self.apply_batch_inner(&batch);
        for (index, pending) in batch.iter().enumerate() {
            let result: CommitResult = match &outcomes[index] {
                Ok((commit_ts, conflict)) => match conflict {
                    Some((key, snapshot_ts, current_ts)) => Err(StorageError::WriteConflict {
                        key: key.clone(),
                        snapshot_ts: *snapshot_ts,
                        current_ts: *current_ts,
                    }),
                    None => Ok(CommitInfo {
                        tx_id: pending.id,
                        commit_ts: *commit_ts,
                        writes: pending.writes.len(),
                        flushed: false,
                    }),
                },
                Err(message) => Err(StorageError::InvalidTransactionState {
                    message: message.clone(),
                }),
            };
            let (lock, cv) = &*pending.slot;
            let mut slot = lock
                .lock()
                .map_err(|_| StorageError::InvalidTransactionState {
                    message: "commit slot poisoned".to_owned(),
                })?;
            *slot = Some(result);
            cv.notify_all();
        }
        Ok(())
    }

    /// Returns `(reserved_ts, optional_conflict)` per batch member or an error
    /// message shared by the whole batch.
    fn apply_batch_inner(&self, batch: &[PendingCommit]) -> Vec<BatchOutcome> {
        // Batches must become visible in commit-timestamp order: hold the
        // pipeline lock until this batch's timestamps are published.
        let _pipeline = self.commit_pipeline.lock();
        let mut timestamps: Vec<Option<u64>> = Vec::with_capacity(batch.len());
        let mut conflicts: Vec<Option<(Vec<u8>, u64, u64)>> = Vec::with_capacity(batch.len());
        {
            let mut commits = match self.manager.lock_commits() {
                Ok(guard) => guard,
                Err(error) => {
                    return vec![Err(error.to_string()); batch.len()];
                }
            };
            for pending in batch {
                match TransactionManager::check_conflicts(&commits, &pending.keys, pending.read_ts)
                {
                    Ok(()) => {
                        let ts = self.manager.reserve_commit_ts();
                        TransactionManager::record_commits(&mut commits, &pending.keys, ts);
                        self.manager.prune_commits(&mut commits);
                        timestamps.push(Some(ts));
                        conflicts.push(None);
                    }
                    Err(StorageError::WriteConflict {
                        key,
                        snapshot_ts,
                        current_ts,
                    }) => {
                        timestamps.push(None);
                        conflicts.push(Some((key, snapshot_ts, current_ts)));
                    }
                    Err(error) => {
                        return vec![Err(error.to_string()); batch.len()];
                    }
                }
            }
        }

        let mut applied: Vec<(usize, AppliedWrites)> = Vec::new();
        {
            let mut wal = match self.lock_wal() {
                Ok(guard) => guard,
                Err(error) => return vec![Err(error.to_string()); batch.len()],
            };
            for (index, pending) in batch.iter().enumerate() {
                let Some(ts) = timestamps[index] else {
                    continue;
                };
                let mut entries = Vec::with_capacity(pending.writes.len());
                for (key, value) in &pending.writes {
                    let (op, bytes) = match value {
                        Some(value) => (WalOp::Put, value.as_slice()),
                        None => (WalOp::Delete, &[][..]),
                    };
                    let lsn = match wal.append(pending.id, op, 0, key, bytes) {
                        Ok(lsn) => lsn,
                        Err(error) => return vec![Err(error.to_string()); batch.len()],
                    };
                    entries.push((key.clone(), value.clone(), lsn));
                }
                if let Err(error) = wal.append(pending.id, WalOp::Commit, ts, &[], &[]) {
                    return vec![Err(error.to_string()); batch.len()];
                }
                applied.push((index, entries));
            }
            // One sequential write stream and one durability sync for the batch.
            if let Err(error) = wal.sync() {
                return vec![Err(error.to_string()); batch.len()];
            }
        }

        {
            let mut state = match self.lock_state() {
                Ok(guard) => guard,
                Err(error) => return vec![Err(error.to_string()); batch.len()],
            };
            for (index, entries) in applied {
                let ts = timestamps[index].unwrap_or(0);
                for (key, value, lsn) in entries {
                    match value {
                        Some(value) => state.active.put(&key, &value, ts, lsn),
                        None => state.active.delete(&key, ts, lsn),
                    }
                }
            }
        }
        if let Some(max_ts) = timestamps.iter().flatten().max().copied() {
            self.manager.publish_commit_ts(max_ts);
        }

        timestamps
            .into_iter()
            .zip(conflicts)
            .map(|(ts, conflict)| match ts {
                Some(ts) => Ok((ts, conflict)),
                None => Ok((0, conflict)),
            })
            .collect()
    }

    fn consider(best: &mut Option<MvccEntry>, key: &[u8], value: Option<&[u8]>, ts: u64, lsn: u64) {
        if best.as_ref().map_or(true, |current| ts > current.commit_ts) {
            *best = Some(MvccEntry {
                key: key.to_vec(),
                value: value.map(<[u8]>::to_vec),
                commit_ts: ts,
                lsn,
            });
        }
    }

    fn get_committed(&self, key: &[u8], read_ts: u64) -> Result<Option<MvccEntry>> {
        let mut best = None;
        let tables = {
            let state = self.lock_state()?;
            if let Some(entry) = state.active.get(key, read_ts) {
                Self::consider(
                    &mut best,
                    entry.key,
                    entry.value,
                    entry.commit_ts,
                    entry.lsn,
                );
            }
            for table in &state.immutable {
                if let Some(entry) = table.get(key, read_ts) {
                    Self::consider(
                        &mut best,
                        entry.key,
                        entry.value,
                        entry.commit_ts,
                        entry.lsn,
                    );
                }
            }
            state.tables.clone()
        };
        for table in tables {
            if let Some(entry) = table.get(key, read_ts)? {
                Self::consider(
                    &mut best,
                    &entry.key,
                    entry.value.as_deref(),
                    entry.commit_ts,
                    entry.lsn,
                );
            }
        }
        Ok(best)
    }

    /// Resolves a key to its newest visible value without cloning the bytes.
    fn get_with<F, R>(&self, key: &[u8], read_ts: u64, f: F) -> Result<Option<R>>
    where
        F: FnOnce(&[u8]) -> R,
    {
        enum Visible<'a> {
            Borrowed(&'a [u8]),
            Cached(ValueSlice),
            Tombstone,
        }
        let result = {
            let state = self.lock_state()?;
            fn consider<'a>(best: &mut Option<(u64, Visible<'a>)>, ts: u64, value: Visible<'a>) {
                if best.as_ref().map_or(true, |(current, _)| ts > *current) {
                    *best = Some((ts, value));
                }
            }
            let mut best: Option<(u64, Visible<'_>)> = None;
            if let Some(entry) = state.active.get(key, read_ts) {
                match entry.value {
                    Some(value) => consider(&mut best, entry.commit_ts, Visible::Borrowed(value)),
                    None => consider(&mut best, entry.commit_ts, Visible::Tombstone),
                }
            }
            for table in &state.immutable {
                if let Some(entry) = table.get(key, read_ts) {
                    match entry.value {
                        Some(value) => {
                            consider(&mut best, entry.commit_ts, Visible::Borrowed(value))
                        }
                        None => consider(&mut best, entry.commit_ts, Visible::Tombstone),
                    }
                }
            }
            let tables = state.tables.clone();
            for table in tables {
                if let Some((ts, slice)) = table.get_ref(key, read_ts)? {
                    match slice {
                        Some(slice) => consider(&mut best, ts, Visible::Cached(slice)),
                        None => consider(&mut best, ts, Visible::Tombstone),
                    }
                }
            }
            best.and_then(|(_, value)| match value {
                Visible::Borrowed(bytes) => Some(f(bytes)),
                Visible::Cached(slice) => Some(f(slice.as_slice())),
                Visible::Tombstone => None,
            })
        };
        Ok(result)
    }

    /// Collects visible entries only inside `[start, end)`, passing the bounds
    /// down to each MemTable/SSTable instead of scanning every stored key.
    fn collect_bounded(
        &self,
        start: &[u8],
        end: &[u8],
        read_ts: u64,
        limit: usize,
    ) -> Result<Vec<MvccEntry>> {
        let mut found: BTreeMap<Vec<u8>, MvccEntry> = BTreeMap::new();
        let insert = |entry: MvccEntry, found: &mut BTreeMap<Vec<u8>, MvccEntry>| {
            let replace = found
                .get(&entry.key)
                .map_or(true, |current| entry.commit_ts > current.commit_ts);
            if replace {
                found.insert(entry.key.clone(), entry);
            }
        };
        let to_entry = |entry: crate::memtable::MvccEntryRef<'_>| MvccEntry {
            key: entry.key.to_vec(),
            value: entry.value.map(<[u8]>::to_vec),
            commit_ts: entry.commit_ts,
            lsn: entry.lsn,
        };
        let tables = {
            let state = self.lock_state()?;
            let sources =
                std::iter::once(&state.active).chain(state.immutable.iter().map(Arc::as_ref));
            for table in sources {
                for entry in table.range_scan(start, end, read_ts, usize::MAX) {
                    // Keep tombstones: they must mask older committed versions
                    // living in other memtables or SSTables. The caller drops
                    // them after version resolution.
                    insert(to_entry(entry), &mut found);
                }
            }
            state.tables.clone()
        };
        for table in tables {
            for entry in table.range_scan(start, end, read_ts, usize::MAX)? {
                insert(
                    MvccEntry {
                        key: entry.key,
                        value: entry.value,
                        commit_ts: entry.commit_ts,
                        lsn: entry.lsn,
                    },
                    &mut found,
                );
            }
        }
        Ok(found.into_values().take(limit).collect())
    }

    fn collect_committed(
        &self,
        accept: impl Fn(&[u8]) -> bool,
        read_ts: u64,
        limit: usize,
    ) -> Result<Vec<MvccEntry>> {
        let mut found: BTreeMap<Vec<u8>, MvccEntry> = BTreeMap::new();
        let insert = |entry: MvccEntry, found: &mut BTreeMap<Vec<u8>, MvccEntry>| {
            let replace = found
                .get(&entry.key)
                .map_or(true, |current| entry.commit_ts > current.commit_ts);
            if replace {
                found.insert(entry.key.clone(), entry);
            }
        };
        let tables = {
            let state = self.lock_state()?;
            let sources =
                std::iter::once(&state.active).chain(state.immutable.iter().map(Arc::as_ref));
            for table in sources {
                for entry in table.range_scan(&[], &[], read_ts, usize::MAX) {
                    if accept(entry.key) {
                        insert(
                            MvccEntry {
                                key: entry.key.to_vec(),
                                value: entry.value.map(<[u8]>::to_vec),
                                commit_ts: entry.commit_ts,
                                lsn: entry.lsn,
                            },
                            &mut found,
                        );
                    }
                }
            }
            state.tables.clone()
        };
        for table in tables {
            for entry in table.range_scan(&[], &[], read_ts, usize::MAX)? {
                if accept(&entry.key) {
                    insert(
                        MvccEntry {
                            key: entry.key,
                            value: entry.value,
                            commit_ts: entry.commit_ts,
                            lsn: entry.lsn,
                        },
                        &mut found,
                    );
                }
            }
        }
        Ok(found.into_values().take(limit).collect())
    }
}

/// The embedded TakyonKV storage engine.
#[derive(Clone)]
pub struct StorageEngine {
    inner: Arc<EngineInner>,
}

impl StorageEngine {
    /// Opens (or creates) a database directory with the default configuration.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_config(path, StorageConfig::default())
    }

    /// Opens a database with an explicit [`StorageConfig`].
    pub fn open_with_config(path: impl AsRef<Path>, config: StorageConfig) -> Result<Self> {
        Self::open_with_config_and_threshold(path, config, DEFAULT_MEMTABLE_BYTES)
    }

    /// Opens a database with a custom MemTable flush threshold in bytes.
    pub fn with_flush_threshold(
        path: impl AsRef<Path>,
        _memtable_threshold: usize,
    ) -> Result<Self> {
        Self::open_with_config_and_threshold(path, StorageConfig::default(), _memtable_threshold)
    }

    fn open_with_config_and_threshold(
        path: impl AsRef<Path>,
        config: StorageConfig,
        _memtable_threshold: usize,
    ) -> Result<Self> {
        // Flush thresholds are now controlled explicitly via `flush()`; the
        // parameter is retained for API compatibility.
        let dir = path.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        // Resolve superseded files before anything is loaded: tables listed
        // in an effective journal record must never be read again, even if
        // an earlier deletion failed or was interrupted.
        remove_partial_files(&dir)?;
        let resolution = obsolete::resolve(&dir, &StdFileRemover)?;
        if let Some(upto) = resolution.undeleted_wal_upto {
            // Replaying superseded WAL segments would resurrect replaced
            // state; refuse to open until they can be deleted.
            return Err(StorageError::Corruption {
                reason: format!(
                    "superseded WAL segments up to {upto} could not be deleted; \
                     retry once no other process holds them open"
                ),
            });
        }
        let wal_reader = WalReader::open(&dir)?;
        let replay = wal_reader.replay()?;

        let mut active = MemTable::new();
        let mut max_commit_ts = 0_u64;
        let mut max_lsn = 0_u64;
        for record in &replay.committed {
            let CommittedRecord {
                lsn,
                key,
                value,
                commit_ts,
                ..
            } = record;
            match value {
                Some(value) => active.put(key, value, *commit_ts, *lsn),
                None => active.delete(key, *commit_ts, *lsn),
            }
            max_commit_ts = max_commit_ts.max(*commit_ts);
            max_lsn = max_lsn.max(*lsn);
        }
        wal_reader.truncate_torn_tails(&replay)?;

        let segment_id = wal_reader.segment_ids()?.last().copied().unwrap_or(0);
        let mut wal = WalWriter::open(&dir, segment_id, DEFAULT_SEGMENT_BYTES)?;
        wal.set_next_lsn(max_lsn.saturating_add(1));

        let block_cache = Arc::new(BlockCache::default());
        let mut tables = Vec::new();
        let mut next_table_id = 0_u64;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("sst-")
                && name.ends_with(".sst")
                && !resolution.excluded_tables.contains(name.as_ref())
            {
                tables.push(Arc::new(SsTableReader::open_with_cache(
                    entry.path(),
                    Some(Arc::clone(&block_cache)),
                )?));
            }
        }
        for table in &tables {
            next_table_id = next_table_id.max(table.meta().id + 1);
            // The commit clock must survive WAL truncation after a flush:
            // otherwise new snapshots would be pinned before SSTable versions.
            max_commit_ts = max_commit_ts.max(table.meta().max_ts);
        }
        // Newest tables first: higher level number then higher table id.
        tables.sort_by(|left, right| {
            right
                .meta()
                .level
                .cmp(&left.meta().level)
                .then_with(|| right.meta().id.cmp(&left.meta().id))
        });

        let manager = TransactionManager::new();
        manager.observe_commit_ts(max_commit_ts);
        Ok(Self {
            inner: Arc::new(EngineInner {
                dir,
                config,
                manager,
                state: Mutex::new(EngineState {
                    active,
                    immutable: Vec::new(),
                    tables,
                }),
                flush_lock: Mutex::new(()),
                commit_pipeline: TicketLock::new(),
                wal: Mutex::new(wal),
                group: Mutex::new(GroupState::default()),
                group_cv: Condvar::new(),
                next_table_id: AtomicU64::new(next_table_id),
                block_cache,
                active_writers: AtomicUsize::new(0),
                remover: Mutex::new(Arc::new(StdFileRemover)),
            }),
        })
    }

    /// Database directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.dir
    }

    /// Installs a deterministic I/O latency model in the WAL writer.
    pub fn set_write_delay(&self, delay: Box<dyn crate::wal::WriteDelay>) -> Result<()> {
        self.inner.lock_wal()?.set_delay(delay);
        Ok(())
    }

    /// Replaces the hook that deletes superseded SSTables and WAL segments.
    ///
    /// Fault-injection tests use this to simulate deletions that fail, e.g.
    /// on Windows while another process still holds a file open.
    pub fn set_file_remover(&self, remover: Arc<dyn FileRemover>) -> Result<()> {
        *self.inner.lock_remover()? = remover;
        Ok(())
    }

    /// Number of superseded files whose deletion is still pending.
    pub fn pending_obsolete_files(&self) -> Result<usize> {
        Ok(obsolete::load_journal(&self.inner.dir)?
            .iter()
            .map(|record| record.tables.len() + usize::from(record.wal_upto.is_some()))
            .sum())
    }

    /// Retries pending deletions of superseded files. Callers must hold the
    /// flush lock so no replacement is in progress.
    fn retry_obsolete(&self) -> Result<()> {
        let remover = Arc::clone(&*self.inner.lock_remover()?);
        obsolete::resolve(&self.inner.dir, remover.as_ref())?;
        Ok(())
    }

    /// Synthetic-delay helper for deterministic simulation tests.
    #[must_use]
    pub fn synthetic_delay(work: u32) -> SyntheticDelay {
        SyntheticDelay::new(work)
    }

    /// Begins a read-only transaction pinned to the current snapshot.
    #[must_use]
    pub fn begin_read_only(&self) -> Transaction {
        self.begin(TransactionKind::ReadOnly)
    }

    /// Begins a read-write transaction pinned to the current snapshot.
    #[must_use]
    pub fn begin_read_write(&self) -> Transaction {
        self.begin(TransactionKind::ReadWrite)
    }

    fn begin(&self, kind: TransactionKind) -> Transaction {
        let tx = self.inner.manager.begin(kind);
        Transaction {
            inner: Arc::clone(&self.inner),
            tx,
            writes: Vec::new(),
            savepoints: Vec::new(),
            finished: false,
        }
    }

    /// Freezes the active MemTable and flushes all frozen tables to an SSTable.
    ///
    /// Returns `None` when there is nothing durable to flush.
    pub fn flush(&self) -> Result<Option<SsTableMeta>> {
        let _flush_guard =
            self.inner
                .flush_lock
                .lock()
                .map_err(|_| StorageError::InvalidTransactionState {
                    message: "flush lock poisoned".to_owned(),
                })?;
        self.flush_locked()
    }

    /// Flush body; the caller must hold `flush_lock`.
    fn flush_locked(&self) -> Result<Option<SsTableMeta>> {
        self.retry_obsolete()?;
        // Rotating the WAL and freezing the MemTable must be atomic with
        // respect to commit batches: a batch whose frames landed in the old
        // segment must also land in the frozen MemTable, otherwise deleting
        // the old segment after the flush would drop committed data.
        let (flushed_segment, frozen) = {
            let _pipeline = self.inner.commit_pipeline.lock();
            let mut state = self.inner.lock_state()?;
            if state.active.is_empty() && state.immutable.is_empty() {
                return Ok(None);
            }
            // Rotate first so new writes cannot land in a segment we are
            // about to delete after the flush becomes durable.
            let flushed_segment = self.inner.lock_wal()?.rotate()? - 1;
            // Keep the frozen table readable (as an immutable MemTable) while
            // the SSTable is built; removing it here would make committed
            // versions invisible to concurrent readers until the SSTable is
            // installed.
            let active = Arc::new(std::mem::take(&mut state.active));
            state.immutable.insert(0, active);
            (flushed_segment, state.immutable.clone())
        };

        let id = self.inner.next_table_id.fetch_add(1, Ordering::AcqRel);
        let mut builder =
            SsTableBuilder::with_codec(DEFAULT_BLOCK_SIZE, self.inner.config.compression);
        for table in &frozen {
            for entry in table.iter_versions() {
                builder.add(entry.key, entry.value, entry.commit_ts, entry.lsn);
            }
        }
        let meta = builder.finish(&self.inner.dir, id, 0)?;
        let reader = Arc::new(SsTableReader::open_with_cache(
            &meta.path,
            Some(Arc::clone(&self.inner.block_cache)),
        )?);
        {
            // Swap the frozen MemTables for the SSTable in one step so every
            // committed version stays visible throughout the flush.
            let mut state = self.inner.lock_state()?;
            state
                .immutable
                .retain(|table| !frozen.iter().any(|done| Arc::ptr_eq(done, table)));
            state.tables.insert(0, reader);
        }
        WalWriter::delete_segments_up_to(&self.inner.dir, flushed_segment)?;
        Ok(Some(meta))
    }

    /// Compacts all resident SSTables, reclaiming obsolete MVCC versions.
    pub fn compact(&self) -> Result<Option<CompactionResult>> {
        // Serialize with flushes (and other compactions): the table list is
        // replaced wholesale below, so an SSTable installed by a concurrent
        // flush would otherwise vanish from the read path.
        let _flush_guard =
            self.inner
                .flush_lock
                .lock()
                .map_err(|_| StorageError::InvalidTransactionState {
                    message: "flush lock poisoned".to_owned(),
                })?;
        let inputs = {
            let state = self.inner.lock_state()?;
            state
                .tables
                .iter()
                .map(|reader| reader.meta().clone())
                .collect::<Vec<_>>()
        };
        self.retry_obsolete()?;
        if inputs.is_empty() {
            return Ok(None);
        }
        let output_id = self.inner.next_table_id.load(Ordering::Acquire);
        let output_name = sstable_file_name(output_id, 1);
        // Journal the replacement before its output can appear: from the
        // moment the output exists the inputs are obsolete, even if deleting
        // them fails, so dropped versions and tombstones cannot resurface.
        obsolete::append_record(
            &self.inner.dir,
            ObsoleteRecord {
                output: output_name.clone(),
                wal_upto: None,
                tables: inputs.iter().filter_map(table_file_name).collect(),
            },
        )?;
        let mut compactor = Compactor::new(&self.inner.dir, output_id)
            .with_compression(self.inner.config.compression);
        let low_water_mark = self.inner.manager.low_water_mark();
        let keep_base_for_snapshot = self.inner.manager.active_read_count() > 0;
        let result = match compactor.compact(&inputs, low_water_mark, 1, keep_base_for_snapshot) {
            Ok(Some(result)) => result,
            Ok(None) => {
                self.abandon_replacement(&output_name)?;
                return Ok(None);
            }
            Err(error) => {
                self.abandon_replacement(&output_name)?;
                return Err(error);
            }
        };
        self.inner
            .next_table_id
            .store(compactor.next_id(), Ordering::Release);

        let old_readers = {
            let mut state = self.inner.lock_state()?;
            let old = std::mem::take(&mut state.tables);
            state.tables.push(Arc::new(SsTableReader::open_with_cache(
                &result.output.path,
                Some(Arc::clone(&self.inner.block_cache)),
            )?));
            old
        };
        drop(old_readers); // release our file handles before deletion
                           // Deletes the inputs; failures (e.g. a reader elsewhere still holds a
                           // file open on Windows) stay journaled and are retried on the next
                           // flush, compaction or startup.
        self.retry_obsolete()?;
        Ok(Some(result))
    }

    /// Removes the journal record of a replacement that did not complete.
    ///
    /// If the output reached its final name anyway it is deleted first, so
    /// the inputs stay authoritative; if that fails the record is kept and
    /// the (complete) output wins at the next startup.
    fn abandon_replacement(&self, output_name: &str) -> Result<()> {
        let path = self.inner.dir.join(output_name);
        if path.exists() && fs::remove_file(&path).is_err() {
            return Ok(());
        }
        obsolete::discard_record(&self.inner.dir, output_name)
    }

    /// Exports a deterministic, CRC32-verified image of all live keys at the
    /// current MVCC snapshot, including system catalog/stats and index keys.
    pub fn export_snapshot(&self) -> Result<Vec<u8>> {
        let read_ts = self.inner.manager.last_commit_ts();
        let mut entries = self
            .inner
            .collect_committed(|_| true, read_ts, usize::MAX)?;
        entries.retain(|entry| !entry.is_tombstone());
        entries.sort_by(|left, right| left.key.cmp(&right.key));
        SnapshotData {
            read_ts,
            entries: entries
                .into_iter()
                .map(|entry| (entry.key, entry.value.unwrap_or_default()))
                .collect(),
        }
        .to_bytes()
    }

    /// Atomically replaces local state with a received snapshot and advances
    /// the MVCC clock; no process restart is required.
    pub fn install_snapshot(&self, bytes: &[u8]) -> Result<u64> {
        let snapshot = SnapshotData::from_bytes(bytes)?;
        let _flush_guard =
            self.inner
                .flush_lock
                .lock()
                .map_err(|_| StorageError::InvalidTransactionState {
                    message: "flush lock poisoned".to_owned(),
                })?;

        // No commit batch may interleave with the state replacement.
        let pipeline = self.inner.commit_pipeline.lock();
        self.retry_obsolete()?;
        // New commits go to a fresh WAL segment; every older segment and every
        // current SSTable describes the state being replaced.
        let old_segment = self.inner.lock_wal()?.rotate()?.saturating_sub(1);
        let output_id = self.inner.next_table_id.fetch_add(1, Ordering::AcqRel);
        let output_name = sstable_file_name(output_id, 0);
        let old_tables = {
            let state = self.inner.lock_state()?;
            state
                .tables
                .iter()
                .filter_map(|reader| table_file_name(reader.meta()))
                .collect::<Vec<_>>()
        };
        // The snapshot SSTable appearing under its final name is the commit
        // point: from then on the old tables and WAL segments are obsolete,
        // and before it a crash leaves the previous state intact.
        obsolete::append_record(
            &self.inner.dir,
            ObsoleteRecord {
                output: output_name.clone(),
                wal_upto: Some(old_segment),
                tables: old_tables,
            },
        )?;
        let mut entries = snapshot.entries.iter().collect::<Vec<_>>();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut builder =
            SsTableBuilder::with_codec(DEFAULT_BLOCK_SIZE, self.inner.config.compression);
        for (lsn, (key, value)) in (1_u64..).zip(entries) {
            builder.add(key, Some(value), snapshot.read_ts, lsn);
        }
        let reader = match builder
            .finish(&self.inner.dir, output_id, 0)
            .and_then(|meta| {
                SsTableReader::open_with_cache(
                    &meta.path,
                    Some(Arc::clone(&self.inner.block_cache)),
                )
            }) {
            Ok(reader) => Arc::new(reader),
            Err(error) => {
                self.abandon_replacement(&output_name)?;
                return Err(error);
            }
        };
        let old = {
            let mut state = self.inner.lock_state()?;
            let old = std::mem::take(&mut *state);
            state.tables.push(reader);
            old
        };
        self.inner.lock_wal()?.set_next_lsn(1);
        self.inner.block_cache.clear()?;
        self.inner.manager.observe_commit_ts(snapshot.read_ts);
        drop(pipeline);
        drop(old);
        // Delete the superseded tables and WAL segments (or keep them
        // journaled for a later retry if deletion fails).
        self.retry_obsolete()?;
        Ok(snapshot.read_ts)
    }

    /// Configures WAL group-commit coalescing.
    pub fn set_group_commit_config(&self, config: GroupCommitConfig) -> Result<()> {
        let mut group = self.inner.lock_group()?;
        group.config = config;
        self.inner.group_cv.notify_all();
        Ok(())
    }

    /// Current group-commit counters.
    pub fn group_commit_stats(&self) -> Result<GroupCommitStats> {
        let group = self.inner.lock_group()?;
        Ok(GroupCommitStats {
            batches: group.batches,
            transactions: group.transactions,
            wal_syncs: self.inner.lock_wal()?.sync_count(),
            concurrency_streak: group.concurrency_streak,
        })
    }

    /// Counters for the engine-wide bounded SSTable block cache.
    pub fn block_cache_stats(&self) -> Result<BlockCacheStats> {
        self.inner.block_cache.stats()
    }

    /// Aggregate on-disk footprint and compression telemetry of resident
    /// SSTables. Counters are read from the CRC-protected block indexes, so
    /// they remain accurate after a reopen or compaction.
    pub fn storage_stats(&self) -> Result<StorageStats> {
        let state = self.inner.lock_state()?;
        let mut stats = StorageStats {
            sstable_count: state.tables.len(),
            ..StorageStats::default()
        };
        for table in &state.tables {
            let meta = table.meta();
            let compression: &SsTableStats = &meta.compression;
            stats.disk_bytes = stats.disk_bytes.saturating_add(meta.file_size);
            stats.raw_bytes_written = stats
                .raw_bytes_written
                .saturating_add(compression.raw_bytes_written);
            stats.compressed_bytes_written = stats
                .compressed_bytes_written
                .saturating_add(compression.compressed_bytes_written);
            stats.blocks_compressed = stats
                .blocks_compressed
                .saturating_add(compression.blocks_compressed);
            stats.blocks_stored_raw = stats
                .blocks_stored_raw
                .saturating_add(compression.blocks_stored_raw);
        }
        Ok(stats)
    }

    /// Current engine counters.
    pub fn stats(&self) -> Result<EngineStats> {
        let state = self.inner.lock_state()?;
        Ok(EngineStats {
            active_bytes: state.active.bytes_used(),
            active_versions: state.active.len(),
            immutable_count: state.immutable.len(),
            sstable_count: state.tables.len(),
            low_water_mark: self.inner.manager.low_water_mark(),
            last_commit_ts: self.inner.manager.last_commit_ts(),
            active_readers: self.inner.manager.active_read_count(),
        })
    }
}

/// Named restore point inside an open [`Transaction`].
struct Savepoint {
    name: String,
    writes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// A snapshot-isolated transaction on a [`StorageEngine`].
pub struct Transaction {
    inner: Arc<EngineInner>,
    tx: TransactionId,
    writes: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    savepoints: Vec<Savepoint>,
    finished: bool,
}

impl Transaction {
    /// Transaction identifier.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.tx.id
    }

    /// Pinned snapshot timestamp.
    #[must_use]
    pub const fn read_ts(&self) -> u64 {
        self.tx.read_ts
    }

    /// Returns `true` for a read-only transaction.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(self.tx.kind, TransactionKind::ReadOnly)
    }

    /// Number of buffered mutations.
    #[must_use]
    pub fn writes(&self) -> usize {
        self.writes.len()
    }

    fn ensure_writable(&self) -> Result<()> {
        if self.tx.kind == TransactionKind::ReadOnly {
            return Err(StorageError::InvalidTransactionState {
                message: "read-only transaction cannot write".to_owned(),
            });
        }
        Ok(())
    }

    /// Reads a key from this transaction's snapshot (own writes included).
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        for (written_key, value) in self.writes.iter().rev() {
            if written_key.as_slice() == key {
                return Ok(value.clone());
            }
        }
        Ok(self
            .inner
            .get_committed(key, self.tx.read_ts)?
            .and_then(|entry| entry.value))
    }

    /// Reads one value without cloning it, decoding directly from borrowed
    /// MemTable bytes or a block-cache slice.
    pub fn get_with<F, R>(&self, key: &[u8], f: F) -> Result<Option<R>>
    where
        F: FnOnce(&[u8]) -> R,
    {
        for (written_key, value) in self.writes.iter().rev() {
            if written_key.as_slice() == key {
                return Ok(value.as_ref().map(|bytes| f(bytes)));
            }
        }
        self.inner.get_with(key, self.tx.read_ts, f)
    }

    /// Reads the full visible entry (including timestamp) for a key.
    pub fn get_entry(&self, key: &[u8]) -> Result<Option<MvccEntry>> {
        for (written_key, value) in self.writes.iter().rev() {
            if written_key.as_slice() == key {
                return Ok(Some(MvccEntry {
                    key: key.to_vec(),
                    value: value.clone(),
                    commit_ts: self.tx.read_ts,
                    lsn: 0,
                }));
            }
        }
        self.inner.get_committed(key, self.tx.read_ts)
    }

    /// Returns up to `limit` visible entries with keys starting with `prefix`.
    pub fn prefix_scan(&self, prefix: &[u8], limit: usize) -> Result<Vec<MvccEntry>> {
        let mut entries: Vec<MvccEntry> = self
            .inner
            .collect_bounded(prefix, &prefix_end(prefix), self.tx.read_ts, limit)?
            .into_iter()
            .filter(|entry| !entry.is_tombstone())
            .collect();
        for (key, value) in &self.writes {
            if !key.starts_with(prefix) {
                continue;
            }
            if let Some(value) = value {
                let entry = MvccEntry {
                    key: key.clone(),
                    value: Some(value.clone()),
                    commit_ts: self.tx.read_ts,
                    lsn: 0,
                };
                if let Some(existing) = entries.iter_mut().find(|item| item.key == *key) {
                    *existing = entry;
                } else if entries.len() < limit {
                    entries.push(entry);
                }
            } else {
                // An uncommitted delete must hide the committed version too.
                entries.retain(|item| item.key != *key);
            }
        }
        entries.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(entries.into_iter().take(limit).collect())
    }

    /// Returns up to `limit` visible entries with keys in `[start, end)`.
    pub fn range_scan(&self, start: &[u8], end: &[u8], limit: usize) -> Result<Vec<MvccEntry>> {
        let mut entries: Vec<MvccEntry> = self
            .inner
            .collect_bounded(start, end, self.tx.read_ts, limit)?
            .into_iter()
            .filter(|entry| !entry.is_tombstone())
            .collect();
        for (key, value) in &self.writes {
            if !((start.is_empty() || key.as_slice() >= start)
                && (end.is_empty() || key.as_slice() < end))
            {
                continue;
            }
            if let Some(value) = value {
                let entry = MvccEntry {
                    key: key.clone(),
                    value: Some(value.clone()),
                    commit_ts: self.tx.read_ts,
                    lsn: 0,
                };
                if let Some(existing) = entries.iter_mut().find(|item| item.key == *key) {
                    *existing = entry;
                } else if entries.len() < limit {
                    entries.push(entry);
                }
            } else {
                entries.retain(|item| item.key != *key);
            }
        }
        entries.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(entries.into_iter().take(limit).collect())
    }

    /// Buffers a put in this transaction.
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Result<()> {
        self.ensure_writable()?;
        let key = key.into();
        let value = value.into();
        if let Some(existing) = self.writes.iter_mut().find(|(stored, _)| *stored == key) {
            existing.1 = Some(value);
        } else {
            self.writes.push((key, Some(value)));
        }
        Ok(())
    }

    /// Records a named restore point for the current write set.
    ///
    /// # Examples
    #[doc = concat!("\n```rust\n", include_str!("../examples/storage_savepoint.rs"), "```\n")]
    pub fn savepoint(&mut self, name: impl Into<String>) -> Result<()> {
        if self.finished {
            return Err(StorageError::InvalidTransactionState {
                message: "transaction is already finished".to_owned(),
            });
        }
        self.savepoints.push(Savepoint {
            name: name.into(),
            writes: self.writes.clone(),
        });
        Ok(())
    }

    /// Restores the write set to a named savepoint and keeps that savepoint.
    ///
    /// Savepoints created after `name` are discarded, matching PostgreSQL
    /// `ROLLBACK TO SAVEPOINT`.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        if self.finished {
            return Err(StorageError::InvalidTransactionState {
                message: "transaction is already finished".to_owned(),
            });
        }
        let index = self
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name == name)
            .ok_or_else(|| StorageError::InvalidTransactionState {
                message: format!("savepoint '{name}' does not exist"),
            })?;
        self.writes = self.savepoints[index].writes.clone();
        self.savepoints.truncate(index + 1);
        Ok(())
    }

    /// Drops a named savepoint and any savepoints created after it.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        if self.finished {
            return Err(StorageError::InvalidTransactionState {
                message: "transaction is already finished".to_owned(),
            });
        }
        let index = self
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name == name)
            .ok_or_else(|| StorageError::InvalidTransactionState {
                message: format!("savepoint '{name}' does not exist"),
            })?;
        self.savepoints.truncate(index);
        Ok(())
    }

    /// Buffers a delete (tombstone) in this transaction.
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> Result<()> {
        self.ensure_writable()?;
        let key = key.into();
        if let Some(existing) = self.writes.iter_mut().find(|(stored, _)| *stored == key) {
            existing.1 = None;
        } else {
            self.writes.push((key, None));
        }
        Ok(())
    }

    /// Atomically commits: WAL append + sync, then MemTable apply.
    ///
    /// Conflicting concurrent writers are rejected with
    /// [`StorageError::WriteConflict`] (first committer wins).
    pub fn commit(mut self) -> Result<CommitInfo> {
        self.commit_in_place()
    }

    /// Commits the buffered writes without consuming the transaction object.
    ///
    /// This is used by long-lived sessions that keep one transaction open
    /// across several statements; the session owns the transaction and decides
    /// when to finish it.
    pub fn commit_in_place(&mut self) -> Result<CommitInfo> {
        self.ensure_writable()?;
        let _writer_guard = WriterGuard(Arc::clone(&self.inner));
        self.inner.active_writers.fetch_add(1, Ordering::AcqRel);
        let keys: Vec<Vec<u8>> = self.writes.iter().map(|(key, _)| key.clone()).collect();
        let slot: CommitSlot = Arc::new((Mutex::new(None), Condvar::new()));
        let pending = PendingCommit {
            id: self.tx.id,
            read_ts: self.tx.read_ts,
            keys,
            writes: self.writes.clone(),
            slot: Arc::clone(&slot),
        };

        let (is_leader, threshold_reached) = {
            let mut group = self.inner.lock_group()?;
            group.pending.push(pending);
            let config = group.config;
            let threshold_reached = group.pending.len() >= config.max_txns
                || pending_bytes(&group.pending) >= config.max_bytes;
            let is_leader = if group.leader_active {
                false
            } else {
                group.leader_active = true;
                self.inner.group_cv.notify_one();
                true
            };
            (is_leader, threshold_reached)
        };
        if !is_leader && threshold_reached {
            // Wake the sleeping leader without waiting for the delay to expire.
            self.inner.group_cv.notify_one();
        }

        let result = if is_leader {
            self.inner.run_batch(slot)
        } else {
            let (lock, cv) = &*slot;
            let mut outcome = lock
                .lock()
                .map_err(|_| StorageError::InvalidTransactionState {
                    message: "commit slot poisoned".to_owned(),
                })?;
            while outcome.is_none() {
                outcome = cv
                    .wait(outcome)
                    .map_err(|_| StorageError::InvalidTransactionState {
                        message: "commit slot condvar poisoned".to_owned(),
                    })?;
            }
            match outcome.take() {
                Some(result) => result,
                None => Err(StorageError::InvalidTransactionState {
                    message: "missing commit outcome".to_owned(),
                }),
            }
        };

        self.inner.manager.end(self.tx);
        self.finished = true;
        result
    }

    /// Rolls back by appending an `Abort` frame and releasing the snapshot.
    pub fn rollback(mut self) -> Result<()> {
        self.rollback_in_place()
    }

    /// Aborts the transaction without consuming the transaction object.
    pub fn rollback_in_place(&mut self) -> Result<()> {
        if !self.is_read_only() {
            let mut wal = self.inner.lock_wal()?;
            wal.append(self.tx.id, WalOp::Abort, 0, &[], &[])?;
            wal.sync()?;
        }
        self.inner.manager.end(self.tx);
        self.finished = true;
        Ok(())
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.finished {
            self.inner.manager.end(self.tx);
        }
    }
}

/// Helper used by index/query layers to merge SSTable entries.
#[must_use]
pub fn merge_entries(entries: &[SsEntry], read_ts: u64) -> Vec<SsEntry> {
    let mut best: BTreeMap<Vec<u8>, SsEntry> = BTreeMap::new();
    for entry in entries {
        if entry.commit_ts > read_ts {
            continue;
        }
        let replace = best.get(&entry.key).map_or(true, |current| {
            entry.commit_ts > current.commit_ts
                || (entry.commit_ts == current.commit_ts && entry.lsn > current.lsn)
        });
        if replace {
            best.insert(entry.key.clone(), entry.clone());
        }
    }
    best.into_values().collect()
}

/// Bare file name of an SSTable, as recorded in the obsolete-files journal.
fn table_file_name(meta: &SsTableMeta) -> Option<String> {
    meta.path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Deletes leftovers of interrupted atomic writes (`*.tmp` siblings of
/// SSTables and of the obsolete-files journal); they were never visible.
fn remove_partial_files(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(crate::sstable::SSTABLE_TMP_SUFFIX)
            && (name.starts_with("sst-") || name.starts_with(obsolete::OBSOLETE_JOURNAL_FILE))
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_info_and_entry_helpers() {
        let entry = MvccEntry {
            key: b"k".to_vec(),
            value: None,
            commit_ts: 1,
            lsn: 2,
        };
        assert!(entry.is_tombstone());
        let entries = vec![
            SsEntry {
                key: b"k".to_vec(),
                value: Some(b"old".to_vec()),
                commit_ts: 1,
                lsn: 1,
            },
            SsEntry {
                key: b"k".to_vec(),
                value: Some(b"new".to_vec()),
                commit_ts: 3,
                lsn: 2,
            },
            SsEntry {
                key: b"k".to_vec(),
                value: Some(b"future".to_vec()),
                commit_ts: 9,
                lsn: 3,
            },
        ];
        let merged = merge_entries(&entries, 5);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].value.as_deref(), Some(&b"new"[..]));
    }
}
