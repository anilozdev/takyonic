//! Multi-threaded binary TCP server with atomic shutdown signalling.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::embedded::Takyonic;
use crate::error::Result;
use crate::protocol::{decode_sql, encode_result, Frame, MessageType, HEADER_SIZE};

/// TCP server configuration.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Bind address, e.g. `127.0.0.1:7080`.
    pub address: String,
    /// Maximum simultaneously served connections.
    pub max_connections: usize,
    /// Per-socket read/write timeout.
    pub socket_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            address: "127.0.0.1:7080".to_owned(),
            max_connections: 64,
            socket_timeout: Duration::from_secs(5),
        }
    }
}

/// Binary protocol server.
pub struct Server {
    config: ServerConfig,
    db: Takyonic,
    listener: TcpListener,
    shutdown: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    /// Binds a server to `config.address` using an existing embedded database.
    pub fn bind(config: ServerConfig, db: Takyonic) -> Result<Self> {
        let listener = TcpListener::bind(&config.address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            config,
            db,
            listener,
            shutdown: Arc::new(AtomicBool::new(false)),
            connections: Arc::new(AtomicUsize::new(0)),
            worker: None,
        })
    }

    /// Bound socket address (useful when port 0 was requested).
    pub fn address(&self) -> Result<SocketAddr> {
        Ok(self.listener.local_addr()?)
    }

    /// Shutdown flag handle.
    #[must_use]
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// Spawns the accept loop on a background thread.
    pub fn start(&mut self) -> Result<()> {
        if self.worker.is_some() {
            return Ok(());
        }
        let listener = self.listener.try_clone()?;
        let db = self.db.clone();
        let shutdown = Arc::clone(&self.shutdown);
        let connections = Arc::clone(&self.connections);
        let config = self.config.clone();
        self.worker = Some(
            thread::Builder::new()
                .name("takyonic-accept".into())
                .spawn(move || {
                    while !shutdown.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                if connections.load(Ordering::Relaxed) >= config.max_connections {
                                    let _ = stream.shutdown(Shutdown::Both);
                                    continue;
                                }
                                let _ = stream.set_nodelay(true);
                                connections.fetch_add(1, Ordering::AcqRel);
                                let db = db.clone();
                                let shutdown = Arc::clone(&shutdown);
                                let connections = Arc::clone(&connections);
                                let timeout = config.socket_timeout;
                                let _ = thread::Builder::new()
                                    .name("takyonic-client".into())
                                    .spawn(move || {
                                        serve_client(stream, db, shutdown, timeout);
                                        connections.fetch_sub(1, Ordering::AcqRel);
                                    });
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            // Keep accepting after transient errors; only the
                            // shutdown flag ends the loop.
                            Err(_) => thread::sleep(Duration::from_millis(20)),
                        }
                    }
                })?,
        );
        Ok(())
    }

    /// Signals the accept loop and all client threads to stop.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        // Wake a blocking accept() so the thread can observe the flag.
        if let Ok(address) = self.listener.local_addr() {
            let _ = TcpStream::connect(address);
        }
    }

    /// Waits for the accept thread to finish (after `shutdown`).
    pub fn join(&mut self) -> Result<()> {
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
        self.join().ok();
    }
}

fn read_exact_or_eof(stream: &mut TcpStream, len: usize) -> Result<Option<Vec<u8>>> {
    let mut buffer = vec![0_u8; len];
    let mut filled = 0;
    while filled < len {
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => return Ok(None),
            Ok(count) => filled += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(buffer))
}

fn send(stream: &mut TcpStream, kind: MessageType, request_id: u64, payload: &[u8]) -> Result<()> {
    let bytes = Frame::encode(kind, request_id, payload)?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

fn serve_client(mut stream: TcpStream, db: Takyonic, shutdown: Arc<AtomicBool>, timeout: Duration) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    while !shutdown.load(Ordering::Acquire) {
        let header = match read_exact_or_eof(&mut stream, HEADER_SIZE) {
            Ok(Some(header)) => header,
            Ok(None) => break,
            Err(_) => break,
        };
        let payload_len =
            u32::from_le_bytes([header[14], header[15], header[16], header[17]]) as usize;
        let tail = match read_exact_or_eof(&mut stream, payload_len.saturating_add(4)) {
            Ok(Some(tail)) => tail,
            _ => break,
        };
        let mut frame_bytes = header;
        frame_bytes.extend_from_slice(&tail);
        let frame = match Frame::decode(&frame_bytes) {
            Ok(frame) => frame.to_owned(),
            Err(error) => {
                let _ = send(
                    &mut stream,
                    MessageType::Error,
                    0,
                    error.to_string().as_bytes(),
                );
                continue;
            }
        };
        match frame.kind {
            MessageType::Handshake => {
                let _ = send(&mut stream, MessageType::ResultSet, frame.request_id, b"OK");
            }
            MessageType::Ping => {
                let _ = send(&mut stream, MessageType::ResultSet, frame.request_id, &[]);
            }
            MessageType::Query | MessageType::Execute => {
                let result = decode_sql(&frame.payload)
                    .and_then(|sql| db.execute(sql))
                    .and_then(|result| encode_result(&result));
                match result {
                    Ok(payload) => {
                        let _ = send(
                            &mut stream,
                            MessageType::ResultSet,
                            frame.request_id,
                            &payload,
                        );
                    }
                    Err(error) => {
                        let _ = send(
                            &mut stream,
                            MessageType::Error,
                            frame.request_id,
                            error.to_string().as_bytes(),
                        );
                    }
                }
            }
            MessageType::Close => {
                let _ = send(
                    &mut stream,
                    MessageType::ResultSet,
                    frame.request_id,
                    b"closed",
                );
                break;
            }
            MessageType::ResultSet | MessageType::Error => {
                let _ = send(
                    &mut stream,
                    MessageType::Error,
                    frame.request_id,
                    b"unexpected response frame",
                );
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults() {
        let config = ServerConfig::default();
        assert_eq!(config.max_connections, 64);
        assert_eq!(config.socket_timeout, Duration::from_secs(5));
    }
}
