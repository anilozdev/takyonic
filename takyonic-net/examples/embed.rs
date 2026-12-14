//! Opens an embedded Takyonic database, inserts a row, and reads it back.

use std::error::Error;

use takyonic_net::Takyonic;

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("takyonic-embed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    db.execute("INSERT INTO users (id, name) VALUES ('alice', 'Alice')")?;
    let rows = db.query("SELECT name FROM users WHERE id = 'alice'")?;
    assert_eq!(rows[0].as_str("name"), Some("Alice"));
    db.close()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
