//! Ordered MVCC MemTable backed by a `BTreeMap` and a radix prefix index.
//!
//! # MVCC key encoding
//!
//! ```text
//! MVCC_KEY = [ user_key bytes ][ !(commit_ts) as 8 bytes big-endian ]
//! ```
//!
//! Inverting the timestamp makes newer versions sort *before* older ones for
//! the same user key, so point lookups only need the first version whose
//! `commit_ts <= read_ts`. The last eight bytes are unambiguous because a
//! timestamp is always exactly eight bytes.

use std::collections::Bound;
use std::collections::{BTreeMap, HashSet};

use crate::error::{Result, StorageError};
use crate::radix::RadixIndex;

/// Number of bytes used by the inverted timestamp suffix of an MVCC key.
pub const MVCC_TS_LEN: usize = 8;

/// Encodes a user key and commit timestamp into an ordered MVCC key.
#[must_use]
pub fn encode_mvcc_key(user_key: &[u8], commit_ts: u64) -> Vec<u8> {
    let timestamp = commit_ts.to_be_bytes();
    let mut out = Vec::with_capacity(user_key.len() + MVCC_TS_LEN);
    out.extend_from_slice(user_key);
    for byte in timestamp {
        out.push(!byte);
    }
    out
}

fn decode_timestamp(suffix: &[u8]) -> u64 {
    let mut raw = [0_u8; MVCC_TS_LEN];
    for (slot, byte) in raw.iter_mut().zip(suffix) {
        *slot = !*byte;
    }
    u64::from_be_bytes(raw)
}

/// Splits an MVCC key into its user key and commit timestamp.
pub fn decode_mvcc_key(encoded: &[u8]) -> Result<(&[u8], u64)> {
    if encoded.len() < MVCC_TS_LEN {
        return Err(StorageError::InvalidArgument {
            message: "MVCC key shorter than timestamp suffix".to_owned(),
        });
    }
    let split = encoded.len() - MVCC_TS_LEN;
    Ok((&encoded[..split], decode_timestamp(&encoded[split..])))
}

/// An owned MVCC value stored in a MemTable or SSTable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MvccValue {
    /// Commit timestamp of this version.
    pub commit_ts: u64,
    /// WAL log sequence number that produced it.
    pub lsn: u64,
    /// Value bytes, or `None` for a tombstone.
    pub value: Option<Vec<u8>>,
}

impl MvccValue {
    /// Returns `true` when this version is a tombstone.
    #[must_use]
    pub const fn is_tombstone(&self) -> bool {
        self.value.is_none()
    }
}

/// Borrowed MVCC entry produced by a MemTable read.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MvccEntryRef<'a> {
    /// User key bytes.
    pub key: &'a [u8],
    /// Commit timestamp of the visible version.
    pub commit_ts: u64,
    /// Originating WAL sequence number.
    pub lsn: u64,
    /// Value bytes, or `None` for a tombstone.
    pub value: Option<&'a [u8]>,
}

/// Active (or frozen) in-memory write buffer.
#[derive(Debug)]
pub struct MemTable {
    entries: BTreeMap<Vec<u8>, MvccValue>,
    radix: RadixIndex,
    bytes_used: usize,
}

impl MemTable {
    /// Creates an empty MemTable.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            radix: RadixIndex::new(),
            bytes_used: 0,
        }
    }

    /// Number of stored versions (including superseded ones and tombstones).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no versions are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Approximate number of bytes occupied by keys, values, and metadata.
    #[must_use]
    pub const fn bytes_used(&self) -> usize {
        self.bytes_used
    }

    fn insert(&mut self, key: &[u8], value: Option<Vec<u8>>, commit_ts: u64, lsn: u64) {
        let encoded = encode_mvcc_key(key, commit_ts);
        let value_bytes = value.as_ref().map_or(0, Vec::len);
        let added = encoded.len().saturating_add(value_bytes).saturating_add(32);
        if let Some(old) = self.entries.insert(
            encoded,
            MvccValue {
                commit_ts,
                lsn,
                value,
            },
        ) {
            let old_bytes = old
                .value
                .as_ref()
                .map_or(0, Vec::len)
                .saturating_add(32);
            self.bytes_used = self.bytes_used.saturating_sub(old_bytes);
        } else {
            self.radix.insert(key);
        }
        self.bytes_used = self.bytes_used.saturating_add(added);
    }

    /// Stores a committed value version.
    pub fn put(&mut self, key: &[u8], value: &[u8], commit_ts: u64, lsn: u64) {
        self.insert(key, Some(value.to_vec()), commit_ts, lsn);
    }

    /// Stores a committed tombstone version.
    pub fn delete(&mut self, key: &[u8], commit_ts: u64, lsn: u64) {
        self.insert(key, None, commit_ts, lsn);
    }

    /// Returns the newest version visible at `read_ts`, including tombstones.
    #[must_use]
    pub fn get(&self, key: &[u8], read_ts: u64) -> Option<MvccEntryRef<'_>> {
        // Every version of this exact user key lies between its smallest and
        // largest possible MVCC encodings.
        let range = (
            Bound::Included(encode_mvcc_key(key, u64::MAX)),
            Bound::Included(encode_mvcc_key(key, 0)),
        );
        for (encoded, value) in self.entries.range::<Vec<u8>, _>(range) {
            let split = encoded.len() - MVCC_TS_LEN;
            // Encoded keys with a longer user key can fall inside the byte
            // range, so verify the decoded user key explicitly.
            if &encoded[..split] != key {
                continue;
            }
            if value.commit_ts > read_ts {
                continue;
            }
            return Some(MvccEntryRef {
                key: &encoded[..split],
                commit_ts: value.commit_ts,
                lsn: value.lsn,
                value: value.value.as_deref(),
            });
        }
        None
    }

    /// Returns up to `limit` distinct visible keys starting with `prefix`.
    #[must_use]
    pub fn prefix_scan(&self, prefix: &[u8], read_ts: u64, limit: usize) -> Vec<MvccEntryRef<'_>> {
        if limit == 0 {
            return Vec::new();
        }
        let mut keys = self.radix.prefix_keys(prefix);
        keys.sort_unstable();
        keys.dedup();
        let mut out = Vec::with_capacity(keys.len().min(limit));
        for key in keys {
            if !key.starts_with(prefix) {
                if key.as_slice() > prefix {
                    break;
                }
                continue;
            }
            if let Some(entry) = self.get(&key, read_ts) {
                out.push(entry);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    /// Returns up to `limit` distinct visible keys in `[start, end)`.
    #[must_use]
    pub fn range_scan(
        &self,
        start: &[u8],
        end: &[u8],
        read_ts: u64,
        limit: usize,
    ) -> Vec<MvccEntryRef<'_>> {
        if limit == 0 {
            return Vec::new();
        }
        let upper = if end.is_empty() {
            Bound::Unbounded
        } else {
            // Excluding the smallest encoding of `end` excludes every version
            // whose user key is `end` or larger.
            Bound::Excluded(encode_mvcc_key(end, u64::MAX))
        };
        let range = (Bound::Included(encode_mvcc_key(start, u64::MAX)), upper);
        let mut out = Vec::new();
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        for (encoded, value) in self.entries.range::<Vec<u8>, _>(range) {
            if value.commit_ts > read_ts {
                continue;
            }
            let split = encoded.len() - MVCC_TS_LEN;
            let key = &encoded[..split];
            if !end.is_empty() && key >= end {
                break; // BTreeMap is ordered: every following key is out of range.
            }
            if !start.is_empty() && key < start {
                continue;
            }
            if !seen.insert(key.to_vec()) {
                continue;
            }
            out.push(MvccEntryRef {
                key,
                commit_ts: value.commit_ts,
                lsn: value.lsn,
                value: value.value.as_deref(),
            });
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// Iterates over every stored version in on-disk order (for flush).
    pub fn iter_versions(&self) -> impl Iterator<Item = MvccEntryRef<'_>> {
        self.entries.iter().map(|(encoded, value)| {
            let split = encoded.len() - MVCC_TS_LEN;
            MvccEntryRef {
                key: &encoded[..split],
                commit_ts: value.commit_ts,
                lsn: value.lsn,
                value: value.value.as_deref(),
            }
        })
    }
}

impl Default for MemTable {
    fn default() -> Self {
        Self::new()
    }
}

/// A frozen MemTable awaiting flush; retained as a distinct name in the API.
pub type ImmutableMemTable = MemTable;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mvcc_key_encoding_is_newest_first_and_reversible() -> Result<()> {
        let older = encode_mvcc_key(b"user:1", 5);
        let newer = encode_mvcc_key(b"user:1", 10);
        assert!(newer < older);
        assert_eq!(decode_mvcc_key(&older)?, (&b"user:1"[..], 5));
        assert_eq!(decode_mvcc_key(&newer)?, (&b"user:1"[..], 10));
        assert!(decode_mvcc_key(&[0_u8; 4]).is_err());
        Ok(())
    }

    #[test]
    fn point_lookup_uses_snapshot_timestamp() {
        let mut table = MemTable::new();
        table.put(b"k", b"v1", 5, 1);
        table.put(b"k", b"v2", 10, 2);
        assert_eq!(table.get(b"k", 4), None);
        assert_eq!(
            table.get(b"k", 7).map(|entry| entry.value),
            Some(Some(&b"v1"[..]))
        );
        assert_eq!(
            table.get(b"k", 10).map(|entry| entry.value),
            Some(Some(&b"v2"[..]))
        );
        assert_eq!(table.get(b"k", 100).map(|entry| entry.commit_ts), Some(10));
        assert!(table.get(b"missing", 100).is_none());
        assert_eq!(table.len(), 2);
        assert!(table.bytes_used() > 0);
    }

    #[test]
    fn exact_lookup_does_not_match_longer_prefix_keys() {
        let mut table = MemTable::new();
        table.put(b"key:1", b"short", 1, 1);
        table.put(b"key:13", b"long", 2, 2);
        assert_eq!(
            table.get(b"key:1", 100).map(|entry| entry.value),
            Some(Some(&b"short"[..]))
        );
        assert_eq!(
            table.get(b"key:13", 100).map(|entry| entry.value),
            Some(Some(&b"long"[..]))
        );
        assert!(table.get(b"key:2", 100).is_none());
    }

    #[test]
    fn tombstones_hide_older_versions() {
        let mut table = MemTable::new();
        table.put(b"k", b"old", 5, 1);
        table.delete(b"k", 9, 2);
        assert_eq!(
            table.get(b"k", 7).map(|entry| entry.value),
            Some(Some(&b"old"[..]))
        );
        assert_eq!(table.get(b"k", 10).map(|entry| entry.value), Some(None));
        assert!(table.iter_versions().any(|entry| entry.value.is_none()));
    }

    #[test]
    fn prefix_and_range_scans_are_bounded_and_distinct() {
        let mut table = MemTable::new();
        table.put(b"user:1", b"a", 1, 1);
        table.put(b"user:2", b"b", 2, 2);
        table.put(b"order:1", b"c", 3, 3);
        table.put(b"user:1", b"new", 4, 4);

        let prefix = table.prefix_scan(b"user:", 100, 10);
        assert_eq!(prefix.len(), 2);
        assert_eq!(prefix[0].key, b"user:1");
        assert_eq!(prefix[0].value, Some(&b"new"[..]));
        assert!(table.prefix_scan(b"user:", 100, 1).len() == 1);
        assert!(table.prefix_scan(b"none", 100, 10).is_empty());

        let range = table.range_scan(b"order:", b"user:", 100, 10);
        assert_eq!(range.len(), 1);
        assert_eq!(range[0].key, b"order:1");
        assert!(table.range_scan(b"a", b"z", 100, 2).len() == 2);
        assert!(table.range_scan(b"a", b"z", 100, 0).is_empty());
    }
}
