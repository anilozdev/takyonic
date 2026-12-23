//! v1.1 production wire protocols: pure-std SCRAM-SHA-256 authentication and
//! PostgreSQL `COPY FROM STDIN` / `COPY TO STDOUT` streaming over real TCP.

use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use takyonic_net::auth::{
    base64_decode, base64_encode, hmac_sha256, pbkdf2_sha256, sha256, ScramVerifier,
};
use takyonic_net::{AuthConfig, PgConfig, PgServer, Takyonic};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp(label: &str) -> Result<PathBuf, Box<dyn Error>> {
    let path = std::env::temp_dir().join(format!(
        "takyonic-v11-{label}-{}-{}",
        std::process::id(),
        DIR_COUNTER.fetch_add(1, Ordering::Relaxed)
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

    fn sqlstate(&self) -> Option<String> {
        for field in self.body.split(|byte| *byte == 0) {
            if field.is_empty() {
                break;
            }
            if field.starts_with(b"C") && field.len() > 1 {
                return Some(String::from_utf8_lossy(&field[1..]).into_owned());
            }
        }
        None
    }
}

struct Client {
    stream: TcpStream,
}

impl Client {
    fn connect(
        address: SocketAddr,
        user: &str,
        password: Option<&str>,
    ) -> Result<(Self, Vec<Message>), Box<dyn Error>> {
        Self::connect_with_startup(address, user, password, None)
    }

    fn connect_with_startup(
        address: SocketAddr,
        user: &str,
        password: Option<&str>,
        database: Option<&str>,
    ) -> Result<(Self, Vec<Message>), Box<dyn Error>> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut startup = Vec::new();
        startup.extend_from_slice(&196_608_i32.to_be_bytes());
        startup.extend_from_slice(b"user\0");
        startup.extend_from_slice(user.as_bytes());
        startup.push(0);
        if let Some(database) = database {
            startup.extend_from_slice(b"database\0");
            startup.extend_from_slice(database.as_bytes());
            startup.push(0);
        }
        startup.push(0);
        let mut packet = Vec::new();
        packet.extend_from_slice(&((startup.len() + 4) as i32).to_be_bytes());
        packet.extend_from_slice(&startup);
        stream.write_all(&packet)?;
        stream.flush()?;

        let mut client = Self { stream };
        let mut messages = Vec::new();
        if let Some(password) = password {
            messages.extend(client.scram(user, password)?);
        } else {
            messages.extend(client.until(b'Z')?);
        }
        Ok((client, messages))
    }

    fn scram(&mut self, user: &str, password: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        let mut seen = Vec::new();
        let first = self.recv()?;
        seen.push(first.clone());
        if first.tag != b'R' || auth_code(&first)? != 10 {
            return Err(format!("expected AuthenticationSASL, got {first:?}").into());
        }
        let nonce = {
            let material = format!(
                "{}{:?}{}",
                user,
                std::thread::current().id(),
                password.len()
            );
            let digest = sha256(material.as_bytes());
            base64_encode(&digest[..18])
        };
        let bare = format!("n={user},r={nonce}");
        let initial = format!("n,,{bare}");
        let mut response = cstr("SCRAM-SHA-256");
        response.extend_from_slice(&(initial.len() as i32).to_be_bytes());
        response.extend_from_slice(initial.as_bytes());
        self.send(b'p', &response)?;

        let challenge = self.recv()?;
        seen.push(challenge.clone());
        if challenge.tag == b'E' {
            return Ok(seen);
        }
        if challenge.tag != b'R' || auth_code(&challenge)? != 11 {
            return Err(format!("expected AuthenticationSASLContinue, got {challenge:?}").into());
        }
        let server_first = String::from_utf8_lossy(&challenge.body[4..]).into_owned();
        let attributes = parse_attrs(&server_first);
        let combined_nonce = attributes
            .get("r")
            .ok_or("server-first message missing nonce")?
            .clone();
        if !combined_nonce.starts_with(&nonce) {
            return Err("server did not extend the client nonce".into());
        }
        let salt = base64_decode(attributes.get("s").ok_or("missing salt")?.as_bytes())?;
        let iterations = attributes
            .get("i")
            .ok_or("missing iteration count")?
            .parse::<u32>()?;
        let final_without_proof = format!("c=biws,r={combined_nonce}");
        let mut auth_message = bare.clone();
        auth_message.push(',');
        auth_message.push_str(&server_first);
        auth_message.push(',');
        auth_message.push_str(&final_without_proof);
        let salted = pbkdf2_sha256(password.as_bytes(), &salt, iterations)?;
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256(&client_key);
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut proof = [0_u8; 32];
        for (slot, (left, right)) in proof
            .iter_mut()
            .zip(client_key.iter().zip(client_signature.iter()))
        {
            *slot = left ^ right;
        }
        self.send(
            b'p',
            format!("{final_without_proof},p={}", base64_encode(&proof)).as_bytes(),
        )?;

        let rejected = loop {
            let message = self.recv()?;
            let is_final = message.tag == b'R' && auth_code(&message)? == 12;
            let rejected = message.tag == b'E';
            seen.push(message);
            if is_final || rejected {
                break rejected;
            }
        };
        if !rejected {
            seen.extend(self.until(b'Z')?);
        }
        Ok(seen)
    }

    fn send(&mut self, tag: u8, body: &[u8]) -> Result<(), Box<dyn Error>> {
        self.stream.write_all(&frame(tag, body))?;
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
        let mut messages = Vec::new();
        loop {
            let message = self.recv()?;
            let done = message.tag == tag;
            messages.push(message);
            if done {
                return Ok(messages);
            }
        }
    }

    fn simple(&mut self, sql: &str) -> Result<Vec<Message>, Box<dyn Error>> {
        self.send(b'Q', &cstr(sql))?;
        self.until(b'Z')
    }

    fn data_row_texts(messages: &[Message]) -> Vec<Vec<String>> {
        messages
            .iter()
            .filter(|message| message.tag == b'D')
            .map(|message| {
                let count = i16::from_be_bytes([message.body[0], message.body[1]]) as usize;
                let mut values = Vec::with_capacity(count);
                let mut position = 2;
                for _ in 0..count {
                    let len = i32::from_be_bytes([
                        message.body[position],
                        message.body[position + 1],
                        message.body[position + 2],
                        message.body[position + 3],
                    ]);
                    position += 4;
                    if len < 0 {
                        values.push("NULL".to_owned());
                    } else {
                        let len = len as usize;
                        values.push(
                            String::from_utf8_lossy(&message.body[position..position + len])
                                .into_owned(),
                        );
                        position += len;
                    }
                }
                values
            })
            .collect()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.write_all(&frame(b'X', &[]));
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn auth_code(message: &Message) -> Result<i32, Box<dyn Error>> {
    if message.body.len() < 4 {
        return Err("short Authentication message".into());
    }
    Ok(i32::from_be_bytes([
        message.body[0],
        message.body[1],
        message.body[2],
        message.body[3],
    ]))
}

fn parse_attrs(text: &str) -> std::collections::HashMap<String, String> {
    text.split(',')
        .filter_map(|field| field.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn server(
    config: PgConfig,
    db: Takyonic,
    auth: Option<AuthConfig>,
) -> Result<PgServer, Box<dyn Error>> {
    let mut server = PgServer::bind(config, db)?;
    if let Some(auth) = auth {
        server = server.with_auth(auth);
    }
    server.start()?;
    Ok(server)
}

fn copy_data_chunks(client: &mut Client, chunks: &[&[u8]]) -> Result<(), Box<dyn Error>> {
    for chunk in chunks {
        client.send(b'd', chunk)?;
    }
    client.send(b'c', &[])?;
    Ok(())
}

#[test]
fn scram_successful_login_and_user_management() -> Result<(), Box<dyn Error>> {
    let dir = temp("scram-ok")?;
    let db = Takyonic::open(&dir)?;
    let created = db.execute("CREATE USER alice WITH PASSWORD 'pencil'")?;
    assert!(format!("{created:?}").contains("CREATE USER alice"));
    let altered = db.execute("ALTER ROLE alice WITH PASSWORD 'updated'")?;
    assert!(format!("{altered:?}").contains("ALTER USER alice"));
    let mut svr = server(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(10),
        },
        db,
        Some(AuthConfig::scram(None)),
    )?;
    let address = svr.address()?;

    let (mut client, handshake) = Client::connect(address, "alice", Some("updated"))?;
    assert!(handshake.iter().any(|m| m.tag == b'Z'), "{handshake:?}");
    assert!(handshake
        .iter()
        .any(|m| m.tag == b'R' && auth_code(m).unwrap_or(-1) == 10));
    assert!(handshake
        .iter()
        .any(|m| m.tag == b'R' && auth_code(m).unwrap_or(-1) == 11));
    assert!(handshake
        .iter()
        .any(|m| m.tag == b'R' && auth_code(m).unwrap_or(-1) == 12));
    let rows = Client::data_row_texts(&client.simple("SELECT current_user")?);
    assert_eq!(rows.len(), 1, "current_user query should return one row");

    // Client-side SCRAM maths must work against the server's verifier.
    let digest = sha256(b"updated");
    assert_eq!(digest.len(), 32);
    let _ = ScramVerifier::new(b"updated", [7_u8; 16], 4096)?;

    drop(client);
    svr.shutdown();
    svr.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn scram_rejects_wrong_password_and_unknown_user() -> Result<(), Box<dyn Error>> {
    let dir = temp("scram-bad")?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE USER bob WITH PASSWORD 'correct'")?;
    let mut svr = server(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(10),
        },
        db,
        Some(AuthConfig::scram(None)),
    )?;
    let address = svr.address()?;

    let (mut wrong, messages) = Client::connect(address, "bob", Some("incorrect"))?;
    let error = messages
        .iter()
        .find(|m| m.tag == b'E')
        .ok_or("no ErrorResponse")?;
    assert_eq!(error.sqlstate().as_deref(), Some("28P01"), "{messages:?}");
    // The connection is closed after the failure; a query must not succeed.
    assert!(wrong.simple("SELECT 1").is_err());
    drop(wrong);

    let (unknown, messages) = Client::connect_with_startup(address, "nobody", Some("x"), None)?;
    let error = messages
        .iter()
        .find(|m| m.tag == b'E')
        .ok_or("no ErrorResponse")?;
    assert_eq!(error.sqlstate().as_deref(), Some("28P01"));
    drop(unknown);

    svr.shutdown();
    svr.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

fn copy_setup(label: &str) -> Result<(PathBuf, PgServer), Box<dyn Error>> {
    let dir = temp(label)?;
    let db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE items FLEXIBLE (id STRING, name STRING, qty INT, note STRING)")?;
    let svr = server(
        PgConfig {
            address: "127.0.0.1:0".into(),
            timeout: Duration::from_secs(10),
        },
        db,
        None,
    )?;
    Ok((dir, svr))
}

#[test]
fn copy_from_stdin_csv_with_header_delimiter_null_and_quotes() -> Result<(), Box<dyn Error>> {
    let (dir, mut svr) = copy_setup("copy-csv")?;
    let address = svr.address()?;
    let (mut client, _) = Client::connect(address, "postgres", None)?;

    client.send(
        b'Q',
        &cstr(
            "COPY items (id, name, qty, note) FROM STDIN WITH \
             (FORMAT csv, HEADER true, DELIMITER ',', NULL 'NA')",
        ),
    )?;
    let messages = client.until(b'G')?;
    assert!(messages.iter().any(|m| m.tag == b'G'), "{messages:?}");
    // Deliberately split the payload inside a quoted field and between rows.
    let first = b"id,name,qty,note\ni1,\"a,b\",3,plain\n";
    let second = b"i2,\"line1\nline2\",7,NA\n";
    copy_data_chunks(
        &mut client,
        &[&first[..7], &first[7..25], &first[25..], second],
    )?;
    let done = client.until(b'Z')?;
    assert!(
        done.iter()
            .any(|m| m.tag == b'C' && m.text().contains("COPY 2")),
        "{done:?}"
    );

    let rows = Client::data_row_texts(
        &client.simple("SELECT id, name, qty, note FROM items ORDER BY id")?,
    );
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0], ["i1", "a,b", "3", "plain"]);
    assert_eq!(rows[1], ["i2", "line1\nline2", "7", "NULL"]);

    drop(client);
    svr.shutdown();
    svr.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn copy_from_stdin_text_backslash_escapes_and_multiple_chunks() -> Result<(), Box<dyn Error>> {
    let (dir, mut svr) = copy_setup("copy-text")?;
    let address = svr.address()?;
    let (mut client, _) = Client::connect(address, "postgres", None)?;

    client.send(b'Q', &cstr("COPY items (id, name, qty, note) FROM STDIN"))?;
    let messages = client.until(b'G')?;
    assert!(messages.iter().any(|m| m.tag == b'G'), "{messages:?}");
    // TEXT default delimiter is a tab; \N is the NULL marker; \t/\n are escapes.
    let line = b"t1\tAlice\\tSmith\t42\t\\N\nt2\tBob\t7\tnote\\nline\n";
    copy_data_chunks(&mut client, &[&line[..3], &line[3..19], &line[19..]])?;
    let done = client.until(b'Z')?;
    assert!(
        done.iter()
            .any(|m| m.tag == b'C' && m.text().contains("COPY 2")),
        "{done:?}"
    );

    let rows = Client::data_row_texts(
        &client.simple("SELECT id, name, qty, note FROM items ORDER BY id")?,
    );
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0], ["t1", "Alice\tSmith", "42", "NULL"]);
    assert_eq!(rows[1], ["t2", "Bob", "7", "note\nline"]);

    drop(client);
    svr.shutdown();
    svr.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn copy_fail_and_malformed_rows_roll_back_atomically() -> Result<(), Box<dyn Error>> {
    let (dir, mut svr) = copy_setup("copy-rollback")?;
    let address = svr.address()?;
    let (mut client, _) = Client::connect(address, "postgres", None)?;

    // CopyFail: no row may be committed.
    client.send(
        b'Q',
        &cstr("COPY items (id, name, qty, note) FROM STDIN (FORMAT csv)"),
    )?;
    let _ = client.until(b'G')?;
    client.send(b'd', b"x1,aaa,1,note\n")?;
    client.send(b'f', &cstr("client aborted"))?;
    let failed = client.until(b'Z')?;
    assert!(failed.iter().any(|m| m.tag == b'E'), "{failed:?}");

    // Malformed row (bad integer): the whole COPY is rolled back.
    client.send(
        b'Q',
        &cstr("COPY items (id, name, qty, note) FROM STDIN (FORMAT csv)"),
    )?;
    let _ = client.until(b'G')?;
    copy_data_chunks(
        &mut client,
        &[b"x2,bbb,2,ok\n", b"x3,ccc,not-a-number,bad\n"],
    )?;
    let failed = client.until(b'Z')?;
    assert!(failed.iter().any(|m| m.tag == b'E'), "{failed:?}");

    let rows = Client::data_row_texts(&client.simple("SELECT id FROM items")?);
    assert!(
        rows.is_empty(),
        "no rows should survive a failed COPY: {rows:?}"
    );

    drop(client);
    svr.shutdown();
    svr.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn copy_to_stdout_csv_and_text() -> Result<(), Box<dyn Error>> {
    let (dir, mut svr) = copy_setup("copy-out")?;
    let address = svr.address()?;
    let (mut client, _) = Client::connect(address, "postgres", None)?;
    client.simple(
        "INSERT INTO items (id, name, qty, note) VALUES \
         ('o1', 'alpha', 1, 'a'), ('o2', 'beta,x', 2, NULL)",
    )?;

    let csv = client.simple(
        "COPY (SELECT id, name, qty FROM items ORDER BY id) TO STDOUT \
         WITH (FORMAT csv, HEADER true)",
    )?;
    assert!(csv.iter().any(|m| m.tag == b'H'), "{csv:?}");
    let csv_data: Vec<u8> = csv
        .iter()
        .filter(|m| m.tag == b'd')
        .flat_map(|m| m.body.iter().copied())
        .collect();
    let csv_text = String::from_utf8(csv_data)?;
    assert!(csv_text.starts_with("id,name,qty\n"), "{csv_text:?}");
    assert!(csv_text.contains("o2,\"beta,x\",2\n"), "{csv_text:?}");
    assert!(csv.iter().any(|m| m.tag == b'c'));
    assert!(csv
        .iter()
        .any(|m| m.tag == b'C' && m.text().contains("COPY 2")));

    let text = client.simple("COPY items (id, note) TO STDOUT (FORMAT text)")?;
    assert!(text.iter().any(|m| m.tag == b'H'));
    let text_data: Vec<u8> = text
        .iter()
        .filter(|m| m.tag == b'd')
        .flat_map(|m| m.body.iter().copied())
        .collect();
    let text_text = String::from_utf8(text_data)?;
    assert!(text_text.contains("o1\ta\n"), "{text_text:?}");
    assert!(text_text.contains("o2\t\\N\n"), "{text_text:?}");

    drop(client);
    svr.shutdown();
    svr.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn copy_to_stdout_sees_uncommitted_rows_in_the_session_transaction() -> Result<(), Box<dyn Error>> {
    let (dir, mut svr) = copy_setup("copy-out-tx")?;
    let address = svr.address()?;
    let (mut client, _) = Client::connect(address, "postgres", None)?;
    client
        .simple("INSERT INTO items (id, name, qty, note) VALUES ('seen', 'committed', 1, 'a')")?;

    client.simple("BEGIN")?;
    client.simple(
        "INSERT INTO items (id, name, qty, note) VALUES ('uncommitted', 'pending', 2, 'b')",
    )?;
    let copy = client.simple("COPY items (id, name) TO STDOUT (FORMAT text)")?;
    assert!(copy.iter().any(|m| m.tag == b'H'), "{copy:?}");
    let payload: Vec<u8> = copy
        .iter()
        .filter(|m| m.tag == b'd')
        .flat_map(|m| m.body.iter().copied())
        .collect();
    let text = String::from_utf8(payload)?;
    assert!(
        text.contains("seen\tcommitted\n"),
        "COPY TO missed the committed row: {text:?}"
    );
    assert!(
        text.contains("uncommitted\tpending\n"),
        "COPY TO must read the open session transaction: {text:?}"
    );
    assert!(
        copy.iter()
            .any(|m| m.tag == b'C' && m.text().contains("COPY 2")),
        "{copy:?}"
    );
    client.simple("ROLLBACK")?;

    let after = client.simple("COPY items (id) TO STDOUT (FORMAT text)")?;
    let after_text = String::from_utf8(
        after
            .iter()
            .filter(|m| m.tag == b'd')
            .flat_map(|m| m.body.iter().copied())
            .collect(),
    )?;
    assert!(after_text.contains("seen\n"), "{after_text:?}");
    assert!(
        !after_text.contains("uncommitted"),
        "rolled-back COPY source leaked: {after_text:?}"
    );

    drop(client);
    svr.shutdown();
    svr.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}
