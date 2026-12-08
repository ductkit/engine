//! The `[relay]` table of the config file, and the TCP transport of the agent binary.
//!
//! Section 8.2 of the design puts the address of the relay in the transport, not in `AgentConfig`.
//! So only the binary reads this table. `AgentConfig::from_toml` ignores it.

use std::io;
use std::path::PathBuf;

use ductkit_relay_transport::{TcpTransport, TcpTransportConfig};
use serde::Deserialize;

use crate::config::{ConfigError, parse_toml};

/// The `[relay]` table of the config file: how the agent binary reaches the relay.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelaySettings {
    /// The host name of the relay. The transport checks the relay certificate against it.
    pub host: String,
    /// The TCP port of the relay. The default is 443.
    #[serde(default = "default_relay_port")]
    pub port: u16,
    /// A PEM file of root certificates, for a relay with a private certificate.
    /// If it is not set, the transport trusts the public web roots.
    #[serde(default)]
    pub root_certificate: Option<PathBuf>,
}

impl RelaySettings {
    /// Reads the `[relay]` table from the TOML text of the config file.
    pub fn from_toml(text: &str) -> Result<RelaySettings, ConfigError> {
        let file: FileWithRelay = parse_toml(text)?;
        Ok(file.relay)
    }
}

/// Returns the address of the HTTP proxy from `HTTPS_PROXY`, or else from `https_proxy`.
///
/// `env` gives the value of an environment variable. An empty value counts as not set.
pub fn proxy_from_env(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["HTTPS_PROXY", "https_proxy"]
        .into_iter()
        .filter_map(env)
        .find(|value| !value.is_empty())
}

/// Makes the TCP transport to the relay of `settings`, through the HTTP proxy `proxy` if it is set.
///
/// It fails if the root certificate file cannot be read, or if a value is not valid.
/// It also fails if the proxy address has a user name or password. The error does not show the address.
pub fn tcp_transport(settings: &RelaySettings, proxy: Option<String>) -> io::Result<TcpTransport> {
    let mut config = TcpTransportConfig::new(settings.host.clone(), settings.port);
    if let Some(path) = &settings.root_certificate {
        let pem = std::fs::read(path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot read {}: {error}", path.display()),
            )
        })?;
        config.root_certificate_pem = Some(pem);
    }
    if let Some(proxy) = proxy {
        // Section 5.1: no proxy password in the first version. The error does not show the value.
        if proxy.contains('@') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the proxy address in HTTPS_PROXY has a user name or password, which is not supported",
            ));
        }
        config.proxy = Some(proxy);
    }
    TcpTransport::new(config)
}

/// The config file, as `RelaySettings::from_toml` reads it. It ignores each table except `[relay]`.
#[derive(Deserialize)]
struct FileWithRelay {
    relay: RelaySettings,
}

fn default_relay_port() -> u16 {
    443
}
