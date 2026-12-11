//! Structured errors for network, protocol, and cluster layers.

use std::error::Error;
use std::fmt;

use takyonic_query::QueryError;

/// Result alias used throughout `takyonic-net`.
pub type Result<T> = std::result::Result<T, NetError>;

/// Failures produced by the embedded facade, wire protocol, and Raft layer.
#[derive(Debug)]
#[non_exhaustive]
pub enum NetError {
    /// Standard I/O failure.
    Io(std::io::Error),
    /// Query engine failure.
    Query(QueryError),
    /// Malformed or unsupported binary frame.
    Protocol {
        /// Explanation.
        message: String,
    },
    /// PostgreSQL wire protocol violation.
    Pg {
        /// Explanation.
        message: String,
    },
    /// Raft/cluster failure.
    Raft {
        /// Explanation.
        message: String,
    },
    /// Server or client has been shut down.
    Closed,
    /// A statement was sent inside a transaction that already failed; only
    /// `COMMIT` / `ROLLBACK` are accepted until the block ends (`25P02`).
    InFailedTransaction,
}

impl NetError {
    /// PostgreSQL SQLSTATE reported in `ErrorResponse` messages.
    #[must_use]
    pub const fn sqlstate(&self) -> &'static str {
        match self {
            Self::Query(error) => error.sqlstate(),
            Self::InFailedTransaction => "25P02",
            _ => "42000",
        }
    }
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Query(err) => write!(f, "query error: {err}"),
            Self::Protocol { message } => write!(f, "protocol error: {message}"),
            Self::Pg { message } => write!(f, "pgwire error: {message}"),
            Self::Raft { message } => write!(f, "raft error: {message}"),
            Self::Closed => write!(f, "connection closed"),
            Self::InFailedTransaction => write!(
                f,
                "current transaction is aborted, commands ignored until end of transaction block"
            ),
        }
    }
}

impl Error for NetError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Query(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for NetError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<QueryError> for NetError {
    fn from(err: QueryError) -> Self {
        Self::Query(err)
    }
}

impl From<String> for NetError {
    fn from(message: String) -> Self {
        Self::Protocol { message }
    }
}

impl From<&str> for NetError {
    fn from(message: &str) -> Self {
        Self::Protocol {
            message: message.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_sources() {
        let err = NetError::Protocol {
            message: "bad".into(),
        };
        assert_eq!(err.to_string(), "protocol error: bad");
        assert!(err.source().is_none());
        let io = NetError::from(std::io::Error::other("x"));
        assert!(io.source().is_some());
    }
}
