/// An event that the engine sends to its [`Observer`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// The engine started.
    Started,
    /// The engine stopped, because its cancellation token was cancelled.
    Stopped,
}

/// Receives the events of the engine. Use it for logging, the audit trail and billing.
#[async_trait::async_trait]
pub trait Observer: Send + Sync + 'static {
    /// Receives one event. The engine waits for this function to return.
    async fn observe(&self, event: Event);
}
