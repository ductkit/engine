//! The config of a relay with a config file (section 13).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::Deserialize;

use crate::tokens::{ProjectId, StaticTokens, TokenRecord};

/// The config of a relay binary. It is read from a TOML file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    /// The address to listen on.
    pub listen: SocketAddr,
    /// The path of the TLS certificate chain (PEM).
    pub cert_path: PathBuf,
    /// The path of the TLS private key (PEM).
    pub key_path: PathBuf,
    /// The time between two checks of the certificate files, in seconds. When the
    /// files change, the relay uses the new certificate for new connections.
    /// The default is 300 (5 minutes).
    #[serde(default = "default_cert_check_interval_secs")]
    pub cert_check_interval_secs: u64,
    /// The token records.
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,
}

/// One token record in the config file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenConfig {
    /// The public token ID.
    pub token_id: String,
    /// The project of the token.
    pub project: String,
    /// The SHA-256 hash of the agent auth key, as 64 lowercase hexadecimal characters.
    pub agent_auth_hash: String,
    /// The SHA-256 hash of the engine auth key, as 64 lowercase hexadecimal characters.
    pub engine_auth_hash: String,
}

/// The error for a config file that is not correct.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// The text is not correct TOML, or it does not match the config.
    #[error("the relay config is not correct: {0}")]
    Toml(#[from] toml::de::Error),
    /// A hash is not 64 lowercase hexadecimal characters.
    #[error("the {field} of token {token_id:?} is not 64 lowercase hexadecimal characters")]
    BadHash {
        /// The token ID of the record.
        token_id: String,
        /// The name of the field.
        field: &'static str,
    },
    /// Two records have the same token ID.
    #[error("the token {0:?} occurs more than one time")]
    DuplicateToken(String),
    /// The time between two checks of the certificate files is zero.
    #[error("cert_check_interval_secs must be 1 or more")]
    ZeroCertCheckInterval,
}

fn default_cert_check_interval_secs() -> u64 {
    300
}

impl RelayConfig {
    /// Reads the config from the text of a TOML file and checks the token records.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let config: RelayConfig = toml::from_str(text)?;
        if config.cert_check_interval_secs == 0 {
            return Err(ConfigError::ZeroCertCheckInterval);
        }
        config.static_tokens()?;
        Ok(config)
    }

    /// Makes the token store from the token records of the config.
    pub fn static_tokens(&self) -> Result<StaticTokens, ConfigError> {
        let mut records = HashMap::new();
        for token in &self.tokens {
            let hash = |field: &'static str, text: &str| {
                decode_hash(text).ok_or_else(|| ConfigError::BadHash {
                    token_id: token.token_id.clone(),
                    field,
                })
            };
            let record = TokenRecord {
                project: ProjectId(token.project.clone()),
                agent_auth_hash: hash("agent_auth_hash", &token.agent_auth_hash)?,
                engine_auth_hash: hash("engine_auth_hash", &token.engine_auth_hash)?,
            };
            if records.insert(token.token_id.clone(), record).is_some() {
                return Err(ConfigError::DuplicateToken(token.token_id.clone()));
            }
        }
        Ok(StaticTokens::new(records))
    }
}

/// Reads a hash from 64 lowercase hexadecimal characters.
fn decode_hash(text: &str) -> Option<[u8; 32]> {
    let lower = text
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !lower {
        return None;
    }
    let mut hash = [0u8; 32];
    hex::decode_to_slice(text, &mut hash).ok()?;
    Some(hash)
}
