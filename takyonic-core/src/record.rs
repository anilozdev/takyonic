//! Zero-copy binary record format (v1).
//!
//! A record consists of a fixed 12-byte header, a four-byte-per-field offset
//! table, and a 4-byte-aligned payload. All field offsets are absolute byte
//! offsets into the original slice. [`RecordView`] borrows that slice and
//! decodes individual fields on demand, so reading a field never deserialises
//! the whole row and never allocates.
//!
//! Every integer is little-endian except record keys, which are big-endian so
//! that byte-wise comparison matches `(table_id, key)` ordering.
//!
//! ```text
//! +--------+---------+---------+--------------+------------+----------+---------------------+
//! | magic  | version | flags   | field_count  | record_len | reserved | offset table (N*4)  |
//! | 2 B    | 1 B     | 1 B     | u16 LE (2 B) | u32 LE(4B) | 2 B zero | absolute u32 LE     |
//! +--------+---------+---------+--------------+------------+----------+---------------------+
//! +------------------------+--------------------------------------------------+
//! | payload (4B aligned)   | per field: [tag:u8][value bytes][zero pad to 4B]   |
//! +------------------------+--------------------------------------------------+
//! ```

use std::str;

use crate::error::{Result, TakyonicError};
use crate::types::{
    Decimal, FieldType, FieldValue, RecordIdRef, TableId, Timestamp, Value, VectorRef,
    TYPE_TAG_BOOL, TYPE_TAG_BYTES, TYPE_TAG_DECIMAL, TYPE_TAG_FLOAT64, TYPE_TAG_INT64,
    TYPE_TAG_NULL, TYPE_TAG_RECORD_ID, TYPE_TAG_STRING, TYPE_TAG_TIMESTAMP, TYPE_TAG_VECTOR,
};

/// Magic bytes at the start of every record (`"TK"`).
pub const RECORD_MAGIC: [u8; 2] = [0x54, 0x4B];
/// Version implemented by this codec.
pub const RECORD_FORMAT_VERSION: u8 = 1;
/// Flag bits defined in v1 (none; the byte must be zero).
pub const RECORD_FLAGS_NONE: u8 = 0;
/// Size of the fixed header in bytes.
pub const HEADER_SIZE: usize = 12;
/// Size of one offset table entry in bytes.
pub const OFFSET_ENTRY_SIZE: usize = 4;
/// Required alignment of the offset table and every field payload.
pub const FIELD_ALIGNMENT: usize = 4;
/// Largest number of fields addressable by the `u16` field count.
pub const MAX_FIELD_COUNT: usize = u16::MAX as usize;

const MAGIC_OFFSET: usize = 0;
const VERSION_OFFSET: usize = 2;
const FLAGS_OFFSET: usize = 3;
const FIELD_COUNT_OFFSET: usize = 4;
const RECORD_LEN_OFFSET: usize = 6;
const RESERVED_OFFSET: usize = 10;
const DECIMAL_SCALE_OFFSET: usize = 17; // 1 tag + 16 mantissa bytes
const LENGTH_PREFIX_SIZE: usize = 4;
const RECORD_ID_PREFIX_SIZE: usize = 9; // tag + table id (4) + key length (4)

fn add(a: usize, b: usize) -> Result<usize> {
    a.checked_add(b).ok_or(TakyonicError::Overflow)
}

fn align_to_4(value: usize) -> Result<usize> {
    add(value, FIELD_ALIGNMENT - 1).map(|value| value & !(FIELD_ALIGNMENT - 1))
}

fn read_array<const N: usize>(bytes: &[u8], at: usize, field: usize) -> Result<[u8; N]> {
    let end = add(at, N)?;
    let slice = bytes.get(at..end).ok_or(TakyonicError::OffsetOutOfBounds {
        field,
        offset: at,
        record_len: bytes.len(),
    })?;
    let mut out = [0_u8; N];
    out.copy_from_slice(slice);
    Ok(out)
}

fn u8_at(bytes: &[u8], field: usize, at: usize) -> Result<u8> {
    Ok(read_array::<1>(bytes, at, field)?[0])
}

fn u32_le_at(bytes: &[u8], field: usize, at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(read_array::<4>(bytes, at, field)?))
}

fn u32_be_at(bytes: &[u8], field: usize, at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(read_array::<4>(bytes, at, field)?))
}

/// Computes the on-disk length of one field (tag and payload, without padding).
fn field_encoded_len(bytes: &[u8], field: usize, offset: usize) -> Result<usize> {
    let tag = u8_at(bytes, field, offset)?;
    let field_type = FieldType::from_tag(tag)?;
    match field_type {
        FieldType::Null => Ok(1),
        FieldType::Bool => {
            let value = u8_at(bytes, field, add(offset, 1)?)?;
            if value > 1 {
                return Err(TakyonicError::InvalidBoolByte { value });
            }
            Ok(2)
        }
        FieldType::Int64 | FieldType::Float64 | FieldType::Timestamp => Ok(9),
        FieldType::Decimal => {
            let scale = u8_at(bytes, field, add(offset, DECIMAL_SCALE_OFFSET)?)?;
            if scale > Decimal::MAX_SCALE {
                return Err(TakyonicError::InvalidDecimalScale { scale });
            }
            Ok(DECIMAL_SCALE_OFFSET + 1)
        }
        FieldType::String | FieldType::Bytes => {
            let len = u32_le_at(bytes, field, add(offset, 1)?)? as usize;
            let payload_start = add(offset, 1 + LENGTH_PREFIX_SIZE)?;
            let end = add(payload_start, len)?;
            if end > bytes.len() {
                return Err(TakyonicError::OffsetOutOfBounds {
                    field,
                    offset: payload_start,
                    record_len: bytes.len(),
                });
            }
            Ok(1 + LENGTH_PREFIX_SIZE + len)
        }
        FieldType::RecordId => {
            let key_len = u32_be_at(bytes, field, add(offset, 1 + LENGTH_PREFIX_SIZE)?)? as usize;
            let end = add(add(offset, RECORD_ID_PREFIX_SIZE)?, key_len)?;
            if end > bytes.len() {
                return Err(TakyonicError::OffsetOutOfBounds {
                    field,
                    offset: add(offset, RECORD_ID_PREFIX_SIZE)?,
                    record_len: bytes.len(),
                });
            }
            Ok(RECORD_ID_PREFIX_SIZE + key_len)
        }
        FieldType::Vector => {
            let count = u32_le_at(bytes, field, add(offset, 1)?)? as usize;
            let payload_len = count
                .checked_mul(std::mem::size_of::<f32>())
                .ok_or(TakyonicError::Overflow)?;
            let end = add(add(offset, 1 + LENGTH_PREFIX_SIZE)?, payload_len)?;
            if end > bytes.len() {
                return Err(TakyonicError::OffsetOutOfBounds {
                    field,
                    offset: add(offset, 1 + LENGTH_PREFIX_SIZE)?,
                    record_len: bytes.len(),
                });
            }
            Ok(1 + LENGTH_PREFIX_SIZE + payload_len)
        }
    }
}

/// A validated, read-only view over one binary record.
///
/// Construction validates the header, alignment, offsets, padding, and every
/// field's internal length prefix. Subsequent field reads only borrow bytes.
#[derive(Copy, Clone, Debug)]
pub struct RecordView<'a> {
    bytes: &'a [u8],
    field_count: usize,
}

impl<'a> RecordView<'a> {
    /// Validates `bytes` as a complete v1 record and returns a zero-copy view.
    ///
    /// # Errors
    ///
    /// Returns a [`TakyonicError`] for truncated slices, bad headers,
    /// misaligned or non-canonical offsets, unknown tags, or corrupt length
    /// prefixes. Invalid UTF-8 is detected when the string field is read.
    pub fn new(bytes: &'a [u8]) -> Result<Self> {
        if bytes.len() < HEADER_SIZE {
            return Err(TakyonicError::BufferTooShort {
                expected: HEADER_SIZE,
                actual: bytes.len(),
            });
        }

        let magic = [bytes[MAGIC_OFFSET], bytes[MAGIC_OFFSET + 1]];
        if magic != RECORD_MAGIC {
            return Err(TakyonicError::InvalidMagic { found: magic });
        }

        let version = bytes[VERSION_OFFSET];
        if version != RECORD_FORMAT_VERSION {
            return Err(TakyonicError::UnsupportedVersion { version });
        }

        let flags = bytes[FLAGS_OFFSET];
        if flags != RECORD_FLAGS_NONE {
            return Err(TakyonicError::UnsupportedFlags { flags });
        }

        let reserved = u16::from_le_bytes([bytes[RESERVED_OFFSET], bytes[RESERVED_OFFSET + 1]]);
        if reserved != 0 {
            return Err(TakyonicError::NonZeroReserved { reserved });
        }

        let field_count =
            u16::from_le_bytes([bytes[FIELD_COUNT_OFFSET], bytes[FIELD_COUNT_OFFSET + 1]]) as usize;
        if field_count > MAX_FIELD_COUNT {
            return Err(TakyonicError::TooManyFields {
                count: field_count,
                limit: MAX_FIELD_COUNT,
            });
        }

        let record_len = u32::from_le_bytes([
            bytes[RECORD_LEN_OFFSET],
            bytes[RECORD_LEN_OFFSET + 1],
            bytes[RECORD_LEN_OFFSET + 2],
            bytes[RECORD_LEN_OFFSET + 3],
        ]) as usize;
        if record_len != bytes.len() {
            return Err(TakyonicError::LengthMismatch {
                expected: record_len,
                actual: bytes.len(),
            });
        }
        if record_len % FIELD_ALIGNMENT != 0 {
            return Err(TakyonicError::MisalignedRecord { record_len });
        }

        let table_end = add(HEADER_SIZE, field_count * OFFSET_ENTRY_SIZE)?;
        if table_end > record_len {
            return Err(TakyonicError::BufferTooShort {
                expected: table_end,
                actual: record_len,
            });
        }

        // An empty record has no payload at all.
        if field_count == 0 {
            if record_len != HEADER_SIZE {
                return Err(TakyonicError::LengthMismatch {
                    expected: HEADER_SIZE,
                    actual: record_len,
                });
            }
            return Ok(Self { bytes, field_count });
        }

        let mut previous: Option<usize> = None;
        let mut cursor = table_end;
        for field in 0..field_count {
            let entry = add(HEADER_SIZE, field * OFFSET_ENTRY_SIZE)?;
            let offset = u32::from_le_bytes([
                bytes[entry],
                bytes[entry + 1],
                bytes[entry + 2],
                bytes[entry + 3],
            ]) as usize;

            if offset < table_end || offset >= record_len {
                return Err(TakyonicError::OffsetOutOfBounds {
                    field,
                    offset,
                    record_len,
                });
            }
            if offset % FIELD_ALIGNMENT != 0 {
                return Err(TakyonicError::MisalignedOffset { field, offset });
            }
            if let Some(previous_offset) = previous {
                if offset <= previous_offset {
                    return Err(TakyonicError::NonMonotonicOffsets {
                        field,
                        previous: previous_offset,
                        offset,
                    });
                }
            }
            if offset != cursor {
                return Err(TakyonicError::NonCanonicalPadding {
                    field,
                    expected: cursor,
                    actual: offset,
                });
            }

            let encoded_len = field_encoded_len(bytes, field, offset)?;
            let unpadded_end = add(offset, encoded_len)?;
            let next = align_to_4(unpadded_end)?;
            let padding =
                bytes
                    .get(unpadded_end..next)
                    .ok_or(TakyonicError::OffsetOutOfBounds {
                        field,
                        offset: unpadded_end,
                        record_len,
                    })?;
            if !padding.iter().all(|byte| *byte == 0) {
                return Err(TakyonicError::NonCanonicalPadding {
                    field,
                    expected: next,
                    actual: unpadded_end,
                });
            }
            cursor = next;
            if cursor > record_len {
                return Err(TakyonicError::OffsetOutOfBounds {
                    field,
                    offset: cursor,
                    record_len,
                });
            }
            previous = Some(offset);
        }

        if cursor != record_len {
            return Err(TakyonicError::NonCanonicalPadding {
                field: field_count - 1,
                expected: cursor,
                actual: record_len,
            });
        }

        Ok(Self { bytes, field_count })
    }

    /// Returns the complete validated byte slice backing this view.
    #[must_use]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Returns the number of fields in the record.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.field_count
    }

    /// Returns `true` when the record contains no fields.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.field_count == 0
    }

    /// Returns the absolute byte offset of field `index`.
    fn offset_at(&self, index: usize) -> Result<usize> {
        if index >= self.field_count {
            return Err(TakyonicError::FieldIndexOutOfBounds {
                index,
                field_count: self.field_count,
            });
        }
        let entry = add(HEADER_SIZE, index * OFFSET_ENTRY_SIZE)?;
        Ok(u32::from_le_bytes(read_array::<4>(self.bytes, entry, index)?) as usize)
    }

    /// Borrows and decodes a single field without allocating.
    pub fn get(&self, index: usize) -> Result<FieldValue<'a>> {
        let offset = self.offset_at(index)?;
        let tag = u8_at(self.bytes, index, offset)?;
        let field_type = FieldType::from_tag(tag)?;
        match field_type {
            FieldType::Null => Ok(FieldValue::Null),
            FieldType::Bool => Ok(FieldValue::Bool(
                u8_at(self.bytes, index, add(offset, 1)?)? != 0,
            )),
            FieldType::Int64 => Ok(FieldValue::Int64(i64::from_le_bytes(read_array::<8>(
                self.bytes,
                add(offset, 1)?,
                index,
            )?))),
            FieldType::Float64 => Ok(FieldValue::Float64(f64::from_bits(u64::from_le_bytes(
                read_array::<8>(self.bytes, add(offset, 1)?, index)?,
            )))),
            FieldType::Decimal => {
                let mantissa =
                    i128::from_le_bytes(read_array::<16>(self.bytes, add(offset, 1)?, index)?);
                let scale = u8_at(self.bytes, index, add(offset, DECIMAL_SCALE_OFFSET)?)?;
                Ok(FieldValue::Decimal(Decimal::new(mantissa, scale)?))
            }
            FieldType::String => {
                let len = u32_le_at(self.bytes, index, add(offset, 1)?)? as usize;
                let start = add(offset, 1 + LENGTH_PREFIX_SIZE)?;
                let end = add(start, len)?;
                let raw = self
                    .bytes
                    .get(start..end)
                    .ok_or(TakyonicError::OffsetOutOfBounds {
                        field: index,
                        offset: start,
                        record_len: self.bytes.len(),
                    })?;
                let text =
                    str::from_utf8(raw).map_err(|_| TakyonicError::InvalidUtf8 { field: index })?;
                Ok(FieldValue::String(text))
            }
            FieldType::Bytes => {
                let len = u32_le_at(self.bytes, index, add(offset, 1)?)? as usize;
                let start = add(offset, 1 + LENGTH_PREFIX_SIZE)?;
                let end = add(start, len)?;
                let raw = self
                    .bytes
                    .get(start..end)
                    .ok_or(TakyonicError::OffsetOutOfBounds {
                        field: index,
                        offset: start,
                        record_len: self.bytes.len(),
                    })?;
                Ok(FieldValue::Bytes(raw))
            }
            FieldType::Timestamp => Ok(FieldValue::Timestamp(Timestamp::from_nanos(
                i64::from_le_bytes(read_array::<8>(self.bytes, add(offset, 1)?, index)?),
            ))),
            FieldType::RecordId => {
                let table_bytes = read_array::<4>(self.bytes, add(offset, 1)?, index)?;
                let key_len =
                    u32_be_at(self.bytes, index, add(offset, 1 + LENGTH_PREFIX_SIZE)?)? as usize;
                let key_start = add(offset, RECORD_ID_PREFIX_SIZE)?;
                let key_end = add(key_start, key_len)?;
                let key =
                    self.bytes
                        .get(key_start..key_end)
                        .ok_or(TakyonicError::OffsetOutOfBounds {
                            field: index,
                            offset: key_start,
                            record_len: self.bytes.len(),
                        })?;
                Ok(FieldValue::RecordId(RecordIdRef::new(
                    TableId::from_be_bytes(table_bytes),
                    key,
                )))
            }
            FieldType::Vector => {
                let count = u32_le_at(self.bytes, index, add(offset, 1)?)? as usize;
                let payload_len = count
                    .checked_mul(std::mem::size_of::<f32>())
                    .ok_or(TakyonicError::Overflow)?;
                let start = add(offset, 1 + LENGTH_PREFIX_SIZE)?;
                let end = add(start, payload_len)?;
                let raw = self
                    .bytes
                    .get(start..end)
                    .ok_or(TakyonicError::OffsetOutOfBounds {
                        field: index,
                        offset: start,
                        record_len: self.bytes.len(),
                    })?;
                Ok(FieldValue::Vector(VectorRef::new(raw, count)))
            }
        }
    }

    /// Iterates over all fields in order.
    pub fn iter(&self) -> FieldIter<'a> {
        FieldIter {
            view: *self,
            index: 0,
        }
    }
}

/// Iterator over the fields of a [`RecordView`].
#[derive(Copy, Clone, Debug)]
pub struct FieldIter<'a> {
    view: RecordView<'a>,
    index: usize,
}

impl<'a> Iterator for FieldIter<'a> {
    type Item = Result<FieldValue<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.view.len() {
            return None;
        }
        let field = self.view.get(self.index);
        self.index += 1;
        Some(field)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.view.len().saturating_sub(self.index);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for FieldIter<'_> {}

/// Incremental builder for the v1 binary record format.
///
/// Buffers are retained across [`RecordEncoder::reset`] so a hot loop can
/// serialise millions of records without reallocating.
#[derive(Clone, Debug)]
pub struct RecordEncoder {
    payload: Vec<u8>,
    offsets: Vec<usize>,
}

impl RecordEncoder {
    /// Creates an empty encoder with a modest initial capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(256, 8)
    }

    /// Creates an empty encoder with the given payload and field capacities.
    #[must_use]
    pub fn with_capacity(payload_capacity: usize, field_capacity: usize) -> Self {
        Self {
            payload: Vec::with_capacity(payload_capacity),
            offsets: Vec::with_capacity(field_capacity),
        }
    }

    /// Returns the number of fields pushed so far.
    #[must_use]
    pub fn field_count(&self) -> usize {
        self.offsets.len()
    }

    /// Returns `true` when no fields have been pushed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.offsets.is_empty()
    }

    /// Clears the encoder while retaining all allocated capacity.
    pub fn reset(&mut self) {
        self.payload.clear();
        self.offsets.clear();
    }

    fn begin_field(&mut self) -> Result<usize> {
        if self.offsets.len() >= MAX_FIELD_COUNT {
            return Err(TakyonicError::TooManyFields {
                count: self.offsets.len() + 1,
                limit: MAX_FIELD_COUNT,
            });
        }
        // Offsets are tracked relative to the payload while building; the
        // final table size is only known once every field has been pushed, so
        // `finish_into` converts them to absolute offsets.
        let aligned = align_to_4(self.payload.len())?;
        self.payload.resize(aligned, 0);
        Ok(self.payload.len())
    }

    fn finish_field(&mut self, start: usize) -> Result<()> {
        match align_to_4(self.payload.len()) {
            Ok(padded) => {
                self.payload.resize(padded, 0);
                self.offsets.push(start);
                Ok(())
            }
            Err(err) => {
                // Roll back the partially written field on failure.
                self.payload.truncate(start);
                Err(err)
            }
        }
    }

    /// Appends a null field.
    pub fn push_null(&mut self) -> Result<&mut Self> {
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_NULL);
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a boolean field.
    pub fn push_bool(&mut self, value: bool) -> Result<&mut Self> {
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_BOOL);
        self.payload.push(u8::from(value));
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a signed 64-bit integer field.
    pub fn push_int64(&mut self, value: i64) -> Result<&mut Self> {
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_INT64);
        self.payload.extend_from_slice(&value.to_le_bytes());
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends an IEEE-754 double-precision field.
    pub fn push_float64(&mut self, value: f64) -> Result<&mut Self> {
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_FLOAT64);
        self.payload
            .extend_from_slice(&value.to_bits().to_le_bytes());
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a fixed-precision decimal field.
    pub fn push_decimal(&mut self, value: Decimal) -> Result<&mut Self> {
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_DECIMAL);
        self.payload
            .extend_from_slice(&value.mantissa().to_le_bytes());
        self.payload.push(value.scale());
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a borrowed UTF-8 string field.
    pub fn push_str(&mut self, value: &str) -> Result<&mut Self> {
        let len = u32::try_from(value.len()).map_err(|_| TakyonicError::Overflow)?;
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_STRING);
        self.payload.extend_from_slice(&len.to_le_bytes());
        self.payload.extend_from_slice(value.as_bytes());
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a borrowed byte-string field.
    pub fn push_bytes(&mut self, value: &[u8]) -> Result<&mut Self> {
        let len = u32::try_from(value.len()).map_err(|_| TakyonicError::Overflow)?;
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_BYTES);
        self.payload.extend_from_slice(&len.to_le_bytes());
        self.payload.extend_from_slice(value);
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a timestamp field.
    pub fn push_timestamp(&mut self, value: Timestamp) -> Result<&mut Self> {
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_TIMESTAMP);
        self.payload
            .extend_from_slice(&value.as_nanos().to_le_bytes());
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a borrowed direct record-link field.
    pub fn push_record_id(&mut self, value: &RecordIdRef<'_>) -> Result<&mut Self> {
        let key_len =
            u32::try_from(value.key_bytes().len()).map_err(|_| TakyonicError::Overflow)?;
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_RECORD_ID);
        self.payload
            .extend_from_slice(&value.table_id().to_be_bytes());
        self.payload.extend_from_slice(&key_len.to_be_bytes());
        self.payload.extend_from_slice(value.key_bytes());
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends a borrowed `f32` vector field.
    pub fn push_vector(&mut self, values: &[f32]) -> Result<&mut Self> {
        let count = u32::try_from(values.len()).map_err(|_| TakyonicError::Overflow)?;
        let start = self.begin_field()?;
        self.payload.push(TYPE_TAG_VECTOR);
        self.payload.extend_from_slice(&count.to_le_bytes());
        for value in values {
            self.payload.extend_from_slice(&value.to_le_bytes());
        }
        self.finish_field(start)?;
        Ok(self)
    }

    /// Appends an owned [`Value`] by reference.
    pub fn push(&mut self, value: &Value) -> Result<&mut Self> {
        match value {
            Value::Null => self.push_null(),
            Value::Bool(value) => self.push_bool(*value),
            Value::Int64(value) => self.push_int64(*value),
            Value::Float64(value) => self.push_float64(*value),
            Value::Decimal(value) => self.push_decimal(*value),
            Value::String(value) => self.push_str(value),
            Value::Bytes(value) => self.push_bytes(value),
            Value::Timestamp(value) => self.push_timestamp(*value),
            Value::RecordId(value) => self.push_record_id(&value.as_ref()),
            Value::Vector(values) => self.push_vector(values),
        }
    }

    fn table_end(&self) -> Result<usize> {
        let table_bytes = self
            .offsets
            .len()
            .checked_mul(OFFSET_ENTRY_SIZE)
            .ok_or(TakyonicError::Overflow)?;
        add(HEADER_SIZE, table_bytes)
    }

    fn total_len(&self) -> Result<usize> {
        let total = align_to_4(
            self.table_end()?
                .checked_add(self.payload.len())
                .ok_or(TakyonicError::Overflow)?,
        )?;
        if total > u32::MAX as usize {
            return Err(TakyonicError::Overflow);
        }
        Ok(total)
    }

    /// Writes the complete record into `out`, clearing any previous contents.
    ///
    /// Capacity in `out` is reused, which keeps the hot encode path allocation
    /// free after the first iteration.
    pub fn finish_into(&self, out: &mut Vec<u8>) -> Result<()> {
        let total = self.total_len()?;
        let field_count = u16::try_from(self.offsets.len()).map_err(|_| TakyonicError::Overflow)?;

        out.clear();
        out.reserve(total);
        out.extend_from_slice(&RECORD_MAGIC);
        out.push(RECORD_FORMAT_VERSION);
        out.push(RECORD_FLAGS_NONE);
        out.extend_from_slice(&field_count.to_le_bytes());
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&[0, 0]); // reserved, keeps the table 4-byte aligned
        let table_end = self.table_end()?;
        for offset in &self.offsets {
            let absolute = add(table_end, *offset)?;
            let encoded = u32::try_from(absolute).map_err(|_| TakyonicError::Overflow)?;
            out.extend_from_slice(&encoded.to_le_bytes());
        }
        out.extend_from_slice(&self.payload);
        out.resize(total, 0);
        Ok(())
    }

    /// Allocates a fresh buffer and writes the complete record into it.
    pub fn finish(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(self.total_len()?);
        self.finish_into(&mut out)?;
        Ok(out)
    }
}

impl Default for RecordEncoder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RecordId;

    fn corrupt(bytes: &[u8], position: usize, value: u8) -> Vec<u8> {
        let mut copy = bytes.to_vec();
        if let Some(byte) = copy.get_mut(position) {
            *byte = value;
        }
        copy
    }

    fn all_types_encoder() -> Result<(RecordEncoder, Vec<Value>)> {
        let values = vec![
            Value::Null,
            Value::Bool(true),
            Value::Int64(-9_223_372_036_854_775_808),
            Value::Float64(-12.5),
            Value::Decimal(Decimal::new(-12345, 3)?),
            Value::String("takyonic".to_owned()),
            Value::Bytes(vec![0, 1, 2, 250, 255]),
            Value::Timestamp(Timestamp::from_nanos(1_700_000_000_123_456_789)),
            Value::RecordId(RecordId::new(TableId::new(7), b"user:42")),
            Value::Vector(vec![1.5, -2.25, 3.0]),
        ];
        let mut encoder = RecordEncoder::new();
        for value in &values {
            encoder.push(value)?;
        }
        Ok((encoder, values))
    }

    #[test]
    fn round_trip_all_types() -> Result<()> {
        let (encoder, expected) = all_types_encoder()?;
        let bytes = encoder.finish()?;
        let view = RecordView::new(&bytes)?;

        assert_eq!(view.len(), expected.len());
        assert_eq!(view.as_bytes(), bytes.as_slice());
        assert_eq!(view.get(0)?, FieldValue::Null);
        assert_eq!(view.get(1)?, FieldValue::Bool(true));
        assert_eq!(view.get(2)?, FieldValue::Int64(i64::MIN));
        assert_eq!(view.get(3)?, FieldValue::Float64(-12.5));
        assert_eq!(view.get(4)?, FieldValue::Decimal(Decimal::new(-12345, 3)?));
        assert_eq!(view.get(5)?, FieldValue::String("takyonic"));
        assert_eq!(view.get(6)?, FieldValue::Bytes(&[0, 1, 2, 250, 255]));
        assert_eq!(
            view.get(7)?,
            FieldValue::Timestamp(Timestamp::from_nanos(1_700_000_000_123_456_789))
        );
        assert_eq!(
            view.get(8)?,
            FieldValue::RecordId(RecordIdRef::new(TableId::new(7), b"user:42"))
        );
        assert_eq!(
            view.get(9)?,
            FieldValue::Vector(VectorRef::new(
                &[
                    1.5_f32.to_le_bytes(),
                    (-2.25_f32).to_le_bytes(),
                    3.0_f32.to_le_bytes()
                ]
                .concat(),
                3
            ))
        );

        let decoded: Vec<Value> = view
            .iter()
            .map(|field| field.map(|field| field.to_owned()))
            .collect::<Result<_>>()?;
        assert_eq!(decoded, expected);
        assert_eq!(view.iter().len(), expected.len());
        Ok(())
    }

    #[test]
    fn empty_record_round_trip() -> Result<()> {
        let bytes = RecordEncoder::new().finish()?;
        assert_eq!(bytes.len(), HEADER_SIZE);
        let view = RecordView::new(&bytes)?;
        assert!(view.is_empty());
        assert_eq!(view.len(), 0);
        assert!(view.iter().next().is_none());
        assert!(matches!(
            view.get(0),
            Err(TakyonicError::FieldIndexOutOfBounds {
                index: 0,
                field_count: 0
            })
        ));
        Ok(())
    }

    #[test]
    fn fields_are_borrowed_directly_from_the_buffer() -> Result<()> {
        let mut encoder = RecordEncoder::new();
        encoder.push_str("takyonic")?;
        encoder.push_bytes(b"raw")?;
        let bytes = encoder.finish()?;
        let view = RecordView::new(&bytes)?;

        let text = match view.get(0)? {
            FieldValue::String(text) => text,
            other => panic!("expected string, got {other:?}"),
        };
        let raw = match view.get(1)? {
            FieldValue::Bytes(raw) => raw,
            other => panic!("expected bytes, got {other:?}"),
        };
        assert!(std::ptr::eq(text.as_bytes(), &bytes[25..33]));
        assert!(std::ptr::eq(raw, &bytes[41..44]));
        assert_eq!(text, "takyonic");
        assert_eq!(raw, b"raw");
        Ok(())
    }

    #[test]
    fn every_truncated_prefix_is_rejected() -> Result<()> {
        let (encoder, _) = all_types_encoder()?;
        let bytes = encoder.finish()?;
        for length in 0..bytes.len() {
            let prefix = &bytes[..length];
            assert!(
                RecordView::new(prefix).is_err(),
                "truncated record of {length} bytes was accepted"
            );
        }
        assert!(RecordView::new(&bytes).is_ok());
        Ok(())
    }

    #[test]
    fn corrupt_headers_are_rejected() -> Result<()> {
        let (encoder, _) = all_types_encoder()?;
        let bytes = encoder.finish()?;

        assert!(matches!(
            RecordView::new(&corrupt(&bytes, 0, b'X')),
            Err(TakyonicError::InvalidMagic { .. })
        ));
        assert!(matches!(
            RecordView::new(&corrupt(&bytes, 2, 2)),
            Err(TakyonicError::UnsupportedVersion { version: 2 })
        ));
        assert!(matches!(
            RecordView::new(&corrupt(&bytes, 3, 1)),
            Err(TakyonicError::UnsupportedFlags { flags: 1 })
        ));
        assert!(matches!(
            RecordView::new(&corrupt(&bytes, 10, 1)),
            Err(TakyonicError::NonZeroReserved { .. })
        ));
        // A corrupted count implies an offset table larger than the buffer.
        assert!(matches!(
            RecordView::new(&corrupt(&bytes, 4, 0xFF)),
            Err(TakyonicError::BufferTooShort { .. })
        ));
        assert!(matches!(
            RecordView::new(&corrupt(&bytes, 6, 0xFF)),
            Err(TakyonicError::LengthMismatch { .. })
        ));
        // A length that is not 4-byte aligned but matches the buffer length.
        let mut misaligned = bytes[..bytes.len() - 1].to_vec();
        let misaligned_len = misaligned.len() as u32;
        misaligned[6..10].copy_from_slice(&misaligned_len.to_le_bytes());
        assert!(matches!(
            RecordView::new(&misaligned),
            Err(TakyonicError::MisalignedRecord { .. })
        ));
        Ok(())
    }

    #[test]
    fn corrupt_offsets_are_rejected() -> Result<()> {
        let mut encoder = RecordEncoder::new();
        encoder.push_int64(1)?.push_int64(2)?;
        let bytes = encoder.finish()?;
        let first_entry = 12;

        // Misaligned offset (still inside the record and past the table).
        let mut bad = bytes.clone();
        bad[12..16].copy_from_slice(&21_u32.to_le_bytes());
        assert!(matches!(
            RecordView::new(&bad),
            Err(TakyonicError::MisalignedOffset {
                field: 0,
                offset: 21
            })
        ));

        // Offset before the table.
        let mut bad = bytes.clone();
        bad[12..16].copy_from_slice(&8_u32.to_le_bytes());
        assert!(matches!(
            RecordView::new(&bad),
            Err(TakyonicError::OffsetOutOfBounds { field: 0, .. })
        ));

        // Duplicate offset (non-monotonic); the first field stays canonical.
        let mut bad = bytes.clone();
        bad[16..20].copy_from_slice(&20_u32.to_le_bytes());
        assert!(matches!(
            RecordView::new(&bad),
            Err(TakyonicError::NonMonotonicOffsets { field: 1, .. })
        ));

        // Aligned offset that skips the canonical padding boundary.
        let mut bad = bytes.clone();
        bad[12..16].copy_from_slice(&((first_entry + 12) as u32).to_le_bytes());
        assert!(matches!(
            RecordView::new(&bad),
            Err(TakyonicError::NonCanonicalPadding { field: 0, .. })
        ));
        Ok(())
    }

    #[test]
    fn non_zero_padding_is_rejected() -> Result<()> {
        let mut encoder = RecordEncoder::new();
        encoder.push_bool(true)?;
        let bytes = encoder.finish()?;
        let bad = corrupt(&bytes, 18, 0xFF);
        assert!(matches!(
            RecordView::new(&bad),
            Err(TakyonicError::NonCanonicalPadding { .. })
        ));
        Ok(())
    }

    #[test]
    fn corrupt_field_bytes_are_rejected() -> Result<()> {
        let (encoder, _) = all_types_encoder()?;
        let bytes = encoder.finish()?;
        let view = RecordView::new(&bytes)?;
        let bool_offset = view.offset_at(1)?;
        let string_offset = view.offset_at(5)?;
        let vector_offset = view.offset_at(9)?;

        assert!(matches!(
            RecordView::new(&corrupt(&bytes, add(bool_offset, 1)?, 0x09)),
            Err(TakyonicError::InvalidBoolByte { value: 9 })
        ));
        assert!(matches!(
            RecordView::new(&corrupt(&bytes, bool_offset, 0xFF)),
            Err(TakyonicError::UnknownTypeTag { .. })
        ));
        assert!(matches!(
            RecordView::new(&corrupt(&bytes, add(vector_offset, 1)?, 0xFF)),
            Err(TakyonicError::OffsetOutOfBounds { .. })
        ));

        let bad_utf8 = corrupt(&bytes, add(string_offset, 5)?, 0xFF);
        let bad_view = RecordView::new(&bad_utf8)?;
        assert!(matches!(
            bad_view.get(5),
            Err(TakyonicError::InvalidUtf8 { field: 5 })
        ));

        let mut huge_string = bytes.clone();
        huge_string[add(string_offset, 1)?..add(string_offset, 5)?]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(RecordView::new(&huge_string).is_err());
        Ok(())
    }

    #[test]
    fn corrupt_record_id_and_decimal_are_rejected() -> Result<()> {
        let (encoder, _) = all_types_encoder()?;
        let bytes = encoder.finish()?;
        let view = RecordView::new(&bytes)?;
        let decimal_offset = view.offset_at(4)?;
        let record_offset = view.offset_at(8)?;

        let mut bad_scale = bytes.clone();
        bad_scale[add(decimal_offset, DECIMAL_SCALE_OFFSET)?] = Decimal::MAX_SCALE + 1;
        assert!(matches!(
            RecordView::new(&bad_scale),
            Err(TakyonicError::InvalidDecimalScale { .. })
        ));

        let mut bad_key_len = bytes.clone();
        bad_key_len[add(record_offset, 5)?..add(record_offset, 9)?]
            .copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(RecordView::new(&bad_key_len).is_err());
        Ok(())
    }

    #[test]
    fn encoder_reset_reuses_capacity_and_produces_identical_bytes() -> Result<()> {
        let (mut encoder, _) = all_types_encoder()?;
        let first = encoder.finish()?;
        let capacity = first.capacity();

        encoder.reset();
        assert_eq!(encoder.field_count(), 0);
        assert!(encoder.is_empty());
        let (again, _) = all_types_encoder()?;
        encoder.payload = again.payload;
        encoder.offsets = again.offsets;
        let second = encoder.finish()?;

        assert_eq!(first, second);
        assert!(second.capacity() >= capacity);

        let mut reused = Vec::with_capacity(first.len());
        encoder.finish_into(&mut reused)?;
        assert_eq!(reused, first);
        Ok(())
    }

    #[test]
    fn encoder_rejects_field_count_above_u16_limit() -> Result<()> {
        let mut encoder = RecordEncoder::new();
        for _ in 0..MAX_FIELD_COUNT {
            encoder.push_null()?;
        }
        assert_eq!(encoder.field_count(), MAX_FIELD_COUNT);
        assert!(matches!(
            encoder.push_null(),
            Err(TakyonicError::TooManyFields { .. })
        ));
        Ok(())
    }

    #[test]
    fn million_records_round_trip_without_reallocation() -> Result<()> {
        const RECORDS: i64 = 1_000_000;
        let mut encoder = RecordEncoder::with_capacity(64, 4);
        let mut buffer = Vec::with_capacity(64);
        let mut capacity = 0;

        for index in 0..RECORDS {
            encoder.reset();
            encoder.push_int64(index)?.push_str("zero-copy")?;
            encoder.finish_into(&mut buffer)?;
            if index == 0 {
                capacity = buffer.capacity();
            }
            let view = RecordView::new(&buffer)?;
            match view.get(0)? {
                FieldValue::Int64(value) => assert_eq!(value, index),
                other => panic!("expected int64, got {other:?}"),
            }
            assert_eq!(view.get(1)?.as_str(), Some("zero-copy"));
        }

        assert_eq!(buffer.capacity(), capacity);
        Ok(())
    }
}
