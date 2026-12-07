//! SSTable compaction with MVCC version and tombstone garbage collection.

use std::path::Path;

use crate::compress::CompressionCodec;
use crate::error::{Result, StorageError};
use crate::sstable::{SsEntry, SsTableBuilder, SsTableMeta, SsTableReader};

/// Outcome of one compaction pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionResult {
    /// Identifiers of input tables (their files should now be deleted).
    pub input_ids: Vec<u64>,
    /// The newly written table.
    pub output: SsTableMeta,
    /// Number of obsolete MVCC versions removed.
    pub versions_dropped: usize,
    /// Number of tombstones safely garbage-collected.
    pub tombstones_dropped: usize,
}

/// Merges overlapping SSTables and reclaims obsolete MVCC versions.
pub struct Compactor {
    dir: std::path::PathBuf,
    block_size: usize,
    codec: CompressionCodec,
    next_id: u64,
}

impl Compactor {
    /// Creates a compactor writing into `dir`, starting from table id `next_id`.
    #[must_use]
    pub fn new(dir: impl AsRef<Path>, next_id: u64) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
            block_size: crate::sstable::DEFAULT_BLOCK_SIZE,
            codec: CompressionCodec::default(),
            next_id,
        }
    }

    /// Overrides the target data block size.
    #[must_use]
    pub const fn with_block_size(mut self, block_size: usize) -> Self {
        self.block_size = block_size;
        self
    }

    /// Overrides the codec used for compacted data blocks.
    #[must_use]
    pub const fn with_compression(mut self, codec: CompressionCodec) -> Self {
        self.codec = codec;
        self
    }

    /// Next table identifier that will be allocated.
    #[must_use]
    pub const fn next_id(&self) -> u64 {
        self.next_id
    }

    /// Compacts every supplied table into one output table.
    ///
    /// `low_water_mark` is the oldest active snapshot timestamp. Versions
    /// strictly older than it are dropped, except (when `keep_base_for_snapshot`
    /// is true) the newest such version, retained as a base for a reader pinned
    /// exactly at the mark. With no active snapshots the base can be dropped.
    /// A tombstone is dropped only when no older value remains to resurrect.
    ///
    /// # Errors
    ///
    /// Returns an error if any input table is corrupt or cannot be written.
    pub fn compact(
        &mut self,
        inputs: &[SsTableMeta],
        low_water_mark: u64,
        level: u32,
        keep_base_for_snapshot: bool,
    ) -> Result<Option<CompactionResult>> {
        if inputs.is_empty() {
            return Ok(None);
        }

        let mut entries = Vec::new();
        for input in inputs {
            let reader = SsTableReader::open(&input.path)?;
            entries.extend(reader.iter_entries()?);
        }
        entries.sort_by(|left, right| {
            left.key
                .cmp(&right.key)
                .then_with(|| right.commit_ts.cmp(&left.commit_ts))
                .then_with(|| right.lsn.cmp(&left.lsn))
        });
        entries.dedup_by(|left, right| left.key == right.key && left.commit_ts == right.commit_ts);

        let mut builder = SsTableBuilder::with_codec(self.block_size, self.codec);
        let mut versions_dropped = 0_usize;
        let mut tombstones_dropped = 0_usize;
        let mut cursor = 0_usize;
        while cursor < entries.len() {
            let key = entries[cursor].key.clone();
            let mut end = cursor + 1;
            while end < entries.len() && entries[end].key == key {
                end += 1;
            }
            let versions = &entries[cursor..end];
            let base = if keep_base_for_snapshot {
                versions
                    .iter()
                    .find(|entry| entry.commit_ts < low_water_mark)
            } else {
                None
            };
            // With no pinned snapshots only the newest version matters;
            // otherwise retain every version at/after the watermark plus the
            // newest older base version for a reader pinned at the mark.
            let mut kept: Vec<SsEntry> = if keep_base_for_snapshot {
                versions
                    .iter()
                    .filter(|entry| entry.commit_ts >= low_water_mark)
                    .cloned()
                    .collect()
            } else {
                versions.first().cloned().into_iter().collect()
            };
            if let Some(base) = base {
                if !kept.iter().any(|entry| entry.commit_ts == base.commit_ts) {
                    kept.push(base.clone());
                }
            }
            versions_dropped += versions.len().saturating_sub(kept.len());

            // A tombstone with no retained predecessor can be removed safely.
            if kept.first().is_some_and(SsEntry::is_tombstone) && base.is_none() {
                tombstones_dropped += kept.len();
                versions_dropped += kept.len();
                kept.clear();
            }

            for entry in kept {
                builder.add(
                    &entry.key,
                    entry.value.as_deref(),
                    entry.commit_ts,
                    entry.lsn,
                );
            }
            cursor = end;
        }

        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).ok_or(StorageError::Overflow)?;
        let output = builder.finish(&self.dir, id, level)?;
        Ok(Some(CompactionResult {
            input_ids: inputs.iter().map(|table| table.id).collect(),
            output,
            versions_dropped,
            tombstones_dropped,
        }))
    }
}

impl SsEntry {
    /// Returns `true` when this entry is a tombstone (storage-local helper).
    #[must_use]
    fn is_tombstone(&self) -> bool {
        self.value.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn table(dir: &Path, id: u64, entries: &[SsEntry]) -> Result<SsTableMeta> {
        let mut builder = SsTableBuilder::new(256);
        for entry in entries {
            builder.add(
                &entry.key,
                entry.value.as_deref(),
                entry.commit_ts,
                entry.lsn,
            );
        }
        builder.finish(dir, id, 0)
    }

    fn entry(key: &[u8], value: Option<&[u8]>, ts: u64, lsn: u64) -> SsEntry {
        SsEntry {
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
            commit_ts: ts,
            lsn,
        }
    }

    #[test]
    fn compacts_and_drops_old_versions_and_tombstones() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("takyonic-compact-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let first = table(
            &dir,
            1,
            &[
                entry(b"a", Some(b"v1"), 2, 1),
                entry(b"b", Some(b"old"), 3, 2),
            ],
        )?;
        let second = table(
            &dir,
            2,
            &[
                entry(b"a", Some(b"v2"), 8, 3),
                entry(b"b", None, 9, 4),
                entry(b"c", None, 10, 5),
            ],
        )?;
        let mut compactor = Compactor::new(&dir, 3);
        let result = compactor
            .compact(&[first.clone(), second.clone()], 5, 1, true)?
            .ok_or(StorageError::InvalidArgument {
                message: "no result".into(),
            })?;

        assert_eq!(result.input_ids, vec![1, 2]);
        assert!(result.versions_dropped >= 1);
        assert!(result.tombstones_dropped >= 1);

        let reader = SsTableReader::open(&result.output.path)?;
        let all = reader.iter_entries()?;
        assert!(all
            .iter()
            .any(|item| item.key == b"a" && item.commit_ts == 8));
        assert!(all
            .iter()
            .any(|item| item.key == b"b" && item.value.is_none()));
        assert!(!all.iter().any(|item| item.key == b"c"));
        assert_eq!(
            reader.get(b"a", 100)?.map(|item| item.value),
            Some(Some(b"v2".to_vec()))
        );

        for input in [&first, &second] {
            let _ = fs::remove_file(&input.path);
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn empty_compaction_is_a_no_op() {
        let dir =
            std::env::temp_dir().join(format!("takyonic-compact-empty-{}", std::process::id()));
        let mut compactor = Compactor::new(&dir, 1);
        assert!(compactor.compact(&[], 0, 0, false).ok().flatten().is_none());
        assert_eq!(compactor.next_id(), 1);
    }
}
