//! The relay with a config file, on the TCP transport. The binary `ductkit-relay` uses it (section 13).

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ductkit_relay_transport::{ServerCertificate, TcpListener, TcpListenerConfig};

use crate::config::RelayConfig;
use crate::server::RelayServer;

/// Reads the config file at `path`.
///
/// The error tells the path, and why the file cannot be read or is not correct.
/// For a file that is not correct, the kind of the error is `InvalidData`.
pub fn load_config(path: &Path) -> io::Result<RelayConfig> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot read {}: {error}", path.display()),
        )
    })?;
    RelayConfig::from_toml(&text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", path.display()),
        )
    })
}

/// Makes the relay of `config` and binds its TCP listener.
///
/// It fails if a token record, the certificate, the private key or the listen address is not correct.
/// Give the listener to `RelayServer::serve`.
///
/// It also starts a task that checks the certificate files at each
/// `cert_check_interval_secs`. When they change, new connections get the new certificate.
/// The task ends after the listener and its connections are dropped.
pub async fn bind(config: &RelayConfig) -> io::Result<(RelayServer, TcpListener)> {
    let tokens = config
        .static_tokens()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let certificate = ServerCertificate::from_files(&config.cert_path, &config.key_path)?;
    let listener_config = TcpListenerConfig::with_certificate(config.listen, certificate.clone());
    let listener = TcpListener::bind(listener_config).await.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot listen on {}: {error}", config.listen),
        )
    })?;
    #[expect(
        clippy::disallowed_methods,
        reason = "not in the supervision tree yet: this crate runs in a separate process"
    )]
    tokio::spawn(certificate.watch_files(
        config.cert_path.clone(),
        config.key_path.clone(),
        Duration::from_secs(config.cert_check_interval_secs),
    ));
    tracing::info!(
        address = %listener.local_addr(),
        tokens = config.tokens.len(),
        "the relay listens"
    );
    Ok((RelayServer::new(Arc::new(tokens)), listener))
}

/// Runs the relay of `config` on the TCP transport.
///
/// It returns only if the relay cannot start. Else it serves with no end.
pub async fn run(config: RelayConfig) -> io::Result<()> {
    let (server, listener) = bind(&config).await?;
    server.serve(listener).await;
    Ok(())
}
