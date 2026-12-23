//! Table statistics: HyperLogLog sketches, histograms, and persistence.

use std::collections::BTreeMap;

use takyonic_core::Value;
use takyonic_storage::{StorageEngine, StorageError};

use crate::cache::MetadataCache;
use crate::catalog::{stats_key, table_record_prefix, Catalog};
use crate::error::{QueryError, Result};
use crate::row::RowView;

/// Number of HyperLogLog registers (2^7).
pub const HLL_REGISTERS: usize = 128;
/// Statistics record magic bytes (`"QTST"`).
pub const STATS_MAGIC: [u8; 4] = *b"QTST";
/// Statistics format version.
pub const STATS_VERSION: u8 = 1;

fn hash64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash ^= hash >> 33;
    hash.wrapping_mul(0xff51_afd7_ed55_8ccd)
}

/// Pure-Rust HyperLogLog distinct-value sketch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyperLogLog {
    registers: [u8; HLL_REGISTERS],
}

impl Default for HyperLogLog {
    fn default() -> Self {
        Self::new()
    }
}

impl HyperLogLog {
    /// Creates an empty sketch.
    #[must_use]
    pub fn new() -> Self {
        Self {
            registers: [0; HLL_REGISTERS],
        }
    }

    /// Adds one hashed value.
    pub fn insert(&mut self, value: &[u8]) {
        let hash = hash64(value);
        let index = (hash >> 57) as usize;
        let rank = if hash.wrapping_shl(7) == 0 {
            64
        } else {
            (hash.wrapping_shl(7).leading_zeros() + 1).min(64) as u8
        };
        if rank > self.registers[index] {
            self.registers[index] = rank;
        }
    }

    /// Estimates the number of distinct inserted values.
    #[must_use]
    pub fn estimate(&self) -> u64 {
        let harmonic: f64 = self
            .registers
            .iter()
            .map(|register| 2.0_f64.powi(-i32::from(*register)))
            .sum();
        let alpha = 0.7213 / (1.0 + 1.079 / HLL_REGISTERS as f64);
        let raw = alpha * (HLL_REGISTERS * HLL_REGISTERS) as f64 / harmonic;
        if raw <= 2.5 * HLL_REGISTERS as f64 {
            let zeroes = self
                .registers
                .iter()
                .filter(|register| **register == 0)
                .count();
            if zeroes > 0 {
                return ((HLL_REGISTERS as f64) * (HLL_REGISTERS as f64 / zeroes as f64).ln())
                    .round() as u64;
            }
        }
        raw.round() as u64
    }

    /// Serialised form (one byte per register).
    #[must_use]
    pub const fn to_bytes(&self) -> [u8; HLL_REGISTERS] {
        self.registers
    }

    /// Decodes a serialised sketch.
    pub fn from_bytes(bytes: &[u8; HLL_REGISTERS]) -> Self {
        Self { registers: *bytes }
    }

    /// Merges another sketch into this one (register-wise maximum).
    pub fn merge(&mut self, other: &Self) {
        for (slot, value) in self.registers.iter_mut().zip(other.registers) {
            *slot = (*slot).max(value);
        }
    }
}

/// One bucket of an equi-depth histogram.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct HistogramBucket {
    /// Smallest value in the bucket.
    pub min: f64,
    /// Largest value in the bucket.
    pub max: f64,
    /// Number of values in the bucket.
    pub count: u64,
}

/// Equi-depth histogram over numeric column values.
#[derive(Clone, Debug, PartialEq)]
pub struct EquiDepthHistogram {
    buckets: Vec<HistogramBucket>,
}

impl EquiDepthHistogram {
    /// Builds `bucket_count` approximately equal-count buckets.
    #[must_use]
    pub fn build(values: &[f64], bucket_count: usize) -> Self {
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        if sorted.is_empty() || bucket_count == 0 {
            return Self {
                buckets: Vec::new(),
            };
        }
        let per_bucket = sorted.len().div_ceil(bucket_count);
        let mut buckets = Vec::with_capacity(bucket_count);
        for chunk in sorted.chunks(per_bucket) {
            let first = chunk[0];
            let last = chunk[chunk.len() - 1];
            buckets.push(HistogramBucket {
                min: first.min(last),
                max: first.max(last),
                count: chunk.len() as u64,
            });
        }
        Self { buckets }
    }

    /// Number of buckets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    /// Returns `true` when no buckets were built.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }

    /// Estimated number of rows in `[low, high]`.
    #[must_use]
    pub fn estimate_range(&self, low: f64, high: f64) -> f64 {
        let mut estimate = 0.0;
        for bucket in &self.buckets {
            let width = bucket.max - bucket.min;
            if width <= 0.0 {
                if bucket.min >= low && bucket.min <= high {
                    estimate += bucket.count as f64;
                }
            } else {
                let overlap_start = bucket.min.max(low);
                let overlap_end = bucket.max.min(high);
                if overlap_end >= overlap_start {
                    let fraction = (overlap_end - overlap_start) / width;
                    estimate += fraction * bucket.count as f64;
                }
            }
        }
        estimate
    }

    /// Estimated number of rows equal to `value`.
    #[must_use]
    pub fn estimate_equal(&self, value: f64) -> f64 {
        self.estimate_range(value, value).max(0.0)
    }

    /// Serialises as `[count u32][min f64][max f64][rows u64]...`.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.buckets.len() * 24);
        out.extend_from_slice(&(self.buckets.len() as u32).to_le_bytes());
        for bucket in &self.buckets {
            out.extend_from_slice(&bucket.min.to_le_bytes());
            out.extend_from_slice(&bucket.max.to_le_bytes());
            out.extend_from_slice(&bucket.count.to_le_bytes());
        }
        out
    }

    /// Decodes a histogram, rejecting malformed or trailing bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 4 {
            return Err(QueryError::Semantic {
                message: "truncated histogram".to_owned(),
            });
        }
        let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        if bytes.len() != 4 + count * 24 {
            return Err(QueryError::Semantic {
                message: "histogram length mismatch".to_owned(),
            });
        }
        let mut buckets = Vec::with_capacity(count);
        for index in 0..count {
            let at = 4 + index * 24;
            let min = f64::from_le_bytes(read_array(bytes, at)?);
            let max = f64::from_le_bytes(read_array(bytes, at + 8)?);
            let rows = u64::from_le_bytes(read_array(bytes, at + 16)?);
            buckets.push(HistogramBucket {
                min,
                max,
                count: rows,
            });
        }
        Ok(Self { buckets })
    }
}

fn read_array(bytes: &[u8], at: usize) -> Result<[u8; 8]> {
    let slice = bytes.get(at..at + 8).ok_or_else(|| QueryError::Semantic {
        message: "truncated histogram value".to_owned(),
    })?;
    let mut out = [0_u8; 8];
    out.copy_from_slice(slice);
    Ok(out)
}

/// Statistics for one field.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldStats {
    /// Field name.
    pub name: String,
    /// Number of null values observed.
    pub null_count: u64,
    /// Distinct-value sketch.
    pub hll: HyperLogLog,
    /// Numeric distribution, when the field is numeric.
    pub histogram: Option<EquiDepthHistogram>,
}

/// Statistics for one table.
#[derive(Clone, Debug, PartialEq)]
pub struct TableStats {
    /// Table name.
    pub table: String,
    /// Number of rows observed.
    pub row_count: u64,
    /// Per-field statistics in name order.
    pub fields: Vec<FieldStats>,
}

impl TableStats {
    /// Creates empty statistics for `table`.
    #[must_use]
    pub fn empty(table: &str) -> Self {
        Self {
            table: table.to_owned(),
            row_count: 0,
            fields: Vec::new(),
        }
    }

    /// Finds statistics for a field.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&FieldStats> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Serialises statistics into the `_sys/stats` value format.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(&STATS_MAGIC);
        out.push(STATS_VERSION);
        out.extend_from_slice(&self.row_count.to_le_bytes());
        let count = u32::try_from(self.fields.len()).map_err(|_| QueryError::Internal {
            message: "too many stat fields".into(),
        })?;
        out.extend_from_slice(&count.to_le_bytes());
        for field in &self.fields {
            let name_len = u32::try_from(field.name.len()).map_err(|_| QueryError::Internal {
                message: "stat field name too long".into(),
            })?;
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(field.name.as_bytes());
            out.extend_from_slice(&field.null_count.to_le_bytes());
            out.extend_from_slice(&field.hll.to_bytes());
            let histogram = field
                .histogram
                .as_ref()
                .map_or_else(Vec::new, EquiDepthHistogram::to_bytes);
            let hist_len = u32::try_from(histogram.len()).map_err(|_| QueryError::Internal {
                message: "histogram too large".into(),
            })?;
            out.extend_from_slice(&hist_len.to_le_bytes());
            out.extend_from_slice(&histogram);
        }
        Ok(out)
    }

    /// Decodes statistics, rejecting malformed bytes.
    pub fn from_bytes(bytes: &[u8], table: &str) -> Result<Self> {
        if bytes.len() < 17 || bytes[0..4] != STATS_MAGIC || bytes[4] != STATS_VERSION {
            return Err(QueryError::Semantic {
                message: "invalid statistics record".to_owned(),
            });
        }
        let row_count = u64::from_le_bytes(read_array(bytes, 5)?);
        let count = u32::from_le_bytes([bytes[13], bytes[14], bytes[15], bytes[16]]) as usize;
        let mut cursor = 17_usize;
        let mut fields = Vec::with_capacity(count);
        for _ in 0..count {
            let name_len = take_u32(bytes, &mut cursor)? as usize;
            let name = String::from_utf8(take_bytes(bytes, &mut cursor, name_len)?.to_vec())
                .map_err(|_| QueryError::Semantic {
                    message: "stat field name is not UTF-8".to_owned(),
                })?;
            let null_count = u64::from_le_bytes(take_array(bytes, &mut cursor)?);
            let hll_bytes: [u8; HLL_REGISTERS] = take_bytes(bytes, &mut cursor, HLL_REGISTERS)?
                .try_into()
                .map_err(|_| QueryError::Semantic {
                    message: "invalid HLL payload".to_owned(),
                })?;
            let hist_len = take_u32(bytes, &mut cursor)? as usize;
            let histogram = if hist_len == 0 {
                None
            } else {
                Some(EquiDepthHistogram::from_bytes(take_bytes(
                    bytes,
                    &mut cursor,
                    hist_len,
                )?)?)
            };
            fields.push(FieldStats {
                name,
                null_count,
                hll: HyperLogLog::from_bytes(&hll_bytes),
                histogram,
            });
        }
        if cursor != bytes.len() {
            return Err(QueryError::Semantic {
                message: "trailing bytes in statistics record".to_owned(),
            });
        }
        Ok(Self {
            table: table.to_owned(),
            row_count,
            fields,
        })
    }
}

fn take_bytes<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| QueryError::Semantic {
            message: "statistics length overflow".to_owned(),
        })?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| QueryError::Semantic {
            message: "truncated statistics record".to_owned(),
        })?;
    *cursor = end;
    Ok(slice)
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32> {
    let slice = take_bytes(bytes, cursor, 4)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn take_array(bytes: &[u8], cursor: &mut usize) -> Result<[u8; 8]> {
    let slice = take_bytes(bytes, cursor, 8)?;
    let mut out = [0_u8; 8];
    out.copy_from_slice(slice);
    Ok(out)
}

/// Kind of predicate used for selectivity estimation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PredicateKind {
    /// `=`
    Equal,
    /// `!=`
    NotEqual,
    /// `<`
    Less,
    /// `<=`
    LessEqual,
    /// `>`
    Greater,
    /// `>=`
    GreaterEqual,
}

/// Persistent statistics store backed by `_sys/stats/...` keys.
#[derive(Clone)]
pub struct StatsStore {
    engine: StorageEngine,
    cache: MetadataCache,
}

impl StatsStore {
    /// Attaches a statistics store to a storage engine with its own cache.
    #[must_use]
    pub fn new(engine: StorageEngine) -> Self {
        Self {
            engine,
            cache: MetadataCache::new(),
        }
    }

    /// Attaches a statistics store to a storage engine and a shared cache.
    #[must_use]
    pub fn with_cache(engine: StorageEngine, cache: MetadataCache) -> Self {
        Self { engine, cache }
    }

    fn load_from_storage(&self, table: &str) -> Result<TableStats> {
        let key = stats_key(table);
        let tx = self.engine.begin_read_only();
        let bytes = tx.get(&key)?;
        tx.rollback()?;
        match bytes {
            Some(bytes) => TableStats::from_bytes(&bytes, &crate::catalog::normalize_name(table)),
            None => Ok(TableStats::empty(&crate::catalog::normalize_name(table))),
        }
    }

    /// Loads statistics from the in-memory cache, falling back to storage.
    pub fn load(&self, table: &str) -> Result<TableStats> {
        let name = table.to_owned();
        self.cache
            .table_stats(table, || self.load_from_storage(&name))
    }

    /// Atomically persists statistics and invalidates stale snapshots.
    pub fn save(&self, stats: &TableStats) -> Result<()> {
        let mut tx = self.engine.begin_read_write();
        tx.put(stats_key(&stats.table), stats.to_bytes()?)?;
        tx.commit()?;
        self.cache.invalidate();
        Ok(())
    }

    /// Recomputes all statistics by scanning committed table rows.
    pub fn analyze(&self, catalog: &Catalog, table: &str) -> Result<TableStats> {
        let meta = catalog.require(table)?;
        let tx = self.engine.begin_read_only();
        let entries = tx.prefix_scan(&table_record_prefix(meta.id), usize::MAX)?;
        tx.rollback()?;

        let mut stats = TableStats::empty(&meta.name);
        let mut numeric: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        stats.row_count = entries.len() as u64;
        for entry in entries {
            let Some(bytes) = entry.value else { continue };
            let row = RowView::new(&bytes)?;
            for (name, value) in row.fields()? {
                let field = ensure_field(&mut stats, &name);
                if value.is_null() {
                    field.null_count += 1;
                }
                field.hll.insert(&value_fingerprint(&name, &value));
                if let Some(number) = numeric_value(&value) {
                    numeric.entry(name).or_default().push(number);
                }
            }
        }
        for (name, values) in numeric {
            if let Some(field) = stats.fields.iter_mut().find(|field| field.name == name) {
                field.histogram = Some(EquiDepthHistogram::build(&values, 16));
            }
        }
        stats
            .fields
            .sort_by(|left, right| left.name.cmp(&right.name));
        self.save(&stats)?;
        Ok(stats)
    }

    /// Incrementally observes one inserted row (histograms are rebuilt by ANALYZE).
    pub fn observe(&self, table: &str, fields: &[(String, Value)]) -> Result<()> {
        let row = fields.to_vec();
        self.observe_rows(table, std::slice::from_ref(&row))
    }

    /// Incrementally observes every row of one INSERT in a single statistics commit.
    ///
    /// Persisting once per row turned a 25-row INSERT into 25 extra WAL syncs
    /// and made debug-mode bulk loads exceed client socket timeouts on slow
    /// `fsync` hosts.
    pub fn observe_rows(&self, table: &str, rows: &[Vec<(String, Value)>]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        // Concurrent writers share the same stats key; retry on a stale
        // snapshot so a write-write conflict never loses an observation.
        for _ in 0..8 {
            let mut stats = self.load(table)?;
            for fields in rows {
                stats.row_count = stats.row_count.saturating_add(1);
                for (name, value) in fields {
                    let field = ensure_field(&mut stats, name);
                    if value.is_null() {
                        field.null_count += 1;
                    }
                    field.hll.insert(&value_fingerprint(name, value));
                }
            }
            stats
                .fields
                .sort_by(|left, right| left.name.cmp(&right.name));
            match self.save(&stats) {
                Ok(()) => return Ok(()),
                Err(QueryError::Storage(StorageError::WriteConflict { .. })) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(QueryError::Internal {
            message: "statistics update conflicted repeatedly".to_owned(),
        })
    }

    /// Decrements `row_count` after DELETE. Field sketches stay until ANALYZE.
    ///
    /// HyperLogLog cannot remove observations, so distinct-value estimates are
    /// rebuilt by `ANALYZE`. Persisting once per statement keeps DELETE on the
    /// same durability budget as batched INSERT statistics.
    pub fn observe_deletes(&self, table: &str, count: u64) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        for _ in 0..8 {
            let mut stats = self.load(table)?;
            stats.row_count = stats.row_count.saturating_sub(count);
            match self.save(&stats) {
                Ok(()) => return Ok(()),
                Err(QueryError::Storage(StorageError::WriteConflict { .. })) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(QueryError::Internal {
            message: "statistics update conflicted repeatedly".to_owned(),
        })
    }

    /// Clears `row_count` after TRUNCATE. Field sketches stay until ANALYZE.
    pub fn observe_truncate(&self, table: &str) -> Result<()> {
        for _ in 0..8 {
            let mut stats = self.load(table)?;
            if stats.row_count == 0 {
                return Ok(());
            }
            stats.row_count = 0;
            match self.save(&stats) {
                Ok(()) => return Ok(()),
                Err(QueryError::Storage(StorageError::WriteConflict { .. })) => continue,
                Err(error) => return Err(error),
            }
        }
        Err(QueryError::Internal {
            message: "statistics update conflicted repeatedly".to_owned(),
        })
    }

    /// Estimated selectivity in `(0, 1]` for a predicate on one field.
    pub fn selectivity(
        &self,
        stats: &TableStats,
        field_name: &str,
        kind: PredicateKind,
        value: &Value,
    ) -> Result<f64> {
        if stats.row_count == 0 {
            return Ok(1.0);
        }
        let Some(field) = stats.field(field_name) else {
            return Ok(0.5);
        };
        if kind == PredicateKind::NotEqual {
            return Ok(
                (1.0 - self.selectivity(stats, field_name, PredicateKind::Equal, value)?).max(0.01),
            );
        }
        if let (Some(histogram), Some(number)) = (&field.histogram, numeric_value(value)) {
            let estimated = match kind {
                PredicateKind::Equal => histogram.estimate_equal(number),
                PredicateKind::Less => histogram.estimate_range(f64::NEG_INFINITY, number),
                PredicateKind::LessEqual => histogram.estimate_range(f64::NEG_INFINITY, number),
                PredicateKind::Greater => histogram.estimate_range(number, f64::INFINITY),
                PredicateKind::GreaterEqual => histogram.estimate_range(number, f64::INFINITY),
                PredicateKind::NotEqual => 0.0,
            };
            return Ok((estimated / stats.row_count as f64).clamp(0.0001, 1.0));
        }
        let distinct = field.hll.estimate().max(1) as f64;
        Ok((1.0 / distinct).clamp(0.0001, 1.0))
    }
}

fn ensure_field<'a>(stats: &'a mut TableStats, name: &str) -> &'a mut FieldStats {
    let index = stats
        .fields
        .iter()
        .position(|field| field.name == name)
        .unwrap_or_else(|| {
            stats.fields.push(FieldStats {
                name: name.to_owned(),
                null_count: 0,
                hll: HyperLogLog::new(),
                histogram: None,
            });
            stats.fields.len() - 1
        });
    &mut stats.fields[index]
}

fn numeric_value(value: &Value) -> Option<f64> {
    match value {
        Value::Int64(value) => Some(*value as f64),
        Value::Float64(value) => Some(*value),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        Value::Timestamp(value) => Some(value.as_nanos() as f64),
        Value::Decimal(value) => Some(value.as_f64()),
        _ => None,
    }
}

fn value_fingerprint(name: &str, value: &Value) -> Vec<u8> {
    let mut out = name.as_bytes().to_vec();
    out.push(b':');
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(value) => out.push(u8::from(*value)),
        Value::Int64(value) => out.extend_from_slice(&value.to_be_bytes()),
        Value::Float64(value) => out.extend_from_slice(&value.to_bits().to_be_bytes()),
        Value::Decimal(value) => {
            out.extend_from_slice(&value.mantissa().to_be_bytes());
            out.push(value.scale());
        }
        Value::String(value) => out.extend_from_slice(value.as_bytes()),
        Value::Bytes(value) => out.extend_from_slice(value),
        Value::Timestamp(value) => out.extend_from_slice(&value.as_nanos().to_be_bytes()),
        Value::RecordId(value) => {
            out.extend_from_slice(&value.table_id().as_u32().to_be_bytes());
            out.extend_from_slice(value.key_bytes());
        }
        Value::Vector(values) => {
            for value in values {
                out.extend_from_slice(&value.to_bits().to_be_bytes());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hyperloglog_estimates_distinct_values() {
        let mut hll = HyperLogLog::new();
        for index in 0..5_000_u64 {
            hll.insert(&index.to_be_bytes());
        }
        let estimate = hll.estimate();
        assert!((4_000..6_000).contains(&estimate), "estimate {estimate}");
        let mut other = HyperLogLog::new();
        other.insert(b"x");
        let bytes = hll.to_bytes();
        assert_eq!(HyperLogLog::from_bytes(&bytes), hll);
        hll.merge(&other);
        assert!(hll.estimate() >= estimate);
    }

    #[test]
    fn histogram_range_and_bytes_round_trip() -> Result<()> {
        let values: Vec<f64> = (0..100).map(|value| value as f64).collect();
        let histogram = EquiDepthHistogram::build(&values, 10);
        assert_eq!(histogram.len(), 10);
        let estimate = histogram.estimate_range(0.0, 10.0);
        assert!((9.0..13.0).contains(&estimate), "estimate {estimate}");
        let decoded = EquiDepthHistogram::from_bytes(&histogram.to_bytes())?;
        assert_eq!(decoded, histogram);
        assert!(EquiDepthHistogram::from_bytes(&[0; 3]).is_err());
        Ok(())
    }

    #[test]
    fn stats_record_round_trip() -> Result<()> {
        let mut stats = TableStats::empty("users");
        stats.row_count = 12;
        stats.fields.push(FieldStats {
            name: "age".to_owned(),
            null_count: 1,
            hll: HyperLogLog::new(),
            histogram: Some(EquiDepthHistogram::build(&[1.0, 2.0, 3.0], 2)),
        });
        let bytes = stats.to_bytes()?;
        let decoded = TableStats::from_bytes(&bytes, "users")?;
        assert_eq!(decoded, stats);
        let mut bad = bytes.clone();
        bad.pop();
        assert!(TableStats::from_bytes(&bad, "users").is_err());
        Ok(())
    }

    #[test]
    fn observe_deletes_and_truncate_adjust_row_count() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("takyonic-stats-dml-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = takyonic_storage::StorageEngine::open(&dir)?;
        let store = StatsStore::new(engine);
        store.observe_rows(
            "users",
            &[
                vec![("id".to_owned(), Value::String("a".to_owned()))],
                vec![("id".to_owned(), Value::String("b".to_owned()))],
                vec![("id".to_owned(), Value::String("c".to_owned()))],
            ],
        )?;
        assert_eq!(store.load("users")?.row_count, 3);
        store.observe_deletes("users", 2)?;
        assert_eq!(store.load("users")?.row_count, 1);
        store.observe_deletes("users", 0)?;
        assert_eq!(store.load("users")?.row_count, 1);
        store.observe_truncate("users")?;
        assert_eq!(store.load("users")?.row_count, 0);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
