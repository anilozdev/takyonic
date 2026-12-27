//! TCP coverage for joins, CTEs, and UPSERT over PostgreSQL v3.

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use takyonic_net::{PgConfig, PgServer, Takyonic};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let path = std::env::temp_dir().join(format!(
        "takyonic-rel-pg-{}-{id}",
        std::process::id(),
        id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn cstr(value: &str) -> Vec<u8> {
    let mut out = value.as_bytes().to_vec();
    out.push(0);
    out
}

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

#[derive(Debug)]
struct Message {
    tag: u8,
    body: Vec<u8>,
}

impl Message {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body)
            .trim_end_matches('\0')
            .to_owned()
    }
}

struct Client {
    stream: TcpStream,
}

impl Client {
    fn connect(address: std::net::SocketAddr) -> Result<Self, Box<dyn Error>> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut startup = Vec::new();
        startup.extend_from_slice(&196_608_i32.to_be_bytes());
        startup.extend_from_slice(b"user\0postgres\0\0");
        let mut packet = Vec::new();
        packet.extend_from_slice(&((startup.len() + 4) as i32).to_be_bytes());
        packet.extend_from_slice(&startup);
        stream.write_all(&packet)?;
        stream.flush()?;
        let mut client = Self { stream };
        client.until(b'Z')?;
        Ok(client)
    }

    fn send(&mut self, tag: u8, body: &[u8]) -> Result<(), Box<dyn Error>> {
        self.stream.write_all(&frame(tag, body))?;
        self.stream.flush()?;
        Ok(())
    }

    fn recv(&mut self) -> Result<Message, Box<dyn Error>> {
        let mut header = [0_u8; 5];
        self.stream.read_exact(&mut header)?;
        let len = i32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if len < 4 {
            return Err("bad message length".into());
        }
        let mut body = vec![0_u8; len - 4];
        self.stream.read_exact(&mut body)?;
        Ok(Message {
            tag: header[0],
            body,
        })
    }

    fn until(&mut self, tag: u8) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut out = Vec::new();
        loop {
            let message = self.recv()?;
            let done = message.tag == tag;
            out.push(message);
            if done {
                return Ok(out);
            }
        }
    }

    fn until_any(&mut self, tags: &[u8]) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut out = Vec::new();
        loop {
            let message = self.recv()?;
            let done = tags.contains(&message.tag);
            out.push(message);
            if done {
                return Ok(out);
            }
        }
    }

    fn simple(&mut self, sql: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        self.send(b'Q', &cstr(sql))?;
        self.until(b'Z')
    }

    fn parse(&mut self, name: &str, sql: &str) -> Result<(), Box<dyn Error>> {
        let mut body = cstr(name);
        body.extend_from_slice(&cstr(sql));
        body.extend_from_slice(&0_i16.to_be_bytes());
        self.send(b'P', &body)?;
        self.until(b'1')?;
        Ok(())
    }

    fn bind(&mut self, portal: &str, statement: &str) -> Result<(), Box<dyn Error>> {
        let mut body = cstr(portal);
        body.extend_from_slice(&cstr(statement));
        for _ in 0..3 {
            body.extend_from_slice(&0_i16.to_be_bytes());
        }
        self.send(b'B', &body)?;
        self.until(b'2')?;
        Ok(())
    }

    fn describe(&mut self, name: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut body = vec![b'S'];
        body.extend_from_slice(&cstr(name));
        self.send(b'D', &body)?;
        self.until_any(b"nT")
    }

    fn execute(&mut self, portal: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut body = cstr(portal);
        body.extend_from_slice(&0_i32.to_be_bytes());
        self.send(b'E', &body)?;
        self.until(b'C')
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.write_all(&frame(b'X', &[]));
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn server(dir: &PathBuf) -> Result<(PgServer, std::net::SocketAddr), Box<dyn Error>> {
    let db = Takyonic::open(dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING, hits INT)")?;
    db.execute("CREATE TABLE events FLEXIBLE (id STRING, user_id STRING, value INT)")?;
    db.execute("CREATE UNIQUE INDEX ix_name ON users (name)")?;
    db.execute("INSERT INTO users (id, name, hits) VALUES ('a', 'Alice', 1), ('b', 'Bob', 2)")?;
    db.execute("INSERT INTO events (id, user_id, value) VALUES ('e1', 'a', 10), ('e2', 'b', 20)")?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    Ok((server, address))
}

#[test]
fn simple_query_join_cte_and_upsert() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let (mut server, address) = server(&dir)?;
    let mut client = Client::connect(address)?;

    let joined =
        client.simple("SELECT u.name, e.value FROM users u JOIN events e ON u.id = e.user_id")?;
    assert_eq!(joined.iter().filter(|m| m.tag == b'D').count(), 2);

    let left = client
        .simple("SELECT u.name, e.value FROM users u LEFT JOIN events e ON u.id = e.user_id")?;
    assert_eq!(left.iter().filter(|m| m.tag == b'D').count(), 2);

    client.simple("INSERT INTO events (id, user_id, value) VALUES ('e3', 'missing', 30)")?;
    let right = client
        .simple("SELECT u.name, e.value FROM users u RIGHT JOIN events e ON u.id = e.user_id")?;
    assert_eq!(right.iter().filter(|m| m.tag == b'D').count(), 3);
    let full = client.simple(
        "SELECT u.name, e.value FROM users u FULL OUTER JOIN events e ON u.id = e.user_id",
    )?;
    assert_eq!(full.iter().filter(|m| m.tag == b'D').count(), 3);

    let cte = client.simple("WITH a AS (SELECT id, name FROM users) SELECT name FROM a")?;
    assert_eq!(cte.iter().filter(|m| m.tag == b'D').count(), 2);

    let catalog = client.simple("SELECT c.relname, n.nspname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace")?;
    assert!(catalog.iter().any(|m| m.tag == b'D'));

    let skipped = client.simple("INSERT INTO users (id, name, hits) VALUES ('a', 'Alice', 99) ON CONFLICT (id) DO NOTHING RETURNING *")?;
    assert_eq!(skipped.iter().filter(|m| m.tag == b'D').count(), 0);

    let updated = client.simple("INSERT INTO users (id, name, hits) VALUES ('x', 'Alice', 99) ON CONFLICT (name) DO UPDATE SET hits = EXCLUDED.hits WHERE users.hits < 50 RETURNING *")?;
    assert_eq!(updated.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(updated
        .iter()
        .any(|m| m.tag == b'C' && m.text() == "INSERT 0 1"));

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn extended_query_upsert_returning() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let (mut server, address) = server(&dir)?;
    let mut client = Client::connect(address)?;

    let sql = "INSERT INTO users (id, name, hits) VALUES ('x', 'Alice', 7) \
               ON CONFLICT (name) DO UPDATE SET hits = EXCLUDED.hits RETURNING *";
    client.parse("upsert", sql)?;
    let described = client.describe("upsert")?;
    assert!(
        described.iter().any(|m| m.tag == b'T'),
        "RETURNING must describe rows: {described:?}"
    );
    client.bind("p", "upsert")?;
    let executed = client.execute("p")?;
    assert_eq!(executed.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(executed
        .iter()
        .any(|m| m.tag == b'C' && m.text() == "INSERT 0 1"));

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}
