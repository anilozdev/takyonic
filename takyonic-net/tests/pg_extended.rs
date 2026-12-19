//! TCP integration tests for PostgreSQL v3 extended query messages.

use std::error::Error;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use takyonic_net::embedded::Takyonic;
use takyonic_net::{PgConfig, PgServer};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp() -> Result<PathBuf, Box<dyn Error>> {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("takyonic-pg-ext-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

fn cstring(value: &str) -> Vec<u8> {
    let mut out = value.as_bytes().to_vec();
    out.push(0);
    out
}

fn i16be(value: i16) -> [u8; 2] {
    value.to_be_bytes()
}

fn i32be(value: i32) -> [u8; 4] {
    value.to_be_bytes()
}

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&i32be((body.len() + 4) as i32));
    out.extend_from_slice(body);
    out
}

fn parse_body(name: &str, sql: &str, oids: &[i32]) -> Vec<u8> {
    let mut body = cstring(name);
    body.extend_from_slice(&cstring(sql));
    body.extend_from_slice(&i16be(oids.len() as i16));
    for oid in oids {
        body.extend_from_slice(&i32be(*oid));
    }
    body
}

fn bind_body(
    portal: &str,
    statement: &str,
    param_formats: &[i16],
    params: &[Option<&[u8]>],
    result_formats: &[i16],
) -> Vec<u8> {
    let mut body = cstring(portal);
    body.extend_from_slice(&cstring(statement));
    body.extend_from_slice(&i16be(param_formats.len() as i16));
    for format in param_formats {
        body.extend_from_slice(&i16be(*format));
    }
    body.extend_from_slice(&i16be(params.len() as i16));
    for value in params {
        match value {
            None => body.extend_from_slice(&i32be(-1)),
            Some(bytes) => {
                body.extend_from_slice(&i32be(bytes.len() as i32));
                body.extend_from_slice(bytes);
            }
        }
    }
    body.extend_from_slice(&i16be(result_formats.len() as i16));
    for format in result_formats {
        body.extend_from_slice(&i16be(*format));
    }
    body
}

fn describe_body(kind: u8, name: &str) -> Vec<u8> {
    let mut body = vec![kind];
    body.extend_from_slice(&cstring(name));
    body
}

fn execute_body(name: &str, max_rows: i32) -> Vec<u8> {
    let mut body = cstring(name);
    body.extend_from_slice(&i32be(max_rows));
    body
}

#[derive(Debug)]
struct Message {
    tag: u8,
    body: Vec<u8>,
}

struct Client {
    stream: TcpStream,
}

impl Client {
    fn connect(address: std::net::SocketAddr) -> Result<Self, Box<dyn Error>> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut startup = Vec::new();
        startup.extend_from_slice(&i32be(196_608));
        startup.extend_from_slice(b"user\0postgres\0\0");
        let mut packet = Vec::new();
        packet.extend_from_slice(&i32be((startup.len() + 4) as i32));
        packet.extend_from_slice(&startup);
        stream.write_all(&packet)?;
        stream.flush()?;
        let mut client = Self { stream };
        let ready = client.until(b'Z')?;
        assert_eq!(ready.last().map(|message| message.tag), Some(b'Z'));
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
}

fn setup() -> Result<(PathBuf, Takyonic, PgServer), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE items FLEXIBLE (id STRING, qty INT, name STRING)")?;
    db.execute(
        "INSERT INTO items (id, qty, name) VALUES ('a', 5, 'alpha'), ('b', 10, 'beta'), ('c', 20, 'gamma')",
    )?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".to_owned(),
            timeout: Duration::from_secs(5),
        },
        db.clone(),
    )?;
    server.start()?;
    Ok((dir, db, server))
}

fn data_rows(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|message| message.tag == b'D')
        .count()
}

fn text_column(message: &Message) -> String {
    let count = i16::from_be_bytes([message.body[0], message.body[1]]);
    assert_eq!(count, 1);
    let len = i32::from_be_bytes([
        message.body[2],
        message.body[3],
        message.body[4],
        message.body[5],
    ]) as usize;
    String::from_utf8_lossy(&message.body[6..6 + len]).into_owned()
}

#[test]
fn time_bucket_and_window_over_postgres_wire() -> Result<(), Box<dyn Error>> {
    let dir = temp()?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE events FLEXIBLE (id STRING, ts TIMESTAMP, category STRING)")?;
    for (id, nanos, category) in [
        ("a", -1_000_000_000_i64, "x"),
        ("b", 0_i64, "y"),
        ("c", 3_000_000_000_i64, "y"),
        ("d", 6_000_000_000_i64, "x"),
    ] {
        db.engine().execute_with_params(
            "INSERT INTO events (id, ts, category) VALUES ($1, $2, $3)",
            &[
                takyonic_query::Value::String(id.to_owned()),
                takyonic_query::Value::Timestamp(takyonic_query::Timestamp::from_nanos(nanos)),
                takyonic_query::Value::String(category.to_owned()),
            ],
        )?;
    }
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".to_owned(),
            timeout: Duration::from_secs(5),
        },
        db,
    )?;
    server.start()?;
    let mut client = Client::connect(server.address()?)?;

    // Simple query path.
    client.send(
        b'Q',
        &cstring(
            "SELECT TIME_BUCKET('5 seconds', ts) AS bucket, ROW_NUMBER() OVER (ORDER BY ts) AS rn FROM events",
        ),
    )?;
    let simple = client.until(b'Z')?;
    assert_eq!(data_rows(&simple), 4);
    assert_eq!(simple.last().map(|m| m.tag), Some(b'Z'));

    // Extended query path with a bound bucket width.
    client.send(
        b'P',
        &parse_body(
            "ts",
            "SELECT TIME_BUCKET($1, ts) AS bucket, ROW_NUMBER() OVER (PARTITION BY category ORDER BY ts) AS rn FROM events",
            &[25],
        ),
    )?;
    client.send(
        b'B',
        &bind_body("p", "ts", &[0], &[Some(b"5 seconds")], &[0]),
    )?;
    client.send(b'E', &execute_body("p", 0))?;
    client.send(b'S', &[])?;
    let extended = client.until(b'Z')?;
    assert_eq!(data_rows(&extended), 4);
    assert_eq!(extended.last().map(|m| m.tag), Some(b'Z'));

    client.stream.shutdown(Shutdown::Both)?;
    server.shutdown();
    server.join()?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn pipelined_parse_bind_describe_execute_sync_with_params_and_null() -> Result<(), Box<dyn Error>> {
    let (dir, _db, mut server) = setup()?;
    let mut client = Client::connect(server.address()?)?;

    // OID 0 values are inferred from their text representation.
    client.send(
        b'P',
        &parse_body(
            "",
            "SELECT id, qty FROM items WHERE qty > $1 AND qty <= $2 LIMIT $3",
            &[0, 0, 23],
        ),
    )?;
    client.send(
        b'B',
        &bind_body(
            "",
            "",
            &[0, 0, 0],
            &[Some(b"5"), Some(b"20"), Some(b"2")],
            &[0],
        ),
    )?;
    client.send(b'D', &describe_body(b'P', ""))?;
    client.send(b'E', &execute_body("", 0))?;
    client.send(b'S', &[])?;
    let messages = client.until(b'Z')?;
    assert_eq!(messages.first().map(|m| m.tag), Some(b'1'));
    assert!(messages.iter().any(|m| m.tag == b'2'));
    let description = messages
        .iter()
        .find(|m| m.tag == b'T')
        .expect("row description");
    assert_eq!(
        i16::from_be_bytes([description.body[0], description.body[1]]),
        2
    );
    assert_eq!(
        data_rows(&messages),
        2,
        "items 'b' and 'c' have 5 < qty <= 20"
    );
    assert!(messages.iter().any(|m| m.tag == b'C'));
    assert_eq!(messages.last().map(|m| m.tag), Some(b'Z'));

    // NULL in $2 matches nothing under `id != NULL` semantics in TQL: it is
    // coerced to NULL and the predicate simply filters it out.
    client.send(
        b'P',
        &parse_body("nulls", "SELECT id FROM items WHERE id = $1", &[25]),
    )?;
    client.send(b'B', &bind_body("nulls", "nulls", &[0], &[None], &[0]))?;
    client.send(b'E', &execute_body("nulls", 0))?;
    client.send(b'S', &[])?;
    let messages = client.until(b'Z')?;
    assert_eq!(data_rows(&messages), 0);
    assert_eq!(messages.last().map(|m| m.tag), Some(b'Z'));

    client.stream.shutdown(Shutdown::Both)?;
    server.shutdown();
    server.join()?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn named_statement_reuse_binary_formats_and_close() -> Result<(), Box<dyn Error>> {
    let (dir, _db, mut server) = setup()?;
    let mut client = Client::connect(server.address()?)?;

    client.send(
        b'P',
        &parse_body("by_id", "SELECT id FROM items WHERE id = $1", &[25]),
    )?;
    client.send(b'B', &bind_body("p1", "by_id", &[0], &[Some(b"a")], &[0]))?;
    client.send(b'E', &execute_body("p1", 0))?;
    client.send(b'S', &[])?;
    let first = client.until(b'Z')?;
    assert_eq!(data_rows(&first), 1);
    assert_eq!(
        text_column(first.iter().find(|m| m.tag == b'D').expect("row")),
        "a"
    );

    // Binary parameter and result format codes.
    client.send(b'B', &bind_body("p2", "by_id", &[1], &[Some(b"b")], &[1]))?;
    client.send(b'D', &describe_body(b'S', "by_id"))?;
    client.send(b'E', &execute_body("p2", 0))?;
    client.send(b'S', &[])?;
    let second = client.until(b'Z')?;
    assert!(second.iter().any(|m| m.tag == b't'), "ParameterDescription");
    assert_eq!(data_rows(&second), 1);

    client.send(b'C', &describe_body(b'P', "p1"))?;
    client.send(b'C', &describe_body(b'S', "by_id"))?;
    client.send(b'S', &[])?;
    let closed = client.until(b'Z')?;
    assert_eq!(
        closed.iter().filter(|m| m.tag == b'3').count(),
        2,
        "CloseComplete for portal and statement"
    );

    // Closed names are rejected and the session recovers at Sync.
    client.send(b'E', &execute_body("p1", 0))?;
    client.send(b'S', &[])?;
    let errors = client.until(b'Z')?;
    assert_eq!(errors.first().map(|m| m.tag), Some(b'E'));
    assert_eq!(errors.last().map(|m| m.tag), Some(b'Z'));

    client.stream.shutdown(Shutdown::Both)?;
    server.shutdown();
    server.join()?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn execute_paginates_portal_with_max_rows() -> Result<(), Box<dyn Error>> {
    let (dir, _db, mut server) = setup()?;
    let mut client = Client::connect(server.address()?)?;
    client.send(b'P', &parse_body("all", "SELECT id FROM items", &[]))?;
    client.send(b'B', &bind_body("cursor", "all", &[], &[], &[]))?;
    client.send(b'E', &execute_body("cursor", 2))?;
    client.send(b'E', &execute_body("cursor", 2))?;
    client.send(b'S', &[])?;
    let messages = client.until(b'Z')?;
    assert_eq!(data_rows(&messages), 3);
    assert_eq!(
        messages.iter().filter(|m| m.tag == b's').count(),
        1,
        "two suspended pages then completion"
    );
    assert_eq!(messages.iter().filter(|m| m.tag == b'C').count(), 1);
    let complete = messages.iter().find(|m| m.tag == b'C').expect("complete");
    assert!(complete.body.starts_with(b"SELECT 3\0"));

    client.stream.shutdown(Shutdown::Both)?;
    server.shutdown();
    server.join()?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn pipelined_errors_are_discarded_until_sync() -> Result<(), Box<dyn Error>> {
    let (dir, _db, mut server) = setup()?;
    let mut client = Client::connect(server.address()?)?;

    // A failing Bind is followed by valid queued messages. Everything before
    // Sync must be ignored, and Sync restores a clean session.
    client.send(b'B', &bind_body("bad", "missing_statement", &[], &[], &[]))?;
    client.send(b'P', &parse_body("queued", "SELECT id FROM items", &[]))?;
    client.send(b'B', &bind_body("queued_portal", "queued", &[], &[], &[]))?;
    client.send(b'E', &execute_body("queued_portal", 0))?;
    client.send(b'S', &[])?;
    let messages = client.until(b'Z')?;
    assert_eq!(messages.first().map(|m| m.tag), Some(b'E'));
    assert_eq!(messages.len(), 2, "only ErrorResponse and ReadyForQuery");
    assert_eq!(messages.last().map(|m| m.tag), Some(b'Z'));

    // The session is usable again: re-issue the queued pipeline.
    client.send(b'P', &parse_body("queued", "SELECT id FROM items", &[]))?;
    client.send(b'B', &bind_body("queued_portal", "queued", &[], &[], &[]))?;
    client.send(b'E', &execute_body("queued_portal", 0))?;
    client.send(b'S', &[])?;
    let recovered = client.until(b'Z')?;
    assert_eq!(data_rows(&recovered), 3);
    assert_eq!(recovered.last().map(|m| m.tag), Some(b'Z'));

    client.stream.shutdown(Shutdown::Both)?;
    server.shutdown();
    server.join()?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn extended_query_round_trips_are_not_stalled_by_nagle() -> Result<(), Box<dyn Error>> {
    let (dir, _db, mut server) = setup()?;
    let mut client = Client::connect(server.address()?)?;
    client.stream.set_nodelay(true)?;

    // Each iteration is a full Parse/Bind/Describe/Execute/Sync exchange.
    // Without TCP_NODELAY on the accepted socket, Nagle plus delayed ACK
    // adds about 40 ms per statement on Linux and about 200 ms on Windows.
    const ROUNDS: u32 = 24;
    let start = Instant::now();
    for _ in 0..ROUNDS {
        client.send(b'P', &parse_body("", "SELECT 1", &[]))?;
        client.send(b'B', &bind_body("", "", &[], &[], &[]))?;
        client.send(b'D', &describe_body(b'P', ""))?;
        client.send(b'E', &execute_body("", 0))?;
        client.send(b'S', &[])?;
        let messages = client.until(b'Z')?;
        assert_eq!(data_rows(&messages), 1);
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(600),
        "24 extended queries took {elapsed:?}; accepted sockets must disable Nagle"
    );

    client.stream.shutdown(Shutdown::Both)?;
    server.shutdown();
    server.join()?;
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
