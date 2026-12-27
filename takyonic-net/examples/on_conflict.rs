//! Inserts UNIQUE NULL values and upserts on a named conflict column.

use std::error::Error;

use takyonic_net::Takyonic;

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("takyonic-on-conflict-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING, hits INT)")?;
    db.execute("CREATE UNIQUE INDEX ix_name ON users (name)")?;
    // UNIQUE indexes use PostgreSQL NULLS DISTINCT: several rows may store NULL.
    db.execute("INSERT INTO users (id, name, hits) VALUES ('a', NULL, 1)")?;
    db.execute("INSERT INTO users (id, name, hits) VALUES ('b', NULL, 2)")?;
    db.execute("INSERT INTO users (id, name, hits) VALUES ('c', 'Alice', 3)")?;
    // ON CONFLICT matches the named columns only. A NULL target never conflicts.
    db.execute(
        "INSERT INTO users (id, name, hits) VALUES ('d', NULL, 4) ON CONFLICT (name) DO NOTHING",
    )?;
    db.execute(
        "INSERT INTO users (id, name, hits) VALUES ('e', 'Alice', 9) ON CONFLICT (name) DO UPDATE SET hits = EXCLUDED.hits",
    )?;
    let nulls = db.query("SELECT id FROM users WHERE name IS NULL")?;
    assert_eq!(nulls.len(), 3);
    let alice = db.query("SELECT hits FROM users WHERE name = 'Alice'")?;
    assert_eq!(alice[0].as_i64("hits"), Some(9));
    db.close()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
