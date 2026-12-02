//! Contract suites that every implementation of a port must pass.

pub mod datastore;
pub mod lock;
pub mod target;

use std::future::Future;
use std::pin::Pin;

use tokio::runtime::{Handle, RuntimeFlavor};

pub(crate) type Job<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runs the jobs on separate OS threads at the same time when the runtime is
/// multi-threaded, so that races can actually happen. On a current-thread runtime
/// it runs them one after another instead, and the concurrency probes are weaker.
/// Results come back in job order.
pub(crate) async fn in_parallel<'a, T: Send>(jobs: Vec<Job<'a, T>>) -> Vec<T> {
    let handle = Handle::current();
    if handle.runtime_flavor() == RuntimeFlavor::CurrentThread {
        let mut out = Vec::new();
        for job in jobs {
            out.push(job.await);
        }
        return out;
    }
    tokio::task::block_in_place(|| {
        std::thread::scope(|s| {
            let threads: Vec<_> = jobs
                .into_iter()
                .map(|job| {
                    let handle = handle.clone();
                    s.spawn(move || handle.block_on(job))
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        })
    })
}
