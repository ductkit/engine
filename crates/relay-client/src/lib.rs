//! The implementations of the engine's `Relay` trait (sections 4, 6.5 and 6.8 of
//! `docs/2026-12-07-relay-design.md`).
//!
//! - [`LocalRelay`] is for an engine in the process of the [`RelayServer`](ductkit_relay::RelayServer).
//! - [`RelayClient`] is for one instance of a relay service and one token. It connects
//!   over a `Transport`. A host that changes the token, or that routes across more than
//!   one instance, keeps one or more clients in its own `Relay` implementation.

#![warn(missing_docs)]

mod client;
mod local;

pub use client::RelayClient;
pub use local::LocalRelay;
