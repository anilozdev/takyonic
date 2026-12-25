//! Order-preserving scalar key encoding and persistent secondary indexes.

use takyonic_core::{RecordId, TableId, Value};
use takyonic_storage::Transaction;

use crate::error::{IndexError, Result};

/// Encode tag for SQL NULL (sorts first).
pub const TAG_NULL: u8 = 0x00;
/// Encode tag for booleans.
pub const TAG_BOOL: u8 = 0x01;
/// Encode tag for signed 64-bit integers.
pub const TAG_INT64: u8 = 0x02;
/// Encode tag for IEEE-754 doubles.
pub const TAG_FLOAT64: u8 = 0x03;
/// Encode tag for UTF-8 strings.
pub const TAG_STRING: u8 = 0x04;
/// Encode tag for timestamps.
pub const TAG_TIMESTAMP: u8 = 0x05;
/// Encode tag for direct record links.
pub const TAG_RECORD_ID: u8 = 0x06;
/// Encode tag for opaque bytes.
pub const TAG_BYTES: u8 = 0x07;
/// Encode tag for fixed-precision decimals.
pub const TAG_DECIMAL: u8 = 0x08;

/// Root prefix of all secondary index entries.
pub const SECONDARY_PREFIX: &[u8] = b"_idx/sec/";
/// Catalog prefix of persisted index definitions.
pub const INDEX_CATALOG_PREFIX: &[u8] = b"_sys/catalog/index/";
/// Index metadata magic bytes (`"QTIX"`).
pub const INDEX_MAGIC: [u8; 4] = *b"QTIX";
/// Index metadata format version.
pub const INDEX_VERSION: u8 = 1;

const SIGN_MASK: u64 = 0x8000_0000_0000_0000;
const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;

fn flip_u64(value: u64) -> u64 {
    value ^ SIGN_MASK
}

/// Canonicalises a float so that byte order matches numeric order.
fn float_bits(value: f64) -> u64 {
    let bits = if value.is_nan() {
        CANONICAL_NAN
    } else {
        value.to_bits()
    };
    if bits & SIGN_MASK != 0 {
        !bits
    } else {
        bits ^ SIGN_MASK
    }
}

fn unflip_float(bits: u64) -> f64 {
    let restored = if bits & SIGN_MASK != 0 {
        bits ^ SIGN_MASK
    } else {
        !bits
    };
    if restored == CANONICAL_NAN {
        f64::NAN
    } else {
        f64::from_bits(restored)
    }
}

fn push_escaped(out: &mut Vec<u8>, bytes: &[u8]) {
    for byte in bytes {
        if *byte == 0 {
            out.push(0);
            out.push(0xFF);
        } else {
            out.push(*byte);
        }
    }
    out.extend_from_slice(&[0, 0]);
}

fn read_escaped(bytes: &[u8], cursor: &mut usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let byte = *bytes.get(*cursor).ok_or_else(|| IndexError::Corrupt {
            message: "unterminated encoded string".to_owned(),
        })?;
        *cursor += 1;
        if byte == 0 {
            let next = *bytes.get(*cursor).ok_or_else(|| IndexError::Corrupt {
                message: "unterminated encoded string".to_owned(),
            })?;
            *cursor += 1;
            if next == 0 {
                return Ok(out);
            }
            if next != 0xFF {
                return Err(IndexError::Corrupt {
                    message: "invalid string escape".to_owned(),
                });
            }
            out.push(0);
        } else {
            out.push(byte);
        }
    }
}

fn take<const N: usize>(bytes: &[u8], cursor: &mut usize) -> Result<[u8; N]> {
    let end = cursor.checked_add(N).ok_or_else(|| IndexError::Corrupt {
        message: "index length overflow".to_owned(),
    })?;
    let slice = bytes.get(*cursor..end).ok_or_else(|| IndexError::Corrupt {
        message: "truncated index value".to_owned(),
    })?;
    let mut out = [0_u8; N];
    out.copy_from_slice(slice);
    *cursor = end;
    Ok(out)
}

/// Encodes one scalar into order-preserving bytes.
pub fn encode_value(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Null => out.push(TAG_NULL),
        Value::Bool(value) => {
            out.push(TAG_BOOL);
            out.push(u8::from(*value));
        }
        Value::Int64(value) => {
            out.push(TAG_INT64);
            out.extend_from_slice(&flip_u64(*value as u64).to_be_bytes());
        }
        Value::Float64(value) => {
            out.push(TAG_FLOAT64);
            out.extend_from_slice(&float_bits(*value).to_be_bytes());
        }
        Value::String(value) => {
            out.push(TAG_STRING);
            push_escaped(out, value.as_bytes());
        }
        Value::Timestamp(value) => {
            out.push(TAG_TIMESTAMP);
            out.extend_from_slice(&flip_u64(value.as_nanos() as u64).to_be_bytes());
        }
        Value::RecordId(value) => {
            out.push(TAG_RECORD_ID);
            let key = value.key_bytes();
            let key_len = u32::try_from(key.len()).map_err(|_| IndexError::InvalidArgument {
                message: "record key too long".to_owned(),
            })?;
            out.extend_from_slice(&value.table_id().as_u32().to_be_bytes());
            out.extend_from_slice(&key_len.to_be_bytes());
            out.extend_from_slice(key);
        }
        Value::Bytes(value) => {
            out.push(TAG_BYTES);
            push_escaped(out, value);
        }
        Value::Decimal(value) => {
            out.push(TAG_DECIMAL);
            out.extend_from_slice(&flip_u64(value.mantissa() as u64).to_be_bytes());
            out.push(value.scale());
        }
        other => {
            return Err(IndexError::InvalidArgument {
                message: format!("unsupported index key type {other:?}"),
            })
        }
    }
    Ok(())
}

/// Encodes a tuple of scalar values as a composite index key prefix.
pub fn encode_key(values: &[Value]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for value in values {
        encode_value(value, &mut out)?;
    }
    Ok(out)
}

/// Decodes one value from order-preserving bytes (round-trip support).
pub fn decode_value(bytes: &[u8], cursor: &mut usize) -> Result<Value> {
    let tag = *bytes.get(*cursor).ok_or_else(|| IndexError::Corrupt {
        message: "empty encoded value".to_owned(),
    })?;
    *cursor += 1;
    Ok(match tag {
        TAG_NULL => Value::Null,
        TAG_BOOL => Value::Bool(take::<1>(bytes, cursor)?[0] != 0),
        TAG_INT64 => Value::Int64(flip_u64(u64::from_be_bytes(take::<8>(bytes, cursor)?)) as i64),
        TAG_FLOAT64 => Value::Float64(unflip_float(u64::from_be_bytes(take::<8>(bytes, cursor)?))),
        TAG_STRING => Value::String(String::from_utf8(read_escaped(bytes, cursor)?).map_err(
            |_| IndexError::Corrupt {
                message: "encoded string is not UTF-8".to_owned(),
            },
        )?),
        TAG_TIMESTAMP => takyonic_core::Timestamp::from_nanos(flip_u64(u64::from_be_bytes(
            take::<8>(bytes, cursor)?,
        )) as i64)
        .into(),
        TAG_RECORD_ID => {
            let table = u32::from_be_bytes(take::<4>(bytes, cursor)?);
            let len = u32::from_be_bytes(take::<4>(bytes, cursor)?) as usize;
            let key = bytes
                .get(*cursor..*cursor + len)
                .ok_or_else(|| IndexError::Corrupt {
                    message: "truncated record id".to_owned(),
                })?
                .to_vec();
            *cursor += len;
            Value::RecordId(RecordId::new(TableId::new(table), key))
        }
        TAG_BYTES => Value::Bytes(read_escaped(bytes, cursor)?),
        TAG_DECIMAL => {
            let mantissa = flip_u64(u64::from_be_bytes(take::<8>(bytes, cursor)?)) as i128;
            let scale = take::<1>(bytes, cursor)?[0];
            Value::Decimal(takyonic_core::Decimal::new(mantissa, scale)?)
        }
        other => {
            return Err(IndexError::Corrupt {
                message: format!("unknown index tag {other:#04x}"),
            })
        }
    })
}

/// Decodes a hex storage-key segment back into bytes.
pub fn decode_hex(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() % 2 != 0 {
        return Err(IndexError::Corrupt {
            message: "odd hex segment".into(),
        });
    }
    let nibble = |byte: u8| -> Result<u8> {
        match byte {
            b'0'..=b'9' => Ok(byte - b'0'),
            b'a'..=b'f' => Ok(byte - b'a' + 10),
            b'A'..=b'F' => Ok(byte - b'A' + 10),
            _ => Err(IndexError::Corrupt {
                message: "invalid hex digit".into(),
            }),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Ok(out)
}

/// Hex-encodes bytes into stable ASCII storage-key segments.
#[must_use]
pub fn hex(bytes: &[u8]) -> Vec<u8> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize]);
        out.push(DIGITS[(byte & 0x0F) as usize]);
    }
    out
}

/// Smallest byte string strictly greater than every string starting with `prefix`.
fn successor(prefix: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    for byte in out.iter_mut().rev() {
        if *byte != 0xFF {
            *byte += 1;
            return out;
        }
    }
    out.push(0);
    out
}

/// Persistent index definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexMeta {
    /// Owning table id.
    pub table_id: TableId,
    /// Locally unique index id.
    pub index_id: u32,
    /// Index name.
    pub name: String,
    /// Indexed columns in tuple order.
    pub columns: Vec<String>,
    /// Whether duplicate tuples are rejected.
    pub unique: bool,
}

impl IndexMeta {
    /// Serialises index metadata.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = INDEX_MAGIC.to_vec();
        out.push(INDEX_VERSION);
        out.push(u8::from(self.unique));
        out.extend_from_slice(&self.table_id.as_u32().to_le_bytes());
        out.extend_from_slice(&self.index_id.to_le_bytes());
        let name = self.name.as_bytes();
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&(self.columns.len() as u32).to_le_bytes());
        for column in &self.columns {
            out.extend_from_slice(&(column.len() as u32).to_le_bytes());
            out.extend_from_slice(column.as_bytes());
        }
        Ok(out)
    }

    /// Decodes index metadata.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 15 || bytes[0..4] != INDEX_MAGIC {
            return Err(IndexError::Corrupt {
                message: "bad index magic".into(),
            });
        }
        if bytes[4] != INDEX_VERSION {
            return Err(IndexError::Corrupt {
                message: "bad index version".into(),
            });
        }
        let unique = bytes[5] != 0;
        let table_id = TableId::new(u32::from_le_bytes(take::<4>(bytes, &mut 6)?));
        let index_id = u32::from_le_bytes(take::<4>(bytes, &mut 10)?);
        let mut cursor = 14;
        let name_len = u32::from_le_bytes(take::<4>(bytes, &mut cursor)?) as usize;
        let name = String::from_utf8(
            bytes
                .get(cursor..cursor + name_len)
                .ok_or_else(|| IndexError::Corrupt {
                    message: "truncated index name".into(),
                })?
                .to_vec(),
        )
        .map_err(|_| IndexError::Corrupt {
            message: "invalid index name".into(),
        })?;
        cursor += name_len;
        let count = u32::from_le_bytes(take::<4>(bytes, &mut cursor)?) as usize;
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            let len = u32::from_le_bytes(take::<4>(bytes, &mut cursor)?) as usize;
            let column = String::from_utf8(
                bytes
                    .get(cursor..cursor + len)
                    .ok_or_else(|| IndexError::Corrupt {
                        message: "truncated column".into(),
                    })?
                    .to_vec(),
            )
            .map_err(|_| IndexError::Corrupt {
                message: "invalid column".into(),
            })?;
            cursor += len;
            columns.push(column);
        }
        if cursor != bytes.len() {
            return Err(IndexError::Corrupt {
                message: "trailing index bytes".into(),
            });
        }
        Ok(Self {
            table_id,
            index_id,
            name,
            columns,
            unique,
        })
    }
}

/// Ordered secondary index backed by MVCC storage keys.
#[derive(Clone, Debug)]
pub struct SecondaryIndex {
    meta: IndexMeta,
    prefix: Vec<u8>,
}

impl SecondaryIndex {
    /// Creates an index accessor for `meta`.
    #[must_use]
    pub fn new(meta: IndexMeta) -> Self {
        let mut prefix = SECONDARY_PREFIX.to_vec();
        prefix.extend_from_slice(&meta.table_id.as_u32().to_be_bytes());
        prefix.push(b'/');
        prefix.extend_from_slice(&meta.index_id.to_be_bytes());
        prefix.push(b'/');
        Self { meta, prefix }
    }

    /// Index metadata.
    #[must_use]
    pub const fn meta(&self) -> &IndexMeta {
        &self.meta
    }

    /// Storage key prefix of this index.
    #[must_use]
    pub fn key_prefix(&self) -> &[u8] {
        &self.prefix
    }

    fn entry_key(&self, tuple: &[u8], record_key: &[u8]) -> Vec<u8> {
        let mut key = self.prefix.clone();
        key.extend_from_slice(tuple);
        key.push(b'/');
        key.extend_from_slice(&hex(record_key));
        key
    }

    fn tuple_prefix(&self, values: &[Value]) -> Result<Vec<u8>> {
        let mut key = self.prefix.clone();
        key.extend_from_slice(&encode_key(values)?);
        Ok(key)
    }

    /// Inserts or replaces one index entry, atomically enforcing UNIQUE.
    pub fn put(&self, tx: &mut Transaction, tuple: &[Value], record_key: &[u8]) -> Result<()> {
        let encoded = encode_key(tuple)?;
        // PostgreSQL UNIQUE defaults to NULLS DISTINCT: a NULL in any indexed
        // column means the tuple does not collide with another row.
        let tuple_has_null = tuple.iter().any(Value::is_null);
        if self.meta.unique && !tuple_has_null {
            let prefix = self.tuple_prefix(tuple)?;
            for entry in tx.prefix_scan(&prefix, usize::MAX)? {
                if entry.value.as_deref() != Some(record_key) {
                    return Err(IndexError::UniqueConflict {
                        index: self.meta.name.clone(),
                        tuple: encoded,
                    });
                }
            }
        }
        tx.put(self.entry_key(&encoded, record_key), record_key.to_vec())?;
        Ok(())
    }

    /// Removes one index entry.
    pub fn delete(&self, tx: &mut Transaction, tuple: &[Value], record_key: &[u8]) -> Result<()> {
        let encoded = encode_key(tuple)?;
        tx.delete(self.entry_key(&encoded, record_key))?;
        Ok(())
    }

    /// Exact lookup returning all record keys for `tuple`.
    pub fn get(&self, tx: &Transaction, tuple: &[Value]) -> Result<Vec<Vec<u8>>> {
        let prefix = self.tuple_prefix(tuple)?;
        Ok(tx
            .prefix_scan(&prefix, usize::MAX)?
            .into_iter()
            .filter_map(|entry| entry.value)
            .collect())
    }

    /// Composite prefix scan over the leading tuple components.
    pub fn prefix_scan(
        &self,
        tx: &Transaction,
        prefix_values: &[Value],
        limit: usize,
    ) -> Result<Vec<Vec<u8>>> {
        let start = self.tuple_prefix(prefix_values)?;
        let end = successor(&start);
        Ok(tx
            .range_scan(&start, &end, limit)?
            .into_iter()
            .filter_map(|entry| entry.value)
            .collect())
    }

    /// Scans visible index entries and decodes the indexed tuple directly from
    /// each sort-preserving key, without reading the primary row.
    pub fn scan_tuples(
        &self,
        tx: &Transaction,
        low: Option<&[Value]>,
        high: Option<&[Value]>,
        include_high: bool,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<Value>)>> {
        let start = match low {
            Some(values) => self.tuple_prefix(values)?,
            None => self.prefix.clone(),
        };
        let mut end = match high {
            Some(values) => self.tuple_prefix(values)?,
            None => successor(&self.prefix),
        };
        if include_high && high.is_some() {
            end = successor(&end);
        }
        let mut out = Vec::new();
        for entry in tx.range_scan(&start, &end, limit)? {
            let Some(key) = entry.key.get(self.prefix.len()..) else {
                continue;
            };
            let Some(split) = key.iter().rposition(|byte| *byte == b'/') else {
                continue;
            };
            let mut cursor = 0;
            let mut tuple = Vec::with_capacity(self.meta.columns.len());
            for _ in 0..self.meta.columns.len() {
                tuple.push(decode_value(&key[..split], &mut cursor)?);
            }
            out.push((decode_hex(&key[split + 1..])?, tuple));
        }
        Ok(out)
    }

    /// Bounded scan; `low`/`high` are leading tuple prefixes (empty = unbounded).
    pub fn range_scan(
        &self,
        tx: &Transaction,
        low: Option<&[Value]>,
        high: Option<&[Value]>,
        include_high: bool,
        limit: usize,
    ) -> Result<Vec<Vec<u8>>> {
        let start = match low {
            Some(values) => self.tuple_prefix(values)?,
            None => self.prefix.clone(),
        };
        let mut end = match high {
            Some(values) => self.tuple_prefix(values)?,
            None => successor(&self.prefix),
        };
        if include_high && high.is_some() {
            end = successor(&end);
        }
        Ok(tx
            .range_scan(&start, &end, limit)?
            .into_iter()
            .filter_map(|entry| entry.value)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use takyonic_storage::StorageEngine;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp() -> Result<PathBuf> {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("takyonic-sec-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    #[test]
    fn scalar_encoding_is_order_preserving_and_round_trips() -> Result<()> {
        let mut negatives = Vec::new();
        for value in [-100_i64, -1, 0, 1, 100] {
            negatives.push(encode_key(&[Value::Int64(value)])?);
        }
        for pair in negatives.windows(2) {
            assert!(pair[0] < pair[1]);
        }
        let floats = [
            f64::NEG_INFINITY,
            -100.0,
            -0.0,
            0.0,
            1.5,
            f64::INFINITY,
            f64::NAN,
        ];
        let encoded: Vec<Vec<u8>> = floats
            .iter()
            .map(|v| encode_key(&[Value::Float64(*v)]))
            .collect::<Result<_>>()?;
        for pair in encoded.windows(2) {
            assert!(pair[0] < pair[1], "float order violated: {pair:?}");
        }
        for value in floats {
            let bytes = encode_key(&[Value::Float64(value)])?;
            let mut cursor = 0;
            let decoded = decode_value(&bytes, &mut cursor)?;
            assert_eq!(cursor, bytes.len());
            match decoded {
                Value::Float64(decoded) => {
                    if value.is_nan() {
                        assert!(decoded.is_nan());
                    } else {
                        assert_eq!(decoded.to_bits(), value.to_bits());
                    }
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        let strings: Vec<Vec<u8>> = ["", "a", "a\0b", "aa", "b"]
            .iter()
            .map(|s| encode_key(&[Value::String((*s).to_owned())]))
            .collect::<Result<_>>()?;
        for pair in strings.windows(2) {
            assert!(pair[0] < pair[1]);
        }
        let record = Value::RecordId(RecordId::new(TableId::new(3), b"alice"));
        let bytes = encode_key(std::slice::from_ref(&record))?;
        let mut cursor = 0;
        assert_eq!(decode_value(&bytes, &mut cursor)?, record);
        Ok(())
    }

    #[test]
    fn secondary_index_unique_range_and_prefix_scans() -> Result<()> {
        let dir = temp()?;
        let engine = StorageEngine::open(&dir)?;
        let meta = IndexMeta {
            table_id: TableId::new(7),
            index_id: 1,
            name: "ix_age".to_owned(),
            columns: vec!["age".to_owned(), "city".to_owned()],
            unique: true,
        };
        let index = SecondaryIndex::new(meta.clone());
        let bytes = meta.to_bytes()?;
        assert_eq!(IndexMeta::from_bytes(&bytes)?, meta);

        {
            let mut tx = engine.begin_read_write();
            index.put(
                &mut tx,
                &[Value::Int64(30), Value::String("NY".into())],
                b"a",
            )?;
            index.put(
                &mut tx,
                &[Value::Int64(40), Value::String("LA".into())],
                b"b",
            )?;
            let duplicate = index.put(
                &mut tx,
                &[Value::Int64(30), Value::String("NY".into())],
                b"c",
            );
            assert!(matches!(duplicate, Err(IndexError::UniqueConflict { .. })));
            // PostgreSQL UNIQUE treats NULL as distinct, including a NULL in
            // any composite component.
            index.put(&mut tx, &[Value::Null, Value::String("ZZ".into())], b"n1")?;
            index.put(&mut tx, &[Value::Null, Value::String("ZZ".into())], b"n2")?;
            index.put(&mut tx, &[Value::Int64(50), Value::Null], b"n3")?;
            index.put(&mut tx, &[Value::Int64(50), Value::Null], b"n4")?;
            tx.commit()?;
        }
        let tx = engine.begin_read_only();
        assert_eq!(
            index.get(&tx, &[Value::Int64(30), Value::String("NY".into())])?,
            vec![b"a".to_vec()]
        );
        let range = index.range_scan(
            &tx,
            Some(&[Value::Int64(30)]),
            Some(&[Value::Int64(40)]),
            false,
            10,
        )?;
        assert_eq!(range, vec![b"a".to_vec()]);
        let prefix = index.prefix_scan(&tx, &[Value::Int64(40)], 10)?;
        assert_eq!(prefix, vec![b"b".to_vec()]);
        tx.rollback()?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
