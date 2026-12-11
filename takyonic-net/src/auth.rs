//! Pure-`std` cryptography and SCRAM-SHA-256 SASL primitives.
//!
//! Implements RFC 6234 (SHA-256), RFC 2104 (HMAC), RFC 2898 (PBKDF2), RFC 4648
//! (Base64), and the SCRAM-SHA-256 verifier/handshake maths from RFC 5802 and
//! RFC 7677. No third-party crates and no `unsafe` are used: every operation is
//! expressed with `std` slices, integers, and `Vec<u8>`.

use std::error::Error;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use takyonic_query::{QueryError, QueryResult};

use crate::embedded::Takyonic;
use crate::error::{NetError, Result as NetResult};

/// Length of a SHA-256 digest in bytes.
pub const SHA256_LEN: usize = 32;
/// Length of a SCRAM `SaltedPassword` / key in bytes.
pub const HMAC_SHA256_LEN: usize = 32;
/// Length of the SCRAM salt stored in a verifier (RFC 7677 recommends 16+).
pub const SCRAM_SALT_LEN: usize = 16;
/// Default PBKDF2 iteration count for SCRAM-SHA-256 (RFC 7677).
pub const SCRAM_DEFAULT_ITERATIONS: u32 = 4096;
/// Number of digest bytes used for a SCRAM nonce (24 base64 characters).
pub const SCRAM_NONCE_BYTES: usize = 18;
/// Magic prefix of the persisted verifier encoding.
pub const SCRAM_VERIFIER_MAGIC: &[u8; 8] = b"TKSCRAM1";
/// Length of the persisted verifier encoding.
pub const SCRAM_VERIFIER_LEN: usize = 8 + 4 + SCRAM_SALT_LEN + 2 * SHA256_LEN;

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const SHA256_INIT: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Errors produced by the pure-`std` authentication primitives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    /// A verifier byte string had the wrong length or magic prefix.
    InvalidVerifier,
    /// A PBKDF2 iteration count was zero.
    InvalidIterations,
    /// A Base64 string was malformed.
    InvalidBase64,
    /// A SASL/SCRAM name had invalid `=` escaping.
    InvalidSaslName,
    /// A SCRAM message was missing a required attribute.
    MissingAttribute(&'static str),
    /// A SCRAM attribute was malformed.
    InvalidAttribute,
    /// The offered SASL mechanism was not `SCRAM-SHA-256`.
    UnsupportedMechanism,
    /// A gs2-header was not `n,,` or `y,,`.
    InvalidGs2Header,
    /// The SCRAM nonce did not round-trip the server nonce.
    InvalidNonce,
    /// The client proof did not match the stored verifier.
    InvalidProof,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVerifier => f.write_str("invalid SCRAM verifier encoding"),
            Self::InvalidIterations => f.write_str("PBKDF2 iteration count must be positive"),
            Self::InvalidBase64 => f.write_str("invalid Base64 encoding"),
            Self::InvalidSaslName => f.write_str("invalid SASL name escaping"),
            Self::MissingAttribute(name) => write!(f, "missing SCRAM attribute {name}"),
            Self::InvalidAttribute => f.write_str("malformed SCRAM attribute"),
            Self::UnsupportedMechanism => f.write_str("unsupported SASL mechanism"),
            Self::InvalidGs2Header => f.write_str("invalid SCRAM gs2-header"),
            Self::InvalidNonce => f.write_str("SCRAM nonce mismatch"),
            Self::InvalidProof => f.write_str("invalid SCRAM client proof"),
        }
    }
}

impl Error for AuthError {}

/// Computes the RFC 6234 SHA-256 digest of `input`.
pub fn sha256(input: &[u8]) -> [u8; SHA256_LEN] {
    let mut state = SHA256_INIT;
    let mut full = input.chunks_exact(64);
    for block in &mut full {
        let mut words = [0u8; 64];
        words.copy_from_slice(block);
        sha256_compress(&mut state, &words);
    }
    let mut tail = Vec::with_capacity(128);
    tail.extend_from_slice(full.remainder());
    tail.push(0x80);
    while tail.len() % 64 != 56 {
        tail.push(0);
    }
    tail.extend_from_slice(&(input.len() as u64).wrapping_mul(8).to_be_bytes());
    for block in tail.chunks_exact(64) {
        let mut words = [0u8; 64];
        words.copy_from_slice(block);
        sha256_compress(&mut state, &words);
    }
    let mut out = [0u8; SHA256_LEN];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, slot) in w[..16].iter_mut().enumerate() {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&block[i * 4..i * 4 + 4]);
        *slot = u32::from_be_bytes(bytes);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let (mut a, mut b, mut c, mut d) = (state[0], state[1], state[2], state[3]);
    let (mut e, mut f, mut g, mut h) = (state[4], state[5], state[6], state[7]);
    for (i, word) in w.iter().enumerate() {
        let big_sigma1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choose = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(big_sigma1)
            .wrapping_add(choose)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(*word);
        let big_sigma0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = big_sigma0.wrapping_add(majority);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the RFC 2104 HMAC-SHA-256 of `data` under `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; HMAC_SHA256_LEN] {
    let short_key = if key.len() > 64 {
        sha256(key)
    } else {
        [0u8; SHA256_LEN]
    };
    let key_bytes: &[u8] = if key.len() > 64 { &short_key } else { key };
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for (i, byte) in key_bytes.iter().enumerate() {
        ipad[i] ^= *byte;
        opad[i] ^= *byte;
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(data);
    let inner_digest = sha256(&inner);
    let mut outer = Vec::with_capacity(64 + SHA256_LEN);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_digest);
    sha256(&outer)
}

/// Computes RFC 2898 PBKDF2-HMAC-SHA-256 with one 32-byte block.
///
/// `iterations` must be positive; RFC 7677 uses 4096 by default.
pub fn pbkdf2_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
) -> Result<[u8; HMAC_SHA256_LEN], AuthError> {
    if iterations == 0 {
        return Err(AuthError::InvalidIterations);
    }
    let mut block = Vec::with_capacity(salt.len() + 4);
    block.extend_from_slice(salt);
    block.extend_from_slice(&1u32.to_be_bytes());
    let mut result = hmac_sha256(password, &block);
    let mut previous = result;
    for _ in 1..iterations {
        previous = hmac_sha256(password, &previous);
        for (out, byte) in result.iter_mut().zip(previous.iter()) {
            *out ^= *byte;
        }
    }
    Ok(result)
}

/// Constant-time equality: length difference and every byte feed one XOR accumulator.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut accumulator = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().min(b.len()) {
        accumulator |= a[i] ^ b[i];
    }
    let longer = if a.len() > b.len() { a } else { b };
    let common = a.len().min(b.len());
    for byte in &longer[common..] {
        accumulator |= *byte;
    }
    accumulator == 0
}

/// Encodes bytes as RFC 4648 Base64 (with standard alphabet and `=` padding).
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(BASE64_ALPHABET[(b0 >> 2) as usize] as char);
        out.push(BASE64_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            BASE64_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            BASE64_ALPHABET[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decodes RFC 4648 Base64; rejects invalid characters and padding.
pub fn base64_decode(input: &[u8]) -> Result<Vec<u8>, AuthError> {
    if input.len() % 4 != 0 {
        return Err(AuthError::InvalidBase64);
    }
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    for (group_index, chunk) in input.chunks(4).enumerate() {
        let last = group_index + 1 == input.len() / 4;
        let mut values = [0u8; 4];
        let mut padding_start = 4;
        for (i, byte) in chunk.iter().enumerate() {
            if *byte == b'=' {
                if !last || i < 2 {
                    return Err(AuthError::InvalidBase64);
                }
                if i < padding_start {
                    padding_start = i;
                }
                values[i] = 0;
            } else {
                if i > padding_start
                    || !byte.is_ascii_alphanumeric() && *byte != b'+' && *byte != b'/'
                {
                    return Err(AuthError::InvalidBase64);
                }
                let value = BASE64_ALPHABET.iter().position(|c| c == byte);
                values[i] = u8::try_from(value.ok_or(AuthError::InvalidBase64)?)
                    .map_err(|_| AuthError::InvalidBase64)?;
            }
        }
        if padding_start == 1 {
            return Err(AuthError::InvalidBase64);
        }
        out.push((values[0] << 2) | (values[1] >> 4));
        if padding_start > 2 {
            out.push((values[1] << 4) | (values[2] >> 2));
        }
        if padding_start > 3 {
            out.push((values[2] << 6) | values[3]);
        }
    }
    Ok(out)
}

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Generates an unpredictable printable SCRAM nonce.
///
/// Entropy is mixed from `/dev/urandom` when readable on Unix, two fresh
/// `RandomState` hashers, wall-clock and monotonic time, the thread ID, and an
/// atomic counter. All material is folded through SHA-256; no OS FFI or
/// `unsafe` is used on any platform.
pub fn generate_nonce() -> String {
    let counter = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let wall_clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let monotonic = format!("{:?}", Instant::now()).into_bytes();
    let thread_id = format!("{:?}", std::thread::current().id()).into_bytes();
    let mut material = Vec::with_capacity(192);
    material.extend_from_slice(&counter.to_le_bytes());
    material.extend_from_slice(&wall_clock.to_le_bytes());
    material.extend_from_slice(&monotonic);
    material.extend_from_slice(&thread_id);
    for _ in 0..2 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        counter.hash(&mut hasher);
        wall_clock.hash(&mut hasher);
        thread_id.hash(&mut hasher);
        material.extend_from_slice(&hasher.finish().to_le_bytes());
    }
    #[cfg(unix)]
    if let Ok(mut urandom) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let mut bytes = [0u8; 32];
        if urandom.read_exact(&mut bytes).is_ok() {
            material.extend_from_slice(&bytes);
        }
    }
    let digest = sha256(&material);
    base64_encode(&digest[..SCRAM_NONCE_BYTES])
}

/// Escapes a SCRAM name (`=` → `=3D`, `,` → `=2C`).
pub fn sasl_name_escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        match ch {
            '=' => out.push_str("=3D"),
            ',' => out.push_str("=2C"),
            _ => out.push(ch),
        }
    }
    out
}

/// Reverses SCRAM name escaping; rejects unknown or truncated `=` escapes.
pub fn sasl_name_unescape(raw: &str) -> Result<String, AuthError> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '=' {
            out.push(ch);
            continue;
        }
        let next = chars.next().ok_or(AuthError::InvalidSaslName)?;
        let after = chars.next().ok_or(AuthError::InvalidSaslName)?;
        match (next, after) {
            ('3', 'D') => out.push('='),
            ('2', 'C') => out.push(','),
            _ => return Err(AuthError::InvalidSaslName),
        }
    }
    Ok(out)
}

/// Splits a SCRAM attribute list into `(key, value)` pairs in wire order.
pub fn parse_scram_attributes(input: &[u8]) -> Result<Vec<(String, String)>, AuthError> {
    let text = std::str::from_utf8(input).map_err(|_| AuthError::InvalidAttribute)?;
    let mut attributes = Vec::new();
    for field in text.split(',') {
        let (key, value) = field.split_once('=').ok_or(AuthError::InvalidAttribute)?;
        if key.len() != 1 {
            return Err(AuthError::InvalidAttribute);
        }
        attributes.push((key.to_owned(), value.to_owned()));
    }
    Ok(attributes)
}

/// Finds a SCRAM attribute by its single-character key.
pub fn scram_attribute(attributes: &[(String, String)], key: char) -> Option<&str> {
    let needle = key.to_string();
    attributes
        .iter()
        .find(|(name, _)| name == &needle)
        .map(|(_, value)| value.as_str())
}

/// Validates and strips a SCRAM gs2-header, returning the bare first message.
pub fn strip_gs2_header(payload: &[u8]) -> Result<&[u8], AuthError> {
    if payload.starts_with(b"n,,") || payload.starts_with(b"y,,") {
        Ok(&payload[3..])
    } else {
        Err(AuthError::InvalidGs2Header)
    }
}

/// XORs two equal-length 32-byte values (used for `ClientProof` recovery).
pub fn xor32(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (slot, (left, right)) in out.iter_mut().zip(a.iter().zip(b.iter())) {
        *slot = left ^ right;
    }
    out
}

/// A persisted SCRAM-SHA-256 verifier; never stores a plaintext password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScramVerifier {
    /// Base64-decoded 16-byte salt sent in `AuthenticationSASLContinue`.
    pub salt: [u8; SCRAM_SALT_LEN],
    /// PBKDF2 iteration count (`SCRAM_DEFAULT_ITERATIONS` for new users).
    pub iterations: u32,
    /// `SHA256(ClientKey)`, used to verify the client proof.
    pub stored_key: [u8; SHA256_LEN],
    /// `HMAC(SaltedPassword, "Server Key")`, used for the server signature.
    pub server_key: [u8; SHA256_LEN],
}

impl ScramVerifier {
    /// Derives a verifier from a plaintext password and salt.
    pub fn new(
        password: &[u8],
        salt: [u8; SCRAM_SALT_LEN],
        iterations: u32,
    ) -> Result<Self, AuthError> {
        let salted_password = pbkdf2_sha256(password, &salt, iterations)?;
        let client_key = hmac_sha256(&salted_password, b"Client Key");
        Ok(Self {
            salt,
            iterations,
            stored_key: sha256(&client_key),
            server_key: hmac_sha256(&salted_password, b"Server Key"),
        })
    }

    /// Encodes the verifier for storage under `_sys/auth/users/{username}`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SCRAM_VERIFIER_LEN);
        out.extend_from_slice(SCRAM_VERIFIER_MAGIC);
        out.extend_from_slice(&self.iterations.to_be_bytes());
        out.extend_from_slice(&self.salt);
        out.extend_from_slice(&self.stored_key);
        out.extend_from_slice(&self.server_key);
        out
    }

    /// Decodes a verifier stored by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AuthError> {
        if bytes.len() != SCRAM_VERIFIER_LEN || !bytes.starts_with(SCRAM_VERIFIER_MAGIC) {
            return Err(AuthError::InvalidVerifier);
        }
        let mut cursor = SCRAM_VERIFIER_MAGIC.len();
        let mut iterations_bytes = [0u8; 4];
        iterations_bytes.copy_from_slice(&bytes[cursor..cursor + 4]);
        cursor += 4;
        let iterations = u32::from_be_bytes(iterations_bytes);
        if iterations == 0 {
            return Err(AuthError::InvalidVerifier);
        }
        let mut salt = [0u8; SCRAM_SALT_LEN];
        salt.copy_from_slice(&bytes[cursor..cursor + SCRAM_SALT_LEN]);
        cursor += SCRAM_SALT_LEN;
        let mut stored_key = [0u8; SHA256_LEN];
        stored_key.copy_from_slice(&bytes[cursor..cursor + SHA256_LEN]);
        cursor += SHA256_LEN;
        let mut server_key = [0u8; SHA256_LEN];
        server_key.copy_from_slice(&bytes[cursor..cursor + SHA256_LEN]);
        Ok(Self {
            salt,
            iterations,
            stored_key,
            server_key,
        })
    }

    /// Verifies a 32-byte `ClientProof` and returns the `ServerSignature`.
    ///
    /// The proof is XORed with `HMAC(StoredKey, AuthMessage)` to recover the
    /// client key; hashing it must equal the stored key in constant time.
    pub fn verify_proof(
        &self,
        auth_message: &[u8],
        proof: &[u8; SHA256_LEN],
    ) -> Result<[u8; SHA256_LEN], AuthError> {
        let client_signature = hmac_sha256(&self.stored_key, auth_message);
        let recovered_key = xor32(proof, &client_signature);
        if !ct_eq(&sha256(&recovered_key), &self.stored_key) {
            return Err(AuthError::InvalidProof);
        }
        Ok(hmac_sha256(&self.server_key, auth_message))
    }

    /// Computes the client proof for a SCRAM `AuthMessage` (also used in tests).
    pub fn client_proof(&self, auth_message: &[u8], salted_password: &[u8]) -> [u8; SHA256_LEN] {
        let client_key = hmac_sha256(salted_password, b"Client Key");
        let client_signature = hmac_sha256(&self.stored_key, auth_message);
        xor32(&client_key, &client_signature)
    }
}

/// Storage key prefix for persisted SCRAM verifiers.
pub const AUTH_USER_KEY_PREFIX: &[u8] = b"_sys/auth/users/";

/// Returns the storage key for a user's verifier.
pub fn user_key(username: &str) -> Vec<u8> {
    let mut key = AUTH_USER_KEY_PREFIX.to_vec();
    // Usernames are case-insensitive, matching the catalog's normalize_name.
    key.extend_from_slice(username.to_ascii_lowercase().as_bytes());
    key
}

/// Loads a persisted verifier for `username`, if one exists.
pub fn load_verifier(db: &Takyonic, username: &str) -> NetResult<Option<ScramVerifier>> {
    let key = user_key(username);
    let tx = db.engine().storage().begin_read_only();
    let bytes = tx
        .get(&key)
        .map_err(|error| NetError::Query(QueryError::from(error)))?;
    match bytes {
        Some(bytes) => ScramVerifier::from_bytes(&bytes)
            .map(Some)
            .map_err(|error| NetError::Pg {
                message: format!("stored verifier for {username} is invalid: {error}"),
            }),
        None => Ok(None),
    }
}

/// Derives and stores a verifier for `username`; the plaintext is never persisted.
pub fn store_password(db: &Takyonic, username: &str, password: &str) -> NetResult<()> {
    if username.is_empty() {
        return Err(NetError::Pg {
            message: "user name must not be empty".into(),
        });
    }
    let nonce = generate_nonce();
    let decoded = base64_decode(nonce.as_bytes()).map_err(|error| NetError::Pg {
        message: format!("nonce generation failed: {error}"),
    })?;
    let mut salt = [0u8; SCRAM_SALT_LEN];
    let len = salt.len().min(decoded.len());
    salt[..len].copy_from_slice(&decoded[..len]);
    let verifier = ScramVerifier::new(password.as_bytes(), salt, SCRAM_DEFAULT_ITERATIONS)
        .map_err(|error| NetError::Pg {
            message: format!("verifier derivation failed: {error}"),
        })?;
    let mut tx = db.engine().storage().begin_read_write();
    tx.put(user_key(username), verifier.to_bytes())
        .map_err(|error| NetError::Query(QueryError::from(error)))?;
    tx.commit()
        .map_err(|error| NetError::Query(QueryError::from(error)))?;
    Ok(())
}

/// Parses `CREATE|ALTER USER|ROLE name WITH PASSWORD 'secret'`.
///
/// Returns `(is_create, username, plaintext_password)` or `None` when the SQL
/// is not a user-management statement. The password literal accepts doubled
/// quotes and backslash-escaped quotes, like PostgreSQL string literals.
pub fn parse_user_management(sql: &str) -> Option<(bool, String, String)> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    let mut tokens = trimmed.split_whitespace();
    let create = match tokens.next()? {
        word if word.eq_ignore_ascii_case("CREATE") => true,
        word if word.eq_ignore_ascii_case("ALTER") => false,
        _ => return None,
    };
    let kind = tokens.next()?;
    if !kind.eq_ignore_ascii_case("USER") && !kind.eq_ignore_ascii_case("ROLE") {
        return None;
    }
    let username = tokens.next()?.trim_matches('"').to_owned();
    if username.is_empty() {
        return None;
    }
    if !tokens.next()?.eq_ignore_ascii_case("WITH") {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    let position = upper.find("PASSWORD")?;
    if !upper[..position].contains("WITH") {
        return None;
    }
    let tail = trimmed[position + "PASSWORD".len()..].trim();
    let password = parse_string_literal(tail)?;
    Some((create, username, password))
}

fn parse_string_literal(tail: &str) -> Option<String> {
    let bytes = tail.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return None;
    }
    let mut value = String::new();
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' if bytes.get(index + 1) == Some(&b'\'') => {
                value.push('\'');
                index += 2;
            }
            b'\'' => {
                if !tail[index + 1..].trim().is_empty() {
                    return None;
                }
                return Some(value);
            }
            b'\\' if bytes.get(index + 1) == Some(&b'\'') => {
                value.push('\'');
                index += 2;
            }
            _ => {
                let ch = tail[index..].chars().next()?;
                value.push(ch);
                index += ch.len_utf8();
            }
        }
    }
    None
}

/// Executes user-management SQL, returning `None` for other statements.
///
/// Both `takyonic-net`'s embedded API and the pgwire session call this so
/// `CREATE USER` / `ALTER USER` work over every access path.
pub fn maybe_execute_user_management(db: &Takyonic, sql: &str) -> NetResult<Option<QueryResult>> {
    let Some((create, username, password)) = parse_user_management(sql) else {
        return Ok(None);
    };
    store_password(db, &username, &password)?;
    let verb = if create { "CREATE" } else { "ALTER" };
    Ok(Some(QueryResult::Message(format!(
        "{verb} USER {username}"
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }

    #[test]
    fn sha256_rfc6234_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // RFC 6234 multi-block example: 1,000,000 x 'a'.
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha256(&million)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
        let key = [0x0bu8; 20];
        assert_eq!(
            hex(&hmac_sha256(&key, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let long_key = vec![b';'; 200];
        assert_eq!(
            hex(&hmac_sha256(&long_key, b"what do ya want for nothing?")),
            "60f12cb275c4a8586b25e0c4f0aac925c8e671ed573d743fc166ab4197decb0f"
        );
    }

    #[test]
    fn pbkdf2_sha256_vectors() {
        let expected = [
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43",
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a",
        ];
        for (iterations, want) in [(1u32, expected[0]), (2, expected[1]), (4096, expected[2])] {
            let digest = pbkdf2_sha256(b"password", b"salt", iterations).unwrap_or([0; 32]);
            assert_eq!(hex(&digest), want, "iterations={iterations}");
        }
        assert_eq!(
            pbkdf2_sha256(b"password", b"salt", 0),
            Err(AuthError::InvalidIterations)
        );
    }

    #[test]
    fn base64_and_constant_time_equality() {
        let values: &[&[u8]] = &[b"", b"f", b"fo", b"foo", b"foobar", &[0xff, 0x00, 0x7f]];
        for value in values {
            let encoded = base64_encode(value);
            assert_eq!(
                base64_decode(encoded.as_bytes()).unwrap_or_default(),
                *value
            );
        }
        assert_eq!(
            base64_encode(b"W22ZaJ0SNY7soEsUEjb6gQ=="),
            "VzIyWmFKMFNOWTdzb0VzVUVqYjZnUT09"
        );
        assert_eq!(
            base64_decode(b"W22ZaJ0SNY7soEsUEjb6gQ==")
                .unwrap_or_default()
                .len(),
            16
        );
        assert!(base64_decode(b"abc").is_err());
        assert!(base64_decode(b"a=bc").is_err());
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secretx"));
    }

    #[test]
    fn scram_rfc7677_full_handshake() {
        // Official RFC 7677 SCRAM-SHA-256 example ("user" / "pencil").
        let salt = base64_decode(b"W22ZaJ0SNY7soEsUEjb6gQ==").unwrap_or_default();
        let mut salt_bytes = [0u8; SCRAM_SALT_LEN];
        salt_bytes.copy_from_slice(&salt);
        let verifier = ScramVerifier::new(b"pencil", salt_bytes, SCRAM_DEFAULT_ITERATIONS)
            .unwrap_or_else(|_| panic!("valid verifier"));

        let client_first_bare = b"n=user,r=rOprNGfwEbeRWgbNEkqO";
        let server_first = b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        let client_final_without_proof =
            b"c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let mut auth_message = Vec::new();
        auth_message.extend_from_slice(client_first_bare);
        auth_message.push(b',');
        auth_message.extend_from_slice(server_first);
        auth_message.push(b',');
        auth_message.extend_from_slice(client_final_without_proof);

        let salted_password = pbkdf2_sha256(b"pencil", &salt_bytes, 4096).unwrap_or([0; 32]);
        let proof = verifier.client_proof(&auth_message, &salted_password);
        assert_eq!(
            base64_encode(&proof),
            "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        let server_signature = verifier
            .verify_proof(&auth_message, &proof)
            .unwrap_or([0; 32]);
        assert_eq!(
            base64_encode(&server_signature),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );

        // Round-trip the persisted key material; no plaintext password is kept.
        let encoded = verifier.to_bytes();
        assert_eq!(
            ScramVerifier::from_bytes(&encoded).unwrap_or_else(|_| panic!("valid")),
            verifier
        );
        assert!(!String::from_utf8_lossy(&encoded).contains("pencil"));
        assert!(ScramVerifier::from_bytes(&encoded[..31]).is_err());
    }

    #[test]
    fn user_management_sql_parsing() {
        assert_eq!(
            parse_user_management("CREATE USER alice WITH PASSWORD 'secret'"),
            Some((true, "alice".into(), "secret".into()))
        );
        assert_eq!(
            parse_user_management("ALTER ROLE bob WITH PASSWORD 'it''s ok';"),
            Some((false, "bob".into(), "it's ok".into()))
        );
        assert_eq!(
            parse_user_management("create user \"MixCase\" with password 'a b'"),
            Some((true, "MixCase".into(), "a b".into()))
        );
        assert_eq!(parse_user_management("CREATE TABLE t (id INT)"), None);
        assert_eq!(parse_user_management("CREATE USER alice"), None);
        assert_eq!(
            parse_user_management("CREATE USER alice WITH PASSWORD 123"),
            None
        );
    }

    #[test]
    fn sasl_names_attributes_and_nonces() {
        assert_eq!(sasl_name_escape("a,b=c"), "a=2Cb=3Dc");
        assert_eq!(sasl_name_unescape("a=2Cb=3Dc").unwrap_or_default(), "a,b=c");
        assert!(sasl_name_unescape("a=2X").is_err());
        let bare = strip_gs2_header(b"n,,n=user,r=nonce").unwrap_or_default();
        assert_eq!(bare, b"n=user,r=nonce");
        assert_eq!(strip_gs2_header(b"y,,n=user"), Ok(&b"n=user"[..]));
        assert!(strip_gs2_header(b"z,,n=user").is_err());
        let attributes = parse_scram_attributes(b"n=user,r=abc,p=xyz").unwrap_or_default();
        assert_eq!(scram_attribute(&attributes, 'r'), Some("abc"));
        assert_eq!(scram_attribute(&attributes, 'p'), Some("xyz"));
        let nonce = generate_nonce();
        assert_eq!(nonce.len(), 24);
        assert_ne!(nonce, generate_nonce());
        assert!(nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/'));
    }
}
