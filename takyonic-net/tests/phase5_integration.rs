//! End-to-end Phase 5 verification of embedded, TCP, PG wire, and cluster APIs.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use takyonic_net::embedded::{Row, Takyonic};
use takyonic_net::pgwire::{PgConfig, PgServer, PG_VERSION_3};
use takyonic_net::protocol::Frame;
use takyonic_net::server::{Server, ServerConfig};
use takyonic_net::{Cluster, TcpClient};
use takyonic_query::QueryResult;

type BoxResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "takyonic-phase5-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&path);
    path
}

fn cleanup(path: &PathBuf) {
    let _ = std::fs::remove_dir_all(path);
}

fn ids(rows: Vec<Row>) -> Vec<String> {
    rows.into_iter()
        .filter_map(|row| row.as_str("id").map(ToOwned::to_owned))
        .collect()
}

#[test]
fn embedded_crud_graph_fts_and_vector_across_restart() -> BoxResult<()> {
    let dir = temp_dir("embedded");
    {
        let db = Takyonic::open(&dir)?;
        db.execute("CREATE TABLE users FLEXIBLE (id STRING, name STRING, body STRING, vec VECTOR, active BOOL)")?;
        db.execute("CREATE FULLTEXT INDEX ix_body ON users (body)")?;
        db.execute("CREATE VECTOR INDEX ix_vec ON users (vec) METRIC L2 DIMS 2")?;
        db.execute("INSERT INTO users (id, name, body, vec, active) VALUES ('a', 'Alice', 'quick brown fox', [1.0, 0.0], true), ('b', 'Bob', 'lazy dog', [0.0, 1.0], false), ('c', 'Cara', 'quick quick fox', [0.9, 0.1], true)")?;
        db.execute("RELATE users:a -> follows -> users:b")?;
        db.execute("RELATE users:b -> follows -> users:c")?;
        db.flush()?;
    }

    let db = Takyonic::open(&dir)?;
    assert_eq!(db.query("SELECT name FROM users WHERE id = 'b'")?.len(), 1);
    assert_eq!(
        db.query("SELECT id FROM users WHERE name = 'Alice'")?[0].as_str("id"),
        Some("a")
    );
    assert_eq!(
        ids(db.query("SELECT id FROM users:a->follows->users->follows->users")?),
        vec!["c"]
    );
    assert_eq!(
        ids(db.query("SELECT id FROM users WHERE body @@ 'quick fox' LIMIT 2")?),
        vec!["c", "a"]
    );
    assert_eq!(
        ids(db.query("SELECT id FROM users WHERE vec <-> [1.0, 0.0] < 0.5 LIMIT 2")?),
        vec!["a", "c"]
    );

    let mut session_db = db.clone();
    session_db.execute("UPDATE users:b SET active = true")?;
    <Takyonic as takyonic_net::embedded::Session>::ping(&session_db)?;
    <Takyonic as takyonic_net::embedded::Session>::close(&mut session_db)?;
    cleanup(&dir);
    Ok(())
}

fn read_frame(stream: &mut TcpStream) -> BoxResult<takyonic_net::protocol::OwnedFrame> {
    let mut header = vec![0_u8; takyonic_net::protocol::HEADER_SIZE];
    stream.read_exact(&mut header)?;
    let len = u32::from_le_bytes([header[14], header[15], header[16], header[17]]) as usize;
    let mut tail = vec![0_u8; len + 4];
    stream.read_exact(&mut tail)?;
    header.extend_from_slice(&tail);
    Ok(Frame::decode(&header)?.to_owned())
}

#[test]
fn binary_tcp_concurrent_clients_malformed_frames_and_shutdown() -> BoxResult<()> {
    let dir = temp_dir("tcp");
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE t FLEXIBLE (id STRING, n INT)")?;
    let mut server = Server::bind(
        ServerConfig {
            address: "127.0.0.1:0".to_owned(),
            max_connections: 8,
            socket_timeout: Duration::from_secs(10),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;

    let mut handles = Vec::new();
    for index in 0..4_u32 {
        handles.push(thread::spawn(
            move || -> std::result::Result<Vec<String>, String> {
                let mut client = TcpClient::connect(address).map_err(|error| error.to_string())?;
                client.ping().map_err(|error| error.to_string())?;
                let id = format!("client-{index}");
                client
                    .execute(&format!("INSERT INTO t (id, n) VALUES ('{id}', {index})"))
                    .map_err(|error| error.to_string())?;
                let rows = client
                    .query(&format!("SELECT id FROM t WHERE id = '{id}'"))
                    .map_err(|error| error.to_string())?;
                Ok(ids(rows))
            },
        ));
    }
    for handle in handles {
        let result = handle.join().map_err(|_| "client thread panicked")??;
        assert_eq!(result.len(), 1);
    }

    let results = {
        let mut client = TcpClient::connect(address)?;
        ids(client.query("SELECT id FROM t")?)
    };
    assert_eq!(results.len(), 4);

    // A malformed frame must be rejected with an Error response.
    let mut raw = TcpStream::connect(address)?;
    let mut malformed = Frame::encode(takyonic_net::protocol::MessageType::Ping, 0, &[])?;
    malformed[0] = b'X';
    raw.write_all(&malformed)?;
    let response = read_frame(&mut raw)?;
    assert_eq!(response.kind, takyonic_net::protocol::MessageType::Error);

    server.shutdown();
    server.join()?;
    assert!(TcpClient::connect(address).is_err());
    cleanup(&dir);
    Ok(())
}

fn pg_message(stream: &mut TcpStream) -> BoxResult<(u8, Vec<u8>)> {
    let mut tag = [0_u8; 1];
    stream.read_exact(&mut tag)?;
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length)?;
    let len = i32::from_be_bytes(length) - 4;
    let mut body = vec![0_u8; len as usize];
    stream.read_exact(&mut body)?;
    Ok((tag[0], body))
}

#[test]
fn postgresql_wire_handshake_and_simple_query() -> BoxResult<()> {
    let dir = temp_dir("pgwire");
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE t FLEXIBLE (id STRING, n INT)")?;
    db.execute("INSERT INTO t (id, n) VALUES ('a', 1), ('b', 2)")?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".to_owned(),
            timeout: Duration::from_secs(10),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;

    let mut stream = TcpStream::connect(address)?;
    let mut startup = Vec::new();
    startup.extend_from_slice(&PG_VERSION_3.to_be_bytes());
    startup.extend_from_slice(b"user\0tester\0database\0takyonic\0\0");
    let len = (startup.len() + 4) as i32;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(&startup)?;
    stream.flush()?;

    for expected in *b"RSKZ" {
        let (tag, body) = pg_message(&mut stream)?;
        assert_eq!(tag, expected, "unexpected startup message {tag:?}");
        if tag == b'R' {
            assert_eq!(i32::from_be_bytes(body[..4].try_into()?), 0);
        }
    }

    let sql = b"SELECT id, n FROM t\0";
    let mut query = vec![b'Q'];
    query.extend_from_slice(&((sql.len() + 4) as i32).to_be_bytes());
    query.extend_from_slice(sql);
    stream.write_all(&query)?;
    stream.flush()?;

    let (tag, description) = pg_message(&mut stream)?;
    assert_eq!(tag, b'T');
    assert!(description.windows(3).any(|window| window == b"id\0"));
    let mut data_rows = 0;
    loop {
        let (tag, body) = pg_message(&mut stream)?;
        match tag {
            b'D' => {
                data_rows += 1;
                assert!(body
                    .windows(1)
                    .any(|window| window == b"a" || window == b"b"));
            }
            b'C' => {
                assert!(body.starts_with(b"SELECT 2"));
                break;
            }
            other => panic!("unexpected message {other:?}"),
        }
    }
    assert_eq!(data_rows, 2);
    let (tag, _) = pg_message(&mut stream)?;
    assert_eq!(tag, b'Z');

    let mut terminate = vec![b'X'];
    terminate.extend_from_slice(&4_i32.to_be_bytes());
    stream.write_all(&terminate)?;
    server.shutdown();
    server.join()?;
    cleanup(&dir);
    Ok(())
}

#[test]
fn cluster_routes_keys_to_stable_shards() -> BoxResult<()> {
    let dir = temp_dir("cluster");
    let cluster = Cluster::open(&dir, 3)?;
    let owner = cluster.owner("alice");
    let definitions =
        cluster.execute_all("CREATE TABLE users FLEXIBLE (id STRING, name STRING)")?;
    assert!(definitions
        .iter()
        .all(|result| matches!(result, QueryResult::Message(_))));
    cluster.execute("INSERT INTO users (id, name) VALUES ('alice', 'A')")?;
    let rows = cluster.query("SELECT name FROM users WHERE id = 'alice'")?;
    assert_eq!(rows.len(), 1);
    assert!(owner < cluster.len());
    cluster.flush()?;
    cleanup(&dir);
    Ok(())
}
