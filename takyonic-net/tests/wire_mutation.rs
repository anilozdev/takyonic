//! Deterministic mutation coverage for `TKYN` (3,072 cases) and PostgreSQL v3
//! Simple + Extended Query decoders (5,120 cases).

use std::error::Error;
use std::fs;
use takyonic_core::{Mutator, Value};
use takyonic_net::{
    decode_frontend_message, decode_result, decode_rows, decode_sql, decode_value, Frame,
    MessageType, PgSession, Takyonic,
};
use takyonic_query::QueryResult;

fn put_i16(out: &mut Vec<u8>, value: i16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_i32(out: &mut Vec<u8>, value: i32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn cstr(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(text.as_bytes());
    out.push(0);
}

fn result_seed() -> Vec<u8> {
    let result = QueryResult::Rows {
        columns: vec!["id".into(), "age".into()],
        rows: vec![
            vec![Value::String("alice".into()), Value::Int64(30)],
            vec![Value::String("bob".into()), Value::Int64(41)],
        ],
    };
    takyonic_net::encode_result(&result).expect("encode result")
}

fn tkn_seeds() -> Result<Vec<Vec<u8>>, Box<dyn Error>> {
    let mut handshake = Vec::new();
    cstr(&mut handshake, "takyonic-client");
    let mut query = Vec::new();
    cstr(&mut query, "SELECT 1");
    let mut execute = Vec::new();
    cstr(&mut execute, "stmt-1");
    put_i32(&mut execute, 1);
    Ok(vec![
        Frame::encode(MessageType::Handshake, 1, &handshake)?,
        Frame::encode(MessageType::Query, 2, &query)?,
        Frame::encode(MessageType::Execute, 3, &execute)?,
        Frame::encode(MessageType::ResultSet, 4, &result_seed())?,
        Frame::encode(MessageType::Error, 5, b"bad request")?,
        Frame::encode(MessageType::Ping, 6, b"")?,
    ])
}

fn tkn_examine(bytes: &[u8]) {
    if let Ok(frame) = Frame::decode(bytes) {
        let _ = frame.kind;
        let _ = decode_sql(frame.payload);
        let _ = decode_rows(frame.payload);
        let _ = decode_result(frame.payload);
        let mut cursor = 0;
        if !frame.payload.is_empty() {
            let _ = decode_value(frame.payload, &mut cursor);
        }
    }
}

#[test]
fn tkn_frames_survive_3072_mutations() -> Result<(), Box<dyn Error>> {
    let seeds = tkn_seeds()?;
    let mut mutator = Mutator::new(0x544B594E_4652414D);
    for case in 0..3072 {
        let seed = &seeds[case % seeds.len()];
        let bytes = mutator.mutate(seed, case);
        tkn_examine(&bytes);
    }
    Ok(())
}

fn pg_seeds() -> Vec<(u8, Vec<u8>)> {
    let mut parse = Vec::new();
    cstr(&mut parse, "stmt");
    cstr(&mut parse, "SELECT id FROM users WHERE id = $1");
    put_i16(&mut parse, 1);
    put_i32(&mut parse, 25);

    let mut bind = Vec::new();
    cstr(&mut bind, "portal");
    cstr(&mut bind, "stmt");
    put_i16(&mut bind, 1);
    put_i16(&mut bind, 0);
    put_i16(&mut bind, 1);
    put_i32(&mut bind, 5);
    bind.extend_from_slice(b"alice");
    put_i16(&mut bind, 1);
    put_i16(&mut bind, 0);

    let mut describe = Vec::new();
    describe.push(b'S');
    cstr(&mut describe, "stmt");

    let mut execute = Vec::new();
    cstr(&mut execute, "portal");
    put_i32(&mut execute, 10);

    let mut close = Vec::new();
    close.push(b'S');
    cstr(&mut close, "stmt");

    vec![
        (b'Q', b"SELECT 1\0".to_vec()),
        (b'P', parse),
        (b'B', bind),
        (b'D', describe),
        (b'E', execute),
        (b'C', close),
        (b'H', Vec::new()),
        (b'S', Vec::new()),
    ]
}

#[test]
fn pg_frontend_messages_survive_5120_mutations() -> Result<(), Box<dyn Error>> {
    let dir = std::env::temp_dir().join(format!("takyonic-pg-mutation-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let mut db = Takyonic::open(&dir)?;
    db.execute("CREATE TABLE users FLEXIBLE (id STRING, age INT)")?;

    let seeds = pg_seeds();
    let mut mutator = Mutator::new(0x50475F46524F4E54);
    for case in 0..5120 {
        let (tag, seed) = &seeds[case % seeds.len()];
        let bytes = mutator.mutate(seed, case);
        let mut session = PgSession::default();
        let _ = decode_frontend_message(*tag, &bytes, &db, &mut session);
    }
    db.close()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn startup_and_ssl_request_lengths_are_bounded() -> Result<(), Box<dyn Error>> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    use takyonic_net::{PgConfig, PgServer};

    let dir = std::env::temp_dir().join(format!(
        "takyonic-pg-startup-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    let db = Takyonic::open(&dir)?;
    let mut server = PgServer::bind(
        PgConfig {
            address: "127.0.0.1:0".to_owned(),
            timeout: Duration::from_millis(200),
        },
        db,
    )?;
    let address = server.address()?;
    server.start()?;

    for hostile in [i32::MIN, i32::MAX, 0, 1, 4, 7, 9, 1_048_577] {
        let mut stream = TcpStream::connect(address)?;
        stream.set_write_timeout(Some(Duration::from_millis(200)))?;
        let _ = stream.write_all(&hostile.to_be_bytes());
        let _ = stream.write_all(b"user=test\0\0");
        let mut sink = [0_u8; 8];
        let _ = stream.read(&mut sink);
    }
    // SSLRequest with a hostile length must also be rejected safely.
    let mut stream = TcpStream::connect(address)?;
    let _ = stream.write_all(&i32::MAX.to_be_bytes());
    let _ = stream.write_all(&80877103_i32.to_be_bytes());

    server.shutdown();
    server.join()?;
    fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn oversized_lengths_are_rejected_before_allocation() {
    // A hostile i32 length prefix must not be interpreted as a huge body.
    let declared = i32::MAX as usize;
    assert!(declared > takyonic_net::MAX_PG_MESSAGE_BYTES);
    let tkn_cap = takyonic_net::MAX_TKYN_FRAME_BYTES;
    assert!(tkn_cap <= takyonic_net::HEADER_SIZE + takyonic_net::MAX_PAYLOAD + 4);
    let frame = Frame::encode(MessageType::Ping, 9, b"x").expect("frame");
    assert!(Frame::decode(&frame).is_ok());
    let mut huge = frame.clone();
    huge[14..18].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(Frame::decode(&huge).is_err());
}
