//! Bounded pure-`std` LRU cache for raw SSTable block bytes.
//!
//! Entries are keyed by `(sstable_id, block_offset)`, so a table replaced by
//! compaction can never collide with a cached block from its predecessor.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::error::{Result, StorageError};

/// Identity of one cached block.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlockKey {
    /// Numeric SSTable identifier.
    pub table_id: u64,
    /// Byte offset of the block inside the table.
    pub offset: u64,
}

/// Observability counters for the block cache.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockCacheStats {
    /// Cached blocks currently resident.
    pub entries: usize,
    /// Bytes currently resident.
    pub bytes: usize,
    /// Served from memory.
    pub hits: u64,
    /// Read from disk.
    pub misses: u64,
    /// Blocks evicted by the LRU bound.
    pub evictions: u64,
}

#[derive(Debug)]
struct CacheEntry {
    bytes: Arc<Vec<u8>>,
    last_used: u64,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<BlockKey, CacheEntry>,
    bytes: usize,
    clock: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Bounded LRU cache shared by every SSTable reader in one storage engine.
#[derive(Clone, Debug)]
pub struct BlockCache {
    state: Arc<Mutex<CacheState>>,
    max_bytes: usize,
    max_entries: usize,
}

impl BlockCache {
    /// Creates a cache bounded by both total bytes and entry count.
    #[must_use]
    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(CacheState::default())),
            max_bytes: max_bytes.max(1),
            max_entries: max_entries.max(1),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, CacheState>> {
        self.state
            .lock()
            .map_err(|_| StorageError::InvalidTransactionState {
                message: "block cache lock poisoned".to_owned(),
            })
    }

    /// Looks up a block, refreshing its LRU timestamp on a hit.
    pub fn get(&self, key: BlockKey) -> Result<Option<Arc<Vec<u8>>>> {
        let mut state = self.lock()?;
        let clock = state.clock.wrapping_add(1);
        state.clock = clock;
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.last_used = clock;
            let bytes = Arc::clone(&entry.bytes);
            state.hits += 1;
            return Ok(Some(bytes));
        }
        state.misses += 1;
        Ok(None)
    }

    /// Inserts a block, evicting the least recently used entries as needed.
    pub fn insert(&self, key: BlockKey, bytes: Vec<u8>) -> Result<Arc<Vec<u8>>> {
        let length = bytes.len();
        if length > self.max_bytes {
            return Ok(Arc::new(bytes));
        }
        let mut state = self.lock()?;
        let clock = state.clock.wrapping_add(1);
        state.clock = clock;
        if let Some(entry) = state.entries.get_mut(&key) {
            entry.last_used = clock;
            entry.bytes = Arc::new(bytes);
            return Ok(Arc::clone(&entry.bytes));
        }
        state.entries.insert(
            key,
            CacheEntry {
                bytes: Arc::new(bytes),
                last_used: clock,
            },
        );
        state.bytes += length;
        while state.entries.len() > self.max_entries || state.bytes > self.max_bytes {
            let oldest = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| *key);
            let Some(oldest) = oldest else { break };
            if let Some(entry) = state.entries.remove(&oldest) {
                state.bytes -= entry.bytes.len();
                state.evictions += 1;
            }
        }
        Ok(Arc::clone(&state.entries[&key].bytes))
    }

    /// Current cache counters.
    pub fn stats(&self) -> Result<BlockCacheStats> {
        let state = self.lock()?;
        Ok(BlockCacheStats {
            entries: state.entries.len(),
            bytes: state.bytes,
            hits: state.hits,
            misses: state.misses,
            evictions: state.evictions,
        })
    }

    /// Drops every cached block (used when local state is replaced).
    pub fn clear(&self) -> Result<()> {
        let mut state = self.lock()?;
        state.entries.clear();
        state.bytes = 0;
        Ok(())
    }
}

impl Default for BlockCache {
    fn default() -> Self {
        Self::new(16 * 1024 * 1024, 256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_evicts_the_least_recently_used_block() -> Result<()> {
        let cache = BlockCache::new(32, 2);
        let first = BlockKey {
            table_id: 1,
            offset: 0,
        };
        let second = BlockKey {
            table_id: 1,
            offset: 16,
        };
        let third = BlockKey {
            table_id: 2,
            offset: 0,
        };
        cache.insert(first, vec![1; 16])?;
        cache.insert(second, vec![2; 16])?;
        assert!(cache.get(first)?.is_some());
        cache.insert(third, vec![3; 16])?;
        assert!(cache.get(second)?.is_none(), "LRU victim should be second");
        assert!(cache.get(first)?.is_some());
        assert!(cache.get(third)?.is_some());
        let stats = cache.stats()?;
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.bytes, 32);
        assert!(stats.evictions >= 1);
        Ok(())
    }
}
