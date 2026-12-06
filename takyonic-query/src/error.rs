//! Structured errors for TQL parsing, planning, and execution.

use std::error::Error;
use std::fmt;

use takyonic_core::TakyonicError;
use takyonic_storage::StorageError;

use crate::lexer::Span;

/// Result alias used throughout `takyonic-query`.
pub type Result<T> = std::result::Result<T, QueryError>;

/// Every failure produced by the TQL front end and bytecode VM.
#[derive(Debug)]
#[non_exhaustive]
pub enum QueryError {
    /// Lexical error with an exact source span.
    Lex {
        /// Human-readable message.
        message: String,
        /// Source span where the error occurred.
        span: Span,
    },
    /// Syntax error with an exact source span.
    Syntax {
        /// Human-readable message.
        message: String,
        /// Source span where the error occurred.
        span: Span,
    },
    /// Semantic error (unknown field, type mismatch, bad schema).
    Semantic {
        /// Human-readable message.
        message: String,
    },
    /// Storage layer failure.
    Storage(StorageError),
    /// Index layer failure.
    Index(takyonic_index::IndexError),
    /// Core codec failure.
    Core(TakyonicError),
    /// A table or field is missing.
    NotFound {
        /// Human-readable description.
        message: String,
    },
    /// Backup snapshot export failed.
    Backup {
        /// Human-readable reason.
        message: String,
    },
    /// Snapshot restore validation or installation failed.
    Restore {
        /// Human-readable reason.
        message: String,
    },
    /// A positional parameter is invalid or out of range.
    Parameter {
        /// 1-based placeholder index.
        index: usize,
        /// Number of values supplied by the caller.
        supplied: usize,
    },
    /// The statement is recognised but not yet supported by this phase.
    Unsupported {
        /// Human-readable description.
        message: String,
    },
    /// Internal consistency failure in planner or VM.
    Internal {
        /// Human-readable description.
        message: String,
    },
    /// A mutating statement was attempted in a read-only transaction.
    ReadOnlyTransaction {
        /// Human-readable description.
        message: String,
    },
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lex { message, span } => {
                write!(f, "lex error at {span}: {message}")
            }
            Self::Syntax { message, span } => {
                write!(f, "syntax error at {span}: {message}")
            }
            Self::Semantic { message }
            | Self::NotFound { message }
            | Self::Unsupported { message }
            | Self::Internal { message }
            | Self::ReadOnlyTransaction { message } => write!(f, "{message}"),
            Self::Backup { message } => write!(f, "backup error: {message}"),
            Self::Restore { message } => write!(f, "restore error: {message}"),
            Self::Parameter { index, supplied } => write!(
                f,
                "parameter ${index} is out of range ({supplied} values supplied)"
            ),
            Self::Storage(err) => write!(f, "storage error: {err}"),
            Self::Index(err) => write!(f, "index error: {err}"),
            Self::Core(err) => write!(f, "core error: {err}"),
        }
    }
}

impl QueryError {
    /// PostgreSQL SQLSTATE exposed to wire clients.
    ///
    /// Snapshot-isolation write conflicts surface as `40001`
    /// (`serialization_failure`) so drivers and application retry loops can
    /// detect them; read-only violations use `25006`. Everything else stays
    /// under the generic `42000` syntax/error-or-access-rule class.
    #[must_use]
    pub const fn sqlstate(&self) -> &'static str {
        match self {
            Self::Storage(StorageError::WriteConflict { .. }) => "40001",
            Self::ReadOnlyTransaction { .. } => "25006",
            _ => "42000",
        }
    }
}

impl Error for QueryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(err) => Some(err),
            Self::Index(err) => Some(err),
            Self::Core(err) => Some(err),
            _ => None,
        }
    }
}

impl From<StorageError> for QueryError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl From<takyonic_index::IndexError> for QueryError {
    fn from(err: takyonic_index::IndexError) -> Self {
        Self::Index(err)
    }
}

impl From<TakyonicError> for QueryError {
    fn from(err: TakyonicError) -> Self {
        Self::Core(err)
    }
}

impl From<std::io::Error> for QueryError {
    fn from(err: std::io::Error) -> Self {
        Self::Storage(StorageError::Io(err))
    }
}

impl From<String> for QueryError {
    fn from(message: String) -> Self {
        Self::Internal { message }
    }
}

impl From<&str> for QueryError {
    fn from(message: &str) -> Self {
        Self::Internal {
            message: message.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_display_and_chain() {
        let syntax = QueryError::Syntax {
            message: "expected IDENT".to_owned(),
            span: Span::new(2, 5, 1, 3),
        };
        assert_eq!(
            syntax.to_string(),
            "syntax error at 1:3 (2..5): expected IDENT"
        );
        assert!(syntax.source().is_none());

        let storage = QueryError::from(StorageError::InvalidArgument {
            message: "bad".to_owned(),
        });
        assert!(storage.to_string().contains("storage error"));
        assert!(storage.source().is_some());
    }
}
