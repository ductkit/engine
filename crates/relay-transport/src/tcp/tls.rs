//! The TLS configuration of the TCP transport: TLS 1.3 only, with the ALPN
//! protocol of the relay.

use std::io;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig};

use super::ALPN;
use super::certificate::ServerCertificate;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Reads each certificate in a PEM text.
fn certificates(pem: &[u8], what: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let certificates = rustls_pemfile::certs(&mut &pem[..])
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| invalid(format!("the {what} is not valid PEM: {error}")))?;
    if certificates.is_empty() {
        return Err(invalid(format!("the {what} holds no certificate")));
    }
    Ok(certificates)
}

/// Makes the client config. With no root certificate, it trusts the public web roots.
pub(crate) fn client_config(root_certificate_pem: Option<&[u8]>) -> io::Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    match root_certificate_pem {
        Some(pem) => {
            for certificate in certificates(pem, "root certificate")? {
                roots
                    .add(certificate)
                    .map_err(|error| invalid(format!("a bad root certificate: {error}")))?;
            }
        }
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    }
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| invalid(error.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    Ok(config)
}

/// Reads a certificate chain and its private key in PEM, and checks that they match.
pub(crate) fn certified_key(chain_pem: &[u8], key_pem: &[u8]) -> io::Result<CertifiedKey> {
    let chain = certificates(chain_pem, "certificate chain")?;
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut &key_pem[..])
        .map_err(|error| invalid(format!("the private key is not valid PEM: {error}")))?
        .ok_or_else(|| invalid("the private key PEM holds no private key"))?;
    CertifiedKey::from_der(chain, key, &provider())
        .map_err(|error| invalid(format!("a bad certificate or key: {error}")))
}

/// Makes the server config. Each handshake uses the current value of `certificate`.
pub(crate) fn server_config(certificate: ServerCertificate) -> io::Result<ServerConfig> {
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| invalid(error.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(certificate.resolver()));
    config.alpn_protocols = vec![ALPN.to_vec()];
    Ok(config)
}

/// Fails unless the handshake agreed on the ALPN protocol of the relay.
pub(crate) fn check_alpn(protocol: Option<&[u8]>) -> io::Result<()> {
    if protocol == Some(ALPN) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the other side does not speak the ALPN protocol ductkit-relay/1",
        ))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use rustls::pki_types::ServerName;
    use rustls::{ClientConnection, NamedGroup, ServerConnection};

    use super::*;

    /// Runs a TLS handshake in memory between the client config and the server config.
    fn handshake() -> (ClientConnection, ServerConnection) {
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["relay.test".to_string()]).unwrap();
        let certificate = params.self_signed(&key).unwrap();
        let chain_pem = certificate.pem().into_bytes();
        let key_pem = key.serialize_pem().into_bytes();

        let server_certificate = ServerCertificate::from_pem(&chain_pem, &key_pem).unwrap();
        let server = Arc::new(server_config(server_certificate).unwrap());
        let client = Arc::new(client_config(Some(&chain_pem)).unwrap());

        let name = ServerName::try_from("relay.test").unwrap();
        let mut client = ClientConnection::new(client, name).unwrap();
        let mut server = ServerConnection::new(server).unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            let mut bytes = Vec::new();
            client.write_tls(&mut bytes).unwrap();
            server.read_tls(&mut &bytes[..]).unwrap();
            server.process_new_packets().unwrap();
            bytes.clear();
            server.write_tls(&mut bytes).unwrap();
            client.read_tls(&mut &bytes[..]).unwrap();
            client.process_new_packets().unwrap();
        }
        (client, server)
    }

    /// The transport uses the hybrid post-quantum key exchange X25519MLKEM768
    /// (ML-KEM, FIPS 203), with no HelloRetryRequest (design section 5.1).
    #[test]
    fn the_handshake_uses_the_post_quantum_key_exchange() {
        let (client, server) = handshake();
        for side in [
            client.negotiated_key_exchange_group(),
            server.negotiated_key_exchange_group(),
        ] {
            assert_eq!(
                side.map(|group| group.name()),
                Some(NamedGroup::X25519MLKEM768)
            );
        }
        assert_eq!(
            client.handshake_kind(),
            Some(rustls::HandshakeKind::Full),
            "the client must offer X25519MLKEM768 first, so the server does not ask again"
        );
    }
}
