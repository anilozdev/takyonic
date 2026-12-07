//! Compact CRC32-verified binary framing protocol for Takyon TCP clients.
//!
//! ```text
//! +--------+---------+--------+------------+-------------+---------+---------+
//! | MAGIC  | VERSION | TYPE   | REQUEST_ID | PAYLOAD_LEN | PAYLOAD | CRC32   |
//! | 4 B    | 1 B     | 1 B    | u64 LE     | u32 LE      | var     | u32 LE  |
//! +--------+---------+--------+------------+-------------+---------+---------+
//! ```
//!
//! The checksum covers every byte from the start of the frame through the end
//! of the payload (the CRC field itself excluded).

use takyonic_query::{Decimal, RecordId, TableId, Timestamp, Value};

use crate::error::{NetError, Result};

/// Wire magic bytes (`"TKYN"`).
pub const WIRE_MAGIC: [u8; 4] = *b"TKYN";
/// Wire format version.
pub const WIRE_VERSION: u8 = 1;
/// Fixed header size in bytes.
pub const HEADER_SIZE: usize = 18;
/// Maximum accepted payload size (16 MiB).
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
/// Maximum TKYN frame size including header and CRC32 trailer.
pub const MAX_TKYN_FRAME_BYTES: usize = HEADER_SIZE + MAX_PAYLOAD + 4;

const CRC_POLYNOMIAL: u32 = 0xEDB8_8320;

/// Validates a declared element count against the bytes that remain before
/// reserving any heap capacity. Each element of kind `what` needs at least
/// `min_bytes` bytes on the wire.
fn bounded_count(
    bytes: &[u8],
    cursor: usize,
    count: usize,
    min_bytes: usize,
    what: &str,
) -> Result<usize> {
    let remaining = bytes.len().saturating_sub(cursor);
    let allowed = remaining / min_bytes.max(1);
    if count > allowed {
        return Err(NetError::Protocol {
            message: format!("{what} count {count} exceeds remaining {remaining} bytes"),
        });
    }
    Ok(count)
}

/// Pure-Rust IEEE 802.3 CRC32 (reflected polynomial).
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut state = !0_u32;
    for byte in bytes {
        state ^= u32::from(*byte);
        for _ in 0..8 {
            state = if state & 1 != 0 {
                (state >> 1) ^ CRC_POLYNOMIAL
            } else {
                state >> 1
            };
        }
    }
    !state
}

/// Message kinds carried by the framing protocol.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MessageType {
    /// Initial capability negotiation.
    Handshake,
    /// Read-only query request.
    Query,
    /// Read/write statement request.
    Execute,
    /// Liveness probe.
    Ping,
    /// Successful result set or status response.
    ResultSet,
    /// Structured error response.
    Error,
    /// Graceful connection close.
    Close,
}

impl MessageType {
    /// On-disk tag byte.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Handshake => 1,
            Self::Query => 2,
            Self::Execute => 3,
            Self::Ping => 4,
            Self::ResultSet => 5,
            Self::Error => 6,
            Self::Close => 7,
        }
    }

    /// Decodes a tag byte.
    pub fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            1 => Ok(Self::Handshake),
            2 => Ok(Self::Query),
            3 => Ok(Self::Execute),
            4 => Ok(Self::Ping),
            5 => Ok(Self::ResultSet),
            6 => Ok(Self::Error),
            7 => Ok(Self::Close),
            other => Err(NetError::Protocol {
                message: format!("unknown message type {other}"),
            }),
        }
    }
}

/// A decoded frame borrowing its payload from the input buffer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    /// Message kind.
    pub kind: MessageType,
    /// Client-chosen request identifier echoed in responses.
    pub request_id: u64,
    /// Frame payload.
    pub payload: &'a [u8],
}

impl Frame<'_> {
    /// Encodes a frame into a freshly allocated buffer.
    pub fn encode(kind: MessageType, request_id: u64, payload: &[u8]) -> Result<Vec<u8>> {
        if payload.len() > MAX_PAYLOAD {
            return Err(NetError::Protocol {
                message: "payload exceeds protocol limit".to_owned(),
            });
        }
        let len = u32::try_from(payload.len()).map_err(|_| NetError::Protocol {
            message: "payload too long".into(),
        })?;
        let mut out = Vec::with_capacity(HEADER_SIZE + payload.len() + 4);
        out.extend_from_slice(&WIRE_MAGIC);
        out.push(WIRE_VERSION);
        out.push(kind.tag());
        out.extend_from_slice(&request_id.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(payload);
        let checksum = crc32(&out);
        out.extend_from_slice(&checksum.to_le_bytes());
        Ok(out)
    }

    /// Validates and decodes one complete frame.
    pub fn decode(bytes: &[u8]) -> Result<Frame<'_>> {
        if bytes.len() > MAX_TKYN_FRAME_BYTES {
            return Err(NetError::Protocol {
                message: "frame too long".into(),
            });
        }
        if bytes.len() < HEADER_SIZE + 4 {
            return Err(NetError::Protocol {
                message: "frame too short".into(),
            });
        }
        if bytes[0..4] != WIRE_MAGIC {
            return Err(NetError::Protocol {
                message: "bad frame magic".into(),
            });
        }
        if bytes[4] != WIRE_VERSION {
            return Err(NetError::Protocol {
                message: format!("unsupported wire version {}", bytes[4]),
            });
        }
        let kind = MessageType::from_tag(bytes[5])?;
        let request_id = u64::from_le_bytes([
            bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13],
        ]);
        let payload_len = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]) as usize;
        if payload_len > MAX_PAYLOAD {
            return Err(NetError::Protocol {
                message: "payload too long".into(),
            });
        }
        let end = HEADER_SIZE
            .checked_add(payload_len)
            .and_then(|value| value.checked_add(4))
            .ok_or_else(|| NetError::Protocol {
                message: "length overflow".into(),
            })?;
        if bytes.len() < end {
            return Err(NetError::Protocol {
                message: "truncated frame".into(),
            });
        }
        if bytes.len() > end {
            return Err(NetError::Protocol {
                message: "trailing bytes after frame".into(),
            });
        }
        let expected = u32::from_le_bytes([
            bytes[end - 4],
            bytes[end - 3],
            bytes[end - 2],
            bytes[end - 1],
        ]);
        let actual = crc32(&bytes[..end - 4]);
        if expected != actual {
            return Err(NetError::Protocol {
                message: format!("frame CRC mismatch: expected {expected:#x}, got {actual:#x}"),
            });
        }
        Ok(Frame {
            kind,
            request_id,
            payload: &bytes[HEADER_SIZE..HEADER_SIZE + payload_len],
        })
    }

    /// Copies the payload into an owned frame.
    #[must_use]
    pub fn to_owned(&self) -> OwnedFrame {
        OwnedFrame {
            kind: self.kind,
            request_id: self.request_id,
            payload: self.payload.to_vec(),
        }
    }
}

/// Owned counterpart of [`Frame`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedFrame {
    /// Message kind.
    pub kind: MessageType,
    /// Request identifier.
    pub request_id: u64,
    /// Owned payload.
    pub payload: Vec<u8>,
}

/// Encodes a SQL statement payload.
pub fn encode_sql(sql: &str) -> Vec<u8> {
    sql.as_bytes().to_vec()
}

/// Decodes a SQL statement payload.
pub fn decode_sql(payload: &[u8]) -> Result<&str> {
    std::str::from_utf8(payload).map_err(|_| NetError::Protocol {
        message: "SQL payload is not UTF-8".into(),
    })
}

const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_INT: u8 = 2;
const TAG_FLOAT: u8 = 3;
const TAG_STRING: u8 = 4;
const TAG_BYTES: u8 = 5;
const TAG_TIMESTAMP: u8 = 6;
const TAG_RECORD_ID: u8 = 7;
const TAG_VECTOR: u8 = 8;
const TAG_DECIMAL: u8 = 9;

fn push_u32(out: &mut Vec<u8>, value: usize) -> Result<()> {
    let encoded = u32::try_from(value).map_err(|_| NetError::Protocol {
        message: "value too long".into(),
    })?;
    out.extend_from_slice(&encoded.to_le_bytes());
    Ok(())
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<usize> {
    let end = cursor.checked_add(4).ok_or_else(|| NetError::Protocol {
        message: "length overflow".into(),
    })?;
    let slice = bytes.get(*cursor..end).ok_or_else(|| NetError::Protocol {
        message: "truncated value".into(),
    })?;
    *cursor = end;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize)
}

fn take<const N: usize>(bytes: &[u8], cursor: &mut usize) -> Result<[u8; N]> {
    let end = cursor.checked_add(N).ok_or_else(|| NetError::Protocol {
        message: "length overflow".into(),
    })?;
    let slice = bytes.get(*cursor..end).ok_or_else(|| NetError::Protocol {
        message: "truncated value".into(),
    })?;
    let mut out = [0_u8; N];
    out.copy_from_slice(slice);
    *cursor = end;
    Ok(out)
}

/// Encodes one `Value` for the result-set payload.
pub fn encode_value(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Null => out.push(TAG_NULL),
        Value::Bool(value) => {
            out.push(TAG_BOOL);
            out.push(u8::from(*value));
        }
        Value::Int64(value) => {
            out.push(TAG_INT);
            out.extend_from_slice(&value.to_le_bytes());
        }
        Value::Float64(value) => {
            out.push(TAG_FLOAT);
            out.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        Value::String(value) => {
            out.push(TAG_STRING);
            push_u32(out, value.len())?;
            out.extend_from_slice(value.as_bytes());
        }
        Value::Bytes(value) => {
            out.push(TAG_BYTES);
            push_u32(out, value.len())?;
            out.extend_from_slice(value);
        }
        Value::Timestamp(value) => {
            out.push(TAG_TIMESTAMP);
            out.extend_from_slice(&value.as_nanos().to_le_bytes());
        }
        Value::RecordId(value) => {
            out.push(TAG_RECORD_ID);
            out.extend_from_slice(&value.table_id().as_u32().to_le_bytes());
            push_u32(out, value.key_bytes().len())?;
            out.extend_from_slice(value.key_bytes());
        }
        Value::Vector(values) => {
            out.push(TAG_VECTOR);
            push_u32(out, values.len())?;
            for value in values {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        Value::Decimal(value) => {
            out.push(TAG_DECIMAL);
            out.extend_from_slice(&value.mantissa().to_le_bytes());
            out.push(value.scale());
        }
    }
    Ok(())
}

/// Decodes one `Value` from a result-set payload.
pub fn decode_value(bytes: &[u8], cursor: &mut usize) -> Result<Value> {
    let tag = *bytes.get(*cursor).ok_or_else(|| NetError::Protocol {
        message: "missing value tag".into(),
    })?;
    *cursor += 1;
    Ok(match tag {
        TAG_NULL => Value::Null,
        TAG_BOOL => Value::Bool(take::<1>(bytes, cursor)?[0] != 0),
        TAG_INT => Value::Int64(i64::from_le_bytes(take::<8>(bytes, cursor)?)),
        TAG_FLOAT => Value::Float64(f64::from_bits(u64::from_le_bytes(take::<8>(
            bytes, cursor,
        )?))),
        TAG_STRING => {
            let len = take_u32(bytes, cursor)?;
            let text = std::str::from_utf8(bytes.get(*cursor..*cursor + len).ok_or_else(|| {
                NetError::Protocol {
                    message: "truncated string".into(),
                }
            })?)
            .map_err(|_| NetError::Protocol {
                message: "invalid UTF-8 string".into(),
            })?;
            *cursor += len;
            Value::String(text.to_owned())
        }
        TAG_BYTES => {
            let len = take_u32(bytes, cursor)?;
            let raw = bytes
                .get(*cursor..*cursor + len)
                .ok_or_else(|| NetError::Protocol {
                    message: "truncated bytes".into(),
                })?
                .to_vec();
            *cursor += len;
            Value::Bytes(raw)
        }
        TAG_TIMESTAMP => Value::Timestamp(Timestamp::from_nanos(i64::from_le_bytes(take::<8>(
            bytes, cursor,
        )?))),
        TAG_RECORD_ID => {
            let table = u32::from_le_bytes(take::<4>(bytes, cursor)?);
            let len = take_u32(bytes, cursor)?;
            let key = bytes
                .get(*cursor..*cursor + len)
                .ok_or_else(|| NetError::Protocol {
                    message: "truncated record key".into(),
                })?
                .to_vec();
            *cursor += len;
            Value::RecordId(RecordId::new(TableId::new(table), key))
        }
        TAG_VECTOR => {
            let count = take_u32(bytes, cursor)?;
            let count = bounded_count(bytes, *cursor, count, 4, "vector element")?;
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                values.push(f32::from_le_bytes(take::<4>(bytes, cursor)?));
            }
            Value::Vector(values)
        }
        TAG_DECIMAL => {
            let mantissa = i128::from_le_bytes(take::<16>(bytes, cursor)?);
            let scale = take::<1>(bytes, cursor)?[0];
            Value::Decimal(
                Decimal::new(mantissa, scale).map_err(|err| NetError::Protocol {
                    message: format!("invalid decimal: {err}"),
                })?,
            )
        }
        other => {
            return Err(NetError::Protocol {
                message: format!("unknown value tag {other}"),
            })
        }
    })
}

/// Encodes a result set as `[column_count][columns...][row_count][rows...]`.
pub fn encode_rows(columns: &[String], rows: &[Vec<Value>]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    push_u32(&mut out, columns.len())?;
    for column in columns {
        push_u32(&mut out, column.len())?;
        out.extend_from_slice(column.as_bytes());
    }
    push_u32(&mut out, rows.len())?;
    for row in rows {
        push_u32(&mut out, row.len())?;
        for value in row {
            encode_value(value, &mut out)?;
        }
    }
    Ok(out)
}

/// Decodes a result-set payload produced by [`encode_rows`].
pub fn decode_rows(bytes: &[u8]) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
    let mut cursor = 0;
    let column_count = take_u32(bytes, &mut cursor)?;
    let column_count = bounded_count(bytes, cursor, column_count, 4, "column")?;
    let mut columns = Vec::with_capacity(column_count);
    for _ in 0..column_count {
        let len = take_u32(bytes, &mut cursor)?;
        let name = std::str::from_utf8(bytes.get(cursor..cursor + len).ok_or_else(|| {
            NetError::Protocol {
                message: "truncated column".into(),
            }
        })?)
        .map_err(|_| NetError::Protocol {
            message: "invalid column name".into(),
        })?;
        cursor += len;
        columns.push(name.to_owned());
    }
    let row_count = take_u32(bytes, &mut cursor)?;
    let row_count = bounded_count(bytes, cursor, row_count, 4, "row")?;
    let mut rows = Vec::with_capacity(row_count);
    for _ in 0..row_count {
        let width = take_u32(bytes, &mut cursor)?;
        let width = bounded_count(bytes, cursor, width, 1, "row value")?;
        let mut row = Vec::with_capacity(width);
        for _ in 0..width {
            row.push(decode_value(bytes, &mut cursor)?);
        }
        rows.push(row);
    }
    if cursor != bytes.len() {
        return Err(NetError::Protocol {
            message: "trailing result bytes".into(),
        });
    }
    Ok((columns, rows))
}

const RESULT_ROWS: u8 = 0;
const RESULT_MESSAGE: u8 = 1;

/// Serialises a query result into a `ResultSet` payload.
pub fn encode_result(result: &takyonic_query::QueryResult) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match result {
        takyonic_query::QueryResult::Rows { columns, rows } => {
            out.push(RESULT_ROWS);
            out.extend_from_slice(&encode_rows(columns, rows)?);
        }
        takyonic_query::QueryResult::Affected(count) => {
            out.push(RESULT_MESSAGE);
            out.extend_from_slice(format!("affected {count}").as_bytes());
        }
        takyonic_query::QueryResult::Message(message) => {
            out.push(RESULT_MESSAGE);
            out.extend_from_slice(message.as_bytes());
        }
    }
    Ok(out)
}

/// Decodes a `ResultSet` payload produced by [`encode_result`].
pub fn decode_result(payload: &[u8]) -> Result<takyonic_query::QueryResult> {
    let tag = *payload.first().ok_or_else(|| NetError::Protocol {
        message: "empty result".into(),
    })?;
    match tag {
        RESULT_ROWS => {
            let (columns, rows) = decode_rows(&payload[1..])?;
            Ok(takyonic_query::QueryResult::Rows { columns, rows })
        }
        RESULT_MESSAGE => Ok(takyonic_query::QueryResult::Message(
            String::from_utf8_lossy(&payload[1..]).into_owned(),
        )),
        other => Err(NetError::Protocol {
            message: format!("unknown result tag {other}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trip_and_ownership() {
        let bytes = Frame::encode(MessageType::Query, 42, encode_sql("SELECT 1").as_slice())
            .expect("encode");
        let frame = Frame::decode(&bytes).expect("decode");
        assert_eq!(frame.kind, MessageType::Query);
        assert_eq!(frame.request_id, 42);
        assert_eq!(decode_sql(frame.payload).expect("sql"), "SELECT 1");
        assert_eq!(frame.to_owned().payload, b"SELECT 1");
    }

    #[test]
    fn malformed_frames_are_rejected() {
        let bytes = Frame::encode(MessageType::Ping, 1, &[]).expect("encode");
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(Frame::decode(&bad).is_err());
        bad = bytes.clone();
        bad[4] = 9;
        assert!(Frame::decode(&bad).is_err());
        bad = bytes[..bytes.len() - 1].to_vec();
        assert!(Frame::decode(&bad).is_err());
        bad = bytes.clone();
        bad[HEADER_SIZE] = 99; // corrupt empty payload CRC region
        assert!(Frame::decode(&bad).is_err());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(Frame::decode(&extra).is_err());
    }

    #[test]
    fn result_set_values_round_trip() {
        let columns = vec!["id".to_owned(), "vec".to_owned()];
        let rows = vec![
            vec![Value::String("a".into()), Value::Vector(vec![1.0, -2.5])],
            vec![Value::Null, Value::Int64(i64::MIN)],
        ];
        let bytes = encode_rows(&columns, &rows).expect("encode rows");
        let (decoded_columns, decoded_rows) = decode_rows(&bytes).expect("decode rows");
        assert_eq!(decoded_columns, columns);
        assert_eq!(decoded_rows, rows);
    }
}
