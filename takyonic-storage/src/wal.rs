//! Segmented, CRC32-checksummed write-ahead log with deterministic recovery.
//!
//! # Frame layout (v1)
//!
//! ```text
//! Segment header (16 bytes):
//!   0..4   MAGIC = b"TKWL"
//!   4      VERSION = 1
//!   5..8   RESERVED (zero)
//!   8..16  SEGMENT_ID (u64 LE)
//!
//! Frame header (40 bytes):
//!   0..8   LSN (u64 LE)
//!   8..16  TX_ID (u64 LE)
//!   16     OP_TYPE (1 Put, 2 Delete, 3 Commit, 4 Abort)
//!   17..24 RESERVED (zero)
//!   24..32 COMMIT_TS (u64 LE; set on Commit frames)
//!   32..36 KEY_LEN (u32 LE)
//!   36..40 VALUE_LEN (u32 LE)
//!
//! Frame body:
//!   40..40+K          KEY bytes
//!   40+K..40+K+V      VALUE bytes
//!   40+K+V..44+K+V    CRC32 (u32 LE) over header + key + value
//! ```
//!
//! Recovery scans frames in LSN order, verifies every CRC, applies pending
//! writes only when a matching `Commit` frame is seen, and stops at the first
//! torn/corrupt tail. Uncommitted and torn data is never exposed.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::crc32::{crc32, crc32_append};
use crate::error::{Result, StorageError};

/// WAL segment magic bytes (`"TKWL"`).
pub const WAL_SEGMENT_MAGIC: [u8; 4] = *b"TKWL";
/// WAL format version implemented here.
pub const WAL_FORMAT_VERSION: u8 = 1;
/// Size of a segment header in bytes.
pub const WAL_SEGMENT_HEADER_SIZE: usize = 16;
/// Size of a frame header in bytes.
pub const WAL_FRAME_HEADER_SIZE: usize = 40;
/// Size of a frame checksum in bytes.
pub const WAL_CHECKSUM_SIZE: usize = 4;
/// Default maximum segment size (64 MiB).
pub const DEFAULT_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;

const OP_PUT: u8 = 1;
const OP_DELETE: u8 = 2;
const OP_COMMIT: u8 = 3;
const OP_ABORT: u8 = 4;

/// Operation recorded in a WAL frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum WalOp {
    /// Insert or overwrite a value.
    Put,
    /// Tombstone a key.
    Delete,
    /// Commit all pending writes of a transaction.
    Commit,
    /// Discard all pending writes of a transaction.
    Abort,
}

impl WalOp {
    /// Returns the on-disk tag byte.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Put => OP_PUT,
            Self::Delete => OP_DELETE,
            Self::Commit => OP_COMMIT,
            Self::Abort => OP_ABORT,
        }
    }

    /// Decodes a tag byte.
    pub fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            OP_PUT => Ok(Self::Put),
            OP_DELETE => Ok(Self::Delete),
            OP_COMMIT => Ok(Self::Commit),
            OP_ABORT => Ok(Self::Abort),
            _ => Err(StorageError::InvalidWalOpTag { tag }),
        }
    }
}

/// Borrowed view of a validated WAL frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WalFrame<'a> {
    /// Monotonic log sequence number.
    pub lsn: u64,
    /// Owning transaction.
    pub tx_id: u64,
    /// Operation type.
    pub op: WalOp,
    /// Commit timestamp (meaningful on `Commit` frames).
    pub commit_ts: u64,
    /// User key bytes.
    pub key: &'a [u8],
    /// Value bytes (empty for non-`Put` frames).
    pub value: &'a [u8],
}

impl<'a> WalFrame<'a> {
    /// Creates a borrowed frame.
    #[must_use]
    pub const fn new(
        lsn: u64,
        tx_id: u64,
        op: WalOp,
        commit_ts: u64,
        key: &'a [u8],
        value: &'a [u8],
    ) -> Self {
        Self {
            lsn,
            tx_id,
            op,
            commit_ts,
            key,
            value,
        }
    }

    /// Returns the complete encoded frame length in bytes.
    pub fn encoded_len(&self) -> Result<usize> {
        let key_len = u32::try_from(self.key.len()).map_err(|_| StorageError::InvalidArgument {
            message: "WAL key too long".to_owned(),
        })?;
        let value_len =
            u32::try_from(self.value.len()).map_err(|_| StorageError::InvalidArgument {
                message: "WAL value too long".to_owned(),
            })?;
        WAL_FRAME_HEADER_SIZE
            .checked_add(key_len as usize)
            .and_then(|len| len.checked_add(value_len as usize))
            .and_then(|len| len.checked_add(WAL_CHECKSUM_SIZE))
            .ok_or(StorageError::InvalidArgument {
                message: "WAL frame length overflow".to_owned(),
            })
    }

    /// Encodes this frame into `out`.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<()> {
        let key_len = u32::try_from(self.key.len()).map_err(|_| StorageError::InvalidArgument {
            message: "WAL key too long".to_owned(),
        })?;
        let value_len =
            u32::try_from(self.value.len()).map_err(|_| StorageError::InvalidArgument {
                message: "WAL value too long".to_owned(),
            })?;
        out.reserve(self.encoded_len()?);
        let start = out.len();
        out.extend_from_slice(&self.lsn.to_le_bytes());
        out.extend_from_slice(&self.tx_id.to_le_bytes());
        out.push(self.op.tag());
        out.extend_from_slice(&[0_u8; 7]);
        out.extend_from_slice(&self.commit_ts.to_le_bytes());
        out.extend_from_slice(&key_len.to_le_bytes());
        out.extend_from_slice(&value_len.to_le_bytes());
        out.extend_from_slice(self.key);
        out.extend_from_slice(self.value);
        let checksum = crc32(&out[start..]);
        out.extend_from_slice(&checksum.to_le_bytes());
        Ok(())
    }

    /// Materialises an owned copy of this frame.
    #[must_use]
    pub fn to_owned(&self) -> WalRecord {
        WalRecord {
            lsn: self.lsn,
            tx_id: self.tx_id,
            op: self.op,
            commit_ts: self.commit_ts,
            key: self.key.to_vec(),
            value: self.value.to_vec(),
        }
    }
}

/// Owned WAL record used while replaying transactions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalRecord {
    /// Monotonic log sequence number.
    pub lsn: u64,
    /// Owning transaction.
    pub tx_id: u64,
    /// Operation type.
    pub op: WalOp,
    /// Commit timestamp (meaningful on `Commit` frames).
    pub commit_ts: u64,
    /// Owned user key.
    pub key: Vec<u8>,
    /// Owned value bytes.
    pub value: Vec<u8>,
}

impl WalRecord {
    /// Borrows this record as a [`WalFrame`].
    #[must_use]
    pub fn as_frame(&self) -> WalFrame<'_> {
        WalFrame::new(
            self.lsn,
            self.tx_id,
            self.op,
            self.commit_ts,
            &self.key,
            &self.value,
        )
    }
}

/// A committed mutation produced by WAL replay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedRecord {
    /// Log sequence number of the original mutation.
    pub lsn: u64,
    /// Committing transaction.
    pub tx_id: u64,
    /// User key.
    pub key: Vec<u8>,
    /// `None` denotes a tombstone.
    pub value: Option<Vec<u8>>,
    /// Timestamp assigned at commit.
    pub commit_ts: u64,
}

/// A segment whose tail was torn or corrupt during replay.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct TornSegment {
    /// Segment identifier.
    pub segment_id: u64,
    /// Offset immediately after the last valid frame.
    pub valid_end: u64,
    /// Physical file length.
    pub file_len: u64,
}

/// Result of a deterministic WAL replay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalReplay {
    /// All committed mutations in LSN order.
    pub committed: Vec<CommittedRecord>,
    /// Number of transactions that were still pending at end of log.
    pub uncommitted_transactions: usize,
    /// Number of complete but uncommitted frames discarded.
    pub discarded_frames: usize,
    /// Segments with torn/corrupt tails.
    pub torn_segments: Vec<TornSegment>,
}

/// Injects deterministic I/O latency without threads or sleeping.
pub trait WriteDelay: Send {
    /// Called immediately before a frame is written.
    fn on_append(&mut self, frame_len: usize);
    /// Called immediately before durability synchronisation.
    fn on_sync(&mut self);
}

/// No-op latency model.
#[derive(Copy, Clone, Debug, Default)]
pub struct NoDelay;

impl WriteDelay for NoDelay {
    fn on_append(&mut self, _frame_len: usize) {}
    fn on_sync(&mut self) {}
}

/// Synthetic latency model performing a deterministic amount of CPU work.
///
/// Deterministic simulation tests use this to vary I/O timing reproducibly.
#[derive(Clone, Debug)]
pub struct SyntheticDelay {
    work: u32,
    ticks: u64,
}

impl SyntheticDelay {
    /// Creates a delay performing `work` CRC rounds per write/sync.
    #[must_use]
    pub const fn new(work: u32) -> Self {
        Self { work, ticks: 0 }
    }

    /// Number of delay callbacks seen so far.
    #[must_use]
    pub const fn ticks(&self) -> u64 {
        self.ticks
    }

    fn spin(&mut self) {
        let mut remaining = self.work;
        while remaining > 0 {
            remaining -= 1;
            std::hint::black_box(crc32_append(0, b"delay"));
        }
    }
}

impl WriteDelay for SyntheticDelay {
    fn on_append(&mut self, _frame_len: usize) {
        self.ticks += 1;
        self.spin();
    }

    fn on_sync(&mut self) {
        self.ticks += 1;
        self.spin();
    }
}

/// Returns the canonical path for a segment identifier.
#[must_use]
pub fn segment_path(dir: &Path, segment_id: u64) -> PathBuf {
    dir.join(format!("wal-{segment_id:020}.log"))
}

fn write_segment_header(file: &mut File, segment_id: u64) -> Result<()> {
    let mut header = Vec::with_capacity(WAL_SEGMENT_HEADER_SIZE);
    header.extend_from_slice(&WAL_SEGMENT_MAGIC);
    header.push(WAL_FORMAT_VERSION);
    header.extend_from_slice(&[0_u8; 3]);
    header.extend_from_slice(&segment_id.to_le_bytes());
    file.write_all(&header)?;
    file.sync_all()?;
    Ok(())
}

fn open_segment(dir: &Path, segment_id: u64) -> Result<(File, u64)> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(segment_path(dir, segment_id))?;
    let len = file.metadata()?.len();
    if len == 0 {
        write_segment_header(&mut file, segment_id)?;
        return Ok((file, WAL_SEGMENT_HEADER_SIZE as u64));
    }
    let mut header = [0_u8; WAL_SEGMENT_HEADER_SIZE];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut header)?;
    file.seek(SeekFrom::End(0))?;
    if header[0..4] != WAL_SEGMENT_MAGIC
        || header[4] != WAL_FORMAT_VERSION
        || u64::from_le_bytes([
            header[8], header[9], header[10], header[11], header[12], header[13], header[14],
            header[15],
        ]) != segment_id
    {
        return Err(StorageError::InvalidWalMagic {
            found: [header[0], header[1], header[2], header[3]],
        });
    }
    Ok((file, len))
}

fn read_u32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn read_u64_le(bytes: &[u8], at: usize) -> u64 {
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

/// Decodes one complete frame, including CRC verification.
///
/// Exposed for deterministic boundary/mutation tests over WAL bytes.
pub fn decode_frame(bytes: &[u8], segment_id: u64, offset: u64) -> Result<WalFrame<'_>> {
    if bytes.len() < WAL_FRAME_HEADER_SIZE + WAL_CHECKSUM_SIZE {
        return Err(StorageError::CorruptWalFrame {
            segment_id,
            offset,
            reason: "short frame".to_owned(),
        });
    }
    if bytes[17..24].iter().any(|byte| *byte != 0) {
        return Err(StorageError::CorruptWalFrame {
            segment_id,
            offset,
            reason: "non-zero frame reserved bytes".to_owned(),
        });
    }
    let op = WalOp::from_tag(bytes[16])?;
    let key_len = read_u32_le(bytes, 32) as usize;
    let value_len = read_u32_le(bytes, 36) as usize;
    let frame_len = WAL_FRAME_HEADER_SIZE
        .checked_add(key_len)
        .and_then(|len| len.checked_add(value_len))
        .and_then(|len| len.checked_add(WAL_CHECKSUM_SIZE))
        .ok_or(StorageError::CorruptWalFrame {
            segment_id,
            offset,
            reason: "frame length overflow".to_owned(),
        })?;
    if bytes.len() < frame_len {
        return Err(StorageError::CorruptWalFrame {
            segment_id,
            offset,
            reason: "truncated frame body".to_owned(),
        });
    }
    let checksum_at = frame_len - WAL_CHECKSUM_SIZE;
    let expected = read_u32_le(bytes, checksum_at);
    let actual = crc32(&bytes[..checksum_at]);
    if expected != actual {
        return Err(StorageError::WalChecksumMismatch {
            segment_id,
            offset,
            expected,
            actual,
        });
    }
    Ok(WalFrame::new(
        read_u64_le(bytes, 0),
        read_u64_le(bytes, 8),
        op,
        read_u64_le(bytes, 24),
        &bytes[WAL_FRAME_HEADER_SIZE..WAL_FRAME_HEADER_SIZE + key_len],
        &bytes[WAL_FRAME_HEADER_SIZE + key_len..checksum_at],
    ))
}

/// Group-commit coalescing configuration.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct GroupCommitConfig {
    /// Time a batch leader waits for followers to enqueue. `ZERO` means
    /// immediate single-batch flush.
    pub delay: std::time::Duration,
    /// Maximum number of transactions in one batch.
    pub max_txns: usize,
    /// Maximum total payload bytes in one batch.
    pub max_bytes: usize,
    /// Skip the coalescing window when this is the only active writer.
    pub adaptive_single_writer: bool,
}

/// Counters exposed for group-commit observability and tests.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct GroupCommitStats {
    /// Number of WAL batches flushed.
    pub batches: u64,
    /// Number of transactions committed through the coordinator.
    pub transactions: u64,
    /// Number of durability syncs performed by the WAL writer.
    pub wal_syncs: u64,
    /// Remaining hysteresis batches before single-writer fast path re-arms.
    pub concurrency_streak: u32,
}

impl Default for GroupCommitConfig {
    fn default() -> Self {
        Self {
            // NVMe-class `sync_data` completes in well under a millisecond;
            // a 200 us window batches concurrent commits without adding a
            // visible stall. Thresholds wake the leader earlier still.
            delay: std::time::Duration::from_micros(200),
            max_txns: 64,
            max_bytes: 1024 * 1024,
            adaptive_single_writer: true,
        }
    }
}

/// Sequentially appends CRC32-protected frames to segmented WAL files.
pub struct WalWriter {
    dir: PathBuf,
    segment_id: u64,
    file: File,
    bytes_written: u64,
    max_segment_bytes: u64,
    next_lsn: u64,
    delay: Box<dyn WriteDelay>,
    sync_count: AtomicU64,
}

impl WalWriter {
    /// Opens (or creates) segment `segment_id` inside `dir`.
    pub fn open(dir: impl AsRef<Path>, segment_id: u64, max_segment_bytes: u64) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let (file, bytes_written) = open_segment(&dir, segment_id)?;
        Ok(Self {
            dir,
            segment_id,
            file,
            bytes_written,
            max_segment_bytes: max_segment_bytes.max(WAL_SEGMENT_HEADER_SIZE as u64 + 1),
            next_lsn: 0,
            delay: Box::new(NoDelay),
            sync_count: AtomicU64::new(0),
        })
    }

    /// Replaces the latency model (used by deterministic simulation tests).
    pub fn set_delay(&mut self, delay: Box<dyn WriteDelay>) {
        self.delay = delay;
    }

    /// Restores the LSN counter after replay.
    pub fn set_next_lsn(&mut self, lsn: u64) {
        self.next_lsn = lsn;
    }

    /// Currently active segment identifier.
    #[must_use]
    pub const fn segment_id(&self) -> u64 {
        self.segment_id
    }

    /// Next log sequence number.
    #[must_use]
    pub const fn next_lsn(&self) -> u64 {
        self.next_lsn
    }

    /// Directory containing WAL segments.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Appends one frame and returns its LSN.
    pub fn append(
        &mut self,
        tx_id: u64,
        op: WalOp,
        commit_ts: u64,
        key: &[u8],
        value: &[u8],
    ) -> Result<u64> {
        let frame = WalFrame::new(self.next_lsn, tx_id, op, commit_ts, key, value);
        let mut bytes = Vec::with_capacity(frame.encoded_len()?);
        frame.encode_into(&mut bytes)?;
        self.delay.on_append(bytes.len());
        self.file.write_all(&bytes)?;
        self.bytes_written += bytes.len() as u64;
        self.next_lsn += 1;
        Ok(frame.lsn)
    }

    /// Forces all appended frames to stable storage.
    pub fn sync(&mut self) -> Result<()> {
        self.delay.on_sync();
        self.file.sync_all()?;
        self.sync_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Number of durability syncs performed by this writer (group-commit metrics).
    #[must_use]
    pub fn sync_count(&self) -> u64 {
        self.sync_count.load(Ordering::Relaxed)
    }

    /// Rotates to a new segment, returning the new segment identifier.
    pub fn rotate(&mut self) -> Result<u64> {
        self.sync()?;
        let next = self
            .segment_id
            .checked_add(1)
            .ok_or(StorageError::InvalidArgument {
                message: "WAL segment id overflow".to_owned(),
            })?;
        let (file, len) = open_segment(&self.dir, next)?;
        self.file = file;
        self.segment_id = next;
        self.bytes_written = len;
        Ok(next)
    }

    /// Rotates when the current segment exceeds its configured size.
    pub fn rotate_if_needed(&mut self) -> Result<Option<u64>> {
        if self.bytes_written >= self.max_segment_bytes {
            Ok(Some(self.rotate()?))
        } else {
            Ok(None)
        }
    }

    /// Deletes all segments with identifiers up to `max_id` (inclusive).
    pub fn delete_segments_up_to(dir: impl AsRef<Path>, max_id: u64) -> Result<usize> {
        let reader = WalReader::open(dir)?;
        let mut deleted = 0;
        for id in reader.segment_ids()? {
            if id <= max_id {
                fs::remove_file(segment_path(reader.dir(), id))?;
                deleted += 1;
            }
        }
        Ok(deleted)
    }
}

/// Reads and validates all WAL segments in a directory.
pub struct WalReader {
    dir: PathBuf,
}

impl WalReader {
    /// Opens a WAL directory, creating it when absent.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    /// WAL directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns all valid segment identifiers in ascending order.
    pub fn segment_ids(&self) -> Result<Vec<u64>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(middle) = name
                .strip_prefix("wal-")
                .and_then(|rest| rest.strip_suffix(".log"))
            {
                if let Ok(id) = middle.parse::<u64>() {
                    ids.push(id);
                }
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// Replays all segments, returning only committed transactions.
    pub fn replay(&self) -> Result<WalReplay> {
        let mut result = WalReplay::default();
        let mut pending: BTreeMap<u64, Vec<WalRecord>> = BTreeMap::new();

        for segment_id in self.segment_ids()? {
            let path = segment_path(&self.dir, segment_id);
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };

            if bytes.len() < WAL_SEGMENT_HEADER_SIZE
                || bytes[0..4] != WAL_SEGMENT_MAGIC
                || bytes[4] != WAL_FORMAT_VERSION
                || bytes[5..8].iter().any(|byte| *byte != 0)
                || read_u64_le(&bytes, 8) != segment_id
            {
                result.torn_segments.push(TornSegment {
                    segment_id,
                    valid_end: 0,
                    file_len: bytes.len() as u64,
                });
                continue;
            }

            let mut offset = WAL_SEGMENT_HEADER_SIZE;
            loop {
                let remaining = bytes.len() - offset;
                if remaining < WAL_FRAME_HEADER_SIZE + WAL_CHECKSUM_SIZE {
                    break;
                }
                let key_len = read_u32_le(&bytes, offset + 32) as usize;
                let value_len = read_u32_le(&bytes, offset + 36) as usize;
                let frame_len = match WAL_FRAME_HEADER_SIZE
                    .checked_add(key_len)
                    .and_then(|len| len.checked_add(value_len))
                    .and_then(|len| len.checked_add(WAL_CHECKSUM_SIZE))
                {
                    Some(len) => len,
                    None => break,
                };
                if remaining < frame_len {
                    break;
                }
                match decode_frame(
                    &bytes[offset..offset + frame_len],
                    segment_id,
                    offset as u64,
                ) {
                    Ok(frame) => {
                        match frame.op {
                            WalOp::Put | WalOp::Delete => {
                                pending
                                    .entry(frame.tx_id)
                                    .or_default()
                                    .push(frame.to_owned());
                            }
                            WalOp::Abort => {
                                pending.remove(&frame.tx_id);
                            }
                            WalOp::Commit => {
                                if let Some(records) = pending.remove(&frame.tx_id) {
                                    for record in records {
                                        let value = if record.op == WalOp::Put {
                                            Some(record.value)
                                        } else {
                                            None
                                        };
                                        result.committed.push(CommittedRecord {
                                            lsn: record.lsn,
                                            tx_id: record.tx_id,
                                            key: record.key,
                                            value,
                                            commit_ts: frame.commit_ts,
                                        });
                                    }
                                }
                            }
                        }
                        offset += frame_len;
                    }
                    Err(_) => {
                        // Corrupt/torn frame: stop this segment deterministically.
                        result.discarded_frames += 1;
                        break;
                    }
                }
            }
            if offset < bytes.len() {
                result.torn_segments.push(TornSegment {
                    segment_id,
                    valid_end: offset as u64,
                    file_len: bytes.len() as u64,
                });
            }
        }

        result.uncommitted_transactions = pending.len();
        result.discarded_frames += pending.values().map(Vec::len).sum::<usize>();
        Ok(result)
    }

    /// Physically truncates every torn tail reported by [`WalReader::replay`].
    ///
    /// Returns `(segment_id, new_length)` pairs for each truncation.
    pub fn truncate_torn_tails(&self, replay: &WalReplay) -> Result<Vec<(u64, u64)>> {
        let mut truncated = Vec::new();
        for torn in &replay.torn_segments {
            if torn.valid_end >= torn.file_len {
                continue;
            }
            let file = OpenOptions::new()
                .write(true)
                .open(segment_path(&self.dir, torn.segment_id))?;
            file.set_len(torn.valid_end)?;
            file.sync_all()?;
            truncated.push((torn.segment_id, torn.valid_end));
        }
        Ok(truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("takyonic-{label}-{}-{id}", std::process::id()));
        let _ = fs::create_dir_all(&path);
        path
    }

    fn cleanup(path: &Path) {
        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn frame_encode_decode_round_trip() -> Result<()> {
        let frame = WalFrame::new(7, 3, WalOp::Put, 42, b"user:1", b"value");
        let mut bytes = Vec::new();
        frame.encode_into(&mut bytes)?;
        assert_eq!(bytes.len(), frame.encoded_len()?);
        let decoded = decode_frame(&bytes, 0, WAL_SEGMENT_HEADER_SIZE as u64)?;
        assert_eq!(decoded, frame);
        assert_eq!(decoded.to_owned(), frame.to_owned());
        assert_eq!(WalOp::from_tag(WalOp::Abort.tag())?, WalOp::Abort);
        Ok(())
    }

    #[test]
    fn replay_applies_only_committed_transactions() -> Result<()> {
        let dir = temp_dir("wal-replay");
        {
            let mut writer = WalWriter::open(&dir, 0, DEFAULT_SEGMENT_BYTES)?;
            writer.append(1, WalOp::Put, 0, b"a", b"1")?;
            writer.append(2, WalOp::Put, 0, b"b", b"2")?;
            writer.append(1, WalOp::Commit, 10, b"", b"")?;
            writer.append(2, WalOp::Abort, 0, b"", b"")?;
            writer.append(3, WalOp::Put, 0, b"c", b"3")?;
            writer.sync()?;
        }
        let replay = WalReader::open(&dir)?.replay()?;
        assert_eq!(replay.committed.len(), 1);
        assert_eq!(replay.committed[0].key, b"a");
        assert_eq!(replay.committed[0].value.as_deref(), Some(&b"1"[..]));
        assert_eq!(replay.committed[0].commit_ts, 10);
        assert_eq!(replay.uncommitted_transactions, 1);
        assert!(replay.torn_segments.is_empty());
        cleanup(&dir);
        Ok(())
    }

    #[test]
    fn torn_tail_is_ignored_and_truncated() -> Result<()> {
        let dir = temp_dir("wal-torn");
        {
            let mut writer = WalWriter::open(&dir, 0, DEFAULT_SEGMENT_BYTES)?;
            writer.append(1, WalOp::Put, 0, b"k", b"v")?;
            writer.append(1, WalOp::Commit, 4, b"", b"")?;
            writer.sync()?;
        }
        let valid_len = fs::metadata(segment_path(&dir, 0))?.len();
        {
            let mut file = OpenOptions::new()
                .append(true)
                .open(segment_path(&dir, 0))?;
            file.write_all(&[0_u8; 17])?; // partial frame header
            file.sync_all()?;
        }
        let reader = WalReader::open(&dir)?;
        let replay = reader.replay()?;
        assert_eq!(replay.committed.len(), 1);
        assert_eq!(replay.torn_segments.len(), 1);
        assert_eq!(replay.torn_segments[0].valid_end, valid_len);
        let truncated = reader.truncate_torn_tails(&replay)?;
        assert_eq!(truncated, vec![(0, valid_len)]);
        assert_eq!(fs::metadata(segment_path(&dir, 0))?.len(), valid_len);
        assert!(reader.replay()?.torn_segments.is_empty());
        cleanup(&dir);
        Ok(())
    }

    #[test]
    fn corrupted_commit_frame_discards_its_transaction() -> Result<()> {
        let dir = temp_dir("wal-corrupt");
        {
            let mut writer = WalWriter::open(&dir, 0, DEFAULT_SEGMENT_BYTES)?;
            writer.append(1, WalOp::Put, 0, b"a", b"1")?;
            writer.append(1, WalOp::Commit, 5, b"", b"")?;
            writer.sync()?;
        }
        let path = segment_path(&dir, 0);
        let mut bytes = fs::read(&path)?;
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF; // corrupt commit checksum
        fs::write(&path, &bytes)?;
        let replay = WalReader::open(&dir)?.replay()?;
        assert!(replay.committed.is_empty());
        assert_eq!(replay.discarded_frames, 2); // pending put + corrupt commit
        assert_eq!(replay.torn_segments.len(), 1);
        cleanup(&dir);
        Ok(())
    }

    #[test]
    fn segmented_writer_and_rotation_preserve_order() -> Result<()> {
        let dir = temp_dir("wal-segments");
        {
            let mut writer = WalWriter::open(&dir, 0, WAL_SEGMENT_HEADER_SIZE as u64 + 64)?;
            for index in 0..10_u64 {
                writer.append(1, WalOp::Put, 0, &index.to_be_bytes(), b"v")?;
                writer.rotate_if_needed()?;
            }
            writer.append(1, WalOp::Commit, 99, b"", b"")?;
            writer.sync()?;
            assert!(writer.segment_id() >= 1);
        }
        let reader = WalReader::open(&dir)?;
        assert!(reader.segment_ids()?.len() >= 2);
        let replay = reader.replay()?;
        assert_eq!(replay.committed.len(), 10);
        assert_eq!(replay.committed[0].key, 0_u64.to_be_bytes());
        assert_eq!(replay.committed[9].key, 9_u64.to_be_bytes());
        assert_eq!(replay.committed[9].commit_ts, 99);
        let deleted = WalWriter::delete_segments_up_to(&dir, 0)?;
        assert!(deleted >= 1);
        // Deleting a segment is only safe once its records are flushed to an
        // SSTable; here those two puts simply disappear from the replay.
        assert!(reader.replay()?.committed.len() <= 10);
        cleanup(&dir);
        Ok(())
    }

    #[test]
    fn synthetic_delay_is_deterministic() {
        let mut delay = SyntheticDelay::new(2);
        delay.on_append(40);
        delay.on_sync();
        assert_eq!(delay.ticks(), 2);
        let mut no_delay = NoDelay;
        no_delay.on_append(1);
        no_delay.on_sync();
    }
}
