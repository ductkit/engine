use std::any::Any;
use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::FutureExt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::Observer;

/// An item of the queue.
enum Item<T> {
    /// An event, with the sender of the signal for `send_and_wait`.
    Event(T, Option<oneshot::Sender<()>>),
    /// A flush marker.
    Flush(oneshot::Sender<()>),
}

/// The queue is closed: its task stopped while a handle still exists.
struct Closed;

/// The identity of one queue. Each handle of a queue holds the same value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct QueueId(u64);

impl QueueId {
    fn next() -> QueueId {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        QueueId(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Returns true if the caller runs inside `observe_batch` of this queue. Then it logs an
    /// error that names `method`.
    fn is_current(self, method: &str) -> bool {
        let current = CURRENT.try_with(|queue| *queue == self).unwrap_or(false);
        if current {
            tracing::error!(
                "observe or observe_batch called {method} on its own queue. \
                 The call completes at once, because the queue task waits for the observer."
            );
        }
        current
    }
}

tokio::task_local! {
    /// The queue whose task polls the current call of `observe_batch`.
    static CURRENT: QueueId;
}

/// The function of a handle that puts an item in the queue.
type Push<E> = Arc<dyn Fn(Item<E>) -> Result<(), Closed> + Send + Sync>;

/// A handle that sends events to one observer, through one queue.
pub struct Emitter<E> {
    push: Push<E>,
    queue: QueueId,
}

// A manual impl, so that Emitter<E> is Clone for each E, also when E is not Clone.
impl<E> Clone for Emitter<E> {
    fn clone(&self) -> Self {
        Emitter {
            push: self.push.clone(),
            queue: self.queue,
        }
    }
}

impl<E> fmt::Debug for Emitter<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Emitter").finish()
    }
}

/// Waits until the queue task has given each event to the observer and stopped.
pub struct Drain {
    task: JoinHandle<()>,
    queue: QueueId,
}

impl fmt::Debug for Drain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Drain").finish()
    }
}

impl<E: Clone + fmt::Debug + Send + 'static> Emitter<E> {
    /// Starts the queue task on the current Tokio runtime. Panics outside a runtime.
    pub fn new(observer: Arc<dyn Observer<E>>) -> (Emitter<E>, Drain) {
        let (sender, receiver) = mpsc::unbounded_channel::<Item<E>>();
        let queue = QueueId::next();
        let max_batch = observer.max_batch().max(1);
        #[expect(
            clippy::disallowed_methods,
            reason = "the Drain owns the queue task; Engine::start awaits Drain::wait"
        )]
        let task = tokio::spawn(run(observer, receiver, max_batch, queue));
        let push: Push<E> = Arc::new(move |item| {
            sender.send(item).map_err(|error| {
                match error.0 {
                    Item::Event(event, _) => tracing::error!(
                        ?event,
                        "the event queue is closed, so the observer does not get the event"
                    ),
                    Item::Flush(_) => tracing::error!(
                        "the event queue is closed, so it does not get a flush marker"
                    ),
                }
                Closed
            })
        });
        (Emitter { push, queue }, Drain { task, queue })
    }
}

impl<E: Send + 'static> Emitter<E> {
    /// Puts the event in the queue and returns at once. It never blocks.
    pub fn send(&self, event: E) {
        let _ = (self.push)(Item::Event(event, None));
    }

    /// Puts the event in the queue now. The future completes when `observe_batch` has returned
    /// for the batch that holds this event.
    ///
    /// The method finds a call from inside `observe` or `observe_batch` of its own queue
    /// when it is called, not when the future is polled. It does not find a future that you
    /// make outside the observer and await inside it.
    pub fn send_and_wait(&self, event: E) -> impl Future<Output = ()> + Send + use<E> {
        let (signal, done) = oneshot::channel();
        let pushed = (self.push)(Item::Event(event, Some(signal))).is_ok();
        let done = (pushed && !self.queue.is_current("send_and_wait")).then_some(done);
        async move {
            if let Some(done) = done {
                let _ = done.await;
            }
        }
    }

    /// Puts a flush marker in the queue now. The future completes when `observe_batch` has
    /// returned for each event that was in the queue before the marker.
    ///
    /// The method finds a call from inside `observe` or `observe_batch` of its own queue
    /// when it is called, not when the future is polled. It does not find a future that you
    /// make outside the observer and await inside it.
    pub fn flush(&self) -> impl Future<Output = ()> + Send + use<E> {
        let (signal, done) = oneshot::channel();
        let pushed = (self.push)(Item::Flush(signal)).is_ok();
        let done = (pushed && !self.queue.is_current("flush")).then_some(done);
        async move {
            if let Some(done) = done {
                let _ = done.await;
            }
        }
    }

    /// A handle for a child event type. It uses the same queue and the same observer.
    pub fn map<F: Send + 'static>(&self, f: impl Fn(F) -> E + Send + Sync + 'static) -> Emitter<F> {
        let parent = self.push.clone();
        let push: Push<F> = Arc::new(move |item| {
            parent(match item {
                Item::Event(event, signal) => Item::Event(f(event), signal),
                Item::Flush(signal) => Item::Flush(signal),
            })
        });
        Emitter {
            push,
            queue: self.queue,
        }
    }
}

impl Drain {
    /// Completes when each `Emitter` of this queue (the clones and the mapped handles) is
    /// dropped, and the observer has received each event of the queue.
    pub async fn wait(self) {
        if self.queue.is_current("Drain::wait") {
            return;
        }
        if let Err(error) = self.task.await {
            tracing::error!(%error, "the event queue task stopped before it delivered each event");
        }
    }
}

/// The queue task. It gives the events to the observer in batches, and signals the waiters
/// after each batch. It stops when each handle is dropped and the queue is empty.
async fn run<E: Clone + fmt::Debug + Send + 'static>(
    observer: Arc<dyn Observer<E>>,
    mut receiver: mpsc::UnboundedReceiver<Item<E>>,
    max_batch: usize,
    queue: QueueId,
) {
    let mut items = Vec::new();
    while receiver.recv_many(&mut items, max_batch).await > 0 {
        let mut events = Vec::new();
        let mut signals = Vec::new();
        for item in items.drain(..) {
            match item {
                Item::Event(event, signal) => {
                    events.push(event);
                    signals.extend(signal);
                }
                Item::Flush(signal) => signals.push(signal),
            }
        }
        if !events.is_empty() {
            let copy = events.clone();
            let call = CURRENT.scope(queue, observer.observe_batch(events));
            if let Err(panic) = AssertUnwindSafe(call).catch_unwind().await {
                tracing::error!(
                    panic = panic_message(&*panic),
                    events = ?copy,
                    "observe_batch panicked. The observer can have lost these events."
                );
            }
        }
        for signal in signals {
            let _ = signal.send(());
        }
    }
}

/// The text of a panic, if it has one.
fn panic_message(panic: &(dyn Any + Send)) -> &str {
    if let Some(text) = panic.downcast_ref::<&str>() {
        text
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text
    } else {
        "a panic with no text"
    }
}
