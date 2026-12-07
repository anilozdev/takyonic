//! Compact register-based bytecode for TQL execution plans.

use takyonic_core::{RecordId, TableId, Value};

use crate::ast::{AggFunc, BinaryOp, OrderTerm, SetOpKind, SubqueryKind, UnaryOp};
use crate::error::{QueryError, Result};
use crate::planner::{
    plan_output_columns, width_nanos, Assignment, ExtendedKind, ExtendedScalar, PhysicalPlan,
    PlanKind, Projection, ScalarExpr, ScanPlan, WindowSpec,
};
use crate::vector::{VectorBucketSpec, VectorPredicate};

/// A virtual register index (`R0..R255`).
pub type Register = u8;

/// Register-based instruction set emitted for a [`crate::planner::PhysicalPlan`].
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// Opens a table scan described by a physical `ScanPlan`.
    OpenTable {
        /// Numeric table id.
        table_id: u32,
        /// Scan strategy chosen by the optimiser.
        scan: ScanPlan,
        /// Lazy default values for columns added after rows were written.
        defaults: Vec<(String, Value)>,
    },
    /// Performs a direct point lookup into a single-row scan slot.
    PointLookup {
        /// Register holding the encoded key.
        key_reg: Register,
        /// Destination row register.
        row_reg: Register,
    },
    /// Advances the active scan; jumps to `end_pc` when exhausted.
    ScanNext {
        /// Destination row register.
        row_reg: Register,
        /// Instruction index to jump to at end of scan.
        end_pc: u16,
    },
    /// Loads a constant into a register.
    LoadConst {
        /// Constant value.
        value: Value,
        /// Destination register.
        out: Register,
    },
    /// Reads one field of a row via `RecordView` (no full-row decode).
    ReadFieldZeroCopy {
        /// Source row register.
        row_reg: Register,
        /// Field name.
        name: String,
        /// Destination register.
        out: Register,
    },
    /// Reads a field through a multi-segment path (`author.name`).
    LoadField {
        /// Source row register.
        row_reg: Register,
        /// Field path.
        path: Vec<String>,
        /// Destination register.
        out: Register,
    },
    /// Copies one register into another.
    Copy {
        /// Source register.
        from: Register,
        /// Destination register.
        to: Register,
    },
    /// Applies a unary operator.
    EvalUnary {
        /// Operator.
        op: UnaryOp,
        /// Source register.
        operand: Register,
        /// Destination register.
        out: Register,
    },
    /// Evaluates a compiled subquery against the current row.
    EvalSubquery {
        /// Compiled inner program.
        program: Box<Program>,
        /// How the result is consumed.
        kind: SubqueryKind,
        /// Register holding the `IN` left operand, when present.
        value: Option<Register>,
        /// Current outer row register for correlated references.
        row_reg: Register,
        /// Alias of the enclosing relation.
        outer_alias: Option<String>,
        /// Destination register.
        out: Register,
    },
    /// Evaluates a set operation over two compiled branch programs.
    SetOp {
        /// Left branch.
        left: Box<Program>,
        /// Right branch.
        right: Box<Program>,
        /// Set operator.
        op: SetOpKind,
        /// Whether to keep duplicates.
        all: bool,
    },
    /// Deduplicates emitted rows using SQL `DISTINCT` equality.
    Distinct,
    /// Evaluates a Wave 1 extended expression from already-computed children.
    EvalExtended {
        /// Runtime shape of the expression.
        kind: ExtendedKind,
        /// Registers holding evaluated children in canonical order.
        args: Vec<Register>,
        /// Destination register.
        out: Register,
    },
    /// Applies a PostgreSQL-style `::type` cast to a register.
    EvalCast {
        /// Source register.
        value: Register,
        /// Target type name.
        type_name: String,
        /// Destination register.
        out: Register,
    },
    /// Evaluates a zero-argument handshake / session function.
    EvalSystem {
        /// Function name.
        name: String,
        /// Destination register.
        out: Register,
    },
    /// Evaluates exact integer time-bucket alignment into `out`.
    EvalTimeBucket {
        /// Bucket width in nanoseconds.
        width: i64,
        /// Register holding the timestamp.
        ts_reg: Register,
        /// Optional origin register.
        origin_reg: Option<Register>,
        /// Destination register.
        out: Register,
    },
    /// Evaluates analytic window functions over all emitted rows.
    WindowEval {
        /// Resolved window functions.
        specs: Vec<WindowSpec>,
    },
    /// Streams storage records into reusable 128-row columnar batches.
    VectorBatchScan {
        /// Numeric table id.
        table_id: u32,
        /// Scan strategy chosen by the optimiser.
        scan: ScanPlan,
        /// Fields decoded into typed column buffers.
        columns: Vec<String>,
        /// Columnar predicate applied before accumulation.
        filter: Option<VectorPredicate>,
    },
    /// Vectorized `TIME_BUCKET` hash aggregation over the resident columns.
    VectorTimeBucketAgg {
        /// Bucket descriptor.
        bucket: VectorBucketSpec,
        /// Group key column names.
        group_by: Vec<String>,
        /// `(function, input column, alias)` triples.
        aggregates: Vec<(AggFunc, String, String)>,
        /// Outer ordering.
        order_by: Vec<OrderTerm>,
        /// Row limit.
        limit: Option<u64>,
        /// Row offset.
        offset: Option<u64>,
    },
    /// Vectorized columnar window evaluation over the resident columns.
    VectorWindowEval {
        /// Resolved window functions.
        specs: Vec<WindowSpec>,
        /// Projection columns emitted before window aliases.
        base_columns: Vec<String>,
        /// Output position of each window spec.
        spec_columns: Vec<usize>,
        /// Declared output columns.
        columns_out: Vec<String>,
        /// Outer ordering.
        order_by: Vec<OrderTerm>,
        /// Row limit.
        limit: Option<u64>,
        /// Row offset.
        offset: Option<u64>,
    },
    /// Applies a binary operator.
    EvalBinOp {
        /// Operator.
        op: BinaryOp,
        /// Left register.
        left: Register,
        /// Right register.
        right: Register,
        /// Destination register.
        out: Register,
    },
    /// Extracts the storage key of a row into a register.
    RowKey {
        /// Source row register.
        row_reg: Register,
        /// Destination register.
        out: Register,
    },
    /// Jumps unconditionally.
    Jump {
        /// Target instruction index.
        target: u16,
    },
    /// Jumps when the condition register is falsy.
    JumpIfFalse {
        /// Condition register.
        cond: Register,
        /// Target instruction index.
        target: u16,
    },
    /// Keeps the current row only while the condition register is true.
    Filter {
        /// Condition register.
        cond: Register,
        /// Instruction to jump to when the row is rejected.
        reject_pc: u16,
    },
    /// Builds a projected output row from registers.
    Project {
        /// Source registers in output order.
        sources: Vec<Register>,
        /// Output column names.
        names: Vec<String>,
        /// Destination row register.
        out: Register,
    },
    /// Projects every field of a row (named `*`) without a schema lookup.
    ProjectStar {
        /// Source row register.
        row_reg: Register,
        /// Destination row register.
        out: Register,
    },
    /// Groups emitted rows and computes aggregates.
    Aggregate {
        /// Group-by column names.
        group_by: Vec<String>,
        /// Aggregates as `(function, input column, output column)`.
        aggregates: Vec<(AggFunc, String, String)>,
    },
    /// Applies a `HAVING` predicate to already-emitted aggregate rows.
    FilterOutput {
        /// Predicate evaluated against each output row's columns and values.
        expr: ScalarExpr,
    },
    /// Keeps only the named columns on emitted rows. Window plans decode
    /// hidden columns for `OVER (...)` keys and drop them before output.
    ProjectOutput {
        /// Columns to keep, in output order.
        columns: Vec<String>,
    },
    /// Sorts emitted rows by a named column.
    Sort {
        /// Column to sort by.
        column: String,
        /// `true` for descending order.
        descending: bool,
        /// Explicit NULL placement (`true` = first, `false` = last).
        nulls_first: Option<bool>,
    },
    /// Applies offset and limit to emitted rows.
    Limit {
        /// Number of rows to skip.
        offset: u64,
        /// Maximum number of rows to emit.
        count: u64,
    },
    /// Inserts a new encoded row into the active transaction.
    InsertRow {
        /// Table id.
        table_id: u32,
        /// Field name to value register mapping.
        fields: Vec<(String, Register)>,
        /// Field used to derive the storage key.
        key_field: String,
    },
    /// Rewrites an existing row in the active transaction.
    UpdateRow {
        /// Table id.
        table_id: u32,
        /// Register holding the storage key.
        key_reg: Register,
        /// Assignments as `(field, value register)`.
        fields: Vec<(String, Register)>,
    },
    /// Tombstones an existing row.
    DeleteRow {
        /// Table id.
        table_id: u32,
        /// Register holding the storage key.
        key_reg: Register,
    },
    /// Appends a register's row to the output buffer.
    Emit {
        /// Row register.
        reg: Register,
    },
    /// Ends execution.
    Halt,
}

/// Bytecode program with a stable instruction listing.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    /// Instructions in execution order.
    pub code: Vec<Op>,
    /// Column names of the final result set, when known.
    pub columns: Vec<String>,
}

impl Program {
    /// Creates a program.
    #[must_use]
    pub fn new(code: Vec<Op>, columns: Vec<String>) -> Self {
        Self { code, columns }
    }

    /// Number of instructions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.code.len()
    }

    /// Returns `true` when the program has no instructions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.code.is_empty()
    }
}

struct Registers {
    next: u8,
}

impl Registers {
    fn new() -> Self {
        Self { next: 1 }
    }

    fn fresh(&mut self) -> Result<Register> {
        let register = self.next;
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| QueryError::Internal {
                message: "bytecode register file exhausted".to_owned(),
            })?;
        Ok(register)
    }
}

/// Compiles a physical plan into a register program.
pub struct Compiler;

impl Compiler {
    /// Produces a program for `plan`.
    pub fn compile(plan: &PhysicalPlan) -> Result<Program> {
        let mut compiler = CompilerState::new();
        let columns = match &plan.kind {
            PlanKind::Select {
                distinct,
                defaults,
                scan,
                projections,
                filter,
                group_by,
                having,
                order_by,
                limit,
                offset,
                ..
            } => compiler.compile_select(
                scan,
                defaults,
                *distinct,
                projections,
                filter.as_ref(),
                group_by,
                having.as_ref(),
                order_by,
                *limit,
                *offset,
            )?,
            PlanKind::SetOp {
                left,
                right,
                op,
                all,
                order_by,
                limit,
                offset,
            } => {
                compiler.emit(Op::SetOp {
                    left: Box::new(Compiler::compile(left)?),
                    right: Box::new(Compiler::compile(right)?),
                    op: *op,
                    all: *all,
                });
                for term in order_by.iter().rev() {
                    compiler.emit(Op::Sort {
                        column: term.field.clone(),
                        descending: term.descending,
                        nulls_first: term.nulls_first,
                    });
                }
                if limit.is_some() || offset.is_some() {
                    compiler.emit(Op::Limit {
                        offset: offset.unwrap_or(0),
                        count: limit.unwrap_or(u64::MAX),
                    });
                }
                plan_output_columns(left)
            }
            PlanKind::Window {
                input,
                specs,
                order_by,
                limit,
                offset,
                columns,
            } => {
                let mut inner = Compiler::compile(input)?.code;
                if inner.last() == Some(&Op::Halt) {
                    inner.pop();
                }
                compiler.code.extend(inner);
                compiler.emit(Op::WindowEval {
                    specs: specs.clone(),
                });
                compiler.emit(Op::ProjectOutput {
                    columns: columns.clone(),
                });
                // Stable sorts are applied least-significant key first, just
                // as in `compile_select`, so multi-column outer ORDER BY works
                // on top of window results too.
                for term in order_by.iter().rev() {
                    compiler.emit(Op::Sort {
                        column: term.field.clone(),
                        descending: term.descending,
                        nulls_first: term.nulls_first,
                    });
                }
                if limit.is_some() || offset.is_some() {
                    compiler.emit(Op::Limit {
                        offset: offset.unwrap_or(0),
                        count: limit.unwrap_or(u64::MAX),
                    });
                }
                columns.clone()
            }
            PlanKind::VectorAggregate {
                scan,
                columns: scan_columns,
                filter: vector_filter,
                bucket,
                group_by,
                aggregates,
                order_by,
                limit,
                offset,
                ..
            } => {
                compiler.emit(Op::VectorBatchScan {
                    table_id: 0,
                    scan: scan.clone(),
                    columns: scan_columns.clone(),
                    filter: vector_filter.clone(),
                });
                compiler.emit(Op::VectorTimeBucketAgg {
                    bucket: bucket.clone(),
                    group_by: group_by.clone(),
                    aggregates: aggregates.clone(),
                    order_by: order_by.clone(),
                    limit: *limit,
                    offset: *offset,
                });
                let mut names = group_by.clone();
                names.extend(aggregates.iter().map(|(_, _, alias)| alias.clone()));
                names
            }
            PlanKind::VectorWindow {
                scan,
                columns: scan_columns,
                filter: vector_filter,
                specs,
                base_columns,
                spec_columns,
                order_by,
                limit,
                offset,
                columns_out,
                ..
            } => {
                compiler.emit(Op::VectorBatchScan {
                    table_id: 0,
                    scan: scan.clone(),
                    columns: scan_columns.clone(),
                    filter: vector_filter.clone(),
                });
                compiler.emit(Op::VectorWindowEval {
                    specs: specs.clone(),
                    base_columns: base_columns.clone(),
                    spec_columns: spec_columns.clone(),
                    columns_out: columns_out.clone(),
                    order_by: order_by.clone(),
                    limit: *limit,
                    offset: *offset,
                });
                columns_out.clone()
            }
            PlanKind::Update {
                scan,
                assignments,
                filter,
                ..
            } => {
                compiler.compile_write(scan, filter.as_ref(), Some(assignments), false)?;
                Vec::new()
            }
            PlanKind::Delete { scan, filter, .. } => {
                compiler.compile_write(scan, filter.as_ref(), None, true)?;
                Vec::new()
            }
            PlanKind::Insert { rows, table_id, .. } => {
                compiler.compile_insert(table_id.as_u32(), rows)?;
                Vec::new()
            }
            _ => Vec::new(),
        };
        compiler.code.push(Op::Halt);
        Ok(Program::new(compiler.code, columns))
    }
}

struct CompilerState {
    code: Vec<Op>,
    regs: Registers,
}

impl CompilerState {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            regs: Registers::new(),
        }
    }

    fn emit(&mut self, op: Op) -> usize {
        let index = self.code.len();
        self.code.push(op);
        index
    }

    fn patch_end(&mut self, index: usize) -> Result<()> {
        let target = u16::try_from(self.code.len()).map_err(|_| QueryError::Internal {
            message: "bytecode program too long".to_owned(),
        })?;
        match &mut self.code[index] {
            Op::ScanNext { end_pc, .. } | Op::JumpIfFalse { target: end_pc, .. } => {
                *end_pc = target
            }
            Op::Jump { target: slot } => *slot = target,
            _ => {
                return Err(QueryError::Internal {
                    message: "cannot patch instruction".to_owned(),
                })
            }
        }
        Ok(())
    }

    fn expr(&mut self, expr: &ScalarExpr, row_reg: Register) -> Result<Register> {
        match expr {
            ScalarExpr::Const(value) => {
                let out = self.regs.fresh()?;
                self.emit(Op::LoadConst {
                    value: value.clone(),
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Vector(values) => {
                let out = self.regs.fresh()?;
                self.emit(Op::LoadConst {
                    value: Value::Vector(values.clone()),
                    out,
                });
                Ok(out)
            }
            ScalarExpr::RecordId { table, key } => {
                let out = self.regs.fresh()?;
                let table_id = table.parse::<u32>().unwrap_or(0);
                self.emit(Op::LoadConst {
                    value: Value::RecordId(RecordId::new(TableId::new(table_id), key.as_bytes())),
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Field(path) => {
                let out = self.regs.fresh()?;
                self.emit(Op::LoadField {
                    row_reg,
                    path: path.clone(),
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Unary { op, operand } => {
                let operand = self.expr(operand, row_reg)?;
                let out = self.regs.fresh()?;
                self.emit(Op::EvalUnary {
                    op: *op,
                    operand,
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Binary { op, left, right } => {
                let left = self.expr(left, row_reg)?;
                let right = self.expr(right, row_reg)?;
                let out = self.regs.fresh()?;
                self.emit(Op::EvalBinOp {
                    op: *op,
                    left,
                    right,
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Subquery {
                plan,
                kind,
                value,
                outer_alias,
            } => {
                let program = Box::new(Compiler::compile(plan)?);
                let value = value
                    .as_ref()
                    .map(|expr| self.expr(expr, row_reg))
                    .transpose()?;
                let out = self.regs.fresh()?;
                self.emit(Op::EvalSubquery {
                    program,
                    kind: *kind,
                    value,
                    row_reg,
                    outer_alias: outer_alias.clone(),
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Extended(extended) => {
                let (kind, children) = extended.descriptor();
                let mut args = Vec::with_capacity(children.len());
                for child in children {
                    args.push(self.expr(child, row_reg)?);
                }
                let out = self.regs.fresh()?;
                self.emit(Op::EvalExtended { kind, args, out });
                Ok(out)
            }
            ScalarExpr::Cast { expr, type_name } => {
                let value = self.expr(expr, row_reg)?;
                let out = self.regs.fresh()?;
                self.emit(Op::EvalCast {
                    value,
                    type_name: type_name.clone(),
                    out,
                });
                Ok(out)
            }
            ScalarExpr::SystemFunc(name) => {
                let out = self.regs.fresh()?;
                self.emit(Op::EvalSystem {
                    name: name.clone(),
                    out,
                });
                Ok(out)
            }
            ScalarExpr::TimeBucket { width, ts, origin } => {
                let width_ns = width_nanos(width)?;
                let ts_reg = self.expr(ts, row_reg)?;
                let origin_reg = match origin {
                    Some(expr) => Some(self.expr(expr, row_reg)?),
                    None => None,
                };
                let out = self.regs.fresh()?;
                self.emit(Op::EvalTimeBucket {
                    width: width_ns,
                    ts_reg,
                    origin_reg,
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Window { alias, .. } => {
                let out = self.regs.fresh()?;
                self.emit(Op::LoadField {
                    row_reg,
                    path: vec![alias.clone()],
                    out,
                });
                Ok(out)
            }
            ScalarExpr::Call { .. } => Err(QueryError::Unsupported {
                message: "aggregate expressions must be compiled by the aggregation phase"
                    .to_owned(),
            }),
        }
    }

    fn filter(&mut self, filter: Option<&ScalarExpr>, row_reg: Register) -> Result<Option<usize>> {
        let Some(filter) = filter else {
            return Ok(None);
        };
        let cond = self.expr(filter, row_reg)?;
        let jump = self.emit(Op::JumpIfFalse { cond, target: 0 });
        Ok(Some(jump))
    }

    #[allow(clippy::too_many_arguments)] // one parameter per SELECT clause
    fn compile_select(
        &mut self,
        scan: &ScanPlan,
        defaults: &[(String, Value)],
        distinct: bool,
        projections: &[Projection],
        filter: Option<&ScalarExpr>,
        group_by: &[String],
        having: Option<&ScalarExpr>,
        order_by: &[OrderTerm],
        limit: Option<u64>,
        offset: Option<u64>,
    ) -> Result<Vec<String>> {
        let table_id = match scan {
            ScanPlan::PointGet { key } => {
                // Use the table prefix embedded in the encoded key.
                u32::from_be_bytes([key[0], key[1], key[2], key[3]])
            }
            _ => 0,
        };
        self.emit(Op::OpenTable {
            table_id,
            scan: scan.clone(),
            defaults: defaults.to_vec(),
        });
        if let ScanPlan::PointGet { key } = scan {
            // Keep the dedicated instruction in the stream; the row is then
            // consumed by the normal filter/projection loop below.
            let key_reg = self.regs.fresh()?;
            self.emit(Op::LoadConst {
                value: Value::Bytes(key.clone()),
                out: key_reg,
            });
            let lookup_reg = self.regs.fresh()?;
            self.emit(Op::PointLookup {
                key_reg,
                row_reg: lookup_reg,
            });
        }

        let loop_start = u16::try_from(self.code.len()).map_err(|_| QueryError::Internal {
            message: "bytecode program too long".to_owned(),
        })?;
        let row_reg = self.regs.fresh()?;
        let scan_next = self.emit(Op::ScanNext { row_reg, end_pc: 0 });
        let reject = self.filter(filter, row_reg)?;
        let result_reg = self.regs.fresh()?;

        if group_by.is_empty()
            && !projections
                .iter()
                .any(|p| matches!(p.expr, Some(ScalarExpr::Call { .. })))
        {
            if projections
                .iter()
                .any(|projection| projection.expr.is_none())
            {
                if projections.len() != 1 {
                    return Err(QueryError::Unsupported {
                        message: "mixing '*' with explicit projections is not supported".to_owned(),
                    });
                }
                self.emit(Op::ProjectStar {
                    row_reg,
                    out: result_reg,
                });
                self.emit(Op::Emit { reg: result_reg });
            } else {
                let mut sources = Vec::new();
                let mut names = Vec::new();
                for projection in projections {
                    let expr = projection
                        .expr
                        .as_ref()
                        .ok_or_else(|| QueryError::Internal {
                            message: "unexpected star projection".to_owned(),
                        })?;
                    sources.push(self.expr(expr, row_reg)?);
                    names.push(projection.alias.clone().unwrap_or_else(|| expr_label(expr)));
                }
                self.emit(Op::Project {
                    sources,
                    names: names.clone(),
                    out: result_reg,
                });
                self.emit(Op::Emit { reg: result_reg });
            }
        } else {
            let mut sources = Vec::new();
            let mut names = Vec::new();
            for field in group_by {
                let out = self.regs.fresh()?;
                let expression = projections
                    .iter()
                    .find(|projection| projection.alias.as_deref() == Some(field.as_str()))
                    .and_then(|projection| projection.expr.as_ref())
                    .filter(|expr| !matches!(expr, ScalarExpr::Field(_)));
                if let Some(expr) = expression {
                    let value = self.expr(expr, row_reg)?;
                    self.emit(Op::Copy {
                        from: value,
                        to: out,
                    });
                } else {
                    self.emit(Op::LoadField {
                        row_reg,
                        path: vec![field.clone()],
                        out,
                    });
                }
                sources.push(out);
                names.push(field.clone());
            }
            for projection in projections {
                if let Some(ScalarExpr::Call { arg, .. }) = &projection.expr {
                    let column = match &**arg {
                        ScalarExpr::Field(path) => path.join("."),
                        other => expr_label(other),
                    };
                    let out = self.regs.fresh()?;
                    self.emit(Op::LoadField {
                        row_reg,
                        path: vec![column.clone()],
                        out,
                    });
                    sources.push(out);
                    // Keep the input column name in the intermediate row so
                    // the Aggregate instruction can locate the values; the
                    // output alias is applied by the aggregation phase.
                    names.push(column);
                }
            }
            self.emit(Op::Project {
                sources,
                names,
                out: result_reg,
            });
            self.emit(Op::Emit { reg: result_reg });
        }

        let jump = self.emit(Op::Jump { target: 0 });
        self.patch_end(scan_next)?;
        if let Some(reject) = reject {
            self.code[reject] = Op::JumpIfFalse {
                cond: match self.code[reject] {
                    Op::JumpIfFalse { cond, .. } => cond,
                    _ => {
                        return Err(QueryError::Internal {
                            message: "bad filter instruction".into(),
                        })
                    }
                },
                // A rejected row continues with the next scan row, it does not
                // terminate the scan.
                target: loop_start,
            };
        }
        self.code[jump] = Op::Jump { target: loop_start };

        if !group_by.is_empty()
            || projections.iter().any(|p| {
                matches!(p.expr, Some(ScalarExpr::Call { .. }))
                    || matches!(&p.expr, Some(ScalarExpr::Extended(expr))
                        if matches!(expr.as_ref(), ExtendedScalar::Func { name, .. } if name == "ARRAY_AGG"))
            })
        {
            let aggregates = projections
                .iter()
                .filter_map(|projection| match &projection.expr {
                    Some(ScalarExpr::Call { func, arg }) => {
                        let column = match &**arg {
                            ScalarExpr::Field(path) => path.join("."),
                            _ => return None,
                        };
                        let alias = projection.alias.clone().unwrap_or_else(|| {
                            format!("{}({column})", func.as_str())
                        });
                        Some((*func, column, alias))
                    }
                    Some(ScalarExpr::Extended(expr))
                        if matches!(expr.as_ref(), ExtendedScalar::Func { name, .. } if name == "ARRAY_AGG") =>
                    {
                        let ExtendedScalar::Func { args, .. } = expr.as_ref() else {
                            return None;
                        };
                        let column = match args.first() {
                            Some(ScalarExpr::Field(path)) => path.join("."),
                            _ => return None,
                        };
                        let alias = projection.alias.clone().unwrap_or_else(|| "array_agg".to_owned());
                        Some((AggFunc::ArrayAgg, column, alias))
                    }
                    _ => None,
                })
                .collect();
            self.emit(Op::Aggregate {
                group_by: group_by.to_vec(),
                aggregates,
            });
        }
        if let Some(having) = having {
            self.emit(Op::FilterOutput {
                expr: having.clone(),
            });
        }
        if distinct {
            self.emit(Op::Distinct);
        }
        // Stable sorts are applied from the least significant key first.
        for term in order_by.iter().rev() {
            self.emit(Op::Sort {
                column: term.field.clone(),
                descending: term.descending,
                nulls_first: term.nulls_first,
            });
        }
        if limit.is_some() || offset.is_some() {
            self.emit(Op::Limit {
                offset: offset.unwrap_or(0),
                count: limit.unwrap_or(u64::MAX),
            });
        }
        Ok(self.projection_names(projections, group_by))
    }

    fn projection_names(&self, projections: &[Projection], group_by: &[String]) -> Vec<String> {
        if !group_by.is_empty()
            || projections.iter().any(|p| {
                matches!(p.expr, Some(ScalarExpr::Call { .. }))
                    || matches!(&p.expr, Some(ScalarExpr::Extended(expr))
                        if matches!(expr.as_ref(), ExtendedScalar::Func { name, .. } if name == "ARRAY_AGG"))
            })
        {
            let mut names = group_by.to_vec();
            for projection in projections {
                if let Some(ScalarExpr::Call { func, arg }) = &projection.expr {
                    let column = match arg.as_ref() {
                        ScalarExpr::Field(path) => path.join("."),
                        _ => "*".to_owned(),
                    };
                    names.push(projection.alias.clone().unwrap_or_else(|| {
                        format!("{}({column})", func.as_str())
                    }));
                }
            }
            names
        } else {
            projections
                .iter()
                .map(|projection| match &projection.expr {
                    None => "*".to_owned(),
                    Some(expr) => projection.alias.clone().unwrap_or_else(|| expr_label(expr)),
                })
                .collect()
        }
    }

    fn compile_write(
        &mut self,
        scan: &ScanPlan,
        filter: Option<&ScalarExpr>,
        assignments: Option<&[Assignment]>,
        delete: bool,
    ) -> Result<()> {
        let table_id = match scan {
            ScanPlan::PointGet { key } if key.len() >= 4 => {
                u32::from_be_bytes([key[0], key[1], key[2], key[3]])
            }
            _ => 0,
        };
        self.emit(Op::OpenTable {
            table_id,
            scan: scan.clone(),
            defaults: Vec::new(),
        });
        let loop_start = u16::try_from(self.code.len()).map_err(|_| QueryError::Internal {
            message: "bytecode program too long".to_owned(),
        })?;
        let row_reg = self.regs.fresh()?;
        let scan_next = self.emit(Op::ScanNext { row_reg, end_pc: 0 });
        let reject = self.filter(filter, row_reg)?;
        let key_reg = self.regs.fresh()?;
        self.emit(Op::RowKey {
            row_reg,
            out: key_reg,
        });
        if delete {
            self.emit(Op::DeleteRow { table_id, key_reg });
        } else if let Some(assignments) = assignments {
            let mut fields = Vec::new();
            for assignment in assignments {
                let value = self.expr(&assignment.value, row_reg)?;
                fields.push((assignment.field.clone(), value));
            }
            self.emit(Op::UpdateRow {
                table_id,
                key_reg,
                fields,
            });
        }
        let jump = self.emit(Op::Jump { target: 0 });
        self.patch_end(scan_next)?;
        if let Some(reject) = reject {
            let Op::JumpIfFalse { cond, .. } = self.code[reject] else {
                return Err(QueryError::Internal {
                    message: "bad filter instruction".to_owned(),
                });
            };
            self.code[reject] = Op::JumpIfFalse {
                cond,
                target: loop_start,
            };
        }
        self.code[jump] = Op::Jump { target: loop_start };
        Ok(())
    }

    fn compile_insert(&mut self, table_id: u32, rows: &[Vec<(String, Value)>]) -> Result<()> {
        for row in rows {
            let key_field = row
                .iter()
                .find(|(name, _)| name == "id" || name == "_id")
                .map(|(name, _)| name.clone())
                .ok_or_else(|| QueryError::Semantic {
                    message: "INSERT requires an 'id' field".to_owned(),
                })?;
            let mut fields = Vec::new();
            for (name, value) in row {
                let out = self.regs.fresh()?;
                self.emit(Op::LoadConst {
                    value: value.clone(),
                    out,
                });
                fields.push((name.clone(), out));
            }
            self.emit(Op::InsertRow {
                table_id,
                fields,
                key_field,
            });
        }
        Ok(())
    }
}

fn expr_label(expr: &ScalarExpr) -> String {
    match expr {
        ScalarExpr::Field(path) => path
            .last()
            .cloned()
            .unwrap_or_else(|| "?column?".to_owned()),
        ScalarExpr::Const(Value::String(value)) => value.clone(),
        ScalarExpr::Const(value) => format!("{value:?}"),
        ScalarExpr::Binary { op, .. } => op.as_str().to_owned(),
        ScalarExpr::Call { func, .. } => func.as_str().to_owned(),
        ScalarExpr::TimeBucket { .. } => "time_bucket".to_owned(),
        ScalarExpr::SystemFunc(name) => name.clone(),
        ScalarExpr::Cast { type_name, .. } => format!("expr::{type_name}"),
        ScalarExpr::Window { alias, .. } => alias.clone(),
        _ => "expr".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_metadata() {
        let program = Program::new(
            vec![
                Op::LoadConst {
                    value: Value::Int64(1),
                    out: 1,
                },
                Op::Halt,
            ],
            vec!["x".into()],
        );
        assert_eq!(program.len(), 2);
        assert!(!program.is_empty());
        assert_eq!(program.columns, vec!["x"]);
    }
}
