//! The ductkit sync engine.
//!
//! The engine gets its inputs from four traits that the host implements:
//!
//! - [`ConfigProvider`] gives the current [`Config`] and each change to it.
//! - [`Observer`] receives each [`Event`] for logging, the audit trail and billing.
//! - [`Relay`] gives the agents that connect the engine to the customer's Postgres database,
//!   and the key of the secure channel to them.
//! - [`StripeApi`] sends the engine's requests to the Stripe API. The engine makes each
//!   [`StripeRequest`]. The adapter holds the API key, and adds it and the version and
//!   account headers.
//!
//! Each `StripeApi` gets [`StripeApiExt`] automatically. `StripeApiExt::request` turns a
//! response that is not 2xx into an [`ApiError`]: its [`ApiErrorKind`] (for example a rate
//! limit with its [`RateLimitReason`]), the fields of Stripe's `error` object, and the
//! retry header `Stripe-Should-Retry`.
//!
//! The engine has no store of secrets. Each adapter holds its own secrets: the relay holds
//! its token or the Postgres credentials, and the Stripe adapter holds the API key.
//!
//! The host gives implementations of these traits to [`Engine::new`], then calls
//! [`Engine::start`].
//!
//! Each `Relay` gets [`RelayExt`] automatically. `RelayExt::connect` picks an agent, encrypts
//! the stream with the secure channel, and logs in to Postgres. `RelayExt::make_pool` makes a
//! [`RelayPool`] of these sessions. The pool opens a new session when an agent or the relay
//! stops, and when the Postgres config changes. The design is in
//! `docs/2026-12-07-relay-design.md`.
//!
//! The traits use [`async_trait`](macro@async_trait), so each implementation must also have the
//! `#[async_trait]` attribute. This crate re-exports the attribute. Because of
//! `async_trait`, each future is `Send`, and you can use each trait as a `dyn` object.

mod config;
mod engine;
mod observer;
mod pool;
mod relay;

pub use config::{Config, ConfigProvider};
pub use ductkit_stripe_client::{
    ApiError, ApiErrorKind, ErrorType, RateLimitReason, StripeApi, StripeApiExt, StripeError,
    StripeRequest, StripeResponse, StripeTransportError,
};
pub use engine::Engine;
pub use observer::{Event, Observer};
pub use pool::{PoolConfig, PoolError, PoolStatus, PooledSession, RelayPool};
pub use relay::{ConnectError, Relay, RelayError, RelayExt, RelaySession};

pub use async_trait::async_trait;
pub use bytes::Bytes;
pub use ductkit_relay_proto::{AgentId, ChannelKey, Duplex, SecureStream, SessionStats};
pub use ductkit_stripe_schema::ApiVersion;
pub use http;
pub use tokio::sync::watch;
pub use tokio_util::sync::CancellationToken;
