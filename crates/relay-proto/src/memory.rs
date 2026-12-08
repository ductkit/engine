//! The in-memory transport. It connects two parts in one process.
//!
//! Use it in tests, and for an agent in the engine process.

use std::io;

use async_trait::async_trait;
use tokio::io::DuplexStream;
use tokio::sync::{Mutex, mpsc};

use crate::{Connection, Listener, Transport};

/// The buffer size of each stream in each direction, in bytes.
pub const STREAM_BUFFER: usize = 256 * 1024;

/// Makes a transport and the listener that accepts its connections.
pub fn pair() -> (MemoryTransport, MemoryListener) {
    let (listener, connections) = mpsc::unbounded_channel();
    (MemoryTransport { listener }, MemoryListener { connections })
}

/// The dialing side of the in-memory transport. Each clone dials the same listener.
#[derive(Clone, Debug)]
pub struct MemoryTransport {
    listener: mpsc::UnboundedSender<MemoryConnection>,
}

/// The listening side of the in-memory transport.
#[derive(Debug)]
pub struct MemoryListener {
    connections: mpsc::UnboundedReceiver<MemoryConnection>,
}

/// One side of one in-memory connection.
#[derive(Debug)]
pub struct MemoryConnection {
    to_peer: mpsc::UnboundedSender<DuplexStream>,
    from_peer: Mutex<mpsc::UnboundedReceiver<DuplexStream>>,
}

#[async_trait]
impl Transport for MemoryTransport {
    type Connection = MemoryConnection;

    async fn connect(&self) -> io::Result<MemoryConnection> {
        let (to_listener, from_dialer) = mpsc::unbounded_channel();
        let (to_dialer, from_listener) = mpsc::unbounded_channel();
        let accepted = MemoryConnection {
            to_peer: to_dialer,
            from_peer: Mutex::new(from_dialer),
        };
        self.listener.send(accepted).map_err(|_| {
            io::Error::new(io::ErrorKind::ConnectionRefused, "the listener is closed")
        })?;
        Ok(MemoryConnection {
            to_peer: to_listener,
            from_peer: Mutex::new(from_listener),
        })
    }
}

#[async_trait]
impl Listener for MemoryListener {
    type Connection = MemoryConnection;

    async fn accept(&mut self) -> io::Result<MemoryConnection> {
        self.connections
            .recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "all transports are dropped"))
    }
}

#[async_trait]
impl Connection for MemoryConnection {
    type Stream = DuplexStream;

    async fn open(&self) -> io::Result<DuplexStream> {
        let (local, remote) = tokio::io::duplex(STREAM_BUFFER);
        self.to_peer.send(remote).map_err(|_| closed())?;
        Ok(local)
    }

    async fn accept(&self) -> io::Result<DuplexStream> {
        self.from_peer.lock().await.recv().await.ok_or_else(closed)
    }
}

/// The error for a connection whose other side is dropped.
fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "the connection is closed")
}
