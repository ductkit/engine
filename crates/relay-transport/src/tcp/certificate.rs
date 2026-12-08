//! The certificate of the listening side. It can change while the listener runs.

use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use super::tls;

/// A certificate chain and its private key, that a [`TcpListener`](super::TcpListener)
/// uses for each new TLS handshake.
///
/// Clones share the same value. Keep a clone, and call [`replace`](Self::replace)
/// when the certificate changes, for example after a renewal. The connections that
/// are open keep their TLS session. TLS checks the certificate only at the start of a
/// connection.
#[derive(Clone)]
pub struct ServerCertificate {
    current: Arc<RwLock<Arc<CertifiedKey>>>,
}

impl fmt::Debug for ServerCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerCertificate")
            .field("chain_length", &self.current().cert.len())
            .finish_non_exhaustive()
    }
}

impl ServerCertificate {
    /// Reads a certificate chain and its private key in PEM. The first certificate is
    /// the listener's own. It fails if the PEM is not valid, or if the key does not
    /// match the certificate.
    pub fn from_pem(chain_pem: &[u8], key_pem: &[u8]) -> io::Result<Self> {
        let key = tls::certified_key(chain_pem, key_pem)?;
        Ok(ServerCertificate {
            current: Arc::new(RwLock::new(Arc::new(key))),
        })
    }

    /// Reads a certificate chain and its private key from two PEM files.
    pub fn from_files(
        chain_path: impl AsRef<Path>,
        key_path: impl AsRef<Path>,
    ) -> io::Result<Self> {
        let (chain, key) = read_files(chain_path.as_ref(), key_path.as_ref())?;
        Self::from_pem(&chain, &key)
    }

    /// Replaces the certificate for the next TLS handshakes.
    ///
    /// It fails if the PEM is not valid, or if the key does not match the certificate.
    /// Then the old certificate stays.
    pub fn replace(&self, chain_pem: &[u8], key_pem: &[u8]) -> io::Result<()> {
        let key = Arc::new(tls::certified_key(chain_pem, key_pem)?);
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = key;
        Ok(())
    }

    /// Returns a future that reads the two files at each `interval`. When their bytes
    /// change, it replaces the certificate with them.
    ///
    /// If the new files are not valid, the future logs a warning and keeps the old
    /// certificate. A check while the files are half written can see a chain and a key
    /// that do not match. The next check sees the full files.
    ///
    /// The future does not keep the certificate. It ends at the first check after the
    /// certificate is dropped: each clone, each listener that uses it, and each
    /// connection of those listeners. Give it to `tokio::spawn`.
    ///
    /// An `interval` shorter than 10 ms is changed to 10 ms.
    pub fn watch_files(
        &self,
        chain_path: PathBuf,
        key_path: PathBuf,
        interval: Duration,
    ) -> impl Future<Output = ()> + Send + 'static {
        let interval = interval.max(MIN_WATCH_INTERVAL);
        let current = Arc::downgrade(&self.current);
        async move {
            // The bytes of the last check. Only a change of the bytes is parsed again.
            // The first check parses the files, because they can have changed after
            // the certificate was read.
            let mut seen: Option<(Vec<u8>, Vec<u8>)> = None;
            let mut read_failed = false;
            loop {
                tokio::time::sleep(interval).await;
                let Some(current) = current.upgrade() else {
                    return;
                };
                let files = match read_files(&chain_path, &key_path) {
                    Ok(files) => files,
                    Err(error) => {
                        // A missing file is usual during a renewal. Log it one time.
                        if !read_failed {
                            tracing::warn!(%error, "cannot read the certificate files");
                        }
                        read_failed = true;
                        continue;
                    }
                };
                read_failed = false;
                if seen.as_ref() == Some(&files) {
                    continue;
                }
                match tls::certified_key(&files.0, &files.1) {
                    Ok(key) => {
                        {
                            let mut current = current.write().unwrap_or_else(|e| e.into_inner());
                            // The files hold the certificate that the listener uses already.
                            if current.cert == key.cert {
                                seen = Some(files);
                                continue;
                            }
                            *current = Arc::new(key);
                        }
                        tracing::info!(
                            path = %chain_path.display(),
                            "replaced the certificate"
                        );
                    }
                    Err(error) => tracing::warn!(
                        %error,
                        path = %chain_path.display(),
                        "the new certificate files are not valid; the old certificate stays"
                    ),
                }
                seen = Some(files);
            }
        }
    }

    /// Returns the certificate for a new handshake.
    fn current(&self) -> Arc<CertifiedKey> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the `rustls` resolver that gives the current certificate.
    pub(crate) fn resolver(self) -> Resolver {
        Resolver(self)
    }
}

/// The shortest time between two checks of [`ServerCertificate::watch_files`].
const MIN_WATCH_INTERVAL: Duration = Duration::from_millis(10);

/// Gives the current certificate to each TLS handshake.
#[derive(Debug)]
pub(crate) struct Resolver(ServerCertificate);

impl ResolvesServerCert for Resolver {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.current())
    }
}

/// Reads the bytes of the two files. The error names the path.
fn read_files(chain_path: &Path, key_path: &Path) -> io::Result<(Vec<u8>, Vec<u8>)> {
    Ok((read(chain_path)?, read(key_path)?))
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot read {}: {error}", path.display()),
        )
    })
}
