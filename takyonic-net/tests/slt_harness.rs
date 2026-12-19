//! Pure-`std` `sqllogictest` (`.slt`) compatibility harness.
//!
//! Parses the `.slt` corpus in `tests/slt/` and replays it against a live
//! Takyonic PostgreSQL v3 server, in both Simple Query and Extended Query
//! modes. No third-party driver, test framework, or regex crate is used.

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use takyonic_net::pgwire::{PgConfig, PgServer};
use takyonic_net::Takyonic;

/// Per-read/write socket timeout for the SLT client and `PgServer`.
///
/// Debug-mode Windows CI runs the four corpus tests concurrently. File 09
/// issues large multi-row INSERTs plus window/`TIME_BUCKET` queries, and a
/// 15-second timeout sat too close to that load. Sixty seconds still fails a
/// hung statement instead of waiting out the job timeout, and it does not
/// skip any corpus file.
const SLT_SOCKET_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug)]
enum Mode {
    Simple,
    Extended,
}

impl Mode {
    const fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Extended => "extended",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum SortMode {
    Nosort,
    Rowsort,
    Valuesort,
}

#[derive(Debug)]
enum Kind {
    StatementOk,
    StatementError,
    Query {
        types: String,
        sort: SortMode,
        expected: Vec<Vec<String>>,
    },
}

#[derive(Debug)]
struct Record {
    line: usize,
    sql: String,
    kind: Kind,
}

/// Minimal PostgreSQL v3 client used by the harness.
struct Client {
    stream: TcpStream,
}

#[derive(Debug)]
struct Message {
    tag: u8,
    body: Vec<u8>,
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
    fn connect(address: SocketAddr) -> Result<Self, Box<dyn Error>> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(SLT_SOCKET_TIMEOUT))?;
        stream.set_write_timeout(Some(SLT_SOCKET_TIMEOUT))?;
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
        if ready.last().map_or(true, |message| message.tag != b'Z') {
            return Err("startup did not finish with ReadyForQuery".into());
        }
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
        let length = i32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        if !(4..=16 * 1024 * 1024).contains(&length) {
            return Err(format!("invalid backend message length {length}").into());
        }
        let mut body = vec![0_u8; length as usize - 4];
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

    fn simple(&mut self, sql: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        self.send(b'Q', &cstring(sql))?;
        self.until(b'Z')
    }

    /// Parse -> Bind -> Describe(Portal) -> Execute -> Sync with zero
    /// parameters. This exercises the full Extended Query path.
    fn extended(&mut self, sql: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut parse = cstring("");
        parse.extend_from_slice(&cstring(sql));
        parse.extend_from_slice(&0_i16.to_be_bytes());
        self.send(b'P', &parse)?;

        let mut bind = cstring("");
        bind.extend_from_slice(&cstring(""));
        bind.extend_from_slice(&0_i16.to_be_bytes()); // parameter formats
        bind.extend_from_slice(&0_i16.to_be_bytes()); // parameter count
        bind.extend_from_slice(&0_i16.to_be_bytes()); // result formats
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

fn is_condition(directive: &str) -> Option<bool> {
    let mut parts = directive.splitn(2, char::is_whitespace);
    let kind = parts.next()?;
    let values = parts.next()?.trim();
    let holds = |token: &str| matches!(token, "postgresql" | "pg" | "takyonic");
    match kind {
        "skipif" => Some(!values.split(',').any(|token| holds(token.trim()))),
        "onlyif" => Some(values.split(',').all(|token| holds(token.trim()))),
        _ => None,
    }
}

fn parse_rows(lines: &[&str]) -> Vec<Vec<String>> {
    lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.split("   ").map(str::to_owned).collect())
        .collect()
}

fn parse_slt(text: &str) -> Vec<Record> {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut out = Vec::new();
    let mut index = 0;
    let mut enabled = true;
    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        if let Some(applies) = is_condition(trimmed) {
            enabled = applies;
            index += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("statement ") {
            let words: Vec<&str> = rest.split_whitespace().collect();
            let kind = match words.first().copied() {
                Some("ok") => Kind::StatementOk,
                Some("error") => Kind::StatementError,
                _ => {
                    index += 1;
                    continue;
                }
            };
            index += 1;
            let mut sql = Vec::new();
            while index < lines.len() && !lines[index].trim().is_empty() {
                sql.push(lines[index]);
                index += 1;
            }
            if enabled {
                out.push(Record {
                    line: index,
                    sql: sql.join("\n"),
                    kind,
                });
            }
            enabled = true;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("query ") {
            let words: Vec<&str> = rest.split_whitespace().collect();
            let types = words.first().copied().unwrap_or("").to_owned();
            let sort = match words.get(1).copied() {
                Some("rowsort") => SortMode::Rowsort,
                Some("valuesort") => SortMode::Valuesort,
                _ => SortMode::Nosort,
            };
            let start_line = index + 1;
            index += 1;
            let mut sql = Vec::new();
            while index < lines.len() && lines[index].trim() != "----" {
                sql.push(lines[index]);
                index += 1;
            }
            if index < lines.len() {
                index += 1; // consume ----
            }
            let mut expected_lines = Vec::new();
            while index < lines.len() && !lines[index].trim().is_empty() {
                expected_lines.push(lines[index]);
                index += 1;
            }
            if enabled {
                out.push(Record {
                    line: start_line,
                    sql: sql.join("\n"),
                    kind: Kind::Query {
                        types,
                        sort,
                        expected: parse_rows(&expected_lines),
                    },
                });
            }
            enabled = true;
            continue;
        }
        index += 1;
    }
    out
}

fn data_row(body: &[u8]) -> Vec<String> {
    if body.len() < 2 {
        return Vec::new();
    }
    let count = i16::from_be_bytes([body[0], body[1]]);
    let mut position = 2;
    let mut values = Vec::new();
    for _ in 0..count.max(0) {
        if position + 4 > body.len() {
            break;
        }
        let length = i32::from_be_bytes([
            body[position],
            body[position + 1],
            body[position + 2],
            body[position + 3],
        ]);
        position += 4;
        if length < 0 {
            values.push("NULL".to_owned());
        } else {
            let end = position.saturating_add(length as usize).min(body.len());
            values.push(String::from_utf8_lossy(&body[position..end]).into_owned());
            position = end;
        }
    }
    values
}

fn normalize(mut rows: Vec<Vec<String>>, sort: SortMode) -> Vec<Vec<String>> {
    match sort {
        SortMode::Nosort => rows,
        SortMode::Rowsort => {
            rows.sort();
            rows
        }
        SortMode::Valuesort => {
            let mut values: Vec<String> = rows.into_iter().flatten().collect();
            values.sort();
            vec![values]
        }
    }
}

fn has_error(messages: &[Message]) -> bool {
    messages.iter().any(|message| message.tag == b'E')
}

fn status_byte(messages: &[Message]) -> Option<u8> {
    messages
        .iter()
        .rev()
        .find(|message| message.tag == b'Z')
        .and_then(|message| message.body.first().copied())
}

fn diff(path: &Path, record: &Record, expected: &[Vec<String>], actual: &[Vec<String>]) -> String {
    format!(
        "{}\nline {}: {}\nSQL: {}\nexpected types: {:?}\nexpected: {:?}\nactual:   {:?}",
        path.display(),
        record.line,
        match record.kind {
            Kind::Query { .. } => "query",
            _ => "statement",
        },
        record.sql,
        match &record.kind {
            Kind::Query { types, .. } => types.as_str(),
            _ => "",
        },
        expected,
        actual
    )
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("takyonic-slt-{}-{id}-{tag}", std::process::id()));
    if path.exists() {
        fs::remove_dir_all(&path)?;
    }
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn run_file(name: &str, mode: Mode, vectorized: bool) -> Result<(), Box<dyn Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/slt")
        .join(name);
    let text = fs::read_to_string(&path)?;
    let records = parse_slt(&text);
    let tag = format!("{}-{}", mode.name(), if vectorized { "vec" } else { "row" });
    let dir = temp_dir(&tag)?;
    let db = Takyonic::open(&dir)?.with_vectorization(vectorized);
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".to_owned(),
            timeout: SLT_SOCKET_TIMEOUT,
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;
    let mut executed = 0_usize;
    for record in &records {
        let messages = match mode {
            Mode::Simple => client.simple(&record.sql),
            Mode::Extended => client.extended(&record.sql),
        }
        .map_err(|error| {
            format!(
                "{}\nline {}: socket or protocol failure\nSQL: {}\n{error}",
                path.display(),
                record.line,
                record.sql
            )
        })?;
        match &record.kind {
            Kind::StatementOk => {
                if has_error(&messages) {
                    return Err(format!(
                        "{}\nline {}: expected statement ok, got error\nSQL: {}\nresponse: {:?}",
                        path.display(),
                        record.line,
                        record.sql,
                        messages
                            .iter()
                            .filter(|message| message.tag == b'E')
                            .map(|message| String::from_utf8_lossy(&message.body).into_owned())
                            .collect::<Vec<_>>()
                    )
                    .into());
                }
            }
            Kind::StatementError => {
                if !has_error(&messages) {
                    return Err(format!(
                        "{}\nline {}: expected statement error, statement succeeded\nSQL: {}",
                        path.display(),
                        record.line,
                        record.sql
                    )
                    .into());
                }
            }
            Kind::Query { sort, .. } => {
                if has_error(&messages) {
                    return Err(format!(
                        "{}\nline {}: query failed\nSQL: {}\nresponse: {:?}",
                        path.display(),
                        record.line,
                        record.sql,
                        messages
                    )
                    .into());
                }
                let actual: Vec<Vec<String>> = messages
                    .iter()
                    .filter(|message| message.tag == b'D')
                    .map(|message| data_row(&message.body))
                    .collect();
                let Kind::Query { expected, .. } = &record.kind else {
                    unreachable!()
                };
                let expected = normalize(expected.clone(), *sort);
                let actual = normalize(actual, *sort);
                if expected != actual {
                    return Err(diff(&path, record, &expected, &actual).into());
                }
            }
        }
        executed += 1;
    }
    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    println!(
        "{} / {} / {}: {executed} assertions passed",
        mode.name(),
        if vectorized { "vectorized" } else { "row-vm" },
        name
    );
    Ok(())
}

const FILES: &[&str] = &[
    "01_types_and_arithmetic.slt",
    "02_predicates_and_logic.slt",
    "03_joins_aggregates_windows.slt",
    "04_transactions_and_dml.slt",
    "05_subqueries_distinct_sets.slt",
    "06_alter_and_ordering.slt",
    "07_random_expressions_and_boundaries.slt",
    "08_multi_joins_ctes_and_catalogs.slt",
    "09_windows_timebucket_and_parity.slt",
    "10_subqueries_sets_and_dml_stress.slt",
];

/// Analytical file replayed against both executors; the shared expected rows
/// are the parity assertion.
const PARITY_FILES: &[&str] = &["09_windows_timebucket_and_parity.slt"];

#[test]
fn slt_suite_simple_query() -> Result<(), Box<dyn Error>> {
    for name in FILES {
        run_file(name, Mode::Simple, true)?;
    }
    Ok(())
}

#[test]
fn slt_suite_extended_query() -> Result<(), Box<dyn Error>> {
    for name in FILES {
        run_file(name, Mode::Extended, true)?;
    }
    Ok(())
}

#[test]
fn slt_suite_simple_query_row_vm() -> Result<(), Box<dyn Error>> {
    for name in PARITY_FILES {
        run_file(name, Mode::Simple, false)?;
    }
    Ok(())
}

#[test]
fn slt_suite_extended_query_row_vm() -> Result<(), Box<dyn Error>> {
    for name in PARITY_FILES {
        run_file(name, Mode::Extended, false)?;
    }
    Ok(())
}

#[test]
fn slt_parse_handles_comments_conditions_and_sorts() {
    let source = "# comment\n\
        skipif sqlite\n\
        statement ok\n\
        SELECT 1\n\
        \n\
        onlyif postgresql\n\
        query I rowsort\n\
        SELECT 2\n\
        ----\n\
        2\n\
        \n\
        skipif postgresql\n\
        statement ok\n\
        SELECT 3\n";
    let records = parse_slt(source);
    assert_eq!(records.len(), 2);
    assert!(matches!(records[0].kind, Kind::StatementOk));
    assert!(matches!(
        records[1].kind,
        Kind::Query {
            sort: SortMode::Rowsort,
            ..
        }
    ));
}

#[test]
fn transaction_status_and_disconnect_rollback() -> Result<(), Box<dyn Error>> {
    let dir = temp_dir("status")?;
    let db = Takyonic::open(&dir)?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".to_owned(),
            timeout: SLT_SOCKET_TIMEOUT,
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;
    let mut client = Client::connect(address)?;
    assert_eq!(status_byte(&client.simple("BEGIN")?), Some(b'T'));
    assert_eq!(status_byte(&client.simple("SELECT 1")?), Some(b'T'));
    assert_eq!(status_byte(&client.simple("COMMIT")?), Some(b'I'));
    assert_eq!(status_byte(&client.simple("BEGIN")?), Some(b'T'));
    assert_eq!(status_byte(&client.simple("SELECT 1 / 0")?), Some(b'E'));
    assert_eq!(status_byte(&client.simple("ROLLBACK")?), Some(b'I'));

    client.simple("CREATE TABLE tx (id STRING, n INT)")?;
    client.simple("INSERT INTO tx (id, n) VALUES ('a', 1)")?;
    client.simple("BEGIN")?;
    client.simple("UPDATE tx SET n = 42 WHERE id = 'a'")?;
    drop(client); // disconnect mid-transaction: the update must be discarded

    let mut client = Client::connect(address)?;
    let rows = client
        .simple("SELECT n FROM tx WHERE id = 'a'")?
        .into_iter()
        .filter(|message| message.tag == b'D')
        .map(|message| data_row(&message.body))
        .collect::<Vec<_>>();
    assert_eq!(rows, vec![vec!["1".to_owned()]]);
    drop(client);
    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}
