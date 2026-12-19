//! Binary protocol TCP client.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use takyonic_query::{QueryResult, Value};

use crate::embedded::{Row, Session};
use crate::error::{NetError, Result};
use crate::protocol::{decode_result, encode_sql, Frame, MessageType, HEADER_SIZE};
use crate::server::ServerConfig;

/// Synchronous client for the framed Takyon binary protocol.
pub struct TcpClient {
    stream: TcpStream,
    next_request: u64,
}

impl TcpClient {
    /// Connects to `address` and performs a handshake.
    pub fn connect(address: impl ToSocketAddrs) -> Result<Self> {
        let stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(ServerConfig::default().socket_timeout))?;
        stream.set_write_timeout(Some(ServerConfig::default().socket_timeout))?;
        let mut client = Self {
            stream,
            next_request: 1,
        };
        client.round_trip(MessageType::Handshake, b"takyonic")?;
        Ok(client)
    }

    /// Sets socket timeouts.
    pub fn set_timeout(&self, timeout: Duration) -> Result<()> {
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.set_write_timeout(Some(timeout))?;
        Ok(())
    }

    fn round_trip(&mut self, kind: MessageType, payload: &[u8]) -> Result<Vec<u8>> {
        let request_id = self.next_request;
        self.next_request = self.next_request.wrapping_add(1);
        let frame = Frame::encode(kind, request_id, payload)?;
        self.stream.write_all(&frame)?;
        self.stream.flush()?;
        let response = self.read_frame()?;
        if response.request_id != request_id {
            return Err(NetError::Protocol {
                message: "request id mismatch".into(),
            });
        }
        match response.kind {
            MessageType::ResultSet => Ok(response.payload.to_vec()),
            MessageType::Error => Err(NetError::Protocol {
                message: String::from_utf8_lossy(&response.payload).into_owned(),
            }),
            other => Err(NetError::Protocol {
                message: format!("unexpected response {other:?}"),
            }),
        }
    }

    fn read_frame(&mut self) -> Result<crate::protocol::OwnedFrame> {
        let mut header = vec![0_u8; HEADER_SIZE];
        self.stream.read_exact(&mut header)?;
        let payload_len =
            u32::from_le_bytes([header[14], header[15], header[16], header[17]]) as usize;
        let mut tail = vec![0_u8; payload_len.saturating_add(4)];
        self.stream.read_exact(&mut tail)?;
        header.extend_from_slice(&tail);
        Ok(Frame::decode(&header)?.to_owned())
    }

    /// Executes a statement and returns the raw query result.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        let payload = self.round_trip(MessageType::Execute, encode_sql(sql).as_slice())?;
        decode_result(&payload)
    }

    /// Executes a read-only statement.
    pub fn query(&mut self, sql: &str) -> Result<Vec<Row>> {
        let payload = self.round_trip(MessageType::Query, encode_sql(sql).as_slice())?;
        match decode_result(&payload)? {
            QueryResult::Rows { columns, rows } => Ok(rows
                .into_iter()
                .map(|values| Row::new(columns.clone(), values))
                .collect()),
            other => Err(NetError::Protocol {
                message: format!("query did not return rows: {other:?}"),
            }),
        }
    }

    /// Sends a liveness probe.
    pub fn ping(&mut self) -> Result<()> {
        self.round_trip(MessageType::Ping, &[])?;
        Ok(())
    }

    /// Gracefully closes the connection.
    pub fn close(&mut self) -> Result<()> {
        self.round_trip(MessageType::Close, &[])?;
        Ok(())
    }

    /// Convenience accessor returning all values of the first column.
    pub fn column(&mut self, sql: &str, index: usize) -> Result<Vec<Value>> {
        Ok(self
            .query(sql)?
            .into_iter()
            .filter_map(|row| row.values().get(index).cloned())
            .collect())
    }
}

impl Session for TcpClient {
    fn execute_sql(&self, sql: &str) -> Result<Vec<Row>> {
        // `Session` is shared by local and remote handles; clone the socket
        // so a shared reference can still issue a request.
        let mut clone = Self {
            stream: self.stream.try_clone()?,
            next_request: self.next_request,
        };
        clone.query(sql)
    }

    fn ping(&self) -> Result<()> {
        let mut clone = Self {
            stream: self.stream.try_clone()?,
            next_request: self.next_request,
        };
        TcpClient::ping(&mut clone)
    }

    fn close(&mut self) -> Result<()> {
        TcpClient::close(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_type_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<TcpClient>();
    }
}
