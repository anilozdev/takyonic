//! Reusable 128-row columnar batch execution for analytical TQL queries.
//!
//! Analytical scans (`TIME_BUCKET` grouping and `OVER (...)` windows) decode
//! only the referenced fields into typed [`ColumnVec`] buffers, filter them
//! with a [`SelectionVector`], and aggregate/window over contiguous primitive
//! slices. OLTP point lookups, DML, joins, and exotic expressions keep using
//! the register bytecode VM.

use std::cmp::Ordering;
use std::collections::HashMap;

use takyonic_core::{Decimal, Timestamp, Value};
use takyonic_storage::Transaction;

use crate::ast::{AggFunc, BinaryOp, FrameBound, OrderTerm, WindowFunc};
use crate::error::{QueryError, Result};
use crate::planner::{ScanPlan, WindowSpec};
use crate::row::RowView;
use crate::vm::value_cmp;

/// Rows per vectorized batch.
pub const VECTOR_BATCH_SIZE: usize = 128;

/// Compact validity bitmap for one column (`bit = 1` means NULL).
///
/// The first [`VECTOR_BATCH_SIZE`] rows live in two inline `u64` words (the
/// hot path); table-level buffers beyond 128 rows extend into a reusable
/// `Vec<u64>` so the same primitive serves both batches and resident columns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NullBitmap {
    words: [u64; 2],
    overflow: Vec<u64>,
}

impl NullBitmap {
    /// Creates an all-valid bitmap.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            words: [0, 0],
            overflow: Vec::new(),
        }
    }

    /// Marks row `index` null or non-null.
    pub fn set(&mut self, index: usize, is_null: bool) {
        let bit = 1_u64 << (index % 64);
        if index < VECTOR_BATCH_SIZE {
            if is_null {
                self.words[index / 64] |= bit;
            } else {
                self.words[index / 64] &= !bit;
            }
            return;
        }
        let word = (index - VECTOR_BATCH_SIZE) / 64;
        if word >= self.overflow.len() {
            self.overflow.resize(word + 1, 0);
        }
        if is_null {
            self.overflow[word] |= bit;
        } else {
            self.overflow[word] &= !bit;
        }
    }

    /// Returns `true` when row `index` is NULL.
    #[must_use]
    pub fn is_null(&self, index: usize) -> bool {
        if index < VECTOR_BATCH_SIZE {
            return self.words[index / 64] & (1_u64 << (index % 64)) != 0;
        }
        let word = (index - VECTOR_BATCH_SIZE) / 64;
        self.overflow
            .get(word)
            .is_some_and(|bits| bits & (1_u64 << (index % 64)) != 0)
    }

    /// Number of NULL bits currently set.
    #[must_use]
    pub fn null_count(&self) -> usize {
        (self.words[0].count_ones() + self.words[1].count_ones()) as usize
            + self
                .overflow
                .iter()
                .map(|word| word.count_ones() as usize)
                .sum::<usize>()
    }

    /// Clears every bit while preserving overflow capacity.
    pub fn clear(&mut self) {
        self.words = [0, 0];
        self.overflow.clear();
    }
}

/// Typed column storage. Primitive variants avoid boxing `Value` per row.
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnVec {
    /// 64-bit integer column.
    Int64 {
        /// Dense values (NULL slots hold zero).
        values: Vec<i64>,
        /// NULL bitmap.
        nulls: NullBitmap,
    },
    /// Double-precision column.
    Float64 {
        /// Dense values (NULL slots hold zero).
        values: Vec<f64>,
        /// NULL bitmap.
        nulls: NullBitmap,
    },
    /// Timestamp column stored as nanoseconds.
    Timestamp {
        /// Dense nanosecond values (NULL slots hold zero).
        values: Vec<i64>,
        /// NULL bitmap.
        nulls: NullBitmap,
    },
    /// Boolean column stored as 64 bits per word.
    Bool {
        /// Packed bits.
        words: Vec<u64>,
        /// Logical row count (the packed words round up to 64).
        len: usize,
        /// NULL bitmap.
        nulls: NullBitmap,
    },
    /// Fixed-point decimal column stored as mantissa plus a shared scale.
    Decimal {
        /// Mantissas (NULL slots hold zero).
        values: Vec<i128>,
        /// Scale shared by the column.
        scale: u8,
        /// NULL bitmap.
        nulls: NullBitmap,
    },
    /// String column.
    String {
        /// Strings (NULL slots hold an empty string).
        values: Vec<String>,
        /// NULL bitmap.
        nulls: NullBitmap,
    },
    /// Fallback for vectors, bytes, record links, and mixed types.
    Mixed {
        /// Values.
        values: Vec<Value>,
        /// NULL bitmap.
        nulls: NullBitmap,
    },
}

impl ColumnVec {
    /// Creates an inferred column for the first value of a field.
    #[must_use]
    pub fn for_value(value: &Value) -> Self {
        match value {
            Value::Int64(_) => Self::Int64 {
                values: Vec::new(),
                nulls: NullBitmap::new(),
            },
            Value::Float64(_) => Self::Float64 {
                values: Vec::new(),
                nulls: NullBitmap::new(),
            },
            Value::Timestamp(_) => Self::Timestamp {
                values: Vec::new(),
                nulls: NullBitmap::new(),
            },
            Value::Bool(_) => Self::Bool {
                words: Vec::new(),
                len: 0,
                nulls: NullBitmap::new(),
            },
            Value::Decimal(value) => Self::Decimal {
                values: Vec::new(),
                scale: value.scale(),
                nulls: NullBitmap::new(),
            },
            Value::String(_) => Self::String {
                values: Vec::new(),
                nulls: NullBitmap::new(),
            },
            _ => Self::Mixed {
                values: Vec::new(),
                nulls: NullBitmap::new(),
            },
        }
    }

    /// Clears the column while retaining its heap capacity.
    pub fn reset(&mut self) {
        match self {
            Self::Int64 { values, nulls } | Self::Timestamp { values, nulls } => {
                values.clear();
                nulls.clear();
            }
            Self::Float64 { values, nulls } => {
                values.clear();
                nulls.clear();
            }
            Self::Bool { words, len, nulls } => {
                words.clear();
                *len = 0;
                nulls.clear();
            }
            Self::Decimal { values, nulls, .. } => {
                values.clear();
                nulls.clear();
            }
            Self::String { values, nulls } => {
                values.clear();
                nulls.clear();
            }
            Self::Mixed { values, nulls } => {
                values.clear();
                nulls.clear();
            }
        }
    }

    /// Number of stored rows.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Int64 { values, .. } | Self::Timestamp { values, .. } => values.len(),
            Self::Float64 { values, .. } => values.len(),
            Self::Bool { len, .. } => *len,
            Self::Decimal { values, .. } => values.len(),
            Self::String { values, .. } => values.len(),
            Self::Mixed { values, .. } => values.len(),
        }
    }

    /// Returns `true` when the column has no rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` when row `index` is NULL.
    #[must_use]
    pub fn is_null(&self, index: usize) -> bool {
        match self {
            Self::Int64 { nulls, .. }
            | Self::Timestamp { nulls, .. }
            | Self::Float64 { nulls, .. }
            | Self::Bool { nulls, .. }
            | Self::Decimal { nulls, .. }
            | Self::String { nulls, .. }
            | Self::Mixed { nulls, .. } => nulls.is_null(index),
        }
    }

    /// Appends one value, widening the column to [`Self::Mixed`] if its type
    /// differs from the established primitive type.
    pub fn push(&mut self, value: Value) {
        let needs_widen = !matches!(
            (&*self, &value),
            (Self::Int64 { .. }, Value::Int64(_))
                | (Self::Float64 { .. }, Value::Float64(_))
                | (Self::Timestamp { .. }, Value::Timestamp(_))
                | (Self::Bool { .. }, Value::Bool(_))
                | (Self::String { .. }, Value::String(_))
                | (Self::Decimal { .. }, Value::Decimal(_))
                | (Self::Mixed { .. }, _)
                | (_, Value::Null)
        );
        if needs_widen {
            let mut mixed = Self::Mixed {
                values: Vec::with_capacity(self.len()),
                nulls: NullBitmap::new(),
            };
            for row in 0..self.len() {
                mixed.push(self.value(row));
            }
            *self = mixed;
        }
        match self {
            Self::Int64 { values, nulls } => {
                let row = values.len();
                values.push(if let Value::Int64(number) = value {
                    number
                } else {
                    0
                });
                nulls.set(row, value.is_null());
            }
            Self::Timestamp { values, nulls } => {
                let row = values.len();
                values.push(match value {
                    Value::Timestamp(ts) => ts.as_nanos(),
                    Value::Int64(number) => number,
                    _ => 0,
                });
                nulls.set(row, value.is_null());
            }
            Self::Float64 { values, nulls } => {
                let row = values.len();
                values.push(if let Value::Float64(number) = value {
                    number
                } else {
                    0.0
                });
                nulls.set(row, value.is_null());
            }
            Self::Bool { words, len, nulls } => {
                let row = *len;
                let word = row / 64;
                if word >= words.len() {
                    words.resize(word + 1, 0);
                }
                if let Value::Bool(flag) = value {
                    if flag {
                        words[word] |= 1_u64 << (row % 64);
                    }
                }
                nulls.set(row, value.is_null());
                *len += 1;
            }
            Self::Decimal { values, nulls, .. } => {
                let row = values.len();
                values.push(match value {
                    Value::Decimal(number) => number.mantissa(),
                    _ => 0,
                });
                nulls.set(row, value.is_null());
            }
            Self::String { values, nulls } => {
                let row = values.len();
                let is_null = value.is_null();
                values.push(if let Value::String(text) = value {
                    text
                } else {
                    String::new()
                });
                nulls.set(row, is_null);
            }
            Self::Mixed { values, nulls } => {
                let row = values.len();
                values.push(value);
                nulls.set(row, values[row].is_null());
            }
        }
    }

    /// Materializes one row as a `Value`.
    #[must_use]
    pub fn value(&self, index: usize) -> Value {
        match self {
            Self::Int64 { values, nulls } => {
                if nulls.is_null(index) {
                    Value::Null
                } else {
                    Value::Int64(values[index])
                }
            }
            Self::Timestamp { values, nulls } => {
                if nulls.is_null(index) {
                    Value::Null
                } else {
                    Value::Timestamp(Timestamp::from_nanos(values[index]))
                }
            }
            Self::Float64 { values, nulls } => {
                if nulls.is_null(index) {
                    Value::Null
                } else {
                    Value::Float64(values[index])
                }
            }
            Self::Bool { words, len, nulls } => {
                if index >= *len || nulls.is_null(index) {
                    Value::Null
                } else {
                    Value::Bool(
                        index / 64 < words.len()
                            && words[index / 64] & (1_u64 << (index % 64)) != 0,
                    )
                }
            }
            Self::Decimal {
                values,
                scale,
                nulls,
            } => {
                if nulls.is_null(index) {
                    Value::Null
                } else {
                    match Decimal::new(values[index], *scale) {
                        Ok(decimal) => Value::Decimal(decimal),
                        Err(_) => Value::Null,
                    }
                }
            }
            Self::String { values, nulls } => {
                if nulls.is_null(index) {
                    Value::Null
                } else {
                    Value::String(values[index].clone())
                }
            }
            Self::Mixed { values, .. } => values.get(index).cloned().unwrap_or(Value::Null),
        }
    }

    /// Borrows the dense `i64` slice when the column is integer or timestamp.
    #[must_use]
    pub fn as_i64_slice(&self) -> Option<&[i64]> {
        match self {
            Self::Int64 { values, .. } | Self::Timestamp { values, .. } => Some(values),
            _ => None,
        }
    }

    /// Borrows the dense `f64` slice when the column is float.
    #[must_use]
    pub fn as_f64_slice(&self) -> Option<&[f64]> {
        match self {
            Self::Float64 { values, .. } => Some(values),
            _ => None,
        }
    }
}

/// A reusable columnar batch of at most [`VECTOR_BATCH_SIZE`] rows.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorBatch {
    names: Vec<String>,
    columns: Vec<ColumnVec>,
    len: usize,
}

impl VectorBatch {
    /// Creates an empty batch with the given column names.
    #[must_use]
    pub fn new(names: Vec<String>) -> Self {
        Self {
            columns: names
                .iter()
                .map(|_| ColumnVec::Mixed {
                    values: Vec::with_capacity(VECTOR_BATCH_SIZE),
                    nulls: NullBitmap::new(),
                })
                .collect(),
            names,
            len: 0,
        }
    }

    /// Clears all columns while retaining heap capacity for the next chunk.
    pub fn reset(&mut self) {
        for column in &mut self.columns {
            column.reset();
        }
        self.len = 0;
    }

    /// Number of rows currently buffered.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no rows are buffered.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` when the batch is full.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        self.len == VECTOR_BATCH_SIZE
    }

    /// Position of a named column.
    #[must_use]
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|column| column == name)
    }

    /// Borrows a named column.
    #[must_use]
    pub fn column(&self, name: &str) -> Option<&ColumnVec> {
        self.column_index(name).map(|index| &self.columns[index])
    }

    /// Column names in batch order.
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Appends one row of named values. Unknown fields become NULL columns.
    pub fn push(&mut self, values: &[(String, Value)]) {
        if self.len >= VECTOR_BATCH_SIZE {
            return;
        }
        for (index, name) in self.names.iter().enumerate() {
            let value = values
                .iter()
                .find(|(column, _)| column == name)
                .map(|(_, value)| value.clone())
                .unwrap_or(Value::Null);
            self.columns[index].push(value);
        }
        self.len += 1;
    }

    /// Appends a row whose values are already in column order.
    pub fn push_ordered(&mut self, values: Vec<Value>) {
        if self.len >= VECTOR_BATCH_SIZE {
            return;
        }
        // The first row promotes inferred primitive columns from Mixed.
        if self.len == 0 {
            for (index, value) in values.iter().enumerate() {
                let inferred = ColumnVec::for_value(value);
                if !matches!(inferred, ColumnVec::Mixed { .. }) {
                    self.columns[index] = inferred;
                }
            }
        }
        for (index, value) in values.into_iter().enumerate() {
            self.columns[index].push(value);
        }
        self.len += 1;
    }

    /// Materializes row `index` in column order.
    #[must_use]
    pub fn row(&self, index: usize) -> Vec<Value> {
        self.columns
            .iter()
            .map(|column| column.value(index))
            .collect()
    }
}

/// Branch-light row filter over one batch (at most 128 `u16` offsets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionVector {
    indices: Vec<u16>,
}

impl Default for SelectionVector {
    fn default() -> Self {
        Self {
            indices: Vec::with_capacity(VECTOR_BATCH_SIZE),
        }
    }
}

impl SelectionVector {
    /// Selects every row of `len` (capped at the batch size).
    #[must_use]
    pub fn all(len: usize) -> Self {
        let count = len.min(VECTOR_BATCH_SIZE);
        let mut indices = Vec::with_capacity(count);
        for index in 0..count {
            indices.push(index as u16);
        }
        Self { indices }
    }

    /// Empty selection.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Number of selected rows.
    #[must_use]
    pub fn len(&self) -> usize {
        self.indices.len()
    }

    /// Returns `true` when no rows are selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    /// Selected row offsets.
    #[must_use]
    pub fn indices(&self) -> &[u16] {
        &self.indices
    }

    /// Adds one row offset.
    pub fn push(&mut self, index: usize) {
        if index < VECTOR_BATCH_SIZE {
            self.indices.push(index as u16);
        }
    }

    /// Keeps only rows present in both selections.
    #[must_use]
    pub fn intersect(&self, other: &Self) -> Self {
        Self {
            indices: self
                .indices
                .iter()
                .copied()
                .filter(|index| other.indices.contains(index))
                .collect(),
        }
    }

    /// Keeps rows present in either selection.
    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut indices = self.indices.clone();
        for index in &other.indices {
            if !indices.contains(index) {
                indices.push(*index);
            }
        }
        Self { indices }
    }
}

/// A supported columnar predicate.
#[derive(Clone, Debug, PartialEq)]
pub enum VectorPredicate {
    /// Matches all rows.
    All,
    /// Primitive comparison of a column against a constant.
    Compare {
        /// Column name.
        column: String,
        /// Comparison operator.
        op: BinaryOp,
        /// Constant operand.
        value: Value,
    },
    /// Half-open `column >= low AND column < high` range.
    Range {
        /// Column name.
        column: String,
        /// Inclusive lower bound.
        low: Value,
        /// Exclusive upper bound.
        high: Value,
    },
    /// `column IS NULL` (`negated` gives `IS NOT NULL`).
    IsNull {
        /// Column name.
        column: String,
        /// Whether the predicate is negated.
        negated: bool,
    },
    /// Boolean AND.
    And(Vec<VectorPredicate>),
    /// Boolean OR.
    Or(Vec<VectorPredicate>),
    /// Boolean NOT.
    Not(Box<VectorPredicate>),
}

fn compare_values(left: &Value, right: &Value) -> Option<Ordering> {
    match (left, right) {
        (Value::Int64(left), Value::Int64(right)) => Some(left.cmp(right)),
        (Value::Float64(left), Value::Float64(right)) => left.partial_cmp(right),
        (Value::Int64(left), Value::Float64(right)) => (*left as f64).partial_cmp(right),
        (Value::Float64(left), Value::Int64(right)) => left.partial_cmp(&(*right as f64)),
        (Value::Bool(left), Value::Bool(right)) => Some(left.cmp(right)),
        (Value::String(left), Value::String(right)) => Some(left.cmp(right)),
        (Value::Timestamp(left), Value::Timestamp(right)) => Some(left.cmp(right)),
        _ => None,
    }
}

fn comparison_holds(op: BinaryOp, left: &Value, right: &Value) -> bool {
    let Some(order) = compare_values(left, right) else {
        return op == BinaryOp::Ne && !left.is_null() && !right.is_null();
    };
    match op {
        BinaryOp::Lt => order == Ordering::Less,
        BinaryOp::Le => order != Ordering::Greater,
        BinaryOp::Gt => order == Ordering::Greater,
        BinaryOp::Ge => order != Ordering::Less,
        BinaryOp::Eq => order == Ordering::Equal,
        BinaryOp::Ne => order != Ordering::Equal,
        _ => false,
    }
}

impl VectorPredicate {
    /// Translates a supported planner expression into a columnar predicate.
    /// Returns `None` for anything the vectorized path cannot evaluate, so the
    /// planner keeps the row-oriented VM for exotic expressions.
    #[must_use]
    pub fn from_scalar(expr: &crate::planner::ScalarExpr) -> Option<Self> {
        use crate::ast::UnaryOp;
        use crate::planner::ScalarExpr;
        match expr {
            ScalarExpr::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => Some(Self::And(vec![
                Self::from_scalar(left)?,
                Self::from_scalar(right)?,
            ])),
            ScalarExpr::Binary {
                op: BinaryOp::Or,
                left,
                right,
            } => Some(Self::Or(vec![
                Self::from_scalar(left)?,
                Self::from_scalar(right)?,
            ])),
            ScalarExpr::Unary {
                op: UnaryOp::Not,
                operand,
            } => Some(Self::Not(Box::new(Self::from_scalar(operand)?))),
            ScalarExpr::Binary { op, left, right }
                if matches!(
                    op,
                    BinaryOp::Eq
                        | BinaryOp::Ne
                        | BinaryOp::Lt
                        | BinaryOp::Le
                        | BinaryOp::Gt
                        | BinaryOp::Ge
                ) =>
            {
                if let (ScalarExpr::Field(path), ScalarExpr::Const(value)) = (&**left, &**right) {
                    return path.last().map(|column| Self::Compare {
                        column: column.clone(),
                        op: *op,
                        value: value.clone(),
                    });
                }
                if let (ScalarExpr::Const(value), ScalarExpr::Field(path)) = (&**left, &**right) {
                    let flipped = match op {
                        BinaryOp::Lt => BinaryOp::Gt,
                        BinaryOp::Le => BinaryOp::Ge,
                        BinaryOp::Gt => BinaryOp::Lt,
                        BinaryOp::Ge => BinaryOp::Le,
                        other => *other,
                    };
                    return path.last().map(|column| Self::Compare {
                        column: column.clone(),
                        op: flipped,
                        value: value.clone(),
                    });
                }
                None
            }
            _ => None,
        }
    }

    /// Evaluates the predicate over one batch into a selection vector.
    #[must_use]
    pub fn evaluate(&self, batch: &VectorBatch) -> SelectionVector {
        let mut selection = SelectionVector::none();
        for row in 0..batch.len() {
            if self.matches(batch, row) {
                selection.push(row);
            }
        }
        selection
    }

    fn matches(&self, batch: &VectorBatch, row: usize) -> bool {
        match self {
            Self::All => true,
            Self::Compare { column, op, value } => {
                let left = batch
                    .column(column)
                    .map_or(Value::Null, |column| column.value(row));
                if left.is_null() || value.is_null() {
                    return false;
                }
                comparison_holds(*op, &left, value)
            }
            Self::Range { column, low, high } => {
                let left = batch
                    .column(column)
                    .map_or(Value::Null, |column| column.value(row));
                if left.is_null() {
                    return false;
                }
                compare_values(&left, low).is_some_and(|order| order != Ordering::Less)
                    && compare_values(&left, high).is_some_and(|order| order == Ordering::Less)
            }
            Self::IsNull { column, negated } => {
                let is_null = batch
                    .column(column)
                    .map_or(true, |column| column.is_null(row));
                is_null != *negated
            }
            Self::And(parts) => parts.iter().all(|part| part.matches(batch, row)),
            Self::Or(parts) => parts.iter().any(|part| part.matches(batch, row)),
            Self::Not(part) => !part.matches(batch, row),
        }
    }
}

/// Computes exact time buckets over a dense nanosecond slice and selection.
#[must_use]
pub fn time_bucket_column(
    values: &[i64],
    nulls: &NullBitmap,
    selection: &SelectionVector,
    width: i64,
    origin: i64,
) -> Vec<Option<i64>> {
    let mut out = Vec::with_capacity(selection.len());
    if width <= 0 {
        for _ in 0..selection.len() {
            out.push(None);
        }
        return out;
    }
    for index in selection.indices() {
        let row = *index as usize;
        if row >= values.len() || nulls.is_null(row) {
            out.push(None);
        } else {
            out.push(Some(
                origin + (values[row] - origin).div_euclid(width) * width,
            ));
        }
    }
    out
}

/// Typed accumulator state for one aggregate output column.
#[derive(Clone, Debug, PartialEq)]
pub struct AggregateAccumulator {
    func: AggFunc,
    count: i64,
    sum: f64,
    min: Option<Value>,
    max: Option<Value>,
}

impl AggregateAccumulator {
    /// Creates an empty accumulator.
    #[must_use]
    pub const fn new(func: AggFunc) -> Self {
        Self {
            func,
            count: 0,
            sum: 0.0,
            min: None,
            max: None,
        }
    }

    fn add(&mut self, value: &Value) {
        if value.is_null() {
            return;
        }
        self.count += 1;
        if let Some(number) = numeric(value) {
            self.sum += number;
        }
        if matches!(self.func, AggFunc::Min | AggFunc::Max) {
            let take = self.min.as_ref().map_or(true, |current| {
                let order = compare_values(value, current).unwrap_or(Ordering::Equal);
                (self.func == AggFunc::Min && order == Ordering::Less)
                    || (self.func == AggFunc::Max && order == Ordering::Greater)
            });
            if take {
                if self.func == AggFunc::Min {
                    self.min = Some(value.clone());
                } else {
                    self.max = Some(value.clone());
                }
            }
        }
    }

    /// Returns the final aggregate value.
    #[must_use]
    pub fn finish(&self) -> Value {
        match self.func {
            AggFunc::Count => Value::Int64(self.count),
            AggFunc::Sum | AggFunc::Avg => {
                if self.count == 0 {
                    Value::Null
                } else if self.func == AggFunc::Avg {
                    Value::Float64(self.sum / self.count as f64)
                } else {
                    Value::Float64(self.sum)
                }
            }
            AggFunc::Min => self.min.clone().unwrap_or(Value::Null),
            AggFunc::Max => self.max.clone().unwrap_or(Value::Null),
            _ => Value::Null,
        }
    }
}

fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Int64(value) => Some(*value as f64),
        Value::Float64(value) => Some(*value),
        Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        _ => None,
    }
}

fn numeric_window(value: &Value) -> Option<f64> {
    match value {
        Value::Decimal(value) => Some(value.as_f64()),
        Value::Timestamp(value) => Some(value.as_nanos() as f64),
        other => numeric(other),
    }
}

/// Columnar hash aggregation used by `VectorTimeBucketAgg`.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorAggregator {
    group_columns: Vec<String>,
    aggregates: Vec<(AggFunc, String, String)>,
    groups: Vec<(Vec<Value>, Vec<AggregateAccumulator>)>,
    positions: HashMap<String, usize>,
    scratch: Vec<Value>,
}

impl VectorAggregator {
    /// Creates an aggregator for the group keys and `(func, input, alias)` list.
    #[must_use]
    pub fn new(group_columns: Vec<String>, aggregates: Vec<(AggFunc, String, String)>) -> Self {
        Self {
            group_columns,
            aggregates,
            groups: Vec::new(),
            positions: HashMap::new(),
            scratch: Vec::new(),
        }
    }

    /// Feeds one batch (and its optional computed bucket values) into the
    /// aggregation state.
    pub fn accumulate(
        &mut self,
        batch: &VectorBatch,
        selection: &SelectionVector,
        bucket: Option<(&str, &[Option<i64>])>,
    ) {
        let rows: Vec<usize> = selection
            .indices()
            .iter()
            .map(|index| usize::from(*index))
            .collect();
        self.accumulate_rows(batch, &rows, bucket);
    }

    /// Feeds a contiguous table-level column buffer into the aggregation state.
    pub fn accumulate_table(
        &mut self,
        table: &VectorTable,
        bucket: Option<(&str, &[Option<i64>])>,
    ) {
        for position in 0..table.len() {
            self.scratch.clear();
            for name in &self.group_columns {
                let value = match bucket {
                    Some((alias, values)) if alias == name => values
                        .get(position)
                        .cloned()
                        .flatten()
                        .map_or(Value::Null, |nanos| {
                            Value::Timestamp(Timestamp::from_nanos(nanos))
                        }),
                    _ => table.value(name, position),
                };
                self.scratch.push(value);
            }
            let signature = format!("{:?}", self.scratch);
            let group = match self.positions.get(&signature) {
                Some(index) => *index,
                None => {
                    let index = self.groups.len();
                    self.positions.insert(signature, index);
                    self.groups.push((
                        self.scratch.clone(),
                        self.aggregates
                            .iter()
                            .map(|(func, _, _)| AggregateAccumulator::new(*func))
                            .collect(),
                    ));
                    index
                }
            };
            for (index, (_, input, _)) in self.aggregates.iter().enumerate() {
                let value = if input == "*" {
                    Value::Bool(true)
                } else {
                    table.value(input, position)
                };
                self.groups[group].1[index].add(&value);
            }
        }
    }

    fn accumulate_rows(
        &mut self,
        batch: &VectorBatch,
        rows: &[usize],
        bucket: Option<(&str, &[Option<i64>])>,
    ) {
        for (position, row) in rows.iter().enumerate() {
            self.scratch.clear();
            for name in &self.group_columns {
                let value = match bucket {
                    Some((alias, values)) if alias == name => values
                        .get(position)
                        .cloned()
                        .flatten()
                        .map_or(Value::Null, |nanos| {
                            Value::Timestamp(Timestamp::from_nanos(nanos))
                        }),
                    _ => batch
                        .column(name)
                        .map_or(Value::Null, |column| column.value(*row)),
                };
                self.scratch.push(value);
            }
            let signature = format!("{:?}", self.scratch);
            let group = match self.positions.get(&signature) {
                Some(index) => *index,
                None => {
                    let index = self.groups.len();
                    self.positions.insert(signature, index);
                    self.groups.push((
                        self.scratch.clone(),
                        self.aggregates
                            .iter()
                            .map(|(func, _, _)| AggregateAccumulator::new(*func))
                            .collect(),
                    ));
                    index
                }
            };
            for (index, (_, input, _)) in self.aggregates.iter().enumerate() {
                let value = if input == "*" {
                    Value::Bool(true)
                } else {
                    batch
                        .column(input)
                        .map_or(Value::Null, |column| column.value(*row))
                };
                self.groups[group].1[index].add(&value);
            }
        }
    }

    /// Emits `(group values, aggregate values)` in first-seen group order.
    #[must_use]
    pub fn finish(self) -> Vec<(Vec<Value>, Vec<Value>)> {
        let mut out = Vec::with_capacity(self.groups.len());
        for (keys, state) in self.groups {
            out.push((
                keys,
                state.iter().map(AggregateAccumulator::finish).collect(),
            ));
        }
        out
    }

    /// Number of distinct groups seen so far.
    #[must_use]
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }
}

/// Accumulates 128-row batches into contiguous table-level column buffers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VectorTable {
    names: Vec<String>,
    columns: Vec<ColumnVec>,
    len: usize,
}

impl VectorTable {
    /// Creates a table with the given column names.
    #[must_use]
    pub fn new(names: Vec<String>) -> Self {
        let columns = names
            .iter()
            .map(|_| ColumnVec::Mixed {
                values: Vec::new(),
                nulls: NullBitmap::new(),
            })
            .collect();
        Self {
            names,
            columns,
            len: 0,
        }
    }

    /// Appends all rows of a batch, promoting typed columns on the first chunk.
    pub fn append(&mut self, batch: &VectorBatch) {
        let rows: Vec<usize> = (0..batch.len()).collect();
        self.append_rows(batch, &rows);
    }

    /// Appends only the rows selected by a vectorized predicate.
    pub fn append_selection(&mut self, batch: &VectorBatch, selection: &SelectionVector) {
        let rows: Vec<usize> = selection
            .indices()
            .iter()
            .map(|index| usize::from(*index))
            .collect();
        self.append_rows(batch, &rows);
    }

    fn append_rows(&mut self, batch: &VectorBatch, rows: &[usize]) {
        if rows.is_empty() {
            return;
        }
        if self.len == 0 && self.columns.len() == batch.names().len() {
            for (index, name) in batch.names().iter().enumerate() {
                if let Some(column) = batch.column(name) {
                    let inferred = ColumnVec::for_value(&column.value(rows[0]));
                    if !matches!(inferred, ColumnVec::Mixed { .. }) {
                        self.columns[index] = inferred;
                    }
                }
            }
            self.names = batch.names().to_vec();
        }
        for row in rows {
            for (index, column) in self.columns.iter_mut().enumerate() {
                let value = batch.columns[index].value(*row);
                column.push(value);
            }
        }
        self.len += rows.len();
    }

    /// Number of accumulated rows.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no rows have been accumulated.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Column names in order.
    #[must_use]
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Value of `column` at row `index`.
    #[must_use]
    pub fn value(&self, column: &str, index: usize) -> Value {
        self.column_index(column)
            .and_then(|position| self.columns.get(position))
            .map_or(Value::Null, |values| values.value(index))
    }

    /// Position of a named column.
    #[must_use]
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|column| column == name)
    }
}

/// Groups window specs that share one `(partition_by, order_by)` sort key so
/// the lightweight `u32` row permutation is computed only once.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WindowSignature {
    /// Partition column names in order.
    pub partition_by: Vec<String>,
    /// Ordering column names with descending flags.
    pub order_by: Vec<(String, bool, Option<bool>)>,
}

impl WindowSignature {
    /// Derives the signature of one window spec.
    #[must_use]
    pub fn from_spec(spec: &WindowSpec) -> Self {
        Self {
            partition_by: spec.partition_by.clone(),
            order_by: spec.order_by.clone(),
        }
    }
}

fn frame_index(bound: &FrameBound, position: usize, len: usize) -> usize {
    match bound {
        FrameBound::UnboundedPreceding => 0,
        FrameBound::CurrentRow => position,
        FrameBound::UnboundedFollowing => len.saturating_sub(1),
        FrameBound::Preceding(count) => {
            position.saturating_sub(usize::try_from(*count).unwrap_or(usize::MAX))
        }
        FrameBound::Following(count) => position
            .saturating_add(usize::try_from(*count).unwrap_or(usize::MAX))
            .min(len.saturating_sub(1)),
    }
    .min(len.saturating_sub(1))
}

fn peer_end(
    table: &VectorTable,
    sorted: &[usize],
    position: usize,
    order_by: &[(String, bool, Option<bool>)],
) -> usize {
    let current: Vec<Value> = order_by
        .iter()
        .map(|(name, _, _)| table.value(name, sorted[position]))
        .collect();
    let mut end = position;
    for (later, row) in sorted.iter().enumerate().skip(position + 1) {
        let candidate: Vec<Value> = order_by
            .iter()
            .map(|(name, _, _)| table.value(name, *row))
            .collect();
        let equal = current
            .iter()
            .zip(&candidate)
            .all(|(left, right)| value_cmp(left, right) == Ordering::Equal);
        if !equal {
            break;
        }
        end = later;
    }
    end
}

/// Columnar window evaluator over a resident [`VectorTable`].
#[derive(Debug, Default)]
pub struct VectorWindowEvaluator {
    /// Counters used by tests and telemetry.
    pub stats: VectorWindowStats,
}

/// Counters proving sort-order coalescing happened.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct VectorWindowStats {
    /// Number of shared-sort permutations actually computed.
    pub permutations_built: usize,
    /// Rows processed across all window functions.
    pub rows_processed: usize,
}

impl VectorWindowEvaluator {
    /// Computes all window columns. `base_columns` names the columns emitted
    /// by the inner scan; window aliases are appended in spec order.
    pub fn evaluate(
        &mut self,
        table: &VectorTable,
        specs: &[WindowSpec],
        base_columns: &[String],
        spec_columns: &[usize],
    ) -> Result<Vec<Vec<Value>>> {
        let mut output: Vec<Vec<Value>> = (0..table.len())
            .map(|index| {
                base_columns
                    .iter()
                    .map(|name| table.value(name, index))
                    .collect()
            })
            .collect();
        if specs.is_empty() {
            self.stats.rows_processed += table.len();
            return Ok(output);
        }

        let mut signatures: Vec<WindowSignature> = Vec::new();
        let mut members: Vec<Vec<usize>> = Vec::new();
        for (index, spec) in specs.iter().enumerate() {
            let signature = WindowSignature::from_spec(spec);
            match signatures
                .iter()
                .position(|existing| existing == &signature)
            {
                Some(group) => members[group].push(index),
                None => {
                    signatures.push(signature);
                    members.push(vec![index]);
                }
            }
        }

        for (signature, group) in signatures.iter().zip(&members) {
            let mut partitions: Vec<(Vec<Value>, Vec<usize>)> = Vec::new();
            let mut positions: HashMap<String, usize> = HashMap::new();
            for index in 0..table.len() {
                let key: Vec<Value> = signature
                    .partition_by
                    .iter()
                    .map(|name| table.value(name, index))
                    .collect();
                let label = format!("{key:?}");
                let partition = match positions.get(&label) {
                    Some(position) => *position,
                    None => {
                        let position = partitions.len();
                        positions.insert(label, position);
                        partitions.push((key, Vec::new()));
                        position
                    }
                };
                partitions[partition].1.push(index);
            }

            for (_, sorted) in &mut partitions {
                if !signature.order_by.is_empty() {
                    sorted.sort_by(|left, right| {
                        let left_values: Vec<Value> = signature
                            .order_by
                            .iter()
                            .map(|(name, _, _)| table.value(name, *left))
                            .collect();
                        let right_values: Vec<Value> = signature
                            .order_by
                            .iter()
                            .map(|(name, _, _)| table.value(name, *right))
                            .collect();
                        let mut ordering = Ordering::Equal;
                        for (position, (_, descending, nulls_first)) in
                            signature.order_by.iter().enumerate()
                        {
                            let left_value = &left_values[position];
                            let right_value = &right_values[position];
                            let comparison = if left_value.is_null() != right_value.is_null() {
                                let nulls_first = nulls_first.unwrap_or(*descending);
                                if left_value.is_null() == nulls_first {
                                    Ordering::Less
                                } else {
                                    Ordering::Greater
                                }
                            } else {
                                let comparison = value_cmp(left_value, right_value);
                                if *descending {
                                    comparison.reverse()
                                } else {
                                    comparison
                                }
                            };
                            if comparison != Ordering::Equal {
                                ordering = comparison;
                                break;
                            }
                        }
                        ordering.then_with(|| left.cmp(right))
                    });
                }
            }
            self.stats.permutations_built += 1;
            self.stats.rows_processed += table.len();

            for spec_index in group {
                let spec = &specs[*spec_index];
                let column_index = spec_columns
                    .get(*spec_index)
                    .copied()
                    .unwrap_or(base_columns.len() + spec_index);
                for (_, sorted) in &partitions {
                    let peer_ends: Vec<usize> = if signature.order_by.is_empty() {
                        vec![sorted.len().saturating_sub(1); sorted.len()]
                    } else {
                        (0..sorted.len())
                            .map(|position| peer_end(table, sorted, position, &signature.order_by))
                            .collect()
                    };
                    match spec.func {
                        WindowFunc::RowNumber => {
                            for (position, row) in sorted.iter().enumerate() {
                                output[*row][column_index] = Value::Int64(position as i64 + 1);
                            }
                        }
                        WindowFunc::Rank | WindowFunc::DenseRank => {
                            let dense = spec.func == WindowFunc::DenseRank;
                            let mut rank = 0_i64;
                            let mut previous = usize::MAX;
                            for (position, row) in sorted.iter().enumerate() {
                                if peer_ends[position] != previous {
                                    previous = peer_ends[position];
                                    rank += if dense { 1 } else { position as i64 + 1 - rank };
                                }
                                output[*row][column_index] = Value::Int64(rank);
                            }
                        }
                        WindowFunc::Count
                        | WindowFunc::Sum
                        | WindowFunc::Avg
                        | WindowFunc::Min
                        | WindowFunc::Max => {
                            let input = spec.arg.clone().unwrap_or_default();
                            let numbers: Vec<Option<f64>> = sorted
                                .iter()
                                .map(|row| numeric_window(&table.value(&input, *row)))
                                .collect();
                            let mut prefix = Vec::with_capacity(numbers.len() + 1);
                            prefix.push((0.0_f64, 0_i64));
                            for value in &numbers {
                                let (sum, count) = prefix.last().copied().unwrap_or((0.0, 0));
                                prefix.push((
                                    sum + value.unwrap_or(0.0),
                                    count + i64::from(value.is_some()),
                                ));
                            }
                            for (position, row) in sorted.iter().enumerate() {
                                let (start, end) = match &spec.frame {
                                    Some(frame) => (
                                        frame_index(&frame.start, position, sorted.len()),
                                        frame_index(&frame.end, position, sorted.len()),
                                    ),
                                    None if signature.order_by.is_empty() => (0, sorted.len() - 1),
                                    None => (0, peer_ends[position]),
                                };
                                let sum = prefix[end + 1].0 - prefix[start].0;
                                let count = prefix[end + 1].1 - prefix[start].1;
                                output[*row][column_index] = match spec.func {
                                    WindowFunc::Count => Value::Int64(
                                        if spec.arg.as_deref().map_or(true, |column| column == "*")
                                        {
                                            (end.saturating_sub(start) + 1) as i64
                                        } else {
                                            count
                                        },
                                    ),
                                    WindowFunc::Sum | WindowFunc::Avg => Value::Float64(
                                        if count == 0 || spec.func == WindowFunc::Sum {
                                            sum
                                        } else {
                                            sum / count as f64
                                        },
                                    ),
                                    WindowFunc::Min | WindowFunc::Max => {
                                        let mut best: Option<Value> = None;
                                        for row in sorted.iter().take(end + 1).skip(start) {
                                            let candidate = table.value(&input, *row);
                                            if candidate.is_null() {
                                                continue;
                                            }
                                            let take = best.as_ref().map_or(true, |current| {
                                                let ordering = compare_values(&candidate, current)
                                                    .unwrap_or(Ordering::Equal);
                                                (spec.func == WindowFunc::Min
                                                    && ordering == Ordering::Less)
                                                    || (spec.func == WindowFunc::Max
                                                        && ordering == Ordering::Greater)
                                            });
                                            if take {
                                                best = Some(candidate);
                                            }
                                        }
                                        best.unwrap_or(Value::Null)
                                    }
                                    _ => Value::Null,
                                };
                            }
                        }
                    }
                }
            }
        }
        Ok(output)
    }
}

/// Exact time-bucket descriptor for a vectorized aggregation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorBucketSpec {
    /// Timestamp column to bucket.
    pub column: String,
    /// Group-by alias that receives the computed bucket value.
    pub alias: String,
    /// Bucket width in nanoseconds.
    pub width: i64,
    /// Alignment origin in nanoseconds.
    pub origin: i64,
}

fn for_each_row<F>(tx: &Transaction, scan: &ScanPlan, mut visit: F) -> Result<()>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    match scan {
        ScanPlan::PointGet { key } => {
            if let Some(bytes) = tx.get(key)? {
                visit(&bytes)?;
            }
        }
        ScanPlan::FullTableScan { prefix } | ScanPlan::PrefixScan { prefix } => {
            for entry in tx.prefix_scan(prefix, usize::MAX)? {
                if let Some(bytes) = entry.value {
                    visit(&bytes)?;
                }
            }
        }
        ScanPlan::BoundedRangeScan { start, end } => {
            for entry in tx.range_scan(start, end, usize::MAX)? {
                if let Some(bytes) = entry.value {
                    visit(&bytes)?;
                }
            }
        }
        other => {
            return Err(QueryError::Unsupported {
                message: format!("vectorized scan does not support {}", other.name()),
            })
        }
    }
    Ok(())
}

fn decode_row(bytes: &[u8], columns: &[String]) -> Result<Vec<Value>> {
    let view = RowView::new(bytes)?;
    let mut row = Vec::with_capacity(columns.len());
    for name in columns {
        row.push(
            view.get(name)?
                .map(|value| value.to_owned())
                .unwrap_or(Value::Null),
        );
    }
    Ok(row)
}

/// Streams storage rows into 128-row columnar batches and accumulates only
/// predicate survivors into a contiguous [`VectorTable`].
pub fn scan_into_table(
    tx: &Transaction,
    scan: &ScanPlan,
    columns: &[String],
    filter: Option<&VectorPredicate>,
) -> Result<VectorTable> {
    let mut table = VectorTable::new(columns.to_vec());
    let mut batch = VectorBatch::new(columns.to_vec());
    for_each_row(tx, scan, |bytes| {
        batch.push_ordered(decode_row(bytes, columns)?);
        if batch.is_full() {
            let selection = match filter {
                Some(predicate) => predicate.evaluate(&batch),
                None => SelectionVector::all(batch.len()),
            };
            table.append_selection(&batch, &selection);
            batch.reset();
        }
        Ok(())
    })?;
    if !batch.is_empty() {
        let selection = match filter {
            Some(predicate) => predicate.evaluate(&batch),
            None => SelectionVector::all(batch.len()),
        };
        table.append_selection(&batch, &selection);
    }
    Ok(table)
}

fn time_bucket_table(table: &VectorTable, spec: &VectorBucketSpec) -> Vec<Option<i64>> {
    let mut out = Vec::with_capacity(table.len());
    for index in 0..table.len() {
        let value = table.value(&spec.column, index);
        let nanos = match value {
            Value::Timestamp(timestamp) => Some(timestamp.as_nanos()),
            Value::Int64(number) => Some(number),
            _ => None,
        };
        out.push(
            nanos.map(|nanos| {
                spec.origin + (nanos - spec.origin).div_euclid(spec.width) * spec.width
            }),
        );
    }
    out
}

fn finish_rows(
    mut rows: Vec<Vec<Value>>,
    columns: &[String],
    order_by: &[OrderTerm],
    limit: Option<u64>,
    offset: Option<u64>,
) -> Vec<Vec<Value>> {
    // Stable sorts are applied from the least significant key first.
    for term in order_by.iter().rev() {
        let Some(position) = columns.iter().position(|column| column == &term.field) else {
            continue;
        };
        let descending = term.descending;
        let nulls_first = term.nulls_first.unwrap_or(descending);
        rows.sort_by(|left, right| {
            let left = &left[position];
            let right = &right[position];
            if left.is_null() != right.is_null() {
                if left.is_null() == nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            } else if descending {
                value_cmp(left, right).reverse()
            } else {
                value_cmp(left, right)
            }
        });
    }
    let skip = offset.unwrap_or(0).min(rows.len() as u64) as usize;
    if skip > 0 {
        rows.drain(..skip);
    }
    rows.truncate(limit.unwrap_or(u64::MAX).min(rows.len() as u64) as usize);
    rows
}

/// Runs a vectorized `TIME_BUCKET` hash aggregation over a resident table.
pub fn aggregate_table(
    table: &VectorTable,
    bucket: Option<&VectorBucketSpec>,
    group_by: &[String],
    aggregates: Vec<(AggFunc, String, String)>,
    order_by: &[OrderTerm],
    limit: Option<u64>,
    offset: Option<u64>,
) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
    let mut columns = group_by.to_vec();
    columns.extend(aggregates.iter().map(|(_, _, alias)| alias.clone()));
    if table.is_empty() && group_by.is_empty() {
        let values = vec![aggregates
            .iter()
            .map(|(func, _, _)| {
                if *func == AggFunc::Count {
                    Value::Int64(0)
                } else {
                    Value::Null
                }
            })
            .collect()];
        return Ok((columns, values));
    }
    let bucket_values = bucket.map(|spec| (spec.alias.clone(), time_bucket_table(table, spec)));
    let mut aggregator = VectorAggregator::new(group_by.to_vec(), aggregates);
    aggregator.accumulate_table(
        table,
        bucket_values
            .as_ref()
            .map(|(column, values)| (column.as_str(), values.as_slice())),
    );
    let mut rows: Vec<Vec<Value>> = Vec::new();
    for (keys, values) in aggregator.finish() {
        let mut row = keys;
        row.extend(values);
        rows.push(row);
    }
    let rows = finish_rows(rows, &columns, order_by, limit, offset);
    Ok((columns, rows))
}

/// Runs columnar window evaluation over a resident table.
#[allow(clippy::too_many_arguments)] // one parameter per ORDER BY / framing clause
pub fn window_table(
    table: &VectorTable,
    specs: &[WindowSpec],
    base_columns: &[String],
    spec_columns: &[usize],
    columns: &[String],
    order_by: &[OrderTerm],
    limit: Option<u64>,
    offset: Option<u64>,
) -> Result<Vec<Vec<Value>>> {
    let mut evaluator = VectorWindowEvaluator::default();
    let rows = evaluator.evaluate(table, specs, base_columns, spec_columns)?;
    // `base_columns` also carries hidden `OVER (...)` keys; project them away
    // so the wire result has exactly the declared output columns.
    let rows = rows
        .into_iter()
        .map(|row| {
            columns
                .iter()
                .map(|name| {
                    base_columns
                        .iter()
                        .position(|column| column == name)
                        .and_then(|position| row.get(position).cloned())
                        .unwrap_or(Value::Null)
                })
                .collect()
        })
        .collect();
    Ok(finish_rows(rows, columns, order_by, limit, offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_bitmap_tracks_sparse_nulls() {
        let mut bitmap = NullBitmap::new();
        bitmap.set(0, true);
        bitmap.set(127, true);
        assert!(bitmap.is_null(0));
        assert!(bitmap.is_null(127));
        assert!(!bitmap.is_null(1));
        assert_eq!(bitmap.null_count(), 2);
        bitmap.clear();
        assert_eq!(bitmap.null_count(), 0);
    }

    #[test]
    fn batch_reset_reuses_column_capacity() {
        let mut batch = VectorBatch::new(vec!["ts".to_owned(), "v".to_owned()]);
        for index in 0..VECTOR_BATCH_SIZE {
            batch.push_ordered(vec![
                Value::Timestamp(Timestamp::from_nanos(index as i64)),
                Value::Int64(index as i64),
            ]);
        }
        assert!(batch.is_full());
        let capacity = match batch.column("ts") {
            Some(ColumnVec::Timestamp { values, .. }) => values.capacity(),
            other => panic!("unexpected column: {other:?}"),
        };
        batch.reset();
        assert!(batch.is_empty());
        assert!(matches!(
            batch.column("ts"),
            Some(ColumnVec::Timestamp { .. })
        ));
        assert!(match batch.column("ts") {
            Some(ColumnVec::Timestamp { values, .. }) => values.capacity() >= capacity,
            _ => false,
        });
    }

    #[test]
    fn selection_vector_intersects_and_unions() {
        let all = SelectionVector::all(4);
        let mut odd = SelectionVector::none();
        odd.push(1);
        odd.push(3);
        assert_eq!(all.intersect(&odd).indices(), &[1, 3]);
        let mut extra = SelectionVector::none();
        extra.push(2);
        assert_eq!(odd.union(&extra).len(), 3);
    }

    fn spec(func: WindowFunc, alias: &str) -> WindowSpec {
        WindowSpec {
            func,
            arg: if matches!(func, WindowFunc::Sum) {
                Some("v".to_owned())
            } else {
                None
            },
            partition_by: vec!["k".to_owned()],
            order_by: vec![("v".to_owned(), false, None)],
            frame: None,
            alias: alias.to_owned(),
        }
    }

    #[test]
    fn shared_over_signature_builds_one_permutation() -> Result<()> {
        let mut table = VectorTable::new(vec!["k".to_owned(), "v".to_owned()]);
        let mut batch = VectorBatch::new(vec!["k".to_owned(), "v".to_owned()]);
        for index in 0..130_u32 {
            batch.push_ordered(vec![
                Value::String(format!("d{}", index % 3)),
                Value::Float64(index as f64),
            ]);
            if batch.is_full() {
                table.append(&batch);
                batch.reset();
            }
        }
        table.append(&batch);
        assert_eq!(table.len(), 130);

        let base = vec![
            "k".to_owned(),
            "v".to_owned(),
            "rn".to_owned(),
            "rk".to_owned(),
            "sm".to_owned(),
        ];
        let shared = vec![
            spec(WindowFunc::RowNumber, "rn"),
            spec(WindowFunc::Rank, "rk"),
            spec(WindowFunc::Sum, "sm"),
        ];
        let mut evaluator = VectorWindowEvaluator::default();
        let rows = evaluator.evaluate(&table, &shared, &base, &[2, 3, 4])?;
        assert_eq!(rows.len(), 130);
        assert_eq!(evaluator.stats.permutations_built, 1);
        assert_eq!(rows[0][2], Value::Int64(1));
        assert_eq!(rows[129][2], Value::Int64(44));

        let mut distinct = shared;
        distinct.push(WindowSpec {
            order_by: vec![("v".to_owned(), true, None)],
            alias: "dr".to_owned(),
            ..spec(WindowFunc::DenseRank, "dr")
        });
        let mut evaluator = VectorWindowEvaluator::default();
        let base = vec![
            "k".to_owned(),
            "v".to_owned(),
            "rn".to_owned(),
            "rk".to_owned(),
            "sm".to_owned(),
            "dr".to_owned(),
        ];
        let _ = evaluator.evaluate(&table, &distinct, &base, &[2, 3, 4, 5])?;
        assert_eq!(evaluator.stats.permutations_built, 2);
        Ok(())
    }

    #[test]
    fn time_bucket_handles_negative_timestamps_and_nulls() {
        let mut nulls = NullBitmap::new();
        nulls.set(2, true);
        let values = [-90_i64, -1, 0, 1, 59, 60];
        let selection = SelectionVector::all(6);
        let buckets = time_bucket_column(&values, &nulls, &selection, 60, 0);
        assert_eq!(
            buckets,
            vec![Some(-120), Some(-60), None, Some(0), Some(0), Some(60)]
        );
    }
}
