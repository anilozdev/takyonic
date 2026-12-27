//! Ergonomic embedded facade over the query and storage engines.

use std::path::{Path, PathBuf};

use takyonic_query::{QueryEngine, QueryResult};

use crate::error::{NetError, Result};

/// A single result row with named columns.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    columns: Vec<String>,
    values: Vec<takyonic_query::Value>,
}

impl Row {
    /// Creates a row from parallel column and value vectors.
    #[must_use]
    pub fn new(columns: Vec<String>, values: Vec<takyonic_query::Value>) -> Self {
        Self { columns, values }
    }

    /// Column names in projection order.
    #[must_use]
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Values in projection order.
    #[must_use]
    pub fn values(&self) -> &[takyonic_query::Value] {
        &self.values
    }

    /// Number of columns.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Returns `true` for a zero-column row.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Borrows a value by column name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&takyonic_query::Value> {
        self.columns
            .iter()
            .position(|column| column == name)
            .and_then(|index| self.values.get(index))
    }

    /// Borrows a string value by column name.
    #[must_use]
    pub fn as_str(&self, name: &str) -> Option<&str> {
        match self.get(name) {
            Some(takyonic_query::Value::String(value)) => Some(value),
            _ => None,
        }
    }

    /// Returns an integer value by column name.
    #[must_use]
    pub fn as_i64(&self, name: &str) -> Option<i64> {
        match self.get(name) {
            Some(takyonic_query::Value::Int64(value)) => Some(*value),
            _ => None,
        }
    }

    /// Returns a floating-point value by column name.
    #[must_use]
    pub fn as_f64(&self, name: &str) -> Option<f64> {
        match self.get(name) {
            Some(takyonic_query::Value::Float64(value)) => Some(*value),
            _ => None,
        }
    }

    /// Returns a boolean value by column name.
    #[must_use]
    pub fn as_bool(&self, name: &str) -> Option<bool> {
        match self.get(name) {
            Some(takyonic_query::Value::Bool(value)) => Some(*value),
            _ => None,
        }
    }
}

fn result_to_rows(result: QueryResult) -> Result<Vec<Row>> {
    match result {
        QueryResult::Rows { columns, rows } => Ok(rows
            .into_iter()
            .map(|values| Row::new(columns.clone(), values))
            .collect()),
        other => Err(NetError::Protocol {
            message: format!("statement did not return rows: {other:?}"),
        }),
    }
}

/// Common behaviour implemented by embedded and remote connections.
pub trait Session: Send {
    /// Executes a statement and returns its rows.
    fn execute_sql(&self, sql: &str) -> Result<Vec<Row>>;

    /// Verifies that the session is alive.
    fn ping(&self) -> Result<()>;

    /// Closes the session, flushing any pending state.
    fn close(&mut self) -> Result<()>;
}

/// Thread-safe embedded database handle.
#[derive(Clone)]
pub struct Takyonic {
    engine: QueryEngine,
    path: PathBuf,
}

impl Takyonic {
    /// Opens (or creates) a database at `path`.
    ///
    /// # Examples
    #[doc = concat!("\n```rust\n", include_str!("../examples/embed.rs"), "```\n")]
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let engine = QueryEngine::open(&path)?;
        Ok(Self { engine, path })
    }

    /// Enables or disables the 128-row vectorized analytical executor.
    #[must_use]
    pub fn with_vectorization(mut self, enabled: bool) -> Self {
        self.engine = self.engine.with_vectorization(enabled);
        self
    }

    /// Database directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Underlying query engine (for advanced use).
    #[must_use]
    pub const fn engine(&self) -> &QueryEngine {
        &self.engine
    }

    /// Executes one TQL statement.
    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        if let Some(result) = crate::auth::maybe_execute_user_management(self, sql)? {
            return Ok(result);
        }
        Ok(self.engine.execute(sql)?)
    }

    /// Exports a consistent snapshot to `path` using the embedded engine.
    pub fn backup_to(&self, path: impl AsRef<Path>) -> Result<QueryResult> {
        Ok(self.engine.backup_to(path.as_ref())?)
    }

    /// Validates and installs a snapshot from `path`, invalidating caches.
    pub fn restore_from(&self, path: impl AsRef<Path>) -> Result<QueryResult> {
        Ok(self.engine.restore_from(path.as_ref())?)
    }

    /// Executes a query and returns typed rows.
    pub fn query(&self, sql: &str) -> Result<Vec<Row>> {
        result_to_rows(self.engine.execute(sql)?)
    }

    /// Binds `?` (legacy) or `$n` positional placeholders and executes the
    /// statement through TQL's first-class parameter expressions.
    pub fn execute_params(
        &self,
        sql: &str,
        params: &[takyonic_query::Value],
    ) -> Result<QueryResult> {
        let mut out = String::with_capacity(sql.len() + params.len() * 4);
        let mut quote = None;
        let mut index = 0_usize;
        for character in sql.chars() {
            if let Some(marker) = quote {
                out.push(character);
                if character == marker {
                    quote = None;
                }
                continue;
            }
            if character == '\'' || character == '"' {
                quote = Some(character);
                out.push(character);
            } else if character == '?' {
                index += 1;
                out.push('$');
                out.push_str(&index.to_string());
            } else {
                out.push(character);
            }
        }
        if params.is_empty() {
            if let Some(result) = crate::auth::maybe_execute_user_management(self, sql)? {
                return Ok(result);
            }
        }
        Ok(self.engine.execute_with_params(&out, params)?)
    }

    /// Runs a closure as a unit of work; errors from the closure are propagated.
    ///
    /// # Examples
    #[doc = concat!("\n```rust\n", include_str!("../examples/transaction.rs"), "```\n")]
    ///
    /// UNIQUE `NULLS DISTINCT` and named-column `ON CONFLICT`:
    #[doc = concat!("\n```rust\n", include_str!("../examples/on_conflict.rs"), "```\n")]
    pub fn transaction<T, F>(&self, work: F) -> Result<T>
    where
        F: FnOnce(&Self) -> Result<T>,
    {
        work(self)
    }

    /// Flushes the active MemTable to disk.
    pub fn flush(&self) -> Result<()> {
        self.engine
            .storage()
            .flush()
            .map_err(takyonic_query::QueryError::from)?;
        Ok(())
    }

    /// Compacts SSTables.
    pub fn compact(&self) -> Result<()> {
        self.engine
            .storage()
            .compact()
            .map_err(takyonic_query::QueryError::from)?;
        Ok(())
    }

    /// Flushes and releases resources held by this handle.
    pub fn close(&mut self) -> Result<()> {
        self.flush()
    }
}

impl Session for Takyonic {
    fn execute_sql(&self, sql: &str) -> Result<Vec<Row>> {
        self.query(sql)
    }

    fn ping(&self) -> Result<()> {
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("takyonic-embedded-{label}-{}", std::process::id()))
    }

    #[test]
    fn row_accessors_and_parameterised_statements() -> Result<()> {
        let dir = temp("params");
        let _ = std::fs::remove_dir_all(&dir);
        let db = Takyonic::open(&dir)?;
        db.execute("CREATE TABLE t FLEXIBLE (id STRING, age INT)")?;
        db.execute_params(
            "INSERT INTO t (id, age) VALUES (?, ?)",
            &[
                takyonic_query::Value::String("a".into()),
                takyonic_query::Value::Int64(7),
            ],
        )?;
        let rows = result_to_rows(db.execute_params(
            "SELECT id, age FROM t WHERE id = ?",
            &[takyonic_query::Value::String("a".into())],
        )?)?;
        let row = rows.first().ok_or("missing row")?;
        assert_eq!(row.as_str("id"), Some("a"));
        assert_eq!(row.as_i64("age"), Some(7));
        assert_eq!(row.len(), 2);
        assert!(db
            .execute_params("SELECT * FROM t WHERE id = ?", &[])
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
