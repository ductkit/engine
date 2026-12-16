//! The ductkit sync engine.
//!
//! The engine gets its inputs from three traits that the host implements, and it sends its
//! events to an emitter:
//!
//! - [`ConfigProvider`] gives the current [`Config`] and each change to it.
//! - [`Relay`] gives the agents that connect the engine to the customer's Postgres database,
//!   and the key of the secure channel to them.
//! - [`StripeApi`] sends the engine's requests to the Stripe API. The engine makes each
//!   [`StripeRequest`]. The adapter holds the API key, and adds it and the version and
//!   account headers.
//! - An [`Observer`] of [`Event`] gets each event, for logging, the audit trail and
//!   billing. [`Engine::start`] makes the queue of the events (an [`Emitter`] and its
//!   [`Drain`]), and drains it before it returns.
//!
//! Each `StripeApi` gets [`StripeApiExt`] automatically. `StripeApiExt::request` turns a
//! response that is not 2xx into an [`ApiError`]: its [`ApiErrorKind`] (for example a rate
//! limit with its [`RateLimitReason`]), the fields of Stripe's `error` object, and the
//! retry header `Stripe-Should-Retry`.
//!
//! The engine has no store of secrets. Each adapter holds its own secrets: the relay holds
//! its token or the Postgres credentials, and the Stripe adapter holds the API key.
//!
//! The host gives these implementations and the observer to [`Engine::new`], then calls
//! [`Engine::start`]. `start` consumes the engine, and runs it until the cancel or until a
//! failure escalates to the root of its supervision tree. Then it returns
//! `Result<(), Escalation>`.
//!
//! The engine runs its tasks in a supervision tree, from `ductkit-supervisor`: a
//! [`Supervisor`] restarts or escalates each failure of a child, and sends a
//! [`SupervisorEvent`] as [`Event::Supervisor`]. This crate re-exports the public items of
//! `ductkit-supervisor`. The design is `docs/2026-12-14-supervisor-design.md`. The root has two
//! children. `relay-health` sends one [`RelayEvent::AgentsLost`] when the list of the agents
//! becomes empty, or is empty at the start, and one [`RelayEvent::AgentsBack`] when an agent
//! comes back. `stack` makes a new [`RelayPool`] and a new Stripe client at each start, from
//! the [`Config`] channel, runs the supervisor `work` (no children yet), and then closes the
//! pool and the client.
//!
//! Each `Relay` gets [`RelayExt`] automatically, from `ductkit-relay-pool`.
//! `RelayExt::connect` picks an agent, encrypts the stream with the secure channel, and logs
//! in to Postgres. `RelayExt::make_pool` makes a [`RelayPool`] of these sessions. The pool
//! opens a new session when an agent or the relay stops, and when the [`SessionConfig`]
//! changes. Its [`PoolConfig`] holds the emitter of its [`RelayEvent`]s. The designs are in
//! `docs/2026-12-07-relay-design.md` and `docs/2026-12-13-observer-design.md`.
//!
//! The traits use [`async_trait`](macro@async_trait), so each implementation must also have the
//! `#[async_trait]` attribute. This crate re-exports the attribute. Because of
//! `async_trait`, each future is `Send`, and you can use each trait as a `dyn` object.

mod config;
mod engine;
mod event;
mod health;
mod stack;

pub use config::{Config, ConfigProvider};
pub use ductkit_observer::{Drain, Emitter, Ignore, Observer};
pub use ductkit_relay_pool::{
    ConnectError, PoolConfig, PoolError, PoolStatus, PooledSession, Relay, RelayError, RelayEvent,
    RelayExt, RelayPool, RelaySession, SessionConfig, SessionConfigError,
};
pub use ductkit_stripe_client::ratelimit::LimiterEvent;
pub use ductkit_stripe_client::{
    ApiError, ApiErrorKind, ClientConfig, ClientEvent, ErrorType, RateLimitReason, StripeApi,
    StripeApiExt, StripeError, StripeRequest, StripeResponse, StripeTransportError,
};
pub use ductkit_supervisor::{
    Action, Backoff, ChildContext, ChildFailure, ChildPath, ChildSpec, ChildTemplate, Classify,
    DynamicSupervisor, Escalation, FailureKind, FailureSummary, Key, KeySet, Lifetime,
    RestartLimit, Severity, ShutdownOrder, Stability, Supervisor, SupervisorConfig,
    SupervisorEvent,
};
pub use engine::Engine;
pub use event::{Event, StopReason};

pub use async_trait::async_trait;
pub use bytes::Bytes;
pub use ductkit_relay_proto::{AgentId, ChannelKey, Duplex, SecureStream, SessionStats};
pub use ductkit_stripe_schema::ApiVersion;
pub use http;
pub use tokio::sync::watch;
pub use tokio_postgres;
pub use tokio_util::sync::CancellationToken;
