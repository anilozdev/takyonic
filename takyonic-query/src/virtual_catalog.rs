//! Virtual `pg_catalog` and `information_schema` relations.
//!
//! Rows are synthesised from the live [`Catalog`] and [`StatsStore`] on every
//! query — no duplicate system rows are persisted to storage. The planner
//! routes these sources to a `ScanPlan::VirtualRows` carrying the materialised
//! rows, so the existing projection/filter/sort/limit bytecode works unchanged.

use takyonic_core::{FieldType, Value};

use crate::catalog::{normalize_name, Catalog};
use crate::error::{QueryError, Result};
use crate::stats::StatsStore;

/// Namespace OIDs advertised to ORM introspection.
pub const NS_PG_CATALOG: i64 = 11;
/// OID of the implicit `public` schema.
pub const NS_PUBLIC: i64 = 2200;
/// OID of the `information_schema` schema.
pub const NS_INFORMATION_SCHEMA: i64 = 13211;

/// A virtual system relation resolvable by schema-qualified name.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum VirtualRelation {
    /// `pg_catalog.pg_namespace`
    PgNamespace,
    /// `pg_catalog.pg_type`
    PgType,
    /// `pg_catalog.pg_class`
    PgClass,
    /// `pg_catalog.pg_attribute`
    PgAttribute,
    /// `pg_catalog.pg_index`
    PgIndex,
    /// `information_schema.tables`
    InformationSchemaTables,
    /// `information_schema.columns`
    InformationSchemaColumns,
}

impl VirtualRelation {
    /// Resolves a source name, stripping an optional `pg_catalog.` /
    /// `information_schema.` / `public.` qualifier and ignoring case.
    #[must_use]
    pub fn resolve(name: &str) -> Option<Self> {
        let lowered = normalize_name(name);
        let bare = lowered
            .strip_prefix("pg_catalog.")
            .or_else(|| lowered.strip_prefix("information_schema."))
            .or_else(|| lowered.strip_prefix("public."))
            .unwrap_or(&lowered);
        match bare {
            "pg_namespace" | "namespace" => Some(Self::PgNamespace),
            "pg_type" | "type" => Some(Self::PgType),
            "pg_class" | "class" => Some(Self::PgClass),
            "pg_attribute" | "attribute" => Some(Self::PgAttribute),
            "pg_index" | "index" => Some(Self::PgIndex),
            "tables" if lowered.starts_with("information_schema.") => Some(Self::InformationSchemaTables),
            "columns" if lowered.starts_with("information_schema.") => Some(Self::InformationSchemaColumns),
            _ => None,
        }
    }

    /// Column names in the order materialised by [`Self::rows`].
    #[must_use]
    pub fn columns(self) -> Vec<String> {
        let names: &[&str] = match self {
            Self::PgNamespace => &["oid", "nspname", "nspowner"],
            Self::PgType => &[
                "oid", "typname", "typnamespace", "typlen", "typtype", "typcategory",
                "typbasetype", "typelem",
            ],
            Self::PgClass => &[
                "oid", "relname", "relnamespace", "relkind", "reltuples", "relnatts",
                "relhasindex",
            ],
            Self::PgAttribute => &[
                "attrelid", "attname", "atttypid", "attlen", "attnum", "attnotnull",
                "atthasdef", "attisdropped",
            ],
            Self::PgIndex => &[
                "indexrelid", "indrelid", "indnatts", "indisunique", "indisprimary", "indkey",
            ],
            Self::InformationSchemaTables => &["table_catalog", "table_schema", "table_name", "table_type"],
            Self::InformationSchemaColumns => &[
                "table_catalog", "table_schema", "table_name", "column_name",
                "ordinal_position", "data_type", "is_nullable",
            ],
        };
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// Materialises the relation from live catalog metadata.
    pub fn rows(self, catalog: &Catalog, stats: &StatsStore) -> Result<Vec<Vec<Value>>> {
        match self {
            Self::PgNamespace => Ok(vec![
                row(&[v(NS_PG_CATALOG), s("pg_catalog"), v(10)]),
                row(&[v(NS_PUBLIC), s("public"), v(10)]),
                row(&[v(NS_INFORMATION_SCHEMA), s("information_schema"), v(10)]),
            ]),
            Self::PgType => Ok(pg_types()),
            Self::PgClass => self.pg_class(catalog, stats),
            Self::PgAttribute => self.pg_attribute(catalog),
            Self::PgIndex => self.pg_index(catalog),
            Self::InformationSchemaTables => {
                let mut out = Vec::new();
                for table in catalog.list()? {
                    out.push(row(&[
                        s("takyonic"),
                        s("public"),
                        s(&table.name),
                        s("BASE TABLE"),
                    ]));
                }
                Ok(out)
            }
            Self::InformationSchemaColumns => self.information_schema_columns(catalog),
        }
    }

    fn pg_class(&self, catalog: &Catalog, stats: &StatsStore) -> Result<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        for table in catalog.list()? {
            let tuples = stats.load(&table.name).map_or(0, |value| value.row_count);
            out.push(row(&[
                v(class_oid(table.id.as_u32())),
                s(&table.name),
                v(NS_PUBLIC),
                s("r"),
                v(tuples.min(i64::MAX as u64) as i64),
                v(table.fields.len() as i64),
                b(!catalog.list_indexes(Some(&table.name))?.is_empty()),
            ]));
        }
        for index in catalog.list_indexes(None)? {
            out.push(row(&[
                v(index_oid(&index.name)),
                s(&index.name),
                v(NS_PUBLIC),
                s("i"),
                v(0),
                v(index.columns.len() as i64),
                b(false),
            ]));
        }
        Ok(out)
    }

    fn pg_attribute(&self, catalog: &Catalog) -> Result<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        for table in catalog.list()? {
            for (position, field) in table.fields.iter().enumerate() {
                let (oid, length, _) = pg_type(field.field_type);
                out.push(row(&[
                    v(class_oid(table.id.as_u32())),
                    s(&field.name),
                    v(oid),
                    v(length),
                    v(position as i64 + 1),
                    b(!field.nullable),
                    b(false),
                    b(false),
                ]));
            }
        }
        Ok(out)
    }

    fn pg_index(&self, catalog: &Catalog) -> Result<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        for index in catalog.list_indexes(None)? {
            let table = catalog.get(&index.table)?;
            let keys = index
                .columns
                .iter()
                .enumerate()
                .map(|(position, _)| (position + 1).to_string())
                .collect::<Vec<_>>()
                .join(" ");
            out.push(row(&[
                v(index_oid(&index.name)),
                v(table.map_or(0, |value| class_oid(value.id.as_u32()))),
                v(index.columns.len() as i64),
                b(index.unique),
                b(false),
                s(&keys),
            ]));
        }
        Ok(out)
    }

    fn information_schema_columns(&self, catalog: &Catalog) -> Result<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        for table in catalog.list()? {
            for (position, field) in table.fields.iter().enumerate() {
                let (_, _, type_name) = pg_type(field.field_type);
                out.push(row(&[
                    s("takyonic"),
                    s("public"),
                    s(&table.name),
                    s(&field.name),
                    v(position as i64 + 1),
                    s(type_name),
                    s(if field.nullable { "YES" } else { "NO" }),
                ]));
            }
        }
        Ok(out)
    }
}

fn row(values: &[Value]) -> Vec<Value> {
    values.to_vec()
}

fn v(number: i64) -> Value {
    Value::Int64(number)
}

fn s(text: &str) -> Value {
    Value::String(text.to_owned())
}

fn b(flag: bool) -> Value {
    Value::Bool(flag)
}

/// Stable relation OID derived from a table id.
#[must_use]
pub fn class_oid(table_id: u32) -> i64 {
    16_384 + i64::from(table_id)
}

/// Stable relation OID derived from an index name (FNV-1a).
#[must_use]
pub fn index_oid(name: &str) -> i64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in normalize_name(name).bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    100_000 + (hash % 100_000) as i64
}

const fn pg_type(field: FieldType) -> (i64, i64, &'static str) {
    match field {
        FieldType::Bool => (16, 1, "bool"),
        FieldType::Bytes => (17, -1, "bytea"),
        FieldType::Int64 => (20, 8, "int8"),
        FieldType::String => (25, -1, "text"),
        FieldType::Float64 => (701, 8, "float8"),
        FieldType::Decimal => (1700, -1, "numeric"),
        FieldType::Timestamp => (1114, 8, "timestamp"),
        FieldType::RecordId => (2205, -1, "regclass"),
        FieldType::Vector => (25, -1, "text"),
        FieldType::Null => (25, -1, "text"),
    }
}

const TYPE_ROWS: &[(i64, &str, i64, i64, &str, &str)] = &[
    (16, "bool", 1, 1, "b", "b"),
    (17, "bytea", 1, -1, "b", "U"),
    (20, "int8", 8, 8, "b", "N"),
    (21, "int2", 2, 2, "b", "N"),
    (23, "int4", 4, 4, "b", "N"),
    (25, "text", -1, -1, "b", "S"),
    (700, "float4", 4, 4, "b", "N"),
    (701, "float8", 8, 8, "b", "N"),
    (1114, "timestamp", 8, 8, "d", "D"),
    (1184, "timestamptz", 8, 8, "d", "D"),
    (1700, "numeric", -1, -1, "b", "N"),
    (2205, "regclass", 4, 4, "b", "O"),
    (2206, "regtype", 4, 4, "b", "O"),
];

fn pg_types() -> Vec<Vec<Value>> {
    TYPE_ROWS
        .iter()
        .map(|(oid, name, length, typlen, category, _)| {
            row(&[
                v(*oid),
                s(name),
                v(NS_PG_CATALOG),
                v(*typlen),
                s("b"),
                s(category),
                v(0),
                v(*length),
            ])
        })
        .collect()
}

/// Maps a Takyonic field type to the PostgreSQL OID advertised by pgwire.
#[must_use]
pub const fn field_oid(field: FieldType) -> i64 {
    pg_type(field).0
}

/// Rejects a relation name that is a virtual catalog but cannot be resolved.
pub fn ensure_user_relation(name: &str) -> Result<()> {
    if VirtualRelation::resolve(name).is_some() {
        return Err(QueryError::Semantic {
            message: format!("virtual relation '{name}' is read-only and cannot be modified"),
        });
    }
    Ok(())
}
