use std::fmt;

use tokio::sync::watch;

/// The secrets that the engine uses.
#[derive(Clone, PartialEq, Eq)]
pub struct Secrets {
    /// The Stripe secret key (`sk_...`).
    pub stripe_secret_key: String,
}

/// The `Debug` output does not show the values of the secrets.
impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Secrets")
            .field("stripe_secret_key", &"<redacted>")
            .finish()
    }
}

/// Gives the engine its secrets.
#[async_trait::async_trait]
pub trait SecretStore: Send + Sync + 'static {
    /// Returns a receiver that holds the current secrets.
    ///
    /// The store sends a new value on the channel each time a secret changes (for example,
    /// when a key rotates).
    async fn subscribe(&self) -> watch::Receiver<Secrets>;
}
