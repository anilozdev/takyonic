//! Pure-`std` implementation of the PostgreSQL v3 simple and extended query
//! protocols. No third-party protocol crates are used.

use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use takyonic_query::{
    CopyDirection, CopyFormat, CopyOptions, CopySpec, Decimal, FieldType, QueryError, QueryResult,
    SessionCommand, Timestamp, Transaction, Value,
};

use crate::auth;
use crate::embedded::Takyonic;
use crate::error::{NetError, Result};

/// PostgreSQL protocol version 3.0.
pub const PG_VERSION_3: u32 = 196_608;
/// Frontend `SSLRequest` code. The v3 handshake requires a single `N` byte
/// when SSL is unavailable; libpq-based drivers abort on an ErrorResponse.
const PG_SSL_REQUEST: u32 = 80_877_103;
/// Frontend `GSSENCRequest` code, answered with a single `N` byte.
const PG_GSSENC_REQUEST: u32 = 80_877_104;
/// TEXT type OID used for simple-query projected columns.
pub const PG_TEXT_OID: i32 = 25;
/// Maximum accepted PostgreSQL frontend message body (16 MiB). Declared
/// lengths are checked against this *before* allocating the read buffer.
pub const MAX_PG_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

const OID_BOOL: i32 = 16;
const OID_BYTEA: i32 = 17;
const OID_INT2: i32 = 21;
const OID_INT4: i32 = 23;
const OID_INT8: i32 = 20;
const OID_FLOAT4: i32 = 700;
const OID_FLOAT8: i32 = 701;
const OID_TEXT: i32 = 25;
const OID_VARCHAR: i32 = 1043;
const OID_TIMESTAMP: i32 = 1114;
const OID_TIMESTAMPTZ: i32 = 1184;
const OID_NUMERIC: i32 = 1700;
const PG_EPOCH_NANOS: i64 = 946_684_800_000_000_000;

/// PostgreSQL wire server configuration.
#[derive(Clone, Debug)]
pub struct PgConfig {
    /// Bind address, e.g. `127.0.0.1:7081`.
    pub address: String,
    /// Socket timeout.
    pub timeout: Duration,
}

impl Default for PgConfig {
    fn default() -> Self {
        Self {
            address: "127.0.0.1:7081".to_owned(),
            timeout: Duration::from_secs(5),
        }
    }
}

/// PostgreSQL client authentication mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    /// No password exchange (the default, preserving existing workflows).
    Trust,
    /// RFC 5802 / RFC 7677 SCRAM-SHA-256 SASL exchange.
    ScramSha256,
}

/// Authentication settings for a [`PgServer`].
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// Selected authentication mode.
    pub mode: AuthMode,
    /// Optional bootstrap password for the `postgres` user.
    ///
    /// Used by the CLI when `--password` / `--password-env` is supplied so a
    /// SCRAM server can be started with a usable credential. The plaintext is
    /// derived into a verifier at `start()` and never persisted.
    pub password: Option<String>,
}

impl AuthConfig {
    /// Creates the default trust-mode configuration.
    #[must_use]
    pub fn trust() -> Self {
        Self {
            mode: AuthMode::Trust,
            password: None,
        }
    }

    /// Creates a SCRAM-SHA-256 configuration with an optional bootstrap password.
    #[must_use]
    pub fn scram(password: Option<String>) -> Self {
        Self {
            mode: AuthMode::ScramSha256,
            password,
        }
    }
}

/// PostgreSQL wire-protocol server.
pub struct PgServer {
    config: PgConfig,
    db: Takyonic,
    listener: TcpListener,
    shutdown: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    auth: AuthConfig,
}

impl PgServer {
    /// Binds a PostgreSQL wire listener.
    ///
    /// # Examples
    #[doc = concat!("\n```rust\n", include_str!("../examples/pgwire.rs"), "```\n")]
    pub fn bind(config: PgConfig, db: Takyonic) -> Result<Self> {
        let listener = TcpListener::bind(&config.address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            config,
            db,
            listener,
            shutdown: Arc::new(AtomicBool::new(false)),
            worker: None,
            auth: AuthConfig::trust(),
        })
    }

    /// Selects client authentication. Call before [`Self::start`].
    #[must_use]
    pub fn with_auth(mut self, auth: AuthConfig) -> Self {
        self.auth = auth;
        self
    }

    /// Bound address.
    pub fn address(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Spawns the accept loop.
    pub fn start(&mut self) -> Result<()> {
        if self.worker.is_some() {
            return Ok(());
        }
        if self.auth.mode == AuthMode::ScramSha256 {
            if let Some(password) = &self.auth.password {
                auth::store_password(&self.db, "postgres", password)?;
            }
        }
        let listener = self.listener.try_clone()?;
        let db = self.db.clone();
        let shutdown = Arc::clone(&self.shutdown);
        let timeout = self.config.timeout;
        let auth_config = self.auth.clone();
        self.worker = Some(
            thread::Builder::new()
                .name("takyonic-pg".into())
                .spawn(move || {
                    while !shutdown.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                // Extended Query writes several small replies
                                // before Sync. Nagle plus delayed ACK stalls
                                // each of those packets by ~40 ms on Linux and
                                // ~200 ms on Windows unless TCP_NODELAY is set.
                                let _ = stream.set_nodelay(true);
                                let db = db.clone();
                                let shutdown = Arc::clone(&shutdown);
                                let client_auth = auth_config.clone();
                                let _ = thread::Builder::new()
                                    .name("takyonic-pg-client".into())
                                    .spawn(move || {
                                        serve(stream, db, shutdown, timeout, client_auth)
                                    });
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            // Transient accept failures (aborted handshakes,
                            // exhausted buffers/handles) must not kill the
                            // accept loop while the listener stays bound, or
                            // every later client would hang in the backlog.
                            Err(_) => thread::sleep(Duration::from_millis(20)),
                        }
                    }
                })?,
        );
        Ok(())
    }

    /// Signals shutdown.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        if let Ok(address) = self.listener.local_addr() {
            let _ = TcpStream::connect(address);
        }
    }

    /// Joins the accept thread.
    pub fn join(&mut self) -> Result<()> {
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        Ok(())
    }
}

impl Drop for PgServer {
    fn drop(&mut self) {
        self.shutdown();
        self.join().ok();
    }
}

// ---------------------------------------------------------------------------
// Wire primitives
// ---------------------------------------------------------------------------

fn put_i16(out: &mut Vec<u8>, value: i16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_i32(out: &mut Vec<u8>, value: i32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn get_i32(bytes: &[u8]) -> Result<i32> {
    if bytes.len() != 4 {
        return Err(NetError::Pg {
            message: "invalid length prefix".into(),
        });
    }
    Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn cstring(value: &str) -> Vec<u8> {
    let mut out = value.as_bytes().to_vec();
    out.push(0);
    out
}

fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    put_i32(&mut out, (body.len() + 4) as i32);
    out.extend_from_slice(body);
    out
}

/// Cursor over a frontend message body.
struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn cstring(&mut self) -> Result<String> {
        let end = self.bytes[self.pos..]
            .iter()
            .position(|byte| *byte == 0)
            .map(|offset| self.pos + offset)
            .ok_or_else(|| NetError::Pg {
                message: "unterminated C-string".into(),
            })?;
        let text = String::from_utf8_lossy(&self.bytes[self.pos..end]).into_owned();
        self.pos = end + 1;
        Ok(text)
    }

    fn i16(&mut self) -> Result<i16> {
        let slice = self.take(2)?;
        Ok(i16::from_be_bytes([slice[0], slice[1]]))
    }

    fn i32(&mut self) -> Result<i32> {
        let slice = self.take(4)?;
        Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or_else(|| NetError::Pg {
            message: "message field overflow".into(),
        })?;
        let slice = self.bytes.get(self.pos..end).ok_or_else(|| NetError::Pg {
            message: "truncated frontend message".into(),
        })?;
        self.pos = end;
        Ok(slice)
    }

    fn length_prefixed(&mut self) -> Result<Option<&'a [u8]>> {
        let len = self.i32()?;
        if len == -1 {
            return Ok(None);
        }
        if len < 0 {
            return Err(NetError::Pg {
                message: "negative field length".into(),
            });
        }
        Ok(Some(self.take(len as usize)?))
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn finish(&self) -> Result<()> {
        if self.pos == self.bytes.len() {
            Ok(())
        } else {
            Err(NetError::Pg {
                message: "trailing bytes in frontend message".into(),
            })
        }
    }
}

fn read_exact(stream: &mut TcpStream, len: usize) -> Result<Vec<u8>> {
    if len > MAX_PG_MESSAGE_BYTES {
        return Err(NetError::Pg {
            message: "frontend message too long".into(),
        });
    }
    let mut out = vec![0_u8; len];
    stream.read_exact(&mut out)?;
    Ok(out)
}

/// Reads one framed frontend message (tag byte + i32 length + body).
fn read_frontend_message(stream: &mut TcpStream) -> Result<(u8, Vec<u8>)> {
    let tag = read_exact(stream, 1)?[0];
    let declared = get_i32(&read_exact(stream, 4)?)?;
    if !(4..=MAX_PG_MESSAGE_BYTES as i32).contains(&declared) {
        return Err(NetError::Pg {
            message: "invalid frontend message length".into(),
        });
    }
    let body = read_exact(stream, (declared as usize) - 4)?;
    Ok((tag, body))
}

/// Failure while negotiating startup / SASL authentication.
#[derive(Debug)]
enum StartupError {
    /// Transport or protocol violation; the caller sends a generic error.
    Protocol(NetError),
    /// Invalid credentials; the caller sends SQLSTATE `28P01`.
    InvalidPassword(String),
}

impl From<NetError> for StartupError {
    fn from(error: NetError) -> Self {
        Self::Protocol(error)
    }
}

impl From<std::io::Error> for StartupError {
    fn from(error: std::io::Error) -> Self {
        Self::Protocol(NetError::Io(error))
    }
}

/// Extracts a NUL-terminated startup parameter (e.g. `user`).
fn startup_parameter(body: &[u8], key: &str) -> Option<String> {
    if body.len() < 4 {
        return None;
    }
    let mut parts = body[4..].split(|byte| *byte == 0);
    while let Some(name) = parts.next() {
        if name.is_empty() {
            return None;
        }
        if name.eq_ignore_ascii_case(key.as_bytes()) {
            let value = parts.next()?;
            return Some(String::from_utf8_lossy(value).into_owned());
        }
        let _ = parts.next();
    }
    None
}

/// Performs the v3 startup exchange and SASL authentication.
///
/// Returns the authenticated user name. Trust mode preserves the original
/// `AuthenticationOk` flow byte-for-byte for existing clients and tests.
fn startup(
    stream: &mut TcpStream,
    db: &Takyonic,
    config: &AuthConfig,
) -> std::result::Result<String, StartupError> {
    // libpq and its bindings (psycopg, psql, JDBC, ...) probe encryption
    // before sending the real StartupMessage. PostgreSQL answers each probe
    // with one bare `N` byte; returning an ErrorResponse here aborts the
    // connection during the SSL exchange.
    let (code, body) = loop {
        let len = get_i32(&read_exact(stream, 4)?)? as usize;
        if !(8..=1024 * 1024).contains(&len) {
            return Err(NetError::Pg {
                message: "invalid startup length".into(),
            }
            .into());
        }
        let body = read_exact(stream, len - 4)?;
        let code = get_i32(&body[..4])? as u32;
        if code == PG_SSL_REQUEST || code == PG_GSSENC_REQUEST {
            if len != 8 {
                return Err(NetError::Pg {
                    message: "invalid encryption request length".into(),
                }
                .into());
            }
            stream.write_all(b"N")?;
            stream.flush()?;
            continue;
        }
        break (code, body);
    };
    if code != PG_VERSION_3 {
        return Err(NetError::Pg {
            message: "unsupported protocol version".into(),
        }
        .into());
    }
    let user = startup_parameter(&body, "user").unwrap_or_else(|| "postgres".to_owned());

    if config.mode == AuthMode::ScramSha256 {
        let mut challenge = Vec::new();
        put_i32(&mut challenge, 10);
        challenge.extend_from_slice(b"SCRAM-SHA-256\0\0");
        stream.write_all(&message(b'R', &challenge))?;
        stream.flush()?;

        let (tag, initial_response) = read_frontend_message(stream)?;
        if tag != b'p' {
            return Err(StartupError::InvalidPassword(user));
        }
        let (initial_bare, channel_bound) = {
            let mut cursor = Cursor::new(&initial_response);
            let mechanism = cursor.cstring()?;
            if mechanism != "SCRAM-SHA-256" {
                return Err(StartupError::InvalidPassword(user));
            }
            let response_len = cursor.i32()?;
            if response_len < 0 {
                return Err(StartupError::InvalidPassword(user));
            }
            let payload = cursor.take(response_len as usize)?;
            cursor.finish()?;
            let channel_bound = payload.starts_with(b"y,,");
            let bare = auth::strip_gs2_header(payload)
                .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
            let attributes = auth::parse_scram_attributes(bare)
                .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
            let client_user = auth::scram_attribute(&attributes, 'n')
                .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?;
            let client_user = auth::sasl_name_unescape(client_user)
                .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
            if client_user != user {
                return Err(StartupError::InvalidPassword(user));
            }
            let nonce = auth::scram_attribute(&attributes, 'r')
                .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?;
            if nonce.is_empty() {
                return Err(StartupError::InvalidPassword(user));
            }
            (bare.to_vec(), channel_bound)
        };
        let attributes = auth::parse_scram_attributes(&initial_bare)
            .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
        let client_nonce = auth::scram_attribute(&attributes, 'r')
            .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?
            .to_owned();
        let verifier = auth::load_verifier(db, &user)?
            .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?;
        let nonce = format!("{client_nonce}{}", auth::generate_nonce());
        let server_first = format!(
            "r={nonce},s={},i={}",
            auth::base64_encode(&verifier.salt),
            verifier.iterations
        );
        let mut continue_body = Vec::new();
        put_i32(&mut continue_body, 11);
        continue_body.extend_from_slice(server_first.as_bytes());
        stream.write_all(&message(b'R', &continue_body))?;
        stream.flush()?;

        let (tag, final_response) = read_frontend_message(stream)?;
        if tag != b'p' {
            return Err(StartupError::InvalidPassword(user));
        }
        let (final_bare, proof) = {
            let final_text = std::str::from_utf8(&final_response)
                .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
            let attributes = auth::parse_scram_attributes(&final_response)
                .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
            let proof_text = auth::scram_attribute(&attributes, 'p')
                .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?;
            let proof_bytes = auth::base64_decode(proof_text.as_bytes())
                .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
            if proof_bytes.len() != auth::SHA256_LEN {
                return Err(StartupError::InvalidPassword(user));
            }
            let mut proof = [0_u8; auth::SHA256_LEN];
            proof.copy_from_slice(&proof_bytes);
            let proof_position = final_text
                .rfind(",p=")
                .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?;
            (&final_response[..proof_position], proof)
        };
        let attributes = auth::parse_scram_attributes(final_bare)
            .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
        let response_nonce = auth::scram_attribute(&attributes, 'r')
            .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?;
        if response_nonce != nonce {
            return Err(StartupError::InvalidPassword(user));
        }
        let channel_binding = auth::scram_attribute(&attributes, 'c')
            .ok_or_else(|| StartupError::InvalidPassword(user.clone()))?;
        let expected_binding = if channel_bound { "eSws" } else { "biws" };
        if channel_binding != expected_binding {
            return Err(StartupError::InvalidPassword(user));
        }
        let mut auth_message =
            Vec::with_capacity(initial_bare.len() + server_first.len() + final_bare.len() + 2);
        auth_message.extend_from_slice(&initial_bare);
        auth_message.push(b',');
        auth_message.extend_from_slice(server_first.as_bytes());
        auth_message.push(b',');
        auth_message.extend_from_slice(final_bare);
        let signature = verifier
            .verify_proof(&auth_message, &proof)
            .map_err(|_| StartupError::InvalidPassword(user.clone()))?;
        let mut final_body = Vec::new();
        put_i32(&mut final_body, 12);
        final_body.extend_from_slice(b"v=");
        final_body.extend_from_slice(auth::base64_encode(&signature).as_bytes());
        stream.write_all(&message(b'R', &final_body))?;
        stream.flush()?;
    }

    let mut auth_ok = Vec::new();
    put_i32(&mut auth_ok, 0);
    stream.write_all(&message(b'R', &auth_ok))?;
    let mut status = cstring("server_version");
    status.extend_from_slice(concat!("takyonic-", env!("CARGO_PKG_VERSION"), "\0").as_bytes());
    stream.write_all(&message(b'S', &status))?;
    let mut key = Vec::new();
    put_i32(&mut key, std::process::id() as i32);
    put_i32(&mut key, 0x544B_5941);
    stream.write_all(&message(b'K', &key))?;
    stream.write_all(&ready())?;
    stream.flush()?;
    Ok(user)
}

// ---------------------------------------------------------------------------
// OID mapping and value conversion
// ---------------------------------------------------------------------------

fn value_oid(value: &Value) -> i32 {
    match value {
        Value::Null => 0,
        Value::Bool(_) => OID_BOOL,
        Value::Int64(_) => OID_INT8,
        Value::Float64(_) => OID_FLOAT8,
        Value::String(_) => OID_TEXT,
        Value::Bytes(_) => OID_BYTEA,
        Value::Timestamp(_) => OID_TIMESTAMP,
        Value::Decimal(_) => OID_NUMERIC,
        Value::Vector(_) | Value::RecordId(_) => OID_TEXT,
    }
}

fn decimal_from_text(text: &str) -> Result<Decimal> {
    let text = text.trim();
    let (sign, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (-1_i128, rest),
        None => (1_i128, text.strip_prefix('+').unwrap_or(text)),
    };
    let (integer, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if fraction.len() > 18 || integer.is_empty() && fraction.is_empty() {
        return Err(NetError::Pg {
            message: "invalid numeric value".into(),
        });
    }
    let mut digits = String::new();
    digits.push_str(integer);
    digits.push_str(fraction);
    let mantissa = digits.parse::<i128>().map_err(|_| NetError::Pg {
        message: "invalid numeric mantissa".into(),
    })? * sign;
    Decimal::new(mantissa, fraction.len() as u8).map_err(|error| NetError::Pg {
        message: error.to_string(),
    })
}

fn decimal_digits(value: &Decimal) -> (i128, u8) {
    let text = value.as_f64().to_string();
    let (sign, unsigned) = match text.strip_prefix('-') {
        Some(rest) => (-1_i128, rest),
        None => (1_i128, text.strip_prefix('+').unwrap_or(&text)),
    };
    let (integer, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let scale = fraction.len().min(18) as u8;
    let mut digits = String::new();
    digits.push_str(if integer.is_empty() { "0" } else { integer });
    digits.push_str(&fraction[..scale as usize]);
    let mantissa = digits.parse::<i128>().unwrap_or(0) * sign;
    (mantissa, scale)
}

/// Proleptic Gregorian civil date to days since 1970-01-01 (Howard
/// Hinnant's `days_from_civil`), using only checked integer arithmetic.
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > days_in_month {
        return None;
    }
    let shifted = year - i64::from(month <= 2);
    let era = if shifted >= 0 { shifted } else { shifted - 399 } / 400;
    let year_of_era = shifted - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era.checked_mul(146_097)?
        .checked_add(day_of_era)?
        .checked_sub(719_468)
}

/// Parses PostgreSQL/ISO-8601 timestamp text (the format libpq-based drivers
/// send for OID 1114/1184) into Unix nanoseconds. A bare integer is still
/// accepted as legacy nanoseconds for backwards compatibility.
fn timestamp_text_to_nanos(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(nanos) = text.parse::<i64>() {
        return Some(nanos);
    }
    let date = text.get(..10)?;
    if date.as_bytes().get(4) != Some(&b'-') || date.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    let year: i64 = date.get(..4)?.parse().ok()?;
    let month: i64 = date.get(5..7)?.parse().ok()?;
    let day: i64 = date.get(8..10)?.parse().ok()?;
    let rest = text.get(10..)?;
    let rest = rest.strip_prefix('T').or_else(|| rest.strip_prefix(' '))?;
    let clock = rest.get(..8)?;
    if clock.as_bytes().get(2) != Some(&b':') || clock.as_bytes().get(5) != Some(&b':') {
        return None;
    }
    let hour: i64 = clock.get(..2)?.parse().ok()?;
    let minute: i64 = clock.get(3..5)?.parse().ok()?;
    let second: i64 = clock.get(6..8)?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let mut position = 8;
    let mut fraction = 0_i64;
    if rest.as_bytes().get(position) == Some(&b'.') {
        position += 1;
        let start = position;
        while rest
            .as_bytes()
            .get(position)
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            position += 1;
        }
        if position == start {
            return None;
        }
        let digits = &rest[start..position];
        let width = digits.len().min(9);
        let value: i64 = digits.get(..width)?.parse().ok()?;
        fraction = value.checked_mul(10_i64.pow((9 - width) as u32))?;
    }

    let zone = rest.get(position..)?;
    let offset_seconds = if zone.is_empty() || zone == "Z" || zone == "z" {
        0
    } else {
        let (sign, body) = match zone.as_bytes().first()? {
            b'+' => (1_i64, zone.get(1..)?),
            b'-' => (-1_i64, zone.get(1..)?),
            _ => return None,
        };
        let (hours, minutes) = if let Some(colon) = body.find(':') {
            (
                body.get(..colon)?.parse::<i64>().ok()?,
                body.get(colon + 1..)?.parse::<i64>().ok()?,
            )
        } else if body.len() == 4 {
            (body.get(..2)?.parse().ok()?, body.get(2..)?.parse().ok()?)
        } else if body.len() == 2 {
            (body.parse().ok()?, 0)
        } else {
            return None;
        };
        if hours > 23 || minutes > 59 {
            return None;
        }
        sign * (hours
            .checked_mul(3_600)?
            .checked_add(minutes.checked_mul(60)?)?)
    };

    let days = days_from_civil(year, month, day)?;
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(
            hour.checked_mul(3_600)?
                .checked_add(minute.checked_mul(60)?)?
                .checked_add(second)?,
        )?
        .checked_sub(offset_seconds)?;
    seconds.checked_mul(1_000_000_000)?.checked_add(fraction)
}

fn text_to_value(bytes: &[u8], oid: i32) -> Result<Value> {
    let text = std::str::from_utf8(bytes).map_err(|_| NetError::Pg {
        message: "parameter is not valid UTF-8".into(),
    })?;
    if oid == OID_BOOL {
        return match text.to_ascii_lowercase().as_str() {
            "t" | "true" | "1" => Ok(Value::Bool(true)),
            "f" | "false" | "0" => Ok(Value::Bool(false)),
            _ => Err(NetError::Pg {
                message: "invalid boolean parameter".into(),
            }),
        };
    }
    if matches!(oid, OID_INT2 | OID_INT4 | OID_INT8) {
        return text
            .parse::<i64>()
            .map(Value::Int64)
            .map_err(|_| NetError::Pg {
                message: "invalid integer parameter".into(),
            });
    }
    if matches!(oid, OID_FLOAT4 | OID_FLOAT8) {
        return text
            .parse::<f64>()
            .map(Value::Float64)
            .map_err(|_| NetError::Pg {
                message: "invalid float parameter".into(),
            });
    }
    if oid == OID_NUMERIC {
        return decimal_from_text(text).map(Value::Decimal);
    }
    if matches!(oid, OID_TIMESTAMP | OID_TIMESTAMPTZ) {
        return timestamp_text_to_nanos(text)
            .map(|nanos| Value::Timestamp(Timestamp::from_nanos(nanos)))
            .ok_or_else(|| NetError::Pg {
                message: "invalid timestamp parameter".into(),
            });
    }
    if oid == OID_BYTEA {
        return Ok(Value::Bytes(bytes.to_vec()));
    }
    Ok(Value::String(text.to_owned()))
}

fn infer_text(bytes: &[u8]) -> Value {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "true" | "t" => return Value::Bool(true),
        "false" | "f" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(value) = trimmed.parse::<i64>() {
        return Value::Int64(value);
    }
    if let Ok(value) = trimmed.parse::<f64>() {
        return Value::Float64(value);
    }
    Value::String(text.into_owned())
}

fn decode_param(bytes: &[u8], oid: i32, format: i16) -> Result<Value> {
    if format == 0 {
        return if oid == 0 {
            Ok(infer_text(bytes))
        } else {
            text_to_value(bytes, oid)
        };
    }
    if format != 1 {
        return Err(NetError::Pg {
            message: "unsupported parameter format".into(),
        });
    }
    match oid {
        0 => Ok(infer_text(bytes)),
        OID_BOOL => match bytes.first() {
            Some(1) => Ok(Value::Bool(true)),
            Some(0) => Ok(Value::Bool(false)),
            _ => Err(NetError::Pg {
                message: "invalid binary boolean".into(),
            }),
        },
        OID_INT2 => {
            if bytes.len() != 2 {
                return Err(NetError::Pg {
                    message: "invalid binary int2".into(),
                });
            }
            Ok(Value::Int64(i16::from_be_bytes([bytes[0], bytes[1]]) as i64))
        }
        OID_INT4 => {
            if bytes.len() != 4 {
                return Err(NetError::Pg {
                    message: "invalid binary int4".into(),
                });
            }
            Ok(Value::Int64(
                i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64,
            ))
        }
        OID_INT8 => {
            if bytes.len() != 8 {
                return Err(NetError::Pg {
                    message: "invalid binary int8".into(),
                });
            }
            Ok(Value::Int64(i64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])))
        }
        OID_FLOAT4 => {
            if bytes.len() != 4 {
                return Err(NetError::Pg {
                    message: "invalid binary float4".into(),
                });
            }
            Ok(Value::Float64(
                f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64,
            ))
        }
        OID_FLOAT8 => {
            if bytes.len() != 8 {
                return Err(NetError::Pg {
                    message: "invalid binary float8".into(),
                });
            }
            Ok(Value::Float64(f64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ])))
        }
        OID_TEXT | OID_VARCHAR => Ok(Value::String(String::from_utf8_lossy(bytes).into_owned())),
        OID_BYTEA => Ok(Value::Bytes(bytes.to_vec())),
        OID_TIMESTAMP | OID_TIMESTAMPTZ => {
            if bytes.len() != 8 {
                return Err(NetError::Pg {
                    message: "invalid binary timestamp".into(),
                });
            }
            let micros = i64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            let nanos = micros
                .checked_mul(1000)
                .and_then(|value| value.checked_add(PG_EPOCH_NANOS))
                .ok_or_else(|| NetError::Pg {
                    message: "timestamp overflow".into(),
                })?;
            Ok(Value::Timestamp(Timestamp::from_nanos(nanos)))
        }
        OID_NUMERIC => decode_binary_numeric(bytes),
        other => Err(NetError::Pg {
            message: format!("unsupported binary parameter OID {other}"),
        }),
    }
}

fn decode_binary_numeric(bytes: &[u8]) -> Result<Value> {
    if bytes.len() < 8 {
        return Err(NetError::Pg {
            message: "short binary numeric".into(),
        });
    }
    let mut cursor = Cursor::new(bytes);
    let count = cursor.i16()?;
    let weight = cursor.i16()?;
    let sign = cursor.i16()?;
    let scale = cursor.i16()?;
    if count < 0 || !(0..=18).contains(&scale) {
        return Err(NetError::Pg {
            message: "invalid binary numeric header".into(),
        });
    }
    let mut total = 0.0_f64;
    for index in 0..count as i32 {
        let digit = cursor.i16()?;
        total += f64::from(digit) * 10_000_f64.powi(i32::from(weight) - index);
    }
    cursor.finish()?;
    total /= 10_f64.powi(i32::from(scale));
    if sign == 0x4000 {
        total = -total;
    }
    let text = format!("{total:.scale$}", scale = scale as usize);
    decimal_from_text(&text).map(Value::Decimal)
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(value) => value.to_string(),
        Value::Int64(value) => value.to_string(),
        Value::Float64(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Bytes(value) => String::from_utf8_lossy(value).into_owned(),
        Value::Timestamp(value) => value.as_nanos().to_string(),
        Value::RecordId(value) => format!(
            "{}:{}",
            value.table_id().as_u32(),
            String::from_utf8_lossy(value.key_bytes())
        ),
        Value::Vector(values) => format!(
            "[{}]",
            values
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Decimal(value) => decimal_text(value),
    }
}

fn decimal_text(value: &Decimal) -> String {
    let (mantissa, scale) = decimal_digits(value);
    if scale == 0 {
        return mantissa.to_string();
    }
    let negative = mantissa < 0;
    let digits = mantissa.unsigned_abs().to_string();
    let padded = format!("{:0>width$}", digits, width = scale as usize + 1);
    let split = padded.len() - scale as usize;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&padded[..split]);
    out.push('.');
    out.push_str(&padded[split..]);
    out
}

fn value_to_binary(value: &Value, oid: i32) -> Result<Vec<u8>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    match value {
        Value::Bool(flag) => {
            if oid != OID_BOOL {
                return Err(NetError::Pg {
                    message: "boolean result OID mismatch".into(),
                });
            }
            out.push(u8::from(*flag));
        }
        Value::Int64(number) => match oid {
            OID_INT2 => put_i16(
                &mut out,
                i16::try_from(*number).map_err(|_| NetError::Pg {
                    message: "int2 result overflow".into(),
                })?,
            ),
            OID_INT4 => put_i32(
                &mut out,
                i32::try_from(*number).map_err(|_| NetError::Pg {
                    message: "int4 result overflow".into(),
                })?,
            ),
            _ => out.extend_from_slice(&number.to_be_bytes()),
        },
        Value::Float64(number) => match oid {
            OID_FLOAT4 => out.extend_from_slice(&(*number as f32).to_be_bytes()),
            _ => out.extend_from_slice(&number.to_be_bytes()),
        },
        Value::String(_) | Value::RecordId(_) | Value::Vector(_) => {
            out.extend_from_slice(value_to_text(value).as_bytes());
        }
        Value::Bytes(bytes) => out.extend_from_slice(bytes),
        Value::Timestamp(timestamp) => {
            let micros = timestamp
                .as_nanos()
                .checked_sub(PG_EPOCH_NANOS)
                .and_then(|value| value.checked_div(1000))
                .ok_or_else(|| NetError::Pg {
                    message: "timestamp overflow".into(),
                })?;
            out.extend_from_slice(&micros.to_be_bytes());
        }
        Value::Decimal(decimal) => out.extend_from_slice(&encode_binary_numeric(decimal)?),
        Value::Null => {}
    }
    Ok(out)
}

fn encode_binary_numeric(decimal: &Decimal) -> Result<Vec<u8>> {
    let (mantissa, scale) = decimal_digits(decimal);
    let negative = mantissa < 0;
    let digits = mantissa.unsigned_abs().to_string();
    let padded = format!("{:0>width$}", digits, width = digits.len().div_ceil(4) * 4);
    let mut groups: Vec<i16> = padded
        .as_bytes()
        .chunks(4)
        .map(|chunk| {
            std::str::from_utf8(chunk)
                .unwrap_or("0")
                .parse::<i16>()
                .unwrap_or(0)
        })
        .collect();
    while groups.first() == Some(&0) && groups.len() > 1 {
        groups.remove(0);
    }
    let mut out = Vec::new();
    put_i16(&mut out, groups.len() as i16);
    put_i16(&mut out, (groups.len() as i16) - 1);
    put_i16(&mut out, if negative { 0x4000 } else { 0 });
    put_i16(&mut out, scale as i16);
    for group in groups {
        put_i16(&mut out, group);
    }
    Ok(out)
}

fn row_description(columns: &[String]) -> Vec<u8> {
    row_description_formatted(columns, &[])
}

/// Advertises real PostgreSQL OIDs inferred from the materialised rows so
/// drivers apply the right result processors (e.g. `AVG` as float8 instead of
/// opaque text). Columns with no non-NULL sample stay TEXT.
fn result_oid(rows: &[Vec<Value>], index: usize) -> i32 {
    for row in rows {
        if let Some(value) = row.get(index) {
            if !value.is_null() {
                return value_oid(value);
            }
        }
    }
    OID_TEXT
}

fn row_description_typed(columns: &[String], rows: &[Vec<Value>], formats: &[i16]) -> Vec<u8> {
    let mut body = Vec::new();
    put_i16(&mut body, columns.len() as i16);
    for (index, column) in columns.iter().enumerate() {
        body.extend_from_slice(&cstring(column));
        put_i32(&mut body, 0);
        put_i16(&mut body, 0);
        put_i32(&mut body, result_oid(rows, index));
        put_i16(&mut body, -1);
        put_i32(&mut body, -1);
        put_i16(&mut body, formats.first().copied().unwrap_or(0));
    }
    message(b'T', &body)
}

fn row_description_formatted(columns: &[String], formats: &[i16]) -> Vec<u8> {
    let mut body = Vec::new();
    put_i16(&mut body, columns.len() as i16);
    for (index, column) in columns.iter().enumerate() {
        body.extend_from_slice(&cstring(column));
        put_i32(&mut body, 0); // table oid
        put_i16(&mut body, 0); // attribute number
        put_i32(&mut body, OID_TEXT);
        put_i16(&mut body, -1); // variable text length
        put_i32(&mut body, -1); // type modifier
        put_i16(&mut body, formats.first().copied().unwrap_or(0));
        let _ = index;
    }
    message(b'T', &body)
}

fn data_row(row: &[Value]) -> Vec<u8> {
    data_row_formatted(row, &[], OID_TEXT)
}

fn data_row_formatted(row: &[Value], formats: &[i16], default_oid: i32) -> Vec<u8> {
    let mut body = Vec::new();
    put_i16(&mut body, row.len() as i16);
    for (index, value) in row.iter().enumerate() {
        if value.is_null() {
            put_i32(&mut body, -1);
            continue;
        }
        let format = if formats.is_empty() {
            0
        } else if formats.len() == 1 {
            formats[0]
        } else {
            *formats.get(index).unwrap_or(&0)
        };
        let bytes = if format == 1 {
            match value_to_binary(value, default_oid) {
                Ok(bytes) => bytes,
                Err(_) => value_to_text(value).into_bytes(),
            }
        } else {
            value_to_text(value).into_bytes()
        };
        put_i32(&mut body, bytes.len() as i32);
        body.extend_from_slice(&bytes);
    }
    message(b'D', &body)
}

fn command_complete(result: &QueryResult) -> Vec<u8> {
    let text = match result {
        QueryResult::Rows { rows, .. } => format!("SELECT {}\0", rows.len()),
        QueryResult::Affected(count) => format!("UPDATE {count}\0"),
        QueryResult::Message(message) => format!("{message}\0"),
    };
    message(b'C', text.as_bytes())
}

fn command_complete_tag(tag: &str) -> Vec<u8> {
    let mut bytes = tag.as_bytes().to_vec();
    bytes.push(0);
    message(b'C', &bytes)
}

/// Generic SQLSTATE `42000` error used by protocol-level failures.
fn error_response(message_text: &str) -> Vec<u8> {
    error_response_with_code("42000", message_text)
}

fn error_response_with_code(sqlstate: &str, message_text: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"S");
    body.extend_from_slice(&cstring("ERROR"));
    body.extend_from_slice(b"C");
    body.extend_from_slice(&cstring(sqlstate));
    body.extend_from_slice(b"M");
    body.extend_from_slice(&cstring(message_text));
    body.push(0);
    message(b'E', &body)
}

fn error_response_for(error: &NetError) -> Vec<u8> {
    error_response_with_code(error.sqlstate(), &error.to_string())
}

fn ready() -> Vec<u8> {
    message(b'Z', b"I")
}

/// PostgreSQL transaction status byte for `ReadyForQuery`.
fn transaction_status(session: &PgSession) -> u8 {
    if session.transaction_failed {
        b'E'
    } else if session.transaction.is_some() {
        b'T'
    } else {
        b'I'
    }
}

fn ready_for(session: &PgSession) -> Vec<u8> {
    message(b'Z', &[transaction_status(session)])
}

/// Aborts any open transaction, including when a client disconnects mid-TX.
fn rollback_session(session: &mut PgSession) -> Result<()> {
    session.transaction_failed = false;
    if let Some(tx) = session.transaction.take() {
        tx.rollback().map_err(QueryError::from)?;
    }
    session.read_only = session.default_read_only;
    session.isolation = session.default_isolation.clone();
    Ok(())
}

fn parameter_description(oids: &[i32]) -> Vec<u8> {
    let mut body = Vec::new();
    put_i16(&mut body, oids.len() as i16);
    for oid in oids {
        put_i32(&mut body, *oid);
    }
    message(b't', &body)
}

// ---------------------------------------------------------------------------
// Extended query session state
// ---------------------------------------------------------------------------

/// A named `Parse` statement retained in a [`PgSession`].
#[derive(Clone, Debug)]
pub struct PreparedStatement {
    /// Original TQL text.
    pub sql: String,
    /// Declared parameter OIDs.
    pub param_oids: Vec<i32>,
    /// Resolved output column names.
    pub columns: Vec<String>,
}

/// A `Bind` portal cursor retained in a [`PgSession`].
#[derive(Clone, Debug)]
pub struct Portal {
    /// Requested result format codes.
    pub result_formats: Vec<i16>,
    /// Materialised result rows.
    pub rows: Vec<Vec<Value>>,
    /// Output column names.
    pub columns: Vec<String>,
    /// Index of the next row to emit.
    pub position: usize,
    /// Command tag for `CommandComplete`.
    pub tag: String,
}

/// Per-connection PostgreSQL session state (named statements, portals, and
/// the pipelined error-recovery flag).
pub struct PgSession {
    /// Prepared statements by name.
    pub statements: HashMap<String, PreparedStatement>,
    /// Portal cursors by name.
    pub portals: HashMap<String, Portal>,
    /// Per-connection `SET` overrides.
    pub settings: HashMap<String, String>,
    /// Whether the session is discarding messages until `Sync`.
    pub failed: bool,
    /// Open MVCC transaction for explicit `BEGIN` / `START TRANSACTION`.
    pub transaction: Option<Transaction>,
    /// An error occurred inside an explicit transaction; `ROLLBACK` required.
    pub transaction_failed: bool,
    /// Access mode of the current transaction (`true` for `READ ONLY`).
    pub read_only: bool,
    /// Reported isolation level of the current transaction.
    pub isolation: String,
    /// Session default access mode used when a new transaction begins.
    pub default_read_only: bool,
    /// Session default isolation level used when a new transaction begins.
    pub default_isolation: String,
}

impl Default for PgSession {
    fn default() -> Self {
        Self {
            statements: HashMap::new(),
            portals: HashMap::new(),
            settings: HashMap::new(),
            failed: false,
            transaction: None,
            transaction_failed: false,
            read_only: false,
            isolation: default_isolation(),
            default_read_only: false,
            default_isolation: default_isolation(),
        }
    }
}

fn default_isolation() -> String {
    takyonic_query::default_setting("transaction_isolation")
        .unwrap_or_else(|| "repeatable read".to_owned())
}

impl fmt::Debug for PgSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgSession")
            .field("statements", &self.statements)
            .field("portals", &self.portals)
            .field("settings", &self.settings)
            .field("failed", &self.failed)
            .field("in_transaction", &self.transaction.is_some())
            .field("transaction_failed", &self.transaction_failed)
            .finish()
    }
}

impl PgSession {
    /// Effective value of a session parameter, including built-in defaults.
    #[must_use]
    pub fn setting(&self, name: &str) -> Option<String> {
        let normalized = name.trim().to_ascii_lowercase();
        if normalized == "transaction_isolation" {
            return Some(if self.transaction.is_some() {
                self.isolation.clone()
            } else {
                self.default_isolation.clone()
            });
        }
        if normalized == "default_transaction_isolation" {
            return Some(self.default_isolation.clone());
        }
        if normalized == "default_transaction_read_only" {
            return Some(if self.default_read_only { "on" } else { "off" }.to_owned());
        }
        self.settings
            .get(&normalized)
            .cloned()
            .or_else(|| takyonic_query::default_setting(name))
    }
}

/// Splits a Simple Query string on top-level semicolons, preserving
/// semicolons inside single-quoted literals and double-quoted identifiers.
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut literal = false;
    let mut identifier = false;
    let mut chars = sql.chars().peekable();
    while let Some(character) = chars.next() {
        if literal {
            current.push(character);
            if character == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if character == '\'' {
                if chars.peek() == Some(&'\'') {
                    current.push('\'');
                    chars.next();
                } else {
                    literal = false;
                }
            }
        } else if identifier {
            current.push(character);
            if character == '"' {
                identifier = false;
            }
        } else {
            match character {
                '\'' => {
                    literal = true;
                    current.push(character);
                }
                '"' => {
                    identifier = true;
                    current.push(character);
                }
                ';' => {
                    if !current.trim().is_empty() {
                        out.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(character),
            }
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out
}

/// Returns `true` for the statements PostgreSQL still accepts in an aborted
/// transaction block: `COMMIT`, `ROLLBACK` and `ROLLBACK TO SAVEPOINT`.
fn ends_failed_block(sql: &str, db: &Takyonic) -> bool {
    matches!(
        db.engine().session_command(sql),
        Ok(Some(
            SessionCommand::Commit
                | SessionCommand::Rollback
                | SessionCommand::RollbackToSavepoint { .. }
        ))
    )
}

/// Executes one statement against a session, honouring `SET`/`SHOW` and
/// explicit transactions. When a transaction is open the same MVCC
/// transaction is reused for every statement until `COMMIT`/`ROLLBACK`.
fn execute_statement(
    sql: &str,
    params: &[Value],
    db: &Takyonic,
    session: &mut PgSession,
) -> Result<QueryResult> {
    // PostgreSQL semantics: once a statement fails inside an explicit
    // transaction, every later statement is rejected with 25P02 until the
    // client ends the block. Executing them would let a partially failed
    // transaction keep mutating state.
    if session.transaction_failed && session.transaction.is_some() && !ends_failed_block(sql, db) {
        return Err(NetError::InFailedTransaction);
    }
    if params.is_empty() {
        if let Some(result) = auth::maybe_execute_user_management(db, sql)? {
            return Ok(result);
        }
    }
    if let Some(command) = db.engine().session_command(sql)? {
        let result = match command {
            SessionCommand::Set { name, value, .. } => {
                session.settings.insert(name.to_ascii_lowercase(), value);
                Ok(QueryResult::Message("SET".to_owned()))
            }
            SessionCommand::Show { name } => {
                let value = session.setting(&name).unwrap_or_default();
                Ok(QueryResult::Rows {
                    columns: vec![name],
                    rows: vec![vec![Value::String(value)]],
                })
            }
            SessionCommand::SetTransaction {
                isolation,
                read_only,
                session_default,
            } => {
                if let Some(level) = isolation {
                    let value = level.as_str().to_owned();
                    if session_default {
                        session.default_isolation = value.clone();
                    }
                    if session.transaction.is_some() {
                        session.isolation = level.as_str().to_owned();
                    }
                    session
                        .settings
                        .insert("transaction_isolation".to_owned(), value);
                }
                if let Some(only) = read_only {
                    if session_default {
                        session.default_read_only = only;
                    }
                    if session.transaction.is_some() {
                        session.read_only = only;
                    }
                }
                Ok(QueryResult::Message("SET".to_owned()))
            }
            SessionCommand::Begin {
                isolation,
                read_only,
            } => {
                if session.transaction.is_none() {
                    let level = isolation
                        .map(|level| level.as_str().to_owned())
                        .unwrap_or_else(|| session.default_isolation.clone());
                    let only = read_only.unwrap_or(session.default_read_only);
                    // All four isolation spellings are implemented by the
                    // same MVCC snapshot-isolation engine.
                    if only {
                        session.transaction = Some(db.engine().storage().begin_read_only());
                    } else {
                        session.transaction = Some(db.engine().storage().begin_read_write());
                    }
                    session.isolation = level;
                    session.read_only = only;
                    session.transaction_failed = false;
                }
                Ok(QueryResult::Message("BEGIN".to_owned()))
            }
            SessionCommand::Commit => {
                let outcome = match session.transaction.take() {
                    Some(tx) if session.transaction_failed => tx.rollback().map(|_| "ROLLBACK"),
                    Some(tx) => tx.commit().map(|_| "COMMIT"),
                    None => Ok("COMMIT"),
                };
                // Like PostgreSQL, COMMIT always ends the transaction block,
                // even when it fails (e.g. a serialization failure): the
                // transaction is consumed and rolled back, so the session is
                // idle ('I') again rather than left in the aborted state.
                session.transaction_failed = false;
                session.read_only = session.default_read_only;
                session.isolation = session.default_isolation.clone();
                let result = outcome.map_err(QueryError::from)?;
                Ok(QueryResult::Message(result.to_owned()))
            }
            SessionCommand::Rollback => {
                rollback_session(session)?;
                Ok(QueryResult::Message("ROLLBACK".to_owned()))
            }
            SessionCommand::Savepoint { name } => match session.transaction.as_mut() {
                Some(tx) => tx
                    .savepoint(name.clone())
                    .map(|_| QueryResult::Message(format!("SAVEPOINT {name}")))
                    .map_err(|error| NetError::from(QueryError::from(error))),
                None => Err(NetError::Pg {
                    message: "SAVEPOINT can only be used in transaction blocks".to_owned(),
                }),
            },
            SessionCommand::ReleaseSavepoint { name } => match session.transaction.as_mut() {
                Some(tx) => tx
                    .release_savepoint(&name)
                    .map(|_| QueryResult::Message(format!("RELEASE {name}")))
                    .map_err(|error| NetError::from(QueryError::from(error))),
                None => Err(NetError::Pg {
                    message: "RELEASE SAVEPOINT can only be used in transaction blocks".to_owned(),
                }),
            },
            SessionCommand::RollbackToSavepoint { name } => match session.transaction.as_mut() {
                Some(tx) => match tx.rollback_to_savepoint(&name) {
                    Ok(()) => {
                        // PostgreSQL clears the aborted state so later statements run.
                        session.transaction_failed = false;
                        Ok(QueryResult::Message(format!("ROLLBACK TO {name}")))
                    }
                    Err(error) => Err(NetError::from(QueryError::from(error))),
                },
                None => Err(NetError::Pg {
                    message: "ROLLBACK TO SAVEPOINT can only be used in transaction blocks"
                        .to_owned(),
                }),
            },
            SessionCommand::Deallocate => Ok(QueryResult::Message("DEALLOCATE".to_owned())),
        };
        if result.is_err() && session.transaction.is_some() {
            session.transaction_failed = true;
        }
        return result;
    }
    if session.transaction.is_some()
        && session.read_only
        && db.engine().is_mutation(sql).map_err(NetError::from)?
    {
        session.transaction_failed = true;
        return Err(NetError::Query(QueryError::ReadOnlyTransaction {
            message: "cannot execute a mutating statement in a read-only transaction".to_owned(),
        }));
    }
    let result = match session.transaction.take() {
        Some(mut tx) => {
            let outcome = db.engine().execute_with_transaction(sql, params, &mut tx);
            session.transaction = Some(tx);
            outcome
        }
        None => db.engine().execute_with_params(sql, params),
    };
    if result.is_err() && session.transaction.is_some() {
        session.transaction_failed = true;
    }
    result.map_err(NetError::from)
}

/// Handles one Simple Query string, including per-connection `SET`/`SHOW`.
fn handle_simple_query(sql: &str, db: &Takyonic, session: &mut PgSession) -> Result<Vec<u8>> {
    match execute_statement(sql, &[], db, session) {
        Ok(QueryResult::Rows { columns, rows }) => {
            let mut out = row_description_typed(&columns, &rows, &[]);
            for row in &rows {
                out.extend_from_slice(&data_row(row));
            }
            out.extend_from_slice(&command_complete_tag(
                &db.engine().command_tag(sql, rows.len() as u64),
            ));
            Ok(out)
        }
        Ok(QueryResult::Affected(affected)) => Ok(command_complete_tag(
            &db.engine().command_tag(sql, affected),
        )),
        Ok(result) => Ok(command_complete(&result)),
        Err(error) => Ok(error_response_for(&error)),
    }
}

/// Decodes and handles one frontend message body. Exposed so deterministic
/// mutation tests can exercise every Simple and Extended Query decoder
/// without opening a socket.
pub fn decode_frontend_message(
    tag: u8,
    body: &[u8],
    db: &Takyonic,
    session: &mut PgSession,
) -> Result<Vec<u8>> {
    match tag {
        b'Q' => {
            let sql = String::from_utf8_lossy(&body[..body.len().saturating_sub(1)]);
            let mut reply = Vec::new();
            for statement in split_statements(&sql) {
                match handle_simple_query(&statement, db, session) {
                    Ok(part) => reply.extend_from_slice(&part),
                    Err(error) => {
                        reply.extend_from_slice(&error_response_for(&error));
                        break;
                    }
                }
            }
            reply.extend_from_slice(&ready_for(session));
            Ok(reply)
        }
        b'P' => handle_parse(body, db, session),
        b'B' => handle_bind(body, db, session),
        b'D' => handle_describe(body, session),
        b'E' => handle_execute(body, session),
        b'C' => handle_close(body, session),
        b'H' => Ok(Vec::new()),
        b'S' => Ok(ready_for(session)),
        other => Err(NetError::Pg {
            message: format!("unknown frontend tag {other}"),
        }),
    }
}

fn max_parameter(sql: &str) -> Result<usize> {
    let bytes = sql.as_bytes();
    let mut quote = None;
    let mut index = 0;
    let mut max = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(marker) = quote {
            if byte == marker {
                quote = None;
            }
            index += 1;
            continue;
        }
        if byte == b'\'' || byte == b'"' {
            quote = Some(byte);
            index += 1;
            continue;
        }
        if byte == b'$' {
            let start = index + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end == start {
                return Err(NetError::Pg {
                    message: "expected parameter index after '$'".into(),
                });
            }
            let text = std::str::from_utf8(&bytes[start..end]).unwrap_or("0");
            let value = text.parse::<usize>().map_err(|_| NetError::Pg {
                message: "invalid parameter index".into(),
            })?;
            if value == 0 {
                return Err(NetError::Pg {
                    message: "parameter indices start at 1".into(),
                });
            }
            max = max.max(value);
            index = end;
            continue;
        }
        index += 1;
    }
    Ok(max)
}

fn describe_columns(db: &Takyonic, sql: &str, params: &[Value]) -> Result<Vec<String>> {
    Ok(db.engine().describe(sql, params)?)
}

fn handle_parse(body: &[u8], db: &Takyonic, session: &mut PgSession) -> Result<Vec<u8>> {
    let mut cursor = Cursor::new(body);
    let name = cursor.cstring()?;
    let sql = cursor.cstring()?;
    let count = cursor.i16()?;
    if count < 0 {
        return Err(NetError::Pg {
            message: "negative parameter count".into(),
        });
    }
    let mut oids = Vec::with_capacity(count as usize);
    for _ in 0..count {
        oids.push(cursor.i32()?);
    }
    cursor.finish()?;

    let expected = max_parameter(&sql)?;
    if !oids.is_empty() && oids.len() < expected {
        return Err(NetError::Pg {
            message: "not enough declared parameter types".into(),
        });
    }
    // `Parse` must not validate parameter *values* — they are only known at
    // `Bind`. Describing with placeholder NULLs would reject, for example, an
    // INSERT into a NOT NULL column. Fall back to no columns here; `Describe`
    // of the bound portal recomputes row shapes from the real parameters.
    let requested: Vec<Value> = vec![Value::Null; expected];
    let columns = describe_columns(db, &sql, &requested).unwrap_or_default();
    let statement = PreparedStatement {
        sql,
        param_oids: oids,
        columns,
    };
    if name.is_empty() || !session.statements.contains_key(&name) {
        session.statements.insert(name, statement);
    } else {
        return Err(NetError::Pg {
            message: format!("prepared statement '{name}' already exists"),
        });
    }
    Ok(message(b'1', b""))
}

fn format_for(formats: &[i16], index: usize) -> i16 {
    if formats.is_empty() {
        0
    } else if formats.len() == 1 {
        formats[0]
    } else {
        *formats.get(index).unwrap_or(&0)
    }
}

fn read_format_codes(cursor: &mut Cursor<'_>) -> Result<Vec<i16>> {
    let count = cursor.i16()?;
    if count < 0 {
        return Err(NetError::Pg {
            message: "negative format code count".into(),
        });
    }
    let mut formats = Vec::with_capacity(count as usize);
    for _ in 0..count {
        formats.push(cursor.i16()?);
    }
    Ok(formats)
}

fn handle_bind(body: &[u8], db: &Takyonic, session: &mut PgSession) -> Result<Vec<u8>> {
    let mut cursor = Cursor::new(body);
    let portal_name = cursor.cstring()?;
    let statement_name = cursor.cstring()?;
    let param_formats = read_format_codes(&mut cursor)?;
    let count = cursor.i16()?;
    if count < 0 {
        return Err(NetError::Pg {
            message: "negative parameter count".into(),
        });
    }
    let mut raw_params = Vec::with_capacity(count as usize);
    for _ in 0..count {
        raw_params.push(cursor.length_prefixed()?);
    }
    let result_formats = read_format_codes(&mut cursor)?;
    cursor.finish()?;

    let statement = session
        .statements
        .get(&statement_name)
        .ok_or_else(|| NetError::Pg {
            message: format!("prepared statement '{statement_name}' does not exist"),
        })?
        .clone();
    let expected = max_parameter(&statement.sql)?;
    if raw_params.len() != expected {
        return Err(NetError::Pg {
            message: format!("expected {expected} parameters, got {}", raw_params.len()),
        });
    }
    let mut params = Vec::with_capacity(raw_params.len());
    for (index, raw) in raw_params.iter().enumerate() {
        let value = match raw {
            None => None,
            Some(bytes) => {
                let oid = statement.param_oids.get(index).copied().unwrap_or(0);
                Some(decode_param(bytes, oid, format_for(&param_formats, index))?)
            }
        };
        params.push(value);
    }
    let values: Vec<Value> = params
        .iter()
        .map(|value| value.clone().unwrap_or(Value::Null))
        .collect();
    let result = execute_statement(&statement.sql, &values, db, session)?;
    let (columns, rows, tag) = match result {
        QueryResult::Rows { columns, rows } => {
            let tag = db.engine().command_tag(&statement.sql, rows.len() as u64);
            (columns, rows, tag)
        }
        QueryResult::Affected(count) => (
            Vec::new(),
            Vec::new(),
            db.engine().command_tag(&statement.sql, count),
        ),
        QueryResult::Message(message) => (Vec::new(), Vec::new(), message),
    };
    let portal = Portal {
        result_formats,
        rows,
        columns,
        position: 0,
        tag,
    };
    if portal_name.is_empty() || !session.portals.contains_key(&portal_name) {
        session.portals.insert(portal_name, portal);
    } else {
        return Err(NetError::Pg {
            message: format!("portal '{portal_name}' already exists"),
        });
    }
    Ok(message(b'2', b""))
}

fn handle_describe(body: &[u8], session: &PgSession) -> Result<Vec<u8>> {
    let mut cursor = Cursor::new(body);
    let kind = cursor.byte()?;
    let name = cursor.cstring()?;
    cursor.finish()?;
    let mut out = Vec::new();
    match kind {
        b'S' => {
            let statement = session.statements.get(&name).ok_or_else(|| NetError::Pg {
                message: format!("prepared statement '{name}' does not exist"),
            })?;
            let oids: Vec<i32> = (0..max_parameter(&statement.sql)?)
                .map(|index| statement.param_oids.get(index).copied().unwrap_or(OID_TEXT))
                .collect();
            out.extend_from_slice(&parameter_description(&oids));
            if statement.columns.is_empty() {
                out.extend_from_slice(&message(b'n', b""));
            } else {
                out.extend_from_slice(&row_description(&statement.columns));
            }
        }
        b'P' => {
            let portal = session.portals.get(&name).ok_or_else(|| NetError::Pg {
                message: format!("portal '{name}' does not exist"),
            })?;
            if portal.columns.is_empty() {
                out.push(b'n');
                put_i32(&mut out, 4);
            } else {
                out.extend_from_slice(&row_description_typed(
                    &portal.columns,
                    &portal.rows,
                    &portal.result_formats,
                ));
            }
        }
        other => {
            return Err(NetError::Pg {
                message: format!("invalid Describe target kind '{}'", other as char),
            })
        }
    }
    Ok(out)
}

fn handle_execute(body: &[u8], session: &mut PgSession) -> Result<Vec<u8>> {
    let mut cursor = Cursor::new(body);
    let name = cursor.cstring()?;
    let max_rows = cursor.i32()?;
    cursor.finish()?;
    if max_rows < 0 {
        return Err(NetError::Pg {
            message: "negative max_rows".into(),
        });
    }
    let portal = session.portals.get_mut(&name).ok_or_else(|| NetError::Pg {
        message: format!("portal '{name}' does not exist"),
    })?;
    let limit = if max_rows == 0 {
        portal.rows.len() - portal.position
    } else {
        (max_rows as usize).min(portal.rows.len() - portal.position)
    };
    let mut out = Vec::new();
    for row in &portal.rows[portal.position..portal.position + limit] {
        out.extend_from_slice(&data_row_formatted(
            row,
            &portal.result_formats,
            value_oid(row.first().unwrap_or(&Value::Null)),
        ));
    }
    portal.position += limit;
    if portal.position < portal.rows.len() {
        out.extend_from_slice(&message(b's', b""));
    } else {
        out.extend_from_slice(&command_complete_tag(&portal.tag));
    }
    Ok(out)
}

fn handle_close(body: &[u8], session: &mut PgSession) -> Result<Vec<u8>> {
    let mut cursor = Cursor::new(body);
    let kind = cursor.byte()?;
    let name = cursor.cstring()?;
    cursor.finish()?;
    match kind {
        b'S' => {
            if session.statements.remove(&name).is_none() {
                return Err(NetError::Pg {
                    message: format!("prepared statement '{name}' does not exist"),
                });
            }
        }
        b'P' => {
            if session.portals.remove(&name).is_none() {
                return Err(NetError::Pg {
                    message: format!("portal '{name}' does not exist"),
                });
            }
        }
        other => {
            return Err(NetError::Pg {
                message: format!("invalid Close target kind '{}'", other as char),
            })
        }
    }
    Ok(message(b'3', b""))
}

fn fail(stream: &mut TcpStream, session: &mut PgSession, error: &NetError) -> Result<()> {
    session.failed = true;
    if session.transaction.is_some() {
        session.transaction_failed = true;
    }
    stream.write_all(&error_response_for(error))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// PostgreSQL COPY FROM STDIN / COPY TO STDOUT streaming
// ---------------------------------------------------------------------------

/// Converts one COPY field into a typed `Value`.
fn copy_field_value(text: Option<String>, field_type: FieldType) -> Result<Value> {
    let Some(text) = text else {
        return Ok(Value::Null);
    };
    match field_type {
        FieldType::Null => Ok(Value::Null),
        FieldType::Bool => match text.to_ascii_lowercase().as_str() {
            "true" | "t" | "1" => Ok(Value::Bool(true)),
            "false" | "f" | "0" => Ok(Value::Bool(false)),
            _ => Err(NetError::Pg {
                message: format!("invalid boolean COPY field: {text}"),
            }),
        },
        FieldType::Int64 => text
            .parse::<i64>()
            .map(Value::Int64)
            .map_err(|error| NetError::Pg {
                message: format!("invalid integer COPY field '{text}': {error}"),
            }),
        FieldType::Float64 => {
            text.parse::<f64>()
                .map(Value::Float64)
                .map_err(|error| NetError::Pg {
                    message: format!("invalid float COPY field '{text}': {error}"),
                })
        }
        FieldType::Decimal => decimal_from_text(&text).map(Value::Decimal),
        FieldType::Timestamp => {
            if let Some(nanos) = timestamp_text_to_nanos(&text) {
                Ok(Value::Timestamp(Timestamp::from_nanos(nanos)))
            } else {
                text.parse::<i64>()
                    .map(|nanos| Value::Timestamp(Timestamp::from_nanos(nanos)))
                    .map_err(|_| NetError::Pg {
                        message: format!("invalid timestamp COPY field: {text}"),
                    })
            }
        }
        FieldType::String => Ok(Value::String(text)),
        FieldType::Bytes => Ok(Value::Bytes(text.into_bytes())),
        FieldType::RecordId | FieldType::Vector => Ok(Value::String(text)),
    }
}

/// Resolves a COPY field's null marker, considering CSV's quoted-empty rule.
fn copy_field_text(bytes: &[u8], null: &str, quoted: bool) -> Option<String> {
    let text = String::from_utf8_lossy(bytes).into_owned();
    if text == null && (!null.is_empty() || !quoted) {
        None
    } else {
        Some(text)
    }
}

/// Parses PostgreSQL TEXT-format COPY payloads (backslash escapes included).
fn copy_parse_text(input: &[u8], options: &CopyOptions) -> Result<Vec<Vec<Option<String>>>> {
    let delimiter = options
        .delimiter
        .as_bytes()
        .first()
        .copied()
        .unwrap_or(b'\t');
    let mut rows = Vec::new();
    for line in input.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut fields = Vec::new();
        let mut current = Vec::with_capacity(line.len());
        let mut index = 0;
        while index < line.len() {
            if line[index] == b'\\' && index + 1 < line.len() {
                match line[index + 1] {
                    b't' => current.push(b'\t'),
                    b'n' => current.push(b'\n'),
                    b'r' => current.push(b'\r'),
                    b'b' => current.push(0x08),
                    b'f' => current.push(0x0c),
                    b'v' => current.push(0x0b),
                    other => {
                        current.push(b'\\');
                        current.push(other);
                    }
                }
                index += 2;
            } else if line[index] == delimiter {
                fields.push(copy_field_text(&current, &options.null, false));
                current.clear();
                index += 1;
            } else {
                current.push(line[index]);
                index += 1;
            }
        }
        fields.push(copy_field_text(&current, &options.null, false));
        rows.push(fields);
    }
    Ok(rows)
}

/// Parses RFC 4180 CSV COPY payloads, including quoted delimiters/newlines.
fn copy_parse_csv(input: &[u8], options: &CopyOptions) -> Result<Vec<Vec<Option<String>>>> {
    let delimiter = options
        .delimiter
        .as_bytes()
        .first()
        .copied()
        .unwrap_or(b',');
    let quote = options.quote.as_bytes().first().copied().unwrap_or(b'"');
    let escape = options.escape.as_bytes().first().copied().unwrap_or(quote);
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = Vec::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut index = 0;
    while index < input.len() {
        let byte = input[index];
        if in_quotes {
            if byte == escape && input.get(index + 1) == Some(&quote) {
                field.push(quote);
                index += 2;
                continue;
            }
            if byte == quote {
                in_quotes = false;
                index += 1;
                continue;
            }
            field.push(byte);
            index += 1;
            continue;
        }
        if byte == quote && field.is_empty() {
            quoted = true;
            in_quotes = true;
            index += 1;
        } else if byte == delimiter {
            row.push(copy_field_text(&field, &options.null, quoted));
            field.clear();
            quoted = false;
            index += 1;
        } else if byte == b'\n' || byte == b'\r' {
            if byte == b'\r' && input.get(index + 1) == Some(&b'\n') {
                index += 1;
            }
            row.push(copy_field_text(&field, &options.null, quoted));
            field.clear();
            quoted = false;
            rows.push(std::mem::take(&mut row));
            index += 1;
        } else {
            field.push(byte);
            index += 1;
        }
    }
    if in_quotes {
        return Err(NetError::Pg {
            message: "unterminated quoted CSV field in COPY data".into(),
        });
    }
    if !field.is_empty() || !row.is_empty() || quoted {
        row.push(copy_field_text(&field, &options.null, quoted));
        rows.push(row);
    }
    Ok(rows)
}

/// Escapes a value for PostgreSQL TEXT COPY output.
fn copy_text_output(value: &Value, null: &str) -> String {
    if matches!(value, Value::Null) {
        return null.to_owned();
    }
    let text = value_to_text(value);
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

/// Escapes a value for RFC 4180 CSV COPY output.
fn copy_csv_output(value: &Value, options: &CopyOptions) -> String {
    if matches!(value, Value::Null) {
        return options.null.clone();
    }
    let text = value_to_text(value);
    let quote = options.quote.as_bytes().first().copied().unwrap_or(b'"') as char;
    let escape = options.escape.as_bytes().first().copied().unwrap_or(b'"') as char;
    let delimiter = options
        .delimiter
        .as_bytes()
        .first()
        .copied()
        .unwrap_or(b',') as char;
    let needs_quotes = text.contains(delimiter)
        || text.contains(quote)
        || text.contains('\n')
        || text.contains('\r');
    if !needs_quotes {
        return text;
    }
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        if character == quote {
            out.push(escape);
        }
        out.push(character);
    }
    out.push(quote);
    out
}

/// Runs `COPY FROM STDIN`: receives `CopyData` frames, parses TEXT/CSV rows,
/// inserts them in one MVCC transaction, and rolls back on any failure.
fn copy_in(
    stream: &mut TcpStream,
    spec: &CopySpec,
    db: &Takyonic,
    session: &mut PgSession,
) -> Result<()> {
    let meta = db.engine().catalog().require(&spec.table)?;
    let columns = if spec.columns.is_empty() {
        meta.fields
            .iter()
            .map(|field| field.name.clone())
            .collect::<Vec<_>>()
    } else {
        spec.columns.clone()
    };
    if columns.is_empty() {
        return Err(NetError::Pg {
            message: "COPY target has no columns".into(),
        });
    }
    let field_types = columns
        .iter()
        .map(|name| {
            meta.fields
                .iter()
                .find(|field| field.name.eq_ignore_ascii_case(name))
                .map(|field| field.field_type)
                .ok_or_else(|| NetError::Pg {
                    message: format!("column {name} does not exist in table {}", spec.table),
                })
        })
        .collect::<Result<Vec<_>>>()?;

    let mut copy_in = vec![0_u8]; // overall format: 0 = text
    put_i16(&mut copy_in, columns.len() as i16);
    for _ in &columns {
        put_i16(&mut copy_in, 0);
    }
    stream.write_all(&message(b'G', &copy_in))?;
    stream.flush()?;

    let mut payload = Vec::new();
    let mut copy_failed = None;
    loop {
        let (tag, body) = read_frontend_message(stream)?;
        match tag {
            b'd' => {
                if payload.len().saturating_add(body.len()) > MAX_PG_MESSAGE_BYTES {
                    stream.write_all(&error_response_with_code(
                        "57014",
                        "COPY data exceeds the maximum message size",
                    ))?;
                    stream.write_all(&ready_for(session))?;
                    stream.flush()?;
                    return Ok(());
                }
                payload.extend_from_slice(&body);
            }
            b'c' => break,
            b'f' => {
                copy_failed = Some(
                    String::from_utf8_lossy(&body)
                        .trim_end_matches('\0')
                        .to_owned(),
                );
                break;
            }
            other => {
                return Err(NetError::Pg {
                    message: format!("unexpected frontend tag {other} during COPY FROM STDIN"),
                });
            }
        }
    }
    if let Some(reason) = copy_failed {
        stream.write_all(&error_response_with_code(
            "57014",
            &format!("COPY from stdin failed: {reason}"),
        ))?;
        stream.write_all(&ready_for(session))?;
        stream.flush()?;
        return Ok(());
    }

    let parsed = if spec.options.format == CopyFormat::Csv {
        copy_parse_csv(&payload, &spec.options)?
    } else {
        copy_parse_text(&payload, &spec.options)?
    };
    let mut typed_rows = Vec::with_capacity(parsed.len());
    for (line_number, fields) in parsed.into_iter().enumerate() {
        if spec.options.header && line_number == 0 {
            continue; // optionally validate the header names, then skip
        }
        if fields.len() != columns.len() {
            stream.write_all(&error_response_with_code(
                "22P02",
                &format!(
                    "COPY row {} has {} fields, expected {}",
                    line_number + 1,
                    fields.len(),
                    columns.len()
                ),
            ))?;
            stream.write_all(&ready_for(session))?;
            stream.flush()?;
            return Ok(());
        }
        let mut values = Vec::with_capacity(fields.len());
        for (text, field_type) in fields.into_iter().zip(field_types.iter().copied()) {
            match copy_field_value(text, field_type) {
                Ok(value) => values.push(value),
                Err(error) => {
                    stream.write_all(&error_response_for(&error))?;
                    stream.write_all(&ready_for(session))?;
                    stream.flush()?;
                    return Ok(());
                }
            }
        }
        typed_rows.push(values);
    }

    let had_transaction = session.transaction.is_some();
    let mut tx = session
        .transaction
        .take()
        .unwrap_or_else(|| db.engine().storage().begin_read_write());
    let placeholders = (1..=columns.len())
        .map(|index| format!("${index}"))
        .collect::<Vec<_>>()
        .join(", ");
    let insert_sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        spec.table,
        columns.join(", "),
        placeholders
    );
    let mut inserted = 0_u64;
    let mut failure = None;
    for values in &typed_rows {
        if let Err(error) = db
            .engine()
            .execute_with_transaction(&insert_sql, values, &mut tx)
        {
            failure = Some(error);
            break;
        }
        inserted += 1;
    }
    if let Some(error) = failure {
        if had_transaction {
            session.transaction = Some(tx);
            session.transaction_failed = true;
        } // else: dropping the implicit transaction rolls back all rows atomically
        stream.write_all(&error_response_for(&NetError::Query(error)))?;
        stream.write_all(&ready_for(session))?;
        stream.flush()?;
        return Ok(());
    }
    if had_transaction {
        session.transaction = Some(tx);
    } else {
        tx.commit()
            .map_err(|error| NetError::Query(QueryError::from(error)))?;
    }
    stream.write_all(&command_complete_tag(&format!("COPY {inserted}")))?;
    stream.write_all(&ready_for(session))?;
    stream.flush()?;
    Ok(())
}

/// Runs `COPY TO STDOUT`: streams `CopyData` frames and finishes with
/// `CopyDone`, `CommandComplete` and `ReadyForQuery`.
fn copy_out(
    stream: &mut TcpStream,
    spec: &CopySpec,
    db: &Takyonic,
    session: &mut PgSession,
) -> Result<()> {
    let sql = match (&spec.query, spec.columns.is_empty()) {
        (Some(query), _) => query.clone(),
        (None, true) => format!("SELECT * FROM {}", spec.table),
        (None, false) => format!("SELECT {} FROM {}", spec.columns.join(", "), spec.table),
    };
    // COPY TO must observe the same MVCC snapshot as other statements in an
    // open BEGIN block. A fresh auto-commit read would hide uncommitted writes.
    let result = match session.transaction.as_mut() {
        Some(tx) => db.engine().execute_with_transaction(&sql, &[], tx),
        None => db.engine().execute_with_params(&sql, &[]),
    }?;
    let (columns, rows) = match result {
        QueryResult::Rows { columns, rows } => (columns, rows),
        other => {
            return Err(NetError::Pg {
                message: format!("COPY TO source did not produce rows: {other:?}"),
            });
        }
    };
    let mut copy_out = vec![0_u8]; // overall format: 0 = text
    put_i16(&mut copy_out, columns.len() as i16);
    for _ in &columns {
        put_i16(&mut copy_out, 0);
    }
    stream.write_all(&message(b'H', &copy_out))?;

    let delimiter = spec
        .options
        .delimiter
        .as_bytes()
        .first()
        .copied()
        .unwrap_or(b'\t') as char;
    let mut buffer = Vec::with_capacity(4096);
    let flush_buffer = |buffer: &mut Vec<u8>, stream: &mut TcpStream| -> Result<()> {
        if buffer.is_empty() {
            return Ok(());
        }
        stream.write_all(&message(b'd', buffer))?;
        buffer.clear();
        Ok(())
    };
    if spec.options.header {
        for (index, column) in columns.iter().enumerate() {
            if index > 0 {
                buffer.push(delimiter as u8);
            }
            buffer.extend_from_slice(column.as_bytes());
        }
        buffer.push(b'\n');
    }
    for row in &rows {
        for (index, value) in row.iter().enumerate() {
            if index > 0 {
                buffer.push(delimiter as u8);
            }
            let field = if spec.options.format == CopyFormat::Csv {
                copy_csv_output(value, &spec.options)
            } else {
                copy_text_output(value, &spec.options.null)
            };
            buffer.extend_from_slice(field.as_bytes());
        }
        buffer.push(b'\n');
        if buffer.len() >= 4096 {
            flush_buffer(&mut buffer, stream)?;
        }
    }
    flush_buffer(&mut buffer, stream)?;
    stream.write_all(&message(b'c', &[]))?;
    stream.write_all(&command_complete_tag(&format!("COPY {}", rows.len())))?;
    stream.write_all(&ready_for(session))?;
    stream.flush()?;
    Ok(())
}

/// Dispatches a parsed COPY statement, writing the full wire exchange.
fn handle_copy(
    stream: &mut TcpStream,
    sql: &str,
    db: &Takyonic,
    session: &mut PgSession,
) -> Result<bool> {
    // Simple Query may contain several semicolon-delimited statements, so only
    // intercept a single statement that actually begins with COPY.
    let leading = sql.trim_start();
    if !leading
        .get(..4)
        .is_some_and(|word| word.eq_ignore_ascii_case("COPY"))
    {
        return Ok(false);
    }
    let spec = match takyonic_query::parse_copy_statement(sql) {
        Ok(Some(spec)) => spec,
        Ok(None) => return Ok(false),
        Err(error) => {
            stream.write_all(&error_response_for(&NetError::Query(error)))?;
            stream.write_all(&ready_for(session))?;
            stream.flush()?;
            return Ok(true);
        }
    };
    if session.transaction_failed && session.transaction.is_some() {
        stream.write_all(&error_response_for(&NetError::InFailedTransaction))?;
        stream.write_all(&ready_for(session))?;
        stream.flush()?;
        return Ok(true);
    }
    if spec.direction == CopyDirection::FromStdin
        && session.transaction.is_some()
        && session.read_only
    {
        session.transaction_failed = true;
        stream.write_all(&error_response_with_code(
            "25006",
            "cannot execute COPY FROM STDIN in a read-only transaction",
        ))?;
        stream.write_all(&ready_for(session))?;
        stream.flush()?;
        return Ok(true);
    }
    match spec.direction {
        CopyDirection::FromStdin => copy_in(stream, &spec, db, session).map(|()| true),
        CopyDirection::ToStdout => copy_out(stream, &spec, db, session).map(|()| true),
    }
}

fn serve(
    mut stream: TcpStream,
    db: Takyonic,
    shutdown: Arc<AtomicBool>,
    timeout: Duration,
    auth_config: AuthConfig,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    match startup(&mut stream, &db, &auth_config) {
        Ok(_) => {}
        Err(StartupError::InvalidPassword(user)) => {
            let _ = stream.write_all(&error_response_with_code(
                "28P01",
                &format!("password authentication failed for user \"{user}\""),
            ));
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        Err(StartupError::Protocol(error)) => {
            let _ = stream.write_all(&error_response(&format!("startup failed: {error}")));
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
    let mut session = PgSession::default();
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let tag = match read_exact(&mut stream, 1) {
            Ok(bytes) => bytes[0],
            Err(_) => break,
        };
        let len = match read_exact(&mut stream, 4).and_then(|bytes| get_i32(&bytes)) {
            Ok(len) if len >= 4 => (len as usize).saturating_sub(4),
            _ => break,
        };
        if len > MAX_PG_MESSAGE_BYTES {
            let _ = stream.write_all(&error_response("frontend message too long"));
            break;
        }
        let body = match read_exact(&mut stream, len) {
            Ok(body) => body,
            Err(_) => break,
        };
        if session.failed && tag != b'S' && tag != b'X' {
            continue; // strict pipelined recovery: ignore until Sync
        }
        if tag == b'X' {
            break;
        }
        if tag == b'S' {
            session.failed = false;
        }
        if tag == b'Q' {
            // COPY uses its own frontend message stream (CopyData/CopyDone/
            // CopyFail), so it must be handled at the socket level rather
            // than by the framed one-request/one-reply decoder.
            let sql = String::from_utf8_lossy(&body[..body.len().saturating_sub(1)]).into_owned();
            match handle_copy(&mut stream, &sql, &db, &mut session) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    if fail(&mut stream, &mut session, &error).is_err() {
                        break;
                    }
                    let _ = stream.write_all(&ready_for(&session));
                    continue;
                }
            }
        }
        let outcome: Result<()> = match decode_frontend_message(tag, &body, &db, &mut session) {
            Ok(reply) => stream.write_all(&reply).map_err(NetError::from),
            Err(error) => fail(&mut stream, &mut session, &error),
        };
        if tag == b'S' || tag == b'H' {
            if outcome
                .and_then(|()| stream.flush().map_err(NetError::from))
                .is_err()
            {
                break;
            }
        } else if outcome.is_err() {
            break;
        }
    }
    // A client that disconnects (or a server shutdown) mid-transaction must
    // discard its buffered writes and release the pinned MVCC snapshot.
    let _ = rollback_session(&mut session);
    let _ = stream.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_framing_and_row_description() {
        let frame = message(b'Z', b"I");
        assert_eq!(frame[0], b'Z');
        assert_eq!(get_i32(&frame[1..5]).expect("length"), 5);
        let description = row_description(&["id".to_owned()]);
        assert_eq!(description[0], b'T');
        assert!(description.windows(3).any(|window| window == b"id\0"));
        let row = data_row(&[Value::Null, Value::Int64(7)]);
        assert_eq!(row[0], b'D');
        assert_eq!(value_to_text(&Value::Int64(9)), "9");
    }

    #[test]
    fn positional_parameter_scanning() {
        assert_eq!(
            max_parameter("SELECT $1, $2 WHERE id = $3").expect("scan"),
            3
        );
        assert_eq!(max_parameter("SELECT '$1'").expect("scan"), 0);
        assert!(max_parameter("SELECT $0").is_err());
        assert!(max_parameter("SELECT $").is_err());
    }

    #[test]
    fn oid_text_and_binary_round_trips() -> Result<()> {
        let values = [
            Value::Bool(true),
            Value::Int64(42),
            Value::Float64(1.5),
            Value::String("abc".to_owned()),
            Value::Bytes(vec![1, 2, 3]),
            Value::Decimal(decimal_from_text("12.34")?),
        ];
        for value in values {
            let oid = value_oid(&value);
            let text = value_to_text(&value);
            assert_eq!(text_to_value(text.as_bytes(), oid)?, value);
            let binary = value_to_binary(&value, oid)?;
            assert_eq!(decode_param(&binary, oid, 1)?, value);
        }
        assert_eq!(decode_param(b"7", 0, 0)?, Value::Int64(7));
        assert_eq!(
            decode_param(b"hello", 0, 0)?,
            Value::String("hello".to_owned())
        );
        Ok(())
    }

    #[test]
    fn timestamp_text_parameters_follow_postgres_format() -> Result<()> {
        assert_eq!(timestamp_text_to_nanos("1970-01-01 00:00:00"), Some(0));
        assert_eq!(
            timestamp_text_to_nanos("2000-01-01T00:00:00Z"),
            Some(PG_EPOCH_NANOS)
        );
        assert_eq!(
            timestamp_text_to_nanos("2000-01-01T00:00:00.123456+01:00"),
            Some(PG_EPOCH_NANOS + 123_456_000 - 3_600_000_000_000)
        );
        assert_eq!(
            timestamp_text_to_nanos("2024-02-29T00:00:00.9"),
            Some(1_709_164_800_000_000_000 + 900_000_000)
        );
        assert_eq!(timestamp_text_to_nanos("12345"), Some(12_345)); // legacy raw nanos
        for invalid in [
            "not-a-date",
            "2026-13-01T00:00:00",
            "2026-02-30T00:00:00",
            "2026-01-01T25:00:00",
            "2026-01-01",
            "2026-01-01T00:00:00+99:00",
        ] {
            assert_eq!(
                timestamp_text_to_nanos(invalid),
                None,
                "accepted invalid timestamp {invalid}"
            );
        }
        assert_eq!(
            decode_param(b"2000-01-01T00:00:00Z", OID_TIMESTAMP, 0)?,
            Value::Timestamp(Timestamp::from_nanos(PG_EPOCH_NANOS))
        );
        Ok(())
    }

    #[test]
    fn format_codes_and_complete_tags() {
        let mut cursor = Cursor::new(&[0, 1, 0, 0]);
        assert_eq!(
            format_for(&read_format_codes(&mut cursor).expect("codes"), 0),
            0
        );
        let suspended = message(b's', b"");
        assert_eq!(suspended[0], b's');
        let complete = command_complete_tag("SELECT 2");
        assert!(complete.windows(9).any(|window| window == b"SELECT 2\0"));
    }
}
