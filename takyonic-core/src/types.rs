//! Core data types for the Takyonic data model.
//!
//! Every type in this module is dependency-free and built from `std` primitives.
//! [`Value`] is the owned representation used by callers, while [`FieldValue`]
//! is the borrowed, zero-copy representation returned by a record view.

use core::fmt;
use std::str::FromStr;

use crate::error::{Result, TakyonicError};

/// Type tag for [`FieldType::Null`].
pub const TYPE_TAG_NULL: u8 = 0x00;
/// Type tag for [`FieldType::Bool`].
pub const TYPE_TAG_BOOL: u8 = 0x01;
/// Type tag for [`FieldType::Int64`].
pub const TYPE_TAG_INT64: u8 = 0x02;
/// Type tag for [`FieldType::Float64`].
pub const TYPE_TAG_FLOAT64: u8 = 0x03;
/// Type tag for [`FieldType::Decimal`].
pub const TYPE_TAG_DECIMAL: u8 = 0x04;
/// Type tag for [`FieldType::String`].
pub const TYPE_TAG_STRING: u8 = 0x05;
/// Type tag for [`FieldType::Bytes`].
pub const TYPE_TAG_BYTES: u8 = 0x06;
/// Type tag for [`FieldType::Timestamp`].
pub const TYPE_TAG_TIMESTAMP: u8 = 0x07;
/// Type tag for [`FieldType::RecordId`].
pub const TYPE_TAG_RECORD_ID: u8 = 0x08;
/// Type tag for [`FieldType::Vector`].
pub const TYPE_TAG_VECTOR: u8 = 0x09;

/// Logical column types supported by the v1 binary record format.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum FieldType {
    /// The SQL/document null value (zero-length payload).
    Null,
    /// A boolean.
    Bool,
    /// A signed 64-bit integer.
    Int64,
    /// An IEEE-754 double-precision float.
    Float64,
    /// A fixed-precision decimal (`mantissa * 10^-scale`).
    Decimal,
    /// A UTF-8 string.
    String,
    /// An opaque byte string.
    Bytes,
    /// Nanoseconds since the Unix epoch.
    Timestamp,
    /// A direct table/key record link.
    RecordId,
    /// A fixed-size `f32` vector for similarity search.
    Vector,
}

impl FieldType {
    /// All field types in tag order.
    pub const ALL: [Self; 10] = [
        Self::Null,
        Self::Bool,
        Self::Int64,
        Self::Float64,
        Self::Decimal,
        Self::String,
        Self::Bytes,
        Self::Timestamp,
        Self::RecordId,
        Self::Vector,
    ];

    /// Returns the one-byte tag used in the record payload.
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Null => TYPE_TAG_NULL,
            Self::Bool => TYPE_TAG_BOOL,
            Self::Int64 => TYPE_TAG_INT64,
            Self::Float64 => TYPE_TAG_FLOAT64,
            Self::Decimal => TYPE_TAG_DECIMAL,
            Self::String => TYPE_TAG_STRING,
            Self::Bytes => TYPE_TAG_BYTES,
            Self::Timestamp => TYPE_TAG_TIMESTAMP,
            Self::RecordId => TYPE_TAG_RECORD_ID,
            Self::Vector => TYPE_TAG_VECTOR,
        }
    }

    /// Decodes a tag byte, rejecting values outside the v1 specification.
    pub const fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            TYPE_TAG_NULL => Ok(Self::Null),
            TYPE_TAG_BOOL => Ok(Self::Bool),
            TYPE_TAG_INT64 => Ok(Self::Int64),
            TYPE_TAG_FLOAT64 => Ok(Self::Float64),
            TYPE_TAG_DECIMAL => Ok(Self::Decimal),
            TYPE_TAG_STRING => Ok(Self::String),
            TYPE_TAG_BYTES => Ok(Self::Bytes),
            TYPE_TAG_TIMESTAMP => Ok(Self::Timestamp),
            TYPE_TAG_RECORD_ID => Ok(Self::RecordId),
            TYPE_TAG_VECTOR => Ok(Self::Vector),
            _ => Err(TakyonicError::UnknownTypeTag { tag }),
        }
    }

    /// Returns a stable lowercase name for the type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool => "bool",
            Self::Int64 => "int64",
            Self::Float64 => "float64",
            Self::Decimal => "decimal",
            Self::String => "string",
            Self::Bytes => "bytes",
            Self::Timestamp => "timestamp",
            Self::RecordId => "record_id",
            Self::Vector => "vector",
        }
    }
}

impl fmt::Display for FieldType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<u8> for FieldType {
    type Error = TakyonicError;

    fn try_from(tag: u8) -> Result<Self> {
        Self::from_tag(tag)
    }
}

/// Fixed-precision decimal: `mantissa * 10^(-scale)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Decimal {
    mantissa: i128,
    scale: u8,
}

impl Decimal {
    /// Largest scale representable by the v1 format.
    pub const MAX_SCALE: u8 = 18;

    /// Creates a decimal, rejecting scales above [`Decimal::MAX_SCALE`].
    pub fn new(mantissa: i128, scale: u8) -> Result<Self> {
        if scale > Self::MAX_SCALE {
            return Err(TakyonicError::InvalidDecimalScale { scale });
        }
        Ok(Self { mantissa, scale })
    }

    /// Returns the unscaled integer mantissa.
    #[must_use]
    pub const fn mantissa(self) -> i128 {
        self.mantissa
    }

    /// Returns the number of fractional decimal digits.
    #[must_use]
    pub const fn scale(self) -> u8 {
        self.scale
    }

    /// Approximates the decimal as a float (for display/analytics only).
    #[must_use]
    pub fn as_f64(self) -> f64 {
        let divisor = 10_f64.powi(i32::from(self.scale));
        self.mantissa as f64 / divisor
    }
}

/// Nanoseconds since the Unix epoch (`1970-01-01T00:00:00Z`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp(i64);

impl Timestamp {
    /// Creates a timestamp from nanoseconds since the Unix epoch.
    #[must_use]
    pub const fn from_nanos(nanos: i64) -> Self {
        Self(nanos)
    }

    /// Creates a timestamp from milliseconds since the Unix epoch.
    pub fn from_millis(millis: i64) -> Result<Self> {
        let nanos = millis
            .checked_mul(1_000_000)
            .ok_or(TakyonicError::Overflow)?;
        Ok(Self(nanos))
    }

    /// Creates a timestamp from whole seconds since the Unix epoch.
    pub fn from_secs(secs: i64) -> Result<Self> {
        let nanos = secs
            .checked_mul(1_000_000_000)
            .ok_or(TakyonicError::Overflow)?;
        Ok(Self(nanos))
    }

    /// Returns the timestamp in nanoseconds since the Unix epoch.
    #[must_use]
    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    /// Returns the timestamp in whole milliseconds since the Unix epoch.
    #[must_use]
    pub const fn as_millis(self) -> i64 {
        self.0 / 1_000_000
    }

    /// Returns the timestamp in whole seconds since the Unix epoch.
    #[must_use]
    pub const fn as_secs(self) -> i64 {
        self.0 / 1_000_000_000
    }
}

/// Numeric identifier of a table inside a Takyonic database.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TableId(u32);

impl TableId {
    /// Creates a table identifier from its numeric value.
    #[must_use]
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Returns the numeric table identifier.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    /// Returns the big-endian encoding used by [`RecordId::encode_key`].
    #[must_use]
    pub const fn to_be_bytes(self) -> [u8; 4] {
        self.0.to_be_bytes()
    }

    /// Decodes a big-endian table identifier.
    #[must_use]
    pub const fn from_be_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_be_bytes(bytes))
    }
}

impl fmt::Display for TableId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Owned direct record link: a table identifier plus a raw key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordId {
    table_id: TableId,
    key_bytes: Vec<u8>,
}

impl RecordId {
    /// Creates a record identifier from a table and an owned key.
    #[must_use]
    pub fn new(table_id: TableId, key_bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            table_id,
            key_bytes: key_bytes.into(),
        }
    }

    /// Returns the table identifier.
    #[must_use]
    pub const fn table_id(&self) -> TableId {
        self.table_id
    }

    /// Returns the raw key bytes.
    #[must_use]
    pub fn key_bytes(&self) -> &[u8] {
        &self.key_bytes
    }

    /// Borrows this record identifier for zero-copy field decoding.
    #[must_use]
    pub fn as_ref(&self) -> RecordIdRef<'_> {
        RecordIdRef {
            table_id: self.table_id,
            key_bytes: &self.key_bytes,
        }
    }

    /// Returns the length of the deterministic key encoding.
    pub fn encoded_len(&self) -> Result<usize> {
        encoded_key_len(self.key_bytes.len())
    }

    /// Encodes the key as `[table_id: 4 BE][key_len: 4 BE][key bytes]`.
    ///
    /// Big-endian integers make byte-wise ordering identical to
    /// `(table_id, key)` ordering, which is required by prefix/index scans.
    pub fn encode_key(&self) -> Result<Vec<u8>> {
        encode_key_parts(self.table_id, &self.key_bytes)
    }
}

/// Borrowed counterpart of [`RecordId`], produced by zero-copy record views.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RecordIdRef<'a> {
    table_id: TableId,
    key_bytes: &'a [u8],
}

impl<'a> RecordIdRef<'a> {
    /// Creates a borrowed record identifier.
    #[must_use]
    pub const fn new(table_id: TableId, key_bytes: &'a [u8]) -> Self {
        Self {
            table_id,
            key_bytes,
        }
    }

    /// Returns the table identifier.
    #[must_use]
    pub const fn table_id(self) -> TableId {
        self.table_id
    }

    /// Returns the borrowed key bytes.
    #[must_use]
    pub const fn key_bytes(self) -> &'a [u8] {
        self.key_bytes
    }

    /// Materialises an owned [`RecordId`] (the only allocating conversion).
    #[must_use]
    pub fn to_owned(self) -> RecordId {
        RecordId::new(self.table_id, self.key_bytes)
    }

    /// Returns the length of the deterministic key encoding.
    pub fn encoded_len(self) -> Result<usize> {
        encoded_key_len(self.key_bytes.len())
    }

    /// Encodes the key exactly as [`RecordId::encode_key`] does.
    pub fn encode_key(self) -> Result<Vec<u8>> {
        encode_key_parts(self.table_id, self.key_bytes)
    }
}

impl PartialEq<RecordId> for RecordIdRef<'_> {
    fn eq(&self, other: &RecordId) -> bool {
        self.table_id == other.table_id && self.key_bytes == other.key_bytes()
    }
}

impl PartialEq<RecordIdRef<'_>> for RecordId {
    fn eq(&self, other: &RecordIdRef<'_>) -> bool {
        self.as_ref() == *other
    }
}

fn encoded_key_len(key_len: usize) -> Result<usize> {
    let _ = u32::try_from(key_len).map_err(|_| TakyonicError::Overflow)?;
    8usize.checked_add(key_len).ok_or(TakyonicError::Overflow)
}

fn encode_key_parts(table_id: TableId, key_bytes: &[u8]) -> Result<Vec<u8>> {
    let key_len = u32::try_from(key_bytes.len()).map_err(|_| TakyonicError::Overflow)?;
    let total = encoded_key_len(key_bytes.len())?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&table_id.to_be_bytes());
    out.extend_from_slice(&key_len.to_be_bytes());
    out.extend_from_slice(key_bytes);
    Ok(out)
}

/// A borrowed, fixed-size `f32` vector.
///
/// Values are decoded from little-endian bytes on access; no byte slice is
/// ever reinterpreted as an `f32` slice (which would require `unsafe`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct VectorRef<'a> {
    bytes: &'a [u8],
    len: usize,
}

impl<'a> VectorRef<'a> {
    /// Wraps a validated little-endian `f32` byte buffer.
    ///
    /// `bytes.len()` must be exactly `len * 4`; callers inside this crate
    /// establish that invariant during record validation.
    #[must_use]
    pub const fn new(bytes: &'a [u8], len: usize) -> Self {
        Self { bytes, len }
    }

    /// Number of vector elements.
    #[must_use]
    pub const fn len(self) -> usize {
        self.len
    }

    /// Returns `true` when the vector has no elements.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// Returns the element at `index`, or `None` when out of range.
    #[must_use]
    pub fn get(self, index: usize) -> Option<f32> {
        if index >= self.len {
            return None;
        }
        let start = index.checked_mul(4)?;
        let chunk = self.bytes.get(start..start.checked_add(4)?)?;
        let mut raw = [0_u8; 4];
        raw.copy_from_slice(chunk);
        Some(f32::from_le_bytes(raw))
    }

    /// Iterates over the decoded `f32` values without allocating.
    pub fn iter(self) -> impl Iterator<Item = f32> + 'a {
        self.bytes.chunks_exact(4).map(|chunk| {
            let mut raw = [0_u8; 4];
            raw.copy_from_slice(chunk);
            f32::from_le_bytes(raw)
        })
    }
}

/// Owned value stored in a record or produced by a query.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// The null value.
    Null,
    /// A boolean.
    Bool(bool),
    /// A signed 64-bit integer.
    Int64(i64),
    /// An IEEE-754 double-precision float.
    Float64(f64),
    /// A fixed-precision decimal.
    Decimal(Decimal),
    /// A UTF-8 string.
    String(String),
    /// An opaque byte string.
    Bytes(Vec<u8>),
    /// Nanoseconds since the Unix epoch.
    Timestamp(Timestamp),
    /// A direct table/key record link.
    RecordId(RecordId),
    /// A dense `f32` vector.
    Vector(Vec<f32>),
}

impl Value {
    /// Returns the logical type of this value.
    #[must_use]
    pub const fn field_type(&self) -> FieldType {
        match self {
            Self::Null => FieldType::Null,
            Self::Bool(_) => FieldType::Bool,
            Self::Int64(_) => FieldType::Int64,
            Self::Float64(_) => FieldType::Float64,
            Self::Decimal(_) => FieldType::Decimal,
            Self::String(_) => FieldType::String,
            Self::Bytes(_) => FieldType::Bytes,
            Self::Timestamp(_) => FieldType::Timestamp,
            Self::RecordId(_) => FieldType::RecordId,
            Self::Vector(_) => FieldType::Vector,
        }
    }

    /// Returns `true` when this is the null value.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int64(value)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Float64(value)
    }
}

impl From<Vec<u8>> for Value {
    fn from(value: Vec<u8>) -> Self {
        Self::Bytes(value)
    }
}

impl From<Timestamp> for Value {
    fn from(value: Timestamp) -> Self {
        Self::Timestamp(value)
    }
}

impl From<RecordId> for Value {
    fn from(value: RecordId) -> Self {
        Self::RecordId(value)
    }
}

/// Borrowed, zero-copy counterpart of [`Value`].
///
/// Strings, byte strings, record keys, and vectors point directly into the
/// original record buffer. No heap allocation occurs while reading a field.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum FieldValue<'a> {
    /// The null value.
    Null,
    /// A boolean.
    Bool(bool),
    /// A signed 64-bit integer.
    Int64(i64),
    /// An IEEE-754 double-precision float.
    Float64(f64),
    /// A fixed-precision decimal.
    Decimal(Decimal),
    /// A borrowed UTF-8 string.
    String(&'a str),
    /// A borrowed byte string.
    Bytes(&'a [u8]),
    /// Nanoseconds since the Unix epoch.
    Timestamp(Timestamp),
    /// A borrowed direct record link.
    RecordId(RecordIdRef<'a>),
    /// A borrowed dense `f32` vector.
    Vector(VectorRef<'a>),
}

impl<'a> FieldValue<'a> {
    /// Returns the logical type of this borrowed value.
    #[must_use]
    pub const fn field_type(&self) -> FieldType {
        match self {
            Self::Null => FieldType::Null,
            Self::Bool(_) => FieldType::Bool,
            Self::Int64(_) => FieldType::Int64,
            Self::Float64(_) => FieldType::Float64,
            Self::Decimal(_) => FieldType::Decimal,
            Self::String(_) => FieldType::String,
            Self::Bytes(_) => FieldType::Bytes,
            Self::Timestamp(_) => FieldType::Timestamp,
            Self::RecordId(_) => FieldType::RecordId,
            Self::Vector(_) => FieldType::Vector,
        }
    }

    /// Returns the borrowed string, if this field is a string.
    #[must_use]
    pub const fn as_str(&self) -> Option<&'a str> {
        match self {
            Self::String(value) => Some(*value),
            _ => None,
        }
    }

    /// Returns the borrowed bytes, if this field is a byte string.
    #[must_use]
    pub const fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(value) => Some(*value),
            _ => None,
        }
    }

    /// Materialises an owned [`Value`] (allocating for variable-length data).
    #[must_use]
    pub fn to_owned(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(value) => Value::Bool(*value),
            Self::Int64(value) => Value::Int64(*value),
            Self::Float64(value) => Value::Float64(*value),
            Self::Decimal(value) => Value::Decimal(*value),
            Self::String(value) => Value::String((*value).to_owned()),
            Self::Bytes(value) => Value::Bytes((*value).to_vec()),
            Self::Timestamp(value) => Value::Timestamp(*value),
            Self::RecordId(value) => Value::RecordId(RecordIdRef::to_owned(*value)),
            Self::Vector(value) => Value::Vector(value.iter().collect()),
        }
    }
}

/// Per-table schema enforcement mode.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
pub enum SchemaMode {
    /// All fields and types must be predefined; undeclared fields are rejected.
    Strict,
    /// Declared fields are strictly typed; extra dynamic fields are allowed.
    #[default]
    Hybrid,
    /// Fully schemaless document records.
    Flexible,
}

impl SchemaMode {
    /// Returns the canonical TQL spelling of the mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "STRICT",
            Self::Hybrid => "HYBRID",
            Self::Flexible => "FLEXIBLE",
        }
    }
}

impl fmt::Display for SchemaMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SchemaMode {
    type Err = TakyonicError;

    fn from_str(input: &str) -> Result<Self> {
        match input.to_ascii_uppercase().as_str() {
            "STRICT" => Ok(Self::Strict),
            "HYBRID" => Ok(Self::Hybrid),
            "FLEXIBLE" => Ok(Self::Flexible),
            _ => Err(TakyonicError::InvalidSchemaMode {
                value: input.to_owned(),
            }),
        }
    }
}

impl TryFrom<&str> for SchemaMode {
    type Error = TakyonicError;

    fn try_from(value: &str) -> Result<Self> {
        Self::from_str(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_types_round_trip_through_tags() {
        for field_type in FieldType::ALL {
            assert_eq!(
                FieldType::from_tag(field_type.tag()).expect("declared tag"),
                field_type
            );
        }
        assert!(matches!(
            FieldType::from_tag(0xFF),
            Err(TakyonicError::UnknownTypeTag { tag: 0xFF })
        ));
        assert_eq!(FieldType::Int64.to_string(), "int64");
    }

    #[test]
    fn record_id_key_encoding_is_deterministic_and_ordered() -> Result<()> {
        let small = RecordId::new(TableId::new(1), b"abc");
        let expected = [
            0, 0, 0, 1, // table id, big endian
            0, 0, 0, 3, // key length, big endian
            b'a', b'b', b'c',
        ];
        assert_eq!(small.encode_key()?, expected.to_vec());
        assert_eq!(small.encode_key()?, small.as_ref().encode_key()?);
        assert_eq!(small.encoded_len()?, expected.len());
        assert_eq!(small.encoded_len()?, small.as_ref().encoded_len()?);

        let other_table = RecordId::new(TableId::new(2), b"aaa");
        let longer_key = RecordId::new(TableId::new(1), b"abd");
        assert!(small < longer_key);
        assert!(longer_key < other_table);
        assert!(small.encode_key()? < longer_key.encode_key()?);
        assert!(longer_key.encode_key()? < other_table.encode_key()?);

        let borrowed = small.as_ref();
        assert!(borrowed == small);
        assert!(small == borrowed);
        assert_eq!(borrowed.to_owned(), small);
        assert_eq!(borrowed.table_id(), TableId::new(1));
        assert_eq!(borrowed.key_bytes(), b"abc");
        Ok(())
    }

    #[test]
    fn timestamp_conversions_are_exact() -> Result<()> {
        let ts = Timestamp::from_millis(1_700_000_000_123)?;
        assert_eq!(ts.as_nanos(), 1_700_000_000_123_000_000);
        assert_eq!(ts.as_millis(), 1_700_000_000_123);
        assert_eq!(
            Timestamp::from_secs(1_700_000_000)?.as_secs(),
            1_700_000_000
        );
        assert!(Timestamp::from_millis(i64::MAX).is_err());
        Ok(())
    }

    #[test]
    fn decimal_validates_scale() -> Result<()> {
        let dec = Decimal::new(-12345, 3)?;
        assert_eq!(dec.mantissa(), -12345);
        assert_eq!(dec.scale(), 3);
        assert!((dec.as_f64() - -12.345).abs() < f64::EPSILON);
        assert!(Decimal::new(1, Decimal::MAX_SCALE + 1).is_err());
        Ok(())
    }

    #[test]
    fn schema_modes_parse_case_insensitively() -> Result<()> {
        assert_eq!("strict".parse::<SchemaMode>()?, SchemaMode::Strict);
        assert_eq!("Hybrid".parse::<SchemaMode>()?, SchemaMode::Hybrid);
        assert_eq!("FLEXIBLE".parse::<SchemaMode>()?, SchemaMode::Flexible);
        assert!(matches!(
            "other".parse::<SchemaMode>(),
            Err(TakyonicError::InvalidSchemaMode { .. })
        ));
        assert_eq!(SchemaMode::default(), SchemaMode::Hybrid);
        Ok(())
    }

    #[test]
    fn vector_ref_decodes_floats_without_alignment_requirements() {
        let bytes = [1.5_f32.to_le_bytes(), (-2.25_f32).to_le_bytes()].concat();
        let vector = VectorRef::new(&bytes, 2);
        assert_eq!(vector.len(), 2);
        assert!(!vector.is_empty());
        assert_eq!(vector.get(0), Some(1.5));
        assert_eq!(vector.get(1), Some(-2.25));
        assert_eq!(vector.get(2), None);
        assert_eq!(vector.iter().collect::<Vec<f32>>(), vec![1.5, -2.25]);
    }

    #[test]
    fn field_value_to_owned_matches_owned_value() {
        let borrowed = FieldValue::String("hello");
        assert_eq!(borrowed.to_owned(), Value::String("hello".to_owned()));
        assert_eq!(borrowed.field_type(), FieldType::String);
        assert_eq!(borrowed.as_str(), Some("hello"));
        assert!(Value::Null.is_null());
        assert_eq!(Value::from(7_i64), Value::Int64(7));
    }
}
