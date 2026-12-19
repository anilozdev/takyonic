//! End-to-end Phase 3 verification of TQL parsing, catalog, CBO, and VM.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::{QueryArena, SchemaMode, Value};
use takyonic_query::{Ast, PrattParser, QueryEngine, QueryError, QueryResult, RowView};
use takyonic_storage::SsTableReader;

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-phase3-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::create_dir_all(&path);
    path
}

fn cleanup(path: &PathBuf) {
    let _ = fs::remove_dir_all(path);
}

fn rows(result: QueryResult) -> (Vec<String>, Vec<Vec<Value>>) {
    match result {
        QueryResult::Rows { columns, rows } => (columns, rows),
        other => panic!("expected rows, got {other:?}"),
    }
}

fn value(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn precedence_syntax_spans_and_arena_reuse() -> BoxResult<()> {
    let mut arena = QueryArena::new();
    let root =
        PrattParser::new("SELECT * FROM t WHERE a = 1 OR b > 2 AND c < 3", &mut arena)?.parse()?;
    let ast = Ast::new(&arena, root)?;
    let takyonic_query::StatementKind::Select {
        filter: Some(filter),
        ..
    } = &ast.statement.kind
    else {
        return Err("expected WHERE".into());
    };
    match ast.expr(*filter)? {
        takyonic_query::Expr::Binary {
            op: takyonic_query::BinaryOp::Or,
            right,
            ..
        } => {
            assert!(matches!(
                ast.expr(*right)?,
                takyonic_query::Expr::Binary {
                    op: takyonic_query::BinaryOp::And,
                    ..
                }
            ));
        }
        other => return Err(format!("unexpected root expression {other:?}").into()),
    }

    let err = PrattParser::new("SELECT FROM t", &mut arena)?.parse();
    assert!(matches!(err, Err(QueryError::Syntax { span, .. }) if span.start == 7));
    for _ in 0..100 {
        let root = PrattParser::new("SELECT * FROM t WHERE a = 1", &mut arena)?.parse()?;
        assert!(arena.get(root).is_some());
    }
    let before = arena.len();
    arena.reset();
    assert_eq!(arena.len(), 0);
    assert!(before > 100);
    Ok(())
}

#[test]
fn schema_modes_are_enforced_and_catalog_persists() -> BoxResult<()> {
    let dir = temp_dir("catalog");
    {
        let db = QueryEngine::open(&dir)?;
        db.execute("CREATE TABLE ledger STRICT (id STRING NOT NULL, amount INT NOT NULL)")?;
        db.execute("CREATE TABLE profiles HYBRID (id STRING NOT NULL, bio STRING)")?;
        db.execute("CREATE TABLE events FLEXIBLE (id STRING)")?;

        assert!(db.execute("INSERT INTO ledger (id) VALUES ('x')").is_err());
        assert!(db
            .execute("INSERT INTO ledger (id, amount, extra) VALUES ('x', 1, 2)")
            .is_err());
        assert!(db
            .execute("INSERT INTO ledger (id, amount) VALUES ('x', 'wrong')")
            .is_err());
        assert!(db
            .execute("INSERT INTO ledger (id, amount) VALUES ('x', 1)")
            .is_ok());
        assert!(db
            .execute("INSERT INTO profiles (id, extra) VALUES ('x', true)")
            .is_ok());
        assert!(db
            .execute("INSERT INTO events (anything, id) VALUES ('v', 'e')")
            .is_ok());
        assert_eq!(db.catalog().require("LEDGER")?.mode, SchemaMode::Strict);
    }

    let reopened = QueryEngine::open(&dir)?;
    assert_eq!(reopened.catalog().list()?.len(), 3);
    assert!(
        value(reopened.execute("SELECT * FROM ledger")?)
            == vec![vec![Value::String("x".to_owned()), Value::Int64(1)]]
    );
    cleanup(&dir);
    Ok(())
}

#[test]
fn explain_chooses_point_range_and_full_scans() -> BoxResult<()> {
    let dir = temp_dir("explain");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE t FLEXIBLE (id STRING, age INT)")?;
    db.execute("INSERT INTO t (id, age) VALUES ('a', 10), ('b', 20), ('c', 30)")?;
    db.execute("ANALYZE TABLE t")?;

    let point = db.explain("SELECT * FROM t WHERE id = 'b'")?;
    let range = db.explain("SELECT * FROM t WHERE id > 'a'")?;
    let full = db.explain("SELECT * FROM t")?;
    assert!(point.starts_with("PointGet"), "point: {point}");
    assert!(range.starts_with("BoundedRangeScan"), "range: {range}");
    assert!(full.starts_with("FullTableScan"), "full: {full}");

    let estimate = |text: &str| -> f64 {
        let io = text
            .split("io=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(f64::MAX);
        let cpu = text
            .split("cpu=")
            .nth(1)
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(f64::MAX);
        io * 10.0 + cpu
    };
    assert!(
        estimate(&range) < estimate(&full),
        "range={range} full={full}"
    );
    assert!(
        estimate(&point) < estimate(&range),
        "point={point} range={range}"
    );

    let QueryResult::Rows { columns, rows } =
        db.execute("EXPLAIN SELECT * FROM t WHERE id = 'b'")?
    else {
        return Err("expected explain result rows".into());
    };
    assert_eq!(columns, vec!["QUERY PLAN".to_owned()]);
    assert_eq!(rows.len(), 1);
    assert!(
        matches!(&rows[0][0], Value::String(text) if text.contains("PointGet")),
        "plan: {rows:?}"
    );
    cleanup(&dir);
    Ok(())
}

#[test]
fn vm_executes_select_where_order_limit_update_and_delete() -> BoxResult<()> {
    let dir = temp_dir("vm-dml");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE people FLEXIBLE (id STRING, name STRING, age INT)")?;
    db.execute(
        "INSERT INTO people (id, name, age) VALUES ('a', 'Alice', 21), ('b', 'Bob', 35), ('c', 'Cara', 17)",
    )?;

    let (columns, rows) = rows(db.execute(
        "SELECT id, name, age FROM people WHERE age >= 18 ORDER BY age DESC LIMIT 2 OFFSET 0",
    )?);
    assert_eq!(columns, vec!["id", "name", "age"]);
    assert_eq!(
        rows.iter()
            .map(|row| row[0].clone())
            .collect::<Vec<Value>>(),
        vec![Value::String("b".into()), Value::String("a".into())]
    );

    assert_eq!(
        db.execute("UPDATE people:a SET age = 40")?,
        QueryResult::Affected(1)
    );
    assert_eq!(
        value(db.execute("SELECT age FROM people WHERE id = 'a'")?),
        vec![vec![Value::Int64(40)]]
    );

    assert_eq!(
        db.execute("DELETE FROM people WHERE id = 'c'")?,
        QueryResult::Affected(1)
    );
    assert!(value(db.execute("SELECT * FROM people WHERE id = 'c'")?).is_empty());
    assert_eq!(value(db.execute("SELECT * FROM people")?).len(), 2);
    cleanup(&dir);
    Ok(())
}

#[test]
fn group_by_and_aggregates_execute_in_the_vm() -> BoxResult<()> {
    let dir = temp_dir("vm-agg");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE staff FLEXIBLE (id STRING, dept STRING, age INT)")?;
    db.execute(
        "INSERT INTO staff (id, dept, age) VALUES ('1', 'eng', 30), ('2', 'eng', 40), ('3', 'ops', 50)",
    )?;
    let rows = value(db.execute(
        "SELECT dept, COUNT(*) AS n, SUM(age) AS total FROM staff GROUP BY dept ORDER BY dept",
    )?);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], Value::String("eng".into()));
    assert_eq!(rows[0][1], Value::Int64(2));
    assert_eq!(rows[0][2], Value::Float64(70.0));
    assert_eq!(rows[1][1], Value::Int64(1));
    assert_eq!(rows[1][2], Value::Float64(50.0));
    cleanup(&dir);
    Ok(())
}

#[test]
fn record_link_dereference_and_mvcc_snapshot() -> BoxResult<()> {
    let dir = temp_dir("vm-link");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING, author RECORDID)")?;
    db.execute("INSERT INTO users (id, name) VALUES ('bob', 'Bob')")?;
    db.execute("INSERT INTO users (id, name, author) VALUES ('alice', 'Alice', users:bob)")?;

    let rows = value(db.execute("SELECT author.name FROM users WHERE id = 'alice'")?);
    assert_eq!(rows, vec![vec![Value::String("Bob".into())]]);

    // A reader pinned before an update keeps seeing its snapshot, while a
    // fresh reader observes the new value (snapshot isolation in the VM).
    let key = takyonic_query::record_key(db.catalog().require("users")?.id, "alice")?;
    let reader = db.storage().begin_read_only();
    let old_bytes = reader.get(&key)?.ok_or("missing alice row")?;
    db.execute("UPDATE users:alice SET name = 'Alice2'")?;
    let row = RowView::new(&old_bytes)?;
    assert_eq!(
        row.get("name")?.and_then(|value| value.as_str()),
        Some("Alice")
    );
    let updated = db.storage().begin_read_only();
    let new_bytes = updated.get(&key)?.ok_or("missing updated row")?;
    assert_eq!(
        RowView::new(&new_bytes)?
            .get("name")?
            .and_then(|value| value.as_str()),
        Some("Alice2")
    );
    reader.rollback()?;
    updated.rollback()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn clustered_range_scan_prunes_sstable_blocks_after_analyze() -> BoxResult<()> {
    let dir = temp_dir("zone");
    let db = QueryEngine::open(&dir)?;
    db.execute("CREATE TABLE t FLEXIBLE (id STRING, age INT)")?;
    // 300 user rows are enough for several 4 KiB SSTable blocks on their own.
    // The previous 100-row load only exceeded four blocks because per-row
    // statistics commits inflated the flushed table.
    for chunk in 0..12 {
        let mut sql = String::from("INSERT INTO t (id, age) VALUES ");
        for index in 0..25_u32 {
            let number = chunk * 25 + index;
            if index > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("('key:{number:04}', {number})"));
        }
        db.execute(&sql)?;
    }
    db.execute("ANALYZE TABLE t")?;
    db.storage().flush()?;

    let mut paths = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().ends_with(".sst") {
            paths.push(entry.path());
        }
    }
    assert_eq!(paths.len(), 1);
    let reader = SsTableReader::open(&paths[0])?;
    assert!(reader.stats().blocks_total > 4);
    assert_eq!(reader.get(b"key:9999", 100)?, None);
    assert!(reader.stats().bloom_negative_lookups >= 1);
    let meta = db.catalog().require("t")?;
    let start = takyonic_query::record_key(meta.id, "key:0005")?;
    let end = takyonic_query::record_key(meta.id, "key:0010")?;
    let found = reader.range_scan(&start, &end, 100, 10)?;
    assert_eq!(found.len(), 5);
    assert!(reader.stats().blocks_pruned_by_zone > 0);
    cleanup(&dir);
    Ok(())
}
