//! The connection to Postgres, with TLS for each `sslmode`.

use std::fs::File;
use std::io::{self, BufReader};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use ductkit_relay_proto::Duplex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

use crate::{PostgresConfig, SslMode};

/// The request code of an `SSLRequest`.
pub(crate) const SSL_REQUEST_CODE: u32 = 80877103;

/// The TLS client configs of the agent. The agent makes them one time.
pub(crate) struct TlsConfigs {
    /// For `prefer` and `require`: TLS with no certificate check.
    no_check: Arc<ClientConfig>,
    /// For `verify-full`: TLS with a check of the chain and the host name.
    /// It is an error if the root certificates cannot be read.
    verify_full: Result<Arc<ClientConfig>, String>,
}

/// Returns the crypto provider of the agent.
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

impl TlsConfigs {
    /// Makes the configs for the Postgres config.
    pub(crate) fn new(config: &PostgresConfig) -> Self {
        let no_check = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .expect("the aws-lc-rs provider supports the default TLS versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateCheck(provider())))
            .with_no_client_auth();
        let verify_full = if config.sslmode == SslMode::VerifyFull {
            root_store(config).map(|roots| {
                Arc::new(
                    ClientConfig::builder_with_provider(provider())
                        .with_safe_default_protocol_versions()
                        .expect("the aws-lc-rs provider supports the default TLS versions")
                        .with_root_certificates(roots)
                        .with_no_client_auth(),
                )
            })
        } else {
            Err("the sslmode is not verify-full".to_string())
        };
        if let (SslMode::VerifyFull, Err(error)) = (config.sslmode, &verify_full) {
            tracing::error!(%error, "the agent cannot read the root certificates for Postgres");
        }
        TlsConfigs {
            no_check: Arc::new(no_check),
            verify_full,
        }
    }
}

/// Returns the root certificates: the file `sslrootcert` if it is set, else the web roots.
fn root_store(config: &PostgresConfig) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    match &config.sslrootcert {
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        Some(path) => {
            let file = File::open(path)
                .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
            for cert in rustls_pemfile::certs(&mut BufReader::new(file)) {
                let cert =
                    cert.map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                roots.add(cert).map_err(|error| {
                    format!("cannot use a certificate of {}: {error}", path.display())
                })?;
            }
            if roots.is_empty() {
                return Err(format!("{} has no certificate", path.display()));
            }
        }
    }
    Ok(roots)
}

/// The time limit to connect to Postgres: the TCP connection, the `SSLRequest` and the TLS
/// handshake. It is less than the 10 seconds that the engine gives each agent. So the
/// engine gets the error of the agent, and not a timeout of its own.
const CONNECT_TIME: Duration = Duration::from_secs(5);

/// Opens a connection to Postgres with the configured `sslmode`.
///
/// It fails with the kind `TimedOut` if Postgres does not answer in 5 seconds.
pub(crate) async fn connect(
    config: &PostgresConfig,
    tls: &TlsConfigs,
) -> io::Result<Box<dyn Duplex>> {
    timeout(CONNECT_TIME, connect_with_no_limit(config, tls))
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Postgres does not answer in 5 seconds",
            ))
        })
}

/// Does the work of [`connect`], with no time limit.
async fn connect_with_no_limit(
    config: &PostgresConfig,
    tls: &TlsConfigs,
) -> io::Result<Box<dyn Duplex>> {
    let mut tcp = TcpStream::connect((config.host.as_str(), config.port)).await?;
    tcp.set_nodelay(true)?;
    if config.sslmode == SslMode::Disable {
        return Ok(Box::new(tcp));
    }
    let mut request = 8u32.to_be_bytes().to_vec();
    request.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
    tcp.write_all(&request).await?;
    // Read exactly one byte, so that no byte from the server comes before the TLS handshake.
    match (tcp.read_u8().await?, config.sslmode) {
        (b'S', SslMode::VerifyFull) => {
            let tls_config = tls.verify_full.clone().map_err(io::Error::other)?;
            let name = ServerName::try_from(config.host.clone()).map_err(io::Error::other)?;
            let stream = TlsConnector::from(tls_config).connect(name, tcp).await?;
            Ok(Box::new(stream))
        }
        (b'S', _) => {
            // No certificate check, so a host name that is not a valid DNS name is not an error.
            let name = ServerName::try_from(config.host.clone()).unwrap_or(ServerName::IpAddress(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED).into(),
            ));
            let stream = TlsConnector::from(tls.no_check.clone())
                .connect(name, tcp)
                .await?;
            Ok(Box::new(stream))
        }
        (b'N', SslMode::Prefer) => Ok(Box::new(tcp)),
        (b'N', _) => Err(io::Error::other("the Postgres server does not support TLS")),
        (other, _) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the Postgres server answers the SSLRequest with the byte {other}"),
        )),
    }
}

/// A certificate verifier that accepts each certificate. It still checks the handshake signatures.
#[derive(Debug)]
struct NoCertificateCheck(Arc<CryptoProvider>);

impl ServerCertVerifier for NoCertificateCheck {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
