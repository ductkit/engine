//! Seeded, named random streams. The algorithms are fixed so runs replay identically.

use std::ops::RangeInclusive;

use rand_chacha::ChaCha8Rng;
use rand_core::{Rng, SeedableRng};
use sha2::{Digest, Sha256};

/// Factory for independent named streams derived from one seed.
#[derive(Clone, Debug)]
pub struct RngStreams {
    seed: u64,
}

impl RngStreams {
    pub fn new(seed: u64) -> Self {
        RngStreams { seed }
    }

    /// The stream called `name`. Its seed is SHA-256 of the world seed and the name,
    /// so the same seed and name always give the same stream.
    pub fn stream(&self, name: &str) -> SimRng {
        let mut h = Sha256::new();
        h.update(self.seed.to_le_bytes());
        h.update(name.as_bytes());
        let digest: [u8; 32] = h.finalize().into();
        SimRng(ChaCha8Rng::from_seed(digest))
    }
}

/// One deterministic random stream.
#[derive(Clone, Debug)]
pub struct SimRng(ChaCha8Rng);

impl SimRng {
    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0.next_u64()
    }

    /// Uniform in `[0, 1)`.
    pub fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * 2f64.powi(-53)
    }

    /// True with probability `p`. Draws nothing when `p <= 0`.
    pub fn chance(&mut self, p: f64) -> bool {
        if p <= 0.0 {
            return false;
        }
        self.uniform() < p
    }

    /// Uniform in `0..n` (`n > 0`), by rejection sampling.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        assert!(n > 0, "below(0)");
        let zone = u64::MAX - (u64::MAX % n);
        loop {
            let x = self.next_u64();
            if x < zone {
                return x % n;
            }
        }
    }

    /// Uniform in the inclusive range. Draws nothing when `lo == hi`.
    pub fn range(&mut self, r: RangeInclusive<u64>) -> u64 {
        let (lo, hi) = (*r.start(), *r.end());
        assert!(lo <= hi, "empty range");
        match (hi - lo).checked_add(1) {
            Some(n) if n > 1 => lo + self.below(n),
            Some(_) => lo,
            None => self.next_u64(),
        }
    }

    /// A uniformly chosen element of a non-empty slice.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }

    /// Standard normal via Box-Muller.
    pub(crate) fn normal(&mut self) -> f64 {
        let u1 = self.uniform();
        let u2 = self.uniform();
        (-2.0 * (1.0 - u1).ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

    use super::*;

    #[test]
    fn streams_are_independent() {
        let w = RngStreams::new(7);
        let first_b = w.stream("b").next_u64();
        let mut a = w.stream("a");
        for _ in 0..100 {
            a.next_u64();
        }
        assert_eq!(w.stream("b").next_u64(), first_b);
        assert_ne!(w.stream("a").next_u64(), first_b);
    }

    #[test]
    fn same_seed_same_draws() {
        let draw = |s| {
            let mut r = RngStreams::new(s).stream("x");
            (0..10).map(|_| r.next_u64()).collect::<Vec<_>>()
        };
        assert_eq!(draw(1), draw(1));
    }

    #[test]
    fn different_seed_different_draws() {
        let draw = |s| {
            let mut r = RngStreams::new(s).stream("x");
            (0..10).map(|_| r.next_u64()).collect::<Vec<_>>()
        };
        assert_ne!(draw(1), draw(2));
    }

    #[test]
    fn helpers_stay_in_bounds() {
        let mut r = RngStreams::new(3).stream("h");
        for _ in 0..1000 {
            let u = r.uniform();
            assert!((0.0..1.0).contains(&u));
            assert!((5..=8).contains(&r.range(5..=8)));
        }
        assert_eq!(r.range(4..=4), 4);
        assert!(!r.chance(0.0));
        assert!(r.chance(1.0));
        let items = [1, 2, 3];
        assert!(items.contains(r.pick(&items)));
    }
}
