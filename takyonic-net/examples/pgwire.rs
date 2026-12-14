//! Binds the PostgreSQL wire server and reads a row with a protocol 3.0 client.

use std::error::Error;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use takyonic_net::{PgConfig, PgServer, Takyonic, PG_VERSION_3};

fn main() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("takyonic-pgwire-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    db.execute("INSERT INTO users (id, name) VALUES ('alice', 'Alice')")?;

    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;

    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    // Protocol 3.0 startup. Trust authentication is the default, so no password is sent.
    let mut startup = Vec::new();
    startup.extend_from_slice(&PG_VERSION_3.to_be_bytes());
    startup.extend_from_slice(b"user\0postgres\0database\0takyonic\0\0");
    let mut packet = ((startup.len() + 4) as i32).to_be_bytes().to_vec();
    packet.extend_from_slice(&startup);
    stream.write_all(&packet)?;
    stream.flush()?;
    read_until_ready(&mut stream)?;

    let sql = b"SELECT name FROM users WHERE id = 'alice'\0";
    let mut query = vec![b'Q'];
    query.extend_from_slice(&((sql.len() + 4) as i32).to_be_bytes());
    query.extend_from_slice(sql);
    stream.write_all(&query)?;
    stream.flush()?;
    let rows = read_until_ready(&mut stream)?;
    assert!(
        rows.windows(5).any(|window| window == b"Alice"),
        "expected the pgwire row to contain Alice"
    );

    drop(stream);
    server.shutdown();
    server.join()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn read_until_ready(stream: &mut TcpStream) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut rows = Vec::new();
    loop {
        let (tag, body) = read_message(stream)?;
        if tag == b'E' {
            return Err(format!("postgres error: {}", String::from_utf8_lossy(&body)).into());
        }
        if tag == b'D' {
            rows.extend_from_slice(&body);
        }
        if tag == b'Z' {
            return Ok(rows);
        }
    }
}

fn read_message(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), Box<dyn Error>> {
    let mut header = [0_u8; 5];
    stream.read_exact(&mut header)?;
    let length = i32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    if length < 4 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "postgres message shorter than its header",
        )
        .into());
    }
    let mut body = vec![0_u8; (length as usize) - 4];
    stream.read_exact(&mut body)?;
    Ok((header[0], body))
}
