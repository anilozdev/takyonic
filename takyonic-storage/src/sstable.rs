//! Immutable, zone-map enabled SSTables with block index and Bloom filter.
//!
//! # File layout (v1)
//!
//! ```text
//! Header (32 bytes):
//!   0..8   MAGIC = b"TKSSTABL"
//!   8      VERSION = 1
//!   9..16  RESERVED (zero)
//!   16..24 INDEX_OFFSET (u64 LE)
//!   24..32 BLOOM_OFFSET (u64 LE)
//!
//! Compressed data block frame at `BlockMeta.offset`:
//!   0..1   CODEC: 0 = raw, 1 = LZ4-style fast
//!   1..5   UNCOMPRESSED_LEN (u32 LE)
//!   5..N   PAYLOAD (raw TKBL block or LZ4 token stream)
//!   N..N+4 CRC32 (u32 LE over every preceding frame byte)
//!
//! The decompressed payload is the original uncompressed block:
//!   0..4   BLOCK_MAGIC = b"TKBL"
//!   4..8   ENTRY_COUNT (u32 LE)
//!   8..12  PAYLOAD_LEN (u32 LE)
//!   12..16 RESERVED (zero)
//!   16..   entries: [key_len u32][value_len u32 or 0xFFFFFFFF][ts u64][lsn u64][key][value]
//!
//! Index at INDEX_OFFSET:
//!   [block_count u32]
//!   repeated (48 bytes + keys):
//!     [offset u64][length u64][min_ts u64][max_ts u64]
//!     [entry_count u32][min_key_len u32][max_key_len u32][min_key][max_key]
//!   [raw_bytes_written u64][compressed_bytes_written u64]
//!   [blocks_compressed u64][blocks_stored_raw u64]
//!   [CRC32 u32 LE over all preceding index bytes]
//!
//! Bloom at BLOOM_OFFSET: BloomFilter::to_bytes()
//! Footer (16 bytes at EOF): [file_len u64 LE][b"TKSSEOF!"]
//! ```
//!
//! Zone maps in the index let range scans skip whole blocks; the Bloom filter
//! lets point lookups skip the table entirely for absent keys.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::block_cache::{BlockCache, BlockKey};
use crate::bloom::BloomFilter;
use crate::compress::{
    decode_block_frame, encode_block_frame, CompressionCodec, BLOCK_FRAME_OVERHEAD,
};
use crate::crc32::crc32;
use crate::error::{Result, StorageError};

/// SSTable file magic bytes (`"TKSSTABL"`).
pub const SSTABLE_MAGIC: [u8; 8] = *b"TKSSTABL";
/// SSTable format version implemented here.
pub const SSTABLE_VERSION: u8 = 1;
/// Size of the SSTable file header.
pub const SSTABLE_HEADER_SIZE: usize = 32;
/// Data block magic bytes (`"TKBL"`).
pub const BLOCK_MAGIC: [u8; 4] = *b"TKBL";
/// Size of a data block header.
pub const BLOCK_HEADER_SIZE: usize = 16;
/// Default data block size (4 KiB).
pub const DEFAULT_BLOCK_SIZE: usize = 4096;
/// Alternative supported data block size (8 KiB).
pub const LARGE_BLOCK_SIZE: usize = 8192;
/// Sentinel value length denoting a tombstone.
pub const TOMBSTONE_VALUE_LEN: u32 = u32::MAX;
/// SSTable footer magic bytes (`"TKSSEOF!"`).
pub const SSTABLE_FOOTER_MAGIC: [u8; 8] = *b"TKSSEOF!";
/// Size of the SSTable footer.
pub const SSTABLE_FOOTER_SIZE: usize = 16;
const ENTRY_HEADER_SIZE: usize = 24;
const INDEX_ENTRY_FIXED_SIZE: usize = 44;

/// Min/max metadata for one data block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZoneMap {
    /// Smallest user key in the block.
    pub min_key: Vec<u8>,
    /// Largest user key in the block.
    pub max_key: Vec<u8>,
    /// Oldest commit timestamp in the block.
    pub min_ts: u64,
    /// Newest commit timestamp in the block.
    pub max_ts: u64,
}

impl ZoneMap {
    /// Creates a zone map.
    #[must_use]
    pub fn new(min_key: Vec<u8>, max_key: Vec<u8>, min_ts: u64, max_ts: u64) -> Self {
        Self {
            min_key,
            max_key,
            min_ts,
            max_ts,
        }
    }

    /// Returns `false` when the block cannot contain keys in `[start, end)`.
    #[must_use]
    pub fn overlaps_range(&self, start: &[u8], end: &[u8]) -> bool {
        if !start.is_empty() && self.max_key.as_slice() < start {
            return false;
        }
        if !end.is_empty() && self.min_key.as_slice() >= end {
            return false;
        }
        true
    }

    /// Returns `false` when the block cannot contain keys with `prefix`.
    #[must_use]
    pub fn overlaps_prefix(&self, prefix: &[u8]) -> bool {
        if self.max_key.as_slice() < prefix {
            return false;
        }
        let mut upper = prefix.to_vec();
        for byte in upper.iter_mut().rev() {
            if *byte != 0xFF {
                *byte += 1;
                return self.min_key.as_slice() < upper.as_slice();
            }
        }
        upper.push(0);
        self.min_key.as_slice() < upper.as_slice()
    }

    /// Returns `false` when no version in the block is visible at `read_ts`.
    #[must_use]
    pub const fn visible_at(&self, read_ts: u64) -> bool {
        self.min_ts <= read_ts
    }

    /// Returns `false` when the block cannot contain `key`.
    #[must_use]
    pub fn contains_key(&self, key: &[u8]) -> bool {
        self.min_key.as_slice() <= key && key <= self.max_key.as_slice()
    }
}

/// Resident, immutable block index for one SSTable.
pub type BlockIndex = Arc<[BlockMeta]>;

/// Index metadata for one data block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockMeta {
    /// File offset of the block.
    pub offset: u64,
    /// Length of the block in bytes.
    pub length: u64,
    /// Zone map used for pruning.
    pub zone: ZoneMap,
    /// Number of encoded entries in the block.
    pub entry_count: u32,
}

/// Owned MVCC entry read from an SSTable block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SsEntry {
    /// User key.
    pub key: Vec<u8>,
    /// Value bytes, or `None` for a tombstone.
    pub value: Option<Vec<u8>>,
    /// Commit timestamp.
    pub commit_ts: u64,
    /// Originating WAL sequence number.
    pub lsn: u64,
}

/// A value slice borrowed from a block-cache `Arc`, valid without copying the
/// row bytes into a new `Vec`.
#[derive(Clone, Debug)]
pub struct ValueSlice {
    bytes: Arc<Vec<u8>>,
    start: usize,
    end: usize,
}

impl ValueSlice {
    /// Returns the borrowed value bytes.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[self.start..self.end]
    }
}

/// Compression telemetry accumulated while writing one SSTable.
///
/// The counters are stored in the CRC-protected block index, so they survive
/// reopening and multi-level compaction.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SsTableStats {
    /// Length of all raw (uncompressed) data blocks before framing.
    pub raw_bytes_written: u64,
    /// Length of all framed on-disk data blocks.
    pub compressed_bytes_written: u64,
    /// Data blocks stored with [`CompressionCodec::Lz4Fast`].
    pub blocks_compressed: u64,
    /// Data blocks stored verbatim after the incompressibility fallback.
    pub blocks_stored_raw: u64,
}

impl SsTableStats {
    /// Records one written block.
    pub fn record(&mut self, raw_len: usize, framed_len: usize, codec: CompressionCodec) {
        // Compare like-for-like: the raw figure includes the same framing
        // overhead the compressed block pays, so the raw codec is exactly 1.0.
        self.raw_bytes_written = self
            .raw_bytes_written
            .saturating_add((raw_len + BLOCK_FRAME_OVERHEAD) as u64);
        self.compressed_bytes_written = self
            .compressed_bytes_written
            .saturating_add(framed_len as u64);
        match codec {
            CompressionCodec::None => self.blocks_stored_raw += 1,
            CompressionCodec::Lz4Fast => self.blocks_compressed += 1,
        }
    }

    /// Total number of data blocks written.
    #[must_use]
    pub const fn blocks_total(&self) -> u64 {
        self.blocks_compressed + self.blocks_stored_raw
    }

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

/// Description of a persisted SSTable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SsTableMeta {
    /// Unique table identifier.
    pub id: u64,
    /// Level in the LSM tree (0 = freshly flushed).
    pub level: u32,
    /// Path of the table file.
    pub path: PathBuf,
    /// Smallest user key.
    pub min_key: Vec<u8>,
    /// Largest user key.
    pub max_key: Vec<u8>,
    /// Oldest commit timestamp.
    pub min_ts: u64,
    /// Newest commit timestamp.
    pub max_ts: u64,
    /// Total number of stored versions.
    pub entry_count: u64,
    /// Total file size in bytes.
    pub file_size: u64,
    /// Data-block compression telemetry for this table.
    pub compression: SsTableStats,
}

/// Counters used to prove that pruning and Bloom checks actually happen.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Point lookups performed.
    pub bloom_lookups: u64,
    /// Point lookups rejected by the Bloom filter without reading a block.
    pub bloom_negative_lookups: u64,
    /// Number of blocks in the table.
    pub blocks_total: u64,
    /// Blocks actually read from disk.
    pub blocks_read: u64,
    /// Blocks served from the in-memory LRU cache.
    pub blocks_cached: u64,
    /// Blocks skipped by zone-map pruning.
    pub blocks_pruned_by_zone: u64,
}

#[derive(Debug)]
struct BuiltBlock {
    bytes: Vec<u8>,
    offset: u64,
    length: u64,
    zone: ZoneMap,
    entry_count: u32,
}

/// Reads exactly `bytes` at `offset` without moving a shared file cursor.
///
/// Duplicated OS handles share their file position on Windows, so cloning a
/// handle and seeking would race when several MVCC readers scan one table.
/// Positioned reads keep concurrent scans independent.
fn read_exact_at(file: &File, mut bytes: &mut [u8], mut offset: u64) -> Result<()> {
    while !bytes.is_empty() {
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, bytes, offset)?;
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, bytes, offset)?;
        #[cfg(not(any(windows, unix)))]
        let read = {
            use std::io::{Read, Seek, SeekFrom};
            let mut clone = file.try_clone()?;
            clone.seek(SeekFrom::Start(offset))?;
            clone.read(bytes)?
        };
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            )
            .into());
        }
        offset += read as u64;
        bytes = &mut bytes[read..];
    }
    Ok(())
}

/// Exclusive upper bound for all keys starting with `prefix`, if one exists.
fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut out = prefix.to_vec();
    while let Some(last) = out.last_mut() {
        if *last < 0xFF {
            *last += 1;
            return Some(out);
        }
        out.pop();
    }
    None
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
        bytes[at + 4],
        bytes[at + 5],
        bytes[at + 6],
        bytes[at + 7],
    ])
}

fn encode_entry(entry: &SsEntry, out: &mut Vec<u8>) -> Result<()> {
    let key_len = u32::try_from(entry.key.len()).map_err(|_| StorageError::InvalidArgument {
        message: "SSTable key too long".to_owned(),
    })?;
    let value_len = match &entry.value {
        Some(value) => u32::try_from(value.len()).map_err(|_| StorageError::InvalidArgument {
            message: "SSTable value too long".to_owned(),
        })?,
        None => TOMBSTONE_VALUE_LEN,
    };
    out.extend_from_slice(&key_len.to_le_bytes());
    out.extend_from_slice(&value_len.to_le_bytes());
    out.extend_from_slice(&entry.commit_ts.to_le_bytes());
    out.extend_from_slice(&entry.lsn.to_le_bytes());
    out.extend_from_slice(&entry.key);
    if let Some(value) = &entry.value {
        out.extend_from_slice(value);
    }
    Ok(())
}

/// `(commit_ts, optional value byte range)` for a block match.
type BlockMatch = (u64, Option<(usize, usize)>);

/// Finds the newest visible version of `key` inside one block, returning the
/// value byte range without copying it out of the block.
fn find_in_block(
    bytes: &[u8],
    key: &[u8],
    read_ts: u64,
    index: usize,
) -> Result<Option<BlockMatch>> {
    if bytes.len() < BLOCK_HEADER_SIZE || bytes[0..4] != BLOCK_MAGIC {
        return Err(StorageError::CorruptBlock {
            index,
            reason: "bad block header".to_owned(),
        });
    }
    let count = read_u32(bytes, 4) as usize;
    let payload_end = BLOCK_HEADER_SIZE
        .checked_add(read_u32(bytes, 8) as usize)
        .ok_or(StorageError::CorruptBlock {
            index,
            reason: "payload length overflow".to_owned(),
        })?;
    if payload_end > bytes.len() {
        return Err(StorageError::CorruptBlock {
            index,
            reason: "payload exceeds block".to_owned(),
        });
    }
    let mut cursor = BLOCK_HEADER_SIZE;
    let mut best: Option<BlockMatch> = None;
    for _ in 0..count {
        let header_end =
            cursor
                .checked_add(ENTRY_HEADER_SIZE)
                .ok_or(StorageError::CorruptBlock {
                    index,
                    reason: "entry header overflow".to_owned(),
                })?;
        if header_end > payload_end {
            return Err(StorageError::CorruptBlock {
                index,
                reason: "entry header exceeds payload".to_owned(),
            });
        }
        let key_len = read_u32(bytes, cursor) as usize;
        let value_len = read_u32(bytes, cursor + 4);
        let commit_ts = read_u64(bytes, cursor + 8);
        cursor = header_end;
        let key_start = cursor;
        let key_end = cursor
            .checked_add(key_len)
            .ok_or(StorageError::CorruptBlock {
                index,
                reason: "key length overflow".to_owned(),
            })?;
        if key_end > payload_end {
            return Err(StorageError::CorruptBlock {
                index,
                reason: "key exceeds payload".to_owned(),
            });
        }
        let matches = &bytes[key_start..key_end] == key;
        let value = if value_len == TOMBSTONE_VALUE_LEN {
            None
        } else {
            let value_end =
                key_end
                    .checked_add(value_len as usize)
                    .ok_or(StorageError::CorruptBlock {
                        index,
                        reason: "value length overflow".to_owned(),
                    })?;
            if value_end > payload_end {
                return Err(StorageError::CorruptBlock {
                    index,
                    reason: "value exceeds payload".to_owned(),
                });
            }
            Some((key_end, value_end))
        };
        cursor = value.map_or(key_end, |(_, end)| end);
        if commit_ts > read_ts || !matches {
            continue;
        }
        if best.as_ref().map_or(true, |(ts, _)| commit_ts > *ts) {
            best = Some((commit_ts, value));
        }
    }
    Ok(best)
}

fn decode_entries(bytes: &[u8], index: usize) -> Result<Vec<SsEntry>> {
    if bytes.len() < BLOCK_HEADER_SIZE {
        return Err(StorageError::CorruptBlock {
            index,
            reason: "block header too short".to_owned(),
        });
    }
    if bytes[0..4] != BLOCK_MAGIC {
        return Err(StorageError::CorruptBlock {
            index,
            reason: "bad block magic".to_owned(),
        });
    }
    if bytes[12..16].iter().any(|byte| *byte != 0) {
        return Err(StorageError::CorruptBlock {
            index,
            reason: "non-zero reserved bytes".to_owned(),
        });
    }
    let count = read_u32(bytes, 4) as usize;
    let payload_len = read_u32(bytes, 8) as usize;
    let payload_end =
        BLOCK_HEADER_SIZE
            .checked_add(payload_len)
            .ok_or(StorageError::CorruptBlock {
                index,
                reason: "payload length overflow".to_owned(),
            })?;
    if payload_end > bytes.len() {
        return Err(StorageError::CorruptBlock {
            index,
            reason: "payload exceeds block".to_owned(),
        });
    }
    let mut entries = Vec::with_capacity(count);
    let mut cursor = BLOCK_HEADER_SIZE;
    for _ in 0..count {
        let header_end =
            cursor
                .checked_add(ENTRY_HEADER_SIZE)
                .ok_or(StorageError::CorruptBlock {
                    index,
                    reason: "entry header overflow".to_owned(),
                })?;
        if header_end > payload_end {
            return Err(StorageError::CorruptBlock {
                index,
                reason: "entry header exceeds payload".to_owned(),
            });
        }
        let key_len = read_u32(bytes, cursor) as usize;
        let value_len = read_u32(bytes, cursor + 4);
        let commit_ts = read_u64(bytes, cursor + 8);
        let lsn = read_u64(bytes, cursor + 16);
        cursor = header_end;
        let key_end = cursor
            .checked_add(key_len)
            .ok_or(StorageError::CorruptBlock {
                index,
                reason: "key length overflow".to_owned(),
            })?;
        if key_end > payload_end {
            return Err(StorageError::CorruptBlock {
                index,
                reason: "key exceeds payload".to_owned(),
            });
        }
        let key = bytes[cursor..key_end].to_vec();
        cursor = key_end;
        let value = if value_len == TOMBSTONE_VALUE_LEN {
            None
        } else {
            let value_len = value_len as usize;
            let value_end = cursor
                .checked_add(value_len)
                .ok_or(StorageError::CorruptBlock {
                    index,
                    reason: "value length overflow".to_owned(),
                })?;
            if value_end > payload_end {
                return Err(StorageError::CorruptBlock {
                    index,
                    reason: "value exceeds payload".to_owned(),
                });
            }
            let value = bytes[cursor..value_end].to_vec();
            cursor = value_end;
            Some(value)
        };
        entries.push(SsEntry {
            key,
            value,
            commit_ts,
            lsn,
        });
    }
    if cursor != payload_end {
        return Err(StorageError::CorruptBlock {
            index,
            reason: "payload length mismatch".to_owned(),
        });
    }
    Ok(entries)
}

const INDEX_STATS_SIZE: usize = 32;

fn encode_index(blocks: &[BuiltBlock], stats: SsTableStats) -> Result<Vec<u8>> {
    let count = u32::try_from(blocks.len()).map_err(|_| StorageError::InvalidArgument {
        message: "too many SSTable blocks".to_owned(),
    })?;
    let mut out = Vec::new();
    out.extend_from_slice(&count.to_le_bytes());
    for block in blocks {
        out.extend_from_slice(&block.offset.to_le_bytes());
        out.extend_from_slice(&block.length.to_le_bytes());
        out.extend_from_slice(&block.zone.min_ts.to_le_bytes());
        out.extend_from_slice(&block.zone.max_ts.to_le_bytes());
        out.extend_from_slice(&block.entry_count.to_le_bytes());
        let min_len =
            u32::try_from(block.zone.min_key.len()).map_err(|_| StorageError::Overflow)?;
        let max_len =
            u32::try_from(block.zone.max_key.len()).map_err(|_| StorageError::Overflow)?;
        out.extend_from_slice(&min_len.to_le_bytes());
        out.extend_from_slice(&max_len.to_le_bytes());
        out.extend_from_slice(&block.zone.min_key);
        out.extend_from_slice(&block.zone.max_key);
    }
    out.extend_from_slice(&stats.raw_bytes_written.to_le_bytes());
    out.extend_from_slice(&stats.compressed_bytes_written.to_le_bytes());
    out.extend_from_slice(&stats.blocks_compressed.to_le_bytes());
    out.extend_from_slice(&stats.blocks_stored_raw.to_le_bytes());
    let checksum = crc32(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

fn decode_index(bytes: &[u8]) -> Result<(Vec<BlockMeta>, SsTableStats)> {
    if bytes.len() < 8 + INDEX_STATS_SIZE {
        return Err(StorageError::CorruptSsTable {
            path: "index".to_owned(),
            reason: "index too short".to_owned(),
        });
    }
    let checksum_at = bytes.len() - 4;
    let stats_at =
        checksum_at
            .checked_sub(INDEX_STATS_SIZE)
            .ok_or(StorageError::CorruptSsTable {
                path: "index".to_owned(),
                reason: "index stats truncated".to_owned(),
            })?;
    if crc32(&bytes[..checksum_at]) != read_u32(bytes, checksum_at) {
        return Err(StorageError::CorruptSsTable {
            path: "index".to_owned(),
            reason: "index checksum mismatch".to_owned(),
        });
    }
    let stats = SsTableStats {
        raw_bytes_written: read_u64(bytes, stats_at),
        compressed_bytes_written: read_u64(bytes, stats_at + 8),
        blocks_compressed: read_u64(bytes, stats_at + 16),
        blocks_stored_raw: read_u64(bytes, stats_at + 24),
    };
    let count = read_u32(bytes, 0) as usize;
    let mut cursor = 4_usize;
    // Each entry occupies at least the 44-byte fixed part; reject a mutated
    // count before reserving capacity to avoid an unbounded allocation.
    let max_blocks = stats_at
        .checked_sub(cursor)
        .map_or(0, |remaining| remaining / INDEX_ENTRY_FIXED_SIZE);
    if count > max_blocks {
        return Err(StorageError::CorruptSsTable {
            path: "index".to_owned(),
            reason: "block count exceeds remaining index bytes".to_owned(),
        });
    }
    let mut blocks = Vec::with_capacity(count);
    for _ in 0..count {
        let end =
            cursor
                .checked_add(INDEX_ENTRY_FIXED_SIZE)
                .ok_or(StorageError::CorruptSsTable {
                    path: "index".to_owned(),
                    reason: "entry overflow".to_owned(),
                })?;
        if end > stats_at {
            return Err(StorageError::CorruptSsTable {
                path: "index".to_owned(),
                reason: "truncated index entry".to_owned(),
            });
        }
        let offset = read_u64(bytes, cursor);
        let length = read_u64(bytes, cursor + 8);
        let min_ts = read_u64(bytes, cursor + 16);
        let max_ts = read_u64(bytes, cursor + 24);
        let entry_count = read_u32(bytes, cursor + 32);
        let min_len = read_u32(bytes, cursor + 36) as usize;
        let max_len = read_u32(bytes, cursor + 40) as usize;
        cursor = end;
        let min_end = cursor
            .checked_add(min_len)
            .and_then(|value| value.checked_add(max_len))
            .ok_or(StorageError::CorruptSsTable {
                path: "index".to_owned(),
                reason: "key length overflow".to_owned(),
            })?;
        if min_end > stats_at {
            return Err(StorageError::CorruptSsTable {
                path: "index".to_owned(),
                reason: "truncated zone keys".to_owned(),
            });
        }
        let min_key = bytes[cursor..cursor + min_len].to_vec();
        let max_key = bytes[cursor + min_len..min_end].to_vec();
        cursor = min_end;
        blocks.push(BlockMeta {
            offset,
            length,
            zone: ZoneMap::new(min_key, max_key, min_ts, max_ts),
            entry_count,
        });
    }
    if cursor != stats_at {
        return Err(StorageError::CorruptSsTable {
            path: "index".to_owned(),
            reason: "index length mismatch".to_owned(),
        });
    }
    Ok((blocks, stats))
}

fn meta_from_blocks(
    id: u64,
    level: u32,
    path: &Path,
    blocks: &[BlockMeta],
    file_size: u64,
    stats: SsTableStats,
) -> SsTableMeta {
    let first = blocks
        .first()
        .map(|block| block.zone.min_key.clone())
        .unwrap_or_default();
    let last = blocks
        .last()
        .map(|block| block.zone.max_key.clone())
        .unwrap_or_default();
    let min_ts = blocks
        .iter()
        .map(|block| block.zone.min_ts)
        .min()
        .unwrap_or(0);
    let max_ts = blocks
        .iter()
        .map(|block| block.zone.max_ts)
        .max()
        .unwrap_or(0);
    let entry_count = blocks
        .iter()
        .map(|block| u64::from(block.entry_count))
        .sum();
    SsTableMeta {
        id,
        level,
        path: path.to_path_buf(),
        min_key: first,
        max_key: last,
        min_ts,
        max_ts,
        entry_count,
        file_size,
        compression: stats,
    }
}

/// Incremental builder for immutable SSTable files.
pub struct SsTableBuilder {
    block_size: usize,
    codec: CompressionCodec,
    stats: SsTableStats,
    pending: Vec<SsEntry>,
    blocks: Vec<BuiltBlock>,
    keys: Vec<Vec<u8>>,
}

impl SsTableBuilder {
    /// Creates a builder with the given target block size and the default
    /// [`CompressionCodec::Lz4Fast`] codec.
    #[must_use]
    pub fn new(block_size: usize) -> Self {
        Self::with_codec(block_size, CompressionCodec::default())
    }

    /// Creates a builder with an explicit target block size and codec.
    #[must_use]
    pub fn with_codec(block_size: usize, codec: CompressionCodec) -> Self {
        Self {
            block_size: block_size.max(512),
            codec,
            stats: SsTableStats::default(),
            pending: Vec::new(),
            blocks: Vec::new(),
            keys: Vec::new(),
        }
    }

    /// Overrides the codec used for subsequently written data blocks.
    #[must_use]
    pub const fn with_compression(mut self, codec: CompressionCodec) -> Self {
        self.codec = codec;
        self
    }

    /// Compression telemetry accumulated so far.
    #[must_use]
    pub const fn compression_stats(&self) -> SsTableStats {
        self.stats
    }

    /// Returns `true` when no entries have been added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.blocks.is_empty()
    }

    /// Adds one MVCC version. Caller need not pre-sort entries.
    pub fn add(&mut self, key: &[u8], value: Option<&[u8]>, commit_ts: u64, lsn: u64) {
        self.pending.push(SsEntry {
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
            commit_ts,
            lsn,
        });
        self.keys.push(key.to_vec());
    }

    fn flush_block(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut entries = std::mem::take(&mut self.pending);
        entries.sort_by(|left, right| {
            left.key
                .cmp(&right.key)
                .then_with(|| right.commit_ts.cmp(&left.commit_ts))
        });

        // Pack entries into target-sized blocks. A single entry larger than
        // the target gets its own (oversized, still aligned) block.
        let mut chunk: Vec<SsEntry> = Vec::new();
        let mut payload_len = 0_usize;
        for entry in entries {
            let entry_len = ENTRY_HEADER_SIZE
                .saturating_add(entry.key.len())
                .saturating_add(entry.value.as_ref().map_or(0, Vec::len));
            if !chunk.is_empty() && BLOCK_HEADER_SIZE + payload_len + entry_len > self.block_size {
                self.write_block(&chunk)?;
                chunk.clear();
                payload_len = 0;
            }
            payload_len = payload_len.saturating_add(entry_len);
            chunk.push(entry);
        }
        if !chunk.is_empty() {
            self.write_block(&chunk)?;
        }
        Ok(())
    }

    fn write_block(&mut self, entries: &[SsEntry]) -> Result<()> {
        let mut payload = Vec::new();
        for entry in entries {
            encode_entry(entry, &mut payload)?;
        }
        let needed = BLOCK_HEADER_SIZE
            .checked_add(payload.len())
            .ok_or(StorageError::Overflow)?;
        let padded = needed.div_ceil(self.block_size) * self.block_size;
        let mut bytes = vec![0_u8; padded];
        bytes[0..4].copy_from_slice(&BLOCK_MAGIC);
        bytes[4..8].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        bytes[8..12].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes[16..16 + payload.len()].copy_from_slice(&payload);
        let (framed, used_codec) = encode_block_frame(&bytes, self.codec)?;
        let framed_len = framed.len();
        self.stats.record(padded, framed_len, used_codec);
        let zone = ZoneMap::new(
            entries
                .first()
                .map_or_else(Vec::new, |entry| entry.key.clone()),
            entries
                .last()
                .map_or_else(Vec::new, |entry| entry.key.clone()),
            entries
                .iter()
                .map(|entry| entry.commit_ts)
                .min()
                .unwrap_or(0),
            entries
                .iter()
                .map(|entry| entry.commit_ts)
                .max()
                .unwrap_or(0),
        );
        self.blocks.push(BuiltBlock {
            bytes: framed,
            offset: 0,
            length: framed_len as u64,
            zone,
            entry_count: entries.len() as u32,
        });
        Ok(())
    }

    /// Writes the completed table to `dir/sst-{id}-L{level}.sst`.
    ///
    /// The bytes are written to a `.tmp` sibling, synced and then renamed,
    /// so the final name only ever refers to a complete table. Callers use
    /// the appearance of the final name as a commit point.
    pub fn finish(mut self, dir: impl AsRef<Path>, id: u64, level: u32) -> Result<SsTableMeta> {
        self.flush_block()?;
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        let name = sstable_file_name(id, level);
        let path = dir.join(&name);
        let tmp_path = dir.join(format!("{name}{SSTABLE_TMP_SUFFIX}"));

        let mut cursor = SSTABLE_HEADER_SIZE as u64;
        for block in &mut self.blocks {
            block.offset = cursor;
            cursor = cursor
                .checked_add(block.length)
                .ok_or(StorageError::Overflow)?;
        }
        let bloom_offset = cursor;
        let mut bloom = BloomFilter::new(self.keys.len().max(1));
        for key in &self.keys {
            bloom.insert(key);
        }
        let bloom_bytes = bloom.to_bytes();
        cursor = cursor
            .checked_add(bloom_bytes.len() as u64)
            .ok_or(StorageError::Overflow)?;
        let index_offset = cursor;
        let index_bytes = encode_index(&self.blocks, self.stats)?;
        let file_size = index_offset
            .checked_add(index_bytes.len() as u64)
            .and_then(|len| len.checked_add(SSTABLE_FOOTER_SIZE as u64))
            .ok_or(StorageError::Overflow)?;

        let mut header = Vec::with_capacity(SSTABLE_HEADER_SIZE);
        header.extend_from_slice(&SSTABLE_MAGIC);
        header.push(SSTABLE_VERSION);
        header.extend_from_slice(&[0_u8; 7]);
        header.extend_from_slice(&index_offset.to_le_bytes());
        header.extend_from_slice(&bloom_offset.to_le_bytes());

        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(&header)?;
        for block in &self.blocks {
            file.write_all(&block.bytes)?;
        }
        file.write_all(&bloom_bytes)?;
        file.write_all(&index_bytes)?;
        file.write_all(&file_size.to_le_bytes())?;
        file.write_all(&SSTABLE_FOOTER_MAGIC)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &path)?;
        crate::obsolete::sync_dir(dir)?;

        let block_metas: Vec<BlockMeta> = self
            .blocks
            .iter()
            .map(|block| BlockMeta {
                offset: block.offset,
                length: block.length,
                zone: block.zone.clone(),
                entry_count: block.entry_count,
            })
            .collect();
        Ok(meta_from_blocks(
            id,
            level,
            &path,
            &block_metas,
            file_size,
            self.stats,
        ))
    }
}

/// Suffix of partially written SSTables; such files are deleted at startup.
pub const SSTABLE_TMP_SUFFIX: &str = ".tmp";

/// File name of the SSTable with `id` at `level`.
pub fn sstable_file_name(id: u64, level: u32) -> String {
    format!("sst-{id:020}-L{level:02}.sst")
}

impl Default for SsTableBuilder {
    fn default() -> Self {
        Self::new(DEFAULT_BLOCK_SIZE)
    }
}

#[derive(Debug, Default)]
struct Counters {
    bloom_lookups: AtomicU64,
    bloom_negative: AtomicU64,
    blocks_read: AtomicU64,
    blocks_cached: AtomicU64,
    zone_pruned: AtomicU64,
}

fn identity_from_path(path: &Path) -> (u64, u32) {
    let name = path
        .file_name()
        .map_or_else(String::new, |value| value.to_string_lossy().into_owned());
    let mut identity = (0_u64, 0_u32);
    if let Some(rest) = name.strip_prefix("sst-") {
        if let Some((id, level)) = rest.split_once("-L") {
            identity.0 = id.parse().unwrap_or(0);
            identity.1 = level.trim_end_matches(".sst").parse().unwrap_or(0);
        }
    }
    identity
}

/// Validated, read-only SSTable reader.
#[derive(Debug)]
pub struct SsTableReader {
    path: PathBuf,
    file: File,
    blocks: BlockIndex,
    /// Block indices ordered by `zone.min_key` for binary-search pruning.
    block_order: Arc<[usize]>,
    bloom: BloomFilter,
    meta: SsTableMeta,
    counters: Counters,
    cache: Option<Arc<BlockCache>>,
}

impl SsTableReader {
    /// Opens and validates an SSTable file without a shared block cache.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_cache(path, None)
    }

    /// Opens an SSTable using a shared bounded block cache when supplied.
    pub fn open_with_cache(path: impl AsRef<Path>, cache: Option<Arc<BlockCache>>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new().read(true).open(&path)?;
        let file_len = file.metadata()?.len() as usize;
        if file_len < SSTABLE_HEADER_SIZE + SSTABLE_FOOTER_SIZE {
            return Err(StorageError::CorruptSsTable {
                path: path.to_string_lossy().into_owned(),
                reason: "file too short".to_owned(),
            });
        }
        // Read only the small header, Bloom filter, CRC-protected block index,
        // and footer on open. Data blocks stay on disk until a scan needs them
        // and are never inserted into `BlockCache` by metadata loading.
        let mut header = vec![0_u8; SSTABLE_HEADER_SIZE];
        read_exact_at(&file, &mut header, 0)?;
        if header[0..8] != SSTABLE_MAGIC {
            return Err(StorageError::InvalidSsTableMagic {
                found: [
                    header[0], header[1], header[2], header[3], header[4], header[5], header[6],
                    header[7],
                ],
            });
        }
        if header[8] != SSTABLE_VERSION {
            return Err(StorageError::UnsupportedSsTableVersion { version: header[8] });
        }
        if header[9..16].iter().any(|byte| *byte != 0) {
            return Err(StorageError::CorruptSsTable {
                path: path.to_string_lossy().into_owned(),
                reason: "non-zero header reserved bytes".to_owned(),
            });
        }
        let index_offset = read_u64(&header, 16) as usize;
        let bloom_offset = read_u64(&header, 24) as usize;
        let footer_at = file_len - SSTABLE_FOOTER_SIZE;
        let mut footer = vec![0_u8; SSTABLE_FOOTER_SIZE];
        read_exact_at(&file, &mut footer, footer_at as u64)?;
        if read_u64(&footer, 0) != file_len as u64 || footer[8..] != SSTABLE_FOOTER_MAGIC {
            return Err(StorageError::CorruptSsTable {
                path: path.to_string_lossy().into_owned(),
                reason: "invalid footer".to_owned(),
            });
        }
        if bloom_offset < SSTABLE_HEADER_SIZE
            || index_offset <= bloom_offset
            || index_offset > footer_at
        {
            return Err(StorageError::CorruptSsTable {
                path: path.to_string_lossy().into_owned(),
                reason: "invalid section offsets".to_owned(),
            });
        }
        let mut bloom_bytes = vec![0_u8; index_offset - bloom_offset];
        read_exact_at(&file, &mut bloom_bytes, bloom_offset as u64)?;
        let mut index_bytes = vec![0_u8; footer_at - index_offset];
        read_exact_at(&file, &mut index_bytes, index_offset as u64)?;
        let bloom = BloomFilter::from_bytes(&bloom_bytes)?;
        let (decoded, compression) = decode_index(&index_bytes)?;
        let blocks: BlockIndex = Arc::from(decoded);
        for (index, block) in blocks.iter().enumerate() {
            let start = block.offset as usize;
            let end =
                start
                    .checked_add(block.length as usize)
                    .ok_or(StorageError::CorruptBlock {
                        index,
                        reason: "block range overflow".to_owned(),
                    })?;
            if start < SSTABLE_HEADER_SIZE || end > bloom_offset {
                return Err(StorageError::CorruptBlock {
                    index,
                    reason: "block outside data section".to_owned(),
                });
            }
        }
        let mut order: Vec<usize> = (0..blocks.len()).collect();
        order.sort_by_key(|index| blocks[*index].zone.min_key.clone());
        let block_order: Arc<[usize]> = Arc::from(order);
        let (id, level) = identity_from_path(&path);
        let meta = meta_from_blocks(id, level, &path, &blocks, file_len as u64, compression);
        Ok(Self {
            path,
            file,
            blocks,
            block_order,
            bloom,
            meta,
            counters: Counters::default(),
            cache,
        })
    }

    /// Path of the underlying file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Table metadata.
    #[must_use]
    pub const fn meta(&self) -> &SsTableMeta {
        &self.meta
    }

    /// Cumulative scan statistics.
    #[must_use]
    pub fn stats(&self) -> ScanStats {
        ScanStats {
            bloom_lookups: self.counters.bloom_lookups.load(Ordering::Relaxed),
            bloom_negative_lookups: self.counters.bloom_negative.load(Ordering::Relaxed),
            blocks_total: self.blocks.len() as u64,
            blocks_read: self.counters.blocks_read.load(Ordering::Relaxed),
            blocks_cached: self.counters.blocks_cached.load(Ordering::Relaxed),
            blocks_pruned_by_zone: self.counters.zone_pruned.load(Ordering::Relaxed),
        }
    }

    /// Candidate block positions for a point key, found by binary search over
    /// the in-memory, min-key-sorted block index. No cache or disk probe here.
    fn candidates_for_key(&self, key: &[u8]) -> (usize, usize) {
        let first = self
            .block_order
            .partition_point(|&index| self.blocks[index].zone.max_key.as_slice() < key);
        let end = self
            .block_order
            .partition_point(|&index| self.blocks[index].zone.min_key.as_slice() <= key);
        (first, end.max(first))
    }

    /// Candidate block positions for `[start, end)`; `None` means unbounded.
    fn candidates_for_range(&self, start: &[u8], end: Option<&[u8]>) -> (usize, usize) {
        let first = self
            .block_order
            .partition_point(|&index| self.blocks[index].zone.max_key.as_slice() < start);
        let last = match end {
            Some(end) => self
                .block_order
                .partition_point(|&index| self.blocks[index].zone.min_key.as_slice() < end),
            None => self.block_order.len(),
        };
        (first, last.max(first))
    }

    /// Loads a data block through `BlockCache`; only blocks that survived
    /// in-memory Zone-Map pruning reach this method.
    fn load_block(&self, index: usize) -> Result<Arc<Vec<u8>>> {
        let block = self.blocks.get(index).ok_or(StorageError::CorruptBlock {
            index,
            reason: "block index out of range".to_owned(),
        })?;
        let key = BlockKey {
            table_id: self.meta.id,
            offset: block.offset,
        };
        if let Some(cache) = &self.cache {
            if let Some(cached) = cache.get(key)? {
                self.counters.blocks_cached.fetch_add(1, Ordering::Relaxed);
                return Ok(cached);
            }
        }
        // Read the CRC-protected frame, validate it, then decompress. Only the
        // decoded (uncompressed) block bytes are cached, so cache hits never
        // pay for decompression again.
        let mut framed = vec![0_u8; block.length as usize];
        read_exact_at(&self.file, &mut framed, block.offset)?;
        let raw = decode_block_frame(&framed).map_err(|error| StorageError::CorruptBlock {
            index,
            reason: error.to_string(),
        })?;
        self.counters.blocks_read.fetch_add(1, Ordering::Relaxed);
        if let Some(cache) = &self.cache {
            return cache.insert(key, raw);
        }
        Ok(Arc::new(raw))
    }

    fn read_block(&self, index: usize) -> Result<Vec<SsEntry>> {
        let bytes = self.load_block(index)?;
        decode_entries(&bytes, index)
    }

    /// Point lookup; a Bloom negative skips all block reads.
    pub fn get(&self, key: &[u8], read_ts: u64) -> Result<Option<SsEntry>> {
        self.counters.bloom_lookups.fetch_add(1, Ordering::Relaxed);
        if !self.bloom.might_contain(key) {
            self.counters.bloom_negative.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let mut best: Option<SsEntry> = None;
        let (first, last) = self.candidates_for_key(key);
        self.counters.zone_pruned.fetch_add(
            (first + (self.block_order.len() - last)) as u64,
            Ordering::Relaxed,
        );
        for position in first..last {
            let index = self.block_order[position];
            let block = &self.blocks[index];
            if !block.zone.contains_key(key) || !block.zone.visible_at(read_ts) {
                self.counters.zone_pruned.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            for entry in self.read_block(index)? {
                if entry.key == key
                    && entry.commit_ts <= read_ts
                    && best
                        .as_ref()
                        .map_or(true, |current| entry.commit_ts > current.commit_ts)
                {
                    best = Some(entry);
                }
            }
        }
        Ok(best)
    }

    /// Newest visible value as a slice borrowed from the block cache.
    pub fn get_ref(&self, key: &[u8], read_ts: u64) -> Result<Option<(u64, Option<ValueSlice>)>> {
        self.counters.bloom_lookups.fetch_add(1, Ordering::Relaxed);
        if !self.bloom.might_contain(key) {
            self.counters.bloom_negative.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let mut best_ts = 0_u64;
        let mut best_slice: Option<ValueSlice> = None;
        let (first, last) = self.candidates_for_key(key);
        self.counters.zone_pruned.fetch_add(
            (first + (self.block_order.len() - last)) as u64,
            Ordering::Relaxed,
        );
        for position in first..last {
            let index = self.block_order[position];
            let block = &self.blocks[index];
            if !block.zone.contains_key(key) || !block.zone.visible_at(read_ts) {
                self.counters.zone_pruned.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let owned = self.load_block(index)?;
            if let Some((commit_ts, range)) = find_in_block(&owned, key, read_ts, index)? {
                if commit_ts > best_ts {
                    best_ts = commit_ts;
                    best_slice = range.map(|(start, end)| ValueSlice {
                        bytes: owned,
                        start,
                        end,
                    });
                }
            }
        }
        if best_ts == 0 && best_slice.is_none() {
            Ok(None)
        } else {
            Ok(Some((best_ts, best_slice)))
        }
    }

    fn collect(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        zone_accept: impl Fn(&ZoneMap) -> bool,
        entry_accept: impl Fn(&[u8]) -> bool,
        read_ts: u64,
        limit: usize,
    ) -> Result<Vec<SsEntry>> {
        let mut visible: Vec<SsEntry> = Vec::new();
        let (first, last) = self.candidates_for_range(start, end);
        self.counters.zone_pruned.fetch_add(
            (first + (self.block_order.len() - last)) as u64,
            Ordering::Relaxed,
        );
        for position in first..last {
            let index = self.block_order[position];
            let block = &self.blocks[index];
            if !zone_accept(&block.zone) || !block.zone.visible_at(read_ts) {
                self.counters.zone_pruned.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            for entry in self.read_block(index)? {
                if entry.commit_ts <= read_ts && entry_accept(&entry.key) {
                    visible.push(entry);
                }
            }
        }
        visible.sort_by(|left, right| {
            left.key
                .cmp(&right.key)
                .then_with(|| right.commit_ts.cmp(&left.commit_ts))
        });
        let mut out: Vec<SsEntry> = Vec::new();
        for entry in visible {
            if out.last().map_or(true, |last| last.key != entry.key) {
                out.push(entry);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Returns up to `limit` visible versions whose keys start with `prefix`.
    pub fn prefix_scan(&self, prefix: &[u8], read_ts: u64, limit: usize) -> Result<Vec<SsEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let end = prefix_successor(prefix);
        self.collect(
            prefix,
            end.as_deref(),
            |zone| zone.overlaps_prefix(prefix),
            |key| key.starts_with(prefix),
            read_ts,
            limit,
        )
    }

    /// Returns up to `limit` visible versions with keys in `[start, end)`.
    pub fn range_scan(
        &self,
        start: &[u8],
        end: &[u8],
        read_ts: u64,
        limit: usize,
    ) -> Result<Vec<SsEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.collect(
            start,
            if end.is_empty() { None } else { Some(end) },
            |zone| zone.overlaps_range(start, end),
            |key| (start.is_empty() || key >= start) && (end.is_empty() || key < end),
            read_ts,
            limit,
        )
    }

    /// Reads every stored version (used by compaction).
    pub fn iter_entries(&self) -> Result<Vec<SsEntry>> {
        let mut all = Vec::new();
        for index in 0..self.blocks.len() {
            all.extend(self.read_block(index)?);
        }
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(dir: &Path, id: u64) -> Result<SsTableMeta> {
        let mut builder = SsTableBuilder::new(256);
        builder.add(b"a:1", Some(b"one"), 5, 1);
        builder.add(b"a:2", Some(b"two"), 6, 2);
        builder.add(b"b:1", Some(b"three"), 7, 3);
        builder.add(b"b:1", None, 9, 4);
        builder.add(b"c:1", Some(b"five"), 10, 5);
        builder.finish(dir, id, 0)
    }

    #[test]
    fn builder_reader_round_trip_and_visible_versions() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("takyonic-sst-rt-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let meta = build(&dir, 1)?;
        let reader = SsTableReader::open(&meta.path)?;
        assert_eq!(reader.meta(), &meta);
        assert!(meta.entry_count >= 5);
        assert!(!meta.min_key.is_empty());
        assert!(reader.stats().blocks_total >= 1);

        assert_eq!(
            reader.get(b"a:1", 100)?.map(|entry| entry.value),
            Some(Some(b"one".to_vec()))
        );
        assert_eq!(
            reader.get(b"b:1", 8)?.map(|entry| entry.value),
            Some(Some(b"three".to_vec()))
        );
        assert_eq!(reader.get(b"b:1", 9)?.map(|entry| entry.value), Some(None));
        assert!(reader.get(b"b:1", 4)?.is_none());
        assert_eq!(reader.get(b"missing", 100)?, None);
        assert!(reader.stats().bloom_negative_lookups >= 1);

        let prefix = reader.prefix_scan(b"a:", 100, 10)?;
        assert_eq!(prefix.len(), 2);
        let range = reader.range_scan(b"b:", b"c:", 100, 10)?;
        assert_eq!(range.len(), 1);
        assert_eq!(range[0].key, b"b:1");
        assert!(reader.range_scan(b"b:", b"c:", 100, 0)?.is_empty());

        let all = reader.iter_entries()?;
        assert_eq!(all.len(), 5);
        for entry in &all {
            assert!(reader.bloom.might_contain(&entry.key));
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn zone_maps_prune_blocks() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("takyonic-sst-zone-{}", std::process::id()));
        let mut builder = SsTableBuilder::new(128);
        for index in 0..40_u32 {
            let key = format!("key:{index:04}");
            builder.add(key.as_bytes(), Some(b"v"), index as u64, index as u64);
        }
        let meta = builder.finish(&dir, 2, 1)?;
        let reader = SsTableReader::open(&meta.path)?;
        assert!(reader.stats().blocks_total >= 2);

        let scanned = reader.range_scan(b"key:0005", b"key:0007", 100, 10)?;
        assert_eq!(scanned.len(), 2);
        let stats = reader.stats();
        assert!(
            stats.blocks_pruned_by_zone > 0,
            "no blocks pruned: {stats:?}"
        );
        assert!(stats.blocks_read < stats.blocks_total);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn concurrent_scans_share_one_reader_safely(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("takyonic-sst-concurrent-{}", std::process::id()));
        let mut builder = SsTableBuilder::new(256);
        for index in 0..64_u32 {
            let key = format!("k:{index:04}");
            let value = index.to_le_bytes();
            builder.add(
                key.as_bytes(),
                Some(&value),
                u64::from(index),
                u64::from(index),
            );
        }
        let meta = builder.finish(&dir, 9, 0)?;
        let reader = std::sync::Arc::new(SsTableReader::open(&meta.path)?);
        std::thread::scope(
            |scope| -> std::result::Result<(), Box<dyn std::error::Error>> {
                let mut handles = Vec::new();
                for worker in 0..4_u32 {
                    let reader = std::sync::Arc::clone(&reader);
                    handles.push(scope.spawn(move || -> Result<()> {
                        for operation in 0..100_u32 {
                            let first = (operation + worker * 7) % 60;
                            let start = format!("k:{first:04}");
                            let end = format!("k:{:04}", first + 4);
                            let rows =
                                reader.range_scan(start.as_bytes(), end.as_bytes(), 100, 8)?;
                            assert!(rows.iter().all(|row| row.key.starts_with(b"k:")));
                        }
                        Ok(())
                    }));
                }
                for handle in handles {
                    handle.join().map_err(|_| "scan worker panicked")??;
                }
                Ok(())
            },
        )?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn corrupted_files_are_rejected() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("takyonic-sst-bad-{}", std::process::id()));
        let meta = build(&dir, 3)?;
        let original = fs::read(&meta.path)?;
        let mut bad = original.clone();
        bad[0..8].copy_from_slice(b"BADMAGIC");
        let bad_path = dir.join("bad-magic.sst");
        fs::write(&bad_path, &bad)?;
        assert!(SsTableReader::open(&bad_path).is_err());

        let mut bad = original.clone();
        let index_offset = read_u64(&bad, 16) as usize;
        bad[index_offset + 4] ^= 0xFF;
        let bad_path = dir.join("bad-index.sst");
        fs::write(&bad_path, &bad)?;
        assert!(SsTableReader::open(&bad_path).is_err());
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
