//! Structured error types for the TakyonKV storage engine.

use std::error::Error;
use std::fmt;

use takyonic_core::TakyonicError;

/// Result alias used across `takyonic-storage`.
pub type Result<T> = std::result::Result<T, StorageError>;

/// All failures produced by the storage engine, WAL, and SSTable codecs.
#[derive(Debug)]
#[non_exhaustive]
pub enum StorageError {
    /// A standard I/O operation failed.
    Io(std::io::Error),
    /// A wrapped [`TakyonicError`] from the core record codec.
    Core(TakyonicError),
    /// A size computation overflowed the platform or format limits.
    Overflow,
    /// A caller supplied an invalid argument.
    InvalidArgument {
        /// Human-readable explanation.
        message: String,
    },
    /// A WAL segment does not start with the expected magic bytes.
    InvalidWalMagic {
        /// Bytes found in the file.
        found: [u8; 4],
    },
    /// A WAL segment uses an unsupported format version.
    UnsupportedWalVersion {
        /// Version byte found in the file.
        version: u8,
    },
    /// A WAL frame is structurally invalid or truncated.
    CorruptWalFrame {
        /// Segment identifier.
        segment_id: u64,
        /// Byte offset of the frame within the segment.
        offset: u64,
        /// Reason the frame was rejected.
        reason: String,
    },
    /// A WAL frame's CRC32 does not match its payload.
    WalChecksumMismatch {
        /// Segment identifier.
        segment_id: u64,
        /// Byte offset of the frame within the segment.
        offset: u64,
        /// Checksum stored in the frame.
        expected: u32,
        /// Checksum computed from the frame bytes.
        actual: u32,
    },
    /// A frame carries an unknown operation tag.
    InvalidWalOpTag {
        /// Unrecognised tag byte.
        tag: u8,
    },
    /// An SSTable does not start with the expected magic bytes.
    InvalidSsTableMagic {
        /// Bytes found in the file.
        found: [u8; 8],
    },
    /// An SSTable uses an unsupported format version.
    UnsupportedSsTableVersion {
        /// Version byte found in the file.
        version: u8,
    },
    /// An SSTable file is structurally invalid.
    CorruptSsTable {
        /// Path of the offending file.
        path: String,
        /// Reason the file was rejected.
        reason: String,
    },
    /// A data block inside an SSTable is structurally invalid.
    CorruptBlock {
        /// Zero-based block index.
        index: usize,
        /// Reason the block was rejected.
        reason: String,
    },
    /// A compressed block frame or token stream is malformed or adversarial.
    Corruption {
        /// Human-readable reason the bytes were rejected.
        reason: String,
    },
    /// First-committer-wins conflict: the key changed after the snapshot.
    WriteConflict {
        /// Conflicting user key.
        key: Vec<u8>,
        /// Snapshot timestamp used by the transaction.
        snapshot_ts: u64,
        /// Latest committed timestamp for the key.
        current_ts: u64,
    },
    /// A transaction identifier is unknown or already finished.
    TransactionNotFound {
        /// Offending transaction identifier.
        tx_id: u64,
    },
    /// An operation is illegal for the transaction's state or kind.
    InvalidTransactionState {
        /// Human-readable explanation.
        message: String,
    },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Core(err) => write!(f, "core error: {err}"),
            Self::Overflow => write!(f, "storage size computation overflowed"),
            Self::InvalidArgument { message } => write!(f, "invalid argument: {message}"),
            Self::InvalidWalMagic { found } => {
                write!(f, "invalid WAL segment magic: {found:?}")
            }
            Self::UnsupportedWalVersion { version } => {
                write!(f, "unsupported WAL format version {version}")
            }
            Self::CorruptWalFrame {
                segment_id,
                offset,
                reason,
            } => write!(
                f,
                "corrupt WAL frame in segment {segment_id} at offset {offset}: {reason}"
            ),
            Self::WalChecksumMismatch {
                segment_id,
                offset,
                expected,
                actual,
            } => write!(
                f,
                "WAL checksum mismatch in segment {segment_id} at offset {offset}: expected {expected:#010x}, got {actual:#010x}"
            ),
            Self::InvalidWalOpTag { tag } => write!(f, "unknown WAL operation tag 0x{tag:02X}"),
            Self::InvalidSsTableMagic { found } => {
                write!(f, "invalid SSTable magic: {found:?}")
            }
            Self::UnsupportedSsTableVersion { version } => {
                write!(f, "unsupported SSTable format version {version}")
            }
            Self::CorruptSsTable { path, reason } => {
                write!(f, "corrupt SSTable '{path}': {reason}")
            }
            Self::CorruptBlock { index, reason } => {
                write!(f, "corrupt SSTable block {index}: {reason}")
            }
            Self::Corruption { reason } => write!(f, "corrupt compressed block: {reason}"),
            Self::WriteConflict {
                key,
                snapshot_ts,
                current_ts,
            } => write!(
                f,
                "write-write conflict on key {:?}: snapshot {snapshot_ts}, current {current_ts}",
                String::from_utf8_lossy(key)
            ),
            Self::TransactionNotFound { tx_id } => write!(f, "unknown transaction {tx_id}"),
            Self::InvalidTransactionState { message } => {
                write!(f, "invalid transaction state: {message}")
            }
        }
    }
}

impl Error for StorageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Core(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for StorageError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<TakyonicError> for StorageError {
    fn from(err: TakyonicError) -> Self {
        Self::Core(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_sources() {
        let err = StorageError::WriteConflict {
            key: b"k".to_vec(),
            snapshot_ts: 5,
            current_ts: 9,
        };
        assert!(err.to_string().contains("write-write conflict"));
        assert!(err.source().is_none());

        let io = StorageError::from(std::io::Error::other("boom"));
        assert!(io.to_string().contains("boom"));
        assert!(io.source().is_some());

        let core = StorageError::from(TakyonicError::Overflow);
        assert!(core.to_string().contains("core error"));
        assert!(core.source().is_some());
    }
}
