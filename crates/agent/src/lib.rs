//! The agent of the relay. It runs in the customer network, keeps connections
//! to a relay, and connects each stream from the engine to Postgres.
//!
//! The design is in `docs/2026-12-07-relay-design.md`, section 8.

#![warn(missing_docs)]

mod config;

pub use config::{AgentConfig, ConfigError, PostgresConfig, Rules, SslMode, TomlError};
mod agent;
mod parameters;
mod relay_settings;
mod session;
mod tls;

pub use agent::Agent;
pub use relay_settings::{RelaySettings, proxy_from_env, tcp_transport};
