//! Unit/integration coverage for PostgreSQL driver compatibility in TQL:
//! virtual catalogs, `::type` casts, handshake functions, `SET`/`SHOW`, and
//! `INSERT` / `UPDATE` / `DELETE ... RETURNING`.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::{Timestamp, Value};
use takyonic_query::{QueryEngine, QueryResult, SERVER_VERSION};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn db() -> Result<(PathBuf, QueryEngine), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!(
        "takyonic-pg-compat-{}-{id}",
        std::process::id(),
        id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    let engine = QueryEngine::open(&dir)?;
    engine.execute("CREATE TABLE users HYBRID (id STRING NOT NULL, name STRING, age INT)")?;
    engine.execute("CREATE UNIQUE INDEX ix_id ON users (id)")?;
    Ok((dir, engine))
}

fn rows(result: QueryResult) -> (Vec<String>, Vec<Vec<Value>>) {
    match result {
        QueryResult::Rows { columns, rows } => (columns, rows),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn virtual_pg_catalog_tables_expose_live_metadata() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let (_, namespaces) =
        rows(db.execute("SELECT nspname, nspowner FROM pg_catalog.pg_namespace ORDER BY oid")?);
    assert_eq!(
        namespaces,
        vec![
            vec![Value::String("pg_catalog".into()), Value::Int64(10)],
            vec![Value::String("public".into()), Value::Int64(10)],
            vec![Value::String("information_schema".into()), Value::Int64(10)],
        ]
    );

    let (_, types) = rows(
        db.execute("SELECT oid, typname FROM pg_type WHERE oid = 20 OR oid = 1114 ORDER BY oid")?,
    );
    assert_eq!(
        types,
        vec![
            vec![Value::Int64(20), Value::String("int8".into())],
            vec![Value::Int64(1114), Value::String("timestamp".into())],
        ]
    );

    let (_, classes) =
        rows(db.execute("SELECT relname, relkind FROM pg_catalog.pg_class ORDER BY relname")?);
    assert!(classes
        .iter()
        .any(|row| row[0] == Value::String("users".into()) && row[1] == Value::String("r".into())));
    assert!(classes
        .iter()
        .any(|row| row[0] == Value::String("ix_id".into()) && row[1] == Value::String("i".into())));

    let (_, attributes) = rows(db.execute(
        "SELECT attname, atttypid, attnum, attnotnull FROM pg_attribute ORDER BY attnum",
    )?);
    assert_eq!(
        attributes,
        vec![
            vec![
                Value::String("id".into()),
                Value::Int64(25),
                Value::Int64(1),
                Value::Bool(true)
            ],
            vec![
                Value::String("name".into()),
                Value::Int64(25),
                Value::Int64(2),
                Value::Bool(false)
            ],
            vec![
                Value::String("age".into()),
                Value::Int64(20),
                Value::Int64(3),
                Value::Bool(false)
            ],
        ]
    );

    let (_, indexes) = rows(db.execute("SELECT indnatts, indisunique, indkey FROM pg_index")?);
    assert_eq!(
        indexes,
        vec![vec![
            Value::Int64(1),
            Value::Bool(true),
            Value::String("1".into())
        ]]
    );

    let (_, columns) = rows(db.execute("SELECT table_name, column_name, data_type, is_nullable FROM information_schema.columns ORDER BY ordinal_position")?);
    assert_eq!(columns.len(), 3);
    assert_eq!(columns[0][1], Value::String("id".into()));
    assert_eq!(columns[0][3], Value::String("NO".into()));

    let (_, qualified) = rows(db.execute("SELECT id FROM public.users")?);
    assert!(qualified.is_empty());
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn handshake_functions_and_casts() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let (columns, values) =
        rows(db.execute("SELECT version(), current_database(), current_schema(), current_user")?);
    assert_eq!(
        columns,
        vec![
            "version",
            "current_database",
            "current_schema",
            "current_user"
        ]
    );
    assert_eq!(values[0][0], Value::String(SERVER_VERSION.into()));
    assert_eq!(values[0][2], Value::String("public".into()));

    let (_, cast) =
        rows(db.execute("SELECT '42'::int8, '7'::int4, '3.5'::float8, 'true'::bool, 'x'::text")?);
    assert_eq!(
        cast,
        vec![vec![
            Value::Int64(42),
            Value::Int64(7),
            Value::Float64(3.5),
            Value::Bool(true),
            Value::String("x".into()),
        ]]
    );

    let (_, timestamp) = rows(db.execute_with_params(
        "SELECT $1::timestamp",
        &[Value::Int64(1_700_000_000_000_000_000)],
    )?);
    assert_eq!(
        timestamp,
        vec![vec![Value::Timestamp(Timestamp::from_nanos(
            1_700_000_000_000_000_000
        ))]]
    );
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn set_and_show_session_parameters() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    assert!(db
        .session_command("SET client_encoding = 'UTF8'")?
        .is_some());
    assert!(db.session_command("SHOW server_version")?.is_some());
    assert!(db.session_command("SELECT 1")?.is_none());

    match db.execute("SET SESSION client_encoding TO 'LATIN1'")? {
        QueryResult::Message(message) => assert!(message.contains("LATIN1")),
        other => panic!("expected SET message, got {other:?}"),
    }
    let (columns, values) = rows(db.execute("SHOW server_version")?);
    assert_eq!(columns, vec!["server_version"]);
    assert_eq!(values, vec![vec![Value::String(SERVER_VERSION.into())]]);
    let (_, encoding) = rows(db.execute("SHOW client_encoding")?);
    assert_eq!(encoding, vec![vec![Value::String("UTF8".into())]]);
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn returning_supports_star_aliases_and_computed_values() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let (columns, inserted) = rows(
        db.execute("INSERT INTO users (id, name, age) VALUES ('alice', 'Alice', 30) RETURNING *")?,
    );
    assert_eq!(columns, vec!["id", "name", "age"]);
    assert_eq!(
        inserted,
        vec![vec![
            Value::String("alice".into()),
            Value::String("Alice".into()),
            Value::Int64(30),
        ]]
    );

    let (columns, updated) = rows(
        db.execute("UPDATE users SET age = 31 WHERE id = 'alice' RETURNING id, age AS new_age")?,
    );
    assert_eq!(columns, vec!["id", "new_age"]);
    assert_eq!(
        updated,
        vec![vec![Value::String("alice".into()), Value::Int64(31)]]
    );

    let (columns, deleted) = rows(db.execute("DELETE FROM users WHERE id = 'alice' RETURNING id")?);
    assert_eq!(columns, vec!["id"]);
    assert_eq!(deleted, vec![vec![Value::String("alice".into())]]);

    // Non-RETURNING DML still reports the affected row count.
    match db.execute("INSERT INTO users (id, name) VALUES ('bob', 'Bob')")? {
        QueryResult::Affected(count) => assert_eq!(count, 1),
        other => panic!("expected affected count, got {other:?}"),
    }
    assert_eq!(
        db.command_tag("INSERT INTO users (id) VALUES ('x')", 1),
        "INSERT 0 1"
    );
    assert_eq!(db.command_tag("DELETE FROM users", 2), "DELETE 2");
    assert_eq!(
        db.describe("DELETE FROM users RETURNING id", &[])?,
        vec!["id"]
    );
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn greatest_and_least_skip_nulls_and_compare_values() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let (_, values) = rows(db.execute("SELECT GREATEST(1, 3, 2), LEAST(1, 3, 2)")?);
    assert_eq!(values, vec![vec![Value::Int64(3), Value::Int64(1)]]);

    let (_, values) = rows(db.execute("SELECT GREATEST(NULL, 4, NULL)")?);
    assert_eq!(values, vec![vec![Value::Int64(4)]]);

    let (_, values) = rows(db.execute("SELECT LEAST(NULL, NULL)")?);
    assert_eq!(values, vec![vec![Value::Null]]);

    let (_, values) = rows(db.execute("SELECT pg_catalog.greatest('a', 'c', 'b')")?);
    assert_eq!(values, vec![vec![Value::String("c".into())]]);

    let (_, values) = rows(db.execute("SELECT GREATEST(1, 2.5)")?);
    assert_eq!(values, vec![vec![Value::Float64(2.5)]]);

    let err = db
        .execute("SELECT GREATEST()")
        .expect_err("GREATEST requires at least one argument");
    assert!(err.to_string().contains("at least one argument"));

    let err = db
        .execute("SELECT GREATEST(1, 'a')")
        .expect_err("incomparable GREATEST arguments");
    assert!(err.to_string().contains("not comparable"));

    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn string_functions_cover_concat_replace_and_padding() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let (_, values) = rows(db.execute("SELECT CONCAT('a', NULL, 2, 'b')")?);
    assert_eq!(values, vec![vec![Value::String("a2b".into())]]);

    let (_, values) = rows(db.execute("SELECT CONCAT_WS(',', 'a', NULL, 'b')")?);
    assert_eq!(values, vec![vec![Value::String("a,b".into())]]);

    let (_, values) = rows(db.execute("SELECT REPLACE('abcabc', 'bc', 'X')")?);
    assert_eq!(values, vec![vec![Value::String("aXaX".into())]]);

    let (_, values) = rows(db.execute("SELECT LEFT('abcdef', 2), RIGHT('abcdef', 2)")?);
    assert_eq!(
        values,
        vec![vec![Value::String("ab".into()), Value::String("ef".into())]]
    );

    let (_, values) = rows(db.execute("SELECT pg_catalog.left('abcdef', -2)")?);
    assert_eq!(values, vec![vec![Value::String("abcd".into())]]);

    let (_, values) = rows(db.execute("SELECT LPAD('hi', 5, 'xy'), RPAD('hi', 4)")?);
    assert_eq!(
        values,
        vec![vec![
            Value::String("xyxhi".into()),
            Value::String("hi  ".into())
        ]]
    );

    let (_, values) = rows(db.execute("SELECT LTRIM('xxhi', 'x'), RTRIM('hixx', 'x')")?);
    assert_eq!(
        values,
        vec![vec![Value::String("hi".into()), Value::String("hi".into())]]
    );

    let (_, values) = rows(db.execute("SELECT STRPOS('Takyon', 'kyo'), REVERSE('abc')")?);
    assert_eq!(
        values,
        vec![vec![Value::Int64(3), Value::String("cba".into())]]
    );

    let (_, values) = rows(db.execute("SELECT REPEAT('ab', 3), INITCAP('hello WORLD')")?);
    assert_eq!(
        values,
        vec![vec![
            Value::String("ababab".into()),
            Value::String("Hello World".into())
        ]]
    );

    let (_, values) = rows(db.execute("SELECT SPLIT_PART('a,b,c', ',', 2)")?);
    assert_eq!(values, vec![vec![Value::String("b".into())]]);

    let (_, values) = rows(db.execute("SELECT CONCAT(NULL, NULL), REPLACE(NULL, 'a', 'b')")?);
    assert_eq!(
        values,
        vec![vec![Value::String(String::new()), Value::Null]]
    );

    db.execute("CREATE TABLE edges HYBRID (id STRING NOT NULL, src STRING, dst STRING)")?;
    db.execute("INSERT INTO edges (id, src, dst) VALUES ('1', 'a', 'b'), ('2', 'b', 'c')")?;
    let (_, join_rows) = rows(db.execute(
        "SELECT l.src, r.dst FROM edges l LEFT JOIN edges r ON l.dst = r.src WHERE l.id = '1'",
    )?);
    assert_eq!(
        join_rows,
        vec![vec![Value::String("a".into()), Value::String("c".into())]]
    );

    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn math_functions_cover_mod_sqrt_log_and_trig() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let (_, values) = rows(db.execute("SELECT MOD(7, 3), DIV(7, 3), SIGN(-4)")?);
    assert_eq!(
        values,
        vec![vec![Value::Int64(1), Value::Int64(2), Value::Int64(-1)]]
    );

    let (_, values) = rows(db.execute("SELECT SQRT(9), CBRT(8), POWER(2, 3)")?);
    match values.first().map(Vec::as_slice) {
        Some([Value::Float64(sqrt), Value::Float64(cbrt), Value::Float64(power)]) => {
            assert!((sqrt - 3.0).abs() < 1e-12);
            assert!((cbrt - 2.0).abs() < 1e-12);
            assert!((power - 8.0).abs() < 1e-12);
        }
        other => panic!("expected root/power results, got {other:?}"),
    }

    let (_, values) = rows(db.execute("SELECT LN(EXP(1)), LOG(100), LOG(2, 8), LOG10(1000)")?);
    let row = values.first().ok_or("missing math row")?;
    match row.as_slice() {
        [Value::Float64(ln), Value::Float64(log), Value::Float64(log2), Value::Float64(log10)] => {
            assert!((ln - 1.0).abs() < 1e-12);
            assert!((log - 2.0).abs() < 1e-12);
            assert!((log2 - 3.0).abs() < 1e-12);
            assert!((log10 - 3.0).abs() < 1e-12);
        }
        other => panic!("expected float math results, got {other:?}"),
    }

    let (_, values) = rows(db.execute("SELECT TRUNC(42.89, 1), DEGREES(PI()), RADIANS(180)")?);
    let row = values.first().ok_or("missing trunc/trig row")?;
    match row.as_slice() {
        [Value::Float64(trunc), Value::Float64(degrees), Value::Float64(radians)] => {
            assert!((trunc - 42.8).abs() < 1e-12);
            assert!((degrees - 180.0).abs() < 1e-12);
            assert!((radians - std::f64::consts::PI).abs() < 1e-12);
        }
        other => panic!("expected trunc/trig results, got {other:?}"),
    }

    let (_, values) = rows(db.execute(
        "SELECT SIN(0), COS(0), TAN(0), ASIN(0), ACOS(1), ATAN(0), ATAN2(0, 1), pg_catalog.sqrt(16)",
    )?);
    let row = values.first().ok_or("missing trig row")?;
    match row.as_slice() {
        [Value::Float64(sin), Value::Float64(cos), Value::Float64(tan), Value::Float64(asin), Value::Float64(acos), Value::Float64(atan), Value::Float64(atan2), Value::Float64(sqrt)] =>
        {
            assert_eq!(*sin, 0.0);
            assert_eq!(*cos, 1.0);
            assert_eq!(*tan, 0.0);
            assert_eq!(*asin, 0.0);
            assert_eq!(*acos, 0.0);
            assert_eq!(*atan, 0.0);
            assert_eq!(*atan2, 0.0);
            assert_eq!(*sqrt, 4.0);
        }
        other => panic!("expected trig results, got {other:?}"),
    }

    let (_, values) = rows(db.execute("SELECT MOD(NULL, 3), SQRT(NULL), PI()")?);
    match values.first().map(Vec::as_slice) {
        Some([Value::Null, Value::Null, Value::Float64(pi)]) => {
            assert!((pi - std::f64::consts::PI).abs() < 1e-15);
        }
        other => panic!("expected NULL math results, got {other:?}"),
    }

    let err = db
        .execute("SELECT SQRT(-1)")
        .expect_err("SQRT rejects negative input");
    assert!(err.to_string().contains("negative"));

    let err = db
        .execute("SELECT MOD(1, 0)")
        .expect_err("MOD rejects a zero divisor");
    assert!(err.to_string().contains("zero"));

    fs::remove_dir_all(&dir)?;
    Ok(())
}
