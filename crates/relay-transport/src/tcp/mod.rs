//! The TCP transport: TLS 1.3 over TCP, with HTTP/2 streams (design section 5.1).

mod certificate;
mod mux;
mod proxy;
mod socket;
mod stream;
mod tls;

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ductkit_relay_proto::{Listener, Transport};
use rustls::pki_types::ServerName;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::{CancellationToken, DropGuard};

pub use certificate::ServerCertificate;
use mux::KeepAlive;
pub use mux::TcpConnection;
pub use stream::MuxStream;

/// The ALPN protocol of the relay.
pub const ALPN: &[u8] = b"ductkit-relay/1";

/// The time limit of `TcpTransport::connect`: the TCP connection, the proxy, the TLS handshake and the HTTP/2 handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// The time limit of the TLS handshake and the HTTP/2 preface of one accepted connection.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The wait after a failed TCP accept, for example when the process has no free file handles.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// The number of connections that wait for `TcpListener::accept`.
const ACCEPT_QUEUE: usize = 64;

/// The config of the dialing side: the agent and the relay client.
#[derive(Clone, Debug)]
pub struct TcpTransportConfig {
    /// The host name or the IP address of the relay. If `tls_name` is `None`, the transport
    /// also checks the relay certificate against it.
    pub host: String,
    /// The TCP port of the relay, usually 443.
    pub port: u16,
    /// The root certificates in PEM, for a relay with a private certificate.
    /// If this is `None`, the transport trusts the public web roots.
    pub root_certificate_pem: Option<Vec<u8>>,
    /// The address of an HTTP proxy: `host:port` or `http://host:port`.
    /// If this is set, the transport connects through the proxy with `CONNECT`.
    pub proxy: Option<String>,
    /// The name that the relay certificate must have, if it is not `host`. The transport
    /// sends this name in the TLS handshake (SNI), and connects to `host`. Use it to
    /// connect to one relay instance by its IP address.
    pub tls_name: Option<String>,
    keep_alive: KeepAlive,
}

impl TcpTransportConfig {
    /// Makes a config for the relay at `host:port`, with the public web roots and no proxy.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        TcpTransportConfig {
            host: host.into(),
            port,
            root_certificate_pem: None,
            proxy: None,
            tls_name: None,
            keep_alive: KeepAlive::default(),
        }
    }

    /// Changes the keep-alive times. Only tests use this. The default is 15 s and 30 s.
    #[doc(hidden)]
    pub fn set_keep_alive(&mut self, interval: Duration, timeout: Duration) {
        self.keep_alive = KeepAlive { interval, timeout };
    }
}

/// The dialing side of the TCP transport.
#[derive(Clone)]
pub struct TcpTransport {
    connector: TlsConnector,
    server_name: ServerName<'static>,
    host: String,
    port: u16,
    proxy: Option<String>,
    keep_alive: KeepAlive,
}

impl fmt::Debug for TcpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpTransport")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("proxy", &self.proxy)
            .finish_non_exhaustive()
    }
}

impl TcpTransport {
    /// Makes a transport. It fails if the TLS name, the root certificate or the proxy address is not valid.
    pub fn new(config: TcpTransportConfig) -> io::Result<Self> {
        let tls = tls::client_config(config.root_certificate_pem.as_deref())?;
        let name = config.tls_name.as_ref().unwrap_or(&config.host);
        let server_name = ServerName::try_from(name.clone()).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("the relay TLS name {name:?} is not valid: {error}"),
            )
        })?;
        let proxy = config
            .proxy
            .as_deref()
            .map(proxy::proxy_authority)
            .transpose()?;
        Ok(TcpTransport {
            connector: TlsConnector::from(Arc::new(tls)),
            server_name,
            host: config.host,
            port: config.port,
            proxy,
            keep_alive: config.keep_alive,
        })
    }

    async fn dial(&self) -> io::Result<TcpConnection> {
        let socket = match &self.proxy {
            Some(proxy) => {
                let mut socket = tokio::net::TcpStream::connect(proxy.as_str()).await?;
                proxy::connect_tunnel(&mut socket, &self.host, self.port).await?;
                socket
            }
            None => tokio::net::TcpStream::connect((self.host.as_str(), self.port)).await?,
        };
        socket.set_nodelay(true)?;
        let stream = self
            .connector
            .connect(self.server_name.clone(), socket)
            .await?;
        tls::check_alpn(stream.get_ref().1.alpn_protocol())?;
        tracing::debug!(host = %self.host, port = self.port, "connected to the relay");
        mux::start_dialer(stream, self.keep_alive).await
    }
}

#[async_trait]
impl Transport for TcpTransport {
    type Connection = TcpConnection;

    async fn connect(&self) -> io::Result<TcpConnection> {
        timeout(CONNECT_TIMEOUT, self.dial()).await.map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "the connection to the relay timed out",
            )
        })?
    }
}

/// The config of the listening side: the relay.
#[derive(Clone)]
pub struct TcpListenerConfig {
    /// The address to listen on. Port 0 picks a free port.
    pub bind: SocketAddr,
    /// The certificate chain of the relay in PEM. The first certificate is the relay's own.
    pub certificate_chain_pem: Vec<u8>,
    /// The private key of the relay certificate in PEM.
    pub private_key_pem: Vec<u8>,
    /// The certificate of [`with_certificate`](Self::with_certificate). If it is set, the
    /// listener uses it, and not the two PEM fields.
    certificate: Option<ServerCertificate>,
    keep_alive: KeepAlive,
}

impl fmt::Debug for TcpListenerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpListenerConfig")
            .field("bind", &self.bind)
            .field("private_key_pem", &"<hidden>")
            .finish_non_exhaustive()
    }
}

impl TcpListenerConfig {
    /// Makes a config from the PEM bytes of a certificate chain and of its private key.
    pub fn new(bind: SocketAddr, certificate_chain_pem: Vec<u8>, private_key_pem: Vec<u8>) -> Self {
        TcpListenerConfig {
            bind,
            certificate_chain_pem,
            private_key_pem,
            certificate: None,
            keep_alive: KeepAlive::default(),
        }
    }

    /// Makes a config with a certificate that can change while the listener runs.
    /// Keep a clone of `certificate`, and call [`ServerCertificate::replace`] on it.
    pub fn with_certificate(bind: SocketAddr, certificate: ServerCertificate) -> Self {
        TcpListenerConfig {
            certificate: Some(certificate),
            ..Self::new(bind, Vec::new(), Vec::new())
        }
    }

    /// Makes a config from two PEM files: the certificate chain and its private key.
    pub fn from_files(
        bind: SocketAddr,
        certificate_chain_path: impl AsRef<Path>,
        private_key_path: impl AsRef<Path>,
    ) -> io::Result<Self> {
        let read = |path: &Path| {
            std::fs::read(path).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot read {}: {error}", path.display()),
                )
            })
        };
        Ok(Self::new(
            bind,
            read(certificate_chain_path.as_ref())?,
            read(private_key_path.as_ref())?,
        ))
    }

    /// Changes the keep-alive times. Only tests use this. The default is 15 s and 30 s.
    #[doc(hidden)]
    pub fn set_keep_alive(&mut self, interval: Duration, timeout: Duration) {
        self.keep_alive = KeepAlive { interval, timeout };
    }
}

/// The listening side of the TCP transport.
///
/// A background task accepts TCP connections and does the TLS handshakes.
/// Drop the listener to stop it. The connections that it gave stay open.
pub struct TcpListener {
    local_addr: SocketAddr,
    connections: mpsc::Receiver<TcpConnection>,
    _stop: DropGuard,
}

impl fmt::Debug for TcpListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpListener")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl TcpListener {
    /// Listens on the address of the config. It fails if the certificate or the key is not valid.
    pub async fn bind(config: TcpListenerConfig) -> io::Result<Self> {
        let certificate = match config.certificate {
            Some(certificate) => certificate,
            None => {
                ServerCertificate::from_pem(&config.certificate_chain_pem, &config.private_key_pem)?
            }
        };
        let tls = tls::server_config(certificate)?;
        let acceptor = TlsAcceptor::from(Arc::new(tls));
        let socket = tokio::net::TcpListener::bind(config.bind).await?;
        let local_addr = socket.local_addr()?;
        let stop = CancellationToken::new();
        let (sender, connections) = mpsc::channel(ACCEPT_QUEUE);
        #[expect(
            clippy::disallowed_methods,
            reason = "not in the supervision tree yet: a connection or a listener of the transport owns this task"
        )]
        tokio::spawn(accept_loop(
            socket,
            acceptor,
            sender,
            config.keep_alive,
            stop.clone(),
        ));
        Ok(TcpListener {
            local_addr,
            connections,
            _stop: stop.drop_guard(),
        })
    }

    /// Returns the address that the listener listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

#[async_trait]
impl Listener for TcpListener {
    type Connection = TcpConnection;

    async fn accept(&mut self) -> io::Result<TcpConnection> {
        self.connections
            .recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "the listener is stopped"))
    }
}

async fn accept_loop(
    socket: tokio::net::TcpListener,
    acceptor: TlsAcceptor,
    sender: mpsc::Sender<TcpConnection>,
    keep_alive: KeepAlive,
    stop: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = stop.cancelled() => return,
            accepted = socket.accept() => accepted,
        };
        match accepted {
            Ok((tcp, peer)) => {
                let acceptor = acceptor.clone();
                let sender = sender.clone();
                let stop = stop.clone();
                #[expect(
                    clippy::disallowed_methods,
                    reason = "not in the supervision tree yet: a connection or a listener of the transport owns this task"
                )]
                tokio::spawn(async move {
                    tokio::select! {
                        _ = stop.cancelled() => {}
                        _ = handshake(tcp, peer, acceptor, sender, keep_alive) => {}
                    }
                });
            }
            Err(error) => {
                tracing::warn!(%error, "cannot accept a TCP connection");
                tokio::time::sleep(ACCEPT_RETRY).await;
            }
        }
    }
}

async fn handshake(
    tcp: tokio::net::TcpStream,
    peer: SocketAddr,
    acceptor: TlsAcceptor,
    sender: mpsc::Sender<TcpConnection>,
    keep_alive: KeepAlive,
) {
    let result = timeout(HANDSHAKE_TIMEOUT, async {
        tcp.set_nodelay(true)?;
        let stream = acceptor.accept(tcp).await?;
        tls::check_alpn(stream.get_ref().1.alpn_protocol())?;
        mux::start_listener(stream, keep_alive).await
    })
    .await
    .unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the TLS handshake or the HTTP/2 preface timed out",
        ))
    });
    match result {
        Ok(connection) => {
            tracing::debug!(%peer, "accepted a connection");
            let _ = sender.send(connection).await;
        }
        Err(error) => tracing::debug!(%peer, %error, "refused a connection"),
    }
}
