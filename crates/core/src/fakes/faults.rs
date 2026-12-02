//! Fault injection shared by the fakes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::error::PortError;

#[derive(Default)]
struct State {
    calls: u64,
    queued: VecDeque<PortError>,
}

/// Counts calls and fails the next N of them with a queued error. A gate can hold
/// calls until released, deterministically: no clock and no real sleep.
#[derive(Clone)]
pub struct Faults {
    state: Arc<Mutex<State>>,
    /// True while held.
    gate: Arc<watch::Sender<bool>>,
}

impl Default for Faults {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            gate: Arc::new(watch::channel(false).0),
        }
    }
}

impl Faults {
    /// Make every later `check` wait until `release`.
    pub fn hold(&self) {
        self.gate.send_replace(true);
    }

    /// Let held and later `check` calls through.
    pub fn release(&self) {
        self.gate.send_replace(false);
    }

    /// Make the next `n` calls to `check` return `error`.
    pub fn fail_next(&self, n: u32, error: PortError) {
        let mut s = self.state.lock().unwrap();
        for _ in 0..n {
            s.queued.push_back(error.clone());
        }
    }

    /// Number of `check` calls so far.
    pub fn calls(&self) -> u64 {
        self.state.lock().unwrap().calls
    }

    /// Count the call, wait while the gate is held, then return the next queued error
    /// if any.
    pub async fn check(&self) -> Result<(), PortError> {
        self.state.lock().unwrap().calls += 1;
        let mut gate = self.gate.subscribe();
        // The sender lives in `self`, so the channel cannot close while we wait.
        let _ = gate.wait_for(|held| !*held).await;
        match self.state.lock().unwrap().queued.pop_front() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::PortErrorKind;

    #[tokio::test]
    async fn faults_fail_the_next_n_calls_then_pass() {
        let f = Faults::default();
        f.fail_next(2, PortError::new(PortErrorKind::Timeout, "t"));
        assert!(f.check().await.is_err());
        assert!(f.check().await.is_err());
        assert!(f.check().await.is_ok());
        assert_eq!(f.calls(), 3);
    }
}
