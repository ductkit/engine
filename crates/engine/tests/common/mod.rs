//! A fake config provider, a fake relay and a fake Stripe adapter for the tests of the
//! engine.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use ductkit_engine::{
    AgentId, ChannelKey, Config, ConfigProvider, Duplex, Engine, Event, Observer, Relay,
    RelayError, StripeApi, StripeRequest, StripeResponse, StripeTransportError, async_trait, watch,
};

/// The recorder of the events of an engine.
pub type Recorder = ductkit_observer::testing::Recorder<Event>;

/// Returns a channel key made from one byte.
pub fn key(byte: u8) -> ChannelKey {
    ChannelKey::from_bytes([byte; 32])
}

/// A fake `Relay` with no agents.
pub struct FakeRelay {
    agents: watch::Sender<Vec<AgentId>>,
    key: ChannelKey,
}

impl FakeRelay {
    /// Makes a relay with no agents. The engine uses `key`.
    pub fn new(key: ChannelKey) -> Arc<Self> {
        Arc::new(FakeRelay {
            agents: watch::Sender::new(Vec::new()),
            key,
        })
    }
}

#[async_trait]
impl Relay for FakeRelay {
    async fn agents(&self) -> watch::Receiver<Vec<AgentId>> {
        self.agents.subscribe()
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
        Arc::new(StaticConfig(watch::Sender::new(Config::default()))),
        observer,
        relay,
        Arc::new(stripe),
    )
}
