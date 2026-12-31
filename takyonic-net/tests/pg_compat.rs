//! TCP integration tests for driver compatibility over PostgreSQL v3:
//! virtual catalogs, handshake functions, `SET`/`SHOW`, and `RETURNING` in
//! both Simple Query and Extended Query flows.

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
        "takyonic-pg-compat-net-{}-{id}",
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

#[derive(Debug, Clone)]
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
        startup.extend_from_slice(b"user\0postgres\0database\0takyonic\0\0");
        let mut packet = Vec::new();
        packet.extend_from_slice(&((startup.len() + 4) as i32).to_be_bytes());
        packet.extend_from_slice(&startup);
        stream.write_all(&packet)?;
        stream.flush()?;
        let mut client = Self { stream };
        let ready = client.until(b'Z')?;
        assert_eq!(ready.last().map(|m| m.tag), Some(b'Z'));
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
        self.until_any(&[tag])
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

    fn parse(
        &mut self,
        name: &str,
        sql: &str,
        oids: &[i32],
    ) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut body = cstr(name);
        body.extend_from_slice(&cstr(sql));
        body.extend_from_slice(&(oids.len() as i16).to_be_bytes());
        for oid in oids {
            body.extend_from_slice(&oid.to_be_bytes());
        }
        self.send(b'P', &body)?;
        self.until(b'1')
    }

    fn describe_statement(&mut self, name: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut body = vec![b'S'];
        body.extend_from_slice(&cstr(name));
        self.send(b'D', &body)?;
        self.until_any(b"nT")
    }

    fn bind(&mut self, portal: &str, statement: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut body = cstr(portal);
        body.extend_from_slice(&cstr(statement));
        body.extend_from_slice(&0_i16.to_be_bytes()); // parameter formats
        body.extend_from_slice(&0_i16.to_be_bytes()); // parameters
        body.extend_from_slice(&0_i16.to_be_bytes()); // result formats
        self.send(b'B', &body)?;
        self.until(b'2')
    }

    fn execute(&mut self, portal: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut body = cstr(portal);
        body.extend_from_slice(&0_i32.to_be_bytes());
        self.send(b'E', &body)?;
        self.until(b'C')
    }

    fn sync(&mut self) -> Result<Vec<Message>, Box<dyn Error>> {
        self.send(b'S', &[])?;
        self.until(b'Z')
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.write_all(&frame(b'X', &[]));
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn assert_data_rows(messages: &[Message], expected: usize) {
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), expected);
}

fn data_row_text(message: &Message) -> String {
    // DataRow: int16 field count, then int32 length + bytes per field.
    if message.body.len() < 6 {
        return String::new();
    }
    let len = i32::from_be_bytes([
        message.body[2],
        message.body[3],
        message.body[4],
        message.body[5],
    ]);
    if len < 0 {
        return String::new();
    }
    let start = 6;
    let end = start + len as usize;
    String::from_utf8_lossy(message.body.get(start..end).unwrap_or(&[])).into_owned()
}

#[test]
fn simple_query_compatibility() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING, age INT)")?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;

    let messages = client.simple("SELECT relname, relkind FROM pg_catalog.pg_class")?;
    assert!(messages.iter().any(|m| m.tag == b'T'));
    assert_data_rows(&messages, 1);

    let messages = client.simple("SELECT version(), current_schema()")?;
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(messages
        .iter()
        .any(|m| m.body.windows(20).any(|w| w == b"PostgreSQL 16.0 (Tak")));

    let messages = client.simple("SET client_encoding = 'UTF8'")?;
    assert!(messages.iter().any(|m| m.tag == b'C' && m.text() == "SET"));

    let messages = client.simple("SHOW server_version")?;
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(messages.iter().any(|m| m.tag == b'C' && m.text() == "SHOW"));

    let messages =
        client.simple("INSERT INTO users (id, name, age) VALUES ('a', 'Alice', 30) RETURNING *")?;
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(messages
        .iter()
        .any(|m| m.tag == b'C' && m.text() == "INSERT 0 1"));

    let messages =
        client.simple("UPDATE users SET age = 31 WHERE id = 'a' RETURNING id, age AS new_age")?;
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(messages
        .iter()
        .any(|m| m.tag == b'C' && m.text() == "UPDATE 1"));

    let messages = client.simple("DELETE FROM users WHERE id = 'a' RETURNING id")?;
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(messages
        .iter()
        .any(|m| m.tag == b'C' && m.text() == "DELETE 1"));

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn greatest_and_least_over_simple_query() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;

    let messages = client.simple("SELECT GREATEST(1, 3, 2)")?;
    assert_data_rows(&messages, 1);
    let row = messages
        .iter()
        .find(|m| m.tag == b'D')
        .ok_or("missing GREATEST data row")?;
    assert_eq!(data_row_text(row), "3");

    let messages = client.simple("SELECT LEAST(NULL, 8, 2)")?;
    assert_data_rows(&messages, 1);
    let row = messages
        .iter()
        .find(|m| m.tag == b'D')
        .ok_or("missing LEAST data row")?;
    assert_eq!(data_row_text(row), "2");

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn string_functions_over_simple_query() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;

    let messages = client.simple("SELECT CONCAT('a', NULL, 'b')")?;
    assert_data_rows(&messages, 1);
    let row = messages
        .iter()
        .find(|m| m.tag == b'D')
        .ok_or("missing CONCAT data row")?;
    assert_eq!(data_row_text(row), "ab");

    let messages = client.simple("SELECT LEFT('abcdef', 3)")?;
    assert_data_rows(&messages, 1);
    let row = messages
        .iter()
        .find(|m| m.tag == b'D')
        .ok_or("missing LEFT data row")?;
    assert_eq!(data_row_text(row), "abc");

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn simple_query_supports_semicolon_delimited_statements() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;

    // Semicolons inside string literals must not split the statement.
    let messages = client.simple("SELECT 'a;b'; SELECT 2; SHOW server_version;")?;
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), 3);
    assert_eq!(messages.iter().filter(|m| m.tag == b'C').count(), 3);
    assert_eq!(messages.iter().filter(|m| m.tag == b'Z').count(), 1);
    assert!(messages
        .iter()
        .any(|m| m.tag == b'D' && m.body.windows(3).any(|w| w == b"a;b")));

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn extended_query_returning() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;

    let sql = "INSERT INTO users (id, name) VALUES ('e', 'Extended') RETURNING id, name";
    client.parse("ins", sql, &[])?;
    // RETURNING statements must be described as row-producing.
    let describe = client.describe_statement("ins")?;
    assert!(
        describe.iter().any(|m| m.tag == b'T'),
        "expected RowDescription: {describe:?}"
    );
    client.bind("p", "ins")?;
    let executed = client.execute("p")?;
    assert_eq!(executed.iter().filter(|m| m.tag == b'D').count(), 1);
    assert!(executed
        .iter()
        .any(|m| m.tag == b'C' && m.text() == "INSERT 0 1"));
    client.sync()?;

    // A non-RETURNING DML statement is described as NoData and emits no rows.
    client.parse(
        "plain",
        "INSERT INTO users (id, name) VALUES ('p', 'Plain')",
        &[],
    )?;
    let describe = client.describe_statement("plain")?;
    assert!(describe.iter().any(|m| m.tag == b'n'));
    client.bind("p2", "plain")?;
    let executed = client.execute("p2")?;
    assert!(executed.iter().all(|m| m.tag != b'D'));
    assert!(executed
        .iter()
        .any(|m| m.tag == b'C' && m.text() == "INSERT 0 1"));
    client.sync()?;

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Drivers fetch `EXPLAIN` output as a `QUERY PLAN` result set; a bare
/// CommandComplete makes `cursor.fetchall()` fail in libpq bindings.
#[test]
fn explain_emits_query_plan_rows() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;

    let messages = client.simple("EXPLAIN SELECT * FROM users")?;
    assert!(
        messages
            .iter()
            .any(|m| m.tag == b'T' && m.body.windows(11).any(|w| w == b"QUERY PLAN\0")),
        "expected RowDescription for QUERY PLAN: {messages:?}"
    );
    assert_eq!(messages.iter().filter(|m| m.tag == b'D').count(), 1);

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Driver session control statements and typed result OIDs used by ORMs.
#[test]
fn orm_session_commands_and_typed_oids() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;

    let messages = client.simple(
        "BEGIN; SAVEPOINT \"sp_1\"; ROLLBACK TO SAVEPOINT \"sp_1\"; RELEASE \"sp_1\"; \
         COMMIT; DEALLOCATE ALL; SHOW transaction isolation level;",
    )?;
    assert_eq!(messages.iter().filter(|m| m.tag == b'Z').count(), 1);
    assert!(messages
        .iter()
        .any(|m| m.tag == b'D' && m.text().contains("repeatable read")));

    let typed = client.simple("SELECT 7::INTEGER AS n")?;
    let description = typed
        .iter()
        .find(|m| m.tag == b'T')
        .ok_or("missing RowDescription")?;
    // [count i16][name\0][table oid i32][attr i16][type oid i32]
    let name_end = description.body[2..]
        .iter()
        .position(|byte| *byte == 0)
        .ok_or("unterminated column name")?
        + 3;
    let oid = i32::from_be_bytes([
        description.body[name_end + 6],
        description.body[name_end + 7],
        description.body[name_end + 8],
        description.body[name_end + 9],
    ]);
    assert_eq!(oid, 20, "integer literal should advertise int8 OID");

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

/// libpq-based clients (psql, psycopg, JDBC) probe SSL and GSS encryption
/// before the real startup packet. Each probe must receive a single `N`
/// byte, never an ErrorResponse, or the connection fails during handshake.
#[test]
fn startup_answers_ssl_and_gssenc_probes_with_n() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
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
    for code in [80_877_103_i32, 80_877_104_i32] {
        stream.write_all(&8_i32.to_be_bytes())?;
        stream.write_all(&code.to_be_bytes())?;
        stream.flush()?;
        let mut reply = [0_u8; 1];
        stream.read_exact(&mut reply)?;
        assert_eq!(
            reply[0], b'N',
            "encryption probe {code} must be declined with N"
        );
    }

    let mut startup = Vec::new();
    startup.extend_from_slice(&196_608_i32.to_be_bytes());
    startup.extend_from_slice(b"user\0postgres\0database\0takyonic\0\0");
    let mut packet = ((startup.len() + 4) as i32).to_be_bytes().to_vec();
    packet.extend_from_slice(&startup);
    stream.write_all(&packet)?;
    stream.flush()?;

    let mut client = Client { stream };
    let ready = client.until(b'Z')?;
    assert_eq!(ready.last().map(|m| m.tag), Some(b'Z'));
    assert!(
        ready.iter().any(|m| m.tag == b'R'),
        "expected AuthenticationOk"
    );

    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}
