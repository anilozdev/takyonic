//! Thread-safe in-memory cache for catalog and statistics metadata.
//!
//! Read-only TQL planning used to scan `_sys/catalog/...` and `_sys/stats/...`
//! keys for every statement. The cache stores lazily loaded snapshots stamped
//! with an atomic schema epoch; DDL and statistics commits bump that epoch and
//! clear the stale entries, so readers never observe torn metadata.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::catalog::{IndexDefinition, TableMeta};
use crate::error::{QueryError, Result};
use crate::stats::TableStats;

#[derive(Debug, Default)]
struct CacheContents {
    tables: Option<(u64, Vec<TableMeta>)>,
    indexes: Option<(u64, Vec<IndexDefinition>)>,
    stats: HashMap<String, (u64, TableStats)>,
}

/// Observability counters for metadata cache verification.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Number of catalog snapshots loaded from storage.
    pub catalog_fills: u64,
    /// Number of statistics snapshots loaded from storage.
    pub stats_fills: u64,
    /// Number of reads satisfied entirely from memory.
    pub hits: u64,
    /// Current schema epoch (incremented on every invalidation).
    pub epoch: u64,
}

/// Shared, lazily populated metadata cache with atomic epoch invalidation.
#[derive(Clone, Debug, Default)]
pub struct MetadataCache {
    epoch: Arc<AtomicU64>,
    contents: Arc<RwLock<CacheContents>>,
    catalog_fills: Arc<AtomicU64>,
    stats_fills: Arc<AtomicU64>,
    hits: Arc<AtomicU64>,
}

impl MetadataCache {
    /// Creates an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current schema epoch.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Atomically invalidates every cached snapshot.
    pub fn invalidate(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let mut contents = self
            .contents
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        contents.tables = None;
        contents.indexes = None;
        contents.stats.clear();
    }

    /// Counters used to prove that planning avoided storage scans.
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            catalog_fills: self.catalog_fills.load(Ordering::Relaxed),
            stats_fills: self.stats_fills.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            epoch: self.epoch(),
        }
    }

    fn read(&self) -> Result<RwLockReadGuard<'_, CacheContents>> {
        self.contents
            .read()
            .map_err(|_| QueryError::Internal {
                message: "metadata cache read lock poisoned".to_owned(),
            })
    }

    fn write(&self) -> Result<RwLockWriteGuard<'_, CacheContents>> {
        self.contents
            .write()
            .map_err(|_| QueryError::Internal {
                message: "metadata cache write lock poisoned".to_owned(),
            })
    }

    fn resolve<T: Clone>(
        &self,
        reader: impl Fn(&CacheContents, u64) -> Option<T>,
        writer: impl FnOnce(&mut CacheContents, u64, T),
        mut loader: impl FnMut() -> Result<T>,
        fills: &AtomicU64,
    ) -> Result<T> {
        for _ in 0..8 {
            let epoch = self.epoch.load(Ordering::SeqCst);
            {
                let contents = self.read()?;
                if let Some(value) = reader(&contents, epoch) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(value);
                }
            }
            let value = loader()?;
            let mut contents = self.write()?;
            if self.epoch.load(Ordering::SeqCst) != epoch {
                drop(contents);
                continue;
            }
            if let Some(existing) = reader(&contents, epoch) {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(existing);
            }
            writer(&mut contents, epoch, value.clone());
            fills.fetch_add(1, Ordering::Relaxed);
            return Ok(value);
        }
        Err(QueryError::Internal {
            message: "metadata cache invalidated repeatedly during load".to_owned(),
        })
    }

    /// Returns all table definitions, loading them from storage on a miss.
    pub fn tables(&self, loader: impl FnMut() -> Result<Vec<TableMeta>>) -> Result<Vec<TableMeta>> {
        self.resolve(
            |contents, epoch| {
                contents
                    .tables
                    .as_ref()
                    .filter(|(stamp, _)| *stamp == epoch)
                    .map(|(_, tables)| tables.clone())
            },
            |contents, epoch, tables| contents.tables = Some((epoch, tables)),
            loader,
            &self.catalog_fills,
        )
    }

    /// Returns all index definitions, loading them from storage on a miss.
    pub fn indexes(
        &self,
        loader: impl FnMut() -> Result<Vec<IndexDefinition>>,
    ) -> Result<Vec<IndexDefinition>> {
        self.resolve(
            |contents, epoch| {
                contents
                    .indexes
                    .as_ref()
                    .filter(|(stamp, _)| *stamp == epoch)
                    .map(|(_, indexes)| indexes.clone())
            },
            |contents, epoch, indexes| contents.indexes = Some((epoch, indexes)),
            loader,
            &self.catalog_fills,
        )
    }

    /// Returns one table's statistics, loading them from storage on a miss.
    pub fn table_stats(
        &self,
        table: &str,
        loader: impl FnMut() -> Result<TableStats>,
    ) -> Result<TableStats> {
        let name = table.to_owned();
        let write_name = name.clone();
        self.resolve(
            move |contents, epoch| {
                contents
                    .stats
                    .get(&name)
                    .filter(|(stamp, _)| *stamp == epoch)
                    .map(|(_, stats)| stats.clone())
            },
            move |contents, epoch, stats| {
                contents.stats.insert(write_name, (epoch, stats));
            },
            loader,
            &self.stats_fills,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_invalidation_forces_a_reload() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let cache = MetadataCache::new();
        let loads = AtomicU64::new(0);
        let loader = || {
            loads.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::<TableMeta>::new())
        };
        assert!(cache.tables(&loader).expect("load").is_empty());
        assert!(cache.tables(&loader).expect("cached").is_empty());
        assert_eq!(loads.load(Ordering::Relaxed), 1);
        let before = cache.stats();
        cache.invalidate();
        assert!(cache.tables(&loader).expect("reload").is_empty());
        assert_eq!(loads.load(Ordering::Relaxed), 2);
        let after = cache.stats();
        assert_eq!(after.epoch, before.epoch + 1);
        assert!(after.hits >= 1);
    }
}
