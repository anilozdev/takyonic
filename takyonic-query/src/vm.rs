//! Register-based bytecode virtual machine over storage MVCC transactions.

use std::cmp::Ordering;
use std::collections::HashMap;

use takyonic_core::{RecordId, TableId, Timestamp, Value};
use takyonic_index::DistanceMetric;
use takyonic_storage::Transaction;

use crate::ast::{AggFunc, BinaryOp, FrameBound, JoinKind, SetOpKind, SubqueryKind, UnaryOp};
use crate::bytecode::{Compiler, Op, Program, Register};
use crate::error::{QueryError, Result};
use crate::index_runtime::IndexRuntime;
use crate::planner::{floor_div, ScalarExpr, WindowSpec};
use crate::row::{encode_row, RowView};

/// A materialised row in a VM register or result set.
#[derive(Clone, Debug, PartialEq)]
pub struct RowSlot {
    /// Storage key (empty for projected rows).
    pub key: Vec<u8>,
    /// Encoded record bytes (empty for projected rows).
    pub bytes: Vec<u8>,
    /// Column names in `values` order.
    pub columns: Vec<String>,
    /// Owned column values.
    pub values: Vec<Value>,
}

impl RowSlot {
    pub(crate) fn from_entry(key: Vec<u8>, bytes: Vec<u8>) -> Self {
        Self {
            key,
            bytes,
            columns: Vec::new(),
            values: Vec::new(),
        }
    }
}

/// Value held in a virtual register.
#[derive(Clone, Debug, PartialEq)]
pub enum RegValue {
    /// SQL null (also used for an absent point lookup).
    Null,
    /// Boolean.
    Bool(bool),
    /// Signed integer.
    Int(i64),
    /// Double-precision float.
    Float(f64),
    /// String.
    Str(String),
    /// Byte string (used for storage keys).
    Bytes(Vec<u8>),
    /// Any other core value (record links, vectors, timestamps, decimals).
    Value(Value),
    /// Row slot.
    Row(RowSlot),
}

impl RegValue {
    fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(value) => Self::Bool(*value),
            Value::Int64(value) => Self::Int(*value),
            Value::Float64(value) => Self::Float(*value),
            Value::String(value) => Self::Str(value.clone()),
            Value::Bytes(value) => Self::Bytes(value.clone()),
            other => Self::Value(other.clone()),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(value) => Value::Bool(*value),
            Self::Int(value) => Value::Int64(*value),
            Self::Float(value) => Value::Float64(*value),
            Self::Str(value) => Value::String(value.clone()),
            Self::Bytes(value) => Value::Bytes(value.clone()),
            Self::Value(value) => value.clone(),
            Self::Row(_) => Value::Null,
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(value) => *value,
            Self::Int(value) => *value != 0,
            Self::Float(value) => *value != 0.0,
            Self::Str(value) => !value.is_empty(),
            Self::Bytes(value) => !value.is_empty(),
            Self::Value(value) => value.truthy(),
            Self::Row(_) => true,
        }
    }
}

/// Result of a VM execution.
#[derive(Clone, Debug, PartialEq)]
pub struct VmOutcome {
    /// Rows produced by `Emit`.
    pub rows: Vec<RowSlot>,
    /// Number of rows inserted, updated, or deleted.
    pub affected: u64,
    /// Declared output columns (empty when derived from rows).
    pub columns: Vec<String>,
}

/// Executes a [`Program`] inside one storage transaction.
pub struct Vm {
    program: Program,
    regs: [RegValue; 256],
    scan: Vec<RowSlot>,
    scan_pos: usize,
    output: Vec<RowSlot>,
    affected: u64,
    runtime: Option<IndexRuntime>,
    vector_table: crate::vector::VectorTable,
    /// Lazy defaults for columns added after historical rows were written.
    defaults: Vec<(String, Value)>,
    /// Outer row used by correlated subqueries.
    outer: Option<Box<RowSlot>>,
    /// Alias of the enclosing relation.
    outer_alias: String,
}

impl Vm {
    /// Creates a VM for `program`.
    #[must_use]
    pub fn new(program: Program) -> Self {
        Self {
            program,
            regs: std::array::from_fn(|_| RegValue::Null),
            scan: Vec::new(),
            scan_pos: 0,
            output: Vec::new(),
            affected: 0,
            runtime: None,
            vector_table: crate::vector::VectorTable::default(),
            defaults: Vec::new(),
            outer: None,
            outer_alias: String::new(),
        }
    }

    /// Supplies the outer row for a correlated subquery.
    #[must_use]
    pub fn with_outer(mut self, row: RowSlot) -> Self {
        self.outer = Some(Box::new(row));
        self
    }

    /// Sets the alias of the enclosing relation for correlated references.
    #[must_use]
    pub fn with_outer_alias(mut self, alias: String) -> Self {
        self.outer_alias = alias;
        self
    }

    /// Attaches the index runtime used for index scans and write maintenance.
    #[must_use]
    pub fn with_runtime(mut self, runtime: IndexRuntime) -> Self {
        self.runtime = Some(runtime);
        self
    }

    /// Runs the program to completion against `tx`.
    pub fn run(mut self, tx: &mut Transaction) -> Result<VmOutcome> {
        let mut pc = 0_usize;
        while pc < self.program.code.len() {
            let op = self.program.code[pc].clone();
            match op {
                Op::Halt => break,
                Op::OpenTable {
                    table_id,
                    scan,
                    defaults,
                } => {
                    self.defaults = defaults;
                    self.open_table(tx, table_id, &scan)?;
                    pc += 1;
                }
                Op::PointLookup { key_reg, row_reg } => {
                    let value = self.regs[key_reg as usize].clone();
                    let row = if matches!(value, RegValue::Bytes(_)) {
                        self.scan.first().cloned().map(RegValue::Row)
                    } else {
                        None
                    };
                    self.regs[row_reg as usize] = row.unwrap_or(RegValue::Null);
                    pc += 1;
                }
                Op::ScanNext { row_reg, end_pc } => {
                    if let Some(row) = self.scan.get(self.scan_pos) {
                        self.regs[row_reg as usize] = RegValue::Row(row.clone());
                        self.scan_pos += 1;
                        pc += 1;
                    } else {
                        pc = end_pc as usize;
                    }
                }
                Op::LoadConst { value, out } => {
                    self.regs[out as usize] = RegValue::from_value(&value);
                    pc += 1;
                }
                Op::ReadFieldZeroCopy { row_reg, name, out } => {
                    let value = self.read_field(tx, row_reg, &[name])?;
                    self.regs[out as usize] = RegValue::from_value(&value);
                    pc += 1;
                }
                Op::LoadField { row_reg, path, out } => {
                    let value = self.read_field(tx, row_reg, &path)?;
                    self.regs[out as usize] = RegValue::from_value(&value);
                    pc += 1;
                }
                Op::Copy { from, to } => {
                    self.regs[to as usize] = self.regs[from as usize].clone();
                    pc += 1;
                }
                Op::EvalUnary { op, operand, out } => {
                    let value = self.regs[operand as usize].to_value();
                    let result = match op {
                        UnaryOp::Not => match value {
                            Value::Null => Value::Null,
                            Value::Bool(value) => Value::Bool(!value),
                            _ => Value::Bool(!truthy_value(&value)),
                        },
                        UnaryOp::Neg => match value {
                            Value::Int64(value) => value
                                .checked_neg()
                                .map(Value::Int64)
                                .ok_or_else(|| QueryError::Semantic {
                                    message: "integer negation overflow".to_owned(),
                                })?,
                            Value::Float64(value) => Value::Float64(-value),
                            _ => {
                                return Err(QueryError::Semantic {
                                    message: "unary '-' requires a number".to_owned(),
                                })
                            }
                        },
                    };
                    self.regs[out as usize] = RegValue::from_value(&result);
                    pc += 1;
                }
                Op::EvalExtended { kind, args, out } => {
                    let values = args
                        .iter()
                        .map(|register| self.regs[*register as usize].to_value())
                        .collect::<Vec<_>>();
                    let result = crate::planner::eval_extended_values(&kind, &values)?;
                    self.regs[out as usize] = RegValue::from_value(&result);
                    pc += 1;
                }
                Op::EvalSubquery {
                    program,
                    kind,
                    value,
                    row_reg,
                    outer_alias,
                    out,
                } => {
                    let outer = self.reg_row(row_reg)?.clone();
                    let value = value.map(|register| self.regs[register as usize].to_value());
                    let mut nested = Vm::new(*program).with_outer(outer);
                    nested = nested.with_outer_alias(outer_alias.unwrap_or_default());
                    if let Some(runtime) = self.runtime.clone() {
                        nested = nested.with_runtime(runtime);
                    }
                    let rows = nested.run(tx)?.rows;
                    let result = evaluate_subquery(kind, value, &rows)?;
                    self.regs[out as usize] = RegValue::from_value(&result);
                    pc += 1;
                }
                Op::SetOp {
                    left,
                    right,
                    op,
                    all,
                } => {
                    let mut left_vm = Vm::new(*left);
                    let mut right_vm = Vm::new(*right);
                    if let Some(runtime) = self.runtime.clone() {
                        left_vm = left_vm.with_runtime(runtime.clone());
                        right_vm = right_vm.with_runtime(runtime);
                    }
                    let left_rows = left_vm.run(tx)?.rows;
                    let right_rows = right_vm.run(tx)?.rows;
                    self.output = apply_set_op(op, all, left_rows, right_rows);
                    pc += 1;
                }
                Op::Distinct => {
                    self.output = distinct_rows(&self.output);
                    pc += 1;
                }
                Op::EvalCast {
                    value,
                    type_name,
                    out,
                } => {
                    let source = self.regs[value as usize].to_value();
                    let cast = crate::planner::apply_cast(&source, &type_name)?;
                    self.regs[out as usize] = RegValue::from_value(&cast);
                    pc += 1;
                }
                Op::EvalSystem { name, out } => {
                    self.regs[out as usize] =
                        RegValue::Value(Value::String(crate::planner::system_function(&name)));
                    pc += 1;
                }
                Op::EvalTimeBucket {
                    width,
                    ts_reg,
                    origin_reg,
                    out,
                } => {
                    let ts = nanos_value(&self.regs[ts_reg as usize]);
                    let origin = origin_reg
                        .map(|register| nanos_value(&self.regs[register as usize]))
                        .unwrap_or(Some(0));
                    self.regs[out as usize] = match (ts, origin, width > 0) {
                        (Some(ts), Some(origin), true) => RegValue::Value(Value::Timestamp(
                            Timestamp::from_nanos(origin + floor_div(ts - origin, width) * width),
                        )),
                        _ => RegValue::Null,
                    };
                    pc += 1;
                }
                Op::WindowEval { specs } => {
                    for spec in specs {
                        evaluate_window(&mut self.output, &spec);
                    }
                    pc += 1;
                }
                Op::VectorBatchScan {
                    table_id,
                    scan,
                    columns,
                    filter,
                } => {
                    // The scan plan already embeds the encoded key bounds; the
                    // id is retained for telemetry parity with `OpenTable`.
                    let _ = table_id;
                    self.vector_table =
                        crate::vector::scan_into_table(tx, &scan, &columns, filter.as_ref())?;
                    pc += 1;
                }
                Op::VectorTimeBucketAgg {
                    bucket,
                    group_by,
                    aggregates,
                    order_by,
                    limit,
                    offset,
                } => {
                    let (names, rows) = crate::vector::aggregate_table(
                        &self.vector_table,
                        Some(&bucket),
                        &group_by,
                        aggregates,
                        &order_by,
                        limit,
                        offset,
                    )?;
                    self.output = rows
                        .into_iter()
                        .map(|values| RowSlot {
                            key: Vec::new(),
                            bytes: Vec::new(),
                            columns: names.clone(),
                            values,
                        })
                        .collect();
                    pc += 1;
                }
                Op::VectorWindowEval {
                    specs,
                    base_columns,
                    spec_columns,
                    columns_out,
                    order_by,
                    limit,
                    offset,
                } => {
                    let rows = crate::vector::window_table(
                        &self.vector_table,
                        &specs,
                        &base_columns,
                        &spec_columns,
                        &columns_out,
                        &order_by,
                        limit,
                        offset,
                    )?;
                    self.output = rows
                        .into_iter()
                        .map(|values| RowSlot {
                            key: Vec::new(),
                            bytes: Vec::new(),
                            columns: columns_out.clone(),
                            values,
                        })
                        .collect();
                    pc += 1;
                }
                Op::EvalBinOp {
                    op,
                    left,
                    right,
                    out,
                } => {
                    let left = self.regs[left as usize].to_value();
                    let right = self.regs[right as usize].to_value();
                    let result = eval_binary(op, &left, &right)?;
                    self.regs[out as usize] = RegValue::from_value(&result);
                    pc += 1;
                }
                Op::RowKey { row_reg, out } => {
                    let key = match &self.regs[row_reg as usize] {
                        RegValue::Row(row) => row.key.clone(),
                        _ => Vec::new(),
                    };
                    self.regs[out as usize] = RegValue::Bytes(key);
                    pc += 1;
                }
                Op::Jump { target } => pc = target as usize,
                Op::JumpIfFalse { cond, target } => {
                    if self.regs[cond as usize].truthy() {
                        pc += 1;
                    } else {
                        pc = target as usize;
                    }
                }
                Op::Filter { cond, reject_pc } => {
                    if self.regs[cond as usize].truthy() {
                        pc += 1;
                    } else {
                        pc = reject_pc as usize;
                    }
                }
                Op::Project {
                    sources,
                    names,
                    out,
                } => {
                    let values = sources
                        .iter()
                        .map(|register| self.regs[*register as usize].to_value())
                        .collect();
                    self.regs[out as usize] = RegValue::Row(RowSlot {
                        key: Vec::new(),
                        bytes: Vec::new(),
                        columns: names,
                        values,
                    });
                    pc += 1;
                }
                Op::ProjectStar { row_reg, out } => {
                    let row = self.reg_row(row_reg)?;
                    let (columns, values) = if row.bytes.is_empty() {
                        (row.columns.clone(), row.values.clone())
                    } else {
                        let view = RowView::new(&row.bytes)?;
                        let fields = view.fields()?;
                        (
                            fields.iter().map(|(name, _)| name.clone()).collect(),
                            fields.into_iter().map(|(_, value)| value).collect(),
                        )
                    };
                    self.regs[out as usize] = RegValue::Row(RowSlot {
                        key: row.key.clone(),
                        bytes: Vec::new(),
                        columns,
                        values,
                    });
                    pc += 1;
                }
                Op::Aggregate {
                    group_by,
                    aggregates,
                } => {
                    self.output = aggregate(&self.output, &group_by, &aggregates)?;
                    pc += 1;
                }
                Op::FilterOutput { expr } => {
                    let mut kept = Vec::with_capacity(self.output.len());
                    for row in &self.output {
                        let value =
                            crate::planner::eval_row_expr(&expr, &row.columns, &row.values)?;
                        if matches!(value, Value::Bool(true))
                            || (value != Value::Null && truthy_value(&value))
                        {
                            kept.push(row.clone());
                        }
                    }
                    self.output = kept;
                    pc += 1;
                }
                Op::ProjectOutput { columns } => {
                    for row in &mut self.output {
                        let values = columns
                            .iter()
                            .map(|name| {
                                row.columns
                                    .iter()
                                    .position(|column| column == name)
                                    .and_then(|position| row.values.get(position).cloned())
                                    .unwrap_or(Value::Null)
                            })
                            .collect();
                        row.columns = columns.clone();
                        row.values = values;
                    }
                    pc += 1;
                }
                Op::Sort {
                    column,
                    descending,
                    nulls_first,
                } => {
                    self.output.sort_by(|left, right| {
                        let left = column_value(left, &column);
                        let right = column_value(right, &column);
                        let order = compare_values(&left, &right).unwrap_or(Ordering::Equal);
                        if left.is_null() != right.is_null() {
                            let nulls_first = nulls_first.unwrap_or(descending);
                            if left.is_null() == nulls_first {
                                Ordering::Less
                            } else {
                                Ordering::Greater
                            }
                        } else if descending {
                            order.reverse()
                        } else {
                            order
                        }
                    });
                    pc += 1;
                }
                Op::Limit { offset, count } => {
                    let skip = offset.min(self.output.len() as u64) as usize;
                    if skip > 0 {
                        self.output.drain(..skip);
                    }
                    let keep = count.min(self.output.len() as u64) as usize;
                    self.output.truncate(keep);
                    pc += 1;
                }
                Op::InsertRow {
                    table_id,
                    fields,
                    key_field,
                } => {
                    let values: Vec<(String, Value)> = fields
                        .iter()
                        .map(|(name, register)| {
                            (name.clone(), self.regs[*register as usize].to_value())
                        })
                        .collect();
                    let key_value = values
                        .iter()
                        .find(|(name, _)| name == &key_field)
                        .map(|(_, value)| value.clone())
                        .ok_or_else(|| QueryError::Semantic {
                            message: "insert row is missing its key field".to_owned(),
                        })?;
                    let raw_key = match key_value {
                        Value::String(value) => value.into_bytes(),
                        Value::Int64(value) => value.to_be_bytes().to_vec(),
                        other => format!("{other:?}").into_bytes(),
                    };
                    let key = RecordId::new(TableId::new(table_id), raw_key).encode_key()?;
                    tx.put(key.clone(), encode_row(&values)?)?;
                    if let Some(runtime) = &self.runtime {
                        runtime.on_insert(tx, TableId::new(table_id), &key, &values)?;
                    }
                    self.affected += 1;
                    pc += 1;
                }
                Op::UpdateRow {
                    table_id,
                    key_reg,
                    fields,
                } => {
                    let key = self.reg_bytes(key_reg)?;
                    let current = tx.get(&key)?.ok_or_else(|| QueryError::NotFound {
                        message: "row to update no longer exists".to_owned(),
                    })?;
                    let old_values = RowView::new(&current)?.fields()?;
                    let mut values = old_values.clone();
                    for (name, register) in fields {
                        let value = self.regs[register as usize].to_value();
                        if let Some(existing) = values.iter_mut().find(|(field, _)| field == &name)
                        {
                            existing.1 = value;
                        } else {
                            values.push((name.clone(), value));
                        }
                    }
                    tx.put(key.clone(), encode_row(&values)?)?;
                    if let Some(runtime) = &self.runtime {
                        runtime.on_update(
                            tx,
                            TableId::new(table_id),
                            &key,
                            &old_values,
                            &values,
                        )?;
                    }
                    self.affected += 1;
                    pc += 1;
                }
                Op::DeleteRow { table_id, key_reg } => {
                    let key = self.reg_bytes(key_reg)?;
                    let old_values = match tx.get(&key)? {
                        Some(bytes) => RowView::new(&bytes)?.fields()?,
                        None => Vec::new(),
                    };
                    tx.delete(key.clone())?;
                    if let Some(runtime) = &self.runtime {
                        runtime.on_delete(tx, TableId::new(table_id), &key, &old_values)?;
                    }
                    self.affected += 1;
                    pc += 1;
                }
                Op::Emit { reg } => {
                    if let RegValue::Row(row) = &self.regs[reg as usize] {
                        self.output.push(row.clone());
                    }
                    pc += 1;
                }
            }
        }
        Ok(VmOutcome {
            rows: self.output,
            affected: self.affected,
            columns: self.program.columns,
        })
    }

    fn reg_row(&self, register: Register) -> Result<&RowSlot> {
        match &self.regs[register as usize] {
            RegValue::Row(row) => Ok(row),
            _ => Err(QueryError::Internal {
                message: "register does not hold a row".to_owned(),
            }),
        }
    }

    fn reg_bytes(&self, register: Register) -> Result<Vec<u8>> {
        match &self.regs[register as usize] {
            RegValue::Bytes(bytes) => Ok(bytes.clone()),
            _ => Err(QueryError::Internal {
                message: "register does not hold a key".to_owned(),
            }),
        }
    }

    /// Fills columns that were added after a historical row was written.
    fn with_defaults(&self, mut row: RowSlot) -> RowSlot {
        for (name, value) in &self.defaults {
            if !row.columns.iter().any(|column| column == name) {
                row.columns.push(name.clone());
                row.values.push(value.clone());
            }
        }
        row
    }

    /// Materialises a join row stream; also used recursively for chained joins.
    #[allow(clippy::too_many_arguments)] // left/right scans, predicate and aliases
    fn collect_join(
        &self,
        tx: &mut Transaction,
        left: &crate::planner::ScanPlan,
        right: &crate::planner::ScanPlan,
        kind: JoinKind,
        on: &ScalarExpr,
        left_alias: &str,
        right_alias: &str,
    ) -> Result<Vec<RowSlot>> {
        let left_rows = self.collect_scan(tx, left)?;
        let right_rows = self.collect_scan(tx, right)?;
        let left_columns = self.side_columns(&left_rows, left);
        let right_columns = self.side_columns(&right_rows, right);
        let mut right_matched = vec![false; right_rows.len()];
        let mut rows = Vec::new();
        let keep_unmatched_left = matches!(kind, JoinKind::Left | JoinKind::Full);
        let keep_unmatched_right = matches!(kind, JoinKind::Right | JoinKind::Full);
        for left_row in &left_rows {
            let mut matched = false;
            for (right_index, right_row) in right_rows.iter().enumerate() {
                let (columns, values) =
                    join_columns_values(left_row, right_row, left_alias, right_alias);
                let keep = match crate::planner::eval_row_expr(on, &columns, &values)? {
                    Value::Bool(flag) => flag,
                    Value::Null => false,
                    other => truthy_value(&other),
                };
                if keep {
                    matched = true;
                    if let Some(flag) = right_matched.get_mut(right_index) {
                        *flag = true;
                    }
                    rows.push(RowSlot {
                        key: left_row.key.clone(),
                        bytes: Vec::new(),
                        columns,
                        values,
                    });
                }
            }
            if !matched && keep_unmatched_left {
                rows.push(padded_join_row(
                    left_row,
                    &null_row(&right_columns),
                    left_alias,
                    right_alias,
                    left_row.key.clone(),
                ));
            }
        }
        if keep_unmatched_right {
            let null_left = null_row(&left_columns);
            for (right_index, right_row) in right_rows.iter().enumerate() {
                if right_matched.get(right_index).copied().unwrap_or(false) {
                    continue;
                }
                rows.push(padded_join_row(
                    &null_left,
                    right_row,
                    left_alias,
                    right_alias,
                    right_row.key.clone(),
                ));
            }
        }
        Ok(rows)
    }

    fn side_columns(&self, rows: &[RowSlot], scan: &crate::planner::ScanPlan) -> Vec<String> {
        if let Some(row) = rows.first() {
            return row.columns.clone();
        }
        self.scan_columns(scan)
    }

    fn scan_columns(&self, scan: &crate::planner::ScanPlan) -> Vec<String> {
        use crate::planner::ScanPlan;
        match scan {
            ScanPlan::VirtualRows { columns, .. } => columns.clone(),
            ScanPlan::Subquery { alias, columns, .. } => columns
                .iter()
                .map(|name| {
                    if name.contains('.') {
                        name.clone()
                    } else {
                        format!("{alias}.{name}")
                    }
                })
                .collect(),
            ScanPlan::Join {
                left,
                right,
                left_alias,
                right_alias,
                columns,
                ..
            } => {
                if !columns.is_empty() {
                    return columns.clone();
                }
                let left_row = null_row(&self.scan_columns(left));
                let right_row = null_row(&self.scan_columns(right));
                join_columns_values(&left_row, &right_row, left_alias, right_alias).0
            }
            ScanPlan::PrefixScan { prefix }
            | ScanPlan::FullTableScan { prefix }
            | ScanPlan::BoundedRangeScan { start: prefix, .. } => self
                .runtime
                .as_ref()
                .map(|runtime| runtime.columns_for_prefix(prefix))
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn collect_scan(
        &self,
        tx: &mut Transaction,
        scan: &crate::planner::ScanPlan,
    ) -> Result<Vec<RowSlot>> {
        use crate::planner::ScanPlan;
        if let Some(runtime) = self.runtime.clone() {
            if matches!(
                scan,
                ScanPlan::UniqueIndexGet { .. }
                    | ScanPlan::SecondaryIndexScan { .. }
                    | ScanPlan::IndexOnlyScan { .. }
                    | ScanPlan::FtsBm25Scan { .. }
                    | ScanPlan::HnswVectorSearch { .. }
                    | ScanPlan::GraphEdgeTraversal { .. }
            ) {
                return runtime.open_scan(scan, tx);
            }
        }
        let mut rows = Vec::new();
        match scan {
            ScanPlan::Join {
                left,
                right,
                kind,
                on,
                left_alias,
                right_alias,
                ..
            } => {
                rows = self.collect_join(tx, left, right, *kind, on, left_alias, right_alias)?;
            }
            ScanPlan::VirtualRows {
                columns,
                rows: values,
            } => {
                for row in values {
                    rows.push(RowSlot {
                        key: Vec::new(),
                        bytes: Vec::new(),
                        columns: columns.clone(),
                        values: row.clone(),
                    });
                }
            }
            ScanPlan::Subquery {
                plan,
                alias,
                columns,
            } => {
                let program = Compiler::compile(plan)?;
                let mut nested = Vm::new(program);
                if let Some(outer) = self.outer.as_deref() {
                    nested = nested.with_outer(outer.clone());
                }
                if let Some(runtime) = self.runtime.clone() {
                    nested = nested.with_runtime(runtime);
                }
                let inner_rows = nested.run(tx)?.rows;
                for row in inner_rows {
                    let names: Vec<String> = if columns.is_empty() {
                        row.columns.clone()
                    } else {
                        columns.clone()
                    };
                    rows.push(RowSlot {
                        key: Vec::new(),
                        bytes: Vec::new(),
                        columns: names.iter().map(|name| format!("{alias}.{name}")).collect(),
                        values: row.values,
                    });
                }
            }
            ScanPlan::PointGet { key } => {
                if let Some(bytes) = tx.get(key)? {
                    rows.push(
                        self.with_defaults(materialize_row(RowSlot::from_entry(
                            key.clone(),
                            bytes,
                        ))?),
                    );
                }
            }
            ScanPlan::FullTableScan { prefix } | ScanPlan::PrefixScan { prefix } => {
                for entry in tx.prefix_scan(prefix, usize::MAX)? {
                    if let Some(bytes) = entry.value {
                        rows.push(self.with_defaults(materialize_row(RowSlot::from_entry(
                            entry.key, bytes,
                        ))?));
                    }
                }
            }
            ScanPlan::BoundedRangeScan { start, end } => {
                for entry in tx.range_scan(start, end, usize::MAX)? {
                    if let Some(bytes) = entry.value {
                        rows.push(self.with_defaults(materialize_row(RowSlot::from_entry(
                            entry.key, bytes,
                        ))?));
                    }
                }
            }
            ScanPlan::LinkTraversal { .. } => {
                let prefix = Vec::new();
                for entry in tx.prefix_scan(&prefix, usize::MAX)? {
                    if let Some(bytes) = entry.value {
                        rows.push(RowSlot::from_entry(entry.key, bytes));
                    }
                }
            }
            _ => {}
        }
        Ok(rows)
    }

    fn open_table(
        &mut self,
        tx: &mut Transaction,
        _table_id: u32,
        scan: &crate::planner::ScanPlan,
    ) -> Result<()> {
        use crate::planner::ScanPlan;
        self.scan.clear();
        self.scan_pos = 0;
        if let ScanPlan::Join {
            left,
            right,
            kind,
            on,
            left_alias,
            right_alias,
            ..
        } = scan
        {
            self.scan = self.collect_join(tx, left, right, *kind, on, left_alias, right_alias)?;
            return Ok(());
        }
        if let Some(runtime) = self.runtime.clone() {
            if matches!(
                scan,
                ScanPlan::UniqueIndexGet { .. }
                    | ScanPlan::SecondaryIndexScan { .. }
                    | ScanPlan::IndexOnlyScan { .. }
                    | ScanPlan::FtsBm25Scan { .. }
                    | ScanPlan::HnswVectorSearch { .. }
                    | ScanPlan::GraphEdgeTraversal { .. }
            ) {
                let rows = runtime.open_scan(scan, tx)?;
                self.scan = rows;
                return Ok(());
            }
        }
        self.scan = self.collect_scan(tx, scan)?;
        Ok(())
    }

    fn read_field(&self, tx: &Transaction, row_reg: Register, path: &[String]) -> Result<Value> {
        let row = self.reg_row(row_reg)?;
        let mut current = row.clone();
        // A fully qualified reference (`pg_catalog.pg_namespace.nspname`,
        // `nodes.id`) resolves against in-memory row columns by suffix before
        // any record-link traversal is attempted.
        if current.bytes.is_empty() {
            let full = path.join(".");
            if let Some(position) = crate::planner::resolve_column(&current.columns, &full)? {
                return Ok(current.values.get(position).cloned().unwrap_or(Value::Null));
            }
        }
        if path.len() >= 2 && current.bytes.is_empty() {
            let joined = format!("{}.{}", path[0], path[1]);
            if let Some(position) = current.columns.iter().position(|name| name == &joined) {
                return Ok(current.values.get(position).cloned().unwrap_or(Value::Null));
            }
            // A qualifier matching the enclosing alias resolves against the
            // outer row; every other qualifier resolves against the inner row.
            if !self.outer_alias.is_empty() && self.outer_alias == path[0] {
                if let Some(outer) = self.outer.as_deref() {
                    let position = outer
                        .columns
                        .iter()
                        .position(|name| name == &joined)
                        .or_else(|| {
                            crate::planner::resolve_column(&outer.columns, &path[1])
                                .ok()
                                .flatten()
                        });
                    if let Some(position) = position {
                        return Ok(outer.values.get(position).cloned().unwrap_or(Value::Null));
                    }
                }
                return Ok(Value::Null);
            }
            if let Some(position) = crate::planner::resolve_column(&current.columns, &path[0])? {
                if let Some(Value::RecordId(id)) = current.values.get(position) {
                    let key = RecordId::new(id.table_id(), id.key_bytes()).encode_key()?;
                    if let Some(bytes) = tx.get(&key)? {
                        return Ok(RowView::new(&bytes)?
                            .get(&path[1])?
                            .map(|field| field.to_owned())
                            .unwrap_or(Value::Null));
                    }
                    return Ok(Value::Null);
                }
            }
            if let Some(position) = crate::planner::resolve_column(&current.columns, &path[1])? {
                return Ok(current.values.get(position).cloned().unwrap_or(Value::Null));
            }
            // Three-part catalog references (`pg_catalog.pg_constraint.oid`)
            // first try the table-qualified suffix, then the bare column name.
            if let (Some(last), Some(table)) = (path.last(), path.get(path.len() - 2)) {
                let qualified = format!("{table}.{last}");
                for candidate in [qualified.as_str(), last.as_str()] {
                    if let Ok(Some(position)) =
                        crate::planner::resolve_column(&current.columns, candidate)
                    {
                        return Ok(current.values.get(position).cloned().unwrap_or(Value::Null));
                    }
                }
            }
        }
        for (index, segment) in path.iter().enumerate() {
            let value = if current.bytes.is_empty() {
                crate::planner::resolve_column(&current.columns, segment)?
                    .and_then(|position| current.values.get(position).cloned())
                    .unwrap_or(Value::Null)
            } else {
                match RowView::new(&current.bytes)?.get(segment)? {
                    Some(field) => field.to_owned(),
                    None => Value::Null,
                }
            };
            if index + 1 == path.len() {
                return Ok(value);
            }
            let Value::RecordId(id) = value else {
                return Ok(Value::Null);
            };
            let key = RecordId::new(id.table_id(), id.key_bytes()).encode_key()?;
            let Some(bytes) = tx.get(&key)? else {
                return Ok(Value::Null);
            };
            current = RowSlot::from_entry(key, bytes);
        }
        Ok(Value::Null)
    }
}

/// Evaluates a binary operator on two values.
pub fn eval_binary(op: BinaryOp, left: &Value, right: &Value) -> Result<Value> {
    match op {
        BinaryOp::And => match (sql_truth(left), sql_truth(right)) {
            (Some(false), _) | (_, Some(false)) => Ok(Value::Bool(false)),
            (Some(true), Some(true)) => Ok(Value::Bool(true)),
            _ => Ok(Value::Null),
        },
        BinaryOp::Or => match (sql_truth(left), sql_truth(right)) {
            (Some(true), _) | (_, Some(true)) => Ok(Value::Bool(true)),
            (Some(false), Some(false)) => Ok(Value::Bool(false)),
            _ => Ok(Value::Null),
        },
        BinaryOp::Concat => {
            if left.is_null() || right.is_null() {
                Ok(Value::Null)
            } else {
                Ok(Value::String(format!(
                    "{}{}",
                    crate::planner::value_text(left),
                    crate::planner::value_text(right)
                )))
            }
        }
        BinaryOp::Matches => Ok(Value::Bool(match (left, right) {
            (Value::String(haystack), Value::String(needle)) => haystack.contains(needle),
            _ => false,
        })),
        BinaryOp::VectorDistance => {
            let vector = |value: &Value| -> Result<Vec<f32>> {
                match value {
                    Value::Vector(values) => Ok(values.clone()),
                    _ => Err(QueryError::Semantic {
                        message: "vector distance requires vector operands".to_owned(),
                    }),
                }
            };
            Ok(Value::Float64(
                DistanceMetric::L2.distance(&vector(left)?, &vector(right)?)?,
            ))
        }
        BinaryOp::Eq | BinaryOp::Ne => {
            if left.is_null() || right.is_null() {
                return Ok(Value::Null);
            }
            let equal = values_equal(left, right);
            Ok(Value::Bool(if op == BinaryOp::Eq { equal } else { !equal }))
        }
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            let Some(ordering) = compare_values(left, right) else {
                return Ok(Value::Null);
            };
            Ok(Value::Bool(match op {
                BinaryOp::Lt => ordering == Ordering::Less,
                BinaryOp::Le => ordering != Ordering::Greater,
                BinaryOp::Gt => ordering == Ordering::Greater,
                _ => ordering != Ordering::Less,
            }))
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
            if left.is_null() || right.is_null() {
                return Ok(Value::Null);
            }
            match (left, right) {
                (Value::Int64(left), Value::Int64(right)) => {
                    let value = match op {
                        BinaryOp::Add => left.checked_add(*right),
                        BinaryOp::Sub => left.checked_sub(*right),
                        BinaryOp::Mul => left.checked_mul(*right),
                        BinaryOp::Div => {
                            if *right == 0 {
                                return Err(QueryError::Semantic {
                                    message: "division by zero".to_owned(),
                                });
                            }
                            left.checked_div(*right)
                        }
                        BinaryOp::Mod => {
                            if *right == 0 {
                                return Err(QueryError::Semantic {
                                    message: "modulo by zero".to_owned(),
                                });
                            }
                            left.checked_rem(*right)
                        }
                        _ => None,
                    };
                    value.map(Value::Int64).ok_or_else(|| QueryError::Semantic {
                        message: "integer arithmetic overflow".to_owned(),
                    })
                }
                _ => {
                    let left = numeric(left)?;
                    let right = numeric(right)?;
                    let value = match op {
                        BinaryOp::Add => left + right,
                        BinaryOp::Sub => left - right,
                        BinaryOp::Mul => left * right,
                        BinaryOp::Div => {
                            if right == 0.0 {
                                return Err(QueryError::Semantic {
                                    message: "division by zero".to_owned(),
                                });
                            }
                            left / right
                        }
                        BinaryOp::Mod => left % right,
                        _ => {
                            return Err(QueryError::Internal {
                                message: "bad operator".into(),
                            })
                        }
                    };
                    Ok(Value::Float64(value))
                }
            }
        }
    }
}

trait Truthy {
    fn truthy(&self) -> bool;
}

impl Truthy for Value {
    fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(value) => *value,
            Value::Int64(value) => *value != 0,
            Value::Float64(value) => *value != 0.0,
            Value::String(value) => !value.is_empty(),
            _ => true,
        }
    }
}

fn numeric(value: &Value) -> Result<f64> {
    match value {
        Value::Int64(value) => Ok(*value as f64),
        Value::Float64(value) => Ok(*value),
        Value::Bool(value) => Ok(if *value { 1.0 } else { 0.0 }),
        _ => Err(QueryError::Semantic {
            message: "arithmetic requires numeric operands".to_owned(),
        }),
    }
}

/// SQL equality as used by `DISTINCT` and set operations: `NULL = NULL`.
fn sql_value_equal(left: &Value, right: &Value) -> bool {
    if left.is_null() || right.is_null() {
        return left.is_null() && right.is_null();
    }
    values_equal(left, right)
}

fn sql_row_equal(left: &RowSlot, right: &RowSlot) -> bool {
    left.values.len() == right.values.len()
        && left
            .values
            .iter()
            .zip(&right.values)
            .all(|(left, right)| sql_value_equal(left, right))
}

fn distinct_rows(rows: &[RowSlot]) -> Vec<RowSlot> {
    let mut out: Vec<RowSlot> = Vec::new();
    for row in rows {
        if !out.iter().any(|existing| sql_row_equal(existing, row)) {
            out.push(row.clone());
        }
    }
    out
}

fn apply_set_op(op: SetOpKind, all: bool, left: Vec<RowSlot>, right: Vec<RowSlot>) -> Vec<RowSlot> {
    let mut out = Vec::new();
    match op {
        SetOpKind::Union => {
            for row in left {
                out.push(row);
            }
            for row in right {
                if all
                    || !out
                        .iter()
                        .any(|existing: &RowSlot| sql_row_equal(existing, &row))
                {
                    out.push(row);
                }
            }
        }
        SetOpKind::Intersect => {
            for (index, row) in left.iter().enumerate() {
                let seen_left = left[..index]
                    .iter()
                    .filter(|other| sql_row_equal(other, row))
                    .count();
                let in_right = right
                    .iter()
                    .filter(|other| sql_row_equal(other, row))
                    .count();
                let keep = if all {
                    in_right > 0 && seen_left < in_right
                } else {
                    in_right > 0 && !out.iter().any(|existing| sql_row_equal(existing, row))
                };
                if keep {
                    out.push(row.clone());
                }
            }
        }
        SetOpKind::Except => {
            for (index, row) in left.iter().enumerate() {
                let seen_left = left[..index]
                    .iter()
                    .filter(|other| sql_row_equal(other, row))
                    .count();
                let in_right = right
                    .iter()
                    .filter(|other| sql_row_equal(other, row))
                    .count();
                let keep = if all {
                    seen_left >= in_right
                } else {
                    in_right == 0 && !out.iter().any(|existing| sql_row_equal(existing, row))
                };
                if keep {
                    out.push(row.clone());
                }
            }
        }
    }
    out
}

fn evaluate_subquery(kind: SubqueryKind, value: Option<Value>, rows: &[RowSlot]) -> Result<Value> {
    match kind {
        SubqueryKind::Scalar => match rows.len() {
            0 => Ok(Value::Null),
            1 => Ok(rows[0].values.first().cloned().unwrap_or(Value::Null)),
            _ => Err(QueryError::Semantic {
                message: "more than one row returned by a subquery used as an expression".into(),
            }),
        },
        SubqueryKind::Exists { negated } => Ok(Value::Bool(!rows.is_empty() != negated)),
        SubqueryKind::In { negated } => {
            let needle = value.unwrap_or(Value::Null);
            if rows.is_empty() {
                return Ok(Value::Bool(negated));
            }
            if needle.is_null() {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            for row in rows {
                let candidate = row.values.first().cloned().unwrap_or(Value::Null);
                if candidate.is_null() {
                    saw_null = true;
                } else if values_equal(&needle, &candidate) {
                    return Ok(Value::Bool(!negated));
                }
            }
            if saw_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(negated))
            }
        }
    }
}

pub(crate) fn values_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null, _) | (_, Value::Null) => false,
        (Value::Int64(left), Value::Float64(right)) => (*left as f64) == *right,
        (Value::Float64(left), Value::Int64(right)) => *left == (*right as f64),
        _ => left == right,
    }
}

pub(crate) fn compare_values(left: &Value, right: &Value) -> Option<Ordering> {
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

fn materialize_row(row: RowSlot) -> Result<RowSlot> {
    if row.bytes.is_empty() {
        return Ok(row);
    }
    let fields = RowView::new(&row.bytes)?.fields()?;
    Ok(RowSlot {
        key: row.key,
        bytes: Vec::new(),
        columns: fields.iter().map(|(name, _)| name.clone()).collect(),
        values: fields.into_iter().map(|(_, value)| value).collect(),
    })
}

/// SQL three-valued truth: `NULL` has no truth value rather than being false.
pub(crate) fn sql_truth(value: &Value) -> Option<bool> {
    match value {
        Value::Null => None,
        Value::Bool(value) => Some(*value),
        other => Some(truthy_value(other)),
    }
}

pub(crate) fn truthy_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Int64(number) => *number != 0,
        Value::Float64(number) => *number != 0.0,
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn null_row(columns: &[String]) -> RowSlot {
    RowSlot {
        key: Vec::new(),
        bytes: Vec::new(),
        columns: columns.to_vec(),
        values: vec![Value::Null; columns.len()],
    }
}

fn padded_join_row(
    left: &RowSlot,
    right: &RowSlot,
    left_alias: &str,
    right_alias: &str,
    key: Vec<u8>,
) -> RowSlot {
    let (columns, values) = join_columns_values(left, right, left_alias, right_alias);
    RowSlot {
        key,
        bytes: Vec::new(),
        columns,
        values,
    }
}

/// Builds a joined row with qualified column names on collisions.
fn join_columns_values(
    left: &RowSlot,
    right: &RowSlot,
    left_alias: &str,
    right_alias: &str,
) -> (Vec<String>, Vec<Value>) {
    let mut columns = Vec::with_capacity(left.columns.len() + right.columns.len());
    let mut values = Vec::with_capacity(left.values.len() + right.values.len());
    // Columns already qualified by an inner join keep their name; chained
    // joins must not double-prefix (`a.b.id`) or projectors cannot resolve them.
    for (name, value) in left.columns.iter().zip(&left.values) {
        columns.push(if name.contains('.') {
            name.clone()
        } else {
            format!("{left_alias}.{name}")
        });
        values.push(value.clone());
    }
    for (name, value) in right.columns.iter().zip(&right.values) {
        columns.push(if name.contains('.') {
            name.clone()
        } else {
            format!("{right_alias}.{name}")
        });
        values.push(value.clone());
    }
    (columns, values)
}

fn column_value(row: &RowSlot, name: &str) -> Value {
    row.columns
        .iter()
        .position(|column| column == name)
        .and_then(|position| row.values.get(position).cloned())
        .unwrap_or(Value::Null)
}

fn aggregate(
    rows: &[RowSlot],
    group_by: &[String],
    aggregates: &[(AggFunc, String, String)],
) -> Result<Vec<RowSlot>> {
    if rows.is_empty() && group_by.is_empty() {
        let columns = aggregates
            .iter()
            .map(|(_, _, alias)| alias.clone())
            .collect();
        let values = aggregates
            .iter()
            .map(|(func, _, _)| match func {
                AggFunc::Count => Value::Int64(0),
                AggFunc::ArrayAgg => Value::String(String::new()),
                _ => Value::Null,
            })
            .collect();
        return Ok(vec![RowSlot {
            key: Vec::new(),
            bytes: Vec::new(),
            columns,
            values,
        }]);
    }

    let mut groups: Vec<(Vec<Value>, Vec<Vec<Value>>)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let keys: Vec<Value> = group_by
            .iter()
            .map(|name| column_value(row, name))
            .collect();
        let signature = format!("{keys:?}");
        let index = match positions.get(&signature) {
            Some(index) => *index,
            None => {
                let index = groups.len();
                positions.insert(signature, index);
                groups.push((keys, Vec::new()));
                index
            }
        };
        groups[index].1.push(
            aggregates
                .iter()
                .map(|(_, column, _)| {
                    if column == "*" {
                        Value::Bool(true)
                    } else {
                        column_value(row, column)
                    }
                })
                .collect(),
        );
    }

    let mut out = Vec::with_capacity(groups.len());
    for (keys, values) in groups {
        let mut columns: Vec<String> = group_by.to_vec();
        let mut result: Vec<Value> = keys;
        for (index, (func, _, alias)) in aggregates.iter().enumerate() {
            let inputs: Vec<Value> = values
                .iter()
                .filter_map(|row_values| row_values.get(index).cloned())
                .collect();
            columns.push(alias.clone());
            result.push(compute_aggregate(*func, &inputs));
        }
        out.push(RowSlot {
            key: Vec::new(),
            bytes: Vec::new(),
            columns,
            values: result,
        });
    }
    Ok(out)
}

fn compute_aggregate(func: AggFunc, values: &[Value]) -> Value {
    match func {
        AggFunc::Count => {
            Value::Int64(values.iter().filter(|value| !value.is_null()).count() as i64)
        }
        AggFunc::ArrayAgg => Value::String(
            values
                .iter()
                .filter(|value| !value.is_null())
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join(" "),
        ),
        AggFunc::Sum | AggFunc::Avg => {
            let numbers: Vec<f64> = values
                .iter()
                .filter_map(|value| numeric(value).ok())
                .collect();
            if numbers.is_empty() {
                Value::Null
            } else {
                let sum: f64 = numbers.iter().sum();
                let result = if func == AggFunc::Avg {
                    sum / numbers.len() as f64
                } else {
                    sum
                };
                Value::Float64(result)
            }
        }
        AggFunc::CountDistinct => {
            let mut unique: Vec<&Value> = Vec::new();
            for value in values.iter().filter(|value| !value.is_null()) {
                if !unique.iter().any(|existing| values_equal(existing, value)) {
                    unique.push(value);
                }
            }
            Value::Int64(unique.len() as i64)
        }
        AggFunc::SumDistinct | AggFunc::AvgDistinct => {
            let mut unique: Vec<f64> = Vec::new();
            for value in values.iter().filter_map(|value| numeric(value).ok()) {
                if !unique.contains(&value) {
                    unique.push(value);
                }
            }
            if unique.is_empty() {
                Value::Null
            } else {
                let sum: f64 = unique.iter().sum();
                Value::Float64(if func == AggFunc::AvgDistinct {
                    sum / unique.len() as f64
                } else {
                    sum
                })
            }
        }
        AggFunc::Bm25 => Value::Null,
        AggFunc::Min | AggFunc::Max => {
            let mut best: Option<&Value> = None;
            for value in values {
                if value.is_null() {
                    continue;
                }
                let take = best.map_or(true, |current| {
                    let order = compare_values(value, current).unwrap_or(Ordering::Equal);
                    if func == AggFunc::Min {
                        order == Ordering::Less
                    } else {
                        order == Ordering::Greater
                    }
                });
                if take {
                    best = Some(value);
                }
            }
            best.cloned().unwrap_or(Value::Null)
        }
    }
}

fn nanos_value(value: &RegValue) -> Option<i64> {
    match value {
        RegValue::Int(value) => Some(*value),
        RegValue::Value(Value::Int64(value)) => Some(*value),
        RegValue::Value(Value::Timestamp(value)) => Some(value.as_nanos()),
        _ => None,
    }
}

fn value_rank(value: &Value) -> u8 {
    match value {
        Value::Null => 0,
        Value::Bool(_) => 1,
        Value::Int64(_) => 2,
        Value::Float64(_) => 3,
        Value::Timestamp(_) => 4,
        Value::Decimal(_) => 5,
        Value::String(_) => 6,
        _ => 7,
    }
}

/// Deterministic total ordering used by window partition/order evaluation.
pub fn value_cmp(left: &Value, right: &Value) -> Ordering {
    let left_rank = value_rank(left);
    let right_rank = value_rank(right);
    if left_rank != right_rank {
        return left_rank.cmp(&right_rank);
    }
    let within = match (left, right) {
        (Value::Int64(left), Value::Int64(right)) => left.cmp(right),
        (Value::Float64(left), Value::Float64(right)) => {
            left.partial_cmp(right).unwrap_or(Ordering::Equal)
        }
        (Value::Int64(left), Value::Float64(right)) => {
            (*left as f64).partial_cmp(right).unwrap_or(Ordering::Equal)
        }
        (Value::Float64(left), Value::Int64(right)) => left
            .partial_cmp(&(*right as f64))
            .unwrap_or(Ordering::Equal),
        (Value::Bool(left), Value::Bool(right)) => left.cmp(right),
        (Value::Timestamp(left), Value::Timestamp(right)) => left.as_nanos().cmp(&right.as_nanos()),
        (Value::Decimal(left), Value::Decimal(right)) => left
            .as_f64()
            .partial_cmp(&right.as_f64())
            .unwrap_or(Ordering::Equal),
        (Value::String(left), Value::String(right)) => left.cmp(right),
        _ => format!("{left:?}").cmp(&format!("{right:?}")),
    };
    within.then_with(|| format!("{left:?}").cmp(&format!("{right:?}")))
}

fn order_values(row: &RowSlot, columns: &[(String, bool, Option<bool>)]) -> Vec<Value> {
    columns
        .iter()
        .map(|(name, _, _)| column_value(row, name))
        .collect()
}

fn set_column(row: &mut RowSlot, name: &str, value: Value) {
    if let Some(position) = row.columns.iter().position(|column| column == name) {
        if let Some(slot) = row.values.get_mut(position) {
            *slot = value;
        }
    } else {
        row.columns.push(name.to_owned());
        row.values.push(value);
    }
}

fn frame_index(bound: FrameBound, current: usize, len: usize) -> usize {
    match bound {
        FrameBound::UnboundedPreceding => 0,
        FrameBound::Preceding(offset) => current.saturating_sub(offset.max(0) as usize),
        FrameBound::CurrentRow => current,
        FrameBound::Following(offset) => (current + offset.max(0) as usize).min(len - 1),
        FrameBound::UnboundedFollowing => len - 1,
    }
    .min(len - 1)
}

fn numeric_value(value: &Value) -> Option<f64> {
    match value {
        Value::Int64(value) => Some(*value as f64),
        Value::Float64(value) => Some(*value),
        Value::Decimal(value) => Some(value.as_f64()),
        Value::Timestamp(value) => Some(value.as_nanos() as f64),
        _ => None,
    }
}

fn evaluate_window(rows: &mut [RowSlot], spec: &WindowSpec) {
    if rows.is_empty() {
        return;
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut keys: HashMap<String, usize> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if spec.partition_by.is_empty() {
            if groups.is_empty() {
                groups.push(Vec::new());
            }
            groups[0].push(index);
            continue;
        }
        let key = format!(
            "{:?}",
            order_values(
                row,
                &spec
                    .partition_by
                    .iter()
                    .map(|name| (name.clone(), false, None))
                    .collect::<Vec<_>>()
            )
        );
        let group = *keys.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(index);
    }

    for group in &mut groups {
        if spec.order_by.is_empty() {
            // Input order is the deterministic scan order.
        } else {
            group.sort_by(|left, right| {
                let left_values = order_values(&rows[*left], &spec.order_by);
                let right_values = order_values(&rows[*right], &spec.order_by);
                let mut ordering = Ordering::Equal;
                for (position, (_, descending, nulls_first)) in spec.order_by.iter().enumerate() {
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

        let peer_ends: Vec<usize> = if spec.order_by.is_empty() {
            vec![group.len().saturating_sub(1); group.len()]
        } else {
            (0..group.len())
                .map(|position| {
                    let current = order_values(&rows[group[position]], &spec.order_by);
                    let mut end = position;
                    for later in position + 1..group.len() {
                        let candidate = order_values(&rows[group[later]], &spec.order_by);
                        if current
                            .iter()
                            .zip(&candidate)
                            .any(|(left, right)| value_cmp(left, right) != Ordering::Equal)
                        {
                            break;
                        }
                        end = later;
                    }
                    end
                })
                .collect()
        };

        match spec.func {
            crate::ast::WindowFunc::RowNumber => {
                for (position, index) in group.iter().enumerate() {
                    set_column(
                        &mut rows[*index],
                        &spec.alias,
                        Value::Int64(position as i64 + 1),
                    );
                }
            }
            crate::ast::WindowFunc::Rank | crate::ast::WindowFunc::DenseRank => {
                let dense = spec.func == crate::ast::WindowFunc::DenseRank;
                let mut rank = 0_i64;
                let mut previous_peer = usize::MAX;
                for (position, index) in group.iter().enumerate() {
                    if peer_ends[position] != previous_peer {
                        previous_peer = peer_ends[position];
                        rank += if dense { 1 } else { position as i64 + 1 - rank };
                    }
                    set_column(&mut rows[*index], &spec.alias, Value::Int64(rank));
                }
            }
            crate::ast::WindowFunc::Count
            | crate::ast::WindowFunc::Sum
            | crate::ast::WindowFunc::Avg
            | crate::ast::WindowFunc::Min
            | crate::ast::WindowFunc::Max => {
                let column = spec.arg.clone().unwrap_or_default();
                let numbers: Vec<Option<f64>> = group
                    .iter()
                    .map(|index| numeric_value(&column_value(&rows[*index], &column)))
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
                for (position, index) in group.iter().enumerate() {
                    let (start, end) = match &spec.frame {
                        Some(frame) => (
                            frame_index(frame.start, position, group.len()),
                            frame_index(frame.end, position, group.len()),
                        ),
                        None if spec.order_by.is_empty() => (0, group.len() - 1),
                        None => (0, peer_ends[position]),
                    };
                    let sum = prefix[end + 1].0 - prefix[start].0;
                    let count = prefix[end + 1].1 - prefix[start].1;
                    let value = match spec.func {
                        crate::ast::WindowFunc::Count => Value::Int64(
                            if spec.arg.as_deref().map_or(true, |column| column == "*") {
                                (end.saturating_sub(start) + 1) as i64
                            } else {
                                count
                            },
                        ),
                        crate::ast::WindowFunc::Sum if count == group.len() as i64 => {
                            Value::Float64(sum)
                        }
                        crate::ast::WindowFunc::Sum => Value::Float64(sum),
                        crate::ast::WindowFunc::Avg => {
                            Value::Float64(if count == 0 { 0.0 } else { sum / count as f64 })
                        }
                        crate::ast::WindowFunc::Min | crate::ast::WindowFunc::Max => {
                            let mut best: Option<Value> = None;
                            for offset in start..=end {
                                let candidate = column_value(&rows[group[offset]], &column);
                                if candidate.is_null() {
                                    continue;
                                }
                                best = Some(match best {
                                    None => candidate,
                                    Some(current) => {
                                        let ordering = value_cmp(&candidate, &current);
                                        if (spec.func == crate::ast::WindowFunc::Min
                                            && ordering == Ordering::Less)
                                            || (spec.func == crate::ast::WindowFunc::Max
                                                && ordering == Ordering::Greater)
                                        {
                                            candidate
                                        } else {
                                            current
                                        }
                                    }
                                });
                            }
                            best.unwrap_or(Value::Null)
                        }
                        _ => Value::Null,
                    };
                    set_column(&mut rows[*index], &spec.alias, value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_operators_and_null_semantics() -> Result<()> {
        assert_eq!(
            eval_binary(BinaryOp::Add, &Value::Int64(2), &Value::Int64(3))?,
            Value::Int64(5)
        );
        assert_eq!(
            eval_binary(BinaryOp::Eq, &Value::Int64(2), &Value::Float64(2.0))?,
            Value::Bool(true)
        );
        assert_eq!(
            eval_binary(BinaryOp::And, &Value::Null, &Value::Bool(true))?,
            Value::Null
        );
        assert_eq!(
            eval_binary(BinaryOp::And, &Value::Null, &Value::Bool(false))?,
            Value::Bool(false)
        );
        assert_eq!(
            eval_binary(BinaryOp::Or, &Value::Null, &Value::Bool(true))?,
            Value::Bool(true)
        );
        assert_eq!(
            eval_binary(BinaryOp::Eq, &Value::Null, &Value::Int64(1))?,
            Value::Null
        );
        assert_eq!(
            eval_binary(
                BinaryOp::Concat,
                &Value::String("a".into()),
                &Value::String("b".into())
            )?,
            Value::String("ab".into())
        );
        assert!(eval_binary(BinaryOp::Div, &Value::Int64(1), &Value::Int64(0)).is_err());
        Ok(())
    }

    #[test]
    fn aggregates_compute_groups() -> Result<()> {
        let row = |group: &str, age: i64| RowSlot {
            key: Vec::new(),
            bytes: Vec::new(),
            columns: vec!["dept".to_owned(), "age".to_owned()],
            values: vec![Value::String(group.to_owned()), Value::Int64(age)],
        };
        let rows = vec![row("a", 20), row("a", 30), row("b", 40)];
        let result = aggregate(
            &rows,
            &["dept".to_owned()],
            &[(AggFunc::Count, "age".to_owned(), "n".to_owned())],
        )?;
        assert_eq!(result.len(), 2);
        assert_eq!(
            result[0].values,
            vec![Value::String("a".to_owned()), Value::Int64(2)]
        );
        Ok(())
    }
}
