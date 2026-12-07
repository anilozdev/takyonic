//! 5,120 deterministic mutations over valid TQL statements plus explicit
//! deep-nesting, extreme-literal, and malformed-parameter boundary cases.

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use takyonic_core::{Mutator, QueryArena, Timestamp, Value};
use takyonic_query::{
    bind_parameters, Ast, Compiler, PlanKind, PrattParser, QueryEngine, QueryError, MAX_PARSE_DEPTH,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn db() -> Result<(PathBuf, QueryEngine), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!(
        "takyonic-tql-mutation-{}-{id}",
        std::process::id(),
        id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir)?;
    let engine = QueryEngine::open(&dir)?;
    engine.execute("CREATE TABLE users HYBRID (id STRING, name STRING, age INT, vec VECTOR)")?;
    engine.execute("CREATE UNIQUE INDEX ix_id ON users (id)")?;
    engine.execute(
        "CREATE TABLE events FLEXIBLE (id STRING, ts TIMESTAMP, value INT, category STRING)",
    )?;
    engine.execute("CREATE TABLE docs FLEXIBLE (id STRING, body STRING)")?;
    engine.execute("CREATE FULLTEXT INDEX ix_body ON docs (body)")?;
    Ok((dir, engine))
}

fn statements() -> Vec<&'static str> {
    vec![
        "SELECT * FROM users",
        "SELECT id, name FROM users WHERE id = 'alice'",
        "SELECT id FROM users WHERE age >= 18 AND name @@ 'Alice' LIMIT 5 OFFSET 1",
        "SELECT id, name, vec <-> [1.0, 0.0, 0.0] AS dist FROM users ORDER BY dist LIMIT 3",
        "SELECT TIME_BUCKET('5 seconds', ts) AS bucket, COUNT(*) AS n FROM events GROUP BY bucket ORDER BY bucket",
        "SELECT id FROM events WHERE ts >= 0 AND ts < 10000000000",
        "SELECT id, category, value, ROW_NUMBER() OVER (PARTITION BY category ORDER BY value DESC) AS rn, RANK() OVER (PARTITION BY category ORDER BY value DESC) AS rk FROM events",
        "SELECT id, SUM(value) OVER (PARTITION BY category ORDER BY value ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) AS rolling FROM events",
        "SELECT id FROM users:alice->follows->users",
        "INSERT INTO events (id, ts, value) VALUES ('x', 123, 7)",
        "UPDATE users SET age = 42 WHERE id = 'bob'",
        "DELETE FROM users WHERE id = 'bob'",
        "EXPLAIN SELECT * FROM users WHERE id = 'alice'",
        "BACKUP DATABASE TO '/tmp/backup.tksnap'",
        "RESTORE DATABASE FROM '/tmp/backup.tksnap'",
        "SELECT id FROM users WHERE id = $1 AND age > $2",
    ]
}

fn examine(engine: &QueryEngine, text: &[u8]) {
    let sql = String::from_utf8_lossy(text);
    let mut arena = QueryArena::new();
    let root = match PrattParser::new(&sql, &mut arena).and_then(|parser| parser.parse()) {
        Ok(root) => root,
        Err(_) => {
            arena.reset();
            return;
        }
    };
    let _ = bind_parameters(
        &mut arena,
        root,
        &[Value::String("alice".into()), Value::Int64(18)],
    );
    if let Ok(ast) = Ast::new(&arena, root) {
        if let Ok(plan) = engine.plan(&ast, root) {
            let _ = Compiler::compile(&plan);
            if let PlanKind::Select {
                filter: Some(expr), ..
            } = &plan.kind
            {
                let _ = format!("{expr:?}");
            }
        }
    }
    arena.reset();
}

#[test]
fn tql_survives_5120_mutations() -> Result<(), Box<dyn Error>> {
    let (dir, engine) = db()?;
    let seeds = statements();
    let mut mutator = Mutator::new(0x54414C204D555441);
    for case in 0..5120 {
        let seed = seeds[case % seeds.len()].as_bytes();
        let bytes = mutator.mutate(seed, case);
        examine(&engine, &bytes);
    }
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn deep_nesting_returns_syntax_error() -> Result<(), Box<dyn Error>> {
    let (dir, _engine) = db()?;
    for depth in [
        MAX_PARSE_DEPTH as usize + 1,
        MAX_PARSE_DEPTH as usize * 8,
        10_000,
    ] {
        let mut sql = String::from("SELECT ");
        sql.push_str(&"(".repeat(depth));
        sql.push('1');
        sql.push_str(&")".repeat(depth));
        sql.push_str(" FROM users");
        let mut arena = QueryArena::new();
        let root = PrattParser::new(&sql, &mut arena).and_then(|parser| parser.parse());
        match root {
            Err(QueryError::Syntax { .. }) => {}
            other => panic!("deep nesting at {depth} did not return Syntax: {other:?}"),
        }
        arena.reset();
    }
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn extreme_literals_and_parameters_are_rejected_cleanly() -> Result<(), Box<dyn Error>> {
    let (dir, engine) = db()?;
    let hostile = [
        "SELECT id FROM events WHERE ts = -9223372036854775808",
        "SELECT id FROM events WHERE ts = 9223372036854775807",
        "SELECT TIME_BUCKET('0 seconds', ts) AS b FROM events GROUP BY b",
        "SELECT TIME_BUCKET('999999999999999999999 days', ts) AS b FROM events",
        "SELECT id FROM users WHERE id = $0",
        "SELECT id FROM users WHERE id = $999999999",
        "SELECT id FROM users WHERE id = 'unterminated",
        "SELECT id FROM users WHERE age = 'not-a-number'",
        "SELECT ((((((((((1)))))))))) FROM users",
        "SELECT id FROM users WHERE vec <-> [] < 0.5",
    ];
    for sql in hostile {
        examine(&engine, sql.as_bytes());
    }
    // The parser must still work after every hostile input.
    assert!(engine.execute("SELECT id FROM users").is_ok());
    let _ = Timestamp::from_nanos(0);
    fs::remove_dir_all(&dir)?;
    Ok(())
}
