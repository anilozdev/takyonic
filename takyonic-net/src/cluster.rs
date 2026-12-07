//! Key-range shard routing over embedded Takyonic engines.

use std::path::Path;

use takyonic_query::QueryResult;

use crate::embedded::{Row, Takyonic};
use crate::error::{NetError, Result};

/// Deterministic key-to-shard router.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ShardRouter {
    shards: usize,
}

impl ShardRouter {
    /// Creates a router over `shards` shards (at least one).
    #[must_use]
    pub const fn new(shards: usize) -> Self {
        Self {
            shards: if shards == 0 { 1 } else { shards },
        }
    }

    /// Number of shards.
    #[must_use]
    pub const fn len(self) -> usize {
        self.shards
    }

    /// Returns `true` when the router has no shards (never after construction).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        false
    }

    /// Stable shard index for a record key.
    #[must_use]
    pub fn shard_for(self, key: &str) -> usize {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for byte in key.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0100_0000_01B3);
        }
        (hash as usize) % self.shards
    }

    /// Extracts a routing key from a TQL statement.
    #[must_use]
    pub fn key_from_sql(self, sql: &str) -> Option<String> {
        let bytes = sql.as_bytes();
        // Direct `table:key` literals.
        for index in 0..bytes.len().saturating_sub(1) {
            if bytes[index] == b':' {
                let start = (0..index)
                    .rev()
                    .find(|position| {
                        !bytes[*position].is_ascii_alphanumeric() && bytes[*position] != b'_'
                    })
                    .map_or(0, |position| position + 1);
                let end = (index + 1..bytes.len())
                    .find(|position| {
                        !bytes[*position].is_ascii_alphanumeric() && bytes[*position] != b'_'
                    })
                    .unwrap_or(bytes.len());
                if start < index && end > index + 1 {
                    return Some(String::from_utf8_lossy(&bytes[index + 1..end]).into_owned());
                }
            }
        }
        // `WHERE id = 'key'` predicates.
        if let Some(position) = sql.find("id") {
            let rest = &sql[position + 2..];
            if let Some(equal) = rest.find('=') {
                let value = rest[equal + 1..].trim_start();
                if let Some(value) = value.strip_prefix('\'') {
                    if let Some(end) = value.find('\'') {
                        return Some(value[..end].to_owned());
                    }
                }
            }
        }
        // Fallback: route by the first quoted literal (INSERT ... VALUES).
        if let Some(start) = sql.find('\'') {
            if let Some(end) = sql[start + 1..].find('\'') {
                return Some(sql[start + 1..start + 1 + end].to_owned());
            }
        }
        None
    }

    /// Chooses a shard for a statement.
    #[must_use]
    pub fn route(self, sql: &str) -> usize {
        self.key_from_sql(sql).map_or(0, |key| self.shard_for(&key))
    }
}

/// Sharded cluster of embedded engines.
pub struct Cluster {
    shards: Vec<Takyonic>,
    router: ShardRouter,
}

impl Cluster {
    /// Opens `shards` databases under `base/shard-{index}`.
    pub fn open(base: impl AsRef<Path>, shards: usize) -> Result<Self> {
        let base = base.as_ref();
        let shards = shards.max(1);
        let mut engines = Vec::with_capacity(shards);
        for index in 0..shards {
            engines.push(Takyonic::open(base.join(format!("shard-{index}")))?);
        }
        Ok(Self {
            shards: engines,
            router: ShardRouter::new(shards),
        })
    }

    /// Router used by this cluster.
    #[must_use]
    pub const fn router(&self) -> &ShardRouter {
        &self.router
    }

    /// Number of shards.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shards.len()
    }

    /// Returns `true` when the cluster has no shards (never for `open`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.shards.is_empty()
    }

    /// Shard that owns `key`.
    #[must_use]
    pub fn owner(&self, key: &str) -> usize {
        self.router.shard_for(key)
    }

    fn shard(&self, sql: &str) -> Result<&Takyonic> {
        self.shards
            .get(self.router.route(sql))
            .ok_or_else(|| NetError::Raft {
                message: "shard out of range".into(),
            })
    }

    /// Forwards a statement to its shard leader.
    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        self.shard(sql)?.execute(sql)
    }

    /// Broadcasts a statement to every shard (useful for DDL).
    pub fn execute_all(&self, sql: &str) -> Result<Vec<QueryResult>> {
        let mut results = Vec::with_capacity(self.shards.len());
        for shard in &self.shards {
            results.push(shard.execute(sql)?);
        }
        Ok(results)
    }

    /// Reads rows from the shard that owns the statement's key.
    pub fn query(&self, sql: &str) -> Result<Vec<Row>> {
        self.shard(sql)?.query(sql)
    }

    /// Flushes every shard.
    pub fn flush(&self) -> Result<()> {
        for shard in &self.shards {
            shard.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_is_stable_and_bounded() {
        let router = ShardRouter::new(4);
        assert_eq!(router.len(), 4);
        assert_eq!(router.shard_for("alice"), router.shard_for("alice"));
        assert!(router.shard_for("alice") < 4);
        assert_eq!(
            router.key_from_sql("SELECT * FROM users:alice").as_deref(),
            Some("alice")
        );
        assert_eq!(
            router
                .key_from_sql("SELECT * FROM users WHERE id = 'bob'")
                .as_deref(),
            Some("bob")
        );
        assert_eq!(router.route("CREATE TABLE t FLEXIBLE (id STRING)"), 0);
        assert_eq!(ShardRouter::new(0).len(), 1);
    }
}
