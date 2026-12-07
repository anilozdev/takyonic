//! Persistent system catalog and schema enforcement.

use takyonic_core::{FieldType, RecordId, SchemaMode, TableId, Value};
use takyonic_storage::{StorageEngine, Transaction};

use crate::cache::MetadataCache;
use crate::error::{QueryError, Result};
use crate::row::{encode_row, RowView};

/// Rewrites stored records so renamed/dropped column names are reflected in
/// historical rows too (ADD COLUMN defaults remain lazy and untouched).
fn rewrite_record_fields(
    tx: &mut Transaction,
    table_id: TableId,
    transform: impl Fn(Vec<(String, Value)>) -> Vec<(String, Value)>,
) -> Result<()> {
    let prefix = table_record_prefix(table_id);
    let entries = tx.prefix_scan(&prefix, usize::MAX)?;
    for entry in entries {
        let Some(bytes) = entry.value else { continue };
        let fields = RowView::new(&bytes)?.fields()?;
        let rewritten = transform(fields);
        tx.put(entry.key, encode_row(&rewritten)?)?;
    }
    Ok(())
}

/// Reserved prefix for all system metadata keys.
pub const SYSTEM_PREFIX: &[u8] = b"_sys/";
/// Reserved prefix for catalog entries.
pub const CATALOG_PREFIX: &[u8] = b"_sys/catalog/";
/// Prefix of per-table catalog entries.
pub const CATALOG_TABLE_PREFIX: &[u8] = b"_sys/catalog/table/";
/// Key holding the next table identifier.
pub const CATALOG_NEXT_ID_KEY: &[u8] = b"_sys/catalog/next_id";
/// Prefix of persisted table statistics.
pub const STATS_PREFIX: &[u8] = b"_sys/stats/";
/// Prefix of per-table statistics entries.
pub const STATS_TABLE_PREFIX: &[u8] = b"_sys/stats/table/";
/// Prefix of persisted index definitions.
pub const INDEX_DEFINITION_PREFIX: &[u8] = b"_sys/catalog/index/";
/// Prefix of lazy default values for columns added by `ALTER TABLE`.
pub const CATALOG_DEFAULT_PREFIX: &[u8] = b"_sys/catalog/default/";
/// Index definition magic bytes (`"QTID"`).
pub const INDEX_DEFINITION_MAGIC: [u8; 4] = *b"QTID";
/// Catalog record magic bytes (`"QTBL"`).
pub const CATALOG_MAGIC: [u8; 4] = *b"QTBL";
/// Catalog record format version.
pub const CATALOG_VERSION: u8 = 1;

/// Returns the canonical lowercase table name used in system keys.
#[must_use]
pub fn normalize_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Catalog key for a table.
#[must_use]
pub fn catalog_key(name: &str) -> Vec<u8> {
    let mut key = CATALOG_TABLE_PREFIX.to_vec();
    key.extend_from_slice(normalize_name(name).as_bytes());
    key
}

/// Statistics key for a table.
#[must_use]
pub fn stats_key(name: &str) -> Vec<u8> {
    let mut key = STATS_TABLE_PREFIX.to_vec();
    key.extend_from_slice(normalize_name(name).as_bytes());
    key
}

/// Deterministic storage-key prefix for every row of a table.
#[must_use]
pub fn table_record_prefix(id: TableId) -> Vec<u8> {
    id.to_be_bytes().to_vec()
}

/// Builds the full storage key of a direct `table:id` record.
pub fn record_key(id: TableId, key: &str) -> Result<Vec<u8>> {
    RecordId::new(id, key.as_bytes())
        .encode_key()
        .map_err(QueryError::from)
}

/// Declared field definition in a table schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldSchema {
    /// Field name.
    pub name: String,
    /// Declared value type.
    pub field_type: FieldType,
    /// Whether the field may be null.
    pub nullable: bool,
}

/// A resolved schema change applied by `Catalog::alter_schema`.
#[derive(Clone, Debug, PartialEq)]
pub enum SchemaAction {
    /// Append a column and optionally register a lazy default value.
    AddColumn {
        /// Field schema to append.
        field: FieldSchema,
        /// Default for historical rows missing the field.
        default: Option<Value>,
        /// Skip when the column already exists.
        if_not_exists: bool,
    },
    /// Remove a column.
    DropColumn {
        /// Normalised column name.
        name: String,
        /// Skip when the column is absent.
        if_exists: bool,
    },
    /// Rename a column in place.
    RenameColumn {
        /// Existing name.
        old: String,
        /// New name.
        new: String,
    },
    /// Rename the table itself.
    RenameTable {
        /// New table name.
        new: String,
    },
}

/// Persistent table metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableMeta {
    /// Numeric table identifier.
    pub id: TableId,
    /// Normalised table name.
    pub name: String,
    /// Schema enforcement mode.
    pub mode: SchemaMode,
    /// Declared fields in definition order.
    pub fields: Vec<FieldSchema>,
}

impl TableMeta {
    /// Serialises metadata as
    /// `[magic][version][mode][table_id u32 LE][count u32]`
    /// followed by `[name_len u32][name][type_tag u8][nullable u8]` per field.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(&CATALOG_MAGIC);
        out.push(CATALOG_VERSION);
        let mode_byte = match self.mode {
            SchemaMode::Strict => 0_u8,
            SchemaMode::Hybrid => 1,
            SchemaMode::Flexible => 2,
        };
        out.push(mode_byte);
        out.extend_from_slice(&self.id.as_u32().to_le_bytes());
        let count = u32::try_from(self.fields.len()).map_err(|_| QueryError::Internal {
            message: "too many fields".into(),
        })?;
        out.extend_from_slice(&count.to_le_bytes());
        for field in &self.fields {
            let name_len = u32::try_from(field.name.len()).map_err(|_| QueryError::Internal {
                message: "field name too long".into(),
            })?;
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(field.name.as_bytes());
            out.push(field.field_type.tag());
            out.push(u8::from(field.nullable));
        }
        Ok(out)
    }

    /// Decodes metadata, rejecting truncated or malformed records.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 14 || bytes[0..4] != CATALOG_MAGIC {
            return Err(QueryError::Semantic {
                message: "invalid catalog record".to_owned(),
            });
        }
        if bytes[4] != CATALOG_VERSION {
            return Err(QueryError::Semantic {
                message: format!("unsupported catalog version {}", bytes[4]),
            });
        }
        let mode = match bytes[5] {
            0 => SchemaMode::Strict,
            1 => SchemaMode::Hybrid,
            2 => SchemaMode::Flexible,
            other => {
                return Err(QueryError::Semantic {
                    message: format!("unknown schema mode byte {other}"),
                })
            }
        };
        let id = TableId::new(u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]));
        let count = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
        let mut cursor = 14_usize;
        let mut fields = Vec::with_capacity(count);
        for _ in 0..count {
            let len = read_u32(bytes, cursor)? as usize;
            cursor += 4;
            let name_bytes = take(bytes, &mut cursor, len)?;
            let name =
                String::from_utf8(name_bytes.to_vec()).map_err(|_| QueryError::Semantic {
                    message: "catalog field name is not UTF-8".to_owned(),
                })?;
            let tag = *bytes.get(cursor).ok_or_else(|| QueryError::Semantic {
                message: "truncated catalog field type".to_owned(),
            })?;
            let nullable = *bytes.get(cursor + 1).ok_or_else(|| QueryError::Semantic {
                message: "truncated catalog nullability".to_owned(),
            })?;
            cursor += 2;
            fields.push(FieldSchema {
                name,
                field_type: FieldType::from_tag(tag)?,
                nullable: nullable != 0,
            });
        }
        if cursor != bytes.len() {
            return Err(QueryError::Semantic {
                message: "trailing bytes in catalog record".to_owned(),
            });
        }
        Ok(Self {
            id,
            name: String::new(),
            mode,
            fields,
        })
    }

    /// Validates a set of named values against this schema.
    pub fn validate(&self, values: &[(String, Value)]) -> Result<()> {
        for (name, value) in values {
            if let Some(field) = self.fields.iter().find(|field| field.name == *name) {
                if value.is_null() {
                    if !field.nullable {
                        return Err(QueryError::Semantic {
                            message: format!("field '{}' is not nullable", field.name),
                        });
                    }
                } else if value.field_type() != field.field_type {
                    return Err(QueryError::Semantic {
                        message: format!(
                            "field '{}' expects {}, got {}",
                            field.name,
                            field.field_type,
                            value.field_type()
                        ),
                    });
                }
            } else if self.mode == SchemaMode::Strict {
                return Err(QueryError::Semantic {
                    message: format!("undeclared field '{name}' in STRICT table '{}'", self.name),
                });
            }
        }

        for field in &self.fields {
            let present = values.iter().any(|(name, _)| name == &field.name);
            if !present {
                match self.mode {
                    SchemaMode::Strict => {
                        return Err(QueryError::Semantic {
                            message: format!("missing required field '{}'", field.name),
                        })
                    }
                    SchemaMode::Hybrid if !field.nullable => {
                        return Err(QueryError::Semantic {
                            message: format!("missing required field '{}'", field.name),
                        })
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

/// Persisted index definition in the system catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDefinition {
    /// Index name.
    pub name: String,
    /// Owning table name.
    pub table: String,
    /// Owning table id.
    pub table_id: TableId,
    /// Index kind.
    pub kind: crate::ast::IndexKind,
    /// Indexed columns.
    pub columns: Vec<String>,
    /// UNIQUE constraint flag.
    pub unique: bool,
    /// Vector metric name.
    pub metric: Option<String>,
    /// Vector dimensions.
    pub dims: Option<u32>,
}

impl IndexDefinition {
    /// Serialises the definition.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        use crate::ast::IndexKind;
        let mut out = INDEX_DEFINITION_MAGIC.to_vec();
        out.push(1);
        out.push(u8::from(self.unique));
        out.push(match self.kind {
            IndexKind::Secondary => 0,
            IndexKind::FullText => 1,
            IndexKind::Vector => 2,
        });
        out.extend_from_slice(&self.table_id.as_u32().to_le_bytes());
        out.extend_from_slice(&self.dims.unwrap_or(0).to_le_bytes());
        let write_string = |out: &mut Vec<u8>, value: &str| {
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
            out.extend_from_slice(value.as_bytes());
        };
        write_string(&mut out, &self.name);
        write_string(&mut out, &self.table);
        if let Some(metric) = &self.metric {
            write_string(&mut out, metric);
        } else {
            out.extend_from_slice(&0_u32.to_le_bytes());
        }
        out.extend_from_slice(&(self.columns.len() as u32).to_le_bytes());
        for column in &self.columns {
            write_string(&mut out, column);
        }
        Ok(out)
    }

    /// Decodes a definition.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        use crate::ast::IndexKind;
        if bytes.len() < 18 || bytes[0..4] != INDEX_DEFINITION_MAGIC || bytes[4] != 1 {
            return Err(QueryError::Semantic {
                message: "invalid index definition".into(),
            });
        }
        let unique = bytes[5] != 0;
        let kind = match bytes[6] {
            0 => IndexKind::Secondary,
            1 => IndexKind::FullText,
            2 => IndexKind::Vector,
            _ => {
                return Err(QueryError::Semantic {
                    message: "unknown index kind".into(),
                })
            }
        };
        let table_id = TableId::new(read_u32(bytes, 7)?);
        let dims_raw = read_u32(bytes, 11)?;
        let mut cursor = 15;
        let read_string = |bytes: &[u8], cursor: &mut usize| -> Result<String> {
            let len = take_u32(bytes, cursor)? as usize;
            let value = bytes
                .get(*cursor..*cursor + len)
                .ok_or_else(|| QueryError::Semantic {
                    message: "truncated index definition".into(),
                })?;
            *cursor += len;
            String::from_utf8(value.to_vec()).map_err(|_| QueryError::Semantic {
                message: "invalid index string".into(),
            })
        };
        let name = read_string(bytes, &mut cursor)?;
        let table = read_string(bytes, &mut cursor)?;
        let metric = read_string(bytes, &mut cursor)?;
        let count = take_u32(bytes, &mut cursor)? as usize;
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            columns.push(read_string(bytes, &mut cursor)?);
        }
        if cursor != bytes.len() {
            return Err(QueryError::Semantic {
                message: "trailing index bytes".into(),
            });
        }
        Ok(Self {
            name,
            table,
            table_id,
            kind,
            columns,
            unique,
            metric: if metric.is_empty() {
                None
            } else {
                Some(metric)
            },
            dims: if dims_raw == 0 { None } else { Some(dims_raw) },
        })
    }
}

/// Catalog key for an index definition.
#[must_use]
pub fn index_definition_key(name: &str) -> Vec<u8> {
    let mut key = INDEX_DEFINITION_PREFIX.to_vec();
    key.extend_from_slice(normalize_name(name).as_bytes());
    key
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32> {
    let mut cursor = at;
    let slice = take(bytes, &mut cursor, 4)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32> {
    let slice = take(bytes, cursor, 4)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn take<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| QueryError::Semantic {
            message: "catalog length overflow".to_owned(),
        })?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| QueryError::Semantic {
            message: "truncated catalog record".to_owned(),
        })?;
    *cursor = end;
    Ok(slice)
}

/// Persistent catalog backed by reserved keys in the storage engine.
#[derive(Clone)]
pub struct Catalog {
    engine: StorageEngine,
    cache: MetadataCache,
}

impl Catalog {
    /// Attaches a catalog to a storage engine with its own metadata cache.
    #[must_use]
    pub fn new(engine: StorageEngine) -> Self {
        Self {
            engine,
            cache: MetadataCache::new(),
        }
    }

    /// Attaches a catalog to a storage engine and a shared metadata cache.
    #[must_use]
    pub fn with_cache(engine: StorageEngine, cache: MetadataCache) -> Self {
        Self { engine, cache }
    }

    /// Reads a table definition from the in-memory catalog snapshot.
    pub fn get(&self, name: &str) -> Result<Option<TableMeta>> {
        let normalized = normalize_name(name);
        Ok(self
            .list()?
            .into_iter()
            .find(|meta| meta.name == normalized))
    }

    /// Returns the next table id without modifying the catalog.
    pub fn peek_next_id(&self) -> Result<u32> {
        let tx = self.engine.begin_read_only();
        let bytes = tx.get(CATALOG_NEXT_ID_KEY)?;
        tx.rollback()?;
        Ok(match bytes {
            Some(bytes) if bytes.len() == 4 => {
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
            }
            _ => 1,
        })
    }

    /// Reads a table definition or reports a semantic error.
    pub fn require(&self, name: &str) -> Result<TableMeta> {
        self.get(name)?.ok_or_else(|| QueryError::NotFound {
            message: format!("table '{name}' does not exist"),
        })
    }

    /// Creates a table definition atomically.
    pub fn create(
        &self,
        name: &str,
        mode: SchemaMode,
        fields: Vec<FieldSchema>,
    ) -> Result<TableMeta> {
        let normalized = normalize_name(name);
        let key = catalog_key(&normalized);
        if self.get(&normalized)?.is_some() {
            return Err(QueryError::Semantic {
                message: format!("table '{normalized}' already exists"),
            });
        }
        let mut tx = self.engine.begin_read_write();
        if tx.get(&key)?.is_some() {
            tx.rollback()?;
            return Err(QueryError::Semantic {
                message: format!("table '{normalized}' already exists"),
            });
        }
        let next_id = match tx.get(CATALOG_NEXT_ID_KEY)? {
            Some(bytes) if bytes.len() == 4 => {
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
            }
            _ => 1,
        };
        let meta = TableMeta {
            id: TableId::new(next_id),
            name: normalized.clone(),
            mode,
            fields,
        };
        tx.put(
            CATALOG_NEXT_ID_KEY.to_vec(),
            (next_id.saturating_add(1)).to_le_bytes(),
        )?;
        tx.put(key, meta.to_bytes()?)?;
        tx.commit()?;
        self.cache.invalidate();
        Ok(meta)
    }

    /// Drops a table definition and its statistics.
    pub fn drop(&self, name: &str) -> Result<()> {
        self.require(name)?;
        let mut tx = self.engine.begin_read_write();
        tx.delete(catalog_key(name))?;
        tx.delete(stats_key(name))?;
        tx.commit()?;
        self.cache.invalidate();
        Ok(())
    }

    /// Returns lazy defaults for columns added after rows were written.
    pub fn defaults(&self, table_id: TableId) -> Result<Vec<(String, Value)>> {
        let mut prefix = CATALOG_DEFAULT_PREFIX.to_vec();
        prefix.extend_from_slice(&table_id.to_be_bytes());
        prefix.push(b'/');
        let tx = self.engine.begin_read_only();
        let entries = tx.prefix_scan(&prefix, usize::MAX)?;
        tx.rollback()?;
        let mut out = Vec::new();
        for entry in entries {
            let column = String::from_utf8_lossy(
                entry
                    .key
                    .as_slice()
                    .strip_prefix(prefix.as_slice())
                    .unwrap_or(&entry.key),
            )
            .into_owned();
            if let Some(bytes) = entry.value {
                let fields = RowView::new(&bytes)?.fields()?;
                if let Some((_, value)) = fields.first() {
                    out.push((column, value.clone()));
                }
            }
        }
        Ok(out)
    }

    /// Applies a resolved schema evolution atomically and invalidates caches.
    pub fn alter_schema(&self, name: &str, action: &SchemaAction) -> Result<()> {
        let current = self.require(name)?;
        let mut tx = self.engine.begin_read_write();
        match action {
            SchemaAction::AddColumn {
                field,
                default,
                if_not_exists,
            } => {
                let normalized = normalize_name(&field.name);
                if current
                    .fields
                    .iter()
                    .any(|existing| normalize_name(&existing.name) == normalized)
                {
                    if *if_not_exists {
                        tx.rollback()?;
                        self.cache.invalidate();
                        return Ok(());
                    }
                    return Err(QueryError::Semantic {
                        message: format!("column '{normalized}' already exists"),
                    });
                }
                if !field.nullable && default.is_none() {
                    return Err(QueryError::Semantic {
                        message: format!(
                            "cannot add NOT NULL column '{normalized}' without a DEFAULT"
                        ),
                    });
                }
                let mut meta = current.clone();
                meta.fields.push(field.clone());
                tx.put(catalog_key(name), meta.to_bytes()?)?;
                if let Some(value) = default {
                    let mut key = CATALOG_DEFAULT_PREFIX.to_vec();
                    key.extend_from_slice(&meta.id.to_be_bytes());
                    key.push(b'/');
                    key.extend_from_slice(normalized.as_bytes());
                    tx.put(key, encode_row(&[("default".to_owned(), value.clone())])?)?;
                }
            }
            SchemaAction::DropColumn {
                name: column,
                if_exists,
            } => {
                let normalized = normalize_name(column);
                if !current
                    .fields
                    .iter()
                    .any(|field| normalize_name(&field.name) == normalized)
                {
                    if *if_exists {
                        tx.rollback()?;
                        self.cache.invalidate();
                        return Ok(());
                    }
                    return Err(QueryError::Semantic {
                        message: format!("column '{normalized}' does not exist"),
                    });
                }
                if normalized == "id" {
                    return Err(QueryError::Semantic {
                        message: "cannot drop the primary key column 'id'".to_owned(),
                    });
                }
                if self.load_indexes()?.iter().any(|index| {
                    index.table == current.name
                        && index
                            .columns
                            .iter()
                            .any(|c| normalize_name(c) == normalized)
                }) {
                    return Err(QueryError::Semantic {
                        message: format!(
                            "cannot drop column '{normalized}' because an index references it"
                        ),
                    });
                }
                let mut meta = current.clone();
                meta.fields
                    .retain(|field| normalize_name(&field.name) != normalized);
                tx.put(catalog_key(name), meta.to_bytes()?)?;
                let mut default_key = CATALOG_DEFAULT_PREFIX.to_vec();
                default_key.extend_from_slice(&meta.id.to_be_bytes());
                default_key.push(b'/');
                default_key.extend_from_slice(normalized.as_bytes());
                tx.delete(default_key)?;
                rewrite_record_fields(&mut tx, meta.id, |fields| {
                    fields
                        .into_iter()
                        .filter(|(name, _)| normalize_name(name) != normalized)
                        .collect()
                })?;
            }
            SchemaAction::RenameColumn { old, new } => {
                let old_name = normalize_name(old);
                let new_name = normalize_name(new);
                if !current
                    .fields
                    .iter()
                    .any(|field| normalize_name(&field.name) == old_name)
                {
                    return Err(QueryError::Semantic {
                        message: format!("column '{old_name}' does not exist"),
                    });
                }
                if current
                    .fields
                    .iter()
                    .any(|field| normalize_name(&field.name) == new_name)
                {
                    return Err(QueryError::Semantic {
                        message: format!("column '{new_name}' already exists"),
                    });
                }
                let mut meta = current.clone();
                for field in &mut meta.fields {
                    if normalize_name(&field.name) == old_name {
                        field.name = new_name.clone();
                    }
                }
                tx.put(catalog_key(name), meta.to_bytes()?)?;
                rewrite_record_fields(&mut tx, meta.id, |fields| {
                    fields
                        .into_iter()
                        .map(|(field, value)| {
                            if normalize_name(&field) == old_name {
                                (new_name.clone(), value)
                            } else {
                                (field, value)
                            }
                        })
                        .collect()
                })?;
                for mut index in self.load_indexes()? {
                    if index.table == current.name {
                        let mut changed = false;
                        for column in &mut index.columns {
                            if normalize_name(column) == old_name {
                                *column = new_name.clone();
                                changed = true;
                            }
                        }
                        if changed {
                            tx.put(index_definition_key(&index.name), index.to_bytes()?)?;
                        }
                    }
                }
                let mut old_default = CATALOG_DEFAULT_PREFIX.to_vec();
                old_default.extend_from_slice(&meta.id.to_be_bytes());
                old_default.push(b'/');
                old_default.extend_from_slice(old_name.as_bytes());
                if let Some(bytes) = tx.get(&old_default)? {
                    tx.delete(old_default)?;
                    let mut new_default = CATALOG_DEFAULT_PREFIX.to_vec();
                    new_default.extend_from_slice(&meta.id.to_be_bytes());
                    new_default.push(b'/');
                    new_default.extend_from_slice(new_name.as_bytes());
                    tx.put(new_default, bytes)?;
                }
            }
            SchemaAction::RenameTable { new } => {
                let new_name = normalize_name(new);
                if new_name != current.name && self.get(&new_name)?.is_some() {
                    return Err(QueryError::Semantic {
                        message: format!("table '{new_name}' already exists"),
                    });
                }
                let mut meta = current.clone();
                meta.name = new_name.clone();
                tx.delete(catalog_key(name))?;
                tx.put(catalog_key(&new_name), meta.to_bytes()?)?;
                let old_stats = tx.get(&stats_key(name))?;
                tx.delete(stats_key(name))?;
                if let Some(bytes) = old_stats {
                    tx.put(stats_key(&new_name), bytes)?;
                }
                for mut index in self.load_indexes()? {
                    if index.table == current.name {
                        index.table = new_name.clone();
                        tx.put(index_definition_key(&index.name), index.to_bytes()?)?;
                    }
                }
            }
        }
        tx.commit()?;
        self.cache.invalidate();
        Ok(())
    }

    fn load_tables(&self) -> Result<Vec<TableMeta>> {
        let tx = self.engine.begin_read_only();
        let entries = tx.prefix_scan(CATALOG_TABLE_PREFIX, usize::MAX)?;
        tx.rollback()?;
        let mut tables = Vec::with_capacity(entries.len());
        for entry in entries {
            let mut meta = TableMeta::from_bytes(&entry.value.unwrap_or_default())?;
            meta.name = String::from_utf8_lossy(
                entry
                    .key
                    .strip_prefix(CATALOG_TABLE_PREFIX)
                    .unwrap_or(&entry.key),
            )
            .into_owned();
            tables.push(meta);
        }
        tables.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(tables)
    }

    /// Lists all table definitions from the cached snapshot, sorted by name.
    pub fn list(&self) -> Result<Vec<TableMeta>> {
        self.cache.tables(|| self.load_tables())
    }

    /// Persists an index definition atomically.
    pub fn create_index(&self, definition: &IndexDefinition) -> Result<()> {
        let key = index_definition_key(&definition.name);
        if self.get_index(&definition.name)?.is_some() {
            return Err(QueryError::Semantic {
                message: format!("index '{}' already exists", definition.name),
            });
        }
        let mut tx = self.engine.begin_read_write();
        tx.put(key, definition.to_bytes()?)?;
        tx.commit()?;
        self.cache.invalidate();
        Ok(())
    }

    /// Reads an index definition from the cached catalog snapshot.
    pub fn get_index(&self, name: &str) -> Result<Option<IndexDefinition>> {
        let normalized = normalize_name(name);
        Ok(self
            .list_indexes(None)?
            .into_iter()
            .find(|definition| definition.name == normalized))
    }

    fn load_indexes(&self) -> Result<Vec<IndexDefinition>> {
        let tx = self.engine.begin_read_only();
        let entries = tx.prefix_scan(INDEX_DEFINITION_PREFIX, usize::MAX)?;
        tx.rollback()?;
        let mut out = Vec::with_capacity(entries.len());
        for entry in entries {
            if let Some(bytes) = entry.value {
                out.push(IndexDefinition::from_bytes(&bytes)?);
            }
        }
        out.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(out)
    }

    /// Lists all definitions for a table (or all tables when `None`).
    pub fn list_indexes(&self, table: Option<&str>) -> Result<Vec<IndexDefinition>> {
        let normalized = table.map(normalize_name);
        Ok(self
            .cache
            .indexes(|| self.load_indexes())?
            .into_iter()
            .filter(|definition| {
                normalized
                    .as_ref()
                    .map_or(true, |name| definition.table == *name)
            })
            .collect())
    }

    /// Drops an index definition.
    pub fn drop_index(&self, name: &str) -> Result<()> {
        self.get_index(name)?.ok_or_else(|| QueryError::NotFound {
            message: format!("index '{name}' does not exist"),
        })?;
        let mut tx = self.engine.begin_read_write();
        tx.delete(index_definition_key(name))?;
        tx.commit()?;
        self.cache.invalidate();
        Ok(())
    }

    /// Validates named values and encodes them into a row record.
    pub fn encode_row(
        &self,
        table: &str,
        values: &[(String, Value)],
    ) -> Result<(Vec<u8>, TableId)> {
        let meta = self.require(table)?;
        meta.validate(values)?;
        Ok((encode_row(values)?, meta.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::RowView;
    use takyonic_core::RecordIdRef;

    fn temp(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "takyonic-catalog-{label}-{}-{}",
            std::process::id(),
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&path);
        path
    }

    #[test]
    fn catalog_record_round_trip() -> Result<()> {
        let meta = TableMeta {
            id: TableId::new(7),
            name: "users".to_owned(),
            mode: SchemaMode::Hybrid,
            fields: vec![FieldSchema {
                name: "id".to_owned(),
                field_type: FieldType::String,
                nullable: false,
            }],
        };
        let bytes = meta.to_bytes()?;
        let decoded = TableMeta::from_bytes(&bytes)?;
        assert_eq!(decoded.id, meta.id);
        assert_eq!(decoded.mode, meta.mode);
        assert_eq!(decoded.fields, meta.fields);
        let mut bad = bytes.clone();
        bad.pop();
        assert!(TableMeta::from_bytes(&bad).is_err());
        Ok(())
    }

    #[test]
    fn strict_hybrid_flexible_validation_and_persistence() -> Result<()> {
        let dir = temp("modes");
        let _ = std::fs::remove_dir_all(&dir);
        {
            let engine = StorageEngine::open(&dir)?;
            let catalog = Catalog::new(engine);
            let strict_id = FieldSchema {
                name: "id".to_owned(),
                field_type: FieldType::String,
                nullable: false,
            };
            let age = FieldSchema {
                name: "age".to_owned(),
                field_type: FieldType::Int64,
                nullable: true,
            };
            catalog.create(
                "ledger",
                SchemaMode::Strict,
                vec![strict_id.clone(), age.clone()],
            )?;
            catalog.create("profiles", SchemaMode::Hybrid, vec![strict_id.clone()])?;
            catalog.create("events", SchemaMode::Flexible, Vec::new())?;

            let meta = catalog.require("LEDGER")?;
            assert_eq!(meta.mode, SchemaMode::Strict);
            assert!(meta
                .validate(&[
                    ("id".into(), Value::from("a")),
                    ("age".into(), Value::Int64(1))
                ])
                .is_ok());
            assert!(meta.validate(&[("id".into(), Value::from("a"))]).is_err());
            assert!(meta
                .validate(&[
                    ("id".into(), Value::from("a")),
                    ("age".into(), Value::from("x"))
                ])
                .is_err());
            assert!(meta
                .validate(&[
                    ("id".into(), Value::from("a")),
                    ("age".into(), Value::Int64(1)),
                    ("extra".into(), Value::Null)
                ])
                .is_err());

            let hybrid = catalog.require("profiles")?;
            assert!(hybrid
                .validate(&[
                    ("id".into(), Value::from("a")),
                    ("extra".into(), Value::Bool(true))
                ])
                .is_ok());
            assert!(hybrid
                .validate(&[("extra".into(), Value::Bool(true))])
                .is_err());
            let flexible = catalog.require("events")?;
            assert!(flexible
                .validate(&[("anything".into(), Value::from("v"))])
                .is_ok());

            let (bytes, table_id) = catalog.encode_row(
                "profiles",
                &[
                    ("id".into(), Value::from("alice")),
                    ("age".into(), Value::Int64(30)),
                ],
            )?;
            let row = RowView::new(&bytes)?;
            assert_eq!(
                row.get("id")?.and_then(|value| value.as_str()),
                Some("alice")
            );
            assert_eq!(row.get("age")?, Some(takyonic_core::FieldValue::Int64(30)));
            let key = record_key(table_id, "alice")?;
            assert!(key.starts_with(&table_id.to_be_bytes()));
            assert_eq!(
                takyonic_core::RecordId::new(table_id, b"alice").as_ref(),
                RecordIdRef::new(table_id, b"alice")
            );
            assert_eq!(catalog.list()?.len(), 3);
        }
        let engine = StorageEngine::open(&dir)?;
        let catalog = Catalog::new(engine);
        assert_eq!(catalog.require("ledger")?.mode, SchemaMode::Strict);
        assert_eq!(catalog.list().map(|tables| tables.len())?, 3);
        catalog.drop("events")?;
        assert!(catalog.get("events")?.is_none());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
