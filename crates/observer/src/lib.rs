//! The observer of the engine's events, and the queue that sends the events to it. Each part
//! of the system gets an [`Emitter`] for its own event type. All the emitters of one queue give
//! their events to one [`Observer`], in one order. The design is
//! `docs/2026-12-13-observer-design.md`.
//!
//! # Rules for `observe` and `observe_batch`
//!
//! 1. `observe` and `observe_batch` must not call [`Emitter::send_and_wait`] or
//!    [`Emitter::flush`] on their own queue, and must not await their own [`Drain::wait`]. The
//!    queue task waits for them, so these calls never complete. The emitter finds a direct call
//!    of this type. Then it logs an error, and the call completes at once.
//! 2. They must not wait for a part that can wait in `send_and_wait` on the same queue. Examples
//!    are a Stripe client request, or a `get` of the relay pool. The emitter cannot find this
//!    case. It also cannot find two queues that wait for each other, through the observer of
//!    each queue.
//! 3. The observer must not hold an `Emitter` of its own queue. The queue task owns the
//!    observer, so `Drain::wait` then never completes.

mod emitter;
#[cfg(feature = "testing")]
pub mod testing;

pub use emitter::{Drain, Emitter};

/// The attribute for each implementation of [`Observer`]. This crate re-exports it.
pub use async_trait::async_trait;

/// Receives the events. The host implements it, for example to write each event to a
/// database.
///
/// Read the rules in the [crate documentation](crate) before you implement it.
#[async_trait]
pub trait Observer<E: Send + 'static>: Send + Sync + 'static {
    /// Receives one event.
    async fn observe(&self, event: E);

    /// Receives the events that waited in the queue, in their order. By default, it calls
    /// `observe` for each event, in order. A host that writes batches overrides it.
    ///
    /// If you override this method, also override [`Observer::max_batch`]. Its default is 1,
    /// so without that override each batch has one event.
    async fn observe_batch(&self, events: Vec<E>) {
        for event in events {
            self.observe(event).await;
        }
    }

    /// The largest number of items that the queue task takes for one call of
    /// `observe_batch`. The default is 1, so a host that writes each event at once gets
    /// batches of one event. A value of 0 counts as 1.
    ///
    /// If you override [`Observer::observe_batch`], raise this value, for example to 500.
    /// The queue task reads it one time, when `Emitter::new` starts the task.
    fn max_batch(&self) -> usize {
        1
    }
}

/// An observer that does nothing with the events. Use it when you do not want the events of a
/// part, for example of the rate limiter.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ignore;

#[async_trait]
impl<E: Send + 'static> Observer<E> for Ignore {
    async fn observe(&self, _event: E) {}
}
