//! Contract suites that every implementation of a port must pass.

pub mod datastore;
pub mod lock;
pub mod notify;
pub mod target;

use std::future::Future;
use std::pin::Pin;

use tokio::runtime::{Handle, RuntimeFlavor};

pub(crate) type Job<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runs the jobs on separate OS threads at the same time, so that races can really
/// happen, and returns the results in job order. Needs a multi-thread runtime and
/// panics on a current-thread one. A job's panic propagates with its original payload,
/// so no job may wait for a signal that a panicking sibling would never send.
pub(crate) async fn in_parallel<'a, T: Send>(jobs: Vec<Job<'a, T>>) -> Vec<T> {
    let handle = Handle::current();
    assert!(
        handle.runtime_flavor() != RuntimeFlavor::CurrentThread,
        "contract suites need a multi-thread runtime: use #[tokio::test(flavor = \"multi_thread\")]"
    );
    tokio::task::block_in_place(|| {
        std::thread::scope(|s| {
            let threads: Vec<_> = jobs
                .into_iter()
                .map(|job| {
                    let handle = handle.clone();
                    s.spawn(move || handle.block_on(job))
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
                .collect()
        })
    })
}
