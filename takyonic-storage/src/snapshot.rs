//! Framed, CRC32-verified state-machine snapshot format.

use crate::crc32::crc32;
use crate::error::{Result, StorageError};

/// Snapshot magic bytes (`"TKSNAPV1"`).
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"TKSNAPV1";
/// Snapshot format version.
pub const SNAPSHOT_VERSION: u8 = 1;

/// A consistent point-in-time image of all live storage keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotData {
    /// MVCC timestamp this image represents.
    pub read_ts: u64,
    /// Live key/value pairs sorted by key (includes `_sys/` and `_idx/` keys).
    pub entries: Vec<(Vec<u8>, Vec<u8>)>,
}

impl SnapshotData {
    /// Serialises as
    /// `[magic][version][read_ts u64 LE][count u32 LE]
    ///  [key_len u32][key][value_len u32][value]...][CRC32 u32 LE]`.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = SNAPSHOT_MAGIC.to_vec();
        out.push(SNAPSHOT_VERSION);
        out.extend_from_slice(&self.read_ts.to_le_bytes());
        let count =
            u32::try_from(self.entries.len()).map_err(|_| StorageError::InvalidArgument {
                message: "too many snapshot entries".to_owned(),
            })?;
        out.extend_from_slice(&count.to_le_bytes());
        for (key, value) in &self.entries {
            let key_len = u32::try_from(key.len()).map_err(|_| StorageError::InvalidArgument {
                message: "snapshot key too long".into(),
            })?;
            let value_len =
                u32::try_from(value.len()).map_err(|_| StorageError::InvalidArgument {
                    message: "snapshot value too long".into(),
                })?;
            out.extend_from_slice(&key_len.to_le_bytes());
            out.extend_from_slice(key);
            out.extend_from_slice(&value_len.to_le_bytes());
            out.extend_from_slice(value);
        }
        out.extend_from_slice(&crc32(&out).to_le_bytes());
        Ok(out)
    }

    /// Decodes and validates a snapshot image.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 25 || bytes[0..8] != SNAPSHOT_MAGIC || bytes[8] != SNAPSHOT_VERSION {
            return Err(StorageError::InvalidArgument {
                message: "invalid snapshot header".to_owned(),
            });
        }
        let checksum_at = bytes.len() - 4;
        let expected = u32::from_le_bytes([
            bytes[checksum_at],
            bytes[checksum_at + 1],
            bytes[checksum_at + 2],
            bytes[checksum_at + 3],
        ]);
        if crc32(&bytes[..checksum_at]) != expected {
            return Err(StorageError::InvalidArgument {
                message: "snapshot CRC32 mismatch".to_owned(),
            });
        }
        let read_ts = u64::from_le_bytes([
            bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15], bytes[16],
        ]);
        let count = u32::from_le_bytes([bytes[17], bytes[18], bytes[19], bytes[20]]) as usize;
        let mut cursor = 21;
        // Each entry needs at least two u32 length prefixes. Cap the declared
        // count against the remaining image *before* reserving heap capacity,
        // so a mutated count cannot trigger a multi-gigabyte allocation.
        let max_entries = checksum_at
            .checked_sub(cursor)
            .map_or(0, |remaining| remaining / (2 * 4));
        if count > max_entries {
            return Err(StorageError::InvalidArgument {
                message: "snapshot entry count exceeds remaining bytes".to_owned(),
            });
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let key_len = take_u32(bytes, &mut cursor)? as usize;
            let key = take(bytes, &mut cursor, key_len)?.to_vec();
            let value_len = take_u32(bytes, &mut cursor)? as usize;
            let value = take(bytes, &mut cursor, value_len)?.to_vec();
            entries.push((key, value));
        }
        if cursor != checksum_at {
            return Err(StorageError::InvalidArgument {
                message: "trailing bytes in snapshot".to_owned(),
            });
        }
        Ok(Self { read_ts, entries })
    }
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32> {
    let slice = take(bytes, cursor, 4)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn take<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| StorageError::InvalidArgument {
            message: "snapshot length overflow".into(),
        })?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| StorageError::InvalidArgument {
            message: "truncated snapshot".into(),
        })?;
    *cursor = end;
    Ok(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_round_trip_and_corruption() -> Result<()> {
        let snapshot = SnapshotData {
            read_ts: 42,
            entries: vec![
                (b"_sys/catalog/x".to_vec(), b"meta".to_vec()),
                (b"key".to_vec(), vec![]),
            ],
        };
        let bytes = snapshot.to_bytes()?;
        assert_eq!(SnapshotData::from_bytes(&bytes)?, snapshot);
        let mut bad = bytes.clone();
        bad[30] ^= 0xFF;
        assert!(SnapshotData::from_bytes(&bad).is_err());
        assert!(SnapshotData::from_bytes(&bytes[..10]).is_err());
        Ok(())
    }
}
