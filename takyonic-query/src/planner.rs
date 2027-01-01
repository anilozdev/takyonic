//! Logical planning, statistics-based costing, and physical scan selection.

use std::cmp::Ordering;

use takyonic_core::{Decimal, RecordId, TableId, Timestamp, Value};

/// Exact floor division for positive bucket widths.
#[must_use]
pub const fn floor_div(value: i64, width: i64) -> i64 {
    value.div_euclid(width)
}
use takyonic_index::DistanceMetric;

use crate::ast::{parse_interval, WindowFrame, WindowFunc};
use crate::ast::{
    AggFunc, AlterAction, Ast, BinaryOp as AstBinaryOp, Expr, ExprId,
    ExtendedExpr as AstExtendedExpr, IndexKind, JoinKind, OrderTerm, Projection as AstProjection,
    SetOpKind, Source, StmtId, SubqueryKind, UnaryOp as AstUnaryOp,
};
use crate::catalog::{
    normalize_name, record_key, table_record_prefix, Catalog, FieldSchema, IndexDefinition,
    TableMeta,
};
use crate::error::{QueryError, Result};
use crate::stats::{PredicateKind, StatsStore, TableStats};
use crate::vector::{VectorBucketSpec, VectorPredicate};
use crate::virtual_catalog::VirtualRelation;

/// Version string reported to PostgreSQL drivers that sniff `version()`.
pub const SERVER_VERSION: &str =
    concat!("PostgreSQL 16.0 (Takyonic ", env!("CARGO_PKG_VERSION"), ")");

/// Built-in value of a PostgreSQL session parameter.
#[must_use]
pub fn default_setting(name: &str) -> Option<String> {
    let value = match name.trim().to_ascii_lowercase().as_str() {
        "server_version" => SERVER_VERSION.to_owned(),
        "server_encoding" | "client_encoding" => "UTF8".to_owned(),
        "standard_conforming_strings" => "on".to_owned(),
        "timezone" => "UTC".to_owned(),
        "search_path" => "public, pg_catalog".to_owned(),
        // Takyonic's MVCC engine provides snapshot isolation, which PostgreSQL
        // reports as `repeatable read` via `SHOW transaction_isolation`.
        "transaction_isolation"
        | "transaction_isolation_level"
        | "default_transaction_isolation" => "repeatable read".to_owned(),
        "default_transaction_read_only" => "off".to_owned(),
        "max_identifier_length" => "63".to_owned(),
        "application_name" => "takyonic".to_owned(),
        _ => return None,
    };
    Some(value)
}

/// Value of a zero-argument handshake / session function.
#[must_use]
pub fn system_function(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "version" => SERVER_VERSION.to_owned(),
        "current_database" => "takyonic".to_owned(),
        "current_schema" => "public".to_owned(),
        "current_user" => "postgres".to_owned(),
        other => other.to_owned(),
    }
}

pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        Value::Int64(number) => number.to_string(),
        Value::Float64(number) => number.to_string(),
        Value::Decimal(number) => number.as_f64().to_string(),
        Value::String(text) => text.clone(),
        Value::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Value::Timestamp(timestamp) => timestamp.as_nanos().to_string(),
        Value::RecordId(id) => String::from_utf8_lossy(id.key_bytes()).into_owned(),
        Value::Vector(values) => format!("{values:?}"),
    }
}

/// Applies a PostgreSQL-style `::type` cast to a value.
pub fn apply_cast(value: &Value, type_name: &str) -> Result<Value> {
    match type_name.to_ascii_lowercase().as_str() {
        "text" | "varchar" | "regtype" | "regclass" | "name" | "oid" => {
            Ok(Value::String(value_text(value)))
        }
        "bool" | "boolean" => Ok(Value::Bool(match value {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            Value::Int64(number) => *number != 0,
            Value::Float64(number) => *number != 0.0,
            Value::String(text) => !text.is_empty(),
            _ => true,
        })),
        "int2" | "int4" | "int8" | "smallint" | "integer" | "bigint" => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let number = match value {
                Value::Int64(number) => *number,
                Value::Float64(number) => *number as i64,
                Value::Bool(flag) => i64::from(*flag),
                _ => value_text(value)
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| QueryError::Semantic {
                        message: format!("cannot cast to integer: {value:?}"),
                    })?,
            };
            Ok(Value::Int64(number))
        }
        "float4" | "float8" | "real" | "double precision" | "numeric" | "decimal" => {
            if value.is_null() {
                return Ok(Value::Null);
            }
            let number = match value {
                Value::Float64(number) => *number,
                Value::Int64(number) => *number as f64,
                Value::Bool(flag) => {
                    if *flag {
                        1.0
                    } else {
                        0.0
                    }
                }
                _ => value_text(value)
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| QueryError::Semantic {
                        message: format!("cannot cast to float: {value:?}"),
                    })?,
            };
            Ok(Value::Float64(number))
        }
        "timestamp" | "timestamptz" => match value {
            Value::Timestamp(_) => Ok(value.clone()),
            Value::Int64(nanos) => Ok(Value::Timestamp(Timestamp::from_nanos(*nanos))),
            _ => Err(QueryError::Semantic {
                message: format!("cannot cast to timestamp: {value:?}"),
            }),
        },
        other => Err(QueryError::Semantic {
            message: format!("unknown cast type '{other}'"),
        }),
    }
}

/// Evaluates a resolved expression against one in-memory row.
///
/// Used by hash/nested-loop joins, `DO UPDATE SET`, and `RETURNING` where the
/// row is not backed by a `RecordView`. Two-segment field paths such as
/// `c.relname` or `EXCLUDED.hits` are matched against qualified column names.
/// Resolves a column name against a row's column list.
///
/// Exact (unqualified) names win. Otherwise a single `alias.name` match is
/// accepted; two or more qualified matches are reported as an ambiguous
/// column reference instead of silently choosing the first one.
pub fn resolve_column(columns: &[String], name: &str) -> Result<Option<usize>> {
    if let Some(position) = columns.iter().position(|column| column == name) {
        return Ok(Some(position));
    }
    let suffix = format!(".{name}");
    let mut found = None;
    for (position, column) in columns.iter().enumerate() {
        if column.ends_with(&suffix) {
            if found.is_some() {
                return Err(QueryError::Semantic {
                    message: format!("ambiguous column reference \"{name}\""),
                });
            }
            found = Some(position);
        }
    }
    Ok(found)
}

/// Evaluates a resolved expression against one in-memory row.
pub fn eval_row_expr(expr: &ScalarExpr, columns: &[String], values: &[Value]) -> Result<Value> {
    match expr {
        ScalarExpr::Const(value) => Ok(value.clone()),
        ScalarExpr::Vector(values) => Ok(Value::Vector(values.clone())),
        ScalarExpr::Field(path) => {
            let joined = path.join(".");
            let position = match columns.iter().position(|name| name == &joined) {
                Some(position) => Some(position),
                None => match path.last() {
                    Some(last) => resolve_column(columns, last)?,
                    None => None,
                },
            };
            Ok(position
                .and_then(|index| values.get(index).cloned())
                .unwrap_or(Value::Null))
        }
        ScalarExpr::Unary { op, operand } => {
            let value = eval_row_expr(operand, columns, values)?;
            match op {
                AstUnaryOp::Not => match value {
                    Value::Null => Ok(Value::Null),
                    Value::Bool(value) => Ok(Value::Bool(!value)),
                    _ => Ok(Value::Bool(!crate::vm::truthy_value(&value))),
                },
                AstUnaryOp::Neg => match value {
                    Value::Int64(number) => {
                        Ok(Value::Int64(number.checked_neg().ok_or_else(|| {
                            QueryError::Semantic {
                                message: "integer negation overflow".into(),
                            }
                        })?))
                    }
                    Value::Float64(number) => Ok(Value::Float64(-number)),
                    _ => Err(QueryError::Semantic {
                        message: "unary '-' requires a number".into(),
                    }),
                },
            }
        }
        ScalarExpr::Binary { op, left, right } => {
            let left = eval_row_expr(left, columns, values)?;
            let right = eval_row_expr(right, columns, values)?;
            crate::vm::eval_binary(*op, &left, &right)
        }
        ScalarExpr::Extended(extended) => {
            let (kind, children) = extended.descriptor();
            let mut args = Vec::with_capacity(children.len());
            for child in children {
                args.push(eval_row_expr(child, columns, values)?);
            }
            eval_extended_values(&kind, &args)
        }
        ScalarExpr::Cast { expr, type_name } => {
            apply_cast(&eval_row_expr(expr, columns, values)?, type_name)
        }
        ScalarExpr::SystemFunc(name) => Ok(Value::String(system_function(name))),
        ScalarExpr::TimeBucket { .. }
        | ScalarExpr::Call { .. }
        | ScalarExpr::Window { .. }
        | ScalarExpr::Subquery { .. } => Err(QueryError::Semantic {
            message: "expression is not supported in this row context".into(),
        }),
        ScalarExpr::RecordId { table, key } => {
            let id = table.parse::<u32>().unwrap_or(0);
            Ok(Value::RecordId(RecordId::new(
                TableId::new(id),
                key.as_bytes(),
            )))
        }
    }
}

/// Approximate rows per 4 KiB SSTable block used by cost estimates.
pub const ROWS_PER_BLOCK: f64 = 64.0;
/// Relative weight of one random I/O unit versus one CPU row operation.
pub const IO_WEIGHT: f64 = 10.0;

/// Runtime shape of a Wave 1 extended expression. The compiler evaluates each
/// child into a register in the order returned by [`ExtendedScalar::descriptor`],
/// then passes those values to [`eval_extended_values`].
#[derive(Clone, Debug, PartialEq)]
pub enum ExtendedKind {
    /// `CASE`: optional operand, `arms` condition/value pairs, optional ELSE.
    Case {
        /// Whether the first argument is a simple-CASE operand.
        operand: bool,
        /// Number of `WHEN ... THEN ...` pairs.
        arms: usize,
        /// Whether an ELSE expression is present.
        otherwise: bool,
    },
    /// `COALESCE` with the given arity.
    Coalesce(usize),
    /// `NULLIF` (two arguments).
    NullIf,
    /// `BETWEEN` (three arguments).
    Between {
        /// Negation flag.
        negated: bool,
    },
    /// `IN` (one value followed by list items).
    InList {
        /// Number of arguments including the tested value.
        arity: usize,
        /// Negation flag.
        negated: bool,
    },
    /// `LIKE` / `ILIKE` (value, pattern, optional escape).
    Like {
        /// Whether an ESCAPE argument is present.
        escape: bool,
        /// Negation flag.
        negated: bool,
        /// Case-insensitive flag.
        insensitive: bool,
    },
    /// `IS [NOT] NULL` (one argument).
    IsNull {
        /// Negation flag.
        negated: bool,
    },
    /// Scalar function call.
    Func {
        /// Canonical uppercase function name.
        name: String,
        /// Argument count.
        arity: usize,
    },
}

/// Planner-side representation of the Wave 1 scalar expressions.
#[derive(Clone, Debug, PartialEq)]
pub enum ExtendedScalar {
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`.
    Case {
        /// Optional simple-CASE operand.
        operand: Option<Box<ScalarExpr>>,
        /// `WHEN condition THEN value` pairs.
        arms: Vec<(ScalarExpr, ScalarExpr)>,
        /// Optional `ELSE` expression.
        otherwise: Option<Box<ScalarExpr>>,
    },
    /// `COALESCE(a, b, ...)`.
    Coalesce(Vec<ScalarExpr>),
    /// `NULLIF(a, b)`.
    NullIf {
        /// First argument.
        left: Box<ScalarExpr>,
        /// Second argument.
        right: Box<ScalarExpr>,
    },
    /// `[NOT] BETWEEN low AND high`.
    Between {
        /// Tested value.
        value: Box<ScalarExpr>,
        /// Lower bound.
        low: Box<ScalarExpr>,
        /// Upper bound.
        high: Box<ScalarExpr>,
        /// Negation flag.
        negated: bool,
    },
    /// `[NOT] IN (...)`.
    InList {
        /// Tested value.
        value: Box<ScalarExpr>,
        /// Candidate values.
        items: Vec<ScalarExpr>,
        /// Negation flag.
        negated: bool,
    },
    /// `[NOT] LIKE|ILIKE pattern [ESCAPE char]`.
    Like {
        /// Tested value.
        value: Box<ScalarExpr>,
        /// Pattern.
        pattern: Box<ScalarExpr>,
        /// Optional escape character.
        escape: Option<Box<ScalarExpr>>,
        /// Negation flag.
        negated: bool,
        /// Case-insensitive flag.
        insensitive: bool,
    },
    /// `IS [NOT] NULL`.
    IsNull {
        /// Tested value.
        value: Box<ScalarExpr>,
        /// Negation flag.
        negated: bool,
    },
    /// Scalar function call.
    Func {
        /// Canonical uppercase function name.
        name: String,
        /// Arguments.
        args: Vec<ScalarExpr>,
    },
}

impl ExtendedScalar {
    /// Returns the runtime descriptor and the ordered child expressions.
    #[must_use]
    pub fn descriptor(&self) -> (ExtendedKind, Vec<&ScalarExpr>) {
        match self {
            Self::Case {
                operand,
                arms,
                otherwise,
            } => {
                let mut children = Vec::new();
                if let Some(operand) = operand {
                    children.push(operand.as_ref());
                }
                for (condition, value) in arms {
                    children.push(condition);
                    children.push(value);
                }
                if let Some(otherwise) = otherwise {
                    children.push(otherwise.as_ref());
                }
                (
                    ExtendedKind::Case {
                        operand: operand.is_some(),
                        arms: arms.len(),
                        otherwise: otherwise.is_some(),
                    },
                    children,
                )
            }
            Self::Coalesce(args) => (ExtendedKind::Coalesce(args.len()), args.iter().collect()),
            Self::NullIf { left, right } => {
                (ExtendedKind::NullIf, vec![left.as_ref(), right.as_ref()])
            }
            Self::Between {
                value,
                low,
                high,
                negated,
            } => (
                ExtendedKind::Between { negated: *negated },
                vec![value.as_ref(), low.as_ref(), high.as_ref()],
            ),
            Self::InList {
                value,
                items,
                negated,
            } => {
                let mut children = vec![value.as_ref()];
                children.extend(items.iter());
                (
                    ExtendedKind::InList {
                        arity: children.len(),
                        negated: *negated,
                    },
                    children,
                )
            }
            Self::Like {
                value,
                pattern,
                escape,
                negated,
                insensitive,
            } => {
                let mut children = vec![value.as_ref(), pattern.as_ref()];
                if let Some(escape) = escape {
                    children.push(escape.as_ref());
                }
                (
                    ExtendedKind::Like {
                        escape: escape.is_some(),
                        negated: *negated,
                        insensitive: *insensitive,
                    },
                    children,
                )
            }
            Self::IsNull { value, negated } => (
                ExtendedKind::IsNull { negated: *negated },
                vec![value.as_ref()],
            ),
            Self::Func { name, args } => (
                ExtendedKind::Func {
                    name: name.clone(),
                    arity: args.len(),
                },
                args.iter().collect(),
            ),
        }
    }
}

/// Evaluates an extended expression from its evaluated child values.
pub fn eval_extended_values(kind: &ExtendedKind, args: &[Value]) -> Result<Value> {
    match kind {
        ExtendedKind::Case {
            operand,
            arms,
            otherwise,
        } => {
            let mut index = 0_usize;
            let subject = if *operand {
                let value = args.get(index).ok_or_else(|| QueryError::Internal {
                    message: "missing CASE operand".into(),
                })?;
                index += 1;
                Some(value.clone())
            } else {
                None
            };
            for _ in 0..*arms {
                let condition = args.get(index).ok_or_else(|| QueryError::Internal {
                    message: "missing CASE condition".into(),
                })?;
                index += 1;
                let value = args.get(index).ok_or_else(|| QueryError::Internal {
                    message: "missing CASE result".into(),
                })?;
                index += 1;
                let matched = match &subject {
                    Some(subject) => crate::vm::values_equal(subject, condition),
                    None => matches!(condition, Value::Bool(true)),
                };
                if matched {
                    return Ok(value.clone());
                }
            }
            if *otherwise {
                return Ok(args.get(index).cloned().unwrap_or(Value::Null));
            }
            Ok(Value::Null)
        }
        ExtendedKind::Coalesce(_) => Ok(args
            .iter()
            .find(|value| !value.is_null())
            .cloned()
            .unwrap_or(Value::Null)),
        ExtendedKind::NullIf => {
            let left = args.first().cloned().unwrap_or(Value::Null);
            let right = args.get(1).cloned().unwrap_or(Value::Null);
            if crate::vm::values_equal(&left, &right) {
                Ok(Value::Null)
            } else {
                Ok(left)
            }
        }
        ExtendedKind::Between { negated } => {
            let value = args.first().cloned().unwrap_or(Value::Null);
            let low = args.get(1).cloned().unwrap_or(Value::Null);
            let high = args.get(2).cloned().unwrap_or(Value::Null);
            if value.is_null() || low.is_null() || high.is_null() {
                return Ok(Value::Null);
            }
            let lower = crate::vm::compare_values(&low, &value);
            let upper = crate::vm::compare_values(&value, &high);
            match (lower, upper) {
                (
                    Some(Ordering::Less | Ordering::Equal),
                    Some(Ordering::Less | Ordering::Equal),
                ) => Ok(Value::Bool(!negated)),
                _ => Ok(Value::Bool(*negated)),
            }
        }
        ExtendedKind::InList { arity, negated } => {
            let value = args.first().cloned().unwrap_or(Value::Null);
            if *arity <= 1 {
                return Ok(Value::Bool(*negated));
            }
            let mut saw_null = false;
            for candidate in args.iter().skip(1) {
                if candidate.is_null() {
                    saw_null = true;
                } else if crate::vm::values_equal(&value, candidate) {
                    return Ok(Value::Bool(!negated));
                }
            }
            if value.is_null() || saw_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(*negated))
            }
        }
        ExtendedKind::Like {
            escape,
            negated,
            insensitive,
        } => {
            let value = args.first().cloned().unwrap_or(Value::Null);
            let pattern = args.get(1).cloned().unwrap_or(Value::Null);
            let escape_value = if *escape { args.get(2) } else { None };
            if value.is_null() || pattern.is_null() {
                return Ok(Value::Null);
            }
            let text = match value {
                Value::String(text) => text,
                _ => {
                    return Err(QueryError::Semantic {
                        message: "LIKE requires a string".into(),
                    })
                }
            };
            let pattern = match pattern {
                Value::String(text) => text,
                _ => {
                    return Err(QueryError::Semantic {
                        message: "LIKE requires a string pattern".into(),
                    })
                }
            };
            let escape_char = match escape_value {
                Some(Value::String(text)) => text.chars().next(),
                _ => None,
            };
            let matched = like_match(&text, &pattern, escape_char, *insensitive);
            Ok(Value::Bool(matched != *negated))
        }
        ExtendedKind::IsNull { negated } => {
            let value = args.first().cloned().unwrap_or(Value::Null);
            Ok(Value::Bool(value.is_null() != *negated))
        }
        ExtendedKind::Func { name, .. } => eval_scalar_func(name, args),
    }
}

/// Core SQL scalar functions, implemented in pure `std`.
pub fn eval_scalar_func(name: &str, args: &[Value]) -> Result<Value> {
    let first = args.first().cloned().unwrap_or(Value::Null);
    match name {
        "ABS" => match first {
            Value::Null => Ok(Value::Null),
            Value::Int64(value) => {
                value
                    .checked_abs()
                    .map(Value::Int64)
                    .ok_or_else(|| QueryError::Semantic {
                        message: "ABS overflow".into(),
                    })
            }
            Value::Float64(value) => Ok(Value::Float64(value.abs())),
            Value::Decimal(value) => Ok(Value::Decimal(Decimal::new(
                value.mantissa().abs(),
                value.scale(),
            )?)),
            _ => Err(QueryError::Semantic {
                message: "ABS requires a number".into(),
            }),
        },
        "ROUND" => match first {
            Value::Null => Ok(Value::Null),
            Value::Int64(value) => Ok(Value::Int64(value)),
            Value::Float64(value) => {
                let digits = match args.get(1) {
                    Some(Value::Int64(digits)) => (*digits).clamp(0, 15) as i32,
                    Some(Value::Null) => return Ok(Value::Null),
                    None => 0,
                    _ => {
                        return Err(QueryError::Semantic {
                            message: "ROUND scale must be an integer".into(),
                        })
                    }
                };
                let factor = 10_f64.powi(digits);
                Ok(Value::Float64((value * factor).round() / factor))
            }
            _ => Err(QueryError::Semantic {
                message: "ROUND requires a number".into(),
            }),
        },
        "FLOOR" | "CEIL" | "CEILING" => match first {
            Value::Null => Ok(Value::Null),
            Value::Int64(value) => Ok(Value::Int64(value)),
            Value::Float64(value) => Ok(Value::Float64(if name == "FLOOR" {
                value.floor()
            } else {
                value.ceil()
            })),
            _ => Err(QueryError::Semantic {
                message: "FLOOR/CEIL require a number".into(),
            }),
        },
        "LOWER" | "UPPER" => match first {
            Value::Null => Ok(Value::Null),
            Value::String(text) => Ok(Value::String(if name == "LOWER" {
                text.to_lowercase()
            } else {
                text.to_uppercase()
            })),
            _ => Err(QueryError::Semantic {
                message: "LOWER/UPPER require a string".into(),
            }),
        },
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => match first {
            Value::Null => Ok(Value::Null),
            Value::String(text) => Ok(Value::Int64(text.chars().count() as i64)),
            Value::Bytes(bytes) => Ok(Value::Int64(bytes.len() as i64)),
            _ => Err(QueryError::Semantic {
                message: "LENGTH requires a string".into(),
            }),
        },
        "OCTET_LENGTH" => match first {
            Value::Null => Ok(Value::Null),
            Value::String(text) => Ok(Value::Int64(text.len() as i64)),
            Value::Bytes(bytes) => Ok(Value::Int64(bytes.len() as i64)),
            _ => Err(QueryError::Semantic {
                message: "OCTET_LENGTH requires a string".into(),
            }),
        },
        "TRIM" | "BTRIM" => {
            let (chars, text) = if args.len() >= 2 {
                let text = match args.get(1) {
                    Some(value) => value.clone(),
                    None => Value::Null,
                };
                (Some(args[0].clone()), text)
            } else {
                (None, first)
            };
            match text {
                Value::Null => Ok(Value::Null),
                Value::String(text) => {
                    let set = match chars {
                        Some(Value::String(chars)) => chars,
                        Some(Value::Null) => return Ok(Value::Null),
                        _ => " \t\r\n".to_owned(),
                    };
                    Ok(Value::String(if set == " \t\r\n" {
                        text.trim().to_owned()
                    } else {
                        text.trim_matches(|c| set.contains(c)).to_owned()
                    }))
                }
                _ => Err(QueryError::Semantic {
                    message: "TRIM requires a string".into(),
                }),
            }
        }
        "SUBSTRING" | "SUBSTR" => {
            let text = match first {
                Value::Null => return Ok(Value::Null),
                Value::String(text) => text,
                _ => {
                    return Err(QueryError::Semantic {
                        message: "SUBSTRING requires a string".into(),
                    })
                }
            };
            let start = match args.get(1) {
                Some(Value::Int64(value)) => *value,
                Some(Value::Null) => return Ok(Value::Null),
                _ => {
                    return Err(QueryError::Semantic {
                        message: "SUBSTRING start must be an integer".into(),
                    })
                }
            };
            let chars: Vec<char> = text.chars().collect();
            let from = (start - 1).max(0) as usize;
            if from >= chars.len() {
                return Ok(Value::String(String::new()));
            }
            let to = match args.get(2) {
                Some(Value::Int64(length)) => (from + (*length).max(0) as usize).min(chars.len()),
                Some(Value::Null) => return Ok(Value::Null),
                None => chars.len(),
                _ => {
                    return Err(QueryError::Semantic {
                        message: "SUBSTRING length must be an integer".into(),
                    })
                }
            };
            Ok(Value::String(chars[from..to.max(from)].iter().collect()))
        }
        // PostgreSQL catalog helpers used by ORM reflection. `format_type`
        // resolves a type OID to the canonical SQL name; visibility helpers
        // answer true for the single implicit `public` schema; expression and
        // description helpers return NULL because Takyonic stores neither
        // default-expression text nor catalog comments.
        "FORMAT_TYPE" => {
            let oid = match first {
                Value::Int64(value) => value,
                Value::Null => return Ok(Value::Null),
                _ => {
                    return Err(QueryError::Semantic {
                        message: "format_type requires an OID".into(),
                    })
                }
            };
            let name = match oid {
                16 => "boolean",
                17 => "bytea",
                20 => "bigint",
                21 => "smallint",
                23 => "integer",
                25 => "text",
                1043 => "character varying",
                700 => "real",
                701 => "double precision",
                1114 => "timestamp without time zone",
                1184 => "timestamp with time zone",
                1700 => "numeric",
                2205 => "regclass",
                2206 => "regtype",
                _ => "text",
            };
            Ok(Value::String(name.to_owned()))
        }
        "PG_TABLE_IS_VISIBLE"
        | "PG_TYPE_IS_VISIBLE"
        | "PG_COLLATION_IS_VISIBLE"
        | "PG_INDEX_COLUMN_IS_VISIBLE" => Ok(Value::Bool(true)),
        "PG_GET_EXPR"
        | "PG_GET_CONSTRAINTDEF"
        | "PG_GET_INDEXDEF"
        | "PG_GET_VIEWDEF"
        | "PG_GET_SERIAL_SEQUENCE"
        | "COL_DESCRIPTION"
        | "OBJ_DESCRIPTION"
        | "JSON_BUILD_OBJECT"
        | "MIN"
        | "MAX"
        | "BOOL_AND" => Ok(Value::Null),
        // `unnest(indkey)` and `generate_subscripts(...)` feed SQLAlchemy's
        // index-column reflection subqueries; expose the first key position.
        "UNNEST" => Ok(match first {
            Value::String(text) => text
                .split_whitespace()
                .next()
                .and_then(|item| item.parse::<i64>().ok())
                .map(Value::Int64)
                .unwrap_or(Value::Null),
            other => other,
        }),
        "GREATEST" | "LEAST" => eval_greatest_least(name, args),
        "CONCAT" | "CONCAT_WS" | "REPLACE" | "LEFT" | "RIGHT" | "LPAD" | "RPAD" | "LTRIM"
        | "RTRIM" | "STRPOS" | "REVERSE" | "REPEAT" | "INITCAP" | "SPLIT_PART" => {
            eval_string_func(name, args)
        }
        "MOD" | "DIV" | "POWER" | "POW" | "SQRT" | "CBRT" | "SIGN" | "TRUNC" | "LN" | "LOG"
        | "LOG10" | "EXP" | "PI" | "DEGREES" | "RADIANS" | "SIN" | "COS" | "TAN" | "ASIN"
        | "ACOS" | "ATAN" | "ATAN2" => eval_math_func(name, args),
        "GENERATE_SUBSCRIPTS" => Ok(Value::Int64(1)),
        "CURRENT_SETTING" => Ok(Value::String(match first {
            Value::String(name) if name.eq_ignore_ascii_case("standard_conforming_strings") => {
                "on".to_owned()
            }
            Value::String(name) => name.clone(),
            _ => String::new(),
        })),
        // SQLAlchemy consumes `array_agg` as an iterable; an empty text value
        // gives it a zero-length sequence for Takyonic's implicit indexes.
        "ARRAY_AGG" => Ok(Value::String(String::new())),
        _ => Err(QueryError::Semantic {
            message: format!("unknown scalar function {name}"),
        }),
    }
}

/// PostgreSQL `GREATEST` / `LEAST`: skip `NULL` arguments and return `NULL`
/// when every argument is `NULL`. Remaining values must be comparable.
fn eval_greatest_least(name: &str, args: &[Value]) -> Result<Value> {
    if args.is_empty() {
        return Err(QueryError::Semantic {
            message: format!("{name} requires at least one argument"),
        });
    }
    let pick_greater = name == "GREATEST";
    let mut best: Option<&Value> = None;
    for arg in args {
        if matches!(arg, Value::Null) {
            continue;
        }
        match best {
            None => best = Some(arg),
            Some(current) => {
                let order = crate::vm::compare_values(arg, current).ok_or_else(|| {
                    QueryError::Semantic {
                        message: format!("{name} arguments are not comparable"),
                    }
                })?;
                let take = if pick_greater {
                    order == Ordering::Greater
                } else {
                    order == Ordering::Less
                };
                if take {
                    best = Some(arg);
                }
            }
        }
    }
    Ok(match best {
        Some(value) => value.clone(),
        None => Value::Null,
    })
}

/// Upper bound on strings produced by padding or repetition, so a hostile
/// length cannot allocate unbounded memory.
const MAX_STRING_FUNC_CHARS: usize = 1_048_576;

/// PostgreSQL string functions implemented in pure `std`.
fn eval_string_func(name: &str, args: &[Value]) -> Result<Value> {
    match name {
        "CONCAT" => eval_concat(args),
        "CONCAT_WS" => eval_concat_ws(args),
        "REPLACE" => eval_replace(args),
        "LEFT" | "RIGHT" => eval_left_right(name, args),
        "LPAD" | "RPAD" => eval_pad(name, args),
        "LTRIM" | "RTRIM" => eval_side_trim(name, args),
        "STRPOS" => eval_strpos(args),
        "REVERSE" => eval_reverse(args),
        "REPEAT" => eval_repeat(args),
        "INITCAP" => eval_initcap(args),
        "SPLIT_PART" => eval_split_part(args),
        _ => Err(QueryError::Semantic {
            message: format!("unknown scalar function {name}"),
        }),
    }
}

fn concat_text(value: &Value) -> Option<String> {
    if value.is_null() {
        None
    } else {
        Some(value_text(value))
    }
}

fn require_text_arg(name: &str, value: &Value) -> Result<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        _ => Err(QueryError::Semantic {
            message: format!("{name} requires a string"),
        }),
    }
}

fn require_int_arg(name: &str, value: &Value) -> Result<Option<i64>> {
    match value {
        Value::Null => Ok(None),
        Value::Int64(number) => Ok(Some(*number)),
        _ => Err(QueryError::Semantic {
            message: format!("{name} requires an integer"),
        }),
    }
}

fn require_arity(name: &str, args: &[Value], min: usize, max: usize) -> Result<()> {
    if args.len() < min || args.len() > max {
        return Err(QueryError::Semantic {
            message: format!("{name} expected {min} to {max} arguments"),
        });
    }
    Ok(())
}

fn eval_concat(args: &[Value]) -> Result<Value> {
    let mut out = String::new();
    for arg in args {
        if let Some(text) = concat_text(arg) {
            out.push_str(&text);
        }
    }
    Ok(Value::String(out))
}

fn eval_concat_ws(args: &[Value]) -> Result<Value> {
    if args.is_empty() {
        return Err(QueryError::Semantic {
            message: "CONCAT_WS requires a separator".into(),
        });
    }
    let Some(separator) = concat_text(&args[0]) else {
        return Ok(Value::Null);
    };
    let mut parts = Vec::new();
    for arg in &args[1..] {
        if let Some(text) = concat_text(arg) {
            parts.push(text);
        }
    }
    Ok(Value::String(parts.join(&separator)))
}

fn eval_replace(args: &[Value]) -> Result<Value> {
    require_arity("REPLACE", args, 3, 3)?;
    let Some(text) = require_text_arg("REPLACE", &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(from) = require_text_arg("REPLACE", &args[1])? else {
        return Ok(Value::Null);
    };
    let Some(to) = require_text_arg("REPLACE", &args[2])? else {
        return Ok(Value::Null);
    };
    if from.is_empty() {
        return Ok(Value::String(text));
    }
    Ok(Value::String(text.replace(&from, &to)))
}

fn eval_left_right(name: &str, args: &[Value]) -> Result<Value> {
    require_arity(name, args, 2, 2)?;
    let Some(text) = require_text_arg(name, &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(count) = require_int_arg(name, &args[1])? else {
        return Ok(Value::Null);
    };
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let slice = if name == "LEFT" {
        let taken = if count >= 0 {
            usize::try_from(count).unwrap_or(usize::MAX).min(len)
        } else {
            let drop = count.checked_neg().and_then(|n| usize::try_from(n).ok());
            match drop {
                Some(drop) => len.saturating_sub(drop),
                None => 0,
            }
        };
        &chars[..taken]
    } else if count >= 0 {
        let taken = usize::try_from(count).unwrap_or(usize::MAX).min(len);
        &chars[len.saturating_sub(taken)..]
    } else {
        let skip = count
            .checked_neg()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(len);
        &chars[skip.min(len)..]
    };
    Ok(Value::String(slice.iter().collect()))
}

fn eval_pad(name: &str, args: &[Value]) -> Result<Value> {
    require_arity(name, args, 2, 3)?;
    let Some(text) = require_text_arg(name, &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(length) = require_int_arg(name, &args[1])? else {
        return Ok(Value::Null);
    };
    let fill = match args.get(2) {
        Some(value) => match require_text_arg(name, value)? {
            Some(fill) => fill,
            None => return Ok(Value::Null),
        },
        None => " ".to_owned(),
    };
    if length <= 0 {
        return Ok(Value::String(String::new()));
    }
    let target = length as usize;
    if target > MAX_STRING_FUNC_CHARS {
        return Err(QueryError::Semantic {
            message: format!("{name} length exceeds {MAX_STRING_FUNC_CHARS}"),
        });
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() >= target {
        return Ok(Value::String(chars[..target].iter().collect()));
    }
    if fill.is_empty() {
        return Ok(Value::String(text));
    }
    let fill_chars: Vec<char> = fill.chars().collect();
    let mut pad = String::new();
    let mut padded_len = chars.len();
    let mut index = 0;
    while padded_len < target {
        pad.push(fill_chars[index % fill_chars.len()]);
        padded_len += 1;
        index += 1;
    }
    let padded = if name == "LPAD" {
        format!("{pad}{text}")
    } else {
        format!("{text}{pad}")
    };
    Ok(Value::String(padded))
}

fn eval_side_trim(name: &str, args: &[Value]) -> Result<Value> {
    require_arity(name, args, 1, 2)?;
    let Some(text) = require_text_arg(name, &args[0])? else {
        return Ok(Value::Null);
    };
    let set = match args.get(1) {
        Some(value) => match require_text_arg(name, value)? {
            Some(chars) => chars,
            None => return Ok(Value::Null),
        },
        None => " \t\r\n".to_owned(),
    };
    let trimmed = if set == " \t\r\n" {
        if name == "LTRIM" {
            text.trim_start().to_owned()
        } else {
            text.trim_end().to_owned()
        }
    } else if name == "LTRIM" {
        text.trim_start_matches(|c| set.contains(c)).to_owned()
    } else {
        text.trim_end_matches(|c| set.contains(c)).to_owned()
    };
    Ok(Value::String(trimmed))
}

fn eval_strpos(args: &[Value]) -> Result<Value> {
    require_arity("STRPOS", args, 2, 2)?;
    let Some(haystack) = require_text_arg("STRPOS", &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(needle) = require_text_arg("STRPOS", &args[1])? else {
        return Ok(Value::Null);
    };
    if needle.is_empty() {
        return Ok(Value::Int64(1));
    }
    let mut position = 0_i64;
    for (index, (byte, _)) in haystack.char_indices().enumerate() {
        if haystack[byte..].starts_with(&needle) {
            position = (index as i64) + 1;
            break;
        }
    }
    Ok(Value::Int64(position))
}

fn eval_reverse(args: &[Value]) -> Result<Value> {
    require_arity("REVERSE", args, 1, 1)?;
    let Some(text) = require_text_arg("REVERSE", &args[0])? else {
        return Ok(Value::Null);
    };
    Ok(Value::String(text.chars().rev().collect()))
}

fn eval_repeat(args: &[Value]) -> Result<Value> {
    require_arity("REPEAT", args, 2, 2)?;
    let Some(text) = require_text_arg("REPEAT", &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(count) = require_int_arg("REPEAT", &args[1])? else {
        return Ok(Value::Null);
    };
    if count <= 0 {
        return Ok(Value::String(String::new()));
    }
    let chars = text.chars().count();
    let total = chars.saturating_mul(count as usize);
    if total > MAX_STRING_FUNC_CHARS {
        return Err(QueryError::Semantic {
            message: format!("REPEAT length exceeds {MAX_STRING_FUNC_CHARS}"),
        });
    }
    Ok(Value::String(text.repeat(count as usize)))
}

fn eval_initcap(args: &[Value]) -> Result<Value> {
    require_arity("INITCAP", args, 1, 1)?;
    let Some(text) = require_text_arg("INITCAP", &args[0])? else {
        return Ok(Value::Null);
    };
    let mut out = String::new();
    let mut start_word = true;
    for character in text.chars() {
        if character.is_alphanumeric() {
            if start_word {
                out.extend(character.to_uppercase());
                start_word = false;
            } else {
                out.extend(character.to_lowercase());
            }
        } else {
            out.push(character);
            start_word = true;
        }
    }
    Ok(Value::String(out))
}

fn eval_split_part(args: &[Value]) -> Result<Value> {
    require_arity("SPLIT_PART", args, 3, 3)?;
    let Some(text) = require_text_arg("SPLIT_PART", &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(delimiter) = require_text_arg("SPLIT_PART", &args[1])? else {
        return Ok(Value::Null);
    };
    let Some(field) = require_int_arg("SPLIT_PART", &args[2])? else {
        return Ok(Value::Null);
    };
    if field == 0 {
        return Err(QueryError::Semantic {
            message: "SPLIT_PART field must not be zero".into(),
        });
    }
    if delimiter.is_empty() {
        return Ok(Value::String(if field == 1 || field == -1 {
            text
        } else {
            String::new()
        }));
    }
    let parts: Vec<&str> = text.split(&delimiter).collect();
    let index = if field > 0 {
        field - 1
    } else {
        parts.len() as i64 + field
    };
    let value = if index < 0 || index >= parts.len() as i64 {
        String::new()
    } else {
        parts[index as usize].to_owned()
    };
    Ok(Value::String(value))
}

/// PostgreSQL mathematical functions implemented in pure `std`.
fn eval_math_func(name: &str, args: &[Value]) -> Result<Value> {
    match name {
        "PI" => {
            require_arity("PI", args, 0, 0)?;
            Ok(Value::Float64(std::f64::consts::PI))
        }
        "MOD" => eval_mod(args),
        "DIV" => eval_div(args),
        "POWER" | "POW" => eval_power(name, args),
        "SQRT" => eval_unary_math(name, args, |value| {
            if value < 0.0 {
                Err(domain_error(
                    "SQRT",
                    "cannot take square root of a negative number",
                ))
            } else {
                Ok(value.sqrt())
            }
        }),
        "CBRT" => eval_unary_math(name, args, |value| Ok(value.cbrt())),
        "SIGN" => eval_sign(args),
        "TRUNC" => eval_trunc(args),
        "LN" => eval_unary_math(name, args, |value| {
            if value <= 0.0 {
                Err(domain_error(
                    "LN",
                    "cannot take logarithm of zero or a negative number",
                ))
            } else {
                Ok(value.ln())
            }
        }),
        "LOG10" => eval_unary_math(name, args, |value| {
            if value <= 0.0 {
                Err(domain_error(
                    "LOG10",
                    "cannot take logarithm of zero or a negative number",
                ))
            } else {
                Ok(value.log10())
            }
        }),
        "LOG" => eval_log(args),
        "EXP" => eval_unary_math(name, args, |value| Ok(value.exp())),
        "DEGREES" => eval_unary_math(name, args, |value| Ok(value.to_degrees())),
        "RADIANS" => eval_unary_math(name, args, |value| Ok(value.to_radians())),
        "SIN" => eval_unary_math(name, args, |value| Ok(value.sin())),
        "COS" => eval_unary_math(name, args, |value| Ok(value.cos())),
        "TAN" => eval_unary_math(name, args, |value| Ok(value.tan())),
        "ASIN" => eval_unary_math(name, args, |value| {
            if !(-1.0..=1.0).contains(&value) {
                Err(domain_error("ASIN", "input is out of range"))
            } else {
                Ok(value.asin())
            }
        }),
        "ACOS" => eval_unary_math(name, args, |value| {
            if !(-1.0..=1.0).contains(&value) {
                Err(domain_error("ACOS", "input is out of range"))
            } else {
                Ok(value.acos())
            }
        }),
        "ATAN" => eval_unary_math(name, args, |value| Ok(value.atan())),
        "ATAN2" => eval_atan2(args),
        _ => Err(QueryError::Semantic {
            message: format!("unknown scalar function {name}"),
        }),
    }
}

fn domain_error(name: &str, detail: &str) -> QueryError {
    QueryError::Semantic {
        message: format!("{name}: {detail}"),
    }
}

fn math_arg(name: &str, value: &Value) -> Result<Option<f64>> {
    match value {
        Value::Null => Ok(None),
        Value::Int64(number) => Ok(Some(*number as f64)),
        Value::Float64(number) => Ok(Some(*number)),
        Value::Decimal(number) => Ok(Some(number.as_f64())),
        _ => Err(QueryError::Semantic {
            message: format!("{name} requires a number"),
        }),
    }
}

fn finite_float(name: &str, value: f64) -> Result<Value> {
    if value.is_finite() {
        Ok(Value::Float64(value))
    } else {
        Err(QueryError::Semantic {
            message: format!("{name} result is out of range"),
        })
    }
}

fn eval_unary_math(
    name: &str,
    args: &[Value],
    op: impl FnOnce(f64) -> std::result::Result<f64, QueryError>,
) -> Result<Value> {
    require_arity(name, args, 1, 1)?;
    let Some(value) = math_arg(name, &args[0])? else {
        return Ok(Value::Null);
    };
    finite_float(name, op(value)?)
}

fn eval_mod(args: &[Value]) -> Result<Value> {
    require_arity("MOD", args, 2, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    match (&args[0], &args[1]) {
        (Value::Int64(left), Value::Int64(right)) => {
            if *right == 0 {
                return Err(QueryError::Semantic {
                    message: "modulo by zero".into(),
                });
            }
            left.checked_rem(*right)
                .map(Value::Int64)
                .ok_or_else(|| QueryError::Semantic {
                    message: "integer arithmetic overflow".into(),
                })
        }
        _ => {
            let Some(left) = math_arg("MOD", &args[0])? else {
                return Ok(Value::Null);
            };
            let Some(right) = math_arg("MOD", &args[1])? else {
                return Ok(Value::Null);
            };
            if right == 0.0 {
                return Err(QueryError::Semantic {
                    message: "modulo by zero".into(),
                });
            }
            finite_float("MOD", left % right)
        }
    }
}

fn eval_div(args: &[Value]) -> Result<Value> {
    require_arity("DIV", args, 2, 2)?;
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    match (&args[0], &args[1]) {
        (Value::Int64(left), Value::Int64(right)) => {
            if *right == 0 {
                return Err(QueryError::Semantic {
                    message: "division by zero".into(),
                });
            }
            left.checked_div(*right)
                .map(Value::Int64)
                .ok_or_else(|| QueryError::Semantic {
                    message: "integer arithmetic overflow".into(),
                })
        }
        _ => {
            let Some(left) = math_arg("DIV", &args[0])? else {
                return Ok(Value::Null);
            };
            let Some(right) = math_arg("DIV", &args[1])? else {
                return Ok(Value::Null);
            };
            if right == 0.0 {
                return Err(QueryError::Semantic {
                    message: "division by zero".into(),
                });
            }
            finite_float("DIV", (left / right).trunc())
        }
    }
}

fn eval_power(name: &str, args: &[Value]) -> Result<Value> {
    require_arity(name, args, 2, 2)?;
    let Some(base) = math_arg(name, &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(exponent) = math_arg(name, &args[1])? else {
        return Ok(Value::Null);
    };
    if base < 0.0 && exponent.fract() != 0.0 {
        return Err(domain_error(
            name,
            "a negative base cannot be raised to a non-integer power",
        ));
    }
    finite_float(name, base.powf(exponent))
}

fn eval_sign(args: &[Value]) -> Result<Value> {
    require_arity("SIGN", args, 1, 1)?;
    match &args[0] {
        Value::Null => Ok(Value::Null),
        Value::Int64(value) => Ok(Value::Int64(value.signum())),
        Value::Float64(value) => Ok(Value::Float64(sql_sign(*value))),
        Value::Decimal(value) => Ok(Value::Float64(sql_sign(value.as_f64()))),
        _ => Err(QueryError::Semantic {
            message: "SIGN requires a number".into(),
        }),
    }
}

fn sql_sign(value: f64) -> f64 {
    if value.is_nan() {
        value
    } else if value > 0.0 {
        1.0
    } else if value < 0.0 {
        -1.0
    } else {
        0.0
    }
}

fn eval_trunc(args: &[Value]) -> Result<Value> {
    require_arity("TRUNC", args, 1, 2)?;
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let digits = match args.get(1) {
        None => 0,
        Some(Value::Null) => return Ok(Value::Null),
        Some(Value::Int64(digits)) => *digits,
        Some(_) => {
            return Err(QueryError::Semantic {
                message: "TRUNC scale must be an integer".into(),
            })
        }
    };
    match &args[0] {
        Value::Int64(value) if digits >= 0 => Ok(Value::Int64(*value)),
        Value::Int64(value) => {
            let truncated = trunc_to_digits(*value as f64, digits);
            if truncated >= i64::MIN as f64 && truncated <= i64::MAX as f64 {
                Ok(Value::Int64(truncated as i64))
            } else {
                finite_float("TRUNC", truncated)
            }
        }
        other => {
            let Some(value) = math_arg("TRUNC", other)? else {
                return Ok(Value::Null);
            };
            finite_float("TRUNC", trunc_to_digits(value, digits))
        }
    }
}

fn trunc_to_digits(value: f64, digits: i64) -> f64 {
    let digits = digits.clamp(-15, 15) as i32;
    if digits >= 0 {
        let factor = 10_f64.powi(digits);
        (value * factor).trunc() / factor
    } else {
        let factor = 10_f64.powi(-digits);
        (value / factor).trunc() * factor
    }
}

fn eval_log(args: &[Value]) -> Result<Value> {
    require_arity("LOG", args, 1, 2)?;
    if args.len() == 1 {
        return eval_unary_math("LOG", args, |value| {
            if value <= 0.0 {
                Err(domain_error(
                    "LOG",
                    "cannot take logarithm of zero or a negative number",
                ))
            } else {
                Ok(value.log10())
            }
        });
    }
    let Some(base) = math_arg("LOG", &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(value) = math_arg("LOG", &args[1])? else {
        return Ok(Value::Null);
    };
    if base <= 0.0 || base == 1.0 {
        return Err(domain_error("LOG", "base must be positive and not 1"));
    }
    if value <= 0.0 {
        return Err(domain_error(
            "LOG",
            "cannot take logarithm of zero or a negative number",
        ));
    }
    finite_float("LOG", value.log(base))
}

fn eval_atan2(args: &[Value]) -> Result<Value> {
    require_arity("ATAN2", args, 2, 2)?;
    let Some(y) = math_arg("ATAN2", &args[0])? else {
        return Ok(Value::Null);
    };
    let Some(x) = math_arg("ATAN2", &args[1])? else {
        return Ok(Value::Null);
    };
    finite_float("ATAN2", y.atan2(x))
}

/// SQL `LIKE` wildcard matcher (`%` any run, `_` one character) with an
/// optional escape character and case-insensitive comparison.
fn like_match(text: &str, pattern: &str, escape: Option<char>, insensitive: bool) -> bool {
    let haystack: Vec<char> = if insensitive {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let mut needle = Vec::new();
    let mut chars = pattern.chars().peekable();
    while let Some(character) = chars.next() {
        if Some(character) == escape && chars.peek().is_some() {
            let escaped = chars.next().unwrap_or(character);
            needle.push(Matcher::Literal(if insensitive {
                escaped.to_lowercase().next().unwrap_or(escaped)
            } else {
                escaped
            }));
        } else if character == '%' {
            needle.push(Matcher::Any);
        } else if character == '_' {
            needle.push(Matcher::One);
        } else {
            needle.push(Matcher::Literal(if insensitive {
                character.to_lowercase().next().unwrap_or(character)
            } else {
                character
            }));
        }
    }
    like_matches_at(&haystack, &needle, 0, 0)
}

#[derive(Copy, Clone)]
enum Matcher {
    Literal(char),
    One,
    Any,
}

fn like_matches_at(text: &[char], pattern: &[Matcher], t: usize, p: usize) -> bool {
    if p == pattern.len() {
        return t == text.len();
    }
    match pattern[p] {
        Matcher::Any => {
            for skip in t..=text.len() {
                if like_matches_at(text, pattern, skip, p + 1) {
                    return true;
                }
            }
            false
        }
        Matcher::One => t < text.len() && like_matches_at(text, pattern, t + 1, p + 1),
        Matcher::Literal(character) => {
            t < text.len() && text[t] == character && like_matches_at(text, pattern, t + 1, p + 1)
        }
    }
}

/// Owned scalar expression used by the planner, bytecode compiler, and VM.
#[derive(Clone, Debug, PartialEq)]
pub enum ScalarExpr {
    /// Constant literal.
    Const(Value),
    /// Direct record literal (`users:alice`).
    RecordId {
        /// Table name.
        table: String,
        /// Record key.
        key: String,
    },
    /// Vector literal.
    Vector(Vec<f32>),
    /// Field path such as `author.name`.
    Field(Vec<String>),
    /// Unary operation.
    Unary {
        /// Operator.
        op: AstUnaryOp,
        /// Operand.
        operand: Box<ScalarExpr>,
    },
    /// Binary operation.
    Binary {
        /// Operator.
        op: AstBinaryOp,
        /// Left operand.
        left: Box<ScalarExpr>,
        /// Right operand.
        right: Box<ScalarExpr>,
    },
    /// Aggregate call.
    Call {
        /// Aggregate function.
        func: AggFunc,
        /// Argument.
        arg: Box<ScalarExpr>,
    },
    /// Exact integer time-bucket alignment.
    TimeBucket {
        /// Bucket width in nanoseconds.
        width: Box<ScalarExpr>,
        /// Timestamp expression.
        ts: Box<ScalarExpr>,
        /// Optional alignment origin.
        origin: Option<Box<ScalarExpr>>,
    },
    /// PostgreSQL-style postfix cast.
    Cast {
        /// Expression being cast.
        expr: Box<ScalarExpr>,
        /// Target type name.
        type_name: String,
    },
    /// Wave 1 PostgreSQL scalar expression.
    Extended(Box<ExtendedScalar>),
    /// A parenthesized `SELECT` used as a scalar, `EXISTS`, or `IN` operand.
    Subquery {
        /// Planned inner query.
        plan: Box<PhysicalPlan>,
        /// Usage kind.
        kind: SubqueryKind,
        /// Left operand for `IN (SELECT ...)`.
        value: Option<Box<ScalarExpr>>,
        /// Alias of the enclosing relation for correlated references.
        outer_alias: Option<String>,
    },
    /// Zero-argument handshake / session function.
    SystemFunc(String),
    /// Analytic window function.
    Window {
        /// Window function.
        func: WindowFunc,
        /// Aggregate argument (none for ranking functions).
        arg: Option<Box<ScalarExpr>>,
        /// Partition expressions.
        partition_by: Vec<ScalarExpr>,
        /// Ordered expressions with descending flag and NULL placement.
        order_by: Vec<(ScalarExpr, bool, Option<bool>)>,
        /// Optional explicit frame.
        frame: Option<WindowFrame>,
        /// Output column name.
        alias: String,
    },
}

impl ScalarExpr {
    /// Constant-only evaluation used for INSERT values and scan bounds.
    pub fn eval_const(&self) -> Result<Value> {
        match self {
            Self::Const(value) => Ok(value.clone()),
            Self::Vector(values) => Ok(Value::Vector(values.clone())),
            Self::RecordId { table, key } => {
                let id = table.parse::<u32>().unwrap_or(0);
                Ok(Value::RecordId(RecordId::new(
                    TableId::new(id),
                    key.as_bytes(),
                )))
            }
            Self::Unary { op, operand } => {
                let value = operand.eval_const()?;
                match op {
                    AstUnaryOp::Not => match value {
                        Value::Null => Ok(Value::Null),
                        Value::Bool(value) => Ok(Value::Bool(!value)),
                        _ => Ok(Value::Bool(!crate::vm::truthy_value(&value))),
                    },
                    AstUnaryOp::Neg => match value {
                        Value::Int64(value) => {
                            value.checked_neg().map(Value::Int64).ok_or_else(|| {
                                QueryError::Semantic {
                                    message: "integer negation overflow".to_owned(),
                                }
                            })
                        }
                        Value::Float64(value) => Ok(Value::Float64(-value)),
                        _ => Err(QueryError::Semantic {
                            message: "unary '-' requires a numeric operand".to_owned(),
                        }),
                    },
                }
            }
            Self::Binary { op, left, right } => {
                let left = left.eval_const()?;
                let right = right.eval_const()?;
                crate::vm::eval_binary(*op, &left, &right)
            }
            Self::Extended(extended) => {
                let (kind, children) = extended.descriptor();
                let mut args = Vec::with_capacity(children.len());
                for child in children {
                    args.push(child.eval_const()?);
                }
                eval_extended_values(&kind, &args)
            }
            Self::TimeBucket { width, ts, origin } => {
                let width_ns = match width.eval_const()? {
                    Value::Int64(value) if value > 0 => value,
                    Value::String(text) => parse_interval(&text)?,
                    _ => {
                        return Err(QueryError::Semantic {
                            message: "TIME_BUCKET width must be a positive integer".to_owned(),
                        })
                    }
                };
                let base = match origin
                    .as_ref()
                    .map(|value| value.eval_const())
                    .transpose()?
                {
                    Some(Value::Timestamp(value)) => value.as_nanos(),
                    Some(Value::Int64(value)) => value,
                    None => 0,
                    _ => {
                        return Err(QueryError::Semantic {
                            message: "TIME_BUCKET origin must be a timestamp".to_owned(),
                        })
                    }
                };
                let ts_ns = match ts.eval_const()? {
                    Value::Timestamp(value) => value.as_nanos(),
                    Value::Int64(value) => value,
                    _ => {
                        return Err(QueryError::Semantic {
                            message: "TIME_BUCKET requires a timestamp argument".to_owned(),
                        })
                    }
                };
                Ok(Value::Timestamp(Timestamp::from_nanos(
                    base + (ts_ns - base).div_euclid(width_ns) * width_ns,
                )))
            }
            Self::Cast { expr, type_name } => apply_cast(&expr.eval_const()?, type_name),
            Self::SystemFunc(name) => Ok(Value::String(system_function(name))),
            Self::Window { .. } | Self::Call { .. } | Self::Subquery { .. } | Self::Field(_) => {
                Err(QueryError::Semantic {
                    message: "expression is not a compile-time constant".to_owned(),
                })
            }
        }
    }
}

/// Projection item in a physical plan.
#[derive(Clone, Debug, PartialEq)]
pub struct Projection {
    /// Expression (`None` denotes `*`).
    pub expr: Option<ScalarExpr>,
    /// Optional output alias.
    pub alias: Option<String>,
}

/// Assignment in an `UPDATE`.
#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    /// Target field.
    pub field: String,
    /// Value expression.
    pub value: ScalarExpr,
}

/// One step of a graph traversal plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphTraversalStep {
    /// Edge label.
    pub label: String,
    /// Follow incoming edges when true.
    pub reverse: bool,
    /// Optional target table name.
    pub target: Option<String>,
}

/// Physical scan strategy chosen by the optimiser.
#[derive(Clone, Debug, PartialEq)]
pub enum ScanPlan {
    /// Join of two scans, materialised into one row stream with qualified columns.
    Join {
        /// Left input scan.
        left: Box<ScanPlan>,
        /// Right input scan.
        right: Box<ScanPlan>,
        /// Join operator.
        kind: JoinKind,
        /// `ON` predicate over qualified column names.
        on: Box<ScalarExpr>,
        /// Left alias / table name.
        left_alias: String,
        /// Right alias / table name.
        right_alias: String,
        /// Output column names (qualified where ambiguous).
        columns: Vec<String>,
    },
    /// Common table expression reference resolved at execution time.
    Cte {
        /// CTE name.
        name: String,
    },
    /// Pre-materialised virtual system-catalog rows (never persisted).
    VirtualRows {
        /// Column names in row order.
        columns: Vec<String>,
        /// Materialised rows.
        rows: Vec<Vec<Value>>,
    },
    /// Derived table `(SELECT ...)` materialised at execution time.
    Subquery {
        /// Inner query plan.
        plan: Box<PhysicalPlan>,
        /// Relation alias used to qualify columns.
        alias: String,
        /// Output column names of the derived table.
        columns: Vec<String>,
    },
    /// Direct `table:id` lookup (one storage point lookup).
    PointGet {
        /// Encoded record key.
        key: Vec<u8>,
    },
    /// Deterministic-prefix scan (e.g. table prefix or graph edge prefix).
    PrefixScan {
        /// Key prefix.
        prefix: Vec<u8>,
    },
    /// Bounded key range scan using SSTable zone-map pruning.
    BoundedRangeScan {
        /// Inclusive lower key bound.
        start: Vec<u8>,
        /// Exclusive upper key bound.
        end: Vec<u8>,
    },
    /// Graph link traversal following a path of edge steps.
    LinkTraversal {
        /// Source record key.
        source_key: Vec<u8>,
        /// Alternating edge type / target table steps.
        path: Vec<String>,
    },
    /// Full table scan with the table-id key prefix.
    FullTableScan {
        /// Table-id key prefix.
        prefix: Vec<u8>,
    },
    /// Direct index lookup enforcing UNIQUE semantics.
    UniqueIndexGet {
        /// Index name.
        index_name: String,
        /// Encoded tuple values.
        tuple: Vec<Value>,
    },
    /// Ordered secondary/composite index scan.
    SecondaryIndexScan {
        /// Index name.
        index_name: String,
        /// Inclusive lower tuple bound.
        low: Option<Vec<Value>>,
        /// Upper tuple bound.
        high: Option<Vec<Value>>,
        /// Whether `high` is inclusive.
        include_high: bool,
    },
    /// Covering secondary scan: projected/filtered fields come from the index
    /// tuple and the encoded `RecordId`, with no primary row lookup.
    IndexOnlyScan {
        /// Index name.
        index_name: String,
        /// Inclusive lower tuple bound.
        low: Option<Vec<Value>>,
        /// Upper tuple bound.
        high: Option<Vec<Value>>,
        /// Whether `high` is inclusive.
        include_high: bool,
        /// Fields to materialise from the index tuple / RecordId.
        fields: Vec<String>,
    },
    /// Graph traversal using bidirectional adjacency keys.
    GraphEdgeTraversal {
        /// Source record key.
        source_key: Vec<u8>,
        /// Traversal steps.
        steps: Vec<GraphTraversalStep>,
        /// Fields to decode on the final hop without a full-row clone.
        fields: Vec<String>,
    },
    /// Full-text BM25 top-k scan.
    FtsBm25Scan {
        /// Index name.
        index_name: String,
        /// Search query.
        query: String,
        /// Result limit.
        k: usize,
        /// Table id.
        table_id: TableId,
        /// Fields to decode from each hit via zero-copy lookups.
        fields: Vec<String>,
    },
    /// HNSW approximate nearest-neighbour scan with scalar pre-filtering.
    HnswVectorSearch {
        /// Index name.
        index_name: String,
        /// Query vector.
        query: Vec<f32>,
        /// Result limit.
        k: usize,
        /// Table id.
        table_id: TableId,
        /// Expected vector dimensions.
        dims: usize,
        /// Distance metric.
        metric: DistanceMetric,
        /// Optional scalar pre-filter field.
        filter_field: Option<String>,
        /// Optional scalar pre-filter value.
        filter_value: Option<Value>,
    },
}

impl ScanPlan {
    /// Stable name used by `EXPLAIN`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Join { .. } => "HashJoin",
            Self::Cte { .. } => "Cte",
            Self::VirtualRows { .. } => "VirtualRows",
            Self::Subquery { .. } => "DerivedTable",
            Self::PointGet { .. } => "PointGet",
            Self::PrefixScan { .. } => "PrefixScan",
            Self::BoundedRangeScan { .. } => "BoundedRangeScan",
            Self::LinkTraversal { .. } => "LinkTraversal",
            Self::FullTableScan { .. } => "FullTableScan",
            Self::UniqueIndexGet { .. } => "UniqueIndexGet",
            Self::SecondaryIndexScan { .. } => "SecondaryIndexScan",
            Self::IndexOnlyScan { .. } => "IndexOnlyScan",
            Self::GraphEdgeTraversal { .. } => "GraphEdgeTraversal",
            Self::FtsBm25Scan { .. } => "FtsBm25Scan",
            Self::HnswVectorSearch { .. } => "HnswVectorSearch",
        }
    }
}

/// Estimated resource usage of a physical plan.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PlanCost {
    /// Estimated random/read I/O units.
    pub io_cost: f64,
    /// Estimated CPU row operations.
    pub cpu_cost: f64,
    /// Estimated number of rows examined.
    pub estimated_rows: f64,
}

impl PlanCost {
    /// Weighted total cost (`I/O * 10 + CPU`).
    #[must_use]
    pub fn total(&self) -> f64 {
        self.io_cost * IO_WEIGHT + self.cpu_cost
    }
}

/// One analytic window function resolved for execution.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowSpec {
    /// Window function.
    pub func: WindowFunc,
    /// Input column for aggregate window functions.
    pub arg: Option<String>,
    /// Partition column names.
    pub partition_by: Vec<String>,
    /// `(column, descending, nulls_first)` ordering terms.
    pub order_by: Vec<(String, bool, Option<bool>)>,
    /// Optional explicit `ROWS` frame.
    pub frame: Option<WindowFrame>,
    /// Output column name.
    pub alias: String,
}

/// One materialised common table expression plan.
#[derive(Clone, Debug, PartialEq)]
pub struct CtePlan {
    /// CTE name.
    pub name: String,
    /// Effective output columns (explicit aliases or inner plan columns).
    pub columns: Vec<String>,
    /// Plan producing the CTE rows.
    pub plan: Box<PhysicalPlan>,
}

/// Fully resolved execution plan.
#[derive(Clone, Debug, PartialEq)]
pub struct PhysicalPlan {
    /// Plan body.
    pub kind: PlanKind,
    /// Estimated cost of this plan.
    pub cost: PlanCost,
    /// Human-readable `EXPLAIN` description.
    pub description: String,
}

impl PhysicalPlan {
    /// Returns `true` when the plan must run in a read-only transaction.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        matches!(
            self.kind,
            PlanKind::Select { .. }
                | PlanKind::SetOp { .. }
                | PlanKind::Window { .. }
                | PlanKind::VectorAggregate { .. }
                | PlanKind::VectorWindow { .. }
                | PlanKind::SystemShow { .. }
                | PlanKind::Explain { .. }
        )
    }
}

/// Bodies of all physical plans.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanKind {
    /// Create a table definition.
    CreateTable {
        /// Persisted table metadata.
        meta: TableMeta,
        /// Implicit indexes from `PRIMARY KEY` / `UNIQUE` table constraints.
        indexes: Vec<IndexDefinition>,
    },
    /// Drop a table.
    DropTable {
        /// Table name.
        name: String,
    },
    /// Delete every row of a table without dropping its definition.
    Truncate {
        /// Numeric table id.
        table_id: TableId,
        /// Normalised table name.
        name: String,
    },
    /// A DDL statement made a no-op by `IF [NOT] EXISTS`.
    Noop {
        /// Message returned to the caller.
        message: String,
    },
    /// Export a consistent snapshot to a file.
    Backup {
        /// Destination path.
        path: String,
    },
    /// Validate and install a snapshot from a file.
    Restore {
        /// Source path.
        path: String,
    },
    /// Recompute statistics.
    Analyze {
        /// Table name.
        name: String,
    },
    /// Insert fully evaluated rows.
    Insert {
        /// Target table id.
        table_id: TableId,
        /// Rows of named values.
        rows: Vec<Vec<(String, Value)>>,
        /// Optional `RETURNING` projection list.
        returning: Vec<Projection>,
        /// Output column names when `RETURNING` is present.
        columns: Vec<String>,
        /// Read-only companion plan that produces the returned rows.
        return_select: Option<Box<PhysicalPlan>>,
        /// Target columns for `ON CONFLICT`.
        conflict_target: Vec<String>,
        /// `DO NOTHING` flag (conflict action otherwise `DO UPDATE`).
        conflict_nothing: bool,
        /// `DO UPDATE` assignments as `(field, expr)` pairs.
        conflict_assignments: Vec<(String, ScalarExpr)>,
        /// Optional `DO UPDATE ... WHERE` predicate.
        conflict_filter: Option<ScalarExpr>,
    },
    /// Select rows.
    Select {
        /// Whether projected rows must be deduplicated.
        distinct: bool,
        /// Default values for columns absent from historical records.
        defaults: Vec<(String, Value)>,
        /// Table id.
        table_id: TableId,
        /// Chosen scan.
        scan: ScanPlan,
        /// Projections.
        projections: Vec<Projection>,
        /// Optional filter.
        filter: Option<ScalarExpr>,
        /// Grouping fields.
        group_by: Vec<String>,
        /// Post-aggregation predicate (`HAVING`).
        having: Option<ScalarExpr>,
        /// Ordering terms.
        order_by: Vec<OrderTerm>,
        /// Row limit.
        limit: Option<u64>,
        /// Row offset.
        offset: Option<u64>,
    },
    /// Analytic window evaluation after scan/filter/aggregation.
    Window {
        /// Input plan producing the rows to rank/aggregate.
        input: Box<PhysicalPlan>,
        /// Window functions to evaluate in one linear pass.
        specs: Vec<WindowSpec>,
        /// Outer ordering applied after window evaluation.
        order_by: Vec<OrderTerm>,
        /// Row limit.
        limit: Option<u64>,
        /// Row offset.
        offset: Option<u64>,
        /// Output column names.
        columns: Vec<String>,
    },
    /// Vectorized `TIME_BUCKET` hash aggregation over 128-row columnar batches.
    VectorAggregate {
        /// Table identifier used for the storage scan.
        table_id: TableId,
        /// Scan strategy selected by the CBO.
        scan: ScanPlan,
        /// Columns decoded from storage (only those actually referenced).
        columns: Vec<String>,
        /// Columnar predicate; `None` means all rows survive.
        filter: Option<VectorPredicate>,
        /// Bucket alignment descriptor.
        bucket: VectorBucketSpec,
        /// Group key column names.
        group_by: Vec<String>,
        /// `(function, input column, output alias)` triples.
        aggregates: Vec<(crate::ast::AggFunc, String, String)>,
        /// Outer ordering.
        order_by: Vec<OrderTerm>,
        /// Row limit.
        limit: Option<u64>,
        /// Row offset.
        offset: Option<u64>,
    },
    /// Vectorized columnar window evaluation over 128-row batches.
    VectorWindow {
        /// Table identifier used for the storage scan.
        table_id: TableId,
        /// Scan strategy selected by the CBO.
        scan: ScanPlan,
        /// Columns decoded from storage.
        columns: Vec<String>,
        /// Columnar predicate; `None` means all rows survive.
        filter: Option<VectorPredicate>,
        /// Resolved window functions.
        specs: Vec<WindowSpec>,
        /// Columns emitted by the inner scan before window aliases.
        base_columns: Vec<String>,
        /// Output column position of each window spec.
        spec_columns: Vec<usize>,
        /// Outer ordering.
        order_by: Vec<OrderTerm>,
        /// Row limit.
        limit: Option<u64>,
        /// Row offset.
        offset: Option<u64>,
        /// Output column names.
        columns_out: Vec<String>,
    },
    /// Update rows.
    Update {
        /// Table id.
        table_id: TableId,
        /// Chosen scan.
        scan: ScanPlan,
        /// Assignments.
        assignments: Vec<Assignment>,
        /// Optional filter.
        filter: Option<ScalarExpr>,
        /// Optional `RETURNING` projections.
        returning: Vec<Projection>,
        /// Output column names when `RETURNING` is present.
        columns: Vec<String>,
        /// Read-only companion plan evaluated before the mutation.
        return_select: Option<Box<PhysicalPlan>>,
    },
    /// Delete rows.
    Delete {
        /// Table id.
        table_id: TableId,
        /// Chosen scan.
        scan: ScanPlan,
        /// Optional filter.
        filter: Option<ScalarExpr>,
        /// Optional `RETURNING` projections.
        returning: Vec<Projection>,
        /// Output column names when `RETURNING` is present.
        columns: Vec<String>,
        /// Read-only companion plan evaluated before the mutation.
        return_select: Option<Box<PhysicalPlan>>,
    },
    /// `SET [SESSION|LOCAL] name TO value`.
    SystemSet {
        /// Session scope.
        scope: crate::ast::SetScope,
        /// Normalised parameter name.
        name: String,
        /// Parameter value.
        value: String,
    },
    /// `SHOW name` returning one named column and value.
    SystemShow {
        /// Normalised parameter name.
        name: String,
        /// Built-in default value.
        value: String,
    },
    /// Compound `SELECT` evaluating a SQL set operation.
    SetOp {
        /// Left input plan.
        left: Box<PhysicalPlan>,
        /// Right input plan.
        right: Box<PhysicalPlan>,
        /// Set operator.
        op: SetOpKind,
        /// Multiset (`ALL`) evaluation flag.
        all: bool,
        /// Ordering applied to the combined result.
        order_by: Vec<OrderTerm>,
        /// Combined result limit.
        limit: Option<u64>,
        /// Combined result offset.
        offset: Option<u64>,
    },
    /// `ALTER TABLE` schema evolution.
    AlterTable {
        /// Table name.
        name: String,
        /// Requested schema change.
        action: AlterAction,
        /// Evaluated DEFAULT literal for an added column.
        default_value: Option<Value>,
    },
    /// Materialise CTEs in order, then execute the inner statement.
    With {
        /// CTEs in declaration order.
        ctes: Vec<CtePlan>,
        /// Main statement plan.
        inner: Box<PhysicalPlan>,
    },
    /// Explain another plan without executing it.
    Explain {
        /// Nested plan description.
        inner: Box<PhysicalPlan>,
    },
    /// Create a persistent index definition.
    CreateIndex {
        /// Definition to persist.
        definition: IndexDefinition,
    },
    /// Drop an index definition.
    DropIndex {
        /// Index name.
        name: String,
    },
    /// Create a bidirectional graph edge.
    Relate {
        /// Source table id.
        source_table: TableId,
        /// Source record key.
        source_key: Vec<u8>,
        /// Edge label.
        edge: String,
        /// Target table id.
        target_table: TableId,
        /// Target record key.
        target_key: Vec<u8>,
        /// Edge properties.
        props: Vec<(String, Value)>,
    },
    /// Remove a bidirectional graph edge.
    Unrelate {
        /// Source table id.
        source_table: TableId,
        /// Source record key.
        source_key: Vec<u8>,
        /// Edge label.
        edge: String,
        /// Target table id.
        target_table: TableId,
        /// Target record key.
        target_key: Vec<u8>,
    },
}

/// Hybrid rule- and cost-based optimiser.
#[derive(Clone)]
pub struct Planner {
    catalog: Catalog,
    stats: StatsStore,
    vectorized: bool,
    cte_names: std::cell::RefCell<std::collections::HashSet<String>>,
}

impl Planner {
    /// Creates a planner bound to catalog and statistics. Vectorized
    /// analytical execution is enabled by default.
    #[must_use]
    pub fn new(catalog: Catalog, stats: StatsStore) -> Self {
        Self {
            catalog,
            stats,
            vectorized: true,
            cte_names: std::cell::RefCell::new(std::collections::HashSet::new()),
        }
    }

    /// Enables or disables vectorized analytical plans. Row-oriented mode is
    /// used by parity tests and as a fallback for unsupported expressions.
    #[must_use]
    pub const fn with_vectorization(mut self, enabled: bool) -> Self {
        self.vectorized = enabled;
        self
    }

    /// Whether vectorized analytical plans are enabled.
    #[must_use]
    pub const fn vectorization_enabled(&self) -> bool {
        self.vectorized
    }

    /// Lowers and optimises a parsed statement.
    pub fn plan(&self, ast: &Ast<'_>, root: StmtId) -> Result<PhysicalPlan> {
        let statement = ast.statement;
        if root != ast.root {
            return Err(QueryError::Internal {
                message: "planning a non-root statement is not supported".to_owned(),
            });
        }
        self.plan_kind(ast, &statement.kind)
    }

    fn plan_kind(&self, ast: &Ast<'_>, kind: &crate::ast::StatementKind) -> Result<PhysicalPlan> {
        use crate::ast::StatementKind as K;
        match kind {
            // libpq savepoint statements are transaction control only; the
            // wire layer intercepts them, but the planner must stay exhaustive
            // for embedded callers that plan them directly.
            K::Savepoint { name }
            | K::ReleaseSavepoint { name }
            | K::RollbackToSavepoint { name } => Ok(PhysicalPlan {
                description: format!("Savepoint({name})"),
                cost: trivial_cost(),
                kind: PlanKind::Noop {
                    message: format!("savepoint {name}"),
                },
            }),
            K::Deallocate => Ok(PhysicalPlan {
                description: "Deallocate".to_owned(),
                cost: trivial_cost(),
                kind: PlanKind::Noop {
                    message: "deallocate all".to_owned(),
                },
            }),
            // COPY data is streamed by the PostgreSQL wire layer; the embedded
            // planner only needs to recognise the statement so that DESCRIBE
            // and the transaction classifier stay well-defined.
            K::Copy { spec } => Ok(PhysicalPlan {
                description: format!(
                    "Copy({} -> {})",
                    if spec.query.is_some() {
                        "query"
                    } else {
                        spec.table.as_str()
                    },
                    match spec.direction {
                        crate::ast::CopyDirection::FromStdin => "STDIN",
                        crate::ast::CopyDirection::ToStdout => "STDOUT",
                    }
                ),
                cost: trivial_cost(),
                kind: PlanKind::Noop {
                    message: "COPY is handled by the PostgreSQL wire protocol".to_owned(),
                },
            }),
            K::CreateTable {
                name,
                mode,
                fields,
                primary_key,
                uniques,
                if_not_exists,
            } => {
                let defs = ast.list(*fields)?;
                let mut schema = Vec::with_capacity(defs.len());
                for field in defs {
                    schema.push(FieldSchema {
                        name: field.name.clone(),
                        field_type: field.field_type,
                        nullable: field.nullable,
                    });
                }
                if self.catalog.get(name)?.is_some() {
                    if *if_not_exists {
                        return Ok(PhysicalPlan {
                            description: format!("CreateTableIfNotExists({name})"),
                            cost: trivial_cost(),
                            kind: PlanKind::Noop {
                                message: format!("table '{name}' already exists, skipping"),
                            },
                        });
                    }
                    return Err(QueryError::Semantic {
                        message: format!("table '{name}' already exists"),
                    });
                }
                let table_name = normalize_name(name);
                let meta = TableMeta {
                    id: TableId::new(self.catalog.peek_next_id()?),
                    name: table_name.clone(),
                    mode: *mode,
                    fields: schema,
                };
                let make_index =
                    |columns: Vec<String>, prefix: &str, suffix: String| IndexDefinition {
                        name: format!("{prefix}_{}_{suffix}", table_name),
                        table: table_name.clone(),
                        table_id: meta.id,
                        kind: crate::ast::IndexKind::Secondary,
                        columns,
                        unique: true,
                        metric: None,
                        dims: None,
                    };
                let mut indexes = Vec::new();
                if let Some(columns) = primary_key {
                    let columns = ast.list(*columns)?.to_vec();
                    indexes.push(make_index(columns.clone(), "pk", columns.join("_")));
                }
                for (position, columns) in ast.list(*uniques)?.iter().enumerate() {
                    let columns = ast.list(*columns)?.to_vec();
                    indexes.push(make_index(
                        columns.clone(),
                        "uq",
                        format!("{position}_{}", columns.join("_")),
                    ));
                }
                Ok(PhysicalPlan {
                    description: format!("CreateTable({})", meta.name),
                    cost: PlanCost {
                        io_cost: 1.0,
                        cpu_cost: 1.0,
                        estimated_rows: 0.0,
                    },
                    kind: PlanKind::CreateTable { meta, indexes },
                })
            }
            K::DropTable { name, if_exists } => match self.catalog.get(name)? {
                Some(_) => Ok(PhysicalPlan {
                    description: format!("DropTable({name})"),
                    cost: trivial_cost(),
                    kind: PlanKind::DropTable { name: name.clone() },
                }),
                None if *if_exists => Ok(PhysicalPlan {
                    description: format!("DropTableIfExists({name})"),
                    cost: trivial_cost(),
                    kind: PlanKind::Noop {
                        message: format!("table '{name}' does not exist, skipping"),
                    },
                }),
                None => Err(QueryError::NotFound {
                    message: format!("table '{name}' does not exist"),
                }),
            },
            K::Truncate { name } => {
                let meta = self.catalog.require(name)?;
                Ok(PhysicalPlan {
                    description: format!("Truncate({})", meta.name),
                    cost: trivial_cost(),
                    kind: PlanKind::Truncate {
                        table_id: meta.id,
                        name: meta.name.clone(),
                    },
                })
            }
            K::AlterTable { name, action } => {
                self.catalog.require(name)?;
                let default_value = match action {
                    AlterAction::AddColumn {
                        default: Some(expr),
                        ..
                    } => Some(self.scalar(ast, *expr)?.eval_const()?),
                    _ => None,
                };
                Ok(PhysicalPlan {
                    description: format!("AlterTable({name}):{action:?}"),
                    cost: trivial_cost(),
                    kind: PlanKind::AlterTable {
                        name: name.clone(),
                        action: action.clone(),
                        default_value,
                    },
                })
            }
            K::SetOp {
                left,
                right,
                op,
                all,
                order_by,
                limit,
                offset,
            } => {
                let left_ast = Ast::new(ast.arena, *left)?;
                let right_ast = Ast::new(ast.arena, *right)?;
                let left_plan = self.plan_kind(&left_ast, &left_ast.statement.kind)?;
                let right_plan = self.plan_kind(&right_ast, &right_ast.statement.kind)?;
                let left_columns = plan_output_columns(&left_plan);
                let right_columns = plan_output_columns(&right_plan);
                if left_columns.len() != right_columns.len() {
                    return Err(QueryError::Semantic {
                        message: format!(
                            "set operation branches have different column counts ({} vs {})",
                            left_columns.len(),
                            right_columns.len()
                        ),
                    });
                }
                let projections: Vec<Projection> = left_columns
                    .into_iter()
                    .map(|name| Projection {
                        expr: Some(ScalarExpr::Field(vec![name.clone()])),
                        alias: Some(name),
                    })
                    .collect();
                let order_terms =
                    self.resolve_order_terms(ast.list(*order_by)?.to_vec(), &projections)?;
                Ok(PhysicalPlan {
                    description: format!(
                        "{op:?}{} -> {}",
                        if *all { " ALL" } else { "" },
                        left_plan.description
                    ),
                    cost: trivial_cost(),
                    kind: PlanKind::SetOp {
                        left: Box::new(left_plan),
                        right: Box::new(right_plan),
                        op: *op,
                        all: *all,
                        order_by: order_terms,
                        limit: match limit {
                            Some(expr) => Some(self.bound_value(ast, *expr)?),
                            None => None,
                        },
                        offset: match offset {
                            Some(expr) => Some(self.bound_value(ast, *expr)?),
                            None => None,
                        },
                    },
                })
            }
            K::Begin { .. } | K::Commit | K::Rollback => Ok(PhysicalPlan {
                description: "TransactionControl".to_owned(),
                cost: trivial_cost(),
                kind: PlanKind::Noop {
                    message: "transaction control".to_owned(),
                },
            }),
            K::SetTransaction { .. } => Ok(PhysicalPlan {
                description: "SetTransaction".to_owned(),
                cost: trivial_cost(),
                kind: PlanKind::Noop {
                    message: "SET TRANSACTION".to_owned(),
                },
            }),
            K::Analyze { name } => {
                self.catalog.require(name)?;
                Ok(PhysicalPlan {
                    description: format!("Analyze({name})"),
                    cost: PlanCost {
                        io_cost: 10.0,
                        cpu_cost: 10.0,
                        estimated_rows: 0.0,
                    },
                    kind: PlanKind::Analyze { name: name.clone() },
                })
            }
            K::Backup { path } => {
                let path = self.scalar(ast, *path)?.eval_const()?;
                let Value::String(path) = path else {
                    return Err(QueryError::Semantic {
                        message: "BACKUP TO requires a string path".to_owned(),
                    });
                };
                Ok(PhysicalPlan {
                    description: format!("Backup({path})"),
                    cost: PlanCost {
                        io_cost: 10.0,
                        cpu_cost: 10.0,
                        estimated_rows: 0.0,
                    },
                    kind: PlanKind::Backup { path },
                })
            }
            K::Restore { path } => {
                let path = self.scalar(ast, *path)?.eval_const()?;
                let Value::String(path) = path else {
                    return Err(QueryError::Semantic {
                        message: "RESTORE FROM requires a string path".to_owned(),
                    });
                };
                Ok(PhysicalPlan {
                    description: format!("Restore({path})"),
                    cost: PlanCost {
                        io_cost: 10.0,
                        cpu_cost: 10.0,
                        estimated_rows: 0.0,
                    },
                    kind: PlanKind::Restore { path },
                })
            }
            K::Insert {
                table,
                columns,
                rows,
                returning,
                on_conflict,
            } => {
                let meta = self.catalog.require(table)?;
                let column_names = ast.list(*columns)?;
                let mut evaluated = Vec::new();
                for row_handle in ast.list(*rows)? {
                    let values = ast.list(*row_handle)?;
                    if values.len() != column_names.len() {
                        return Err(QueryError::Semantic {
                            message: "column and value counts differ".to_owned(),
                        });
                    }
                    let mut row = Vec::with_capacity(values.len());
                    for (name, expr) in column_names.iter().zip(values) {
                        let scalar = self.scalar(ast, *expr)?;
                        row.push((name.clone(), scalar.eval_const()?));
                    }
                    meta.validate(&row)?;
                    evaluated.push(row);
                }
                if let Some(clause) = on_conflict {
                    let unique_targets = self.catalog.list_indexes(Some(&meta.name))?;
                    for column in &clause.target {
                        let valid = column == "id"
                            || unique_targets.iter().any(|index| {
                                index.unique
                                    && index.columns.len() == 1
                                    && &index.columns[0] == column
                            });
                        if !valid {
                            return Err(QueryError::Semantic {
                                message: format!(
                                    "ON CONFLICT target '{column}' is not a primary key or UNIQUE index"
                                ),
                            });
                        }
                    }
                }
                let returned = if returning.is_some() {
                    let virtual_columns = column_names.to_vec();
                    let virtual_rows = evaluated
                        .iter()
                        .map(|row| row.iter().map(|(_, value)| value.clone()).collect())
                        .collect();
                    self.returning_plan(
                        ast,
                        meta.id,
                        ScanPlan::VirtualRows {
                            columns: virtual_columns,
                            rows: virtual_rows,
                        },
                        None,
                        *returning,
                    )?
                } else {
                    (Vec::new(), Vec::new(), None)
                };
                Ok(PhysicalPlan {
                    description: format!("Insert({} x {})", evaluated.len(), meta.name),
                    cost: PlanCost {
                        io_cost: evaluated.len() as f64,
                        cpu_cost: evaluated.len() as f64,
                        estimated_rows: evaluated.len() as f64,
                    },
                    kind: PlanKind::Insert {
                        table_id: meta.id,
                        rows: evaluated,
                        returning: returned.0,
                        columns: returned.1,
                        return_select: returned.2,
                        conflict_target: on_conflict
                            .as_ref()
                            .map_or_else(Vec::new, |clause| clause.target.clone()),
                        conflict_nothing: on_conflict.as_ref().is_some_and(|clause| {
                            matches!(clause.action, crate::ast::ConflictAction::Nothing)
                        }),
                        conflict_assignments: match on_conflict
                            .as_ref()
                            .map(|clause| &clause.action)
                        {
                            Some(crate::ast::ConflictAction::Update { assignments, .. }) => {
                                let mut out = Vec::new();
                                for assignment in ast.list(*assignments)? {
                                    out.push((
                                        assignment.field.clone(),
                                        self.scalar(ast, assignment.value)?,
                                    ));
                                }
                                out
                            }
                            _ => Vec::new(),
                        },
                        conflict_filter: match on_conflict.as_ref().map(|clause| &clause.action) {
                            Some(crate::ast::ConflictAction::Update {
                                filter: Some(expr), ..
                            }) => Some(self.scalar(ast, *expr)?),
                            _ => None,
                        },
                    },
                })
            }
            K::Select {
                distinct,
                projections,
                source,
                filter,
                group_by,
                having,
                order_by,
                limit,
                offset,
                alias,
                joins,
            } => {
                let source_name = normalize_name(
                    source
                        .table
                        .strip_prefix("public.")
                        .unwrap_or(&source.table),
                );
                let mut virtual_rows = None;
                if source_name == "__no_from__" {
                    virtual_rows = Some((vec!["dummy".to_owned()], vec![vec![Value::Int64(1)]]));
                } else if let Some(relation) = VirtualRelation::resolve(&source.table) {
                    virtual_rows = Some((
                        relation.columns(),
                        relation.rows(&self.catalog, &self.stats)?,
                    ));
                }
                if let Some((columns, rows)) = virtual_rows {
                    let projections = self.projections(ast, *projections)?;
                    let filter = match filter {
                        Some(expr) => Some(self.scalar(ast, *expr)?),
                        None => None,
                    };
                    let group_names = ast.list(*group_by)?.to_vec();
                    let having = match having {
                        Some(expr) => Some(self.scalar(ast, *expr)?),
                        None => None,
                    };
                    let order_by = ast.list(*order_by)?.to_vec();
                    let limit = match limit {
                        Some(expr) => Some(self.bound_value(ast, *expr)?),
                        None => None,
                    };
                    let offset = match offset {
                        Some(expr) => Some(self.bound_value(ast, *expr)?),
                        None => None,
                    };
                    let mut scan = ScanPlan::VirtualRows { columns, rows };
                    for join in joins {
                        let right = self.joined_scan_table(ast, &join.right)?;
                        scan = ScanPlan::Join {
                            left: Box::new(scan),
                            right: Box::new(right),
                            kind: join.kind,
                            on: Box::new(self.scalar(ast, join.on)?),
                            left_alias: alias.clone().unwrap_or_else(|| source.table.clone()),
                            right_alias: join
                                .right
                                .alias
                                .clone()
                                .unwrap_or_else(|| join.right.table.clone()),
                            columns: Vec::new(),
                        };
                    }
                    return Ok(PhysicalPlan {
                        description: format!("VirtualRows({scan:?})"),
                        cost: trivial_cost(),
                        kind: PlanKind::Select {
                            distinct: false,
                            defaults: Vec::new(),
                            table_id: TableId::new(0),
                            scan,
                            projections,
                            filter,
                            group_by: group_names,
                            having,
                            order_by,
                            limit,
                            offset,
                        },
                    });
                }
                if self.cte_names.borrow().contains(&source_name) {
                    let projections = self.projections(ast, *projections)?;
                    let filter = match filter {
                        Some(expr) => Some(self.scalar(ast, *expr)?),
                        None => None,
                    };
                    let group_names = ast.list(*group_by)?.to_vec();
                    let having = match having {
                        Some(expr) => Some(self.scalar(ast, *expr)?),
                        None => None,
                    };
                    let order_by = ast.list(*order_by)?.to_vec();
                    let limit = match limit {
                        Some(expr) => Some(self.bound_value(ast, *expr)?),
                        None => None,
                    };
                    let offset = match offset {
                        Some(expr) => Some(self.bound_value(ast, *expr)?),
                        None => None,
                    };
                    return Ok(PhysicalPlan {
                        description: format!("Cte({source_name})"),
                        cost: trivial_cost(),
                        kind: PlanKind::Select {
                            distinct: false,
                            defaults: Vec::new(),
                            table_id: TableId::new(0),
                            scan: ScanPlan::Cte { name: source_name },
                            projections,
                            filter,
                            group_by: group_names,
                            having,
                            order_by,
                            limit,
                            offset,
                        },
                    });
                }
                if let Some(query) = source.subquery {
                    let inner_ast = Ast::new(ast.arena, query)?;
                    let inner_plan = self.plan_kind(&inner_ast, &inner_ast.statement.kind)?;
                    let columns = plan_output_columns(&inner_plan);
                    let projections = self.projections(ast, *projections)?;
                    let filter = match filter {
                        Some(expr) => Some(self.scalar(ast, *expr)?),
                        None => None,
                    };
                    let order_terms =
                        self.resolve_order_terms(ast.list(*order_by)?.to_vec(), &projections)?;
                    return Ok(PhysicalPlan {
                        description: format!("DerivedTable({source_name})"),
                        cost: trivial_cost(),
                        kind: PlanKind::Select {
                            distinct: *distinct,
                            defaults: Vec::new(),
                            table_id: TableId::new(0),
                            scan: ScanPlan::Subquery {
                                plan: Box::new(inner_plan),
                                alias: source_name.clone(),
                                columns,
                            },
                            projections,
                            filter,
                            group_by: ast.list(*group_by)?.to_vec(),
                            having: match having {
                                Some(expr) => Some(self.scalar(ast, *expr)?),
                                None => None,
                            },
                            order_by: order_terms,
                            limit: match limit {
                                Some(expr) => Some(self.bound_value(ast, *expr)?),
                                None => None,
                            },
                            offset: match offset {
                                Some(expr) => Some(self.bound_value(ast, *expr)?),
                                None => None,
                            },
                        },
                    });
                }
                let source = Source {
                    table: source_name,
                    ..source.clone()
                };
                let meta = self.catalog.require(&source.table)?;
                let mut projections = self.projections(ast, *projections)?;
                let mut filter = match filter {
                    Some(expr) => Some(self.scalar(ast, *expr)?),
                    None => None,
                };
                let correlation_alias = alias.clone().unwrap_or_else(|| source.table.clone());
                for projection in &mut projections {
                    if let Some(expr) = &mut projection.expr {
                        Self::tag_subquery_alias(expr, &correlation_alias);
                    }
                }
                if let Some(expr) = &mut filter {
                    Self::tag_subquery_alias(expr, &correlation_alias);
                }
                if filter.as_ref().is_some_and(contains_window) {
                    return Err(QueryError::Semantic {
                        message: "window functions are not allowed in WHERE".to_owned(),
                    });
                }
                let mut scan = self.choose_scan(&meta, &source, filter.as_ref(), &projections)?;
                for join in joins {
                    let right = self.joined_scan_table(ast, &join.right)?;
                    scan = ScanPlan::Join {
                        left: Box::new(scan),
                        right: Box::new(right),
                        kind: join.kind,
                        on: Box::new(self.scalar(ast, join.on)?),
                        left_alias: alias.clone().unwrap_or_else(|| source.table.clone()),
                        right_alias: join
                            .right
                            .alias
                            .clone()
                            .unwrap_or_else(|| join.right.table.clone()),
                        columns: Vec::new(),
                    };
                }
                let stats = self.stats.load(&meta.name)?;
                let cost = self.estimate(&scan, &stats, filter.as_ref());
                let bounds = timestamp_bounds(filter.as_ref());
                if let Some((_, _, _)) = &bounds {
                    if !matches!(
                        scan,
                        ScanPlan::SecondaryIndexScan { .. } | ScanPlan::IndexOnlyScan { .. }
                    ) {
                        let prefix = table_record_prefix(meta.id);
                        let mut end = prefix.clone();
                        end.push(0xFF);
                        scan = ScanPlan::BoundedRangeScan { start: prefix, end };
                    }
                }
                // Full-text predicates are fully applied by the BM25 index.
                let filter = if matches!(scan, ScanPlan::FtsBm25Scan { .. }) {
                    None
                } else {
                    filter
                };
                let group_names = ast.list(*group_by)?.to_vec();
                if projections.iter().any(|projection| {
                    matches!(projection.expr, Some(ScalarExpr::Window { .. }))
                        && projection
                            .alias
                            .as_ref()
                            .is_some_and(|alias| group_names.contains(alias))
                }) {
                    return Err(QueryError::Semantic {
                        message: "window functions are not allowed in GROUP BY".to_owned(),
                    });
                }
                let order_terms =
                    self.resolve_order_terms(ast.list(*order_by)?.to_vec(), &projections)?;
                let limit_value = match limit {
                    Some(expr) => Some(self.bound_value(ast, *expr)?),
                    None => None,
                };
                let offset_value = match offset {
                    Some(expr) => Some(self.bound_value(ast, *expr)?),
                    None => None,
                };
                let specs = window_specs(&projections);
                // `OVER (...)` keys and arguments frequently reference columns
                // that are not in the SELECT list. Decode them as extra input
                // columns so the window evaluator can see real values; the
                // declared output columns below still hide them.
                let mut window_projections = projections.clone();
                let mut needed = Vec::new();
                for spec in &specs {
                    if let Some(arg) = &spec.arg {
                        needed.push(arg.clone());
                    }
                    for name in &spec.partition_by {
                        needed.push(name.clone());
                    }
                    for (name, _, _) in &spec.order_by {
                        needed.push(name.clone());
                    }
                }
                for name in needed {
                    if !window_projections
                        .iter()
                        .any(|projection| projection.alias.as_deref() == Some(name.as_str()))
                    {
                        window_projections.push(Projection {
                            expr: Some(ScalarExpr::Field(vec![name.clone()])),
                            alias: Some(name),
                        });
                    }
                }
                let output_columns = projections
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
                                Some(ScalarExpr::Window { alias, .. }) => alias.clone(),
                                _ => "?column?".to_owned(),
                            })
                    })
                    .collect::<Vec<_>>();
                let mut description = describe_scan(&scan, cost);
                if let Some((field, low, high)) = &bounds {
                    description.push_str(&format!(
                        " ts_bound=[{field}: {}, {}]",
                        low.map_or("unbounded".to_owned(), |value| value.to_string()),
                        high.map_or("unbounded".to_owned(), |value| value.to_string())
                    ));
                }
                if !specs.is_empty() {
                    let names = specs
                        .iter()
                        .map(|spec| spec.alias.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    description = format!("Window({names}) -> {description}");
                }
                let vector_kind = if self.vectorized && vector_scan_supported(&scan) {
                    if specs.is_empty() {
                        vector_aggregate(&projections, &group_names, filter.as_ref()).map(
                            |(bucket, aggregates, columns, predicate)| {
                                description = format!("VectorTimeBucketAgg -> {description}");
                                PlanKind::VectorAggregate {
                                    table_id: meta.id,
                                    scan: scan.clone(),
                                    columns,
                                    filter: predicate,
                                    bucket,
                                    group_by: group_names.clone(),
                                    aggregates,
                                    order_by: order_terms.clone(),
                                    limit: limit_value,
                                    offset: offset_value,
                                }
                            },
                        )
                    } else {
                        vector_window(&window_projections, &specs, filter.as_ref()).map(
                            |(columns, base_columns, spec_columns, predicate)| {
                                description = format!("VectorWindowEval -> {description}");
                                PlanKind::VectorWindow {
                                    table_id: meta.id,
                                    scan: scan.clone(),
                                    columns,
                                    filter: predicate,
                                    specs: specs.clone(),
                                    base_columns,
                                    spec_columns,
                                    order_by: order_terms.clone(),
                                    limit: limit_value,
                                    offset: offset_value,
                                    columns_out: output_columns.clone(),
                                }
                            },
                        )
                    }
                } else {
                    None
                };
                let kind = if let Some(kind) = vector_kind {
                    kind
                } else if specs.is_empty() {
                    PlanKind::Select {
                        distinct: *distinct,
                        defaults: self.catalog.defaults(meta.id)?,
                        table_id: meta.id,
                        scan: scan.clone(),
                        projections,
                        filter,
                        group_by: group_names,
                        having: match having {
                            Some(expr) => Some(self.scalar(ast, *expr)?),
                            None => None,
                        },
                        order_by: order_terms,
                        limit: limit_value,
                        offset: offset_value,
                    }
                } else {
                    let columns = output_columns;
                    let input = PhysicalPlan {
                        kind: PlanKind::Select {
                            distinct: false,
                            defaults: Vec::new(),
                            table_id: meta.id,
                            scan: scan.clone(),
                            projections: window_projections,
                            filter,
                            group_by: group_names,
                            having: None,
                            order_by: Vec::new(),
                            limit: None,
                            offset: None,
                        },
                        cost,
                        description: describe_scan(&scan, cost),
                    };
                    PlanKind::Window {
                        input: Box::new(input),
                        specs,
                        order_by: order_terms,
                        limit: limit_value,
                        offset: offset_value,
                        columns,
                    }
                };
                Ok(PhysicalPlan {
                    description,
                    cost,
                    kind,
                })
            }
            K::Update {
                source,
                assignments,
                filter,
                returning,
            } => {
                let meta = self.catalog.require(&source.table)?;
                let filter = match filter {
                    Some(expr) => Some(self.scalar(ast, *expr)?),
                    None => None,
                };
                let scan = self.choose_scan(&meta, source, filter.as_ref(), &[])?;
                let stats = self.stats.load(&meta.name)?;
                let cost = self.estimate(&scan, &stats, filter.as_ref());
                let mut resolved = Vec::new();
                for assignment in ast.list(*assignments)? {
                    resolved.push(Assignment {
                        field: assignment.field.clone(),
                        value: self.scalar(ast, assignment.value)?,
                    });
                }
                let returned =
                    self.returning_plan(ast, meta.id, scan.clone(), filter.clone(), *returning)?;
                Ok(PhysicalPlan {
                    description: describe_scan(&scan, cost),
                    cost,
                    kind: PlanKind::Update {
                        table_id: meta.id,
                        scan,
                        assignments: resolved,
                        filter,
                        returning: returned.0,
                        columns: returned.1,
                        return_select: returned.2,
                    },
                })
            }
            K::Delete {
                source,
                filter,
                returning,
            } => {
                let meta = self.catalog.require(&source.table)?;
                let filter = match filter {
                    Some(expr) => Some(self.scalar(ast, *expr)?),
                    None => None,
                };
                let scan = self.choose_scan(&meta, source, filter.as_ref(), &[])?;
                let stats = self.stats.load(&meta.name)?;
                let cost = self.estimate(&scan, &stats, filter.as_ref());
                let returned =
                    self.returning_plan(ast, meta.id, scan.clone(), filter.clone(), *returning)?;
                Ok(PhysicalPlan {
                    description: describe_scan(&scan, cost),
                    cost,
                    kind: PlanKind::Delete {
                        table_id: meta.id,
                        scan,
                        filter,
                        returning: returned.0,
                        columns: returned.1,
                        return_select: returned.2,
                    },
                })
            }
            K::CreateIndex {
                name,
                table,
                kind,
                columns,
                unique,
                metric,
                dims,
                if_not_exists,
            } => {
                let meta = self.catalog.require(table)?;
                if *if_not_exists && self.catalog.get_index(name)?.is_some() {
                    return Ok(PhysicalPlan {
                        description: format!("CreateIndexIfNotExists({name})"),
                        cost: trivial_cost(),
                        kind: PlanKind::Noop {
                            message: format!("index '{name}' already exists, skipping"),
                        },
                    });
                }
                let definition = IndexDefinition {
                    name: name.clone(),
                    table: meta.name.clone(),
                    table_id: meta.id,
                    kind: *kind,
                    columns: columns.clone(),
                    unique: *unique,
                    metric: metric.clone(),
                    dims: *dims,
                };
                Ok(PhysicalPlan {
                    description: format!("CreateIndex({name})"),
                    cost: trivial_cost(),
                    kind: PlanKind::CreateIndex { definition },
                })
            }
            K::DropIndex { name, if_exists } => match self.catalog.get_index(name)? {
                Some(_) => Ok(PhysicalPlan {
                    description: format!("DropIndex({name})"),
                    cost: trivial_cost(),
                    kind: PlanKind::DropIndex { name: name.clone() },
                }),
                None if *if_exists => Ok(PhysicalPlan {
                    description: format!("DropIndexIfExists({name})"),
                    cost: trivial_cost(),
                    kind: PlanKind::Noop {
                        message: format!("index '{name}' does not exist, skipping"),
                    },
                }),
                None => Err(QueryError::NotFound {
                    message: format!("index '{name}' does not exist"),
                }),
            },
            K::Relate {
                source_table,
                source_key,
                edge,
                target_table,
                target_key,
                props,
            } => {
                let source_meta = self.catalog.require(source_table)?;
                let target_meta = self.catalog.require(target_table)?;
                let mut properties = Vec::new();
                for assignment in ast.list(*props)? {
                    properties.push((
                        assignment.field.clone(),
                        self.scalar(ast, assignment.value)?.eval_const()?,
                    ));
                }
                Ok(PhysicalPlan {
                    description: format!("Relate({source_table}:{source_key} -> {edge} -> {target_table}:{target_key})"),
                    cost: trivial_cost(),
                    kind: PlanKind::Relate {
                        source_table: source_meta.id,
                        source_key: record_key(source_meta.id, source_key)?,
                        edge: edge.clone(),
                        target_table: target_meta.id,
                        target_key: record_key(target_meta.id, target_key)?,
                        props: properties,
                    },
                })
            }
            K::Unrelate {
                source_table,
                source_key,
                edge,
                target_table,
                target_key,
            } => {
                let source_meta = self.catalog.require(source_table)?;
                let target_meta = self.catalog.require(target_table)?;
                Ok(PhysicalPlan {
                    description: format!("Unrelate({source_table}:{source_key} -> {edge} -> {target_table}:{target_key})"),
                    cost: trivial_cost(),
                    kind: PlanKind::Unrelate {
                        source_table: source_meta.id,
                        source_key: record_key(source_meta.id, source_key)?,
                        edge: edge.clone(),
                        target_table: target_meta.id,
                        target_key: record_key(target_meta.id, target_key)?,
                    },
                })
            }
            K::Set { scope, name, value } => Ok(PhysicalPlan {
                description: format!("Set({name}={value})"),
                cost: trivial_cost(),
                kind: PlanKind::SystemSet {
                    scope: *scope,
                    name: name.clone(),
                    value: value.clone(),
                },
            }),
            K::Show { name } => Ok(PhysicalPlan {
                description: format!("Show({name})"),
                cost: trivial_cost(),
                kind: PlanKind::SystemShow {
                    name: name.clone(),
                    value: default_setting(name).unwrap_or_default(),
                },
            }),
            K::With { ctes, inner } => {
                let mut plans = Vec::new();
                let items = ast.list(*ctes)?;
                for cte in items {
                    let statement =
                        ast.arena
                            .get(cte.query)
                            .ok_or_else(|| QueryError::Internal {
                                message: "stale CTE statement".into(),
                            })?;
                    let inner_plan = self.plan_kind(ast, &statement.kind)?;
                    let columns = if cte.columns.is_empty() {
                        match &inner_plan.kind {
                            PlanKind::Select { projections, .. } => projections
                                .iter()
                                .map(|projection| {
                                    projection.alias.clone().unwrap_or_else(|| {
                                        projection.expr.as_ref().map_or_else(
                                            || "*".to_owned(),
                                            crate::planner::expr_column,
                                        )
                                    })
                                })
                                .collect(),
                            _ => Vec::new(),
                        }
                    } else {
                        cte.columns.clone()
                    };
                    self.cte_names
                        .borrow_mut()
                        .insert(normalize_name(&cte.name));
                    plans.push(CtePlan {
                        name: cte.name.clone(),
                        columns,
                        plan: Box::new(inner_plan),
                    });
                }
                let statement = ast.arena.get(*inner).ok_or_else(|| QueryError::Internal {
                    message: "stale WITH inner statement".into(),
                })?;
                let main = self.plan_kind(ast, &statement.kind)?;
                Ok(PhysicalPlan {
                    description: format!(
                        "With({}) -> {}",
                        plans
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                        main.description
                    ),
                    cost: main.cost,
                    kind: PlanKind::With {
                        ctes: plans,
                        inner: Box::new(main),
                    },
                })
            }
            K::Explain { inner } => {
                if *inner != ast.root {
                    return Err(QueryError::Unsupported {
                        message: "nested EXPLAIN is not supported".to_owned(),
                    });
                }
                Err(QueryError::Internal {
                    message: "EXPLAIN must be planned through QueryEngine::explain".to_owned(),
                })
            }
        }
    }

    fn bound_value(&self, ast: &Ast<'_>, expr: ExprId) -> Result<u64> {
        match self.scalar(ast, expr)?.eval_const()? {
            Value::Int64(value) if value >= 0 => Ok(value as u64),
            Value::Null => Ok(0),
            _ => Err(QueryError::Semantic {
                message: "LIMIT and OFFSET require a non-negative integer".to_owned(),
            }),
        }
    }

    /// Resolves a joined table reference to a scan plan.
    fn joined_scan_table(&self, ast: &Ast<'_>, table: &crate::ast::TableRef) -> Result<ScanPlan> {
        if let Some(query) = table.subquery {
            let inner_ast = Ast::new(ast.arena, query)?;
            let inner_plan = self.plan_kind(&inner_ast, &inner_ast.statement.kind)?;
            let alias = table.alias.clone().unwrap_or_else(|| table.table.clone());
            let columns = plan_output_columns(&inner_plan);
            return Ok(ScanPlan::Subquery {
                plan: Box::new(inner_plan),
                alias,
                columns,
            });
        }
        self.joined_scan(&table.table)
    }

    fn joined_scan(&self, name: &str) -> Result<ScanPlan> {
        let normalized = normalize_name(name.strip_prefix("public.").unwrap_or(name));
        if self.cte_names.borrow().contains(&normalized) {
            return Ok(ScanPlan::Cte { name: normalized });
        }
        if normalized == "__no_from__" {
            return Ok(ScanPlan::VirtualRows {
                columns: vec!["dummy".to_owned()],
                rows: vec![vec![Value::Int64(1)]],
            });
        }
        if let Some(relation) = VirtualRelation::resolve(name) {
            return Ok(ScanPlan::VirtualRows {
                columns: relation.columns(),
                rows: relation.rows(&self.catalog, &self.stats)?,
            });
        }
        let meta = self.catalog.require(&normalized)?;
        Ok(ScanPlan::PrefixScan {
            prefix: table_record_prefix(meta.id),
        })
    }

    /// Builds the read-only companion plan used by `RETURNING`.
    #[allow(clippy::type_complexity)] // one tuple: projections, columns, companion
    fn returning_plan(
        &self,
        ast: &Ast<'_>,
        table_id: TableId,
        scan: ScanPlan,
        filter: Option<ScalarExpr>,
        returning: Option<crate::ast::ListId<AstProjection>>,
    ) -> Result<(Vec<Projection>, Vec<String>, Option<Box<PhysicalPlan>>)> {
        let Some(list) = returning else {
            return Ok((Vec::new(), Vec::new(), None));
        };
        let projections = self.projections(ast, list)?;
        let mut columns = Vec::new();
        for projection in &projections {
            columns.push(projection.alias.clone().unwrap_or_else(|| {
                projection
                    .expr
                    .as_ref()
                    .map_or_else(|| "*".to_owned(), expr_column)
            }));
        }
        let companion = PhysicalPlan {
            kind: PlanKind::Select {
                distinct: false,
                defaults: Vec::new(),
                table_id,
                scan,
                projections: projections.clone(),
                filter,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
            },
            cost: trivial_cost(),
            description: "Returning".to_owned(),
        };
        Ok((projections, columns, Some(Box::new(companion))))
    }

    /// Records the enclosing relation alias on every subquery in an expression
    /// so correlated `alias.column` references can be resolved at runtime.
    fn tag_subquery_alias(expr: &mut ScalarExpr, alias: &str) {
        match expr {
            ScalarExpr::Subquery {
                outer_alias, value, ..
            } => {
                if outer_alias.is_none() {
                    *outer_alias = Some(alias.to_owned());
                }
                if let Some(value) = value {
                    Self::tag_subquery_alias(value, alias);
                }
            }
            ScalarExpr::Unary { operand, .. } => Self::tag_subquery_alias(operand, alias),
            ScalarExpr::Binary { left, right, .. } => {
                Self::tag_subquery_alias(left, alias);
                Self::tag_subquery_alias(right, alias);
            }
            ScalarExpr::Cast { expr, .. } => Self::tag_subquery_alias(expr, alias),
            ScalarExpr::Extended(extended) => {
                for child in extended.descriptor().1 {
                    // Children are immutable references; use a cloned tree to
                    // apply the tag through the owned descriptor.
                    let _ = child;
                }
            }
            _ => {}
        }
    }

    /// Resolves 1-based `ORDER BY` ordinals to output column names and
    /// validates that every ordinal lies within the select list.
    fn resolve_order_terms(
        &self,
        terms: Vec<OrderTerm>,
        projections: &[Projection],
    ) -> Result<Vec<OrderTerm>> {
        terms
            .into_iter()
            .map(|mut term| {
                if let Ok(ordinal) = term.field.parse::<usize>() {
                    if ordinal == 0 || ordinal > projections.len() {
                        return Err(QueryError::Semantic {
                            message: format!(
                                "ORDER BY ordinal {ordinal} is out of range (1..={})",
                                projections.len()
                            ),
                        });
                    }
                    term.field = projections[ordinal - 1].alias.clone().unwrap_or_else(|| {
                        projections[ordinal - 1]
                            .expr
                            .as_ref()
                            .map_or_else(|| "?column?".to_owned(), expr_column)
                    });
                }
                Ok(term)
            })
            .collect()
    }

    fn projections(
        &self,
        ast: &Ast<'_>,
        list: crate::ast::ListId<AstProjection>,
    ) -> Result<Vec<Projection>> {
        let mut out = Vec::new();
        for projection in ast.list(list)? {
            out.push(Projection {
                expr: match projection.expr {
                    Some(expr) => Some(self.scalar(ast, expr)?),
                    None => None,
                },
                alias: projection.alias.clone(),
            });
        }
        Ok(out)
    }

    fn scalar(&self, ast: &Ast<'_>, id: ExprId) -> Result<ScalarExpr> {
        match ast.expr(id)? {
            Expr::Null => Ok(ScalarExpr::Const(Value::Null)),
            Expr::Bool(value) => Ok(ScalarExpr::Const(Value::Bool(*value))),
            Expr::Int(value) => Ok(ScalarExpr::Const(Value::Int64(*value))),
            Expr::Timestamp(value) => Ok(ScalarExpr::Const(Value::Timestamp(
                Timestamp::from_nanos(*value),
            ))),
            Expr::Float(value) => Ok(ScalarExpr::Const(Value::Float64(*value))),
            Expr::Str(value) => Ok(ScalarExpr::Const(Value::String(value.clone()))),
            Expr::RecordId { table, key } => {
                // Resolve the table name to its persistent numeric id so a
                // stored link can be dereferenced by `RecordView` later.
                let meta = self
                    .catalog
                    .get(table)?
                    .ok_or_else(|| QueryError::NotFound {
                        message: format!("linked table '{table}' does not exist"),
                    })?;
                Ok(ScalarExpr::Const(Value::RecordId(RecordId::new(
                    meta.id,
                    key.as_bytes(),
                ))))
            }
            Expr::Field { path } => Ok(ScalarExpr::Field(path.clone())),
            Expr::Vector(values) => Ok(ScalarExpr::Vector(values.clone())),
            Expr::Unary { op, operand } => Ok(ScalarExpr::Unary {
                op: *op,
                operand: Box::new(self.scalar(ast, *operand)?),
            }),
            Expr::Binary { op, left, right } => Ok(ScalarExpr::Binary {
                op: *op,
                left: Box::new(self.scalar(ast, *left)?),
                right: Box::new(self.scalar(ast, *right)?),
            }),
            Expr::Param(index) => Err(QueryError::Parameter {
                index: *index,
                supplied: 0,
            }),
            Expr::Cast { expr, type_name } => Ok(ScalarExpr::Cast {
                expr: Box::new(self.scalar(ast, *expr)?),
                type_name: type_name.clone(),
            }),
            Expr::Extended(extended) => {
                let mapped = match extended {
                    AstExtendedExpr::Subquery { query, kind, value } => {
                        let inner_ast = Ast::new(ast.arena, *query)?;
                        let inner_plan = self.plan_kind(&inner_ast, &inner_ast.statement.kind)?;
                        return Ok(ScalarExpr::Subquery {
                            plan: Box::new(inner_plan),
                            kind: *kind,
                            value: match value {
                                Some(expr) => Some(Box::new(self.scalar(ast, *expr)?)),
                                None => None,
                            },
                            outer_alias: None,
                        });
                    }
                    AstExtendedExpr::Case {
                        operand,
                        arms,
                        otherwise,
                    } => ExtendedScalar::Case {
                        operand: match operand {
                            Some(expr) => Some(Box::new(self.scalar(ast, *expr)?)),
                            None => None,
                        },
                        arms: ast
                            .list(*arms)?
                            .iter()
                            .map(|(condition, value)| {
                                Ok((self.scalar(ast, *condition)?, self.scalar(ast, *value)?))
                            })
                            .collect::<Result<Vec<_>>>()?,
                        otherwise: match otherwise {
                            Some(expr) => Some(Box::new(self.scalar(ast, *expr)?)),
                            None => None,
                        },
                    },
                    AstExtendedExpr::Coalesce(items) => ExtendedScalar::Coalesce(
                        items
                            .iter()
                            .map(|expr| self.scalar(ast, *expr))
                            .collect::<Result<Vec<_>>>()?,
                    ),
                    AstExtendedExpr::NullIf { left, right } => ExtendedScalar::NullIf {
                        left: Box::new(self.scalar(ast, *left)?),
                        right: Box::new(self.scalar(ast, *right)?),
                    },
                    AstExtendedExpr::Between {
                        value,
                        low,
                        high,
                        negated,
                    } => ExtendedScalar::Between {
                        value: Box::new(self.scalar(ast, *value)?),
                        low: Box::new(self.scalar(ast, *low)?),
                        high: Box::new(self.scalar(ast, *high)?),
                        negated: *negated,
                    },
                    AstExtendedExpr::InList {
                        value,
                        items,
                        negated,
                    } => ExtendedScalar::InList {
                        value: Box::new(self.scalar(ast, *value)?),
                        items: ast
                            .list(*items)?
                            .iter()
                            .map(|expr| self.scalar(ast, *expr))
                            .collect::<Result<Vec<_>>>()?,
                        negated: *negated,
                    },
                    AstExtendedExpr::Like {
                        value,
                        pattern,
                        escape,
                        negated,
                        insensitive,
                    } => ExtendedScalar::Like {
                        value: Box::new(self.scalar(ast, *value)?),
                        pattern: Box::new(self.scalar(ast, *pattern)?),
                        escape: match escape {
                            Some(expr) => Some(Box::new(self.scalar(ast, *expr)?)),
                            None => None,
                        },
                        negated: *negated,
                        insensitive: *insensitive,
                    },
                    AstExtendedExpr::IsNull { value, negated } => ExtendedScalar::IsNull {
                        value: Box::new(self.scalar(ast, *value)?),
                        negated: *negated,
                    },
                    AstExtendedExpr::Func { name, args } => ExtendedScalar::Func {
                        name: name.clone(),
                        args: args
                            .iter()
                            .map(|expr| self.scalar(ast, *expr))
                            .collect::<Result<Vec<_>>>()?,
                    },
                };
                Ok(ScalarExpr::Extended(Box::new(mapped)))
            }
            Expr::SystemFunc(name) => Ok(ScalarExpr::SystemFunc(name.clone())),
            Expr::TimeBucket { width, ts, origin } => Ok(ScalarExpr::TimeBucket {
                width: Box::new(self.scalar(ast, *width)?),
                ts: Box::new(self.scalar(ast, *ts)?),
                origin: match origin {
                    Some(expr) => Some(Box::new(self.scalar(ast, *expr)?)),
                    None => None,
                },
            }),
            Expr::Window {
                func,
                arg,
                partition_by,
                order_by,
                frame,
            } => {
                let partitions = ast
                    .list(*partition_by)?
                    .iter()
                    .map(|expr| self.scalar(ast, *expr))
                    .collect::<Result<Vec<_>>>()?;
                let orders = ast
                    .list(*order_by)?
                    .iter()
                    .map(|term| {
                        Ok((
                            self.scalar(ast, term.expr)?,
                            term.descending,
                            term.nulls_first,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(ScalarExpr::Window {
                    func: *func,
                    arg: match arg {
                        Some(expr) => Some(Box::new(self.scalar(ast, *expr)?)),
                        None => None,
                    },
                    partition_by: partitions,
                    order_by: orders,
                    frame: *frame,
                    alias: func.as_str().to_owned(),
                })
            }
            Expr::Call { func, arg } => Ok(ScalarExpr::Call {
                func: *func,
                arg: Box::new(self.scalar(ast, *arg)?),
            }),
        }
    }

    fn choose_scan(
        &self,
        meta: &TableMeta,
        source: &Source,
        filter: Option<&ScalarExpr>,
        projections: &[Projection],
    ) -> Result<ScanPlan> {
        let prefix = table_record_prefix(meta.id);
        let definitions = self.catalog.list_indexes(Some(&meta.name))?;
        if !source.path.is_empty() {
            let source_key = match &source.record_id {
                Some(literal) => record_key(meta.id, &literal.key)?,
                None => {
                    let key = filter.and_then(find_id_string).unwrap_or("");
                    if key.is_empty() {
                        prefix.clone()
                    } else {
                        record_key(meta.id, key)?
                    }
                }
            };
            let mut steps = Vec::new();
            let mut index = 0;
            while index + 1 < source.path.len() {
                steps.push(GraphTraversalStep {
                    label: source.path[index].clone(),
                    reverse: source
                        .reverse_flags
                        .get(index / 2)
                        .copied()
                        .unwrap_or(false),
                    target: Some(source.path[index + 1].clone()),
                });
                index += 2;
            }
            return Ok(ScanPlan::GraphEdgeTraversal {
                source_key,
                steps,
                fields: referenced_fields(projections, filter),
            });
        }
        if let Some(literal) = &source.record_id {
            return Ok(ScanPlan::PointGet {
                key: record_key(meta.id, &literal.key)?,
            });
        }
        if let Some((field, query)) = filter.and_then(find_matches) {
            if let Some(definition) = definitions.iter().find(|definition| {
                definition.kind == IndexKind::FullText
                    && definition.columns.iter().any(|name| name == &field)
            }) {
                return Ok(ScanPlan::FtsBm25Scan {
                    index_name: definition.name.clone(),
                    query: query.to_owned(),
                    k: 10,
                    table_id: meta.id,
                    fields: referenced_fields(projections, filter),
                });
            }
        }
        if let Some((field, values)) = filter.and_then(find_vector) {
            if let Some(definition) = definitions.iter().find(|definition| {
                definition.kind == IndexKind::Vector && definition.columns.first() == Some(&field)
            }) {
                return Ok(ScanPlan::HnswVectorSearch {
                    index_name: definition.name.clone(),
                    query: values.clone(),
                    k: 10,
                    table_id: meta.id,
                    dims: definition.dims.unwrap_or(values.len() as u32) as usize,
                    metric: DistanceMetric::from_name(
                        definition.metric.as_deref().unwrap_or("L2"),
                    )?,
                    filter_field: None,
                    filter_value: None,
                });
            }
        }
        if let Some((kind, field, value)) = filter.and_then(find_field_predicate) {
            if let Some(definition) = definitions.iter().find(|definition| {
                definition.kind == IndexKind::Secondary
                    && definition.columns.first() == Some(&field)
            }) {
                let tuple = vec![value.clone()];
                if definition.unique && kind == PredicateKind::Equal {
                    return Ok(ScanPlan::UniqueIndexGet {
                        index_name: definition.name.clone(),
                        tuple,
                    });
                }
                let high = match kind {
                    PredicateKind::Equal | PredicateKind::Less | PredicateKind::LessEqual => {
                        Some(tuple.clone())
                    }
                    _ => None,
                };
                let include_high = matches!(
                    kind,
                    PredicateKind::Equal | PredicateKind::LessEqual | PredicateKind::GreaterEqual
                );
                if let Some(fields) = covered_fields(projections, filter, definition) {
                    return Ok(ScanPlan::IndexOnlyScan {
                        index_name: definition.name.clone(),
                        low: Some(tuple),
                        high,
                        include_high,
                        fields,
                    });
                }
                return Ok(ScanPlan::SecondaryIndexScan {
                    index_name: definition.name.clone(),
                    low: Some(tuple),
                    high,
                    include_high,
                });
            }
        }
        if let Some((kind, Value::String(key))) = filter.and_then(find_id_predicate) {
            if kind == PredicateKind::Equal {
                return Ok(ScanPlan::PointGet {
                    key: record_key(meta.id, key)?,
                });
            }
            let bound = record_key(meta.id, key)?;
            let (start, end) = match kind {
                PredicateKind::Greater | PredicateKind::GreaterEqual => (bound, Vec::new()),
                _ => (prefix, bound),
            };
            return Ok(ScanPlan::BoundedRangeScan { start, end });
        }
        Ok(ScanPlan::FullTableScan { prefix })
    }

    fn estimate(
        &self,
        scan: &ScanPlan,
        stats: &TableStats,
        filter: Option<&ScalarExpr>,
    ) -> PlanCost {
        let total = stats.row_count.max(1) as f64;
        let estimated_rows = match scan {
            ScanPlan::Join { left, .. } => self.estimate(left, stats, filter).estimated_rows * 2.0,
            ScanPlan::Cte { .. } => total,
            ScanPlan::VirtualRows { rows, .. } => rows.len() as f64,
            ScanPlan::Subquery { .. } => total,
            ScanPlan::PointGet { .. } => 1.0,
            ScanPlan::LinkTraversal { .. } => (total * 0.01).max(1.0),
            ScanPlan::PrefixScan { .. } => (total * 0.1).max(1.0),
            ScanPlan::BoundedRangeScan { .. } => {
                let selectivity = filter
                    .and_then(find_id_predicate)
                    .and_then(|(kind, value)| self.stats.selectivity(stats, "id", kind, value).ok())
                    .unwrap_or(0.25);
                (total * selectivity).max(1.0)
            }
            ScanPlan::FullTableScan { .. } => total,
            ScanPlan::UniqueIndexGet { .. } => 1.0,
            ScanPlan::SecondaryIndexScan { .. } => (total * 0.25).max(1.0),
            ScanPlan::IndexOnlyScan { .. } => (total * 0.25).max(1.0),
            ScanPlan::GraphEdgeTraversal { .. } => (total * 0.01).max(1.0),
            ScanPlan::FtsBm25Scan { k, .. } => (*k as f64).min(total.max(1.0)),
            ScanPlan::HnswVectorSearch { k, .. } => (*k as f64).min(total.max(1.0)),
        };
        let io_cost = match scan {
            ScanPlan::Join { .. }
            | ScanPlan::Cte { .. }
            | ScanPlan::VirtualRows { .. }
            | ScanPlan::Subquery { .. }
            | ScanPlan::PointGet { .. } => 1.0,
            _ => (estimated_rows / ROWS_PER_BLOCK).ceil() + 1.0,
        };
        PlanCost {
            io_cost,
            cpu_cost: estimated_rows,
            estimated_rows,
        }
    }
}

fn contains_window(expr: &ScalarExpr) -> bool {
    match expr {
        ScalarExpr::Window { .. } => true,
        ScalarExpr::Unary { operand, .. } | ScalarExpr::Call { arg: operand, .. } => {
            contains_window(operand)
        }
        ScalarExpr::Binary { left, right, .. } => contains_window(left) || contains_window(right),
        ScalarExpr::TimeBucket { width, ts, origin } => {
            contains_window(width)
                || contains_window(ts)
                || origin.as_ref().is_some_and(|value| contains_window(value))
        }
        ScalarExpr::Extended(extended) => extended.descriptor().1.into_iter().any(contains_window),
        ScalarExpr::Subquery { .. } => false,
        _ => false,
    }
}

/// Resolves a `TIME_BUCKET` width expression to exact nanoseconds.
pub fn width_nanos(expr: &ScalarExpr) -> Result<i64> {
    match expr.eval_const()? {
        Value::Int64(value) if value > 0 => Ok(value),
        Value::String(text) => parse_interval(&text),
        _ => Err(QueryError::Semantic {
            message: "TIME_BUCKET width must be a positive integer".to_owned(),
        }),
    }
}

fn value_nanos(value: &Value) -> Option<i64> {
    match value {
        Value::Timestamp(value) => Some(value.as_nanos()),
        Value::Int64(value) => Some(*value),
        _ => None,
    }
}

fn timestamp_bounds(filter: Option<&ScalarExpr>) -> Option<(String, Option<i64>, Option<i64>)> {
    let filter = filter?;
    if let ScalarExpr::Binary {
        op: AstBinaryOp::And,
        left,
        right,
    } = filter
    {
        let (field, mut low, mut high) = match timestamp_bounds(Some(left)) {
            Some(bounds) => bounds,
            None => timestamp_bounds(Some(right))?,
        };
        if let Some((_, left_low, left_high)) = timestamp_bounds(Some(right)) {
            low = left_low.or(low);
            high = left_high.or(high);
        }
        return Some((field, low, high));
    }
    let ScalarExpr::Binary { op, left, right } = filter else {
        return None;
    };
    let (field, value) = match (&**left, &**right) {
        (ScalarExpr::Field(path), ScalarExpr::Const(value)) => (path.last()?.clone(), value),
        (ScalarExpr::Const(value), ScalarExpr::Field(path)) => (path.last()?.clone(), value),
        _ => return None,
    };
    // Only the canonical timestamp field may be rewritten into a storage key
    // range. Treating arbitrary numeric predicates as timestamp bounds would
    // replace (and silently discard) a plan such as a JOIN.
    if field != "ts" {
        return None;
    }
    let nanos = value_nanos(value)?;
    Some(match op {
        AstBinaryOp::Eq => (field, Some(nanos), Some(nanos)),
        AstBinaryOp::Ge | AstBinaryOp::Gt => (field, Some(nanos), None),
        AstBinaryOp::Le | AstBinaryOp::Lt => (field, None, Some(nanos)),
        _ => return None,
    })
}

/// Stable output column name for a resolved expression.
pub fn expr_column(expr: &ScalarExpr) -> String {
    match expr {
        ScalarExpr::Field(path) => path
            .last()
            .cloned()
            .unwrap_or_else(|| "?column?".to_owned()),
        ScalarExpr::SystemFunc(name) => name.clone(),
        ScalarExpr::Cast { type_name, .. } => format!("expr::{type_name}"),
        ScalarExpr::TimeBucket { .. } => "time_bucket".to_owned(),
        ScalarExpr::Window { alias, .. } => alias.clone(),
        ScalarExpr::Extended(extended) => match extended.as_ref() {
            ExtendedScalar::Func { name, .. } => name.to_ascii_lowercase(),
            _ => "?column?".to_owned(),
        },
        ScalarExpr::Subquery { .. } => "subquery".to_owned(),
        _ => "?column?".to_owned(),
    }
}

fn window_specs(projections: &[Projection]) -> Vec<WindowSpec> {
    let mut out = Vec::new();
    for projection in projections {
        if let Some(ScalarExpr::Window {
            func,
            arg,
            partition_by,
            order_by,
            frame,
            alias,
        }) = &projection.expr
        {
            out.push(WindowSpec {
                func: *func,
                arg: arg.as_ref().map(|value| expr_column(value)),
                partition_by: partition_by.iter().map(expr_column).collect(),
                order_by: order_by
                    .iter()
                    .map(|(expr, descending, nulls_first)| {
                        (expr_column(expr), *descending, *nulls_first)
                    })
                    .collect(),
                frame: *frame,
                alias: projection.alias.clone().unwrap_or_else(|| alias.clone()),
            });
        }
    }
    out
}

/// Output column names of a planned query, used to qualify derived tables.
pub(crate) fn plan_output_columns(plan: &PhysicalPlan) -> Vec<String> {
    match &plan.kind {
        PlanKind::Select { projections, .. } => projections
            .iter()
            .map(|projection| {
                projection.alias.clone().unwrap_or_else(|| {
                    projection
                        .expr
                        .as_ref()
                        .map_or_else(|| "*".to_owned(), expr_column)
                })
            })
            .collect(),
        PlanKind::SetOp { left, .. } => plan_output_columns(left),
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
        _ => Vec::new(),
    }
}

fn trivial_cost() -> PlanCost {
    PlanCost {
        io_cost: 1.0,
        cpu_cost: 1.0,
        estimated_rows: 0.0,
    }
}

fn describe_scan(scan: &ScanPlan, cost: PlanCost) -> String {
    format!(
        "{} est_rows={:.0} io={:.1} cpu={:.1}",
        scan.name(),
        cost.estimated_rows,
        cost.io_cost,
        cost.cpu_cost
    )
}

fn projection_fields(projections: &[Projection]) -> Vec<String> {
    let mut out = Vec::new();
    for projection in projections {
        if let Some(expr) = &projection.expr {
            collect_field_names(expr, &mut out);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn referenced_fields(projections: &[Projection], filter: Option<&ScalarExpr>) -> Vec<String> {
    let mut out = projection_fields(projections);
    if let Some(filter) = filter {
        collect_field_names(filter, &mut out);
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn collect_field_names(expr: &ScalarExpr, out: &mut Vec<String>) {
    match expr {
        ScalarExpr::Field(path) => {
            if let Some(name) = path.last() {
                out.push(name.clone());
            }
        }
        ScalarExpr::Unary { operand, .. } => collect_field_names(operand, out),
        ScalarExpr::Binary { left, right, .. } => {
            collect_field_names(left, out);
            collect_field_names(right, out);
        }
        ScalarExpr::Call { arg, .. } => collect_field_names(arg, out),
        ScalarExpr::Extended(extended) => {
            for child in extended.descriptor().1 {
                collect_field_names(child, out);
            }
        }
        ScalarExpr::Subquery {
            value: Some(value), ..
        } => collect_field_names(value, out),
        ScalarExpr::TimeBucket { ts, origin, .. } => {
            collect_field_names(ts, out);
            if let Some(origin) = origin {
                collect_field_names(origin, out);
            }
        }
        ScalarExpr::Window {
            arg,
            partition_by,
            order_by,
            ..
        } => {
            if let Some(arg) = arg {
                collect_field_names(arg, out);
            }
            for expr in partition_by {
                collect_field_names(expr, out);
            }
            for (expr, _, _) in order_by {
                collect_field_names(expr, out);
            }
        }
        _ => {}
    }
}

type VectorAggregatePlan = (
    VectorBucketSpec,
    Vec<(crate::ast::AggFunc, String, String)>,
    Vec<String>,
    Option<VectorPredicate>,
);
type VectorWindowPlan = (
    Vec<String>,
    Vec<String>,
    Vec<usize>,
    Option<VectorPredicate>,
);

fn vector_scan_supported(scan: &ScanPlan) -> bool {
    matches!(
        scan,
        ScanPlan::PointGet { .. }
            | ScanPlan::FullTableScan { .. }
            | ScanPlan::PrefixScan { .. }
            | ScanPlan::BoundedRangeScan { .. }
    )
}

fn vector_predicate(filter: Option<&ScalarExpr>) -> Option<Option<VectorPredicate>> {
    match filter {
        None => Some(None),
        Some(expr) => VectorPredicate::from_scalar(expr).map(Some),
    }
}

/// Resolves the columnar descriptors for a `GROUP BY` containing a
/// `TIME_BUCKET` projection, or returns `None` to keep the row-oriented path.
fn vector_aggregate(
    projections: &[Projection],
    group_by: &[String],
    filter: Option<&ScalarExpr>,
) -> Option<VectorAggregatePlan> {
    let predicate = vector_predicate(filter)?;
    let mut bucket = None;
    for name in group_by {
        if let Some(projection) = projections
            .iter()
            .find(|projection| projection.alias.as_deref() == Some(name.as_str()))
        {
            if let Some(ScalarExpr::TimeBucket { width, ts, origin }) = &projection.expr {
                let ScalarExpr::Field(path) = &**ts else {
                    return None;
                };
                let column = path.last()?.clone();
                let width = width_nanos(width).ok()?;
                let origin = match origin {
                    None => 0,
                    Some(expr) => match expr.eval_const().ok()? {
                        Value::Timestamp(value) => value.as_nanos(),
                        Value::Int64(value) => value,
                        _ => return None,
                    },
                };
                bucket = Some(VectorBucketSpec {
                    column,
                    alias: name.clone(),
                    width,
                    origin,
                });
            }
        }
    }
    let bucket = bucket?;
    let mut aggregates = Vec::new();
    for projection in projections {
        if let Some(ScalarExpr::Call { func, arg }) = &projection.expr {
            let ScalarExpr::Field(path) = &**arg else {
                return None;
            };
            let column = path.last()?.clone();
            let alias = projection
                .alias
                .clone()
                .unwrap_or_else(|| format!("{}({column})", func.as_str()));
            aggregates.push((*func, column, alias));
        }
    }
    if aggregates.is_empty() {
        return None;
    }
    let mut columns = referenced_fields(projections, filter);
    for name in group_by {
        if !columns.contains(name) {
            columns.push(name.clone());
        }
    }
    if !columns.contains(&bucket.column) {
        columns.push(bucket.column.clone());
    }
    Some((bucket, aggregates, columns, predicate))
}

/// Resolves projections for a columnar window plan. Returns the decode
/// columns, the base projection names, and the output column position of each
/// window spec.
fn vector_window(
    projections: &[Projection],
    specs: &[WindowSpec],
    filter: Option<&ScalarExpr>,
) -> Option<VectorWindowPlan> {
    let predicate = vector_predicate(filter)?;
    for projection in projections {
        if let Some(expr) = &projection.expr {
            if !matches!(
                expr,
                ScalarExpr::Field(_) | ScalarExpr::Const(_) | ScalarExpr::Window { .. }
            ) {
                return None;
            }
        }
    }
    let base_columns = projections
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
                    _ => "?column?".to_owned(),
                })
        })
        .collect::<Vec<_>>();
    let spec_columns = specs
        .iter()
        .map(|spec| base_columns.iter().position(|name| name == &spec.alias))
        .collect::<Option<Vec<_>>>()?;
    // Only non-window projected/filter fields are decoded. The row-oriented
    // baseline evaluates window keys and arguments over projected rows, so a
    // column used only inside `OVER (...)` deliberately stays NULL here too.
    let visible: Vec<Projection> = projections
        .iter()
        .filter(|projection| !matches!(projection.expr, Some(ScalarExpr::Window { .. })))
        .cloned()
        .collect();
    Some((
        referenced_fields(&visible, filter),
        base_columns,
        spec_columns,
        predicate,
    ))
}

/// Returns the fields to materialise when every projected/filtered field is
/// covered by the index tuple or the encoded `RecordId` (`id`).
fn covered_fields(
    projections: &[Projection],
    filter: Option<&ScalarExpr>,
    definition: &IndexDefinition,
) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    for projection in projections {
        collect_field_names(projection.expr.as_ref()?, &mut fields);
    }
    if let Some(filter) = filter {
        collect_field_names(filter, &mut fields);
    }
    fields.sort_unstable();
    fields.dedup();
    if fields
        .iter()
        .all(|field| field == "id" || definition.columns.contains(field))
    {
        Some(fields)
    } else {
        None
    }
}

fn find_field_predicate(expr: &ScalarExpr) -> Option<(PredicateKind, String, &Value)> {
    match expr {
        ScalarExpr::Binary { op, left, right } => {
            let kind = match op {
                AstBinaryOp::Eq => PredicateKind::Equal,
                AstBinaryOp::Ne => PredicateKind::NotEqual,
                AstBinaryOp::Lt => PredicateKind::Less,
                AstBinaryOp::Le => PredicateKind::LessEqual,
                AstBinaryOp::Gt => PredicateKind::Greater,
                AstBinaryOp::Ge => PredicateKind::GreaterEqual,
                _ => {
                    return find_field_predicate(left).or_else(|| find_field_predicate(right));
                }
            };
            if let (ScalarExpr::Field(path), ScalarExpr::Const(value)) = (&**left, &**right) {
                if let Some(name) = path.last() {
                    return Some((kind, name.clone(), value));
                }
            }
            if let (ScalarExpr::Const(value), ScalarExpr::Field(path)) = (&**left, &**right) {
                if let Some(name) = path.last() {
                    return Some((kind, name.clone(), value));
                }
            }
            find_field_predicate(left).or_else(|| find_field_predicate(right))
        }
        _ => None,
    }
}

fn find_matches(expr: &ScalarExpr) -> Option<(String, &str)> {
    match expr {
        ScalarExpr::Binary {
            op: AstBinaryOp::Matches,
            left,
            right,
        } => {
            if let (ScalarExpr::Field(path), ScalarExpr::Const(Value::String(query))) =
                (&**left, &**right)
            {
                return path.last().cloned().map(|field| (field, query.as_str()));
            }
            None
        }
        ScalarExpr::Binary { left, right, .. } => {
            find_matches(left).or_else(|| find_matches(right))
        }
        _ => None,
    }
}

fn find_vector(expr: &ScalarExpr) -> Option<(String, &Vec<f32>)> {
    match expr {
        ScalarExpr::Binary {
            op: AstBinaryOp::VectorDistance,
            left,
            right,
        } => {
            if let (ScalarExpr::Field(path), ScalarExpr::Vector(values)) = (&**left, &**right) {
                return path.last().cloned().map(|field| (field, values));
            }
            if let (ScalarExpr::Vector(values), ScalarExpr::Field(path)) = (&**left, &**right) {
                return path.last().cloned().map(|field| (field, values));
            }
            if let (ScalarExpr::Field(path), ScalarExpr::Const(Value::Vector(values))) =
                (&**left, &**right)
            {
                return path.last().cloned().map(|field| (field, values));
            }
            None
        }
        ScalarExpr::Binary { left, right, .. } => find_vector(left).or_else(|| find_vector(right)),
        _ => None,
    }
}

fn find_id_string(expr: &ScalarExpr) -> Option<&str> {
    find_id_predicate(expr).and_then(|(_, value)| match value {
        Value::String(value) => Some(value.as_str()),
        _ => None,
    })
}

fn find_id_predicate(expr: &ScalarExpr) -> Option<(PredicateKind, &Value)> {
    match expr {
        ScalarExpr::Binary { op, left, right } => {
            let kind = match op {
                AstBinaryOp::Eq => PredicateKind::Equal,
                AstBinaryOp::Ne => PredicateKind::NotEqual,
                AstBinaryOp::Lt => PredicateKind::Less,
                AstBinaryOp::Le => PredicateKind::LessEqual,
                AstBinaryOp::Gt => PredicateKind::Greater,
                AstBinaryOp::Ge => PredicateKind::GreaterEqual,
                _ => return find_id_predicate(left).or_else(|| find_id_predicate(right)),
            };
            if let (ScalarExpr::Field(path), ScalarExpr::Const(value)) = (&**left, &**right) {
                if path
                    .last()
                    .is_some_and(|name| name == "id" || name == "_id")
                {
                    return Some((kind, value));
                }
            }
            if let (ScalarExpr::Const(value), ScalarExpr::Field(path)) = (&**left, &**right) {
                if path
                    .last()
                    .is_some_and(|name| name == "id" || name == "_id")
                {
                    return Some((kind, value));
                }
            }
            find_id_predicate(left).or_else(|| find_id_predicate(right))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_expression_evaluation() -> Result<()> {
        let expr = ScalarExpr::Binary {
            op: AstBinaryOp::Mul,
            left: Box::new(ScalarExpr::Const(Value::Int64(6))),
            right: Box::new(ScalarExpr::Const(Value::Int64(7))),
        };
        assert_eq!(expr.eval_const()?, Value::Int64(42));
        let cmp = ScalarExpr::Binary {
            op: AstBinaryOp::Eq,
            left: Box::new(ScalarExpr::Const(Value::Int64(1))),
            right: Box::new(ScalarExpr::Const(Value::Int64(2))),
        };
        assert_eq!(cmp.eval_const()?, Value::Bool(false));
        assert!(ScalarExpr::Field(vec!["x".into()]).eval_const().is_err());
        Ok(())
    }

    #[test]
    fn scan_names_are_stable() {
        assert_eq!(ScanPlan::PointGet { key: vec![1] }.name(), "PointGet");
        assert_eq!(
            ScanPlan::FullTableScan { prefix: vec![1] }.name(),
            "FullTableScan"
        );
    }

    #[test]
    fn string_scalar_functions_follow_postgresql_null_rules() -> Result<()> {
        assert_eq!(
            eval_scalar_func(
                "CONCAT",
                &[
                    Value::String("a".into()),
                    Value::Null,
                    Value::Int64(2),
                    Value::String("b".into()),
                ]
            )?,
            Value::String("a2b".into())
        );
        assert_eq!(
            eval_scalar_func("CONCAT", &[Value::Null, Value::Null])?,
            Value::String(String::new())
        );
        assert_eq!(
            eval_scalar_func(
                "CONCAT_WS",
                &[
                    Value::String(",".into()),
                    Value::String("a".into()),
                    Value::Null,
                    Value::String("b".into()),
                ]
            )?,
            Value::String("a,b".into())
        );
        assert_eq!(
            eval_scalar_func("CONCAT_WS", &[Value::Null, Value::String("a".into())])?,
            Value::Null
        );
        assert_eq!(
            eval_scalar_func(
                "REPLACE",
                &[
                    Value::String("abcabc".into()),
                    Value::String("bc".into()),
                    Value::String("X".into()),
                ]
            )?,
            Value::String("aXaX".into())
        );
        assert_eq!(
            eval_scalar_func("LEFT", &[Value::String("abcdef".into()), Value::Int64(2)])?,
            Value::String("ab".into())
        );
        assert_eq!(
            eval_scalar_func("LEFT", &[Value::String("abcdef".into()), Value::Int64(-2)])?,
            Value::String("abcd".into())
        );
        assert_eq!(
            eval_scalar_func("RIGHT", &[Value::String("abcdef".into()), Value::Int64(-2)])?,
            Value::String("cdef".into())
        );
        assert_eq!(
            eval_scalar_func(
                "LPAD",
                &[
                    Value::String("hi".into()),
                    Value::Int64(5),
                    Value::String("xy".into()),
                ]
            )?,
            Value::String("xyxhi".into())
        );
        assert_eq!(
            eval_scalar_func(
                "STRPOS",
                &[Value::String("Takyon".into()), Value::String("kyo".into()),]
            )?,
            Value::Int64(3)
        );
        assert_eq!(
            eval_scalar_func(
                "SPLIT_PART",
                &[
                    Value::String("a,b,c".into()),
                    Value::String(",".into()),
                    Value::Int64(-1),
                ]
            )?,
            Value::String("c".into())
        );
        assert_eq!(
            eval_scalar_func("INITCAP", &[Value::String("hello WORLD".into())])?,
            Value::String("Hello World".into())
        );
        assert_eq!(
            eval_scalar_func("REVERSE", &[Value::String("abc".into())])?,
            Value::String("cba".into())
        );
        Ok(())
    }

    #[test]
    fn math_scalar_functions_follow_postgresql_rules() -> Result<()> {
        assert_eq!(
            eval_scalar_func("MOD", &[Value::Int64(-7), Value::Int64(3)])?,
            Value::Int64(-1)
        );
        assert_eq!(
            eval_scalar_func("DIV", &[Value::Int64(-7), Value::Int64(3)])?,
            Value::Int64(-2)
        );
        assert_eq!(
            eval_scalar_func("POWER", &[Value::Float64(2.0), Value::Float64(3.0)])?,
            Value::Float64(8.0)
        );
        assert_eq!(
            eval_scalar_func("SQRT", &[Value::Float64(9.0)])?,
            Value::Float64(3.0)
        );
        assert_eq!(
            eval_scalar_func("SIGN", &[Value::Int64(-4)])?,
            Value::Int64(-1)
        );
        assert_eq!(
            eval_scalar_func("SIGN", &[Value::Float64(0.0)])?,
            Value::Float64(0.0)
        );
        assert_eq!(
            eval_scalar_func("TRUNC", &[Value::Float64(42.89), Value::Int64(1)])?,
            Value::Float64(42.8)
        );
        assert_eq!(
            eval_scalar_func("LOG", &[Value::Float64(100.0)])?,
            Value::Float64(2.0)
        );
        assert_eq!(
            eval_scalar_func("PI", &[])?,
            Value::Float64(std::f64::consts::PI)
        );
        assert_eq!(
            eval_scalar_func("SIN", &[Value::Float64(0.0)])?,
            Value::Float64(0.0)
        );
        assert_eq!(eval_scalar_func("SQRT", &[Value::Null])?, Value::Null);
        assert!(eval_scalar_func("SQRT", &[Value::Float64(-1.0)]).is_err());
        assert!(eval_scalar_func("MOD", &[Value::Int64(1), Value::Int64(0)]).is_err());
        assert!(eval_scalar_func("LN", &[Value::Float64(0.0)]).is_err());
        assert!(eval_scalar_func("PI", &[Value::Int64(1)]).is_err());
        Ok(())
    }
}
