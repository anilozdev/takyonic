//! Relational SQL coverage: INNER/LEFT/RIGHT/FULL JOIN, WITH CTEs, and UPSERT.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::Value;
use takyonic_query::{QueryEngine, QueryResult};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn db() -> Result<(PathBuf, QueryEngine), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!(
        "takyonic-relational-{}-{id}",
        std::process::id(),
        id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    let engine = QueryEngine::open(&dir)?;
    engine.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING, age INT)")?;
    engine.execute("CREATE TABLE scores FLEXIBLE (id STRING, user_id STRING, points INT)")?;
    engine.execute("CREATE UNIQUE INDEX ix_name ON users (name)")?;
    engine.execute("INSERT INTO users (id, name, age) VALUES ('a', 'Alice', 30), ('b', 'Bob', 41), ('c', 'Cara', 25)")?;
    engine.execute("INSERT INTO scores (id, user_id, points) VALUES ('s1', 'a', 10), ('s2', 'b', 20), ('s3', 'c', 30)")?;
    Ok((dir, engine))
}

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    match result {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn inner_and_left_join_over_user_tables() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let joined = rows(db.execute(
        "SELECT u.name, s.points FROM users u JOIN scores s ON u.id = s.user_id ORDER BY u.name",
    )?);
    assert_eq!(joined.len(), 3);
    assert_eq!(
        &joined[0][..2],
        &[Value::String("Alice".into()), Value::Int64(10)]
    );

    // Remove a right-hand row and add a NULL join key: LEFT JOIN pads NULLs.
    db.execute("DELETE FROM scores WHERE id = 's2'")?;
    db.execute("INSERT INTO scores (id, points) VALUES ('s4', 99)")?;
    let left = rows(db.execute(
        "SELECT u.name, s.points FROM users u LEFT JOIN scores s ON u.id = s.user_id ORDER BY u.name",
    )?);
    assert_eq!(left.len(), 3);
    assert!(
        left.iter()
            .any(|row| row[0] == Value::String("Bob".into()) && row[1] == Value::Null),
        "unmatched left row must be NULL-padded: {left:?}"
    );
    assert!(
        left.iter().all(|row| row[1] != Value::Int64(99)),
        "NULL keys must not match"
    );

    let non_equi = rows(
        db.execute("SELECT u.name FROM users u JOIN scores s ON u.id < s.user_id ORDER BY u.name")?,
    );
    assert_eq!(non_equi.len(), 2);
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn right_and_full_outer_join_pad_unmatched_rows() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    db.execute("DELETE FROM scores WHERE id = 's2'")?;
    db.execute("INSERT INTO scores (id, user_id, points) VALUES ('s4', 'missing', 99)")?;

    let right = rows(db.execute(
        "SELECT u.name, s.points FROM users u RIGHT JOIN scores s ON u.id = s.user_id ORDER BY s.points",
    )?);
    assert_eq!(
        right.len(),
        3,
        "RIGHT JOIN keeps every score row: {right:?}"
    );
    assert!(
        right
            .iter()
            .any(|row| row[0] == Value::Null && row[1] == Value::Int64(99)),
        "unmatched right row must be NULL-padded: {right:?}"
    );
    assert!(
        right
            .iter()
            .all(|row| row[0] != Value::String("Bob".into())),
        "Bob has no remaining score and must not appear in RIGHT JOIN: {right:?}"
    );

    let full = rows(db.execute(
        "SELECT u.name, s.points FROM users u FULL OUTER JOIN scores s ON u.id = s.user_id",
    )?);
    assert_eq!(
        full.len(),
        4,
        "FULL JOIN keeps unmatched rows from both sides: {full:?}"
    );
    assert!(
        full.iter()
            .any(|row| row[0] == Value::String("Bob".into()) && row[1] == Value::Null),
        "unmatched left row must be NULL-padded: {full:?}"
    );
    assert!(
        full.iter()
            .any(|row| row[0] == Value::Null && row[1] == Value::Int64(99)),
        "unmatched right row must be NULL-padded: {full:?}"
    );

    db.execute("DELETE FROM users")?;
    let empty_left = rows(db.execute(
        "SELECT u.name, s.points FROM users u RIGHT JOIN scores s ON u.id = s.user_id ORDER BY s.points",
    )?);
    assert_eq!(empty_left.len(), 3);
    assert!(
        empty_left.iter().all(|row| row[0] == Value::Null),
        "RIGHT JOIN against an empty left table still emits right rows: {empty_left:?}"
    );

    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn ambiguous_unqualified_columns_are_rejected() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    // `id` exists in both users and scores: projection must be ambiguous.
    let projected = db.execute("SELECT id FROM users u JOIN scores s ON u.id = s.user_id");
    assert!(
        matches!(projected, Err(takyonic_query::QueryError::Semantic { .. })),
        "expected ambiguous column semantic error, got {projected:?}"
    );
    // Unqualified columns inside ON are ambiguous too.
    let on = db.execute("SELECT u.name FROM users u JOIN scores s ON id = user_id");
    assert!(on.is_err(), "expected ambiguous ON reference: {on:?}");
    // Qualified references and single-source columns still work.
    assert!(db
        .execute("SELECT u.id, s.id FROM users u JOIN scores s ON u.id = s.user_id")
        .is_ok());
    assert!(db.execute("SELECT id FROM users").is_ok());
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn orm_style_catalog_join() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let joined = rows(db.execute(
        "SELECT c.relname, n.nspname FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace ORDER BY c.relname",
    )?);
    assert_eq!(joined.len(), 3); // users, scores, ix_name
    assert!(joined
        .iter()
        .all(|row| row[1] == Value::String("public".into())));
    let attributes = rows(db.execute(
        "SELECT c.relname, a.attname FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid WHERE c.relname = 'users' ORDER BY a.attnum",
    )?);
    assert_eq!(attributes.len(), 3);
    assert_eq!(attributes[0][1], Value::String("id".into()));
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn ctes_single_chained_and_joined() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;
    let single = rows(db.execute("WITH adults AS (SELECT id, name FROM users WHERE age >= 30) SELECT name FROM adults ORDER BY name")?);
    assert_eq!(
        single,
        vec![
            vec![Value::String("Alice".into())],
            vec![Value::String("Bob".into())]
        ]
    );

    let aliased = rows(
        db.execute("WITH a(who) AS (SELECT name FROM users WHERE age = 25) SELECT who FROM a")?,
    );
    assert_eq!(aliased, vec![vec![Value::String("Cara".into())]]);

    let chained = rows(db.execute(
        "WITH a AS (SELECT id, name, age FROM users), b AS (SELECT id, name FROM a WHERE age >= 30) SELECT name FROM b ORDER BY name",
    )?);
    assert_eq!(chained.len(), 2);

    let joined_cte = rows(db.execute(
        "WITH targets AS (SELECT id FROM users WHERE age >= 30) SELECT u.name FROM users u JOIN targets t ON u.id = t.id ORDER BY u.name",
    )?);
    assert_eq!(joined_cte.len(), 2);
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn on_conflict_do_nothing_and_update() -> Result<(), Box<dyn Error>> {
    let (dir, db) = db()?;

    // DO NOTHING skips the row, does not count it, and omits it from RETURNING.
    let skipped = rows(db.execute(
        "INSERT INTO users (id, name, age) VALUES ('a', 'Alice', 99) \
         ON CONFLICT (id) DO NOTHING RETURNING *",
    )?);
    assert!(skipped.is_empty());
    let after = rows(db.execute("SELECT age FROM users WHERE id = 'a'")?);
    assert_eq!(after, vec![vec![Value::Int64(30)]]);

    // DO UPDATE applies EXCLUDED.* and the optional WHERE predicate.
    let blocked = rows(db.execute(
        "INSERT INTO users (id, name, age) VALUES ('x', 'Alice', 99) \
         ON CONFLICT (name) DO UPDATE SET age = EXCLUDED.age WHERE users.age > 100 RETURNING *",
    )?);
    assert!(blocked.is_empty());

    let updated = rows(db.execute(
        "INSERT INTO users (id, name, age) VALUES ('x', 'Alice', 99) \
         ON CONFLICT (name) DO UPDATE SET age = EXCLUDED.age WHERE users.age < 50 RETURNING *",
    )?);
    assert_eq!(updated.len(), 1);
    assert!(updated[0].contains(&Value::Int64(99)));
    let after = rows(db.execute("SELECT age FROM users WHERE id = 'a'")?);
    assert_eq!(after, vec![vec![Value::Int64(99)]]);

    // A fresh insert still reports the affected row.
    match db.execute(
        "INSERT INTO users (id, name, age) VALUES ('d', 'Dan', 50) \
                      ON CONFLICT (id) DO NOTHING",
    )? {
        QueryResult::Affected(count) => assert_eq!(count, 1),
        other => panic!("expected affected count, got {other:?}"),
    }
    assert!(db
        .execute(
            "INSERT INTO users (id, name, age) VALUES ('d', 'Dan', 50) \
                        ON CONFLICT (bad_col) DO NOTHING"
        )
        .is_err());

    // Conflict detection must use the named UNIQUE column, not any field
    // that happens to equal the inserted value. `id = '0'` sorts first, so a
    // scan that matches any equal field would update the decoy row.
    db.execute("INSERT INTO users (id, name, age) VALUES ('0', 'decoy', 10)")?;
    match db.execute(
        "INSERT INTO users (id, name, age) VALUES ('x', '0', 99) \
         ON CONFLICT (name) DO NOTHING RETURNING id",
    )? {
        QueryResult::Rows { rows, .. } => {
            assert_eq!(
                rows,
                vec![vec![Value::String("x".into())]],
                "ON CONFLICT (name) must insert when only a different column equals the name"
            );
        }
        other => panic!("expected RETURNING rows, got {other:?}"),
    }
    let decoy = rows(db.execute("SELECT name, age FROM users WHERE id = '0'")?);
    assert_eq!(
        decoy,
        vec![vec![Value::String("decoy".into()), Value::Int64(10)]],
        "row whose id equals the conflict name must stay unchanged"
    );

    // NULL unique values never conflict, so ON CONFLICT inserts a new row.
    db.execute("INSERT INTO users (id, name, age) VALUES ('n1', NULL, 1)")?;
    match db.execute(
        "INSERT INTO users (id, name, age) VALUES ('n2', NULL, 2) \
         ON CONFLICT (name) DO NOTHING",
    )? {
        QueryResult::Affected(count) => assert_eq!(count, 1),
        other => panic!("expected affected insert, got {other:?}"),
    }
    let null_names = rows(db.execute("SELECT id FROM users WHERE name IS NULL ORDER BY id")?);
    assert_eq!(
        null_names,
        vec![
            vec![Value::String("n1".into())],
            vec![Value::String("n2".into())]
        ]
    );
    fs::remove_dir_all(&dir)?;
    Ok(())
}
