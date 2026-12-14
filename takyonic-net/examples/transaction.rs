//! Runs an embedded transaction that inserts a row and reads it back.

use std::error::Error;

use takyonic_net::Takyonic;

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("takyonic-tx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    // `Takyonic::transaction` runs the closure as one logical unit on the handle.
    let rows = db.transaction(|db| {
        db.execute("INSERT INTO users (id, name) VALUES ('bob', 'Bob')")?;
        db.query("SELECT name FROM users WHERE id = 'bob'")
    })?;
    assert_eq!(rows[0].as_str("name"), Some("Bob"));
    db.close()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
