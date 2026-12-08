//! The frames of the control stream and of a stream that a relay client opens
//! (sections 6.1, 6.5 and 6.7 of the design).
//!
//! A frame is a 4-byte big-endian length, then a JSON body in UTF-8 of at most
//! [`MAX_FRAME_LEN`] bytes. Each body that this crate writes has `"v": 1`.

use std::io;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::AgentId;

/// The largest body of a frame, in bytes: 1 MiB.
pub const MAX_FRAME_LEN: usize = 1 << 20;

/// The protocol version that each frame body has in its `v` field.
pub const VERSION: u64 = 1;

/// Writes one frame with the body `body`, then flushes the writer.
///
/// If the body is larger than [`MAX_FRAME_LEN`], this writes nothing and
/// returns an error of kind `InvalidInput`.
pub async fn write_frame<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    body: &[u8],
) -> io::Result<()> {
    if body.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the frame is larger than 1 MiB",
        ));
    }
    // The length fits in 4 bytes, because it is at most 1 MiB.
    writer.write_all(&(body.len() as u32).to_be_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

/// Reads the body of one frame.
///
/// If the length is larger than [`MAX_FRAME_LEN`], this returns an error of
/// kind `InvalidData` and reads no body. The caller then closes the connection.
/// If the stream ends before the frame is complete, the error has the kind
/// `UnexpectedEof`.
pub async fn read_frame<R: AsyncRead + Unpin + ?Sized>(reader: &mut R) -> io::Result<Vec<u8>> {
    let len = reader.read_u32().await? as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the frame is larger than 1 MiB",
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    Ok(body)
}

/// A body with the `v` field before the fields of `body`.
#[derive(Serialize)]
struct Versioned<'a, T> {
    v: u64,
    #[serde(flatten)]
    body: &'a T,
}

/// Returns the JSON body of `body`, with `"v": 1`.
fn encode_versioned<T: Serialize>(body: &T) -> Vec<u8> {
    serde_json::to_vec(&Versioned { v: VERSION, body }).expect("a frame always encodes to JSON")
}

/// The role in a hello frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// An agent.
    Agent,
    /// A relay client of an engine.
    Engine,
}

/// The first frame on the control stream, from an agent or a relay client.
///
/// The `Debug` output does not show the auth key.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The side that connects.
    pub role: Role,
    /// The public ID of the token.
    pub token_id: String,
    /// The auth key for the role: 64 lowercase hexadecimal characters.
    pub auth_key: String,
}

impl std::fmt::Debug for Hello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hello")
            .field("role", &self.role)
            .field("token_id", &self.token_id)
            .field("auth_key", &"<hidden>")
            .finish()
    }
}

/// The error for a hello body that the relay cannot accept.
#[derive(Debug, thiserror::Error)]
pub enum HelloError {
    /// The `v` field is not 1, or it is missing. The relay answers `bad_version`.
    #[error("the hello has an unsupported version")]
    BadVersion,
    /// The body is not a correct hello.
    #[error("the hello is not correct: {0}")]
    Malformed(#[from] serde_json::Error),
}

impl Hello {
    /// Returns the JSON body of the hello, with `"v": 1`.
    pub fn encode(&self) -> Vec<u8> {
        encode_versioned(self)
    }

    /// Reads a hello from a JSON body. The version check comes first.
    pub fn decode(body: &[u8]) -> Result<Hello, HelloError> {
        let value: serde_json::Value = serde_json::from_slice(body)?;
        if !value.is_object() {
            // This gives the error of serde for a body that is not an object.
            return Ok(serde_json::from_value(value)?);
        }
        if value.get("v").and_then(serde_json::Value::as_u64) != Some(VERSION) {
            return Err(HelloError::BadVersion);
        }
        Ok(serde_json::from_value(value)?)
    }
}

/// The reason in a `refused` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefuseReason {
    /// The token ID is unknown, or the auth key is wrong.
    BadToken,
    /// The hello has a version that the relay does not support.
    BadVersion,
    /// The relay cannot check the token or record the agent now. The peer can connect again later.
    Unavailable,
    /// The agent of an `open` frame is not connected.
    NotConnected,
    /// A reason that this version does not know.
    #[serde(other)]
    Other,
}

/// A frame that has a `type` field: each frame other than the hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    /// The relay accepts a hello. An agent gets its agent ID.
    Welcome {
        /// The agent ID. It is present only in the answer to an agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<AgentId>,
    },
    /// The relay refuses a hello or an `open` frame, then it closes the connection or the stream.
    Refused {
        /// Why the relay refuses.
        reason: RefuseReason,
    },
    /// The full list of the agents of the project, to a relay client.
    Agents {
        /// The agents that are connected now.
        agents: Vec<AgentId>,
    },
    /// A relay client asks for a stream to an agent.
    Open {
        /// The agent to connect the stream to.
        agent_id: AgentId,
    },
    /// The relay accepts an `open` frame. After it, the stream carries only bytes.
    Ok,
    /// A frame whose `type` this version does not know. A reader ignores it.
    #[serde(other)]
    Unknown,
}

impl Frame {
    /// Returns the JSON body of the frame, with `"v": 1`.
    pub fn encode(&self) -> Vec<u8> {
        encode_versioned(self)
    }

    /// Reads a frame from a JSON body.
    ///
    /// An unknown `type` gives [`Frame::Unknown`]. A body with no `type`, or a
    /// known `type` with wrong fields, is an error.
    pub fn decode(body: &[u8]) -> Result<Frame, serde_json::Error> {
        serde_json::from_slice(body)
    }
}
