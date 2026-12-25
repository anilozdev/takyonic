//! Query engine facade tying TQL, catalog, planner, and VM together.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use takyonic_core::{QueryArena, RecordId, Timestamp, Value};
use takyonic_index::FtsPostingCache;
use takyonic_storage::{SnapshotData, StorageEngine, Transaction};

use crate::cache::{CacheStats, MetadataCache};

use crate::ast::{bind_parameters, Ast, SetScope, StatementKind, StmtId};
use crate::bytecode::{Compiler, Program};
use crate::catalog::{Catalog, FieldSchema, SchemaAction};
use crate::error::{QueryError, Result};
use crate::index_runtime::IndexRuntime;
use crate::parser::PrattParser;
use crate::planner::{default_setting, PhysicalPlan, PlanKind, Planner, ScalarExpr};
use crate::stats::StatsStore;
use crate::vm::Vm;

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Int64(number) => *number != 0,
        Value::Float64(number) => *number != 0.0,
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

/// Borrows a caller-owned session transaction or owns a fresh one for the
/// duration of a single statement.
enum TxHandle<'a> {
    /// Transaction supplied by a long-lived PostgreSQL session.
    Borrowed(&'a mut Transaction),
    /// Transaction created and finished by this statement.
    Owned(Transaction),
}

impl TxHandle<'_> {
    fn commit_owned(&mut self) -> Result<()> {
        if let Self::Owned(tx) = self {
            tx.commit_in_place()?;
        }
        Ok(())
    }
}

impl Deref for TxHandle<'_> {
    type Target = Transaction;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(tx) => tx,
            Self::Owned(tx) => tx,
        }
    }
}

impl DerefMut for TxHandle<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Borrowed(tx) => tx,
            Self::Owned(tx) => tx,
        }
    }
}

fn target_values(row: &[(String, Value)], target: &[String]) -> Vec<Value> {
    target
        .iter()
        .map(|name| {
            row.iter()
                .find(|(column, _)| column == name)
                .map(|(_, value)| value.clone())
                .unwrap_or(Value::Null)
        })
        .collect()
}

fn find_conflict(
    tx: &takyonic_storage::Transaction,
    table_id: takyonic_core::TableId,
    columns: &[String],
    targets: &[Value],
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    // UNIQUE NULLS DISTINCT: a NULL conflict target never matches a stored row.
    if targets.iter().any(Value::is_null) {
        return Ok(None);
    }
    let prefix = crate::catalog::table_record_prefix(table_id);
    for entry in tx.prefix_scan(&prefix, usize::MAX)? {
        let Some(bytes) = entry.value else { continue };
        let Ok(fields) = crate::row::RowView::new(&bytes).and_then(|view| view.fields()) else {
            continue;
        };
        let matched = columns.iter().zip(targets.iter()).all(|(name, value)| {
            fields.iter().any(|(field, stored)| {
                field == name && crate::vm::value_cmp(stored, value) == std::cmp::Ordering::Equal
            })
        });
        if matched {
            return Ok(Some((entry.key, bytes)));
        }
    }
    Ok(None)
}

fn returning_columns(
    projections: &[crate::planner::Projection],
    row_columns: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    for projection in projections {
        match &projection.expr {
            None => out.extend(row_columns.iter().cloned()),
            Some(expr) => out.push(
                projection
                    .alias
                    .clone()
                    .unwrap_or_else(|| crate::planner::expr_column(expr)),
            ),
        }
    }
    out
}

fn project_returning(
    projections: &[crate::planner::Projection],
    columns: &[String],
    values: &[Value],
) -> Vec<Value> {
    let mut out = Vec::new();
    for projection in projections {
        match &projection.expr {
            // `*` describes the final row only; the `excluded.*` helper
            // columns used by ON CONFLICT DO UPDATE are not output fields.
            None => out.extend(
                columns
                    .iter()
                    .zip(values)
                    .filter(|(column, _)| !column.starts_with("excluded."))
                    .map(|(_, value)| value.clone()),
            ),
            Some(expr) => out
                .push(crate::planner::eval_row_expr(expr, columns, values).unwrap_or(Value::Null)),
        }
    }
    out
}

fn rewrite_scan(
    scan: &crate::planner::ScanPlan,
    ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
) -> crate::planner::ScanPlan {
    use crate::planner::ScanPlan;
    match scan {
        ScanPlan::Cte { name } => {
            let (columns, rows) = ctes.get(name).cloned().unwrap_or_default();
            ScanPlan::VirtualRows { columns, rows }
        }
        ScanPlan::Join {
            left,
            right,
            kind,
            on,
            left_alias,
            right_alias,
            columns,
        } => ScanPlan::Join {
            left: Box::new(rewrite_scan(left, ctes)),
            right: Box::new(rewrite_scan(right, ctes)),
            kind: *kind,
            on: on.clone(),
            left_alias: left_alias.clone(),
            right_alias: right_alias.clone(),
            columns: columns.clone(),
        },
        other => other.clone(),
    }
}

fn rewrite_plan(
    plan: &PhysicalPlan,
    ctes: &HashMap<String, (Vec<String>, Vec<Vec<Value>>)>,
) -> PhysicalPlan {
    use crate::planner::PlanKind;
    let kind = match &plan.kind {
        PlanKind::Select {
            distinct,
            defaults,
            table_id,
            scan,
            projections,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        } => PlanKind::Select {
            distinct: *distinct,
            defaults: defaults.clone(),
            table_id: *table_id,
            scan: rewrite_scan(scan, ctes),
            projections: projections.clone(),
            filter: filter.clone(),
            group_by: group_by.clone(),
            having: having.clone(),
            order_by: order_by.clone(),
            limit: *limit,
            offset: *offset,
        },
        PlanKind::Window {
            input,
            specs,
            order_by,
            limit,
            offset,
            columns,
        } => PlanKind::Window {
            input: Box::new(rewrite_plan(input, ctes)),
            specs: specs.clone(),
            order_by: order_by.clone(),
            limit: *limit,
            offset: *offset,
            columns: columns.clone(),
        },
        other => other.clone(),
    };
    PhysicalPlan {
        kind,
        cost: plan.cost,
        description: plan.description.clone(),
    }
}

/// Result of executing one TQL statement.
#[derive(Clone, Debug, PartialEq)]
pub enum QueryResult {
    /// Rows returned by a `SELECT`.
    Rows {
        /// Output column names.
        columns: Vec<String>,
        /// Output rows in result order.
        rows: Vec<Vec<takyonic_core::Value>>,
    },
    /// Number of rows inserted, updated, or deleted.
    Affected(u64),
    /// Status message for DDL, `ANALYZE`, and `EXPLAIN`.
    Message(String),
}

/// Embedded facade over storage, catalog, statistics, and the bytecode VM.
#[derive(Clone)]
pub struct QueryEngine {
    engine: StorageEngine,
    catalog: Catalog,
    stats: StatsStore,
    planner: Planner,
    cache: MetadataCache,
    runtime: IndexRuntime,
}

/// Alias matching the embedded-database terminology of `ARCHITECTURE.md`.
pub type Database = QueryEngine;

/// A parsed PostgreSQL session command intercepted by the wire protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionCommand {
    /// `SET [SESSION|LOCAL] name (TO|=) value`.
    Set {
        /// Scope of the override.
        scope: SetScope,
        /// Normalised parameter name.
        name: String,
        /// Requested value.
        value: String,
    },
    /// `SHOW name`.
    Show {
        /// Normalised parameter name.
        name: String,
    },
    /// `SET [SESSION CHARACTERISTICS AS] TRANSACTION ...`.
    SetTransaction {
        /// Requested isolation level.
        isolation: Option<crate::ast::IsolationLevel>,
        /// Requested access mode.
        read_only: Option<bool>,
        /// Whether the setting applies to the session default.
        session_default: bool,
    },
    /// `BEGIN [TRANSACTION|WORK] [modes]`.
    Begin {
        /// Requested isolation level.
        isolation: Option<crate::ast::IsolationLevel>,
        /// Requested access mode.
        read_only: Option<bool>,
    },
    /// `COMMIT [TRANSACTION|WORK]`.
    Commit,
    /// `ROLLBACK [TRANSACTION|WORK]`.
    Rollback,
    /// `SAVEPOINT name` — restores the session write set on `ROLLBACK TO`.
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
    /// `DEALLOCATE [PREPARE] ALL|name` (accepted as a no-op).
    Deallocate,
}

impl QueryEngine {
    /// Opens (or creates) a database directory.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let engine = StorageEngine::open(path)?;
        let cache = MetadataCache::new();
        let catalog = Catalog::with_cache(engine.clone(), cache.clone());
        let stats = StatsStore::with_cache(engine.clone(), cache.clone());
        let planner = Planner::new(catalog.clone(), stats.clone());
        let runtime =
            IndexRuntime::with_fts_cache(catalog.clone(), Arc::new(FtsPostingCache::new()));
        Ok(Self {
            engine,
            catalog,
            stats,
            planner,
            cache,
            runtime,
        })
    }

    /// Returns a copy of this engine with vectorized analytical execution
    /// enabled or disabled. Row-oriented mode is used for parity tests.
    #[must_use]
    pub fn with_vectorization(mut self, enabled: bool) -> Self {
        self.planner = self.planner.with_vectorization(enabled);
        self
    }

    /// Whether this engine selects vectorized analytical plans.
    #[must_use]
    pub const fn vectorization_enabled(&self) -> bool {
        self.planner.vectorization_enabled()
    }

    /// Underlying storage engine.
    #[must_use]
    pub const fn storage(&self) -> &StorageEngine {
        &self.engine
    }

    /// System catalog backed by the in-memory metadata cache.
    #[must_use]
    pub const fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// Shared metadata cache used by the catalog and statistics store.
    #[must_use]
    pub const fn cache(&self) -> &MetadataCache {
        &self.cache
    }

    /// Counters proving that planning reused cached metadata.
    #[must_use]
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Counters proving that BM25 reused decoded posting snapshots.
    #[must_use]
    pub fn fts_cache_stats(&self) -> takyonic_index::FtsCacheStats {
        self.runtime.fts_cache_stats()
    }

    /// Statistics store.
    #[must_use]
    pub const fn stats(&self) -> &StatsStore {
        &self.stats
    }

    /// Parses `source` into `arena`.
    ///
    /// The caller owns the arena and may reset it between queries.
    pub fn parse<'a>(&self, source: &'a str, arena: &'a mut QueryArena) -> Result<StmtId> {
        PrattParser::new(source, arena)?.parse()
    }

    /// Plans a statement, handling `EXPLAIN` without executing the inner plan.
    pub fn plan(&self, ast: &Ast<'_>, root: StmtId) -> Result<PhysicalPlan> {
        if let StatementKind::Explain { inner } = &ast.statement.kind {
            let sub_ast = Ast::new(ast.arena, *inner)?;
            let inner_plan = self.planner.plan(&sub_ast, *inner)?;
            let description = format!("EXPLAIN {}", inner_plan.description);
            return Ok(PhysicalPlan {
                cost: inner_plan.cost,
                description,
                kind: PlanKind::Explain {
                    inner: Box::new(inner_plan),
                },
            });
        }
        self.planner.plan(ast, root)
    }

    /// Compiles a physical plan into bytecode (exposed for tests and tooling).
    pub fn compile(&self, plan: &PhysicalPlan) -> Result<Program> {
        Compiler::compile(plan)
    }

    /// Parses, binds `$1..$n`, plans, compiles, and executes one TQL statement.
    pub fn execute_with_params(
        &self,
        sql: &str,
        params: &[takyonic_core::Value],
    ) -> Result<QueryResult> {
        let mut arena = QueryArena::new();
        let root = self.parse(sql, &mut arena)?;
        bind_parameters(&mut arena, root, params)?;
        let ast = Ast::new(&arena, root)?;
        let plan = self.plan(&ast, root)?;
        let result = self.execute_plan_tx(&plan, None)?;
        arena.reset();
        Ok(result)
    }

    /// Executes one statement against a caller-owned transaction.
    ///
    /// The transaction is **not** committed by this method: the caller keeps
    /// it open across statements and decides when to commit or roll back. This
    /// is the hook used by the PostgreSQL wire layer for `BEGIN`/`COMMIT`.
    pub fn execute_with_transaction(
        &self,
        sql: &str,
        params: &[takyonic_core::Value],
        tx: &mut Transaction,
    ) -> Result<QueryResult> {
        let mut arena = QueryArena::new();
        let root = self.parse(sql, &mut arena)?;
        bind_parameters(&mut arena, root, params)?;
        let ast = Ast::new(&arena, root)?;
        let plan = self.plan(&ast, root)?;
        let result = self.execute_plan_tx(&plan, Some(tx))?;
        arena.reset();
        Ok(result)
    }

    /// Parses, plans, compiles, and executes one TQL statement.
    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        self.execute_with_params(sql, &[])
    }

    /// Resolves output column names for a statement without executing it.
    pub fn describe(&self, sql: &str, params: &[takyonic_core::Value]) -> Result<Vec<String>> {
        let mut arena = QueryArena::new();
        let root = self.parse(sql, &mut arena)?;
        bind_parameters(&mut arena, root, params)?;
        let ast = Ast::new(&arena, root)?;
        let plan = self.plan(&ast, root)?;
        let columns = match &plan.kind {
            PlanKind::Select { projections, .. } => projections
                .iter()
                .map(|projection| {
                    projection
                        .alias
                        .clone()
                        .unwrap_or_else(|| match &projection.expr {
                            Some(ScalarExpr::Field(path)) => path
                                .last()
                                .cloned()
                                .unwrap_or_else(|| "?column?".to_owned()),
                            Some(ScalarExpr::TimeBucket { .. }) => "time_bucket".to_owned(),
                            Some(ScalarExpr::SystemFunc(name)) => name.clone(),
                            Some(ScalarExpr::Cast { type_name, .. }) => {
                                format!("expr::{type_name}")
                            }
                            Some(ScalarExpr::Window { alias, .. }) => alias.clone(),
                            Some(ScalarExpr::Extended(extended)) => {
                                crate::planner::expr_column(&ScalarExpr::Extended(extended.clone()))
                            }
                            _ => "?column?".to_owned(),
                        })
                })
                .collect(),
            PlanKind::Window { columns, .. } => columns.clone(),
            PlanKind::VectorWindow { columns_out, .. } => columns_out.clone(),
            PlanKind::VectorAggregate {
                group_by,
                aggregates,
                ..
            } => {
                let mut names = group_by.clone();
                names.extend(aggregates.iter().map(|(_, _, alias)| alias.clone()));
                names
            }
            PlanKind::SystemShow { name, .. } => vec![name.clone()],
            PlanKind::Insert { columns, .. }
            | PlanKind::Update { columns, .. }
            | PlanKind::Delete { columns, .. } => columns.clone(),
            _ => Vec::new(),
        };
        arena.reset();
        Ok(columns)
    }

    /// Recognises a PostgreSQL `SET` / `SHOW` command without executing it, so
    /// the wire protocol can apply per-connection overrides.
    pub fn session_command(&self, sql: &str) -> Result<Option<SessionCommand>> {
        let mut arena = QueryArena::new();
        let root = self.parse(sql, &mut arena)?;
        let ast = Ast::new(&arena, root)?;
        let command = match &ast.statement.kind {
            StatementKind::Set { scope, name, value } => Some(SessionCommand::Set {
                scope: *scope,
                name: name.clone(),
                value: value.clone(),
            }),
            StatementKind::Show { name } => Some(SessionCommand::Show { name: name.clone() }),
            StatementKind::Begin {
                isolation,
                read_only,
            } => Some(SessionCommand::Begin {
                isolation: *isolation,
                read_only: *read_only,
            }),
            StatementKind::SetTransaction {
                isolation,
                read_only,
                session_default,
            } => Some(SessionCommand::SetTransaction {
                isolation: *isolation,
                read_only: *read_only,
                session_default: *session_default,
            }),
            StatementKind::Commit => Some(SessionCommand::Commit),
            StatementKind::Rollback => Some(SessionCommand::Rollback),
            StatementKind::Savepoint { name } => {
                Some(SessionCommand::Savepoint { name: name.clone() })
            }
            StatementKind::ReleaseSavepoint { name } => {
                Some(SessionCommand::ReleaseSavepoint { name: name.clone() })
            }
            StatementKind::RollbackToSavepoint { name } => {
                Some(SessionCommand::RollbackToSavepoint { name: name.clone() })
            }
            StatementKind::Deallocate => Some(SessionCommand::Deallocate),
            _ => None,
        };
        arena.reset();
        Ok(command)
    }

    /// Whether a SQL statement mutates data or schema. Used by the wire layer
    /// to enforce `READ ONLY` transactions before execution begins.
    pub fn is_mutation(&self, sql: &str) -> Result<bool> {
        let mut arena = QueryArena::new();
        let root = self.parse(sql, &mut arena)?;
        let ast = Ast::new(&arena, root)?;
        let mutating = ast.statement.kind.is_mutating();
        arena.reset();
        Ok(mutating)
    }

    /// Built-in value of a PostgreSQL session parameter.
    #[must_use]
    pub fn setting(name: &str) -> Option<String> {
        default_setting(name)
    }

    /// PostgreSQL `CommandComplete` tag for an executed statement.
    pub fn command_tag(&self, sql: &str, affected: u64) -> String {
        let mut arena = QueryArena::new();
        let tag = self
            .parse(sql, &mut arena)
            .ok()
            .and_then(|root| Ast::new(&arena, root).ok())
            .map_or_else(
                || format!("SELECT {affected}"),
                |ast| match ast.statement.kind {
                    StatementKind::Insert { .. } => format!("INSERT 0 {affected}"),
                    StatementKind::Update { .. } => format!("UPDATE {affected}"),
                    StatementKind::Delete { .. } => format!("DELETE {affected}"),
                    StatementKind::Set { .. } | StatementKind::SetTransaction { .. } => {
                        "SET".to_owned()
                    }
                    StatementKind::Show { .. } => "SHOW".to_owned(),
                    StatementKind::Truncate { .. } => format!("TRUNCATE {affected}"),
                    StatementKind::Begin { .. } => "BEGIN".to_owned(),
                    StatementKind::Commit => "COMMIT".to_owned(),
                    StatementKind::Rollback => "ROLLBACK".to_owned(),
                    StatementKind::Copy { .. } => format!("COPY {affected}"),
                    _ => format!("SELECT {affected}"),
                },
            );
        arena.reset();
        tag
    }

    fn apply_on_conflict(
        &self,
        plan: &PhysicalPlan,
        external: Option<&mut Transaction>,
    ) -> Result<QueryResult> {
        let crate::planner::PlanKind::Insert {
            table_id,
            rows,
            returning,
            conflict_target,
            conflict_nothing,
            conflict_assignments,
            conflict_filter,
            ..
        } = &plan.kind
        else {
            return Err(QueryError::Internal {
                message: "not an INSERT plan".into(),
            });
        };
        let mut tx = match external {
            Some(tx) => TxHandle::Borrowed(tx),
            None => TxHandle::Owned(self.engine.begin_read_write()),
        };
        let mut affected = 0_u64;
        let mut inserted_rows = Vec::new();
        let mut output = Vec::new();
        for row in rows {
            let id_value = row
                .iter()
                .find(|(name, _)| name == "id")
                .map(|(_, value)| value.clone())
                .ok_or_else(|| QueryError::Semantic {
                    message: "INSERT requires id".into(),
                })?;
            // Match the bytecode `InsertRow` key encoding exactly: string keys
            // are raw UTF-8, integer keys are big-endian bytes. Text keys here
            // would miss the stored row and trip UNIQUE index validation.
            let raw_key = match &id_value {
                Value::String(text) => text.as_bytes().to_vec(),
                Value::Int64(number) => number.to_be_bytes().to_vec(),
                other => crate::planner::value_text(other).into_bytes(),
            };
            let key = RecordId::new(*table_id, raw_key).encode_key()?;
            let targets = target_values(row, conflict_target);
            let found = if conflict_target.iter().any(|name| name == "id") {
                tx.get(&key)?.map(|bytes| (key.clone(), bytes))
            } else {
                find_conflict(&tx, *table_id, conflict_target, &targets)?
            };
            let conflict = found.is_some();
            if conflict {
                if *conflict_nothing {
                    continue;
                }
                let (conflict_key, old) = found.clone().ok_or_else(|| QueryError::Internal {
                    message: "lost conflict row".into(),
                })?;
                let old_fields = crate::row::RowView::new(&old)?.fields()?;
                let mut columns: Vec<String> =
                    old_fields.iter().map(|(name, _)| name.clone()).collect();
                let mut values: Vec<Value> =
                    old_fields.iter().map(|(_, value)| value.clone()).collect();
                for (name, value) in row {
                    columns.push(format!("excluded.{name}"));
                    values.push(value.clone());
                }
                if let Some(filter) = conflict_filter {
                    if !truthy(&crate::planner::eval_row_expr(filter, &columns, &values)?) {
                        continue;
                    }
                }
                for (field, expr) in conflict_assignments {
                    let value = crate::planner::eval_row_expr(expr, &columns, &values)?;
                    if let Some(position) = columns.iter().position(|column| column == field) {
                        if let Some(slot) = values.get_mut(position) {
                            *slot = value;
                        }
                    }
                }
                let new_fields: Vec<(String, Value)> = old_fields
                    .iter()
                    .map(|(name, _)| {
                        let value = columns
                            .iter()
                            .position(|column| column == name)
                            .and_then(|position| values.get(position).cloned())
                            .unwrap_or(Value::Null);
                        (name.clone(), value)
                    })
                    .collect();
                tx.put(conflict_key.clone(), crate::row::encode_row(&new_fields)?)?;
                self.runtime.on_update(
                    &mut tx,
                    *table_id,
                    &conflict_key,
                    &old_fields,
                    &new_fields,
                )?;
                output.push(project_returning(returning, &columns, &values));
                affected += 1;
            } else {
                tx.put(key.clone(), crate::row::encode_row(row)?)?;
                self.runtime.on_insert(&mut tx, *table_id, &key, row)?;
                inserted_rows.push(row.clone());
                let mut columns: Vec<String> = row.iter().map(|(name, _)| name.clone()).collect();
                let mut values: Vec<Value> = row.iter().map(|(_, value)| value.clone()).collect();
                for (name, value) in row {
                    columns.push(format!("excluded.{name}"));
                    values.push(value.clone());
                }
                output.push(project_returning(returning, &columns, &values));
                affected += 1;
            }
        }
        tx.commit_owned()?;
        self.stats
            .observe_rows(&self.table_name_for_id(*table_id), &inserted_rows)?;
        if returning.is_empty() {
            Ok(QueryResult::Affected(affected))
        } else {
            let row_columns = rows.first().map_or_else(Vec::new, |row| {
                row.iter().map(|(name, _)| name.clone()).collect()
            });
            Ok(QueryResult::Rows {
                columns: returning_columns(returning, &row_columns),
                rows: output,
            })
        }
    }

    fn returning_rows(
        &self,
        companion: &PhysicalPlan,
        external: Option<&mut Transaction>,
    ) -> Result<QueryResult> {
        let program = Compiler::compile(companion)?;
        let outcome = match external {
            Some(tx) => Vm::new(program)
                .with_runtime(self.runtime.clone())
                .run(tx)?,
            None => {
                let mut tx = self.engine.begin_read_only();
                let outcome = Vm::new(program)
                    .with_runtime(self.runtime.clone())
                    .run(&mut tx)?;
                tx.rollback()?;
                outcome
            }
        };
        Ok(self.select_result(outcome))
    }

    /// Exports a consistent `TKSNAPV1` image and writes it atomically via a
    /// sibling temporary file, `sync_all`, and `rename`.
    pub fn backup_to(&self, path: &Path) -> Result<QueryResult> {
        let bytes = self.engine.export_snapshot()?;
        let snapshot = SnapshotData::from_bytes(&bytes).map_err(|error| QueryError::Backup {
            message: error.to_string(),
        })?;
        let display = path.to_string_lossy().into_owned();
        let temporary = PathBuf::from(format!("{display}.tmp.{}", std::process::id()));
        let write = (|| -> std::io::Result<()> {
            let mut file = File::create(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write {
            let _ = fs::remove_file(&temporary);
            return Err(QueryError::Backup {
                message: error.to_string(),
            });
        }
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(QueryError::Backup {
                message: error.to_string(),
            });
        }
        Ok(QueryResult::Rows {
            columns: vec![
                "path".to_owned(),
                "bytes_written".to_owned(),
                "snapshot_ts".to_owned(),
            ],
            rows: vec![vec![
                Value::String(display),
                Value::Int64(bytes.len() as i64),
                Value::Timestamp(Timestamp::from_nanos(snapshot.read_ts as i64)),
            ]],
        })
    }

    /// Validates a snapshot file before replacing live state, then bumps both
    /// metadata cache epochs so schemas, stats, and FTS postings are reloaded.
    pub fn restore_from(&self, path: &Path) -> Result<QueryResult> {
        let display = path.to_string_lossy().into_owned();
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|mut file| file.read_to_end(&mut bytes))
            .map_err(|error| QueryError::Restore {
                message: error.to_string(),
            })?;
        let snapshot = SnapshotData::from_bytes(&bytes).map_err(|error| QueryError::Restore {
            message: error.to_string(),
        })?;
        self.engine
            .install_snapshot(&bytes)
            .map_err(|error| QueryError::Restore {
                message: error.to_string(),
            })?;
        self.cache.invalidate();
        self.runtime.invalidate_fts_cache();
        Ok(QueryResult::Rows {
            columns: vec![
                "path".to_owned(),
                "bytes_read".to_owned(),
                "restored_ts".to_owned(),
            ],
            rows: vec![vec![
                Value::String(display),
                Value::Int64(bytes.len() as i64),
                Value::Timestamp(Timestamp::from_nanos(snapshot.read_ts as i64)),
            ]],
        })
    }

    /// Returns the `EXPLAIN` description of a statement without executing it.
    pub fn explain(&self, sql: &str) -> Result<String> {
        let mut arena = QueryArena::new();
        let root = self.parse(sql, &mut arena)?;
        let ast = Ast::new(&arena, root)?;
        let plan = self.plan(&ast, root)?;
        Ok(plan.description)
    }

    fn execute_plan_tx(
        &self,
        plan: &PhysicalPlan,
        mut external: Option<&mut Transaction>,
    ) -> Result<QueryResult> {
        let runtime = self.runtime.clone();
        match &plan.kind {
            PlanKind::CreateTable { meta, indexes } => {
                self.catalog
                    .create(&meta.name, meta.mode, meta.fields.clone())?;
                for definition in indexes {
                    self.catalog.create_index(definition)?;
                }
                Ok(QueryResult::Message(format!("created table {}", meta.name)))
            }
            PlanKind::DropTable { name } => {
                self.catalog.drop(name)?;
                Ok(QueryResult::Message(format!("dropped table {name}")))
            }
            PlanKind::Analyze { name } => {
                let stats = self.stats.analyze(&self.catalog, name)?;
                Ok(QueryResult::Message(format!(
                    "analyzed {name}: {} rows, {} fields",
                    stats.row_count,
                    stats.fields.len()
                )))
            }
            PlanKind::Explain { inner } => Ok(QueryResult::Rows {
                columns: vec!["QUERY PLAN".to_owned()],
                rows: inner
                    .description
                    .lines()
                    .map(|line| vec![Value::String(line.to_owned())])
                    .collect(),
            }),
            PlanKind::CreateIndex { definition } => {
                self.catalog.create_index(definition)?;
                Ok(QueryResult::Message(format!(
                    "created index {}",
                    definition.name
                )))
            }
            PlanKind::DropIndex { name } => {
                self.catalog.drop_index(name)?;
                Ok(QueryResult::Message(format!("dropped index {name}")))
            }
            PlanKind::SetOp { .. } => {
                let program = Compiler::compile(plan)?;
                let mut tx = match external.as_deref_mut() {
                    Some(tx) => TxHandle::Borrowed(tx),
                    None => TxHandle::Owned(self.engine.begin_read_only()),
                };
                let outcome = Vm::new(program).with_runtime(runtime).run(&mut tx)?;
                Ok(self.select_result(outcome))
            }
            PlanKind::AlterTable {
                name,
                action,
                default_value,
            } => {
                use crate::ast::AlterAction as A;
                let schema = match action {
                    A::AddColumn {
                        field,
                        if_not_exists,
                        ..
                    } => SchemaAction::AddColumn {
                        field: FieldSchema {
                            name: crate::catalog::normalize_name(&field.name),
                            field_type: field.field_type,
                            nullable: field.nullable,
                        },
                        default: default_value.clone(),
                        if_not_exists: *if_not_exists,
                    },
                    A::DropColumn {
                        name: column,
                        if_exists,
                    } => SchemaAction::DropColumn {
                        name: crate::catalog::normalize_name(column),
                        if_exists: *if_exists,
                    },
                    A::RenameColumn { old, new } => SchemaAction::RenameColumn {
                        old: crate::catalog::normalize_name(old),
                        new: crate::catalog::normalize_name(new),
                    },
                    A::RenameTable { new } => SchemaAction::RenameTable {
                        new: crate::catalog::normalize_name(new),
                    },
                };
                self.catalog.alter_schema(name, &schema)?;
                Ok(QueryResult::Message(format!("altered table {name}")))
            }
            PlanKind::Noop { message } => Ok(QueryResult::Message(message.clone())),
            PlanKind::Truncate { table_id, name } => {
                let mut handle = match external {
                    Some(tx) => TxHandle::Borrowed(tx),
                    None => TxHandle::Owned(self.engine.begin_read_write()),
                };
                let keys = handle
                    .prefix_scan(&crate::catalog::table_record_prefix(*table_id), usize::MAX)?
                    .into_iter()
                    .map(|entry| entry.key)
                    .collect::<Vec<_>>();
                for key in keys {
                    handle.delete(key)?;
                }
                handle.commit_owned()?;
                self.cache.invalidate();
                self.runtime.invalidate_fts_cache();
                self.stats.observe_truncate(name)?;
                Ok(QueryResult::Message(format!("truncated table {name}")))
            }
            PlanKind::Relate {
                source_key,
                edge,
                target_key,
                props,
                ..
            } => {
                let mut tx = match external {
                    Some(tx) => TxHandle::Borrowed(tx),
                    None => TxHandle::Owned(self.engine.begin_read_write()),
                };
                runtime.relate(&mut tx, source_key, edge, target_key, props)?;
                tx.commit_owned()?;
                Ok(QueryResult::Message(format!("related ->{edge}->")))
            }
            PlanKind::Unrelate {
                source_key,
                edge,
                target_key,
                ..
            } => {
                let mut tx = match external {
                    Some(tx) => TxHandle::Borrowed(tx),
                    None => TxHandle::Owned(self.engine.begin_read_write()),
                };
                runtime.unrelate(&mut tx, source_key, edge, target_key)?;
                tx.commit_owned()?;
                Ok(QueryResult::Message(format!("unrelated ->{edge}->")))
            }
            PlanKind::With { ctes, inner } => {
                let mut materialised: HashMap<String, (Vec<String>, Vec<Vec<Value>>)> =
                    HashMap::new();
                for cte in ctes {
                    let plan = rewrite_plan(&cte.plan, &materialised);
                    if let QueryResult::Rows { rows, .. } =
                        self.execute_plan_tx(&plan, external.as_deref_mut())?
                    {
                        materialised.insert(
                            crate::catalog::normalize_name(&cte.name),
                            (cte.columns.clone(), rows),
                        );
                    }
                }
                let plan = rewrite_plan(inner, &materialised);
                self.execute_plan_tx(&plan, external)
            }
            PlanKind::Backup { path } => self.backup_to(Path::new(path)),
            PlanKind::Restore { path } => self.restore_from(Path::new(path)),
            PlanKind::Insert {
                rows,
                return_select,
                conflict_nothing,
                conflict_assignments,
                ..
            } => {
                if *conflict_nothing || !conflict_assignments.is_empty() {
                    return self.apply_on_conflict(plan, external);
                }
                let returned = match return_select {
                    Some(companion) => {
                        Some(self.returning_rows(companion, external.as_deref_mut())?)
                    }
                    None => None,
                };
                let program = Compiler::compile(plan)?;
                let mut tx = match external {
                    Some(tx) => TxHandle::Borrowed(tx),
                    None => TxHandle::Owned(self.engine.begin_read_write()),
                };
                let outcome = Vm::new(program).with_runtime(runtime).run(&mut tx)?;
                tx.commit_owned()?;
                self.stats.observe_rows(&self.table_name(plan), rows)?;
                Ok(returned.unwrap_or(QueryResult::Affected(outcome.affected)))
            }
            PlanKind::SystemSet { scope, name, value } => Ok(QueryResult::Message(format!(
                "SET {}{name} = {value}",
                if *scope == SetScope::Local {
                    "LOCAL "
                } else {
                    ""
                }
            ))),
            PlanKind::SystemShow { name, value } => Ok(QueryResult::Rows {
                columns: vec![name.clone()],
                rows: vec![vec![Value::String(value.clone())]],
            }),
            PlanKind::Select { .. }
            | PlanKind::Window { .. }
            | PlanKind::VectorAggregate { .. }
            | PlanKind::VectorWindow { .. }
            | PlanKind::Update { .. }
            | PlanKind::Delete { .. } => {
                let program = Compiler::compile(plan)?;
                if plan.is_read_only() && external.is_none() {
                    let mut tx = self.engine.begin_read_only();
                    let outcome = Vm::new(program.clone())
                        .with_runtime(runtime.clone())
                        .run(&mut tx)?;
                    tx.rollback()?;
                    Ok(self.select_result(outcome))
                } else {
                    // DELETE must capture rows before they are tombstoned;
                    // UPDATE reads after the write so RETURNING sees new values.
                    let deleted_return = if let PlanKind::Delete { return_select, .. } = &plan.kind
                    {
                        match return_select {
                            Some(companion) => {
                                Some(self.returning_rows(companion, external.as_deref_mut())?)
                            }
                            None => None,
                        }
                    } else {
                        None
                    };
                    let mut tx = match external.as_deref_mut() {
                        Some(tx) => TxHandle::Borrowed(tx),
                        None => TxHandle::Owned(self.engine.begin_read_write()),
                    };
                    let outcome = Vm::new(program.clone())
                        .with_runtime(runtime.clone())
                        .run(&mut tx)?;
                    tx.commit_owned()?;
                    if plan.is_read_only() {
                        return Ok(self.select_result(outcome));
                    }
                    if matches!(&plan.kind, PlanKind::Delete { .. }) {
                        self.stats
                            .observe_deletes(&self.table_name(plan), outcome.affected)?;
                    }
                    let updated_return = if let PlanKind::Update { return_select, .. } = &plan.kind
                    {
                        match return_select {
                            Some(companion) => Some(self.returning_rows(companion, external)?),
                            None => None,
                        }
                    } else {
                        None
                    };
                    Ok(deleted_return
                        .or(updated_return)
                        .unwrap_or(QueryResult::Affected(outcome.affected)))
                }
            }
        }
    }

    fn table_name(&self, plan: &PhysicalPlan) -> String {
        // DML plans carry the table id; resolve the name for statistics.
        let table_id = match &plan.kind {
            PlanKind::Insert { table_id, .. }
            | PlanKind::Update { table_id, .. }
            | PlanKind::Delete { table_id, .. }
            | PlanKind::Truncate { table_id, .. } => *table_id,
            _ => return String::new(),
        };
        self.table_name_for_id(table_id)
    }

    fn table_name_for_id(&self, table_id: takyonic_core::TableId) -> String {
        self.catalog
            .list()
            .ok()
            .and_then(|tables| tables.into_iter().find(|table| table.id == table_id))
            .map_or_else(String::new, |table| table.name)
    }

    fn select_result(&self, outcome: crate::vm::VmOutcome) -> QueryResult {
        let mut columns = outcome.columns;
        if columns.iter().any(|column| column == "*") {
            columns = outcome
                .rows
                .first()
                .map(|row| row.columns.clone())
                .unwrap_or_default();
        }
        QueryResult::Rows {
            columns,
            rows: outcome.rows.into_iter().map(|row| row.values).collect(),
        }
    }

    /// Exports a consistent point-in-time snapshot of the underlying engine.
    pub fn export_snapshot(&self) -> Result<Vec<u8>> {
        self.engine.export_snapshot().map_err(QueryError::from)
    }

    /// Installs a snapshot, replacing local state without a restart.
    pub fn install_snapshot(&self, bytes: &[u8]) -> Result<u64> {
        self.engine
            .install_snapshot(bytes)
            .map_err(QueryError::from)
    }

    /// Returns the `EXPLAIN` text for a statement under the current statistics.
    pub fn explain_plan(&self, sql: &str) -> Result<String> {
        self.explain(sql)
    }

    /// Ensures a known planner error cannot be silently ignored by callers.
    pub fn check_plan(&self, plan: &PhysicalPlan) -> Result<()> {
        if plan.description.is_empty() {
            return Err(QueryError::Internal {
                message: "plan has no description".to_owned(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facade_lifecycle() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("takyonic-query-facade-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = QueryEngine::open(&dir)?;
        assert_eq!(
            db.execute("CREATE TABLE t FLEXIBLE (id STRING, age INT)")?,
            QueryResult::Message("created table t".to_owned())
        );
        assert_eq!(
            db.execute("INSERT INTO t (id, age) VALUES ('a', 1)")?,
            QueryResult::Affected(1)
        );
        let QueryResult::Rows { columns, rows } =
            db.execute("SELECT id, age FROM t WHERE id = 'a'")?
        else {
            return Err("expected rows".into());
        };
        assert_eq!(columns, vec!["id".to_owned(), "age".to_owned()]);
        assert_eq!(rows.len(), 1);
        assert!(db.explain("SELECT * FROM t")?.starts_with("FullTableScan"));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn group_by_over_cte_and_derived_table() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("takyonic-query-cte-group-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = QueryEngine::open(&dir)?;
        db.execute("CREATE TABLE events FLEXIBLE (id STRING, ts INT, value INT, grp STRING)")?;
        for (id, value, grp) in [("a", 10, "x"), ("b", 20, "x"), ("c", 30, "y")] {
            db.execute(&format!(
                "INSERT INTO events (id, ts, value, grp) VALUES ('{id}', 0, {value}, '{grp}')"
            ))?;
        }
        let QueryResult::Rows { columns, rows } = db.execute(
            "WITH b AS (SELECT grp, value FROM events) \
             SELECT grp, COUNT(*) AS n, SUM(value) AS total FROM b GROUP BY grp ORDER BY grp",
        )?
        else {
            return Err("expected CTE aggregate rows".into());
        };
        assert_eq!(
            columns,
            vec!["grp".to_owned(), "n".to_owned(), "total".to_owned()]
        );
        assert_eq!(rows.len(), 2, "GROUP BY was dropped over a CTE: {rows:?}");
        assert_eq!(rows[0][1], Value::Int64(2));
        assert_eq!(rows[0][2], Value::Float64(30.0));
        assert_eq!(rows[1][1], Value::Int64(1));
        assert_eq!(rows[1][2], Value::Float64(30.0));

        let QueryResult::Rows { columns, rows } = db.execute(
            "SELECT grp, COUNT(*) AS n FROM (SELECT grp FROM events) d \
             GROUP BY grp ORDER BY grp",
        )?
        else {
            return Err("expected derived-table aggregate rows".into());
        };
        assert_eq!(columns, vec!["grp".to_owned(), "n".to_owned()]);
        assert_eq!(
            rows.len(),
            2,
            "GROUP BY was dropped over a derived table: {rows:?}"
        );
        assert_eq!(rows[0][1], Value::Int64(2));
        assert_eq!(rows[1][1], Value::Int64(1));
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn window_keys_are_visible_when_not_projected() -> Result<()> {
        let sql = "SELECT id, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY v DESC) AS rn \
                   FROM w ORDER BY id";
        for vectorized in [true, false] {
            let dir = std::env::temp_dir().join(format!(
                "takyonic-query-window-key-{vectorized}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let db = QueryEngine::open(&dir)?.with_vectorization(vectorized);
            db.execute("CREATE TABLE w FLEXIBLE (id STRING, grp STRING, v INT)")?;
            for (id, grp, v) in [("a", "x", 10), ("b", "x", 20), ("c", "y", 30)] {
                db.execute(&format!(
                    "INSERT INTO w (id, grp, v) VALUES ('{id}', '{grp}', {v})"
                ))?;
            }
            let QueryResult::Rows { columns, rows } = db.execute(sql)? else {
                return Err("expected window rows".into());
            };
            assert_eq!(columns, vec!["id".to_owned(), "rn".to_owned()]);
            assert_eq!(
                rows.len(),
                3,
                "hidden window keys changed the row count: {rows:?}"
            );
            assert_eq!(rows[0][1], Value::Int64(2));
            assert_eq!(rows[1][1], Value::Int64(1));
            assert_eq!(rows[2][1], Value::Int64(1));
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(())
    }

    #[test]
    fn multi_row_insert_updates_statistics_with_bounded_wal_syncs() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "takyonic-query-insert-stats-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db = QueryEngine::open(&dir)?;
        db.execute("CREATE TABLE wt FLEXIBLE (id STRING, ts INT, v INT, grp STRING)")?;
        let before = db.storage().group_commit_stats()?.wal_syncs;
        db.execute(
            "INSERT INTO wt (id, ts, v, grp) VALUES \
             ('x0', 1, 1, 'a'), ('x1', 2, 1, 'a'), ('x2', 3, 1, 'a'), ('x3', 4, 1, 'a'), \
             ('x4', 5, 1, 'a'), ('x5', 6, 1, 'a'), ('x6', 7, 1, 'a'), ('x7', 8, 1, 'a'), \
             ('x8', 9, 1, 'a'), ('x9', 10, 1, 'a'), ('x10', 11, 1, 'a'), ('x11', 12, 1, 'a'), \
             ('x12', 13, 1, 'a'), ('x13', 14, 1, 'a'), ('x14', 15, 1, 'a'), ('x15', 16, 1, 'a'), \
             ('x16', 17, 1, 'a'), ('x17', 18, 1, 'a'), ('x18', 19, 1, 'a'), ('x19', 20, 1, 'a'), \
             ('x20', 21, 1, 'a'), ('x21', 22, 1, 'a'), ('x22', 23, 1, 'a'), ('x23', 24, 1, 'a'), \
             ('x24', 25, 1, 'a')",
        )?;
        let syncs = db
            .storage()
            .group_commit_stats()?
            .wal_syncs
            .saturating_sub(before);
        assert!(
            syncs <= 3,
            "25-row INSERT synced the WAL {syncs} times; statistics must be persisted once per statement"
        );
        assert_eq!(db.stats().load("wt")?.row_count, 25);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn delete_truncate_and_on_conflict_keep_row_count_statistics() -> Result<()> {
        let dir =
            std::env::temp_dir().join(format!("takyonic-query-dml-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = QueryEngine::open(&dir)?;
        db.execute("CREATE TABLE wt FLEXIBLE (id STRING, v INT)")?;
        db.execute(
            "INSERT INTO wt (id, v) VALUES ('a', 1), ('b', 2), ('c', 3), ('d', 4), ('e', 5)",
        )?;
        assert_eq!(db.stats().load("wt")?.row_count, 5);

        let before_delete = db.storage().group_commit_stats()?.wal_syncs;
        db.execute("DELETE FROM wt WHERE v >= 4")?;
        let delete_syncs = db
            .storage()
            .group_commit_stats()?
            .wal_syncs
            .saturating_sub(before_delete);
        assert!(
            delete_syncs <= 3,
            "multi-row DELETE synced the WAL {delete_syncs} times; statistics must be persisted once per statement"
        );
        assert_eq!(
            db.stats().load("wt")?.row_count,
            3,
            "DELETE must decrement live row_count"
        );

        db.execute("UPDATE wt SET v = 20 WHERE id = 'a'")?;
        assert_eq!(
            db.stats().load("wt")?.row_count,
            3,
            "UPDATE must not change row_count"
        );

        db.execute(
            "INSERT INTO wt (id, v) VALUES ('c', 30) ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v",
        )?;
        assert_eq!(
            db.stats().load("wt")?.row_count,
            3,
            "ON CONFLICT DO UPDATE must not increment row_count"
        );

        db.execute("INSERT INTO wt (id, v) VALUES ('f', 6) ON CONFLICT (id) DO NOTHING")?;
        assert_eq!(
            db.stats().load("wt")?.row_count,
            4,
            "ON CONFLICT insert of a new row must increment row_count"
        );

        db.execute("INSERT INTO wt (id, v) VALUES ('c', 31) ON CONFLICT (id) DO NOTHING")?;
        assert_eq!(
            db.stats().load("wt")?.row_count,
            4,
            "ON CONFLICT DO NOTHING skip must not increment row_count"
        );

        db.execute("TRUNCATE TABLE wt")?;
        assert_eq!(
            db.stats().load("wt")?.row_count,
            0,
            "TRUNCATE must clear live row_count"
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
