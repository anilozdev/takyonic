//! Monotonic-timestamp MVCC transaction manager (snapshot isolation).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::error::{Result, StorageError};

/// Kind of transaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TransactionKind {
    /// Snapshot read transaction; cannot write.
    ReadOnly,
    /// Snapshot read plus write transaction.
    ReadWrite,
}

/// Identity and pinned snapshot of a transaction.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TransactionId {
    /// Unique transaction identifier.
    pub id: u64,
    /// Snapshot timestamp pinned at `begin`.
    pub read_ts: u64,
    /// Transaction kind.
    pub kind: TransactionKind,
}

/// Guard for the write-write conflict table.
pub type CommitGuard<'a> = MutexGuard<'a, BTreeMap<Vec<u8>, u64>>;

/// Allocates timestamps, pins read snapshots, and detects write conflicts.
///
/// The two mutexes are per-manager (never process-global) and only protect
/// small in-memory maps; readers never acquire them on the read path.
pub struct TransactionManager {
    next_tx_id: AtomicU64,
    next_ts: AtomicU64,
    last_commit_ts: AtomicU64,
    active_reads: Mutex<BTreeMap<u64, u64>>,
    latest_commits: Mutex<BTreeMap<Vec<u8>, u64>>,
}

impl TransactionManager {
    /// Creates a manager at timestamp zero.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_tx_id: AtomicU64::new(1),
            next_ts: AtomicU64::new(0),
            last_commit_ts: AtomicU64::new(0),
            active_reads: Mutex::new(BTreeMap::new()),
            latest_commits: Mutex::new(BTreeMap::new()),
        }
    }

    /// Number of currently active read snapshots.
    #[must_use]
    pub fn active_read_count(&self) -> usize {
        self.active_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Last committed timestamp.
    #[must_use]
    pub fn last_commit_ts(&self) -> u64 {
        self.last_commit_ts.load(Ordering::Acquire)
    }

    /// Begins a transaction pinned to the current committed snapshot.
    #[must_use]
    pub fn begin(&self, kind: TransactionKind) -> TransactionId {
        let id = self.next_tx_id.fetch_add(1, Ordering::Relaxed);
        let read_ts = self.last_commit_ts.load(Ordering::Acquire);
        if kind == TransactionKind::ReadOnly {
            self.active_reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id, read_ts);
        }
        TransactionId {
            id,
            read_ts,
            kind,
        }
    }

    /// Allocates the next strictly monotonic commit timestamp.
    #[must_use]
    pub fn allocate_commit_ts(&self) -> u64 {
        let ts = self.reserve_commit_ts();
        self.publish_commit_ts(ts);
        ts
    }

    /// Reserves a timestamp without publishing it to new snapshots.
    ///
    /// Group commit reserves timestamps for a whole batch, writes the WAL,
    /// applies versions, and only then publishes the batch boundary.
    #[must_use]
    pub fn reserve_commit_ts(&self) -> u64 {
        self.next_ts.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Publishes a reserved timestamp as the visible commit boundary.
    pub fn publish_commit_ts(&self, ts: u64) {
        self.last_commit_ts.fetch_max(ts, Ordering::Release);
    }

    /// Replays a commit timestamp recovered from the WAL.
    pub fn observe_commit_ts(&self, ts: u64) {
        self.next_ts.fetch_max(ts, Ordering::AcqRel);
        self.last_commit_ts.fetch_max(ts, Ordering::AcqRel);
    }

    /// Finishes a transaction, releasing its read snapshot.
    pub fn end(&self, tx: TransactionId) {
        self.active_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&tx.id);
    }

    /// Oldest snapshot timestamp still in use by a reader.
    #[must_use]
    pub fn low_water_mark(&self) -> u64 {
        let reads = self
            .active_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reads
            .values()
            .copied()
            .min()
            .unwrap_or_else(|| self.last_commit_ts.load(Ordering::Acquire))
    }

    /// Locks the conflict table for an atomic first-committer-wins check.
    pub fn lock_commits(&self) -> Result<CommitGuard<'_>> {
        self.latest_commits
            .lock()
            .map_err(|_| StorageError::InvalidTransactionState {
                message: "commit table lock poisoned".to_owned(),
            })
    }

    /// Checks all keys against the supplied guard, rejecting stale snapshots.
    pub fn check_conflicts(
        commits: &CommitGuard<'_>,
        keys: &[Vec<u8>],
        read_ts: u64,
    ) -> Result<()> {
        for key in keys {
            if let Some(current) = commits.get(key) {
                if *current > read_ts {
                    return Err(StorageError::WriteConflict {
                        key: key.clone(),
                        snapshot_ts: read_ts,
                        current_ts: *current,
                    });
                }
            }
        }
        Ok(())
    }

    /// Records the commit timestamp of each written key while holding the guard.
    pub fn record_commits(commits: &mut CommitGuard<'_>, keys: &[Vec<u8>], commit_ts: u64) {
        for key in keys {
            commits.insert(key.clone(), commit_ts);
        }
    }
}

impl Default for TransactionManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readers_pin_snapshots_and_define_low_water_mark() {
        let manager = TransactionManager::new();
        assert_eq!(manager.low_water_mark(), 0);
        let first = manager.begin(TransactionKind::ReadOnly);
        assert_eq!(first.read_ts, 0);
        assert_eq!(manager.allocate_commit_ts(), 1);
        assert_eq!(manager.allocate_commit_ts(), 2);
        let second = manager.begin(TransactionKind::ReadWrite);
        assert_eq!(second.read_ts, 2);
        assert_eq!(manager.active_read_count(), 1);
        assert_eq!(manager.low_water_mark(), 0);
        manager.end(first);
        assert_eq!(manager.low_water_mark(), 2);
        manager.end(second);
        assert_eq!(manager.low_water_mark(), 2);

        manager.observe_commit_ts(9);
        assert_eq!(manager.last_commit_ts(), 9);
        assert_eq!(manager.begin(TransactionKind::ReadOnly).read_ts, 9);
    }

    #[test]
    fn first_committer_wins_is_detected() -> Result<()> {
        let manager = TransactionManager::new();
        let writer = manager.begin(TransactionKind::ReadWrite);
        let stale = manager.begin(TransactionKind::ReadWrite); // pinned at ts 0
        {
            let mut commits = manager.lock_commits()?;
            TransactionManager::check_conflicts(&commits, &[b"k".to_vec()], writer.read_ts)?;
            let ts = manager.allocate_commit_ts();
            TransactionManager::record_commits(&mut commits, &[b"k".to_vec()], ts);
        }

        let commits = manager.lock_commits()?;
        let result = TransactionManager::check_conflicts(&commits, &[b"k".to_vec()], stale.read_ts);
        assert!(matches!(
            result,
            Err(StorageError::WriteConflict {
                current_ts: 1,
                ..
            })
        ));
        drop(commits);
        manager.end(writer);
        manager.end(stale);
        Ok(())
    }
}
