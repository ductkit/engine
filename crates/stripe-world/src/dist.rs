//! Delay distributions.

use std::time::Duration;

use serde::Deserialize;

use crate::rng::SimRng;

/// How long something takes. Externally tagged in configuration, e.g.
/// `{ "Fixed": { "ms": 5 } }`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub enum Distribution {
    Fixed {
        ms: u64,
    },
    /// Median `median_ms`, 99th percentile `p99_ms`, every sample clamped to `max_ms`.
    Lognormal {
        median_ms: u64,
        p99_ms: u64,
        max_ms: u64,
    },
}

/// z-score of the 99th percentile of the standard normal.
const Z99: f64 = 2.326348;

impl Distribution {
    /// One delay. `Fixed` draws nothing.
    pub fn sample(&self, rng: &mut SimRng) -> Duration {
        match *self {
            Distribution::Fixed { ms } => Duration::from_millis(ms),
            Distribution::Lognormal {
                median_ms,
                p99_ms,
                max_ms,
            } => {
                let mu = (median_ms.max(1) as f64).ln();
                let sigma = ((p99_ms.max(1) as f64).ln() - mu).max(0.0) / Z99;
                let ms = (mu + sigma * rng.normal()).exp().round();
                Duration::from_millis((ms as u64).min(max_ms))
            }
        }
    }

    /// The largest delay `sample` can return.
    pub fn cap(&self) -> Duration {
        match *self {
            Distribution::Fixed { ms } => Duration::from_millis(ms),
            Distribution::Lognormal { max_ms, .. } => Duration::from_millis(max_ms),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;
    use crate::rng::RngStreams;

    #[test]
    fn lognormal_never_exceeds_cap() {
        let d = Distribution::Lognormal {
            median_ms: 100,
            p99_ms: 5_000,
            max_ms: 800,
        };
        let mut rng = RngStreams::new(1).stream("d");
        for _ in 0..10_000 {
            assert!(d.sample(&mut rng) <= d.cap());
        }
        assert_eq!(d.cap(), Duration::from_millis(800));
    }

    #[test]
    fn lognormal_median_is_roughly_right() {
        let d = Distribution::Lognormal {
            median_ms: 200,
            p99_ms: 1_000,
            max_ms: 60_000,
        };
        let mut rng = RngStreams::new(2).stream("d");
        let mut xs: Vec<_> = (0..10_000).map(|_| d.sample(&mut rng)).collect();
        xs.sort();
        let med = xs[5_000].as_millis();
        assert!((170..=230).contains(&med), "median {med}");
    }

    #[test]
    fn fixed_is_fixed_and_deserializes() {
        let d: Distribution = serde_json::from_str(r#"{"Fixed":{"ms":5}}"#).unwrap();
        assert_eq!(d, Distribution::Fixed { ms: 5 });
        let mut rng = RngStreams::new(1).stream("d");
        assert_eq!(d.sample(&mut rng), Duration::from_millis(5));
        assert_eq!(d.cap(), Duration::from_millis(5));
    }
}
