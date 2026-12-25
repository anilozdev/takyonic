//! Wave 3 — Hermitage Snapshot Isolation verification over live pgwire.
//!
//! Two or more simultaneous PostgreSQL v3 client connections drive step-
//! synchronized scenarios from Martin Kleppmann's Hermitage work. Every test
//! uses the standard [`std::sync::Barrier`] (no third-party test framework).
//! Both Simple Query (`Q`) and Extended Query (`P`/`B`/`D`/`E`/`S`) are covered.

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use takyonic_net::pgwire::{PgConfig, PgServer};
use takyonic_net::Takyonic;

type BoxResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
type ThreadResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Debug)]
struct Message {
    tag: u8,
    body: Vec<u8>,
}

struct Client {
    stream: TcpStream,
}

fn cstring(text: &str) -> Vec<u8> {
    let mut out = text.as_bytes().to_vec();
    out.push(0);
    out
}

fn frame(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    out.extend_from_slice(&((body.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(body);
    out
}

impl Client {
    fn connect(address: SocketAddr) -> BoxResult<Self> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        stream.set_write_timeout(Some(Duration::from_secs(20)))?;
        let mut startup = Vec::new();
        startup.extend_from_slice(&196_608_i32.to_be_bytes());
        startup.extend_from_slice(b"user\0postgres\0database\0takyonic\0\0");
        let mut packet = Vec::new();
        packet.extend_from_slice(&((startup.len() + 4) as i32).to_be_bytes());
        packet.extend_from_slice(&startup);
        stream.write_all(&packet)?;
        stream.flush()?;
        let mut client = Self { stream };
        client.until(b'Z')?;
        Ok(client)
    }

    fn send(&mut self, tag: u8, body: &[u8]) -> BoxResult<()> {
        self.stream.write_all(&frame(tag, body))?;
        self.stream.flush()?;
        Ok(())
    }

    fn recv(&mut self) -> BoxResult<Message> {
        let mut header = [0_u8; 5];
        self.stream.read_exact(&mut header)?;
        let length = i32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        if !(4..=16 * 1024 * 1024).contains(&length) {
            return Err("invalid backend message length".into());
        }
        let mut body = vec![0_u8; length as usize - 4];
        self.stream.read_exact(&mut body)?;
        Ok(Message {
            tag: header[0],
            body,
        })
    }

    fn until(&mut self, tag: u8) -> BoxResult<Vec<Message>> {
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

    fn simple(&mut self, sql: &str) -> BoxResult<Vec<Message>> {
        self.send(b'Q', &cstring(sql))?;
        self.until(b'Z')
    }

    fn extended(&mut self, sql: &str) -> BoxResult<Vec<Message>> {
        let mut parse = cstring("");
        parse.extend_from_slice(&cstring(sql));
        parse.extend_from_slice(&0_i16.to_be_bytes());
        self.send(b'P', &parse)?;
        let mut bind = cstring("");
        bind.extend_from_slice(&cstring(""));
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        bind.extend_from_slice(&0_i16.to_be_bytes());
        self.send(b'B', &bind)?;
        let mut describe = vec![b'P'];
        describe.extend_from_slice(&cstring(""));
        self.send(b'D', &describe)?;
        let mut execute = cstring("");
        execute.extend_from_slice(&0_i32.to_be_bytes());
        self.send(b'E', &execute)?;
        self.send(b'S', &[])?;
        self.until(b'Z')
    }
}

/// Parses the `C` (SQLSTATE) field of an `ErrorResponse`.
fn sqlstate(messages: &[Message]) -> Option<String> {
    for message in messages.iter().filter(|message| message.tag == b'E') {
        let mut position = 0;
        while position < message.body.len() {
            let field = message.body[position];
            position += 1;
            if field == 0 {
                break;
            }
            let end = message.body[position..]
                .iter()
                .position(|byte| *byte == 0)
                .map_or(message.body.len(), |offset| position + offset);
            let value = String::from_utf8_lossy(&message.body[position..end]).into_owned();
            if field == b'C' {
                return Some(value);
            }
            position = end.saturating_add(1);
        }
    }
    None
}

fn data_rows(messages: &[Message]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for message in messages.iter().filter(|message| message.tag == b'D') {
        if message.body.len() < 2 {
            continue;
        }
        let count = i16::from_be_bytes([message.body[0], message.body[1]]);
        let mut position = 2;
        let mut row = Vec::new();
        for _ in 0..count.max(0) {
            if position + 4 > message.body.len() {
                break;
            }
            let length = i32::from_be_bytes([
                message.body[position],
                message.body[position + 1],
                message.body[position + 2],
                message.body[position + 3],
            ]);
            position += 4;
            if length < 0 {
                row.push("NULL".to_owned());
            } else {
                let end = position
                    .saturating_add(length as usize)
                    .min(message.body.len());
                row.push(String::from_utf8_lossy(&message.body[position..end]).into_owned());
                position = end;
            }
        }
        rows.push(row);
    }
    rows
}

fn value(messages: &[Message]) -> Option<String> {
    data_rows(messages)
        .first()
        .and_then(|row| row.first())
        .cloned()
}

fn status(messages: &[Message]) -> Option<u8> {
    messages
        .iter()
        .rev()
        .find(|message| message.tag == b'Z')
        .and_then(|message| message.body.first().copied())
}

fn assert_ok(messages: &[Message], context: &str) {
    if let Some(code) = sqlstate(messages) {
        panic!("{context}: unexpected SQLSTATE {code}");
    }
}

fn assert_code(messages: &[Message], expected: &str, context: &str) {
    assert_eq!(
        sqlstate(messages).as_deref(),
        Some(expected),
        "{context}: expected SQLSTATE {expected}, got {:?}",
        sqlstate(messages)
    );
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir() -> BoxResult<PathBuf> {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("takyonic-hermitage-{}-{id}", std::process::id()));
    if path.exists() {
        fs::remove_dir_all(&path)?;
    }
    fs::create_dir_all(&path)?;
    Ok(path)
}

struct Fixture {
    dir: PathBuf,
    server: PgServer,
    address: SocketAddr,
}

impl Fixture {
    fn new() -> BoxResult<Self> {
        let dir = temp_dir()?;
        let db = Takyonic::open(&dir)?;
        let mut server = PgServer::bind(
            PgConfig {
                address: "127.0.0.1:0".to_owned(),
                timeout: Duration::from_secs(20),
            },
            db,
        )?;
        let address = server.address()?;
        server.start()?;
        Ok(Self {
            dir,
            server,
            address,
        })
    }

    fn setup(&self, sql: &str) -> BoxResult<()> {
        let mut client = Client::connect(self.address)?;
        let messages = client.simple(sql)?;
        assert_ok(&messages, "fixture setup");
        Ok(())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.shutdown();
        let _ = self.server.join();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn g0_dirty_write_is_isolated_and_conflict_uses_40001() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE g0 (id STRING, val INT)")?;
    fixture.setup("INSERT INTO g0 (id, val) VALUES ('r', 0)")?;

    let barrier = Arc::new(Barrier::new(2));
    let commit_barrier = Arc::new(Barrier::new(2));
    let first = thread::spawn({
        let barrier = Arc::clone(&barrier);
        let commit_barrier = Arc::clone(&commit_barrier);
        let address = fixture.address;
        move || -> ThreadResult<(Vec<Message>, Vec<Message>)> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            let update = client.simple("UPDATE g0 SET val = 1 WHERE id = 'r'")?;
            assert_ok(&update, "session 1 uncommitted UPDATE");
            barrier.wait();
            commit_barrier.wait();
            let commit = client.simple("COMMIT")?;
            let next = client.simple("SELECT val FROM g0 WHERE id = 'r'")?;
            Ok((commit, next))
        }
    });
    let second = thread::spawn({
        let barrier = Arc::clone(&barrier);
        let commit_barrier = Arc::clone(&commit_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            let update = client.simple("UPDATE g0 SET val = 2 WHERE id = 'r'")?;
            assert_ok(&update, "session 2 uncommitted UPDATE");
            barrier.wait();
            let commit = client.simple("COMMIT")?;
            commit_barrier.wait();
            Ok(commit)
        }
    });

    let (first_commit, first_next) = first.join().map_err(|_| "session 1 panicked")??;
    let second_commit = second.join().map_err(|_| "session 2 panicked")??;
    assert_ok(&second_commit, "first committer");
    assert_code(&first_commit, "40001", "second committer must abort");
    // PostgreSQL ends the transaction block when COMMIT fails: the
    // transaction is rolled back and the session is idle again, so the next
    // statement runs normally instead of failing with 25P02.
    assert_eq!(status(&first_commit), Some(b'I'));
    assert_ok(&first_next, "statement after a failed COMMIT");
    assert_eq!(value(&first_next).as_deref(), Some("2"));
    assert_eq!(status(&first_next), Some(b'I'));

    let mut client = Client::connect(fixture.address)?;
    assert_eq!(
        value(&client.simple("SELECT val FROM g0 WHERE id = 'r'")?).as_deref(),
        Some("2")
    );
    Ok(())
}

#[test]
fn g1_dirty_and_aborted_reads_are_never_observed() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE g1 (id STRING, val INT)")?;
    fixture.setup("INSERT INTO g1 (id, val) VALUES ('r', 0)")?;

    let first_barrier = Arc::new(Barrier::new(2));
    let second_barrier = Arc::new(Barrier::new(2));
    let writer = thread::spawn({
        let first_barrier = Arc::clone(&first_barrier);
        let second_barrier = Arc::clone(&second_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            client.simple("UPDATE g1 SET val = 1 WHERE id = 'r'")?;
            client.simple("UPDATE g1 SET val = 2 WHERE id = 'r'")?;
            first_barrier.wait();
            second_barrier.wait();
            client.simple("ROLLBACK")
        }
    });
    let reader = thread::spawn({
        let first_barrier = Arc::clone(&first_barrier);
        let second_barrier = Arc::clone(&second_barrier);
        let address = fixture.address;
        move || -> ThreadResult<(Vec<Message>, Vec<Message>)> {
            let mut client = Client::connect(address)?;
            first_barrier.wait();
            let during = client.simple("SELECT val FROM g1 WHERE id = 'r'")?;
            second_barrier.wait();
            let after = client.simple("SELECT val FROM g1 WHERE id = 'r'")?;
            Ok((during, after))
        }
    });

    let rollback = writer.join().map_err(|_| "writer panicked")??;
    let (during, after) = reader.join().map_err(|_| "reader panicked")??;
    assert_ok(&rollback, "writer ROLLBACK");
    assert_eq!(value(&during).as_deref(), Some("0"));
    assert_eq!(value(&after).as_deref(), Some("0"));
    Ok(())
}

#[test]
fn p2_repeatable_read_is_preserved() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE p2 (id STRING, val INT)")?;
    fixture.setup("INSERT INTO p2 (id, val) VALUES ('r', 10)")?;

    let first_barrier = Arc::new(Barrier::new(2));
    let second_barrier = Arc::new(Barrier::new(2));
    let reader = thread::spawn({
        let first_barrier = Arc::clone(&first_barrier);
        let second_barrier = Arc::clone(&second_barrier);
        let address = fixture.address;
        move || -> ThreadResult<(Vec<Message>, Vec<Message>)> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
            let before = client.simple("SELECT val FROM p2 WHERE id = 'r'")?;
            first_barrier.wait();
            second_barrier.wait();
            let after = client.simple("SELECT val FROM p2 WHERE id = 'r'")?;
            client.simple("COMMIT")?;
            Ok((before, after))
        }
    });
    let writer = thread::spawn({
        let first_barrier = Arc::clone(&first_barrier);
        let second_barrier = Arc::clone(&second_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            first_barrier.wait();
            let update = client.simple("UPDATE p2 SET val = 99 WHERE id = 'r'")?;
            let commit = client.simple("COMMIT")?;
            second_barrier.wait();
            assert_ok(&update, "P2 writer UPDATE");
            Ok(commit)
        }
    });

    let (before, after) = reader.join().map_err(|_| "reader panicked")??;
    let commit = writer.join().map_err(|_| "writer panicked")??;
    assert_ok(&commit, "P2 writer COMMIT");
    assert_eq!(value(&before).as_deref(), Some("10"));
    assert_eq!(value(&after).as_deref(), Some("10"));
    Ok(())
}

#[test]
fn p3_phantom_read_is_preserved() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE p3 (id STRING, grp STRING)")?;
    fixture.setup("INSERT INTO p3 (id, grp) VALUES ('a', 'x'), ('b', 'x')")?;

    let first_barrier = Arc::new(Barrier::new(2));
    let second_barrier = Arc::new(Barrier::new(2));
    let reader = thread::spawn({
        let first_barrier = Arc::clone(&first_barrier);
        let second_barrier = Arc::clone(&second_barrier);
        let address = fixture.address;
        move || -> ThreadResult<(Vec<Message>, Vec<Message>)> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            let before = client.simple("SELECT id FROM p3 WHERE grp = 'x'")?;
            first_barrier.wait();
            second_barrier.wait();
            let after = client.simple("SELECT id FROM p3 WHERE grp = 'x'")?;
            client.simple("COMMIT")?;
            Ok((before, after))
        }
    });
    let writer = thread::spawn({
        let first_barrier = Arc::clone(&first_barrier);
        let second_barrier = Arc::clone(&second_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            first_barrier.wait();
            client.simple("INSERT INTO p3 (id, grp) VALUES ('c', 'x')")?;
            let commit = client.simple("DELETE FROM p3 WHERE id = 'a'")?;
            let commit = if sqlstate(&commit).is_none() {
                client.simple("COMMIT")?
            } else {
                commit
            };
            second_barrier.wait();
            Ok(commit)
        }
    });

    let (before, after) = reader.join().map_err(|_| "reader panicked")??;
    let commit = writer.join().map_err(|_| "writer panicked")??;
    assert_ok(&commit, "P3 writer");
    assert_eq!(data_rows(&before), vec![vec!["a"], vec!["b"]]);
    assert_eq!(data_rows(&after), vec![vec!["a"], vec!["b"]]);
    Ok(())
}

#[test]
fn p4_lost_update_is_prevented_with_40001() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE p4 (id STRING, val INT)")?;
    fixture.setup("INSERT INTO p4 (id, val) VALUES ('counter', 0)")?;

    let barrier = Arc::new(Barrier::new(2));
    let commit_barrier = Arc::new(Barrier::new(2));
    let first = thread::spawn({
        let barrier = Arc::clone(&barrier);
        let commit_barrier = Arc::clone(&commit_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            assert_eq!(
                value(&client.simple("SELECT val FROM p4 WHERE id = 'counter'")?).as_deref(),
                Some("0")
            );
            barrier.wait();
            client.simple("UPDATE p4 SET val = val + 1 WHERE id = 'counter'")?;
            let commit = client.simple("COMMIT")?;
            commit_barrier.wait();
            Ok(commit)
        }
    });
    let second = thread::spawn({
        let barrier = Arc::clone(&barrier);
        let commit_barrier = Arc::clone(&commit_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            assert_eq!(
                value(&client.simple("SELECT val FROM p4 WHERE id = 'counter'")?).as_deref(),
                Some("0")
            );
            barrier.wait();
            client.simple("UPDATE p4 SET val = val + 1 WHERE id = 'counter'")?;
            commit_barrier.wait();
            client.simple("COMMIT")
        }
    });

    // The second session waits after its UPDATE; the first commits first.
    let first_commit = first.join().map_err(|_| "first panicked")??;
    let second_commit = second.join().map_err(|_| "second panicked")??;
    assert_ok(&first_commit, "P4 first COMMIT");
    assert_code(&second_commit, "40001", "P4 lost update must abort");

    let mut client = Client::connect(fixture.address)?;
    assert_eq!(
        value(&client.simple("SELECT val FROM p4 WHERE id = 'counter'")?).as_deref(),
        Some("1")
    );
    Ok(())
}

#[test]
fn g2_item_write_skew_commits_both_disjoint_updates() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE g2 (id STRING, val INT)")?;
    fixture.setup("INSERT INTO g2 (id, val) VALUES ('1', 0), ('2', 0)")?;

    let barrier = Arc::new(Barrier::new(2));
    let commit_barrier = Arc::new(Barrier::new(2));
    let first = thread::spawn({
        let barrier = Arc::clone(&barrier);
        let commit_barrier = Arc::clone(&commit_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            assert_eq!(
                value(&client.simple("SELECT val FROM g2 WHERE id = '1'")?).as_deref(),
                Some("0")
            );
            barrier.wait();
            client.simple("UPDATE g2 SET val = 1 WHERE id = '1'")?;
            commit_barrier.wait();
            client.simple("COMMIT")
        }
    });
    let second = thread::spawn({
        let barrier = Arc::clone(&barrier);
        let commit_barrier = Arc::clone(&commit_barrier);
        let address = fixture.address;
        move || -> ThreadResult<Vec<Message>> {
            let mut client = Client::connect(address)?;
            client.simple("BEGIN")?;
            assert_eq!(
                value(&client.simple("SELECT val FROM g2 WHERE id = '2'")?).as_deref(),
                Some("0")
            );
            barrier.wait();
            client.simple("UPDATE g2 SET val = 1 WHERE id = '2'")?;
            client.simple("COMMIT")?;
            commit_barrier.wait();
            Ok(Vec::new())
        }
    });

    let first_commit = first.join().map_err(|_| "first panicked")??;
    second.join().map_err(|_| "second panicked")??;
    assert_ok(&first_commit, "G2-item disjoint COMMIT");
    let mut client = Client::connect(fixture.address)?;
    let rows = data_rows(&client.simple("SELECT val FROM g2 ORDER BY id")?);
    assert_eq!(rows, vec![vec!["1"], vec!["1"]]);
    Ok(())
}

#[test]
fn transaction_modes_and_read_only_enforcement() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE modes (id STRING, val INT)")?;
    let mut client = Client::connect(fixture.address)?;

    let begin = client.simple("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY")?;
    assert_ok(&begin, "BEGIN SERIALIZABLE READ ONLY");
    assert_eq!(status(&begin), Some(b'T'));
    assert_eq!(
        value(&client.simple("SHOW transaction_isolation")?).as_deref(),
        Some("serializable")
    );
    let rejected = client.simple("INSERT INTO modes (id, val) VALUES ('a', 1)")?;
    assert_code(&rejected, "25006", "INSERT in READ ONLY transaction");
    assert_eq!(status(&rejected), Some(b'E'));
    assert_eq!(status(&client.simple("ROLLBACK")?), Some(b'I'));

    let begin = client.simple("BEGIN READ WRITE ISOLATION LEVEL REPEATABLE READ")?;
    assert_ok(&begin, "BEGIN READ WRITE ISOLATION LEVEL REPEATABLE READ");
    assert_eq!(
        value(&client.simple("SHOW transaction_isolation")?).as_deref(),
        Some("repeatable read")
    );
    let accepted = client.simple("INSERT INTO modes (id, val) VALUES ('a', 1)")?;
    assert_ok(&accepted, "INSERT in READ WRITE transaction");
    assert_eq!(status(&client.simple("COMMIT")?), Some(b'I'));

    let set = client.simple(
        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY",
    )?;
    assert_ok(&set, "SET SESSION CHARACTERISTICS AS TRANSACTION");
    assert_eq!(
        value(&client.simple("SHOW default_transaction_isolation")?).as_deref(),
        Some("read committed")
    );
    assert_eq!(status(&client.simple("BEGIN")?), Some(b'T'));
    assert_eq!(
        value(&client.simple("SHOW transaction_isolation")?).as_deref(),
        Some("read committed")
    );
    assert_code(
        &client.simple("UPDATE modes SET val = 2 WHERE id = 'a'")?,
        "25006",
        "UPDATE in session-default READ ONLY transaction",
    );
    assert_eq!(status(&client.simple("ROLLBACK")?), Some(b'I'));

    // Extended Query must enforce the same access mode.
    assert_eq!(status(&client.extended("BEGIN READ ONLY")?), Some(b'T'));
    assert_code(
        &client.extended("INSERT INTO modes (id, val) VALUES ('b', 2)")?,
        "25006",
        "extended READ ONLY",
    );
    assert_eq!(status(&client.simple("ROLLBACK")?), Some(b'I'));
    Ok(())
}

#[test]
fn concurrent_transfers_conserve_total_balance() -> BoxResult<()> {
    const ACCOUNTS: usize = 8;
    const THREADS: usize = 8;
    const TRANSFERS: usize = 20;

    let fixture = Fixture::new()?;
    let mut schema = String::from("CREATE TABLE accounts (id STRING, bal INT)");
    let messages = {
        let mut client = Client::connect(fixture.address)?;
        client.simple(&schema)?;
        schema.clear();
        for id in 0..ACCOUNTS {
            schema.push_str(&format!(
                "INSERT INTO accounts (id, bal) VALUES ('{id}', 100); "
            ));
        }
        client.simple(&schema)?
    };
    assert_ok(&messages, "account seed");

    let mut handles = Vec::new();
    for worker in 0..THREADS {
        let address = fixture.address;
        handles.push(thread::spawn(move || -> ThreadResult<usize> {
            let mut client = Client::connect(address)?;
            let mut retries = 0_usize;
            for step in 0..TRANSFERS {
                let from = (worker + step) % ACCOUNTS;
                let to = (from + 1) % ACCOUNTS;
                loop {
                    client.simple("BEGIN")?;
                    let read_from =
                        client.simple(&format!("SELECT bal FROM accounts WHERE id = '{from}'"))?;
                    let read_to =
                        client.simple(&format!("SELECT bal FROM accounts WHERE id = '{to}'"))?;
                    let from_balance = value(&read_from)
                        .and_then(|text| text.parse::<i64>().ok())
                        .ok_or("missing source balance")?;
                    let to_balance = value(&read_to)
                        .and_then(|text| text.parse::<i64>().ok())
                        .ok_or("missing target balance")?;
                    if from_balance < 1 {
                        return Err("negative balance".into());
                    }
                    client.simple(&format!(
                        "UPDATE accounts SET bal = {} WHERE id = '{from}'",
                        from_balance - 1
                    ))?;
                    client.simple(&format!(
                        "UPDATE accounts SET bal = {} WHERE id = '{to}'",
                        to_balance + 1
                    ))?;
                    let commit = client.simple("COMMIT")?;
                    if sqlstate(&commit).as_deref() == Some("40001") {
                        retries += 1;
                        client.simple("ROLLBACK")?;
                        if retries > 2000 {
                            return Err("too many serialization retries".into());
                        }
                        thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    assert_ok(&commit, "transfer COMMIT");
                    break;
                }
            }
            Ok(retries)
        }));
    }
    let mut retries = 0;
    for handle in handles {
        retries += handle.join().map_err(|_| "transfer thread panicked")??;
    }

    let mut client = Client::connect(fixture.address)?;
    let rows = data_rows(&client.simple("SELECT bal FROM accounts")?);
    assert_eq!(rows.len(), ACCOUNTS);
    let total: i64 = rows
        .iter()
        .map(|row| row[0].parse::<i64>().unwrap_or(i64::MIN))
        .sum();
    assert_eq!(
        total,
        ACCOUNTS as i64 * 100,
        "total balance must be conserved"
    );
    assert!(rows
        .iter()
        .all(|row| row[0].parse::<i64>().unwrap_or(-1) >= 0));
    println!("transfer stress: {retries} serialization retries, total balance {total}");
    Ok(())
}

fn command_tags(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.tag == b'C')
        .map(|message| {
            let end = message
                .body
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(message.body.len());
            String::from_utf8_lossy(&message.body[..end]).into_owned()
        })
        .collect()
}

#[test]
fn failed_statement_aborts_block_until_commit_or_rollback() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE aborted (id STRING, val INT)")?;
    fixture.setup("INSERT INTO aborted (id, val) VALUES ('a', 1)")?;
    let mut client = Client::connect(fixture.address)?;

    // COMMIT of an aborted block rolls back every earlier write.
    assert_ok(&client.simple("BEGIN")?, "BEGIN");
    assert_ok(
        &client.simple("UPDATE aborted SET val = 2 WHERE id = 'a'")?,
        "first UPDATE",
    );
    let failed = client.simple("SELECT * FROM no_such_table")?;
    assert!(sqlstate(&failed).is_some(), "statement must fail");
    assert_eq!(status(&failed), Some(b'E'));
    for (sql, context) in [
        (
            "UPDATE aborted SET val = 3 WHERE id = 'a'",
            "UPDATE after error",
        ),
        ("SELECT val FROM aborted", "SELECT after error"),
        (
            "INSERT INTO aborted (id, val) VALUES ('b', 9)",
            "INSERT after error",
        ),
        ("COPY aborted (id, val) FROM STDIN", "COPY after error"),
    ] {
        let reply = client.simple(sql)?;
        assert_code(&reply, "25P02", context);
        assert_eq!(status(&reply), Some(b'E'), "{context}");
    }
    let reply = client.extended("UPDATE aborted SET val = 4 WHERE id = 'a'")?;
    assert_code(&reply, "25P02", "extended UPDATE after error");
    let commit = client.simple("COMMIT")?;
    assert_ok(&commit, "COMMIT of aborted block");
    assert_eq!(command_tags(&commit), vec!["ROLLBACK".to_owned()]);
    assert_eq!(status(&commit), Some(b'I'));
    assert_eq!(
        data_rows(&client.simple("SELECT id, val FROM aborted ORDER BY id")?),
        vec![vec!["a".to_owned(), "1".to_owned()]],
        "no statement of the aborted block may persist"
    );

    // ROLLBACK also ends the aborted block and the session recovers.
    assert_ok(&client.simple("BEGIN")?, "second BEGIN");
    let failed = client.simple("SELECT * FROM no_such_table")?;
    assert!(sqlstate(&failed).is_some());
    assert_code(
        &client.simple("UPDATE aborted SET val = 5 WHERE id = 'a'")?,
        "25P02",
        "UPDATE in second aborted block",
    );
    let rollback = client.simple("ROLLBACK")?;
    assert_ok(&rollback, "ROLLBACK");
    assert_eq!(status(&rollback), Some(b'I'));
    assert_ok(
        &client.simple("UPDATE aborted SET val = 6 WHERE id = 'a'")?,
        "autocommit UPDATE after ROLLBACK",
    );
    assert_eq!(
        value(&client.simple("SELECT val FROM aborted WHERE id = 'a'")?).as_deref(),
        Some("6")
    );
    Ok(())
}

#[test]
fn rollback_to_savepoint_recovers_failed_block_and_undoes_writes() -> BoxResult<()> {
    let fixture = Fixture::new()?;
    fixture.setup("CREATE TABLE saved (id STRING, val INT)")?;
    fixture.setup("INSERT INTO saved (id, val) VALUES ('keep', 1)")?;
    let mut client = Client::connect(fixture.address)?;

    assert_ok(&client.simple("BEGIN")?, "BEGIN");
    assert_ok(
        &client.simple("INSERT INTO saved (id, val) VALUES ('before', 2)")?,
        "insert before savepoint",
    );
    assert_ok(&client.simple("SAVEPOINT sp_1")?, "SAVEPOINT");
    assert_ok(
        &client.simple("INSERT INTO saved (id, val) VALUES ('after', 3)")?,
        "insert after savepoint",
    );
    let failed = client.simple("SELECT * FROM no_such_table")?;
    assert!(sqlstate(&failed).is_some(), "statement must fail");
    assert_eq!(status(&failed), Some(b'E'));
    assert_code(
        &client.simple("INSERT INTO saved (id, val) VALUES ('blocked', 4)")?,
        "25P02",
        "INSERT while aborted",
    );

    let recovered = client.simple("ROLLBACK TO SAVEPOINT sp_1")?;
    assert_ok(&recovered, "ROLLBACK TO SAVEPOINT");
    assert_eq!(status(&recovered), Some(b'T'));
    assert_eq!(
        data_rows(&client.simple("SELECT id FROM saved ORDER BY id")?),
        vec![vec!["before".to_owned()], vec!["keep".to_owned()]],
        "ROLLBACK TO must undo writes after the savepoint and keep earlier writes"
    );
    assert_ok(
        &client.simple("INSERT INTO saved (id, val) VALUES ('resumed', 5)")?,
        "INSERT after ROLLBACK TO SAVEPOINT",
    );
    assert_ok(&client.simple("COMMIT")?, "COMMIT");
    assert_eq!(
        data_rows(&client.simple("SELECT id FROM saved ORDER BY id")?),
        vec![
            vec!["before".to_owned()],
            vec!["keep".to_owned()],
            vec!["resumed".to_owned()]
        ]
    );
    Ok(())
}
