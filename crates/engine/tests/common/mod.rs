//! A fake relay and fake agents for the tests of `RelayExt` and of the engine.
//!
//! The fake relay gives each stream to a fake agent task. The fake agent does the real
//! secure channel, then answers as a very small Postgres server.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use bytes::{BufMut, BytesMut};
use ductkit_engine::{
    AgentId, ChannelKey, Duplex, Relay, RelayError, SecureStream, SessionStats, async_trait, watch,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The protocol code of a `StartupMessage` for protocol 3.0.
const PROTOCOL_3_0: i32 = 196_608;
/// The code of a `CancelRequest`.
const CANCEL_REQUEST: i32 = 80_877_102;
/// The code of an `SSLRequest`.
const SSL_REQUEST: i32 = 80_877_103;

/// What a fake agent does with a stream.
#[derive(Clone, Debug)]
pub enum Behaviour {
    /// Logs in and answers `SELECT 1`. `BackendKeyData` holds these values.
    Serve { process_id: i32, secret_key: i32 },
    /// Answers the startup with an `ErrorResponse` with this SQLSTATE.
    Refuse(&'static str),
    /// Closes the stream after the handshake, before it answers the startup.
    Close,
    /// Does the handshake, then never answers.
    Silent,
    /// Never does the handshake.
    NoHandshake,
    /// `open` fails, as for an agent that stopped.
    Stopped,
}

/// What one fake agent saw.
#[derive(Default)]
pub struct AgentLog {
    /// The number of calls to `open` for this agent.
    pub opens: Mutex<usize>,
    /// The parameters of each `StartupMessage`.
    pub startups: Mutex<Vec<HashMap<String, String>>>,
    /// The byte counts of the agent side of each secure stream.
    pub stats: Mutex<Vec<SessionStats>>,
    /// Each `CancelRequest`: the process ID and the secret key.
    pub cancels: watch::Sender<Vec<(i32, i32)>>,
}

impl AgentLog {
    pub fn opens(&self) -> usize {
        *self.opens.lock().unwrap()
    }
}

/// One fake agent.
struct FakeAgent {
    key: ChannelKey,
    behaviour: Behaviour,
    log: Arc<AgentLog>,
}

/// A fake `Relay`. It gives each stream to a fake agent task.
pub struct FakeRelay {
    agents: watch::Sender<Vec<AgentId>>,
    key: ChannelKey,
    fakes: Mutex<HashMap<AgentId, FakeAgent>>,
}

/// Returns a channel key made from one byte.
pub fn key(byte: u8) -> ChannelKey {
    ChannelKey::from_bytes([byte; 32])
}

impl FakeRelay {
    /// Makes a relay with no agents. The engine uses `key`.
    pub fn new(key: ChannelKey) -> Arc<Self> {
        Arc::new(FakeRelay {
            agents: watch::Sender::new(Vec::new()),
            key,
            fakes: Mutex::new(HashMap::new()),
        })
    }

    /// Adds an agent with its own key and behaviour, and returns its ID and its log.
    pub fn add_agent(&self, key: ChannelKey, behaviour: Behaviour) -> (AgentId, Arc<AgentLog>) {
        let id = AgentId::generate();
        let log = Arc::new(AgentLog::default());
        self.fakes.lock().unwrap().insert(
            id.clone(),
            FakeAgent {
                key,
                behaviour,
                log: log.clone(),
            },
        );
        self.agents.send_modify(|list| list.push(id.clone()));
        (id, log)
    }
}

#[async_trait]
impl Relay for FakeRelay {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.agents.subscribe()
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        let fakes = self.fakes.lock().unwrap();
        let Some(fake) = fakes.get(agent) else {
            return Err(RelayError::NotConnected(agent.clone()));
        };
        *fake.log.opens.lock().unwrap() += 1;
        if let Behaviour::Stopped = fake.behaviour {
            return Err(RelayError::NotConnected(agent.clone()));
        }
        let (engine_end, agent_end) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(
            Box::new(agent_end),
            fake.key.clone(),
            agent.clone(),
            fake.behaviour.clone(),
            fake.log.clone(),
        ));
        Ok(Box::new(engine_end))
    }

    fn channel_key(&self) -> ChannelKey {
        self.key.clone()
    }
}

/// Serves one stream as a fake agent.
async fn serve(
    stream: Box<dyn Duplex>,
    key: ChannelKey,
    agent: AgentId,
    behaviour: Behaviour,
    log: Arc<AgentLog>,
) {
    if let Behaviour::NoHandshake = behaviour {
        let _stream = stream;
        return std::future::pending().await;
    }
    let Ok(mut stream) = SecureStream::accept(stream, &key, &agent).await else {
        return;
    };
    log.stats.lock().unwrap().push(stream.stats());
    let _ = serve_postgres(&mut stream, behaviour, &log).await;
}

/// Answers as a very small Postgres server.
async fn serve_postgres(
    stream: &mut SecureStream,
    behaviour: Behaviour,
    log: &AgentLog,
) -> io::Result<()> {
    // Read the first message. Answer `N` to each `SSLRequest`.
    let body = loop {
        let len = stream.read_i32().await?;
        let mut body = vec![0u8; len as usize - 4];
        stream.read_exact(&mut body).await?;
        let code = i32::from_be_bytes(body[..4].try_into().unwrap());
        match code {
            SSL_REQUEST => {
                stream.write_all(b"N").await?;
                stream.flush().await?;
            }
            CANCEL_REQUEST => {
                let process_id = i32::from_be_bytes(body[4..8].try_into().unwrap());
                let secret_key = i32::from_be_bytes(body[8..12].try_into().unwrap());
                log.cancels
                    .send_modify(|cancels| cancels.push((process_id, secret_key)));
                return Ok(());
            }
            PROTOCOL_3_0 => break body,
            _ => return Ok(()),
        }
    };
    log.startups
        .lock()
        .unwrap()
        .push(startup_parameters(&body[4..]));

    match behaviour {
        Behaviour::Serve {
            process_id,
            secret_key,
        } => {
            let mut out = BytesMut::new();
            message(&mut out, b'R', |b| b.put_i32(0));
            message(&mut out, b'K', |b| {
                b.put_i32(process_id);
                b.put_i32(secret_key);
            });
            ready_for_query(&mut out);
            stream.write_all(&out).await?;
            stream.flush().await?;
            serve_queries(stream).await
        }
        Behaviour::Refuse(code) => {
            let mut out = BytesMut::new();
            message(&mut out, b'E', |b| {
                for (field, value) in [
                    (b'S', "FATAL"),
                    (b'V', "FATAL"),
                    (b'C', code),
                    (b'M', "the fake agent refuses"),
                ] {
                    b.put_u8(field);
                    b.put_slice(value.as_bytes());
                    b.put_u8(0);
                }
                b.put_u8(0);
            });
            stream.write_all(&out).await?;
            stream.shutdown().await
        }
        Behaviour::Close => stream.shutdown().await,
        Behaviour::Silent => std::future::pending().await,
        Behaviour::NoHandshake | Behaviour::Stopped => unreachable!("no startup arrives"),
    }
}

/// Answers each simple query with one row that holds `1`, until the client ends.
async fn serve_queries(stream: &mut SecureStream) -> io::Result<()> {
    loop {
        let mut tag = [0u8; 1];
        if stream.read(&mut tag).await? == 0 {
            return Ok(());
        }
        let len = stream.read_i32().await?;
        let mut body = vec![0u8; len as usize - 4];
        stream.read_exact(&mut body).await?;
        match tag[0] {
            b'Q' => {
                let mut out = BytesMut::new();
                message(&mut out, b'T', |b| {
                    b.put_i16(1);
                    b.put_slice(b"?column?\0");
                    b.put_i32(0); // table OID
                    b.put_i16(0); // column number
                    b.put_i32(23); // int4
                    b.put_i16(4); // type size
                    b.put_i32(-1); // type modifier
                    b.put_i16(0); // text format
                });
                message(&mut out, b'D', |b| {
                    b.put_i16(1);
                    b.put_i32(1);
                    b.put_slice(b"1");
                });
                message(&mut out, b'C', |b| b.put_slice(b"SELECT 1\0"));
                ready_for_query(&mut out);
                stream.write_all(&out).await?;
                stream.flush().await?;
            }
            b'X' => return Ok(()),
            _ => return Ok(()),
        }
    }
}

/// Writes one backend message: the tag, the length, then the body.
fn message(out: &mut BytesMut, tag: u8, body: impl FnOnce(&mut BytesMut)) {
    let mut b = BytesMut::new();
    body(&mut b);
    out.put_u8(tag);
    out.put_i32(b.len() as i32 + 4);
    out.put_slice(&b);
}

fn ready_for_query(out: &mut BytesMut) {
    message(out, b'Z', |b| b.put_u8(b'I'));
}

/// Parses the parameters of a `StartupMessage` body after the protocol code.
fn startup_parameters(mut bytes: &[u8]) -> HashMap<String, String> {
    let mut parameters = HashMap::new();
    let mut next = || {
        let end = bytes.iter().position(|&b| b == 0)?;
        let text = String::from_utf8_lossy(&bytes[..end]).into_owned();
        bytes = &bytes[end + 1..];
        Some(text)
    };
    while let Some(name) = next() {
        if name.is_empty() {
            break;
        }
        let value = next().unwrap_or_default();
        parameters.insert(name, value);
    }
    parameters
}
