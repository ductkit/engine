//! Fault injection shared by the fakes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::error::PortError;

#[derive(Default)]
struct State {
    calls: u64,
    queued: VecDeque<PortError>,
}

/// Counts calls and fails the next N of them with a queued error.
#[derive(Clone, Default)]
pub struct Faults {
    state: Arc<Mutex<State>>,
}

impl Faults {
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

    /// Count the call; return the next queued error if any.
    pub async fn check(&self) -> Result<(), PortError> {
        let mut s = self.state.lock().unwrap();
        s.calls += 1;
        match s.queued.pop_front() {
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
