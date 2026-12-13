//! The protocol parts of the relay: the transport traits, the in-memory
//! transport, the frames, the token, the secure channel, and the [`Relay`] trait that the
//! host implements.
//!
//! The design is in `docs/2026-12-07-relay-design.md`.

#![warn(missing_docs)]

mod channel;
pub mod frame;
pub mod memory;
mod relay;
mod token;

pub use channel::{MAX_PLAINTEXT_LEN, MAX_RECORD_LEN, SecureStream, SessionStats};
pub use relay::{Relay, RelayError};
pub use token::{
    AgentAuthKey, ChannelKey, EngineAuthKey, KeyError, Token, TokenError, verify_auth_key,
};

use std::fmt;
use std::io;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

/// One connected agent. The relay gives each agent connection a new ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(pub String);

impl AgentId {
    /// Makes a new random agent ID: `agt_` and 32 lowercase hexadecimal characters.
    pub fn generate() -> Self {
        AgentId(format!("agt_{}", hex::encode(random_bytes::<16>())))
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A byte stream.
pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Duplex for T {}

/// One connection between two parts. Each side can open and accept streams.
#[async_trait]
pub trait Connection: Send + Sync + 'static {
    /// The type of one stream on the connection.
    type Stream: Duplex;
    /// Opens a new stream to the other side.
    async fn open(&self) -> io::Result<Self::Stream>;
    /// Waits for the next stream that the other side opens.
    async fn accept(&self) -> io::Result<Self::Stream>;
}

/// The side that dials: the agent, and the relay client.
#[async_trait]
pub trait Transport: Send + Sync + 'static {
    /// The type of one connection.
    type Connection: Connection;
    /// Makes a new connection to the listener.
    async fn connect(&self) -> io::Result<Self::Connection>;
}

/// The side that listens: the relay.
#[async_trait]
pub trait Listener: Send + 'static {
    /// The type of one connection.
    type Connection: Connection;
    /// Waits for the next connection.
    async fn accept(&mut self) -> io::Result<Self::Connection>;
}

/// Returns `N` bytes from the random generator of the operating system.
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the operating system gives random bytes");
    bytes
}
