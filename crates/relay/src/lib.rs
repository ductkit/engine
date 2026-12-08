//! The relay server (section 6 of `docs/2026-12-07-relay-design.md`).
//!
//! The relay authenticates each connection with a token, keeps the list of
//! connected agents of each project, and copies bytes between relay clients
//! and agents. It does not understand the secure channel or Postgres.

#![warn(missing_docs)]

mod config;
mod run;
mod server;
mod tokens;

pub use config::{ConfigError, RelayConfig, TokenConfig};
pub use run::{bind, load_config, run};
pub use server::{OpenError, RelayServer};
pub use tokens::{AgentEvents, ProjectId, StaticTokens, TokenRecord, TokenStore};
