//! A fake relay and fake agents for the tests of `RelayExt` and of the pool, and observers
//! that keep the events of the pool.
//!
//! The fake relay gives each stream to a fake agent task. The fake agent does the real
//! secure channel, then answers as a very small Postgres server.
//!
//! The unit tests of `stack` in the engine include this file too
//! (`crates/engine/src/stack_tests.rs`, with `#[path]`). Keep it free of other test files.

#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::{BufMut, BytesMut};
use ductkit_observer::{Emitter, Observer};
use ductkit_relay_pool::{PoolConfig, Relay, RelayError, RelayEvent, RelayExt, RelayPool};
use ductkit_relay_proto::{AgentId, ChannelKey, Duplex, SecureStream, SessionStats};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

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
    /// Logs in and answers `SELECT 1`, but answers the reset of the pool with an
    /// `ErrorResponse`.
    RefuseReset,
    /// Logs in and answers `SELECT 1`, but never answers the reset of the pool.
    SilentReset,
    /// Answers the startup with an `ErrorResponse` with this SQLSTATE.
    Refuse(&'static str),
    /// Closes the stream after the handshake, before it answers the startup.
    Close,
    /// Logs in, then closes the stream at once.
    CloseAfterLogin,
    /// Does the handshake, then never answers.
    Silent,
    /// Never does the handshake.
    NoHandshake,
    /// `open` fails, as for an agent that stopped.
    Stopped,
    /// As `Serve` with the key data (1, 1), but answers the startup after this time.
    Slow(Duration),
    /// As `Close`, but closes the stream after this time.
    SlowClose(Duration),
}

/// What one fake agent saw.
#[derive(Default)]
pub struct AgentLog {
    /// The number of calls to `open` for this agent.
    pub opens: Mutex<usize>,
    /// The parameters of each `StartupMessage`.
    pub startups: Mutex<Vec<HashMap<String, String>>>,
    /// The text of each simple query.
    pub queries: Mutex<Vec<String>>,
    /// The byte counts of the agent side of each secure stream.
    pub stats: Mutex<Vec<SessionStats>>,
    /// Each `CancelRequest`: the process ID and the secret key.
    pub cancels: watch::Sender<Vec<(i32, i32)>>,
    /// The number of streams that ended after the handshake: the engine closed them, or
    /// the agent did.
    pub ended: Mutex<usize>,
}

impl AgentLog {
    pub fn opens(&self) -> usize {
        *self.opens.lock().unwrap()
    }

    pub fn ended(&self) -> usize {
        *self.ended.lock().unwrap()
    }

    pub fn startups(&self) -> usize {
        self.startups.lock().unwrap().len()
    }

    pub fn queries(&self) -> Vec<String> {
        self.queries.lock().unwrap().clone()
    }
}

/// One fake agent.
struct FakeAgent {
    key: ChannelKey,
    behaviour: Behaviour,
    log: Arc<AgentLog>,
    /// Stops each stream of the agent.
    stop: CancellationToken,
    /// Stops one stream of the agent. The streams are in the order of `open`.
    streams: Vec<CancellationToken>,
}

/// A fake `Relay`. It gives each stream to a fake agent task.
pub struct FakeRelay {
    agents: Mutex<watch::Sender<Vec<AgentId>>>,
    key: ChannelKey,
    fakes: Mutex<HashMap<AgentId, FakeAgent>>,
    /// While this is true, `open` does not return.
    hang: AtomicBool,
}

/// Returns a channel key made from one byte.
pub fn key(byte: u8) -> ChannelKey {
    ChannelKey::from_bytes([byte; 32])
}

impl FakeRelay {
    /// Makes a relay with no agents. The engine uses `key`.
    pub fn new(key: ChannelKey) -> Arc<Self> {
        Arc::new(FakeRelay {
            agents: Mutex::new(watch::Sender::new(Vec::new())),
            key,
            fakes: Mutex::new(HashMap::new()),
            hang: AtomicBool::new(false),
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
                stop: CancellationToken::new(),
                streams: Vec::new(),
            },
        );
        self.agents
            .lock()
            .unwrap()
            .send_modify(|list| list.push(id.clone()));
        (id, log)
    }

    /// Removes an agent, as for an agent that stops. Each stream of the agent closes.
    pub fn remove_agent(&self, agent: &AgentId) {
        self.agents
            .lock()
            .unwrap()
            .send_modify(|list| list.retain(|id| id != agent));
        if let Some(fake) = self.fakes.lock().unwrap().remove(agent) {
            fake.stop.cancel();
        }
    }

    /// Closes one stream of an agent. `index` is the position in the order of `open`.
    pub fn close_stream(&self, agent: &AgentId, index: usize) {
        self.fakes.lock().unwrap()[agent].streams[index].cancel();
    }

    /// The number of streams that `open` made for an agent. It is 0 for an unknown agent.
    pub fn stream_count(&self, agent: &AgentId) -> usize {
        self.fakes
            .lock()
            .unwrap()
            .get(agent)
            .map_or(0, |fake| fake.streams.len())
    }

    /// Like `close_stream`, but returns false, and does nothing, for an agent that is
    /// removed or for an index that does not exist.
    pub fn try_close_stream(&self, agent: &AgentId, index: usize) -> bool {
        let fakes = self.fakes.lock().unwrap();
        match fakes.get(agent).and_then(|fake| fake.streams.get(index)) {
            Some(stream) => {
                stream.cancel();
                true
            }
            None => false,
        }
    }

    /// Makes each later `open` wait without end (true), or work again (false).
    pub fn hang_opens(&self, hang: bool) {
        self.hang.store(hang, Ordering::SeqCst);
    }

    /// Drops the sender of the agent list and makes a new one with the same list, as a
    /// host that makes a new relay client. Each receiver of the old sender stops.
    pub fn replace_agent_list(&self) {
        let mut agents = self.agents.lock().unwrap();
        let list = agents.borrow().clone();
        *agents = watch::Sender::new(list);
    }
}

#[async_trait]
impl Relay for FakeRelay {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.agents.lock().unwrap().subscribe()
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        if self.hang.load(Ordering::SeqCst) {
            return std::future::pending().await;
        }
        let mut fakes = self.fakes.lock().unwrap();
        let Some(fake) = fakes.get_mut(agent) else {
            return Err(RelayError::NotConnected(agent.clone()));
        };
        *fake.log.opens.lock().unwrap() += 1;
        if let Behaviour::Stopped = fake.behaviour {
            return Err(RelayError::NotConnected(agent.clone()));
        }
        let (engine_end, agent_end) = tokio::io::duplex(64 * 1024);
        let serve = serve(
            Box::new(agent_end),
            fake.key.clone(),
            agent.clone(),
            fake.behaviour.clone(),
            fake.log.clone(),
        );
        let stop = fake.stop.child_token();
        fake.streams.push(stop.clone());
        tokio::spawn(async move {
            // The stop wins, so a stopped agent answers no more queries.
            tokio::select! {
                biased;
                _ = stop.cancelled() => {}
                _ = serve => {}
            }
        });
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
    *log.ended.lock().unwrap() += 1;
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

    let behaviour = match behaviour {
        Behaviour::Slow(delay) => {
            tokio::time::sleep(delay).await;
            Behaviour::Serve {
                process_id: 1,
                secret_key: 1,
            }
        }
        Behaviour::SlowClose(delay) => {
            tokio::time::sleep(delay).await;
            Behaviour::Close
        }
        other => other,
    };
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
            serve_queries(stream, log, Reset::Answer).await
        }
        Behaviour::RefuseReset | Behaviour::SilentReset => {
            let reset = match behaviour {
                Behaviour::RefuseReset => Reset::Refuse,
                _ => Reset::Silent,
            };
            let mut out = BytesMut::new();
            message(&mut out, b'R', |b| b.put_i32(0));
            message(&mut out, b'K', |b| {
                b.put_i32(1);
                b.put_i32(2);
            });
            ready_for_query(&mut out);
            stream.write_all(&out).await?;
            stream.flush().await?;
            serve_queries(stream, log, reset).await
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
        Behaviour::CloseAfterLogin => {
            let mut out = BytesMut::new();
            message(&mut out, b'R', |b| b.put_i32(0));
            message(&mut out, b'K', |b| {
                b.put_i32(1);
                b.put_i32(2);
            });
            ready_for_query(&mut out);
            stream.write_all(&out).await?;
            stream.shutdown().await
        }
        Behaviour::Silent => std::future::pending().await,
        Behaviour::NoHandshake | Behaviour::Stopped => unreachable!("no startup arrives"),
        Behaviour::Slow(_) | Behaviour::SlowClose(_) => {
            unreachable!("the agent has a different behaviour after its wait")
        }
    }
}

/// Answers each simple query with one row that holds `1`, until the client ends.
///
/// `reset` tells the answer to the reset of the pool.
async fn serve_queries(stream: &mut SecureStream, log: &AgentLog, reset: Reset) -> io::Result<()> {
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
                let text = String::from_utf8_lossy(&body[..body.len() - 1]).into_owned();
                log.queries.lock().unwrap().push(text.clone());
                let mut out = BytesMut::new();
                let is_reset = text.contains("DISCARD");
                if is_reset && reset == Reset::Silent {
                    return std::future::pending().await;
                }
                if is_reset && reset == Reset::Refuse {
                    message(&mut out, b'E', |b| {
                        for (field, value) in [
                            (b'S', "ERROR"),
                            (b'V', "ERROR"),
                            (b'C', "0A000"),
                            (b'M', "the fake agent refuses the reset"),
                        ] {
                            b.put_u8(field);
                            b.put_slice(value.as_bytes());
                            b.put_u8(0);
                        }
                        b.put_u8(0);
                    });
                    ready_for_query(&mut out);
                    stream.write_all(&out).await?;
                    stream.flush().await?;
                    continue;
                }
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

/// What a fake agent does with the reset of the pool. The reset is the query that has
/// `DISCARD` in its text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reset {
    Answer,
    Refuse,
    Silent,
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

/// The recorder of the events of a pool.
pub type Recorder = ductkit_observer::testing::Recorder<RelayEvent>;

/// Makes an emitter that sends each event to `recorder`.
pub fn emitter(recorder: &Recorder) -> Emitter<RelayEvent> {
    // The test drops the `Drain` on purpose. It waits for the events with the recorder.
    Emitter::new(Arc::new(recorder.clone())).0
}

/// Makes an emitter that sends each event to `recorder`, then waits for `delay`, as an
/// observer that writes to a slow store.
pub fn slow_emitter(recorder: &Recorder, delay: Duration) -> Emitter<RelayEvent> {
    Emitter::new(Arc::new(Slow {
        recorder: recorder.clone(),
        delay,
    }))
    .0
}

/// An observer that records each event, then waits for a time.
struct Slow {
    recorder: Recorder,
    delay: Duration,
}

#[async_trait]
impl Observer<RelayEvent> for Slow {
    async fn observe(&self, event: RelayEvent) {
        self.recorder.observe(event).await;
        tokio::time::sleep(self.delay).await;
    }
}

/// An observer that records each event. For each event that matches its predicate, it then
/// waits until the test opens the gate.
pub struct Gate {
    recorder: Recorder,
    held: fn(&RelayEvent) -> bool,
    open: watch::Sender<bool>,
}

impl Gate {
    /// Makes a closed gate, and an emitter that sends each event to it. The gate holds each
    /// event that matches `held`.
    pub fn new(
        recorder: &Recorder,
        held: fn(&RelayEvent) -> bool,
    ) -> (Arc<Gate>, Emitter<RelayEvent>) {
        let gate = Arc::new(Gate {
            recorder: recorder.clone(),
            held,
            open: watch::Sender::new(false),
        });
        // The test drops the `Drain` on purpose. It waits for the events with the recorder.
        let (events, _drain) = Emitter::new(gate.clone() as Arc<dyn Observer<RelayEvent>>);
        (gate, events)
    }

    /// Opens the gate. Each held event and each later event passes.
    pub fn open(&self) {
        self.open.send_replace(true);
    }
}

#[async_trait]
impl Observer<RelayEvent> for Gate {
    async fn observe(&self, event: RelayEvent) {
        let held = (self.held)(&event);
        self.recorder.observe(event).await;
        if held {
            let mut open = self.open.subscribe();
            let _ = open.wait_for(|open| *open).await;
        }
    }
}

/// Returns a Postgres config for `database`.
pub fn pg_config(database: &str) -> tokio_postgres::Config {
    let mut config = tokio_postgres::Config::new();
    config.dbname(database);
    config
}

/// Returns a behaviour that logs in and answers `SELECT 1`, with key data made from
/// `process_id`.
pub fn serve_as(process_id: i32) -> Behaviour {
    Behaviour::Serve {
        process_id,
        secret_key: process_id * 1000 + 7,
    }
}

/// Fails the test if `future` does not finish in 30 seconds.
pub async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("the test did not finish in time")
}

/// Makes a pool on `relay` that sends its events to `events`, with `warm` warm sessions.
/// Returns the pool and the sender of its Postgres config.
pub fn make_pool(
    relay: &Arc<FakeRelay>,
    events: Emitter<RelayEvent>,
    warm: usize,
) -> (RelayPool, watch::Sender<tokio_postgres::Config>) {
    let config = watch::Sender::new(pg_config("app"));
    let mut pool_config = PoolConfig::new(config.subscribe(), events);
    pool_config.warm = warm;
    (relay.clone().make_pool(pool_config), config)
}

/// Returns true for a `SessionOpened` event.
pub fn opened(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::SessionOpened { .. })
}

/// Returns true for a `SessionClosed` event.
pub fn closed(event: &RelayEvent) -> bool {
    matches!(event, RelayEvent::SessionClosed { .. })
}
