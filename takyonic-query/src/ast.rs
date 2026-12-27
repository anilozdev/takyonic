//! Arena-resident TQL abstract syntax tree.
//!
//! Nodes are allocated inside [`takyonic_core::QueryArena`] and referenced by
//! [`ArenaRef`] handles, so no AST node owns heap memory independently of the
//! query arena. All textual data is owned by the nodes (`String`), which makes
//! every type `'static` and therefore allocatable in the core arena.

use takyonic_core::{ArenaRef, FieldType, QueryArena, SchemaMode, Value};

use crate::error::{QueryError, Result};
use crate::lexer::Span;

/// Handle to an expression node.
pub type ExprId = ArenaRef<Expr>;
/// Handle to a statement node.
pub type StmtId = ArenaRef<Statement>;
/// Handle to an arena-owned vector of nodes.
pub type ListId<T> = ArenaRef<Vec<T>>;

/// Binary operators with their Pratt precedence levels.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    /// Boolean OR (precedence 1).
    Or,
    /// Boolean AND (precedence 2).
    And,
    /// Equality (precedence 3).
    Eq,
    /// Inequality (precedence 3).
    Ne,
    /// Less-than (precedence 3).
    Lt,
    /// Less-or-equal (precedence 3).
    Le,
    /// Greater-than (precedence 3).
    Gt,
    /// Greater-or-equal (precedence 3).
    Ge,
    /// Addition (precedence 4).
    Add,
    /// Subtraction (precedence 4).
    Sub,
    /// Multiplication (precedence 5).
    Mul,
    /// Division (precedence 5).
    Div,
    /// Modulo (precedence 5).
    Mod,
    /// Full-text match (`@@`, precedence 3).
    Matches,
    /// Vector distance (`<->`, precedence 3).
    VectorDistance,
    /// String concatenation (`||`, precedence 4).
    Concat,
}

impl BinaryOp {
    /// Pratt binding power; higher binds tighter.
    #[must_use]
    pub const fn precedence(self) -> u8 {
        match self {
            Self::Or => 1,
            Self::And => 2,
            Self::Eq
            | Self::Ne
            | Self::Lt
            | Self::Le
            | Self::Gt
            | Self::Ge
            | Self::Matches
            | Self::VectorDistance => 3,
            Self::Add | Self::Sub | Self::Concat => 4,
            Self::Mul | Self::Div | Self::Mod => 5,
        }
    }

    /// Canonical textual spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Or => "OR",
            Self::And => "AND",
            Self::Eq => "=",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Matches => "@@",
            Self::VectorDistance => "<->",
            Self::Concat => "||",
        }
    }
}

/// Unary operators.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    /// Boolean negation (`NOT`).
    Not,
    /// Arithmetic negation (`-`).
    Neg,
}

/// How a parenthesized `SELECT` is used inside an expression.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SubqueryKind {
    /// Scalar subquery returning at most one value.
    Scalar,
    /// `EXISTS (SELECT ...)` / `NOT EXISTS (SELECT ...)`.
    Exists {
        /// Negated form.
        negated: bool,
    },
    /// `expr [NOT] IN (SELECT ...)`.
    In {
        /// Negated form.
        negated: bool,
    },
}

/// Wave 1 PostgreSQL scalar expressions that do not fit the core
/// unary/binary/call grammar. Children are arena handles so every node stays
/// zero-copy with respect to the query arena.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtendedExpr {
    /// A parenthesized subquery used as a scalar, `EXISTS`, or `IN` operand.
    Subquery {
        /// Inner `SELECT` statement.
        query: StmtId,
        /// Usage kind.
        kind: SubqueryKind,
        /// Left operand for `IN (SELECT ...)`.
        value: Option<ExprId>,
    },
    /// `CASE [operand] WHEN cond THEN value ... [ELSE value] END`.
    Case {
        /// Optional comparison operand (simple `CASE` form).
        operand: Option<ExprId>,
        /// `WHEN condition THEN value` pairs.
        arms: ListId<(ExprId, ExprId)>,
        /// Optional `ELSE` expression.
        otherwise: Option<ExprId>,
    },
    /// `COALESCE(a, b, ...)` — first non-NULL argument.
    Coalesce(Vec<ExprId>),
    /// `NULLIF(a, b)` — NULL when the arguments compare equal.
    NullIf {
        /// First argument.
        left: ExprId,
        /// Second argument.
        right: ExprId,
    },
    /// `[NOT] BETWEEN low AND high` with SQL three-valued NULL logic.
    Between {
        /// Value being tested.
        value: ExprId,
        /// Lower bound.
        low: ExprId,
        /// Upper bound.
        high: ExprId,
        /// Whether the predicate is negated.
        negated: bool,
    },
    /// `[NOT] IN (a, b, ...)` with SQL three-valued NULL logic.
    InList {
        /// Value being tested.
        value: ExprId,
        /// Candidate values.
        items: ListId<ExprId>,
        /// Whether the predicate is negated.
        negated: bool,
    },
    /// `[NOT] LIKE|ILIKE pattern [ESCAPE char]`.
    Like {
        /// Value being tested.
        value: ExprId,
        /// Pattern containing `%` and `_` wildcards.
        pattern: ExprId,
        /// Optional one-character escape expression.
        escape: Option<ExprId>,
        /// Whether the predicate is negated.
        negated: bool,
        /// Case-insensitive (`ILIKE`) matching.
        insensitive: bool,
    },
    /// `IS [NOT] NULL`.
    IsNull {
        /// Value being tested.
        value: ExprId,
        /// Whether the predicate is negated.
        negated: bool,
    },
    /// A scalar function call such as `ABS(x)` or `SUBSTRING(s, 1, 2)`.
    Func {
        /// Canonical uppercase function name.
        name: String,
        /// Argument expressions.
        args: Vec<ExprId>,
    },
}

/// Aggregate functions supported by `SELECT`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum AggFunc {
    /// `COUNT`
    Count,
    /// `SUM`
    Sum,
    /// `AVG`
    Avg,
    /// `MIN`
    Min,
    /// `MAX`
    Max,
    /// `BM25` relevance score
    Bm25,
    /// `COUNT(DISTINCT expr)`
    CountDistinct,
    /// `SUM(DISTINCT expr)`
    SumDistinct,
    /// `AVG(DISTINCT expr)`
    AvgDistinct,
    /// `ARRAY_AGG(expr)` — reflected as a space-separated value string.
    ArrayAgg,
}

impl AggFunc {
    /// Canonical uppercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Count => "COUNT",
            Self::Sum => "SUM",
            Self::Avg => "AVG",
            Self::Min => "MIN",
            Self::Max => "MAX",
            Self::Bm25 => "BM25",
            Self::CountDistinct => "COUNT(DISTINCT)",
            Self::SumDistinct => "SUM(DISTINCT)",
            Self::AvgDistinct => "AVG(DISTINCT)",
            Self::ArrayAgg => "ARRAY_AGG",
        }
    }
}

/// Analytic window function kinds.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum WindowFunc {
    /// `ROW_NUMBER()`.
    RowNumber,
    /// `RANK()` with gaps between peer groups.
    Rank,
    /// `DENSE_RANK()` without gaps.
    DenseRank,
    /// Windowed `SUM`.
    Sum,
    /// Windowed `AVG`.
    Avg,
    /// Windowed `COUNT`.
    Count,
    /// Windowed `MIN`.
    Min,
    /// Windowed `MAX`.
    Max,
}

impl WindowFunc {
    /// Canonical uppercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RowNumber => "ROW_NUMBER",
            Self::Rank => "RANK",
            Self::DenseRank => "DENSE_RANK",
            Self::Sum => "SUM",
            Self::Avg => "AVG",
            Self::Count => "COUNT",
            Self::Min => "MIN",
            Self::Max => "MAX",
        }
    }
}

/// One endpoint of an explicit `ROWS BETWEEN` frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `<n> PRECEDING`.
    Preceding(i64),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `<n> FOLLOWING`.
    Following(i64),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

/// Explicit `ROWS BETWEEN start AND end` window frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct WindowFrame {
    /// Lower frame bound.
    pub start: FrameBound,
    /// Upper frame bound.
    pub end: FrameBound,
}

/// One `ORDER BY` term inside an `OVER` clause.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct WindowOrder {
    /// Ordering expression handle.
    pub expr: ExprId,
    /// Descending order when true.
    pub descending: bool,
    /// Explicit NULL placement inside the window order.
    pub nulls_first: Option<bool>,
}

/// Parses a human-readable interval into exact nanoseconds.
pub fn parse_interval(text: &str) -> Result<i64> {
    let trimmed = text.trim();
    let (count, unit) = match trimmed.find(|character: char| !character.is_ascii_digit()) {
        Some(index) => (
            trimmed[..index]
                .parse::<i64>()
                .map_err(|_| QueryError::Semantic {
                    message: format!("invalid interval '{trimmed}'"),
                })?,
            trimmed[index..].trim().to_ascii_lowercase(),
        ),
        None => (
            trimmed.parse::<i64>().map_err(|_| QueryError::Semantic {
                message: format!("invalid interval '{trimmed}'"),
            })?,
            "microseconds".to_owned(),
        ),
    };
    let per_unit = match unit.as_str() {
        "microsecond" | "microseconds" | "us" | "µs" => 1_000_i64,
        "millisecond" | "milliseconds" | "ms" => 1_000_000_i64,
        "second" | "seconds" | "s" => 1_000_000_000_i64,
        "minute" | "minutes" | "m" => 60_000_000_000_i64,
        "hour" | "hours" | "h" => 3_600_000_000_000_i64,
        "day" | "days" | "d" => 86_400_000_000_000_i64,
        "week" | "weeks" | "w" => 604_800_000_000_000_i64,
        other => {
            return Err(QueryError::Semantic {
                message: format!("unknown interval unit '{other}'"),
            })
        }
    };
    count
        .checked_mul(per_unit)
        .ok_or_else(|| QueryError::Semantic {
            message: "interval overflow".to_owned(),
        })
}

/// An expression tree node.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// SQL null.
    Null,
    /// Boolean literal.
    Bool(bool),
    /// Signed integer literal.
    Int(i64),
    /// Timestamp literal in nanoseconds (produced by parameter binding).
    Timestamp(i64),
    /// Floating-point literal.
    Float(f64),
    /// String literal.
    Str(String),
    /// Direct record literal such as `users:alice`.
    RecordId {
        /// Table name or numeric table id.
        table: String,
        /// Record key.
        key: String,
    },
    /// Vector literal such as `[1.0, 2.0, 3.0]`.
    Vector(Vec<f32>),
    /// Positional query parameter `$n` (1-based).
    Param(usize),
    /// Field path such as `author.name`.
    Field {
        /// Dot-separated path segments.
        path: Vec<String>,
    },
    /// Unary application.
    Unary {
        /// Operator.
        op: UnaryOp,
        /// Operand node.
        operand: ExprId,
    },
    /// Binary application.
    Binary {
        /// Operator.
        op: BinaryOp,
        /// Left operand node.
        left: ExprId,
        /// Right operand node.
        right: ExprId,
    },
    /// Aggregate call such as `COUNT(age)`.
    Call {
        /// Aggregate function.
        func: AggFunc,
        /// Argument node.
        arg: ExprId,
    },
    /// `TIME_BUCKET(width, timestamp [, origin])` floor alignment.
    TimeBucket {
        /// Width expression (constant integer nanoseconds after binding).
        width: ExprId,
        /// Timestamp expression.
        ts: ExprId,
        /// Optional alignment origin.
        origin: Option<ExprId>,
    },
    /// PostgreSQL-style postfix cast (`expr::int8`).
    Cast {
        /// Expression being cast.
        expr: ExprId,
        /// Target type name (`text`, `int4`, `int8`, `float8`, `bool`,
        /// `numeric`, `timestamp`, `regtype`, `regclass`, ...).
        type_name: String,
    },
    /// Zero-argument handshake/session function (`version()`, `current_user`,
    /// `current_schema()`, `current_database()`).
    SystemFunc(String),
    /// A Wave 1 PostgreSQL scalar expression (`CASE`, `COALESCE`, `LIKE`, ...).
    Extended(ExtendedExpr),
    /// Analytic window function call.
    Window {
        /// Window function.
        func: WindowFunc,
        /// Aggregate argument (absent for ranking functions).
        arg: Option<ExprId>,
        /// `PARTITION BY` expressions.
        partition_by: ListId<ExprId>,
        /// `ORDER BY` expressions.
        order_by: ListId<WindowOrder>,
        /// Optional explicit `ROWS BETWEEN` frame.
        frame: Option<WindowFrame>,
    },
}

/// PostgreSQL transaction isolation level. Takyonic implements all four
/// spellings with the same snapshot-isolation engine; the level is recorded in
/// session state and reported by `SHOW transaction_isolation`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum IsolationLevel {
    /// `READ UNCOMMITTED`.
    ReadUncommitted,
    /// `READ COMMITTED`.
    ReadCommitted,
    /// `REPEATABLE READ` (default mapping for snapshot isolation).
    RepeatableRead,
    /// `SERIALIZABLE`.
    Serializable,
}

impl IsolationLevel {
    /// Canonical lowercase PostgreSQL spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadUncommitted => "read uncommitted",
            Self::ReadCommitted => "read committed",
            Self::RepeatableRead => "repeatable read",
            Self::Serializable => "serializable",
        }
    }
}

/// A parsed TQL statement.
#[derive(Clone, Debug, PartialEq)]
pub struct Statement {
    /// Source span of the whole statement.
    pub span: Span,
    /// Statement body.
    pub kind: StatementKind,
}

impl Statement {
    /// Returns `true` when the statement must run in a read-only transaction.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(
            self.kind,
            StatementKind::Select { .. }
                | StatementKind::SetOp { .. }
                | StatementKind::Show { .. }
                | StatementKind::Explain { .. }
                | StatementKind::Copy {
                    spec: CopySpec {
                        direction: CopyDirection::ToStdout,
                        ..
                    },
                }
        )
    }
}

/// Kind of index created by `CREATE INDEX`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum IndexKind {
    /// Ordered secondary / composite index.
    Secondary,
    /// Full-text inverted index with BM25 scoring.
    FullText,
    /// HNSW vector similarity index.
    Vector,
}

/// A table reference with an optional alias used by `JOIN` / `WITH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRef {
    /// Table name (possibly schema-qualified or a CTE name).
    pub table: String,
    /// Optional table alias.
    pub alias: Option<String>,
    /// Derived table `(SELECT ...)` in place of a table name.
    pub subquery: Option<StmtId>,
}

/// Join operator.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// `INNER JOIN` / `JOIN` — only matching pairs.
    Inner,
    /// `LEFT [OUTER] JOIN` — all left rows, NULL-padded right side.
    Left,
    /// `RIGHT [OUTER] JOIN` — all right rows, NULL-padded left side.
    Right,
    /// `FULL [OUTER] JOIN` — unmatched rows from both sides, NULL-padded.
    Full,
}

/// One `JOIN` clause attached to a `SELECT` source.
#[derive(Clone, Debug, PartialEq)]
pub struct JoinClause {
    /// Join operator.
    pub kind: JoinKind,
    /// Right-hand table reference.
    pub right: TableRef,
    /// `ON` predicate.
    pub on: ExprId,
}

/// One `WITH` common table expression.
#[derive(Clone, Debug, PartialEq)]
pub struct Cte {
    /// CTE name.
    pub name: String,
    /// Optional explicit column aliases.
    pub columns: Vec<String>,
    /// Inner `SELECT` statement.
    pub query: StmtId,
}

/// Conflict action for `INSERT ... ON CONFLICT`.
#[derive(Clone, Debug, PartialEq)]
pub enum ConflictAction {
    /// `DO NOTHING`.
    Nothing,
    /// `DO UPDATE SET ... [WHERE ...]` with `EXCLUDED.*` support.
    Update {
        /// Assignments applied to the conflicting row.
        assignments: ListId<Assignment>,
        /// Optional predicate over existing and excluded rows.
        filter: Option<ExprId>,
    },
}

/// `ON CONFLICT (columns) DO ...` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct OnConflictClause {
    /// Target columns (primary key or a UNIQUE index).
    pub target: Vec<String>,
    /// Conflict action.
    pub action: ConflictAction,
}

/// Scope of a `SET` statement.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SetScope {
    /// `SET SESSION` (the default) persists for the connection.
    Session,
    /// `SET LOCAL` applies for the current transaction.
    Local,
}

/// SQL set operator combining two `SELECT` statements.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SetOpKind {
    /// `UNION` / `UNION ALL`.
    Union,
    /// `INTERSECT` / `INTERSECT ALL`.
    Intersect,
    /// `EXCEPT` / `EXCEPT ALL`.
    Except,
}

/// A schema evolution action applied by `ALTER TABLE`.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterAction {
    /// `ADD COLUMN [IF NOT EXISTS] name type [NOT NULL] [DEFAULT literal]`.
    AddColumn {
        /// New field definition.
        field: FieldDef,
        /// Skip when the column already exists.
        if_not_exists: bool,
        /// Optional default literal expression.
        default: Option<ExprId>,
    },
    /// `DROP COLUMN [IF EXISTS] name`.
    DropColumn {
        /// Column name.
        name: String,
        /// Skip when the column does not exist.
        if_exists: bool,
    },
    /// `RENAME COLUMN old TO new`.
    RenameColumn {
        /// Existing column name.
        old: String,
        /// Replacement name.
        new: String,
    },
    /// `RENAME TO new_table`.
    RenameTable {
        /// Replacement table name.
        new: String,
    },
}

/// Direction of a PostgreSQL `COPY` statement.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CopyDirection {
    /// `COPY table FROM STDIN`: stream rows into the table.
    FromStdin,
    /// `COPY (query) TO STDOUT`: stream rows out to the client.
    ToStdout,
}

/// Row format used by `COPY`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CopyFormat {
    /// PostgreSQL TEXT format (backslash escapes, tab delimiter).
    Text,
    /// RFC 4180 CSV format (quoted fields, comma delimiter).
    Csv,
}

/// Fully resolved `COPY` options (PostgreSQL defaults are filled by the parser).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyOptions {
    /// Row format.
    pub format: CopyFormat,
    /// Field delimiter (one byte in wire protocols).
    pub delimiter: String,
    /// String representing SQL NULL.
    pub null: String,
    /// Whether a header row is present / emitted.
    pub header: bool,
    /// Quote character (CSV).
    pub quote: String,
    /// Escape character (CSV).
    pub escape: String,
}

/// Owned description of a `COPY` statement for the wire layer.
#[derive(Clone, Debug, PartialEq)]
pub struct CopySpec {
    /// Import or export.
    pub direction: CopyDirection,
    /// Target/source table name (`""` for query sources).
    pub table: String,
    /// Explicit column list, in COPY order.
    pub columns: Vec<String>,
    /// Inner query text for `COPY (SELECT ...) TO STDOUT`.
    pub query: Option<String>,
    /// Formatting options.
    pub options: CopyOptions,
}

/// All TQL statement bodies.
#[derive(Clone, Debug, PartialEq)]
pub enum StatementKind {
    /// `CREATE TABLE name [mode] (fields...)`
    CreateTable {
        /// Table name.
        name: String,
        /// Schema enforcement mode.
        mode: SchemaMode,
        /// Declared fields.
        fields: ListId<FieldDef>,
        /// Table-level `PRIMARY KEY (...)` column list, when supplied.
        primary_key: Option<ListId<String>>,
        /// Table-level `UNIQUE (...)` column lists.
        uniques: ListId<ListId<String>>,
        /// `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// `COPY table [(columns)] FROM STDIN` or `COPY (query) TO STDOUT`.
    Copy {
        /// Fully parsed, owned COPY description.
        spec: CopySpec,
    },
    /// `SAVEPOINT name` (restores the session write set on `ROLLBACK TO`).
    Savepoint {
        /// Savepoint name.
        name: String,
    },
    /// `RELEASE [SAVEPOINT] name`.
    ReleaseSavepoint {
        /// Savepoint name.
        name: String,
    },
    /// `ROLLBACK TO [SAVEPOINT] name`.
    RollbackToSavepoint {
        /// Savepoint name.
        name: String,
    },
    /// `DEALLOCATE [PREPARE] ALL|name` (no-op for unnamed-only sessions).
    Deallocate,
    /// `DROP TABLE [IF EXISTS] name`
    DropTable {
        /// Table name.
        name: String,
        /// `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// `TRUNCATE [TABLE] name`
    Truncate {
        /// Table name.
        name: String,
    },
    /// `ANALYZE TABLE name`
    Analyze {
        /// Table name.
        name: String,
    },
    /// `INSERT INTO table (cols) VALUES (...), (...)`
    Insert {
        /// Target table.
        table: String,
        /// Column names in value order.
        columns: ListId<String>,
        /// One handle per value list.
        rows: ListId<ListId<ExprId>>,
        /// Optional `RETURNING` projection list.
        returning: Option<ListId<Projection>>,
        /// Optional `ON CONFLICT` clause.
        on_conflict: Option<OnConflictClause>,
    },
    /// `SELECT ... FROM ... [WHERE ...] ...`
    Select {
        /// Whether `SELECT DISTINCT` was specified.
        distinct: bool,
        /// Projection list.
        projections: ListId<Projection>,
        /// Scan source.
        source: Source,
        /// Optional filter expression.
        filter: Option<ExprId>,
        /// Grouping field names.
        group_by: ListId<String>,
        /// Optional `HAVING` predicate evaluated after aggregation.
        having: Option<ExprId>,
        /// Ordering terms.
        order_by: ListId<OrderTerm>,
        /// Optional row limit expression.
        limit: Option<ExprId>,
        /// Optional row offset expression.
        offset: Option<ExprId>,
        /// Optional source alias.
        alias: Option<String>,
        /// Chained `JOIN` clauses.
        joins: Vec<JoinClause>,
    },
    /// `UPDATE source SET field = expr [WHERE expr]`
    Update {
        /// Scan source.
        source: Source,
        /// Field assignments.
        assignments: ListId<Assignment>,
        /// Optional filter expression.
        filter: Option<ExprId>,
        /// Optional `RETURNING` projection list.
        returning: Option<ListId<Projection>>,
    },
    /// `DELETE FROM source [WHERE expr]`
    Delete {
        /// Scan source.
        source: Source,
        /// Optional filter expression.
        filter: Option<ExprId>,
        /// Optional `RETURNING` projection list.
        returning: Option<ListId<Projection>>,
    },
    /// `SET [SESSION|LOCAL] name (TO|=) value` (PostgreSQL session settings).
    Set {
        /// Scope of the override.
        scope: SetScope,
        /// Parameter name.
        name: String,
        /// Parameter value.
        value: String,
    },
    /// `SHOW name` (PostgreSQL session setting introspection).
    Show {
        /// Parameter name.
        name: String,
    },
    /// `SET [SESSION CHARACTERISTICS AS] TRANSACTION ...` transaction defaults.
    SetTransaction {
        /// Requested isolation level, if specified.
        isolation: Option<IsolationLevel>,
        /// Requested access mode, if specified.
        read_only: Option<bool>,
        /// Whether `SESSION CHARACTERISTICS` (rather than current TX) was used.
        session_default: bool,
    },
    /// `BEGIN [TRANSACTION|WORK] [modes]` — starts an explicit transaction.
    Begin {
        /// Requested isolation level, if specified.
        isolation: Option<IsolationLevel>,
        /// Requested access mode, if specified.
        read_only: Option<bool>,
    },
    /// `COMMIT [TRANSACTION|WORK]` — commits the session transaction.
    Commit,
    /// `ROLLBACK [TRANSACTION|WORK]` — aborts the session transaction.
    Rollback,
    /// Compound `SELECT` combined with a set operation.
    SetOp {
        /// Left operand.
        left: StmtId,
        /// Right operand.
        right: StmtId,
        /// Set operator.
        op: SetOpKind,
        /// Whether the `ALL` modifier was used.
        all: bool,
        /// Optional trailing ordering of the combined result.
        order_by: ListId<OrderTerm>,
        /// Optional trailing limit.
        limit: Option<ExprId>,
        /// Optional trailing offset.
        offset: Option<ExprId>,
    },
    /// `ALTER TABLE ...` schema evolution.
    AlterTable {
        /// Target table name.
        name: String,
        /// Schema change to apply.
        action: AlterAction,
    },
    /// `WITH cte AS (...) [, ...] <statement>`
    With {
        /// CTEs in declaration order.
        ctes: ListId<Cte>,
        /// Main statement.
        inner: StmtId,
    },
    /// `EXPLAIN statement`
    Explain {
        /// Wrapped statement.
        inner: StmtId,
    },
    /// `CREATE [UNIQUE|FULLTEXT|VECTOR] INDEX ... ON table (...)`
    CreateIndex {
        /// Index name.
        name: String,
        /// Target table.
        table: String,
        /// Index kind.
        kind: IndexKind,
        /// Indexed columns.
        columns: Vec<String>,
        /// UNIQUE constraint flag.
        unique: bool,
        /// Vector metric name (`L2`, `COSINE`, `INNER`).
        metric: Option<String>,
        /// Vector dimensions.
        dims: Option<u32>,
        /// `IF NOT EXISTS` was supplied.
        if_not_exists: bool,
    },
    /// `DROP INDEX [IF EXISTS] name`
    DropIndex {
        /// Index name.
        name: String,
        /// `IF EXISTS` was supplied.
        if_exists: bool,
    },
    /// `RELATE users:alice -> follows -> users:bob [SET ...]`
    Relate {
        /// Source table name.
        source_table: String,
        /// Source record key.
        source_key: String,
        /// Edge label.
        edge: String,
        /// Target table name.
        target_table: String,
        /// Target record key.
        target_key: String,
        /// Optional edge properties.
        props: ListId<Assignment>,
    },
    /// `BACKUP [DATABASE] TO <path>` snapshot export.
    Backup {
        /// Destination path expression (string literal or `$n`).
        path: ExprId,
    },
    /// `RESTORE [DATABASE] FROM <path>` snapshot import.
    Restore {
        /// Source path expression (string literal or `$n`).
        path: ExprId,
    },
    /// `UNRELATE users:alice -> follows -> users:bob`
    Unrelate {
        /// Source table name.
        source_table: String,
        /// Source record key.
        source_key: String,
        /// Edge label.
        edge: String,
        /// Target table name.
        target_table: String,
        /// Target record key.
        target_key: String,
    },
}

impl StatementKind {
    /// Whether this statement mutates data or schema (used by `READ ONLY`
    /// transaction enforcement in the wire session).
    #[must_use]
    pub const fn is_mutating(&self) -> bool {
        matches!(
            self,
            Self::CreateTable { .. }
                | Self::DropTable { .. }
                | Self::Truncate { .. }
                | Self::Insert { .. }
                | Self::Update { .. }
                | Self::Delete { .. }
                | Self::CreateIndex { .. }
                | Self::DropIndex { .. }
                | Self::AlterTable { .. }
                | Self::Relate { .. }
                | Self::Unrelate { .. }
                | Self::Backup { .. }
                | Self::Restore { .. }
                | Self::Copy {
                    spec: CopySpec {
                        direction: CopyDirection::FromStdin,
                        ..
                    },
                }
        )
    }
}

/// Field declaration in `CREATE TABLE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDef {
    /// Field name.
    pub name: String,
    /// Declared type.
    pub field_type: FieldType,
    /// Whether null values are permitted.
    pub nullable: bool,
}

/// Projection item in `SELECT`.
#[derive(Clone, Debug, PartialEq)]
pub struct Projection {
    /// Expression (`None` denotes `*`).
    pub expr: Option<ExprId>,
    /// Optional output alias.
    pub alias: Option<String>,
}

/// Assignment in `UPDATE ... SET`.
#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    /// Target field name.
    pub field: String,
    /// Value expression.
    pub value: ExprId,
}

/// `ORDER BY` term.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderTerm {
    /// Field name, or a 1-based ordinal rendered as a decimal string.
    pub field: String,
    /// `true` for `DESC`.
    pub descending: bool,
    /// Explicit `NULLS FIRST` (`true`) / `NULLS LAST` (`false`).
    pub nulls_first: Option<bool>,
}

/// A direct `RecordId` literal (`users:alice`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordIdLit {
    /// Table name or numeric id.
    pub table: String,
    /// Record key.
    pub key: String,
}

/// Source of rows in `SELECT`/`UPDATE`/`DELETE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    /// Table name.
    pub table: String,
    /// Optional direct record lookup suffix (`:id`).
    pub record_id: Option<RecordIdLit>,
    /// Graph traversal steps from `->edge->table` syntax.
    pub path: Vec<String>,
    /// One reverse flag per traversal step (`<-edge<-table`).
    pub reverse_flags: Vec<bool>,
    /// Derived table `(SELECT ...)` used as the row source.
    pub subquery: Option<StmtId>,
}

/// Typed view over a parsed statement stored in the arena.
pub struct Ast<'arena> {
    /// Arena owning every node of this statement.
    pub arena: &'arena QueryArena,
    /// Resolved root statement.
    pub statement: &'arena Statement,
    /// Root handle.
    pub root: StmtId,
}

impl<'arena> Ast<'arena> {
    /// Wraps an arena and resolves a parsed statement handle.
    pub fn new(arena: &'arena QueryArena, root: StmtId) -> Result<Self> {
        let statement = arena.get(root).ok_or_else(|| QueryError::Internal {
            message: "parsed statement is missing from the arena".to_owned(),
        })?;
        Ok(Self {
            arena,
            statement,
            root,
        })
    }

    /// Returns an expression node by handle.
    pub fn expr(&self, id: ExprId) -> Result<&'arena Expr> {
        self.arena.get(id).ok_or_else(|| QueryError::Internal {
            message: "expression node is missing from the arena".to_owned(),
        })
    }

    /// Returns an arena-owned list by handle.
    pub fn list<T: 'static>(&self, id: ListId<T>) -> Result<&'arena [T]> {
        self.arena
            .get(id)
            .map(std::vec::Vec::as_slice)
            .ok_or_else(|| QueryError::Internal {
                message: "list node is missing from the arena".to_owned(),
            })
    }
}

/// Replaces every `Expr::Param(n)` in the parsed statement tree with the
/// corresponding bound value. Validation is structured: `$0` and out-of-range
/// indices produce [`QueryError::Parameter`].
pub fn bind_parameters(arena: &mut QueryArena, root: StmtId, params: &[Value]) -> Result<()> {
    bind_statement(arena, root, params)
}

fn bind_statement(arena: &mut QueryArena, id: StmtId, params: &[Value]) -> Result<()> {
    let kind = arena
        .get(id)
        .map(|statement| statement.kind.clone())
        .ok_or_else(|| QueryError::Internal {
            message: "stale statement handle".into(),
        })?;
    match kind {
        StatementKind::Explain { inner } => bind_statement(arena, inner, params)?,
        StatementKind::SetOp {
            left,
            right,
            limit,
            offset,
            ..
        } => {
            bind_statement(arena, left, params)?;
            bind_statement(arena, right, params)?;
            if let Some(expression) = limit {
                bind_expr(arena, expression, params)?;
            }
            if let Some(expression) = offset {
                bind_expr(arena, expression, params)?;
            }
        }
        StatementKind::AlterTable {
            action:
                AlterAction::AddColumn {
                    default: Some(expr),
                    ..
                },
            ..
        } => bind_expr(arena, expr, params)?,
        StatementKind::With { ctes, inner } => {
            let items = arena
                .get(ctes)
                .cloned()
                .ok_or_else(|| QueryError::Internal {
                    message: "stale CTE list".into(),
                })?;
            for cte in items {
                bind_statement(arena, cte.query, params)?;
            }
            bind_statement(arena, inner, params)?;
        }
        StatementKind::Insert {
            rows,
            returning,
            on_conflict,
            ..
        } => {
            let lists = arena
                .get(rows)
                .cloned()
                .ok_or_else(|| QueryError::Internal {
                    message: "stale row list".into(),
                })?;
            for list in lists {
                let expressions = arena
                    .get(list)
                    .cloned()
                    .ok_or_else(|| QueryError::Internal {
                        message: "stale value list".into(),
                    })?;
                for expression in expressions {
                    bind_expr(arena, expression, params)?;
                }
            }
            if let Some(list) = returning {
                bind_projections(arena, list, params)?;
            }
            if let Some(conflict) = on_conflict {
                if let ConflictAction::Update {
                    assignments,
                    filter,
                } = conflict.action
                {
                    bind_assignments(arena, assignments, params)?;
                    if let Some(expr) = filter {
                        bind_expr(arena, expr, params)?;
                    }
                }
            }
        }
        StatementKind::Select {
            projections,
            source,
            filter,
            having,
            limit,
            offset,
            joins,
            ..
        } => {
            if let Some(query) = source.subquery {
                bind_statement(arena, query, params)?;
            }
            let items = arena
                .get(projections)
                .cloned()
                .ok_or_else(|| QueryError::Internal {
                    message: "stale projection list".into(),
                })?;
            for projection in items {
                if let Some(expression) = projection.expr {
                    bind_expr(arena, expression, params)?;
                }
            }
            if let Some(expression) = filter {
                bind_expr(arena, expression, params)?;
            }
            if let Some(expression) = having {
                bind_expr(arena, expression, params)?;
            }
            if let Some(expression) = limit {
                bind_expr(arena, expression, params)?;
            }
            if let Some(expression) = offset {
                bind_expr(arena, expression, params)?;
            }
            for join in joins {
                bind_expr(arena, join.on, params)?;
                if let Some(query) = join.right.subquery {
                    bind_statement(arena, query, params)?;
                }
            }
        }
        StatementKind::Update {
            assignments,
            filter,
            returning,
            ..
        } => {
            bind_assignments(arena, assignments, params)?;
            if let Some(expression) = filter {
                bind_expr(arena, expression, params)?;
            }
            if let Some(list) = returning {
                bind_projections(arena, list, params)?;
            }
        }
        StatementKind::Delete {
            filter, returning, ..
        } => {
            if let Some(expression) = filter {
                bind_expr(arena, expression, params)?;
            }
            if let Some(list) = returning {
                bind_projections(arena, list, params)?;
            }
        }
        StatementKind::Relate { props, .. } => bind_assignments(arena, props, params)?,
        StatementKind::Backup { path } | StatementKind::Restore { path } => {
            bind_expr(arena, path, params)?
        }
        _ => {}
    }
    Ok(())
}

fn bind_projections(
    arena: &mut QueryArena,
    id: ListId<Projection>,
    params: &[Value],
) -> Result<()> {
    let items = arena.get(id).cloned().ok_or_else(|| QueryError::Internal {
        message: "stale projection list".into(),
    })?;
    for projection in items {
        if let Some(expression) = projection.expr {
            bind_expr(arena, expression, params)?;
        }
    }
    Ok(())
}

fn bind_assignments(
    arena: &mut QueryArena,
    id: ListId<Assignment>,
    params: &[Value],
) -> Result<()> {
    let items = arena.get(id).cloned().ok_or_else(|| QueryError::Internal {
        message: "stale assignment list".into(),
    })?;
    for assignment in items {
        bind_expr(arena, assignment.value, params)?;
    }
    Ok(())
}

fn bind_expr(arena: &mut QueryArena, id: ExprId, params: &[Value]) -> Result<()> {
    let expression = arena.get(id).cloned().ok_or_else(|| QueryError::Internal {
        message: "stale expression handle".into(),
    })?;
    match expression {
        Expr::Param(index) => {
            let value = index
                .checked_sub(1)
                .and_then(|position| params.get(position))
                .ok_or(QueryError::Parameter {
                    index,
                    supplied: params.len(),
                })?;
            let slot = arena.get_mut(id).ok_or_else(|| QueryError::Internal {
                message: "stale parameter expression".into(),
            })?;
            *slot = value_to_expr(value);
        }
        Expr::Unary { operand, .. }
        | Expr::Call { arg: operand, .. }
        | Expr::Cast { expr: operand, .. } => {
            bind_expr(arena, operand, params)?;
        }
        Expr::Binary { left, right, .. } => {
            bind_expr(arena, left, params)?;
            bind_expr(arena, right, params)?;
        }
        Expr::Extended(extended) => match extended {
            ExtendedExpr::Subquery { query, value, .. } => {
                bind_statement(arena, query, params)?;
                if let Some(value) = value {
                    bind_expr(arena, value, params)?;
                }
            }
            ExtendedExpr::Case {
                operand,
                arms,
                otherwise,
            } => {
                if let Some(operand) = operand {
                    bind_expr(arena, operand, params)?;
                }
                let pairs = arena
                    .get(arms)
                    .cloned()
                    .ok_or_else(|| QueryError::Internal {
                        message: "stale CASE arm list".into(),
                    })?;
                for (condition, value) in pairs {
                    bind_expr(arena, condition, params)?;
                    bind_expr(arena, value, params)?;
                }
                if let Some(otherwise) = otherwise {
                    bind_expr(arena, otherwise, params)?;
                }
            }
            ExtendedExpr::Coalesce(items) | ExtendedExpr::Func { args: items, .. } => {
                for item in items {
                    bind_expr(arena, item, params)?;
                }
            }
            ExtendedExpr::NullIf { left, right } => {
                bind_expr(arena, left, params)?;
                bind_expr(arena, right, params)?;
            }
            ExtendedExpr::Between {
                value, low, high, ..
            } => {
                bind_expr(arena, value, params)?;
                bind_expr(arena, low, params)?;
                bind_expr(arena, high, params)?;
            }
            ExtendedExpr::InList { value, items, .. } => {
                bind_expr(arena, value, params)?;
                let list = arena
                    .get(items)
                    .cloned()
                    .ok_or_else(|| QueryError::Internal {
                        message: "stale IN list".into(),
                    })?;
                for item in list {
                    bind_expr(arena, item, params)?;
                }
            }
            ExtendedExpr::Like {
                value,
                pattern,
                escape,
                ..
            } => {
                bind_expr(arena, value, params)?;
                bind_expr(arena, pattern, params)?;
                if let Some(escape) = escape {
                    bind_expr(arena, escape, params)?;
                }
            }
            ExtendedExpr::IsNull { value, .. } => bind_expr(arena, value, params)?,
        },
        Expr::TimeBucket { width, ts, origin } => {
            bind_expr(arena, width, params)?;
            bind_expr(arena, ts, params)?;
            if let Some(origin) = origin {
                bind_expr(arena, origin, params)?;
            }
        }
        Expr::Window {
            arg,
            partition_by,
            order_by,
            ..
        } => {
            if let Some(arg) = arg {
                bind_expr(arena, arg, params)?;
            }
            let partitions =
                arena
                    .get(partition_by)
                    .cloned()
                    .ok_or_else(|| QueryError::Internal {
                        message: "stale partition list".into(),
                    })?;
            for expression in partitions {
                bind_expr(arena, expression, params)?;
            }
            let orders = arena
                .get(order_by)
                .cloned()
                .ok_or_else(|| QueryError::Internal {
                    message: "stale window order list".into(),
                })?;
            for term in orders {
                bind_expr(arena, term.expr, params)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn value_to_expr(value: &Value) -> Expr {
    match value {
        Value::Null => Expr::Null,
        Value::Bool(value) => Expr::Bool(*value),
        Value::Int64(value) => Expr::Int(*value),
        Value::Float64(value) => Expr::Float(*value),
        Value::String(value) => Expr::Str(value.clone()),
        Value::Bytes(value) => Expr::Str(String::from_utf8_lossy(value).into_owned()),
        Value::Vector(values) => Expr::Vector(values.clone()),
        Value::Decimal(value) => Expr::Float(value.as_f64()),
        Value::Timestamp(value) => Expr::Timestamp(value.as_nanos()),
        Value::RecordId(value) => {
            Expr::Str(String::from_utf8_lossy(value.key_bytes()).into_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_matches_pratt_levels() {
        assert!(BinaryOp::And.precedence() > BinaryOp::Or.precedence());
        assert!(BinaryOp::Eq.precedence() > BinaryOp::And.precedence());
        assert!(BinaryOp::Mul.precedence() > BinaryOp::Add.precedence());
        assert_eq!(BinaryOp::Ne.as_str(), "!=");
        assert_eq!(AggFunc::Count.as_str(), "COUNT");
    }

    #[test]
    fn read_only_classification() {
        let mut arena = QueryArena::new();
        let projections = arena.alloc(Vec::new());
        let group_by = arena.alloc(Vec::new());
        let order_by = arena.alloc(Vec::new());
        let select = Statement {
            span: Span::default(),
            kind: StatementKind::Select {
                distinct: false,
                projections,
                source: Source {
                    table: "t".to_owned(),
                    record_id: None,
                    path: Vec::new(),
                    reverse_flags: Vec::new(),
                    subquery: None,
                },
                filter: None,
                group_by,
                having: None,
                order_by,
                limit: None,
                offset: None,
                alias: None,
                joins: Vec::new(),
            },
        };
        assert!(select.is_read_only());
    }
}
