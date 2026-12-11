//! `takyonic-query` — TQL lexer, Pratt parser, catalog, CBO, and bytecode VM.
//!
//! The crate depends only on `std`, `takyonic-core`, and `takyonic-storage`;
//! it forbids `unsafe`, and delegates index acceleration to `takyonic-index`.
//!
//! ```text
//! TQL -> Lexer -> PrattParser(QueryArena) -> Planner(CBO) -> Compiler -> VM -> StorageEngine
//! ```
#![forbid(unsafe_code)]

pub mod ast;
pub mod bytecode;
pub mod cache;
pub mod catalog;
pub mod engine;
pub mod error;
pub mod index_runtime;
pub mod lexer;
pub mod parser;
pub mod planner;
pub mod row;
pub mod stats;
pub mod vector;
pub mod virtual_catalog;
pub mod vm;

pub use takyonic_core::{Decimal, FieldType, RecordId, TableId, Timestamp, Value};
/// Storage transaction handle used by long-lived wire sessions.
pub use takyonic_storage::Transaction;

pub use ast::{
    bind_parameters, parse_interval, AggFunc, AlterAction, Assignment, Ast, BinaryOp,
    ConflictAction, CopyDirection, CopyFormat, CopyOptions, CopySpec, Cte, Expr, ExprId,
    ExtendedExpr, FieldDef, FrameBound, IndexKind, IsolationLevel, JoinClause, JoinKind, ListId,
    OnConflictClause, OrderTerm, Projection as AstProjection, RecordIdLit, SetOpKind, SetScope,
    Source, Statement, StatementKind, StmtId, SubqueryKind, TableRef, UnaryOp, WindowFrame,
    WindowFunc, WindowOrder,
};
pub use bytecode::{Compiler, Op, Program, Register};
pub use cache::{CacheStats, MetadataCache};
pub use catalog::{
    catalog_key, index_definition_key, normalize_name, record_key, stats_key, table_record_prefix,
    Catalog, FieldSchema, IndexDefinition, SchemaAction, TableMeta, CATALOG_DEFAULT_PREFIX,
    CATALOG_MAGIC, CATALOG_NEXT_ID_KEY, CATALOG_PREFIX, CATALOG_TABLE_PREFIX, CATALOG_VERSION,
    INDEX_DEFINITION_MAGIC, INDEX_DEFINITION_PREFIX, STATS_PREFIX, STATS_TABLE_PREFIX,
    SYSTEM_PREFIX,
};
pub use engine::{Database, QueryEngine, QueryResult, SessionCommand};
pub use error::{QueryError, Result};
pub use index_runtime::IndexRuntime;
pub use lexer::{Lexer, Span, Token, TokenKind};
pub use parser::{PrattParser, MAX_PARSE_DEPTH};
pub use planner::{
    apply_cast, default_setting, floor_div, resolve_column, system_function, width_nanos,
    Assignment as PlanAssignment, CtePlan, GraphTraversalStep, PhysicalPlan, PlanCost, PlanKind,
    Planner, Projection, ScalarExpr, ScanPlan, WindowSpec, IO_WEIGHT, ROWS_PER_BLOCK,
    SERVER_VERSION,
};
pub use row::{encode_row, RowView};
pub use stats::{
    EquiDepthHistogram, FieldStats, HistogramBucket, HyperLogLog, PredicateKind, StatsStore,
    TableStats, HLL_REGISTERS, STATS_MAGIC, STATS_VERSION,
};
pub use vector::{
    aggregate_table, scan_into_table, time_bucket_column, window_table, AggregateAccumulator,
    ColumnVec, NullBitmap, SelectionVector, VectorAggregator, VectorBatch, VectorBucketSpec,
    VectorPredicate, VectorTable, VectorWindowEvaluator, VectorWindowStats, WindowSignature,
    VECTOR_BATCH_SIZE,
};
pub use virtual_catalog::{
    class_oid, ensure_user_relation, field_oid, index_oid, VirtualRelation, NS_INFORMATION_SCHEMA,
    NS_PG_CATALOG, NS_PUBLIC,
};
pub use vm::{eval_binary, value_cmp, RegValue, RowSlot, Vm, VmOutcome};

/// Parses a PostgreSQL `COPY ... FROM STDIN` / `COPY ... TO STDOUT` statement
/// into an owned [`CopySpec`], without planning or executing it.
///
/// Returns `Ok(None)` when `sql` is a different statement form. The PostgreSQL
/// wire layer uses this to drive its streaming protocol; the embedded API can
/// use it for tooling and validation.
pub fn parse_copy_statement(sql: &str) -> Result<Option<CopySpec>> {
    use takyonic_core::QueryArena;

    let mut arena = QueryArena::new();
    let root = PrattParser::new(sql, &mut arena)?.parse()?;
    let ast = Ast::new(&arena, root)?;
    match &ast.statement.kind {
        StatementKind::Copy { spec } => Ok(Some(spec.clone())),
        _ => Ok(None),
    }
}
