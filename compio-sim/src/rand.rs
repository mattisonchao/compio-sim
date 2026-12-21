//! Seeded random numbers for code running in a simulation.
//!
//! Every value comes from the generator of the running simulation, which is
//! seeded from [`Builder::seed`](crate::Builder::seed), so a run replays
//! exactly from its seed. Each draw is recorded in the simulation's
//! [`Trace`](crate::Trace).
//!
//! The functions panic when called outside a simulation; check with
//! [`is_simulation`](crate::is_simulation) first if the code also runs
//! elsewhere.
//!
//! ```
//! let mut sim = compio_sim::Builder::new().seed(7).build().unwrap();
//! let (a, b) = sim
//!     .block_on(async { (compio_sim::rand::u64(), compio_sim::rand::below(10)) })
//!     .unwrap();
//! assert!(b < 10);
//!
//! let mut again = compio_sim::Builder::new().seed(7).build().unwrap();
//! let replay = again
//!     .block_on(async { (compio_sim::rand::u64(), compio_sim::rand::below(10)) })
//!     .unwrap();
//! assert_eq!((a, b), replay);
//! ```

use std::ops::Range;
use std::panic::Location;

use crate::{Stream, context};

/// Returns a uniformly random `u64`.
#[track_caller]
#[must_use]
pub fn u64() -> u64 {
    let site = Location::caller();
    context::with(|shared| shared.draw_at(Stream::User, Some(site)))
}

/// Returns a uniformly random `u32`.
#[track_caller]
#[must_use]
pub fn u32() -> u32 {
    (u64() >> 32) as u32
}

/// Returns a uniformly random value in `0..n`.
///
/// # Panics
///
/// Panics if `n` is zero.
#[track_caller]
#[must_use]
pub fn below(n: u64) -> u64 {
    let site = Location::caller();
    below_with(n, || {
        context::with(|shared| shared.draw_at(Stream::User, Some(site)))
    })
}

/// A uniform value in `0..n` from the draws of `draw`.
pub(crate) fn below_with(n: u64, mut draw: impl FnMut() -> u64) -> u64 {
    assert!(n > 0, "compio_sim::rand::below(0) has no value to return");
    // Values at or above the largest multiple of `n` would favour small
    // results, so draw again in that (rare) case.
    let limit = u64::MAX - u64::MAX % n;
    loop {
        let x = draw();
        if x < limit {
            return x % n;
        }
    }
}

/// Returns a uniformly random value in `range`.
///
/// # Panics
///
/// Panics if `range` is empty.
#[track_caller]
#[must_use]
pub fn range(range: Range<u64>) -> u64 {
    assert!(
        range.start < range.end,
        "compio_sim::rand::range called with the empty range {range:?}"
    );
    range.start + below(range.end - range.start)
}

/// Returns a uniformly random `f64` in `[0, 1)`.
#[track_caller]
#[must_use]
pub fn f64() -> f64 {
    // The top 53 bits fill an f64 mantissa exactly.
    (u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
}

/// Returns `true` with probability `p`.
///
/// Values of `p` at or below 0 never return `true`; at or above 1 always do.
/// One value is drawn either way, so the trace does not depend on `p`.
#[track_caller]
#[must_use]
pub fn chance(p: f64) -> bool {
    f64() < p
}

/// Fills `buf` with random bytes.
#[track_caller]
pub fn fill(buf: &mut [u8]) {
    for chunk in buf.chunks_mut(8) {
        let bytes = u64().to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

/// Shuffles `items` into a uniformly random order.
#[track_caller]
pub fn shuffle<T>(items: &mut [T]) {
    for i in (1..items.len()).rev() {
        let j = below(i as u64 + 1) as usize;
        items.swap(i, j);
    }
}

/// Returns a uniformly random element of `items`, or `None` if it is empty.
#[track_caller]
pub fn choose<T>(items: &[T]) -> Option<&T> {
    if items.is_empty() {
        None
    } else {
        Some(&items[below(items.len() as u64) as usize])
    }
}

/// Draws from one named stream of the running simulation, for the
/// simulator's own choices.
#[derive(Debug, Clone, Copy)]
pub(crate) struct In(pub(crate) crate::Stream);

impl In {
    pub(crate) fn u64(self) -> u64 {
        context::with(|shared| shared.draw(self.0))
    }

    pub(crate) fn below(self, n: u64) -> u64 {
        below_with(n, || self.u64())
    }

    pub(crate) fn range(self, range: Range<u64>) -> u64 {
        assert!(range.start < range.end, "empty range {range:?}");
        range.start + self.below(range.end - range.start)
    }

    pub(crate) fn f64(self) -> f64 {
        (self.u64() >> 11) as f64 * (1.0 / (1u64 << 53) as f64)
    }

    pub(crate) fn chance(self, p: f64) -> bool {
        self.f64() < p
    }

    #[cfg_attr(not(compio_sim), allow(dead_code))]
    pub(crate) fn shuffle<T>(self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.below(i as u64 + 1) as usize;
            items.swap(i, j);
        }
    }

    pub(crate) fn choose<T>(self, items: &[T]) -> Option<&T> {
        (!items.is_empty()).then(|| &items[self.below(items.len() as u64) as usize])
    }
}

/// The generator behind a simulation: xoshiro256**, seeded through splitmix64
/// so that nearby seeds give unrelated streams.
#[derive(Debug, Clone)]
pub(crate) struct Rng {
    state: [u64; 4],
}

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        let mut s = seed;
        let mut next = || {
            s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = s;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        Self {
            state: [next(), next(), next(), next()],
        }
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        let [a, b, c, d] = &mut self.state;
        let out = b.wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = *b << 17;
        *c ^= *a;
        *d ^= *b;
        *b ^= *c;
        *a ^= *d;
        *c ^= t;
        *d = d.rotate_left(45);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::Rng;

    #[test]
    fn same_seed_same_stream() {
        let mut a = Rng::new(42);
        let mut b = Rng::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn nearby_seeds_differ() {
        let a: Vec<u64> = {
            let mut r = Rng::new(0);
            (0..4).map(|_| r.next_u64()).collect()
        };
        let b: Vec<u64> = {
            let mut r = Rng::new(1);
            (0..4).map(|_| r.next_u64()).collect()
        };
        assert_ne!(a, b);
    }

    #[test]
    fn state_is_never_all_zero() {
        // xoshiro gets stuck at an all-zero state; splitmix64 never yields
        // four zeros in a row, so no seed reaches it.
        for seed in [0, 1, u64::MAX] {
            assert_ne!(Rng::new(seed).state, [0; 4]);
        }
    }
}
