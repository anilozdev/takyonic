//! `takyonic-storage` — TakyonKV: WAL, MemTable, SSTables, and MVCC.
//!
//! The crate depends only on `std` and `takyonic-core`, forbids `unsafe`, and
//! has no knowledge of TQL or the query layer.
//!
//! ```text
//! writes -> CRC32 WAL -> active MemTable -> frozen MemTable -> SSTable (level 0)
//! reads  -> snapshot read_ts -> MemTables -> SSTables (zone maps + Bloom)
//! ```
#![forbid(unsafe_code)]

pub mod block_cache;
pub mod bloom;
pub mod compaction;
pub mod compress;
pub mod crc32;
pub mod engine;
pub mod error;
pub mod memtable;
pub mod mvcc;
pub mod obsolete;
pub mod radix;
pub mod snapshot;
pub mod sstable;
mod ticket;
pub mod wal;

pub use block_cache::{BlockCache, BlockCacheStats, BlockKey};
pub use bloom::{BloomFilter, BLOOM_MAGIC};
pub use compaction::{CompactionResult, Compactor};
pub use compress::{
    compress, compression_is_worthwhile, compression_is_worthwhile_with, decode_block_frame,
    decompress, encode_block_frame, encode_block_frame_with_savings, CompressionCodec,
    BLOCK_CODEC_LZ4_FAST, BLOCK_CODEC_NONE, BLOCK_FRAME_CRC_SIZE, BLOCK_FRAME_HEADER_SIZE,
    BLOCK_FRAME_OVERHEAD, HASH_BITS, HASH_SIZE, MAX_BLOCK_BYTES, MIN_MATCH,
    MIN_SAVINGS_DENOMINATOR, MIN_SAVINGS_NUMERATOR, WINDOW_SIZE,
};
pub use crc32::{crc32, crc32_append, CRC32_TABLE};
pub use engine::{
    merge_entries, CommitInfo, EngineStats, MvccEntry, StorageConfig, StorageEngine, StorageStats,
    Transaction, DEFAULT_MEMTABLE_BYTES,
};
pub use error::{Result, StorageError};
pub use memtable::{
    decode_mvcc_key, encode_mvcc_key, ImmutableMemTable, MemTable, MvccEntryRef, MvccValue,
    MVCC_TS_LEN,
};
pub use mvcc::{CommitGuard, TransactionId, TransactionKind, TransactionManager};
pub use obsolete::{FileRemover, StdFileRemover, OBSOLETE_JOURNAL_FILE};
pub use radix::RadixIndex;
pub use snapshot::{SnapshotData, SNAPSHOT_MAGIC, SNAPSHOT_VERSION};
pub use sstable::{
    sstable_file_name, BlockIndex, BlockMeta, ScanStats, SsEntry, SsTableBuilder, SsTableMeta,
    SsTableReader, SsTableStats, ValueSlice, ZoneMap, BLOCK_HEADER_SIZE, BLOCK_MAGIC,
    DEFAULT_BLOCK_SIZE, LARGE_BLOCK_SIZE, SSTABLE_FOOTER_MAGIC, SSTABLE_FOOTER_SIZE,
    SSTABLE_HEADER_SIZE, SSTABLE_MAGIC, SSTABLE_VERSION, TOMBSTONE_VALUE_LEN,
};
pub use wal::{
    decode_frame, segment_path, CommittedRecord, GroupCommitConfig, GroupCommitStats, NoDelay,
    SyntheticDelay, TornSegment, WalFrame, WalOp, WalReader, WalRecord, WalReplay, WalWriter,
    WriteDelay, DEFAULT_SEGMENT_BYTES, WAL_CHECKSUM_SIZE, WAL_FORMAT_VERSION,
    WAL_FRAME_HEADER_SIZE, WAL_SEGMENT_HEADER_SIZE, WAL_SEGMENT_MAGIC,
};
