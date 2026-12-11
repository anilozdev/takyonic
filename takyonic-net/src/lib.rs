//! `takyonic-net` — embedded API, binary/PG wire protocols, and Raft clustering.
//!
//! Depends only on `std` and workspace crates; forbids `unsafe`.
#![forbid(unsafe_code)]

pub mod auth;
pub mod client;
pub mod cluster;
pub mod embedded;
pub mod error;
pub mod pgwire;
pub mod protocol;
pub mod raft;
pub mod server;

pub use client::TcpClient;
pub use cluster::{Cluster, ShardRouter};
pub use embedded::{Row, Session, Takyonic};
pub use error::{NetError, Result};
pub use pgwire::{
    decode_frontend_message, AuthConfig, AuthMode, PgConfig, PgServer, PgSession, Portal,
    PreparedStatement, MAX_PG_MESSAGE_BYTES, PG_TEXT_OID, PG_VERSION_3,
};
pub use protocol::{
    crc32, decode_result, decode_rows, decode_sql, decode_value, encode_result, encode_rows,
    encode_sql, encode_value, Frame, Frame as WireFrame, MessageType, OwnedFrame, HEADER_SIZE,
    MAX_PAYLOAD, MAX_TKYN_FRAME_BYTES, WIRE_MAGIC, WIRE_VERSION,
};
pub use raft::{
    deserialize_message, serialize_message, LogEntry, NodeId, QueryStateMachine, RaftConfig,
    RaftMessage, RaftNode, RaftTransport, Role, SimulatedRaftNetwork, StateMachine,
    TcpRaftTransport,
};
pub use server::{Server, ServerConfig};
