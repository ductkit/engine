//! A fake config provider, a fake relay and a fake Stripe adapter for the tests of the
//! engine.

#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use ductkit_engine::{
    AgentId, ChannelKey, Config, ConfigProvider, Duplex, Engine, Event, Observer, Relay,
    RelayError, StripeApi, StripeRequest, StripeResponse, StripeTransportError, async_trait, watch,
};

/// The recorder of the events of an engine.
pub type Recorder = ductkit_observer::testing::Recorder<Event>;

/// A valid configuration: the example configuration of the Stripe client, and a Postgres
/// config with the database `app`.
pub fn config() -> Config {
    let stripe =
        toml::from_str(include_str!("../../../stripe-client/config.example.toml")).unwrap();
    let mut postgres = ductkit_engine::tokio_postgres::Config::new();
    postgres.dbname("app");
    Config::new(stripe, postgres)
}

/// Returns a channel key made from one byte.
pub fn key(byte: u8) -> ChannelKey {
    ChannelKey::from_bytes([byte; 32])
}

/// A fake `Relay`. It has no agents at the start. Its agents never open a stream.
pub struct FakeRelay {
    agents: Mutex<watch::Sender<Vec<AgentId>>>,
    calls: AtomicUsize,
    key: ChannelKey,
}

impl FakeRelay {
    /// Makes a relay with no agents. The engine uses `key`.
    pub fn new(key: ChannelKey) -> Arc<Self> {
        Arc::new(FakeRelay {
            agents: Mutex::new(watch::Sender::new(Vec::new())),
            calls: AtomicUsize::new(0),
            key,
        })
    }

    /// Makes a relay with `count` agents. The engine uses `key`.
    pub fn with_agents(key: ChannelKey, count: usize) -> Arc<Self> {
        let relay = Self::new(key);
        relay.set_agents(count);
        relay
    }

    /// Replaces the list of the agents with `count` new agents.
    pub fn set_agents(&self, count: usize) {
        let agents = (0..count).map(|_| AgentId::generate()).collect();
        self.agents.lock().unwrap().send_replace(agents);
    }

    /// Drops the sender of the list, as a host does when it changes its relay. The new
    /// sender holds `count` agents.
    pub fn replace_sender(&self, count: usize) {
        let agents = (0..count).map(|_| AgentId::generate()).collect();
        *self.agents.lock().unwrap() = watch::Sender::new(agents);
    }

    /// The number of the calls of `Relay::agents`.
    pub fn agents_calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Relay for FakeRelay {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.agents.lock().unwrap().subscribe()
    }

    async fn open(&self, agent: &AgentId) -> Result<Box<dyn Duplex>, RelayError> {
        Err(RelayError::NotConnected(agent.clone()))
    }

    fn channel_key(&self) -> ChannelKey {
        self.key.clone()
    }
}

/// A `ConfigProvider` with one value.
pub struct StaticConfig(pub watch::Sender<Config>);

#[async_trait]
impl ConfigProvider for StaticConfig {
    async fn subscribe(&self) -> watch::Receiver<Config> {
        self.0.subscribe()
    }
}

/// A `StripeApi` that records each request and answers each one with the same response.
#[derive(Clone)]
pub struct FakeStripe {
    requests: Arc<Mutex<Vec<StripeRequest>>>,
    response: StripeResponse,
}

impl FakeStripe {
    pub fn new(response: StripeResponse) -> Self {
        FakeStripe {
            requests: Arc::default(),
            response,
        }
    }

    /// The requests that the fake received, oldest first.
    pub fn requests(&self) -> Vec<StripeRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl StripeApi for FakeStripe {
    async fn send(&self, request: StripeRequest) -> Result<StripeResponse, StripeTransportError> {
        self.requests.lock().unwrap().push(request);
        Ok(self.response.clone())
    }
}

/// Makes an engine that sends its events to `recorder` and uses `relay`.
pub fn engine_with_relay(recorder: Recorder, relay: Arc<dyn Relay>) -> Engine {
    engine_with_observer(Arc::new(recorder), relay)
}

/// Makes an engine that sends its events to `observer` and uses `relay`.
pub fn engine_with_observer(observer: Arc<dyn Observer<Event>>, relay: Arc<dyn Relay>) -> Engine {
    let stripe = FakeStripe::new(StripeResponse {
        status: http::StatusCode::OK,
        headers: http::HeaderMap::new(),
        body: bytes::Bytes::from_static(b"{}"),
    });
    Engine::new(
        Arc::new(StaticConfig(watch::Sender::new(config()))),
        observer,
        relay,
        Arc::new(stripe),
    )
}
