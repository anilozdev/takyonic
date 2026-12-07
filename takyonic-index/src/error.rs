//! Structured errors for the unified index layer.

use std::error::Error;
use std::fmt;

use takyonic_core::TakyonicError;
use takyonic_storage::StorageError;

/// Result alias used throughout `takyonic-index`.
pub type Result<T> = std::result::Result<T, IndexError>;

/// Failures produced by secondary, graph, full-text, and vector indexes.
#[derive(Debug)]
#[non_exhaustive]
pub enum IndexError {
    /// Storage layer failure (all index writes share the MVCC transaction).
    Storage(StorageError),
    /// Core codec failure.
    Core(TakyonicError),
    /// A UNIQUE constraint was violated.
    UniqueConflict {
        /// Index name.
        index: String,
        /// Encoded tuple that was duplicated.
        tuple: Vec<u8>,
    },
    /// Argument has an invalid shape (wrong arity, dimension, metric, etc.).
    InvalidArgument {
        /// Explanation.
        message: String,
    },
    /// Persisted index metadata is malformed.
    Corrupt {
        /// Explanation.
        message: String,
    },
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(err) => write!(f, "storage error: {err}"),
            Self::Core(err) => write!(f, "core error: {err}"),
            Self::UniqueConflict { index, tuple } => write!(
                f,
                "UNIQUE index '{index}' rejects duplicate tuple {:?}",
                String::from_utf8_lossy(tuple)
            ),
            Self::InvalidArgument { message } => write!(f, "invalid index argument: {message}"),
            Self::Corrupt { message } => write!(f, "corrupt index data: {message}"),
        }
    }
}

impl Error for IndexError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(err) => Some(err),
            Self::Core(err) => Some(err),
            _ => None,
        }
    }
}

impl From<StorageError> for IndexError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<TakyonicError> for IndexError {
    fn from(err: TakyonicError) -> Self {
        Self::Core(err)
    }
}

impl From<std::io::Error> for IndexError {
    fn from(err: std::io::Error) -> Self {
        Self::Storage(StorageError::Io(err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_sources() {
        let err = IndexError::UniqueConflict {
            index: "ix".to_owned(),
            tuple: b"abc".to_vec(),
        };
        assert!(err.to_string().contains("UNIQUE index"));
        assert!(err.source().is_none());
        let storage = IndexError::from(StorageError::InvalidArgument {
            message: "x".into(),
        });
        assert!(storage.source().is_some());
    }
}
