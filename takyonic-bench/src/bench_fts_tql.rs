//! Suite 4: BM25 full-text search and end-to-end TQL bytecode VM throughput.

use std::hint::black_box;
use std::time::Instant;

use takyonic_index::{FullTextIndex, IndexMeta, SecondaryIndex};
use takyonic_net::Takyonic;
use takyonic_query::{record_key, IndexKind, QueryResult, Value};

use crate::prng::{BenchRng, Zipfian};
use crate::stats::LatencyStats;
use crate::{
    cleanup_dir, temp_dir, BenchError, Counter, Measurement, Result, RunConfig, Suite, SuiteReport,
};

fn execute_measured(db: &Takyonic, sql: &str, latencies: &mut LatencyStats) -> Result<()> {
    let started = Instant::now();
    let result = black_box(db.execute(sql)?);
    let cardinality = match result {
        QueryResult::Rows { rows, .. } => rows.len(),
        QueryResult::Affected(rows) => rows as usize,
        QueryResult::Message(_) => 0,
    };
    black_box(cardinality);
    latencies.record_duration(started.elapsed());
    Ok(())
}

fn ensure_plan(db: &Takyonic, sql: &str, expected: &str) -> Result<()> {
    let plan = db.engine().explain(sql)?;
    if !plan.starts_with(expected) {
        return Err(BenchError::Query(format!(
            "expected {expected} plan, got '{plan}' for '{sql}'"
        )));
    }
    Ok(())
}

/// Mirrors the runtime's deterministic index-id derivation so a bulk-loaded
/// corpus is visible to TQL's index-accelerated plans.
fn index_id(name: &str) -> u32 {
    let mut hash = 0x811C_9DC5_u32;
    for byte in name.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Executes the corpus build, BM25 search, and three TQL VM workloads.
pub fn run(config: &RunConfig) -> Result<SuiteReport> {
    let dir = temp_dir("fts-tql")?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE docs FLEXIBLE (id STRING, body STRING, category STRING)")?;
    db.execute("CREATE INDEX ix_doc_cat ON docs (category)")?;
    db.execute("CREATE FULLTEXT INDEX ix_body ON docs (body)")?;

    let vocabulary: Vec<String> = (0..64).map(|index| format!("term{index:02}")).collect();
    let zipf = Zipfian::new(vocabulary.len(), 1.0)?;
    let documents = if config.quick { 120 } else { 2000 };
    let batch = if config.quick { 12 } else { 40 };
    let mut rng = BenchRng::new(0x4654_5320);
    let mut texts = Vec::with_capacity(documents);
    for _ in 0..documents {
        texts.push(rng.text(&vocabulary, &zipf, if config.quick { 12 } else { 24 }));
    }

    // Bulk-load the corpus through the same persistent index writers the VM
    // uses, batching transactions so per-row statistics updates do not dominate
    // the measured BM25 build rate.
    let catalog = db.engine().catalog();
    let table_id = catalog.require("docs")?.id;
    let definitions = catalog.list_indexes(Some("docs"))?;
    let fts_definition = definitions
        .iter()
        .find(|definition| definition.kind == IndexKind::FullText)
        .ok_or_else(|| BenchError::Query("missing full-text index definition".to_owned()))?;
    let secondary_definition = definitions
        .iter()
        .find(|definition| definition.kind == IndexKind::Secondary)
        .ok_or_else(|| BenchError::Query("missing secondary index definition".to_owned()))?;
    let full_text = FullTextIndex::new(table_id, index_id(&fts_definition.name));
    let secondary = SecondaryIndex::new(IndexMeta {
        table_id,
        index_id: index_id(&secondary_definition.name),
        name: secondary_definition.name.clone(),
        columns: secondary_definition.columns.clone(),
        unique: false,
    });

    let mut build = LatencyStats::new();
    let build_started = Instant::now();
    let storage = db.engine().storage();
    for start in (0..documents).step_by(batch) {
        let end = (start + batch).min(documents);
        let mut tx = storage.begin_read_write();
        for (index, text) in texts.iter().enumerate().take(end).skip(start) {
            let id = format!("doc-{index:05}");
            let category = format!("cat-{}", index % 8);
            let values = vec![
                ("id".to_owned(), Value::String(id.clone())),
                ("body".to_owned(), Value::String(text.clone())),
                ("category".to_owned(), Value::String(category.clone())),
            ];
            let (record, _) = catalog.encode_row("docs", &values)?;
            let key = record_key(table_id, &id)?;
            tx.put(key.clone(), record)?;
            full_text.index_document(&mut tx, &key, &[text.as_str()])?;
            secondary.put(&mut tx, &[Value::String(category)], &key)?;
        }
        let batch_started = Instant::now();
        tx.commit()?;
        build.record_duration(batch_started.elapsed());
    }
    build.set_elapsed(build_started.elapsed());
    db.execute("ANALYZE TABLE docs")?;

    let mut measurements = Vec::with_capacity(5);
    measurements.push(
        Measurement::new("BM25 build / bulk index", build)
            .number("documents", documents)
            .number("vocabulary", vocabulary.len()),
    );

    let query_count = if config.quick { 8 } else { 40 };
    let mut query_rng = BenchRng::new(0x5155_4552);
    let mut terms = Vec::with_capacity(query_count);
    for _ in 0..query_count {
        let tokens: Vec<&str> = texts[query_rng.below(documents)]
            .split_whitespace()
            .collect();
        let first = tokens.first().map_or("term00", |value| *value);
        let second = tokens.get(1).map_or("term01", |value| *value);
        terms.push(format!("{first} {second}"));
    }

    let sample = format!("SELECT id FROM docs WHERE body @@ '{}' LIMIT 10", terms[0]);
    ensure_plan(&db, &sample, "FtsBm25Scan")?;
    // Warm the epoch-cached posting snapshot before timing the steady state.
    black_box(db.execute(&sample)?);
    let mut bm25 = LatencyStats::new();
    let bm25_started = Instant::now();
    for term_pair in &terms {
        let sql = format!("SELECT id FROM docs WHERE body @@ '{term_pair}' LIMIT 10");
        execute_measured(&db, &sql, &mut bm25)?;
    }
    bm25.set_elapsed(bm25_started.elapsed());
    let fts_cache = db.engine().fts_cache_stats();
    measurements.push(
        Measurement::new("BM25 top-10 multi-term search", bm25)
            .number("queries", query_count)
            .number("k1", "1.2")
            .number("b", "0.75")
            .number("fts_cache_hits", fts_cache.hits)
            .number("fts_cache_fills", fts_cache.fills)
            .number("fts_epoch", fts_cache.epoch),
    );

    let point_sql = "SELECT id, body FROM docs WHERE id = 'doc-00042'";
    ensure_plan(&db, point_sql, "PointGet")?;
    let mut point_gets = LatencyStats::new();
    let point_started = Instant::now();
    for index in 0..query_count {
        let id = format!("doc-{:05}", (index * 37) % documents);
        let sql = format!("SELECT id, body FROM docs WHERE id = '{id}'");
        execute_measured(&db, &sql, &mut point_gets)?;
    }
    point_gets.set_elapsed(point_started.elapsed());
    measurements.push(
        Measurement::new("TQL PointGet (record key)", point_gets).number("queries", query_count),
    );

    let scan_sql = "SELECT id FROM docs WHERE category = 'cat-3'";
    ensure_plan(&db, scan_sql, "IndexOnlyScan")?;
    let mut scans = LatencyStats::new();
    let scan_started = Instant::now();
    for _ in 0..query_count {
        execute_measured(&db, scan_sql, &mut scans)?;
    }
    scans.set_elapsed(scan_started.elapsed());
    measurements.push(Measurement::new("TQL IndexOnlyScan", scans).number("queries", query_count));

    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    let users = if config.quick { 16 } else { 96 };
    for start in (0..users).step_by(batch) {
        let end = (start + batch).min(users);
        let mut sql = String::from("INSERT INTO users (id, name) VALUES ");
        for index in start..end {
            if index > start {
                sql.push_str(", ");
            }
            sql.push_str(&format!("('u{index:03}', 'user{index}')"));
        }
        db.execute(&sql)?;
    }
    for index in 0..users - 1 {
        db.execute(&format!(
            "RELATE users:u{index:03} -> follows -> users:u{:03}",
            index + 1
        ))?;
    }
    let graph_sql = "SELECT id FROM users:u000->follows->users->follows->users";
    ensure_plan(&db, graph_sql, "GraphEdgeTraversal")?;
    match db.execute(graph_sql)? {
        QueryResult::Rows { rows, .. } if !rows.is_empty() => {}
        other => {
            return Err(BenchError::Query(format!(
                "two-hop traversal returned no rows: {other:?}"
            )))
        }
    }
    let mut graph = LatencyStats::new();
    let graph_started = Instant::now();
    for _ in 0..query_count {
        execute_measured(&db, graph_sql, &mut graph)?;
    }
    graph.set_elapsed(graph_started.elapsed());
    measurements.push(
        Measurement::new("TQL two-hop RELATE traversal", graph)
            .number("queries", query_count)
            .number("edges", users - 1),
    );

    let cache = db.engine().cache_stats();
    for measurement in &mut measurements {
        measurement
            .counters
            .push(Counter::number("cache_hits", cache.hits));
        measurement
            .counters
            .push(Counter::number("catalog_fills", cache.catalog_fills));
        measurement
            .counters
            .push(Counter::number("stats_fills", cache.stats_fills));
    }
    drop(db);
    cleanup_dir(&dir);
    Ok(SuiteReport {
        suite: Suite::FtsTql,
        measurements,
    })
}
