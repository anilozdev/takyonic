//! Structured, dependency-free error types shared by every Takyonic crate.

use std::error::Error;
use std::fmt;

/// The result type used throughout Takyonic.
pub type Result<T> = std::result::Result<T, TakyonicError>;

/// Backwards-compatible short alias for [`TakyonicError`].
pub type TakyonError = TakyonicError;

/// Every failure produced by the core data model and binary record codec.
///
/// The enum is deliberately self-contained: it depends only on `std`, carries
/// enough context to diagnose corrupt on-disk bytes, and never panics.
#[derive(Debug)]
#[non_exhaustive]
pub enum TakyonicError {
    /// A caller-supplied byte slice is smaller than the minimum record header.
    BufferTooShort {
        /// Minimum number of bytes required.
        expected: usize,
        /// Number of bytes actually supplied.
        actual: usize,
    },
    /// The length declared in the record header disagrees with the slice length.
    LengthMismatch {
        /// Length declared in the header.
        expected: usize,
        /// Actual slice length.
        actual: usize,
    },
    /// A size computation would overflow the platform's `usize`/`u32` range.
    Overflow,
    /// A record's total length is not a multiple of the required alignment.
    MisalignedRecord {
        /// The offending length.
        record_len: usize,
    },
    /// A field offset is not a multiple of [`crate::record::FIELD_ALIGNMENT`].
    MisalignedOffset {
        /// Zero-based field index.
        field: usize,
        /// The offending absolute byte offset.
        offset: usize,
    },
    /// The record magic bytes do not match `TK`.
    InvalidMagic {
        /// The bytes that were found.
        found: [u8; 2],
    },
    /// The record format version is not supported by this build.
    UnsupportedVersion {
        /// The version byte found in the header.
        version: u8,
    },
    /// Reserved flag bits are set in a v1 record.
    UnsupportedFlags {
        /// The flag byte found in the header.
        flags: u8,
    },
    /// The two reserved header bytes are not zero.
    NonZeroReserved {
        /// The reserved value found in the header.
        reserved: u16,
    },
    /// The record declares more fields than the format can address.
    TooManyFields {
        /// Declared field count.
        count: usize,
        /// Largest supported field count.
        limit: usize,
    },
    /// A requested field index is outside the record's field table.
    FieldIndexOutOfBounds {
        /// Requested zero-based field index.
        index: usize,
        /// Number of fields in the record.
        field_count: usize,
    },
    /// An offset table entry points outside the record.
    OffsetOutOfBounds {
        /// Zero-based field index.
        field: usize,
        /// The offending absolute byte offset.
        offset: usize,
        /// Total record length.
        record_len: usize,
    },
    /// Offset table entries must be strictly increasing.
    NonMonotonicOffsets {
        /// Zero-based field index of the offending entry.
        field: usize,
        /// Previous field's offset.
        previous: usize,
        /// Current field's offset.
        offset: usize,
    },
    /// The gap between two fields is not the canonical 4-byte padding.
    NonCanonicalPadding {
        /// Zero-based index of the preceding field.
        field: usize,
        /// Offset implied by the preceding field's encoded size.
        expected: usize,
        /// Offset found in the table.
        actual: usize,
    },
    /// A field's type tag is not defined in the v1 format.
    UnknownTypeTag {
        /// The unrecognised tag byte.
        tag: u8,
    },
    /// A boolean field contains a byte other than `0` or `1`.
    InvalidBoolByte {
        /// The offending byte.
        value: u8,
    },
    /// A decimal field declares an unsupported scale.
    InvalidDecimalScale {
        /// The offending scale byte.
        scale: u8,
    },
    /// A string field contains invalid UTF-8.
    InvalidUtf8 {
        /// Zero-based field index.
        field: usize,
    },
    /// A string that is not a recognised schema mode was supplied.
    InvalidSchemaMode {
        /// The unrecognised textual value.
        value: String,
    },
    /// A wrapped standard I/O failure (used by later storage phases).
    Io(std::io::Error),
}

impl fmt::Display for TakyonicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BufferTooShort { expected, actual } => {
                write!(f, "record buffer too short: expected at least {expected} bytes, got {actual}")
            }
            Self::LengthMismatch { expected, actual } => {
                write!(f, "record length mismatch: header declares {expected} bytes, buffer has {actual}")
            }
            Self::Overflow => write!(f, "record size computation overflowed"),
            Self::MisalignedRecord { record_len } => {
                write!(f, "record length {record_len} is not aligned to 4 bytes")
            }
            Self::MisalignedOffset { field, offset } => {
                write!(f, "field {field} offset {offset} is not aligned to 4 bytes")
            }
            Self::InvalidMagic { found } => {
                write!(f, "invalid record magic: expected [0x54, 0x4B], got {found:?}")
            }
            Self::UnsupportedVersion { version } => {
                write!(f, "unsupported record format version {version}")
            }
            Self::UnsupportedFlags { flags } => {
                write!(f, "unsupported record flags 0x{flags:02X}")
            }
            Self::NonZeroReserved { reserved } => {
                write!(f, "reserved header bytes must be zero, got {reserved:#06x}")
            }
            Self::TooManyFields { count, limit } => {
                write!(f, "record declares {count} fields, limit is {limit}")
            }
            Self::FieldIndexOutOfBounds { index, field_count } => write!(
                f,
                "field index {index} is outside a record with {field_count} fields"
            ),
            Self::OffsetOutOfBounds {
                field,
                offset,
                record_len,
            } => write!(
                f,
                "field {field} offset {offset} is outside record of {record_len} bytes"
            ),
            Self::NonMonotonicOffsets {
                field,
                previous,
                offset,
            } => write!(
                f,
                "field {field} offset {offset} is not greater than previous offset {previous}"
            ),
            Self::NonCanonicalPadding {
                field,
                expected,
                actual,
            } => write!(
                f,
                "field {field} has non-canonical padding: expected next offset {expected}, found {actual}"
            ),
            Self::UnknownTypeTag { tag } => write!(f, "unknown field type tag 0x{tag:02X}"),
            Self::InvalidBoolByte { value } => write!(f, "invalid boolean byte {value}"),
            Self::InvalidDecimalScale { scale } => {
                write!(f, "unsupported decimal scale {scale} (maximum is 18)")
            }
            Self::InvalidUtf8 { field } => write!(f, "field {field} is not valid UTF-8"),
            Self::InvalidSchemaMode { value } => write!(f, "unknown schema mode '{value}'"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl Error for TakyonicError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for TakyonicError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_source_are_stable() {
        let err = TakyonicError::BufferTooShort {
            expected: 12,
            actual: 3,
        };
        assert_eq!(
            err.to_string(),
            "record buffer too short: expected at least 12 bytes, got 3"
        );
        assert!(err.source().is_none());

        let io_err = TakyonicError::from(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing file",
        ));
        assert!(io_err.to_string().starts_with("I/O error: "));
        assert!(io_err.source().is_some());
    }
}
