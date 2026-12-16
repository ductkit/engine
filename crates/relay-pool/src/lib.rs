//! The pool of Postgres sessions through the relay.
//!
//! Each [`Relay`] gets [`RelayExt`] automatically. `RelayExt::connect` picks an agent,
//! encrypts the stream with the secure channel, and logs in to Postgres.
//! `RelayExt::make_pool` makes a [`RelayPool`] of these sessions. The pool opens a new
//! session when an agent or the relay stops, and when the [`SessionConfig`] changes. It sends
//! each [`RelayEvent`] to the [`Emitter`](ductkit_observer::Emitter) of its
//! [`PoolConfig`], and waits until the observer has the event.
//!
//! The designs are in `docs/2026-12-07-relay-design.md` and
//! `docs/2026-12-13-observer-design.md`.

mod event;
mod pool;
mod relay;
mod session_config;

pub use ductkit_relay_proto::{Relay, RelayError};
pub use event::RelayEvent;
pub use pool::{PoolConfig, PoolError, PoolStatus, PooledSession, RelayPool};
pub use relay::{ConnectError, RelayExt, RelaySession};
pub use session_config::{SessionConfig, SessionConfigError};
