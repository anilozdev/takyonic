//! Bridges TQL execution to the persistent multi-model index layer.

use std::collections::HashMap;
use std::sync::Arc;

use takyonic_core::{TableId, Value};
use takyonic_index::{
    DistanceMetric, FtsPostingCache, FullTextIndex, GraphIndex, GraphStep, IndexMeta,
    SecondaryIndex, VectorIndex,
};
use takyonic_storage::Transaction;

use crate::ast::IndexKind;
use crate::catalog::{Catalog, IndexDefinition};
use crate::error::{QueryError, Result};
use crate::planner::ScanPlan;
use crate::row::RowView;
use crate::vm::RowSlot;

fn index_id(name: &str) -> u32 {
    let mut hash = 0x811C_9DC5_u32;
    for byte in name.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn record_id_value(key: &[u8]) -> Value {
    if key.len() >= 8 {
        let len = u32::from_be_bytes([key[4], key[5], key[6], key[7]]) as usize;
        let end = 8_usize.saturating_add(len).min(key.len());
        Value::String(String::from_utf8_lossy(&key[8..end]).into_owned())
    } else {
        Value::Null
    }
}

/// Decodes only the requested fields from a primary row using a borrowed
/// `get_with` lookup, never materialising the full row or a field map.
fn projected_row(tx: &Transaction, key: &[u8], fields: &[String]) -> Result<Option<RowSlot>> {
    let (columns, values) = match tx.get_with(key, |bytes| {
        let row = RowView::new(bytes).ok();
        fields
            .iter()
            .map(|name| {
                let value = if name == "id" {
                    record_id_value(key)
                } else {
                    row.as_ref()
                        .and_then(|view| view.get(name).ok().flatten())
                        .map(|value| value.to_owned())
                        .unwrap_or(Value::Null)
                };
                (name.clone(), value)
            })
            .fold(
                (Vec::new(), Vec::new()),
                |(mut names, mut values), (name, value)| {
                    names.push(name);
                    values.push(value);
                    (names, values)
                },
            )
    })? {
        Some(result) => result,
        None => return Ok(None),
    };
    Ok(Some(RowSlot {
        key: Vec::new(),
        bytes: Vec::new(),
        columns,
        values,
    }))
}

fn column<'a>(values: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    values
        .iter()
        .find(|(field, _)| field == name)
        .map(|(_, value)| value)
}

/// Reconciles secondary, graph, FTS, and vector indexes with row writes.
#[derive(Clone)]
pub struct IndexRuntime {
    catalog: Catalog,
    fts_cache: Arc<FtsPostingCache>,
}

impl IndexRuntime {
    /// Creates a runtime from the engine facade components.
    #[must_use]
    pub fn new(catalog: Catalog) -> Self {
        Self {
            catalog,
            fts_cache: Arc::new(FtsPostingCache::new()),
        }
    }

    /// Creates a runtime sharing an existing FTS posting cache.
    #[must_use]
    pub fn with_fts_cache(catalog: Catalog, fts_cache: Arc<FtsPostingCache>) -> Self {
        Self { catalog, fts_cache }
    }

    /// Shared posting cache counters.
    #[must_use]
    pub fn fts_cache_stats(&self) -> takyonic_index::FtsCacheStats {
        self.fts_cache.stats()
    }

    /// Atomically invalidates decoded posting snapshots after a restore.
    pub fn invalidate_fts_cache(&self) {
        self.fts_cache
            .invalidate(self.fts_cache.epoch().saturating_add(1));
    }

    /// Declared column names for the table whose record-key prefix is `prefix`.
    pub(crate) fn columns_for_prefix(&self, prefix: &[u8]) -> Vec<String> {
        let Some(id_bytes) = prefix.get(..4) else {
            return Vec::new();
        };
        let table_id = TableId::new(u32::from_be_bytes([
            id_bytes[0],
            id_bytes[1],
            id_bytes[2],
            id_bytes[3],
        ]));
        self.catalog
            .list()
            .ok()
            .and_then(|tables| {
                tables
                    .into_iter()
                    .find(|table| table.id == table_id)
                    .map(|table| table.fields.into_iter().map(|field| field.name).collect())
            })
            .unwrap_or_default()
    }

    fn definitions(&self, table_id: TableId) -> Result<Vec<IndexDefinition>> {
        Ok(self
            .catalog
            .list_indexes(None)?
            .into_iter()
            .filter(|definition| definition.table_id == table_id)
            .collect())
    }

    fn secondary(&self, definition: &IndexDefinition) -> SecondaryIndex {
        SecondaryIndex::new(IndexMeta {
            table_id: definition.table_id,
            index_id: index_id(&definition.name),
            name: definition.name.clone(),
            columns: definition.columns.clone(),
            unique: definition.unique,
        })
    }

    fn tuple(definition: &IndexDefinition, values: &[(String, Value)]) -> Vec<Value> {
        definition
            .columns
            .iter()
            .map(|name| column(values, name).cloned().unwrap_or(Value::Null))
            .collect()
    }

    /// Inserts all index entries for one row inside `tx`.
    pub fn on_insert(
        &self,
        tx: &mut Transaction,
        table_id: TableId,
        record_key: &[u8],
        values: &[(String, Value)],
    ) -> Result<()> {
        for definition in self.definitions(table_id)? {
            match definition.kind {
                IndexKind::Secondary => {
                    self.secondary(&definition).put(
                        tx,
                        &Self::tuple(&definition, values),
                        record_key,
                    )?;
                }
                IndexKind::FullText => {
                    let texts: Vec<&str> = definition
                        .columns
                        .iter()
                        .filter_map(|name| match column(values, name) {
                            Some(Value::String(text)) => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    FullTextIndex::new(table_id, index_id(&definition.name))
                        .with_cache(Arc::clone(&self.fts_cache))
                        .index_document(tx, record_key, &texts)?;
                }
                IndexKind::Vector => {
                    let vector =
                        definition
                            .columns
                            .iter()
                            .find_map(|name| match column(values, name) {
                                Some(Value::Vector(vector)) => Some(vector.clone()),
                                _ => None,
                            });
                    if let Some(vector) = vector {
                        let metric = DistanceMetric::from_name(
                            definition.metric.as_deref().unwrap_or("L2"),
                        )?;
                        let dims = definition.dims.unwrap_or(vector.len() as u32) as usize;
                        let mut index = VectorIndex::new(
                            table_id,
                            index_id(&definition.name),
                            dims,
                            metric,
                            8,
                            32,
                            32,
                        );
                        index.load(tx)?;
                        index.insert(tx, record_key, &vector)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Removes all old entries and reinserts them for an updated row.
    pub fn on_update(
        &self,
        tx: &mut Transaction,
        table_id: TableId,
        record_key: &[u8],
        old_values: &[(String, Value)],
        new_values: &[(String, Value)],
    ) -> Result<()> {
        self.on_delete(tx, table_id, record_key, old_values)?;
        self.on_insert(tx, table_id, record_key, new_values)
    }

    /// Removes all index entries for a deleted row.
    pub fn on_delete(
        &self,
        tx: &mut Transaction,
        table_id: TableId,
        record_key: &[u8],
        values: &[(String, Value)],
    ) -> Result<()> {
        for definition in self.definitions(table_id)? {
            match definition.kind {
                IndexKind::Secondary => self.secondary(&definition).delete(
                    tx,
                    &Self::tuple(&definition, values),
                    record_key,
                )?,
                IndexKind::FullText => {
                    FullTextIndex::new(table_id, index_id(&definition.name))
                        .with_cache(Arc::clone(&self.fts_cache))
                        .delete_document(tx, record_key)?;
                }
                IndexKind::Vector => {
                    let metric =
                        DistanceMetric::from_name(definition.metric.as_deref().unwrap_or("L2"))?;
                    let mut index = VectorIndex::new(
                        table_id,
                        index_id(&definition.name),
                        definition.dims.unwrap_or(2) as usize,
                        metric,
                        8,
                        32,
                        32,
                    );
                    index.load(tx)?;
                    index.delete(tx, record_key)?;
                }
            }
        }
        GraphIndex::new().delete_node(tx, record_key)?;
        Ok(())
    }

    /// Records a graph edge inside `tx`.
    pub fn relate(
        &self,
        tx: &mut Transaction,
        source: &[u8],
        label: &str,
        target: &[u8],
        props: &[(String, Value)],
    ) -> Result<()> {
        GraphIndex::new().relate(tx, source, label, target, props)?;
        Ok(())
    }

    /// Removes a graph edge inside `tx`.
    pub fn unrelate(
        &self,
        tx: &mut Transaction,
        source: &[u8],
        label: &str,
        target: &[u8],
    ) -> Result<()> {
        GraphIndex::new().unrelate(tx, source, label, target)?;
        Ok(())
    }

    /// Resolves an index-accelerated scan into MVCC-visible rows.
    pub fn open_scan(&self, plan: &ScanPlan, tx: &Transaction) -> Result<Vec<RowSlot>> {
        if let ScanPlan::IndexOnlyScan {
            index_name,
            low,
            high,
            include_high,
            fields,
        } = plan
        {
            let definition =
                self.catalog
                    .get_index(index_name)?
                    .ok_or_else(|| QueryError::NotFound {
                        message: format!("index '{index_name}' missing"),
                    })?;
            let tuples = self.secondary(&definition).scan_tuples(
                tx,
                low.as_deref(),
                high.as_deref(),
                *include_high,
                usize::MAX,
            )?;
            let mut rows = Vec::with_capacity(tuples.len());
            for (key, tuple) in tuples {
                let mut columns = Vec::with_capacity(fields.len());
                let mut values = Vec::with_capacity(fields.len());
                for field in fields {
                    let value = if field == "id" {
                        record_id_value(&key)
                    } else {
                        definition
                            .columns
                            .iter()
                            .position(|name| name == field)
                            .and_then(|position| tuple.get(position))
                            .cloned()
                            .unwrap_or(Value::Null)
                    };
                    columns.push(field.clone());
                    values.push(value);
                }
                rows.push(RowSlot {
                    key: Vec::new(),
                    bytes: Vec::new(),
                    columns,
                    values,
                });
            }
            return Ok(rows);
        }
        let (keys, fields): (Vec<Vec<u8>>, &[String]) = match plan {
            ScanPlan::UniqueIndexGet { index_name, tuple } => {
                let definition =
                    self.catalog
                        .get_index(index_name)?
                        .ok_or_else(|| QueryError::NotFound {
                            message: format!("index '{index_name}' missing"),
                        })?;
                (
                    self.secondary(&definition).get(tx, tuple)?,
                    &[] as &[String],
                )
            }
            ScanPlan::SecondaryIndexScan {
                index_name,
                low,
                high,
                include_high,
            } => {
                let definition =
                    self.catalog
                        .get_index(index_name)?
                        .ok_or_else(|| QueryError::NotFound {
                            message: format!("index '{index_name}' missing"),
                        })?;
                let keys = if low.is_some() || high.is_some() {
                    self.secondary(&definition).range_scan(
                        tx,
                        low.as_deref(),
                        high.as_deref(),
                        *include_high,
                        usize::MAX,
                    )?
                } else {
                    self.secondary(&definition)
                        .prefix_scan(tx, &[], usize::MAX)?
                };
                (keys, &[] as &[String])
            }
            ScanPlan::FtsBm25Scan {
                index_name,
                query,
                k,
                table_id,
                fields,
            } => {
                let index = FullTextIndex::new(*table_id, index_id(index_name))
                    .with_cache(Arc::clone(&self.fts_cache));
                let keys: Vec<Vec<u8>> = index
                    .search(tx, query, *k)?
                    .into_iter()
                    .map(|hit| hit.record_key)
                    .collect();
                (keys, &fields[..])
            }
            ScanPlan::HnswVectorSearch {
                index_name,
                query,
                k,
                table_id,
                dims,
                metric,
                filter_field,
                filter_value,
            } => {
                let mut index =
                    VectorIndex::new(*table_id, index_id(index_name), *dims, *metric, 8, 32, 32);
                index.load(tx)?;
                let predicate = |key: &[u8]| -> bool {
                    let Some(bytes) = tx.get(key).ok().flatten() else {
                        return false;
                    };
                    let Ok(row) = RowView::new(&bytes) else {
                        return false;
                    };
                    match (filter_field, filter_value) {
                        (Some(field), Some(expected)) => row
                            .get(field)
                            .ok()
                            .flatten()
                            .map(|value| value.to_owned() == *expected)
                            .unwrap_or(false),
                        _ => true,
                    }
                };
                let keys: Vec<Vec<u8>> = index
                    .search(query, *k, &predicate)?
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                (keys, &[] as &[String])
            }
            ScanPlan::GraphEdgeTraversal {
                source_key,
                steps,
                fields,
            } => {
                let mapping: HashMap<String, u32> = self
                    .definitions(TableId::new(0))?
                    .into_iter()
                    .filter_map(|definition| {
                        self.catalog
                            .get(&definition.table)
                            .ok()
                            .flatten()
                            .map(|table| (definition.table.clone(), table.id.as_u32()))
                    })
                    .collect();
                let steps: Vec<GraphStep> = steps
                    .iter()
                    .map(|step| GraphStep {
                        label: step.label.clone(),
                        reverse: step.reverse,
                        target_table: step
                            .target
                            .as_ref()
                            .and_then(|name| mapping.get(name).copied()),
                    })
                    .collect();
                (
                    GraphIndex::new().multi_hop(tx, source_key, &steps)?,
                    &fields[..],
                )
            }
            _ => return Ok(Vec::new()),
        };
        let mut rows = Vec::with_capacity(keys.len());
        for key in keys {
            if fields.is_empty() {
                if let Some(slot) = tx.get_with(&key, |bytes| {
                    RowSlot::from_entry(key.clone(), bytes.to_vec())
                })? {
                    rows.push(slot);
                }
            } else if let Some(slot) = projected_row(tx, &key, fields)? {
                rows.push(slot);
            }
        }
        Ok(rows)
    }
}
